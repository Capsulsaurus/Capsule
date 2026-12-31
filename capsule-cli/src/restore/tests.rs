use std::collections::HashMap;
use std::sync::Mutex;

use capsule_core::crypto::encryption::{CIPHERTEXT_CHUNK, HEADER_LEN, PLAINTEXT_CHUNK};
use capsule_core::crypto::primitives::Argon2Params;
use capsule_sdk::fetch::RangeOutcome;
use capsule_sdk::sync::{BlobManifest, BlobRef};

use super::*;

/// A fast Argon2id cost: these tests exercise the restore, not the unlock.
const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// A directory removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "capsule-cli-restore-{name}-{}-{}",
            std::process::id(),
            Uuid::now_v7().simple()
        ));
        std::fs::create_dir_all(&path).expect("a scratch directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An original big enough to span several STREAM chunks and several bounded windows.
fn original_bytes(seed: u8, len: usize) -> Vec<u8> {
    let mut bytes = b"\xFF\xD8\xFF restore fixture ".to_vec();
    bytes.extend((0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)));
    bytes
}

/// A library holding `count` imported assets in one album, and the feed entries and blobs a
/// server holding them would serve.
struct Fixture {
    _dirs: (Scratch, Scratch),
    workspace: Workspace,
    album: Uuid,
    assets: Vec<Uuid>,
    entries: Vec<FeedEntry>,
    blobs: HashMap<String, Vec<u8>>,
}

fn fixture(name: &str, count: u8) -> Fixture {
    fixture_sized(name, count, 150_000)
}

/// As [`fixture`], with originals of about `len` bytes each.
fn fixture_sized(name: &str, count: u8, len: usize) -> Fixture {
    let lib = Scratch::new(&format!("{name}-lib"));
    let src = Scratch::new(&format!("{name}-src"));
    let mut workspace = Workspace::create_with_params(lib.path(), b"passphrase", FAST_KDF)
        .expect("a fresh library");
    let album = workspace.create_album("Trip").expect("an album");
    let mut assets = Vec::new();
    let mut entries = Vec::new();
    let mut blobs = HashMap::new();
    for i in 0..count {
        let path = src.path().join(format!("photo-{i}.jpg"));
        std::fs::write(&path, original_bytes(i, len)).expect("the source writes");
        let asset = workspace.import_asset(album, &path).expect("the import");
        let bundle = workspace.upload_bundle(&asset).expect("a bundle");
        let original_hash = bundle.ciphertext_hash.to_hex();
        let metadata_hash = bundle
            .metadata_blob_hash
            .expect("a create binds metadata")
            .to_hex();
        entries.push(FeedEntry {
            album_id: album.to_string().into_bytes(),
            sync_seq: u64::from(i) + 1,
            protocol_version: capsule_core::crypto::primitives::PROTOCOL_VERSION.to_owned(),
            kind: ChangeKind::Created,
            asset_id: asset.to_string().into_bytes(),
            manifest_cbor: bundle.provenance_blob.clone(),
            metadata_blob: metadata_hash.clone().into_bytes(),
            blobs: BlobManifest {
                original: Some(BlobRef {
                    ciphertext_hash: original_hash.clone(),
                    role: "original".to_owned(),
                    size: bundle.ciphertext_size(),
                }),
                // As the server's feed lists them: the original and the derivatives. The
                // metadata blob is named by `metadata_blob` alone, with no size.
                derivatives: Vec::new(),
            },
            derivative_manifests: bundle.derivative_manifests.clone(),
            original_held: true,
            purged: false,
            retention_secs: None,
            changed_at: "2026-10-21T00:00:00Z".to_owned(),
        });
        blobs.insert(original_hash, bundle.original.to_vec().unwrap());
        blobs.insert(metadata_hash, bundle.metadata_blob.clone());
        assets.push(asset);
    }
    Fixture {
        _dirs: (lib, src),
        workspace,
        album,
        assets,
        entries,
        blobs,
    }
}

/// A server: serves each blob's requested range whole, and records every request.
struct MockSource {
    blobs: HashMap<String, Vec<u8>>,
    requests: Mutex<Vec<(String, u64)>>,
    /// When set, a request for this blob that starts below the cut answers only up to it, and
    /// the next one fails on the wire: the connection drops mid-blob.
    cut: Option<(String, u64)>,
    /// The blobs it answers for with a status alone.
    refused: HashMap<String, u16>,
}

impl MockSource {
    fn new(blobs: HashMap<String, Vec<u8>>) -> Self {
        Self {
            blobs,
            requests: Mutex::new(Vec::new()),
            cut: None,
            refused: HashMap::new(),
        }
    }

    fn requests_for(&self, hash: &str) -> Vec<u64> {
        self.requests
            .lock()
            .expect("the request log")
            .iter()
            .filter(|(h, _)| h == hash)
            .map(|(_, start)| *start)
            .collect()
    }

    fn request_count(&self) -> usize {
        self.requests.lock().expect("the request log").len()
    }
}

impl BlobSource for MockSource {
    async fn get_range(&self, hash: &str, start: u64, max_len: Option<u64>) -> RangeOutcome {
        self.requests
            .lock()
            .expect("the request log")
            .push((hash.to_owned(), start));
        if let Some(status) = self.refused.get(hash) {
            return RangeOutcome::Status {
                status: *status,
                code: None,
            };
        }
        let Some(blob) = self.blobs.get(hash) else {
            return RangeOutcome::Status {
                status: 404,
                code: None,
            };
        };
        let len = blob.len() as u64;
        let mut end = max_len.map_or(len, |window| (start + window).min(len));
        if let Some((cut_hash, cut_at)) = &self.cut
            && cut_hash == hash
        {
            if start >= *cut_at {
                return RangeOutcome::Status {
                    status: 0,
                    code: None,
                };
            }
            end = end.min(*cut_at);
            return RangeOutcome::Partial {
                bytes: blob[start as usize..end as usize].to_vec(),
            };
        }
        RangeOutcome::Complete {
            bytes: blob[start as usize..end as usize].to_vec(),
        }
    }
}

fn options(out: &Path, scope: RestoreScope) -> RestoreOptions {
    RestoreOptions {
        scope,
        out: out.to_path_buf(),
        connection: ConnectionClass::Unmetered,
        range_window: RESTORE_RANGE_WINDOW,
    }
}

/// Where a restore into `out` keeps `asset`'s original addressed by `hash` until it is complete.
fn staged_original(out: &Scratch, asset: &Uuid, hash: &str) -> PathBuf {
    let staging = out.path().join(STAGING_DIR);
    staging.join(fetch_staging_name(asset, hash))
}

/// One STREAM chunk, opened, and sealed behind the blob's header: what a resume of these tests holds.
const HELD_PLAINTEXT: u64 = PLAINTEXT_CHUNK as u64;
const HELD_CIPHERTEXT: u64 = (HEADER_LEN + CIPHERTEXT_CHUNK) as u64;

/// A server reached the way [`capsule_sdk::fetch::HttpBlobSource`] reaches it: each `Range` is
/// read whole and answered `Complete`, and a response whose body drops hands over nothing
/// (`Partial` with no bytes). After `windows` answered requests for `drop_hash`, the next body
/// drops and every later request finds the network gone (a transport error).
struct HttpLikeSource {
    blobs: HashMap<String, Vec<u8>>,
    requests: Mutex<Vec<(String, u64, Option<u64>)>>,
    drop_after: Option<(String, usize)>,
}

impl HttpLikeSource {
    fn new(blobs: HashMap<String, Vec<u8>>) -> Self {
        Self {
            blobs,
            requests: Mutex::new(Vec::new()),
            drop_after: None,
        }
    }

    fn requests_for(&self, hash: &str) -> Vec<(u64, Option<u64>)> {
        self.requests
            .lock()
            .expect("the request log")
            .iter()
            .filter(|(h, _, _)| h == hash)
            .map(|(_, start, max_len)| (*start, *max_len))
            .collect()
    }
}

impl BlobSource for HttpLikeSource {
    async fn get_range(&self, hash: &str, start: u64, max_len: Option<u64>) -> RangeOutcome {
        let answered = {
            let mut log = self.requests.lock().expect("the request log");
            let answered = log.iter().filter(|(h, _, _)| h == hash).count();
            log.push((hash.to_owned(), start, max_len));
            answered
        };
        let Some(blob) = self.blobs.get(hash) else {
            return RangeOutcome::Status {
                status: 404,
                code: None,
            };
        };
        if let Some((drop_hash, windows)) = &self.drop_after
            && drop_hash == hash
        {
            if answered == *windows {
                return RangeOutcome::Partial { bytes: Vec::new() };
            }
            if answered > *windows {
                return RangeOutcome::Status {
                    status: 0,
                    code: None,
                };
            }
        }
        let len = blob.len() as u64;
        let end = max_len.map_or(len, |window| (start + window).min(len));
        RangeOutcome::Complete {
            bytes: blob[start as usize..end as usize].to_vec(),
        }
    }
}

/// A restore never asks for the open-ended remainder: whatever the class, a window bounds it,
/// and `adverse` keeps its own smaller one.
#[test]
fn a_restore_always_asks_for_bounded_windows() {
    let mut options = options(Path::new("out"), RestoreScope::Library);
    assert_eq!(
        bounded_window(options.connection, options.range_window),
        RESTORE_RANGE_WINDOW
    );
    options.connection = ConnectionClass::Adverse;
    assert_eq!(
        bounded_window(options.connection, options.range_window),
        capsule_sdk::net::ADVERSE_RANGE_WINDOW.min(RESTORE_RANGE_WINDOW)
    );
    options.connection = ConnectionClass::Unmetered;
    options.range_window = 0;
    assert_eq!(
        bounded_window(options.connection, options.range_window),
        1,
        "a zero window is never open-ended"
    );
}

/// The resume property over the production source's semantics: an `unmetered` run whose
/// connection drops mid-original keeps every whole chunk that landed, and the next run asks
/// only for the bytes after them. Time is paused, so the fetcher's backoff after the dropped
/// body costs nothing.
#[tokio::test(start_paused = true)]
async fn an_interrupted_restore_resumes_over_whole_window_responses() {
    const WINDOW: u64 = 48 * 1024;
    let fx = fixture("http-resume", 1);
    let out = Scratch::new("http-resume-out");
    let asset = fx.assets[0];
    let original = fx.entries[0].blobs.original.clone().expect("an original");
    assert!(
        original.size > 3 * WINDOW,
        "the original spans several windows"
    );
    let mut run_options = options(out.path(), RestoreScope::Library);
    run_options.range_window = WINDOW;

    let mut dropping = HttpLikeSource::new(fx.blobs.clone());
    dropping.drop_after = Some((original.ciphertext_hash.clone(), 2));
    let first = restore_entries(&fx.workspace, &dropping, fx.entries.clone(), &run_options)
        .await
        .expect("the run completes");
    let failed = outcome_of(&first, asset);
    assert_eq!(failed.status, AssetRestoreStatus::Failed, "{first:#?}");
    assert_eq!(failed.fetched_bytes, 2 * WINDOW);
    assert!(
        dropping
            .requests_for(&original.ciphertext_hash)
            .iter()
            .all(|(_, max_len)| *max_len == Some(WINDOW)),
        "an unmetered restore still asks for bounded windows"
    );
    let staged = staged_original(&out, &fx.assets[0], &original.ciphertext_hash);
    assert_eq!(
        std::fs::metadata(&staged)
            .expect("the staging file is kept")
            .len(),
        HELD_PLAINTEXT,
        "every whole chunk that landed is on disk, opened"
    );

    let resumed = HttpLikeSource::new(fx.blobs.clone());
    let second = restore_entries(&fx.workspace, &resumed, fx.entries.clone(), &run_options)
        .await
        .expect("the run completes");
    let restored = outcome_of(&second, asset);
    assert_eq!(restored.status, AssetRestoreStatus::Restored, "{second:#?}");
    assert_eq!(
        resumed
            .requests_for(&original.ciphertext_hash)
            .first()
            .copied(),
        Some((HELD_CIPHERTEXT, Some(WINDOW))),
        "the first request for the original starts where the held chunks end"
    );
    assert_eq!(restored.resumed_bytes, HELD_CIPHERTEXT);
    assert_eq!(restored.fetched_bytes, original.size - HELD_CIPHERTEXT);
    assert_eq!(
        restored_bytes(restored),
        fx.workspace
            .read_plaintext(&asset)
            .expect("the library's copy")
    );
    assert!(!staged.exists(), "a restored original leaves staging");
}

fn outcome_of(summary: &RestoreSummary, asset: Uuid) -> &AssetRestoreOutcome {
    summary
        .outcomes
        .iter()
        .find(|outcome| outcome.asset_id == asset.to_string())
        .expect("every asset in scope has an outcome")
}

fn restored_bytes(outcome: &AssetRestoreOutcome) -> Vec<u8> {
    std::fs::read(
        outcome
            .path
            .as_ref()
            .expect("a restored asset names its file"),
    )
    .expect("the restored file reads")
}

/// The acceptance property: every original comes back byte for byte, written into the output
/// directory under the asset's id with nothing left in staging.
#[tokio::test]
async fn a_restore_writes_byte_identical_originals() {
    let fx = fixture("identical", 2);
    let out = Scratch::new("identical-out");
    let source = MockSource::new(fx.blobs.clone());

    let summary = restore_entries(
        &fx.workspace,
        &source,
        fx.entries.clone(),
        &options(out.path(), RestoreScope::Library),
    )
    .await
    .expect("the run completes");

    assert_eq!(summary.assets, 2);
    assert_eq!(summary.restored, 2, "{summary:#?}");
    assert_eq!(failed_run_reason(&summary), None);
    for asset in &fx.assets {
        let outcome = outcome_of(&summary, *asset);
        assert_eq!(outcome.status, AssetRestoreStatus::Restored);
        assert_eq!(
            restored_bytes(outcome),
            fx.workspace
                .read_plaintext(asset)
                .expect("the library's copy"),
            "the restored original is byte-identical"
        );
        assert!(
            outcome
                .path
                .as_deref()
                .is_some_and(|path| path.ends_with(&format!("{asset}.jpeg")))
        );
    }
    let staged: Vec<_> = std::fs::read_dir(out.path().join(STAGING_DIR))
        .expect("the staging directory exists")
        .collect();
    assert!(staged.is_empty(), "no temporary file is left behind");
}

/// Heap accounting for the bounded-memory test: every allocation and free made **on the calling
/// thread** is tallied, so a test reads its own peak without interference from the tests
/// running beside it. It wraps the system allocator and changes nothing else.
mod heap {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    struct Counting;

    thread_local! {
        static LIVE: Cell<isize> = const { Cell::new(0) };
        static PEAK: Cell<isize> = const { Cell::new(0) };
    }

    fn track(delta: isize) {
        // `try_with`: an allocation during thread teardown must not panic.
        let _ = LIVE.try_with(|live| {
            let now = live.get() + delta;
            live.set(now);
            let _ = PEAK.try_with(|peak| peak.set(peak.get().max(now)));
        });
    }

    // SAFETY: every method delegates to `System` with the caller's own arguments and only adds
    // thread-local bookkeeping, so `System`'s guarantees pass through unchanged.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: forwarded verbatim; the caller upholds `alloc`'s contract.
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                track(layout.size() as isize);
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: forwarded verbatim; the caller upholds `dealloc`'s contract.
            unsafe { System.dealloc(ptr, layout) };
            track(-(layout.size() as isize));
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            // SAFETY: forwarded verbatim; the caller upholds `realloc`'s contract.
            let new = unsafe { System.realloc(ptr, layout, new_size) };
            if !new.is_null() {
                track(new_size as isize - layout.size() as isize);
            }
            new
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;

    /// Run `f` and return its result with the peak heap it grew this thread by, in bytes.
    pub(super) fn peak_during<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let base = LIVE.with(Cell::get);
        PEAK.with(|peak| peak.set(base));
        let out = f();
        let peak = PEAK.with(Cell::get);
        (out, usize::try_from(peak - base).unwrap_or(0))
    }
}

/// **Bounded memory.** Restoring an original many fetch windows and STREAM chunks long holds a
/// few windows and chunks of it, not the original: the peak heap of the whole restore (fetch,
/// verification, decryption, the atomic write) stays under a ceiling that is a fraction of the
/// original's size, where buffering it — let alone its ciphertext and plaintext both — would
/// exceed it several times over. The runtime is single-threaded, so every allocation the
/// restore makes is counted.
#[test]
fn a_restore_holds_a_window_not_the_original() {
    const ORIGINAL: usize = 4 << 20;
    const WINDOW: u64 = 64 * 1024;
    const CEILING: usize = 1 << 20;
    let fx = fixture_sized("bounded", 1, ORIGINAL);
    let out = Scratch::new("bounded-out");
    let asset = fx.assets[0];
    let original = fx.entries[0].blobs.original.clone().expect("an original");
    assert!(
        original.size > 4 * CEILING as u64,
        "the original dwarfs the ceiling"
    );
    let mut run_options = options(out.path(), RestoreScope::Library);
    run_options.range_window = WINDOW;
    let source = MockSource::new(fx.blobs.clone());
    let entries = fx.entries.clone();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");

    let (summary, peak) = heap::peak_during(|| {
        runtime.block_on(restore_entries(
            &fx.workspace,
            &source,
            entries,
            &run_options,
        ))
    });
    let summary = summary.expect("the run completes");
    let restored = outcome_of(&summary, asset);
    assert_eq!(
        restored.status,
        AssetRestoreStatus::Restored,
        "{summary:#?}"
    );
    assert_eq!(
        restored_bytes(restored),
        fx.workspace
            .read_plaintext(&asset)
            .expect("the library's copy")
    );
    assert!(
        peak < CEILING,
        "peak heap {peak} B exceeds the {CEILING} B ceiling for a {} B original",
        original.size
    );
}

/// The resume property: a run cut off mid-original leaves the chunks it opened in the staging
/// file, and the next run asks the server only for the bytes after them.
#[tokio::test]
async fn an_interrupted_restore_resumes_without_refetching_held_bytes() {
    let fx = fixture("resume", 1);
    let out = Scratch::new("resume-out");
    let asset = fx.assets[0];
    let original = fx.entries[0].blobs.original.clone().expect("an original");
    let cut_at = original.size * 2 / 3;

    let mut dropping = MockSource::new(fx.blobs.clone());
    dropping.cut = Some((original.ciphertext_hash.clone(), cut_at));
    let first = restore_entries(
        &fx.workspace,
        &dropping,
        fx.entries.clone(),
        &options(out.path(), RestoreScope::Library),
    )
    .await
    .expect("the run completes");
    assert_eq!(first.failed, 1);
    let failed = outcome_of(&first, asset);
    assert_eq!(failed.error.as_ref().expect("a reason").kind, "fetch");
    assert_eq!(failed.fetched_bytes, cut_at);
    let staged = staged_original(&out, &fx.assets[0], &original.ciphertext_hash);
    assert_eq!(
        std::fs::metadata(&staged)
            .expect("the staging file is kept")
            .len(),
        HELD_PLAINTEXT
    );
    assert!(
        failed_run_reason(&first).is_some(),
        "the interrupted run fails"
    );

    let resumed = MockSource::new(fx.blobs.clone());
    let second = restore_entries(
        &fx.workspace,
        &resumed,
        fx.entries.clone(),
        &options(out.path(), RestoreScope::Library),
    )
    .await
    .expect("the run completes");
    let restored = outcome_of(&second, asset);
    assert_eq!(restored.status, AssetRestoreStatus::Restored, "{second:#?}");
    assert_eq!(
        resumed.requests_for(&original.ciphertext_hash),
        vec![HELD_CIPHERTEXT],
        "the only request for the original starts where the held chunks end"
    );
    assert_eq!(restored.resumed_bytes, HELD_CIPHERTEXT);
    assert_eq!(restored.fetched_bytes, original.size - HELD_CIPHERTEXT);
    assert_eq!(
        restored_bytes(restored),
        fx.workspace
            .read_plaintext(&asset)
            .expect("the library's copy")
    );
    assert!(!staged.exists(), "a restored original leaves staging");
}

/// A held prefix that changed on disk is caught by the content address over the whole, dropped,
/// and the original fetched again from its first byte in the same run.
#[tokio::test]
async fn a_damaged_staging_file_is_dropped_and_the_original_fetched_again() {
    let fx = fixture("damaged", 1);
    let out = Scratch::new("damaged-out");
    let asset = fx.assets[0];
    let original = fx.entries[0].blobs.original.clone().expect("an original");
    let staged = staged_original(&out, &fx.assets[0], &original.ciphertext_hash);
    std::fs::create_dir_all(staged.parent().expect("a directory")).expect("staging");
    // One chunk that was never the original's, and the torn start of a second.
    std::fs::write(&staged, vec![0u8; PLAINTEXT_CHUNK + 100]).expect("the staging file writes");

    let source = MockSource::new(fx.blobs.clone());
    let summary = restore_entries(
        &fx.workspace,
        &source,
        fx.entries.clone(),
        &options(out.path(), RestoreScope::Library),
    )
    .await
    .expect("the run completes");
    let restored = outcome_of(&summary, asset);
    assert_eq!(
        restored.status,
        AssetRestoreStatus::Restored,
        "{summary:#?}"
    );
    assert_eq!(
        source.requests_for(&original.ciphertext_hash),
        vec![HELD_CIPHERTEXT, 0]
    );
    assert_eq!(
        restored_bytes(restored),
        fx.workspace
            .read_plaintext(&asset)
            .expect("the library's copy")
    );
}

/// A restored asset is in place: the next run reports it and sends no request at all.
#[tokio::test]
async fn a_restored_asset_is_not_fetched_again() {
    let fx = fixture("again", 1);
    let out = Scratch::new("again-out");
    let first = MockSource::new(fx.blobs.clone());
    restore_entries(
        &fx.workspace,
        &first,
        fx.entries.clone(),
        &options(out.path(), RestoreScope::Library),
    )
    .await
    .expect("the first run completes");

    let second = MockSource::new(fx.blobs.clone());
    let summary = restore_entries(
        &fx.workspace,
        &second,
        fx.entries.clone(),
        &options(out.path(), RestoreScope::Library),
    )
    .await
    .expect("the second run completes");
    assert_eq!(summary.already_present, 1);
    assert_eq!(summary.restored, 0);
    assert_eq!(second.request_count(), 0, "nothing crosses the wire");
    assert_eq!(failed_run_reason(&summary), None);
}

/// `--asset` restores that asset alone; `--album` restores its album and nothing else.
#[tokio::test]
async fn the_scope_selects_what_is_restored() {
    let fx = fixture("scope", 2);
    let out = Scratch::new("scope-out");
    let source = MockSource::new(fx.blobs.clone());
    let one = restore_entries(
        &fx.workspace,
        &source,
        fx.entries.clone(),
        &options(out.path(), RestoreScope::Asset(fx.assets[1])),
    )
    .await
    .expect("the run completes");
    assert_eq!(one.assets, 1);
    assert_eq!(one.outcomes[0].asset_id, fx.assets[1].to_string());

    let elsewhere = Scratch::new("scope-out-2");
    let none = restore_entries(
        &fx.workspace,
        &source,
        fx.entries.clone(),
        &options(elsewhere.path(), RestoreScope::Album(Uuid::now_v7())),
    )
    .await
    .expect("the run completes");
    assert_eq!(none.assets, 0, "another album holds none of these");

    let album = restore_entries(
        &fx.workspace,
        &source,
        fx.entries.clone(),
        &options(elsewhere.path(), RestoreScope::Album(fx.album)),
    )
    .await
    .expect("the run completes");
    assert_eq!(album.restored, 2);
}

/// The feed carries every change, so the last entry for an asset is its head; a head that is a
/// deletion is left out of the restore rather than failed.
#[tokio::test]
async fn the_last_entry_is_the_head_and_a_deleted_head_is_skipped() {
    let fx = fixture("deleted", 2);
    let out = Scratch::new("deleted-out");
    let mut entries = fx.entries.clone();
    let mut tombstone = entries[0].clone();
    tombstone.kind = ChangeKind::Deleted;
    tombstone.sync_seq = 99;
    entries.push(tombstone);

    let source = MockSource::new(fx.blobs.clone());
    let summary = restore_entries(
        &fx.workspace,
        &source,
        entries,
        &options(out.path(), RestoreScope::Library),
    )
    .await
    .expect("the run completes");
    assert_eq!(summary.skipped_deleted, 1);
    assert_eq!(summary.assets, 1);
    assert_eq!(summary.restored, 1);
    assert_eq!(summary.outcomes[0].asset_id, fx.assets[1].to_string());
}

/// An asset this device purged is left out like a deleted head, even while the feed's head
/// for it is still its `create`: nothing is fetched for it and the run does not fail.
#[tokio::test]
async fn an_asset_this_device_purged_is_skipped_not_failed() {
    let mut fx = fixture("purged", 2);
    let out = Scratch::new("purged-out");
    let gone = fx.assets[0];
    fx.workspace.soft_delete(&gone, 30).expect("the trash");
    fx.workspace.purge(&gone).expect("the early purge");
    let gone_original = fx.entries[0]
        .blobs
        .original
        .as_ref()
        .expect("an original")
        .ciphertext_hash
        .clone();

    let source = MockSource::new(fx.blobs.clone());
    let summary = restore_entries(
        &fx.workspace,
        &source,
        fx.entries.clone(),
        &options(out.path(), RestoreScope::Library),
    )
    .await
    .expect("the run completes");
    assert_eq!(summary.skipped_purged, 1);
    assert_eq!(summary.skipped_deleted, 0);
    assert_eq!(summary.assets, 1);
    assert_eq!(summary.restored, 1);
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.outcomes.len(), 1);
    assert_eq!(summary.outcomes[0].asset_id, fx.assets[1].to_string());
    assert!(
        source.requests_for(&gone_original).is_empty(),
        "nothing is fetched for a purged asset"
    );
    assert_eq!(failed_run_reason(&summary), None);
    assert!(summary_line(&summary).ends_with("0 deleted skipped, 1 purged skipped)."));
}

/// The library's refusal of a purged asset's entry says so, rather than that it did not verify.
#[test]
fn a_purged_refusal_names_the_purge() {
    let asset = Uuid::from_u128(7);
    let failure = refusal(&SyncApplyOutcome::Quarantined(QuarantineReason::Purged(
        asset,
    )));
    assert_eq!(failure.kind, "quarantined");
    assert_eq!(
        failure.message,
        format!("this device purged asset {asset}; its tombstone refuses the entry")
    );
}

/// A library that holds no keys for the album cannot open its originals: each asset fails with
/// a reason that says so, nothing is written, and the run fails.
#[tokio::test]
async fn a_library_without_the_album_keys_restores_nothing() {
    let fx = fixture("keyless", 1);
    let other = Scratch::new("keyless-other");
    let keyless = Workspace::create_with_params(other.path(), b"passphrase", FAST_KDF)
        .expect("another library");
    let out = Scratch::new("keyless-out");
    let source = MockSource::new(fx.blobs.clone());

    let summary = restore_entries(
        &keyless,
        &source,
        fx.entries.clone(),
        &options(out.path(), RestoreScope::Library),
    )
    .await
    .expect("the run completes");
    assert_eq!(summary.failed, 1);
    let failure = summary.outcomes[0].error.as_ref().expect("a reason");
    assert_eq!(failure.kind, "keys_unavailable");
    assert!(failure.message.contains(&fx.album.to_string()));
    assert_eq!(
        present_stems(out.path()).expect("the output reads").len(),
        0,
        "no file is written"
    );
    assert_eq!(
        std::fs::read_dir(out.path().join(STAGING_DIR))
            .expect("the staging directory exists")
            .count(),
        0,
        "the unopened original leaves nothing in staging"
    );
    assert!(
        fx.entries[0]
            .blobs
            .original
            .iter()
            .all(|original| source.requests_for(&original.ciphertext_hash).is_empty()),
        "an original that cannot be opened is not fetched"
    );
    assert_eq!(
        failed_run_reason(&summary).as_deref(),
        Some("1 of 1 assets were not restored")
    );
}

/// Bytes that do not hash to their content address are refused, and their staging file is
/// removed so the next run fetches them afresh rather than resuming from a bad prefix.
#[tokio::test]
async fn a_corrupt_blob_is_refused_and_its_staging_file_discarded() {
    let fx = fixture("corrupt", 1);
    let out = Scratch::new("corrupt-out");
    let original = fx.entries[0].blobs.original.clone().expect("an original");
    let mut blobs = fx.blobs.clone();
    blobs
        .get_mut(&original.ciphertext_hash)
        .expect("the original is served")[10] ^= 0x01;
    let source = MockSource::new(blobs);

    let summary = restore_entries(
        &fx.workspace,
        &source,
        fx.entries.clone(),
        &options(out.path(), RestoreScope::Library),
    )
    .await
    .expect("the run completes");
    assert_eq!(summary.failed, 1);
    assert_eq!(
        summary.outcomes[0].error.as_ref().expect("a reason").kind,
        "fetch"
    );
    assert!(!staged_original(&out, &fx.assets[0], &original.ciphertext_hash).exists());
    assert_eq!(
        present_stems(out.path()).expect("the output reads").len(),
        0
    );
    assert_eq!(
        source.requests_for(&original.ciphertext_hash),
        [0, 0],
        "it is fetched once more, whole, before it is given up"
    );
}

/// Bytes that are not the ones a custody receipt names are evidence, not a damaged copy: they are
/// kept, reported under their own code, and never resumed from. A receipt for another blob of the
/// asset changes nothing.
#[tokio::test]
async fn bytes_that_disagree_with_a_receipt_are_kept_and_reported() {
    use capsule_core::crypto::keys::HybridSigningKey;
    use capsule_core::crypto::signed_kind::SignedKind;
    use capsule_library::library::{CustodyReceipt, CustodyReceiptCore, append_receipt};

    for named in [true, false] {
        let fx = fixture(&format!("receipt-{named}"), 1);
        let out = Scratch::new(&format!("receipt-{named}-out"));
        let original = fx.entries[0].blobs.original.clone().expect("an original");
        let core = CustodyReceiptCore {
            version: "custody-receipt/v1".into(),
            owner_id: None,
            crypto_suite_id: capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            protocol_version: capsule_core::crypto::primitives::PROTOCOL_VERSION.into(),
            server_id: "capsule.example".into(),
            server_key_id: Hash32([0x11; 32]),
            receipt_seq: 1,
            prior_receipt_hash: None,
            upload_id: "sess-1".into(),
            asset_id: fx.assets[0].to_string(),
            blob_role: "original".into(),
            ciphertext_hash: if named {
                Hash32::from_hex(&original.ciphertext_hash).expect("an address")
            } else {
                Hash32([7; 32])
            },
            size: original.size,
            envelope_hash: None,
            uploaded_by_user: Uuid::nil().to_string(),
            uploaded_by_device: None,
            received_at: "2026-01-01T00:00:00Z".into(),
            unknown: Default::default(),
        };
        let server_sig = HybridSigningKey::from_seed64(&[0x42; 64])
            .sign(SignedKind::CustodyReceipt, &core.signing_bytes());
        let capture = fx.workspace.asset(&fx.assets[0]).map(|a| a.capture_utc);
        append_receipt(
            fx.workspace.root(),
            capture,
            &CustodyReceipt { core, server_sig },
        )
        .expect("the receipt is kept");

        let mut blobs = fx.blobs.clone();
        let served = blobs
            .get_mut(&original.ciphertext_hash)
            .expect("the original is served");
        served[10] ^= 0x01;
        let served = served.clone();
        let summary = restore_entries(
            &fx.workspace,
            &MockSource::new(blobs),
            fx.entries.clone(),
            &options(out.path(), RestoreScope::Library),
        )
        .await
        .expect("the run completes");

        let failure = summary.outcomes[0].error.as_ref().expect("a reason");
        let staged = staged_original(&out, &fx.assets[0], &original.ciphertext_hash);
        let kept = staged.with_extension("disagrees");
        assert!(!staged.exists(), "nothing resumes from bad bytes");
        if named {
            assert_eq!(
                (failure.kind, failure.state),
                ("address_disagreement", None)
            );
            assert_eq!(std::fs::read(kept).expect("the evidence"), served);
        } else {
            assert_eq!(
                (failure.kind, failure.state),
                ("fetch", Some(Unreadable::Corrupt))
            );
            assert!(!kept.exists());
        }
        assert!(present_stems(out.path()).expect("reads").is_empty());
    }
}

/// An original the server does not hold yet is a failure that names the remedy.
#[tokio::test]
async fn an_original_awaiting_upload_fails_without_a_request() {
    let fx = fixture("awaiting", 1);
    let out = Scratch::new("awaiting-out");
    let mut entries = fx.entries.clone();
    entries[0].original_held = false;
    let source = MockSource::new(fx.blobs.clone());

    let summary = restore_entries(
        &fx.workspace,
        &source,
        entries,
        &options(out.path(), RestoreScope::Library),
    )
    .await
    .expect("the run completes");
    assert_eq!(
        summary.outcomes[0].error.as_ref().expect("a reason").kind,
        "awaiting_original"
    );
    assert_eq!(source.request_count(), 0);
}

/// The original's address becomes a staging file's name, so an address that is not a SHA-256 in
/// hex never reaches the filesystem: a hostile feed cannot name a path outside staging.
#[tokio::test]
async fn an_original_address_that_is_not_a_hash_never_names_a_file() {
    let fx = fixture("traversal", 1);
    let out = Scratch::new("traversal-out");
    let mut entries = fx.entries.clone();
    entries[0]
        .blobs
        .original
        .as_mut()
        .expect("an original")
        .ciphertext_hash = "../../escaped".to_owned();
    let source = MockSource::new(fx.blobs.clone());

    let summary = restore_entries(
        &fx.workspace,
        &source,
        entries,
        &options(out.path(), RestoreScope::Library),
    )
    .await
    .expect("the run completes");
    assert_eq!(
        summary.outcomes[0].error.as_ref().expect("a reason").kind,
        "malformed_feed"
    );
    assert!(!out.path().join("escaped.opening").exists());
    assert!(
        source.requests_for("../../escaped").is_empty(),
        "nothing is requested for it either"
    );
}

/// **The `--json` contract.** One document: the totals, and per asset its status, path and
/// byte counts, and — for a failed one — a stable `kind`, the server's code, and the detail.
#[test]
fn the_json_report_lists_each_assets_outcome() {
    let mut summary = RestoreSummary {
        assets: 2,
        out: "/tmp/out".to_owned(),
        ..Default::default()
    };
    summary.record(AssetRestoreOutcome {
        asset_id: Uuid::from_u128(1).to_string(),
        album_id: Uuid::from_u128(9).to_string(),
        status: AssetRestoreStatus::Restored,
        path: Some("/tmp/out/a.jpg".to_owned()),
        fetched_bytes: 10,
        resumed_bytes: 5,
        error: None,
    });
    summary.record(AssetRestoreOutcome {
        asset_id: Uuid::from_u128(2).to_string(),
        album_id: Uuid::from_u128(9).to_string(),
        status: AssetRestoreStatus::Failed,
        path: None,
        fetched_bytes: 0,
        resumed_bytes: 0,
        error: Some(AssetRestoreFailure::fetch(
            "original",
            &FetchError::AuthorizationChanged {
                code: Some("error.blob.access_revoked".to_owned()),
            },
        )),
    });

    let json = serde_json::to_value(&summary).expect("the summary serializes");
    assert_eq!(json["restored"], 1);
    assert_eq!(json["failed"], 1);
    assert_eq!(json["fetched_bytes"], 10);
    assert_eq!(json["resumed_bytes"], 5);
    let outcomes = json["outcomes"].as_array().expect("an outcome per asset");
    assert_eq!(outcomes[0]["status"], "restored");
    assert_eq!(outcomes[0]["path"], "/tmp/out/a.jpg");
    assert!(outcomes[0]["error"].is_null());
    assert_eq!(outcomes[1]["status"], "failed");
    assert_eq!(outcomes[1]["error"]["kind"], "fetch");
    assert_eq!(outcomes[1]["error"]["code"], "error.blob.access_revoked");

    assert_eq!(
        summary_line(&summary),
        "Restored 1 of 2 assets to /tmp/out (0 already present, 1 failed, 0 deleted skipped, 0 purged skipped)."
    );
    assert!(failure_line(&summary.outcomes[1]).starts_with(&format!(
        "asset {} failed: fetching the original failed",
        Uuid::from_u128(2)
    )));
}

#[test]
fn a_media_type_names_its_extension_and_anything_else_is_bin() {
    assert_eq!(extension_for("image/jpeg"), "jpeg");
    assert_eq!(extension_for("video/quicktime"), "mov");
    assert_eq!(extension_for("application/x-unknown"), "bin");
}

/// Restore `fx`'s one asset with a disk that answers each flush of the original from
/// `flushes`, in order.
async fn restore_on_a_disk(
    fx: &Fixture,
    source: &MockSource,
    out: &Scratch,
    flushes: Vec<io::Result<()>>,
) -> RestoreSummary {
    let flushes = Mutex::new(flushes.into_iter());
    let flush = |_: &File| {
        let next = flushes.lock().expect("the flushes").next();
        next.expect("no flush past the listed ones")
    };
    let summary = restore_entries_on(
        &flush,
        &fx.workspace,
        source,
        fx.entries.clone(),
        &options(out.path(), RestoreScope::Library),
        Trashed::LeftOut,
    )
    .await
    .expect("the run completes");
    assert_eq!(
        flushes.lock().expect("the flushes").len(),
        0,
        "every flush was asked for"
    );
    summary
}

fn refused_flush() -> io::Result<()> {
    Err(io::Error::other("the disk is failing"))
}

/// Which bytes a refused flush saved is unknown, so the original starts over from its first
/// byte, once: a disk that takes the second flush has the original, and one that refuses it too
/// is reported as this device's storage failing, with nothing left to resume from.
#[tokio::test]
async fn a_refused_flush_starts_the_original_over_once() {
    let fx = fixture("refused-flush", 1);
    let hash = fx.entries[0]
        .blobs
        .original
        .clone()
        .unwrap()
        .ciphertext_hash;

    let source = MockSource::new(fx.blobs.clone());
    let out = Scratch::new("refused-flush-recovers");
    let summary = restore_on_a_disk(&fx, &source, &out, vec![refused_flush(), Ok(())]).await;
    let outcome = outcome_of(&summary, fx.assets[0]);
    assert_eq!(outcome.status, AssetRestoreStatus::Restored, "{outcome:#?}");
    assert_eq!(
        restored_bytes(outcome),
        fx.workspace.read_plaintext(&fx.assets[0]).unwrap()
    );
    assert_eq!(source.requests_for(&hash), [0, 0], "fetched whole, twice");

    let source = MockSource::new(fx.blobs.clone());
    let out = Scratch::new("refused-flush-fails");
    let summary =
        restore_on_a_disk(&fx, &source, &out, vec![refused_flush(), refused_flush()]).await;
    let outcome = outcome_of(&summary, fx.assets[0]);
    let failure = outcome.error.as_ref().expect("the asset failed");
    assert_eq!(failure.kind, "local_storage");
    assert_eq!(
        failure.message,
        "this device's storage failed to save the original: the disk is failing"
    );
    assert_eq!(source.requests_for(&hash), [0, 0], "and never a third time");
    assert!(!staged_original(&out, &fx.assets[0], &hash).exists());
    assert!(present_stems(out.path()).unwrap().is_empty());
}

/// A flush refused while the original is still arriving is the same fault: the download starts
/// over once, and a second refusal fails the asset.
#[tokio::test]
async fn a_refused_flush_mid_download_starts_the_original_over_once() {
    let len = usize::try_from(FLUSH_EVERY).unwrap() + 150_000;
    let fx = fixture_sized("refused-mid-flush", 1, len);
    let hash = fx.entries[0]
        .blobs
        .original
        .clone()
        .unwrap()
        .ciphertext_hash;

    let source = MockSource::new(fx.blobs.clone());
    let out = Scratch::new("refused-mid-flush-recovers");
    let flushes = vec![refused_flush(), Ok(()), Ok(())];
    let summary = restore_on_a_disk(&fx, &source, &out, flushes).await;
    let outcome = outcome_of(&summary, fx.assets[0]);
    assert_eq!(outcome.status, AssetRestoreStatus::Restored, "{outcome:#?}");
    assert_eq!(
        restored_bytes(outcome),
        fx.workspace.read_plaintext(&fx.assets[0]).unwrap()
    );

    let source = MockSource::new(fx.blobs.clone());
    let out = Scratch::new("refused-mid-flush-fails");
    let summary =
        restore_on_a_disk(&fx, &source, &out, vec![refused_flush(), refused_flush()]).await;
    let outcome = outcome_of(&summary, fx.assets[0]);
    assert_eq!(
        outcome.error.as_ref().expect("the asset failed").kind,
        "local_storage"
    );
    let starts = source.requests_for(&hash);
    let from_the_first_byte = starts.iter().filter(|start| **start == 0).count();
    assert_eq!(from_the_first_byte, 2, "started over once: {starts:?}");
    assert!(present_stems(out.path()).unwrap().is_empty());
}

/// A full disk lost nothing that was flushed: the asset fails as a write, its staging file is
/// kept, and the next run asks only for what the file does not hold.
#[tokio::test]
async fn a_full_disk_at_the_last_flush_keeps_the_staging_file() {
    let fx = fixture("full-disk", 1);
    let hash = fx.entries[0]
        .blobs
        .original
        .clone()
        .unwrap()
        .ciphertext_hash;
    let source = MockSource::new(fx.blobs.clone());
    let out = Scratch::new("full-disk-out");

    let full = Err(io::ErrorKind::StorageFull.into());
    let summary = restore_on_a_disk(&fx, &source, &out, vec![full]).await;
    let outcome = outcome_of(&summary, fx.assets[0]);
    assert_eq!(
        outcome.error.as_ref().expect("the asset failed").kind,
        "write"
    );
    assert_eq!(source.requests_for(&hash), [0], "not downloaded again");
    assert!(staged_original(&out, &fx.assets[0], &hash).exists());

    let summary = restore_on_a_disk(&fx, &source, &out, vec![Ok(())]).await;
    let outcome = outcome_of(&summary, fx.assets[0]);
    assert_eq!(outcome.status, AssetRestoreStatus::Restored, "{outcome:#?}");
    assert!(outcome.resumed_bytes >= HELD_CIPHERTEXT, "{outcome:#?}");
    assert_eq!(
        restored_bytes(outcome),
        fx.workspace.read_plaintext(&fx.assets[0]).unwrap()
    );
}

/// `library check --repair` over the same server: a damaged and a missing original come back
/// byte for byte, one the server does not list says so, and the damaged bytes are kept.
#[tokio::test]
async fn a_library_check_fetches_damaged_originals_back() {
    let mut fx = fixture("check", 3);
    let sound: Vec<_> = fx
        .assets
        .iter()
        .map(|id| fx.workspace.read_plaintext(id).unwrap())
        .collect();
    let path = |ws: &Workspace, id: &Uuid| ws.original_path(id).unwrap();
    std::fs::write(path(&fx.workspace, &fx.assets[0]), b"rot").unwrap();
    std::fs::remove_file(path(&fx.workspace, &fx.assets[1])).unwrap();
    std::fs::remove_file(path(&fx.workspace, &fx.assets[2])).unwrap();

    let mut report = crate::integrity::check(
        &mut fx.workspace,
        crate::integrity::CheckOptions {
            content: true,
            repair: true,
            from: None,
        },
        &capsule_library::progress::Progress::default(),
    )
    .unwrap();
    let wanted = report.originals_wanted();
    assert_eq!(wanted.len(), 3);
    let out = Scratch::new("check-out");
    let source = MockSource::new(fx.blobs.clone());
    let fetched = crate::integrity::fetch_originals(
        &fx.workspace,
        &source,
        fx.entries[..2].to_vec(),
        &options(out.path(), RestoreScope::Library),
        &wanted,
    )
    .await
    .unwrap();
    report.settle_originals(&fetched);

    let state = |id: &Uuid| {
        report
            .findings
            .iter()
            .find(|found| found.asset_id == *id)
            .unwrap()
    };
    for at in 0..2 {
        assert!(state(&fx.assets[at]).repaired, "{report:#?}");
        assert_eq!(
            fx.workspace.read_plaintext(&fx.assets[at]).unwrap(),
            sound[at]
        );
    }
    assert_eq!(
        state(&fx.assets[2]).reason.as_deref(),
        Some("the server does not list it")
    );
    let shown = crate::integrity::render(&report, true, std::path::Path::new("/library"));
    assert!(
        shown.contains("THIS MAY HAVE BEEN THE ONLY COPY"),
        "{shown}"
    );
    assert_eq!(
        crate::integrity::failed_run_reason(&report).as_deref(),
        Some("1 problem(s) left")
    );
    let held = fx.workspace.quarantined();
    assert_eq!(std::fs::read(&held[0].file).unwrap(), b"rot");
    assert!(
        crate::restore::present_stems(out.path())
            .unwrap()
            .is_empty()
    );
}

/// `cache fetch` after a sweep: an evicted original comes back byte for byte; one the server does
/// not list, and an id that is not in the library, each say so.
#[tokio::test]
async fn a_cache_fetch_brings_evicted_originals_back() {
    use crate::cache::{FetchReport, FetchStatus};

    let fx = fixture("cache-fetch", 3);
    let sound = fx.workspace.read_plaintext(&fx.assets[0]).unwrap();
    let index = fx.workspace.root().join("index/library.sqlite");
    let db = capsule_library::db::DatabaseDriver::open(&index).unwrap();
    for asset in &fx.assets[..2] {
        // As an original another device uploaded and this one fetched.
        let mut row = db
            .representations_for(&asset.to_string())
            .unwrap()
            .into_iter()
            .find(|row| row.tier == "original")
            .unwrap();
        row.is_owned_original = false;
        db.upsert_representation(&row).unwrap();
    }
    capsule_library::library::cache_sweep(&db, fx.workspace.root(), 0).unwrap();
    let mut evicted = fx.assets[..2].to_vec();
    evicted.sort_unstable();
    assert_eq!(fx.workspace.assets_without_original(), evicted);

    let unknown = Uuid::now_v7();
    let asked = [fx.assets[0], fx.assets[1], fx.assets[2], unknown];
    let mut report = FetchReport::plan(&fx.workspace, &asked);
    assert_eq!(report.wanted(), evicted.iter().copied().collect());
    let out = Scratch::new("cache-fetch-out");
    let fetched = crate::integrity::fetch_originals(
        &fx.workspace,
        &MockSource::new(fx.blobs.clone()),
        fx.entries[..1].to_vec(),
        &options(out.path(), RestoreScope::Library),
        &report.wanted(),
    )
    .await
    .unwrap();
    report.settle(&fetched);

    let state = |id: &Uuid| {
        let found = report.originals.iter().find(|o| o.asset_id == *id).unwrap();
        (found.status, found.reason.as_deref())
    };
    assert_eq!(state(&fx.assets[0]), (FetchStatus::Fetched, None));
    assert_eq!(
        state(&fx.assets[1]),
        (FetchStatus::Failed, Some("the server does not list it"))
    );
    assert_eq!(state(&fx.assets[2]), (FetchStatus::AlreadyPresent, None));
    assert_eq!(
        state(&unknown),
        (
            FetchStatus::Failed,
            Some("this library holds no such asset")
        )
    );
    assert_eq!(
        (report.fetched, report.already_present, report.failed),
        (1, 1, 2)
    );
    assert!(report.failed_run_reason().is_some());
    assert_eq!(fx.workspace.read_plaintext(&fx.assets[0]).unwrap(), sound);
}

/// An asset in trash still needs its original for a backup, so `cache fetch` brings it back from
/// the owner's tombstone, and one whose tombstone names no original says so. A restore still
/// leaves both out.
#[tokio::test]
async fn a_cache_fetch_brings_a_trashed_original_back() {
    let mut fx = fixture("cache-fetch-trash", 2);
    let (asset, purged) = (fx.assets[0], fx.assets[1]);
    let sound = fx.workspace.read_plaintext(&asset).unwrap();
    for (at, id) in fx.assets.iter().enumerate() {
        fx.workspace.soft_delete(id, 30).unwrap();
        let head = fx.workspace.asset(id).unwrap().chain.records().last();
        let mut deleted = fx.entries[at].clone();
        deleted.kind = ChangeKind::Deleted;
        deleted.sync_seq = 10 + at as u64;
        deleted.manifest_cbor =
            capsule_core::cbor::to_canonical_vec(head.expect("a delete")).unwrap();
        fx.entries.push(deleted);
        std::fs::remove_file(fx.workspace.original_path(id).unwrap()).unwrap();
    }
    let last = fx.entries.last_mut().unwrap();
    last.blobs.original = None;
    last.original_held = false;
    last.purged = true;
    let mut absent = vec![asset, purged];
    absent.sort_unstable();
    assert_eq!(fx.workspace.assets_without_original(), absent);

    let source = MockSource::new(fx.blobs.clone());
    let out = Scratch::new("cache-fetch-trash-out");
    let run = options(out.path(), RestoreScope::Library);
    let restored = restore_entries(&fx.workspace, &source, fx.entries.clone(), &run)
        .await
        .unwrap();
    assert_eq!((restored.assets, restored.skipped_deleted), (0, 2));
    assert_eq!(source.request_count(), 0);

    let fetched = crate::integrity::fetch_originals(
        &fx.workspace,
        &source,
        fx.entries.clone(),
        &run,
        &absent.into_iter().collect(),
    )
    .await
    .unwrap();
    assert_eq!(fetched[&asset], Ok(()));
    assert_eq!(
        fetched[&purged],
        Err("the feed lists no original for this asset".to_owned())
    );
    assert_eq!(fx.workspace.read_plaintext(&asset).unwrap(), sound);
    assert_eq!(fx.workspace.assets_without_original(), vec![purged]);
}

/// `export` over the same server: an original that is not on this device is fetched for the
/// export alone, and one the server does not list is left out and named.
#[tokio::test(flavor = "multi_thread")]
async fn an_export_fetches_what_this_device_does_not_hold() {
    use capsule_library::export::{Container, ExportOptions, Selection};

    let fx = fixture("export", 3);
    let sound = fx.workspace.read_plaintext(&fx.assets[0]).unwrap();
    for id in &fx.assets[..2] {
        std::fs::remove_file(fx.workspace.original_path(id).unwrap()).unwrap();
    }
    let languages = capsule_library::places::Languages::new(["en"]).unwrap();
    let places = capsule_library::lifecycle::Places {
        finder: &(),
        languages: &languages,
    };
    let out = Scratch::new("export-out");
    let staging = Scratch::new("export-staging");
    let mut export = ExportOptions::share(Selection::Library);
    export.container = Container::Folder;
    let destination = out.path().join("photos");
    let plan = fx
        .workspace
        .plan_export(export, destination, places)
        .unwrap();
    let source = MockSource::new(fx.blobs.clone());
    let (missing, _) = plan.remote();
    assert_eq!(missing.len(), 2);
    let mut originals = crate::export::FromServer::new(
        &source,
        vec![fx.entries[0].clone(), fx.entries[2].clone()],
        &missing,
        options(staging.path(), RestoreScope::Library),
    );
    let report = tokio::task::block_in_place(|| {
        fx.workspace.export(&plan, &mut originals, &mut |_| {
            std::ops::ControlFlow::Continue(())
        })
    })
    .unwrap();
    assert_eq!((report.files, report.failed.len()), (2, 1), "{report:#?}");
    assert_eq!(report.failed[0].asset, fx.assets[1]);
    assert!(report.failed[0].reason.contains("does not list it"));
    let entry = plan.entries().find(|entry| entry.asset == fx.assets[0]);
    let written = plan.destination.join(&entry.unwrap().path);
    assert_eq!(std::fs::read(written).unwrap(), sound);
    assert!(!fx.workspace.has_original(&fx.assets[0]), "not kept");
    assert!(
        crate::restore::present_stems(staging.path())
            .unwrap()
            .is_empty()
    );
}

/// An archive is written again when one of its photos turns out damaged, and the originals that
/// were fetched for it are needed again.
#[tokio::test(flavor = "multi_thread")]
async fn an_archive_written_again_still_has_its_fetched_originals() {
    use capsule_library::export::{ExportOptions, Selection};

    let fx = fixture("export-again", 3);
    let languages = capsule_library::places::Languages::new(["en"]).unwrap();
    let out = Scratch::new("export-again-out");
    let staging = Scratch::new("export-again-staging");
    let plan = || {
        let places = capsule_library::lifecycle::Places {
            finder: &(),
            languages: &languages,
        };
        let options = ExportOptions::share(Selection::Library);
        let destination = out.path().to_owned();
        fx.workspace
            .plan_export(options, destination, places)
            .unwrap()
    };
    let order: Vec<Uuid> = plan().entries().map(|entry| entry.asset).collect();
    std::fs::remove_file(fx.workspace.original_path(&order[0]).unwrap()).unwrap();
    let damaged = fx.workspace.original_path(&order[2]).unwrap();
    let mut bytes = std::fs::read(&damaged).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&damaged, bytes).unwrap();

    let plan = plan();
    let (missing, _) = plan.remote();
    assert_eq!(missing, order[..1]);
    let source = MockSource::new(fx.blobs.clone());
    let mut originals = crate::export::FromServer::new(
        &source,
        fx.entries.clone(),
        &missing,
        options(staging.path(), RestoreScope::Library),
    );
    let report = tokio::task::block_in_place(|| {
        fx.workspace.export(&plan, &mut originals, &mut |_| {
            std::ops::ControlFlow::Continue(())
        })
    })
    .unwrap();
    let failed: Vec<Uuid> = report.failed.iter().map(|failure| failure.asset).collect();
    assert_eq!(failed, order[2..], "{report:#?}");
    assert_eq!(report.files, 2);
}

/// A server that fails on one original costs that photo, and one that is down stops the export
/// where it can go on.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_error_on_one_original_does_not_stop_the_export() {
    use capsule_library::export::{ExportOptions, RunError, Selection};

    let fx = fixture("export-refused", 2);
    let languages = capsule_library::places::Languages::new(["en"]).unwrap();
    for id in &fx.assets {
        std::fs::remove_file(fx.workspace.original_path(id).unwrap()).unwrap();
    }
    let original = |id: &Uuid| {
        let entry = fx
            .entries
            .iter()
            .find(|e| e.asset_id == id.to_string().into_bytes());
        entry
            .unwrap()
            .blobs
            .original
            .as_ref()
            .unwrap()
            .ciphertext_hash
            .clone()
    };
    for (status, stops) in [
        (500, false),
        (507, false),
        (429, true),
        (503, true),
        (0, true),
    ] {
        let out = Scratch::new("export-refused-out");
        let staging = Scratch::new("export-refused-staging");
        let places = capsule_library::lifecycle::Places {
            finder: &(),
            languages: &languages,
        };
        let options_of = ExportOptions::share(Selection::Library);
        let plan = fx
            .workspace
            .plan_export(options_of, out.path().join("to"), places)
            .unwrap();
        let mut source = MockSource::new(fx.blobs.clone());
        source.refused.insert(original(&fx.assets[0]), status);
        let mut originals = crate::export::FromServer::new(
            &source,
            fx.entries.clone(),
            &fx.assets,
            options(staging.path(), RestoreScope::Library),
        );
        let ended = tokio::task::block_in_place(|| {
            fx.workspace.export(&plan, &mut originals, &mut |_| {
                std::ops::ControlFlow::Continue(())
            })
        });
        match ended {
            Err(RunError::Unreachable(_)) => assert!(stops, "{status}"),
            Ok(report) => {
                assert!(!stops, "{status}");
                assert_eq!(report.failed.len(), 1, "{status}: {report:?}");
                assert_eq!(report.failed[0].asset, fx.assets[0]);
                assert_eq!(report.files, 1);
            }
            other => panic!("{status}: {other:?}"),
        }
    }
}

/// The library's files, index and keystore are on this device's disk, so a failure there says that
/// the next asset would fail too. What is wrong with one asset says nothing of the next.
#[test]
fn a_failure_of_the_disk_is_told_from_one_of_the_asset() {
    let disk = [
        LifecycleError::Io("no space left".to_owned()),
        LifecycleError::Db("disk full".to_owned()),
        LifecycleError::AlbumStore(AlbumStoreError::Io("no space left".to_owned())),
        LifecycleError::Library(LibraryError::Io(io::ErrorKind::StorageFull.into())),
    ];
    for error in disk {
        assert!(lifecycle_failure(&error).for_now, "{error}");
    }
    let asset = Uuid::now_v7();
    let one = [
        LifecycleError::OriginalMismatch(asset),
        LifecycleError::CiphertextMismatch(asset),
        LifecycleError::RestoredMetadata("does not bind".to_owned()),
    ];
    for error in one {
        assert!(!lifecycle_failure(&error).for_now, "{error}");
    }
}
