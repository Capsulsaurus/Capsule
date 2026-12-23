use super::super::conformance::{self, Harness};
use super::*;

/// A store on a directory that disappears with the test.
///
/// No temporary-directory crate: one `remove_dir_all` in `Drop` is the whole requirement, and
/// a dependency for it would need a row in a design doc this change does not own.
#[derive(Debug)]
struct TempStore {
    store: FilesystemBlobStore,
    root: PathBuf,
}

impl TempStore {
    async fn open() -> Self {
        let root = std::env::temp_dir().join(format!(
            "capsule-blob-conformance-{}",
            uuid::Uuid::now_v7().as_simple()
        ));
        let store = FilesystemBlobStore::open(&root)
            .await
            .expect("a fresh blob store opens");
        Self { store, root }
    }
}

impl Drop for TempStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Harness for TempStore {
    fn store(&self) -> &dyn BlobStore {
        &self.store
    }

    fn plant_debris(&self, relative: &str) -> BlobFuture<'_, ()> {
        let path = blobs_dir(&self.root).join(relative);
        Box::pin(async move {
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|error| backend("create a debris directory", &error))?;
            }
            tokio::fs::write(&path, b"not a blob")
                .await
                .map_err(|error| backend("plant debris", &error))
        })
    }

    fn faults(&self) -> &conformance::DurabilityFaults {
        &self.store.steps
    }

    fn restart(&self) {
        self.store.faults.clear();
    }
}

/// Declares one test per conformance case, each on its own tree.
macro_rules! conformance_cases {
    ($($case:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $case() {
                conformance::$case(&TempStore::open().await).await;
            }
        )+
    };
}

conformance_cases! {
    staging_writes_positionally_and_tracks_its_length,
    ranges_written_out_of_order_read_back_in_place,
    a_rewritten_range_overwrites_what_a_failed_write_left,
    writing_to_an_upload_that_was_never_begun_is_not_staged,
    abandoning_removes_the_staged_bytes_and_says_whether_there_were_any,
    the_staged_listing_is_ordered_and_holds_only_open_uploads,
    an_upload_id_that_cannot_name_a_file_is_refused_by_every_operation,
    committing_places_the_staged_bytes_at_their_content_address,
    committing_onto_an_occupied_address_replaces_the_bytes_there,
    committing_an_upload_that_was_never_staged_is_not_staged,
    staged_bytes_are_not_a_blob_until_they_are_committed,
    put_stores_bytes_at_its_address_and_replaces_what_was_there,
    an_absent_address_stats_and_reads_as_none,
    a_ranged_read_returns_exactly_its_window_and_clamps_at_the_end,
    a_staged_upload_reads_back_in_windows,
    enumeration_yields_every_blob_in_content_address_order,
    enumeration_resumes_from_its_cursor_without_gaps_or_repeats,
    an_empty_store_enumerates_to_nothing_rather_than_failing,
    a_partially_populated_shard_tree_enumerates_completely,
    enumeration_reports_what_is_not_a_blob_as_debris,
    removing_a_blob_drops_it_from_lookup_and_from_enumeration,
    quarantining_pulls_a_blob_out_of_the_store_and_records_why,
    quarantining_an_absent_address_holds_nothing,
    a_staged_write_that_cannot_be_flushed_fails_and_can_be_retried,
    a_commit_that_cannot_be_made_durable_fails_and_loses_nothing,
    a_put_that_cannot_be_made_durable_fails_and_can_be_retried,
    a_quarantine_that_fails_keeps_the_blob_or_its_reason,
    a_removal_that_fails_can_be_repeated,
}

/// The whole suite, in one pass on one tree.
#[tokio::test]
async fn the_whole_suite_passes_in_one_pass() {
    conformance::run_all(&TempStore::open().await).await;
}

fn address(hex: &str) -> ContentAddress {
    let mut hex = hex.to_owned();
    hex.push_str(&"0".repeat(64 - hex.len()));
    ContentAddress::parse(&hex).expect("a fixture address")
}

/// A disk that fills mid-write is `StorageFull`, and the retry of the same range lands over
/// whatever part of it reached the disk.
///
/// The wedge #694 reported for the append-only stage cannot recur: a write is positional, so
/// bytes a failed write left behind are overwritten rather than standing in the next one's way.
#[tokio::test]
async fn a_short_write_on_a_full_disk_is_overwritten_by_the_retry() {
    let temp = TempStore::open().await;
    let upload = UploadId::new("short-write");
    temp.store.begin(&upload).await.expect("begin");
    temp.store
        .write_staged(&upload, 0, b"0123")
        .await
        .expect("the first write lands");

    *temp
        .store
        .short_write
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(3);
    match temp.store.write_staged(&upload, 4, b"456789").await {
        Err(BlobError::StorageFull { .. }) => {}
        other => panic!("a full disk is StorageFull, not {other:?}"),
    }

    assert_eq!(
        temp.store
            .write_staged(&upload, 4, b"456789")
            .await
            .expect("the retry of the same range lands"),
        10
    );
    assert_eq!(
        temp.store
            .read_staged_at(&upload, 0, 64)
            .await
            .expect("read_staged_at"),
        Some(b"0123456789".to_vec())
    );
}

impl TempStore {
    fn fail_next_flush(&self, site: FlushSite) {
        *self
            .store
            .fail_flush
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(site);
    }

    /// The same root as a restarted process opens it.
    async fn restart(&self) -> FilesystemBlobStore {
        FilesystemBlobStore::open(&self.root)
            .await
            .expect("the root reopens")
    }
}

/// A flush that fails is not retried: every write is refused until a restart, and reads go on.
#[tokio::test]
async fn a_failed_flush_degrades_the_root_until_it_is_reopened() {
    let temp = TempStore::open().await;
    let kept = address("ab");
    temp.store.put(&kept, b"kept").await.expect("put");
    let upload = UploadId::new("failed-flush");
    temp.store.begin(&upload).await.expect("begin");

    temp.fail_next_flush(FlushSite::Range);
    let failed = temp.store.write_staged(&upload, 0, b"0123").await;
    assert!(
        matches!(failed, Err(BlobError::FlushFailed { .. })),
        "{failed:?}"
    );

    let next = UploadId::new("after");
    let refusals = [
        temp.store.admits_writes().await,
        temp.store.begin(&next).await,
        temp.store.write_staged(&upload, 0, b"0123").await.map(drop),
        temp.store.commit(&upload, &address("cd")).await.map(drop),
        temp.store.put(&address("ef"), b"new").await.map(drop),
    ];
    for refused in refusals {
        assert!(matches!(refused, Err(BlobError::Degraded)), "{refused:?}");
    }
    assert_eq!(
        temp.store.read_at(&kept, 0, 16).await.expect("reads go on"),
        Some(b"kept".to_vec())
    );
    assert!(
        temp.store.abandon(&upload).await.expect("abandon"),
        "a stage can still be dropped"
    );

    temp.restart()
        .await
        .begin(&next)
        .await
        .expect("a restart clears the mark");
}

/// A rename whose directory flush failed is a failed commit, and the next commit of the address
/// replaces the file it left.
#[tokio::test]
async fn a_commit_whose_directory_flush_failed_is_replaced_by_the_next() {
    let temp = TempStore::open().await;
    let target = address("ab12");
    let upload = UploadId::new("first");
    temp.store.begin(&upload).await.expect("begin");
    temp.store
        .write_staged(&upload, 0, b"verified")
        .await
        .expect("write");
    temp.fail_next_flush(FlushSite::Shard);
    let failed = temp.store.commit(&upload, &target).await;
    assert!(
        matches!(failed, Err(BlobError::FlushFailed { .. })),
        "{failed:?}"
    );

    // What a crash could leave under the name the rename made.
    std::fs::write(blob_path(&temp.root, &target), b"\0\0\0").expect("damage it");
    let restarted = temp.restart().await;
    let again = UploadId::new("second");
    restarted.begin(&again).await.expect("begin");
    restarted
        .write_staged(&again, 0, b"verified")
        .await
        .expect("write");
    restarted.commit(&again, &target).await.expect("commit");
    assert_eq!(
        restarted.read_at(&target, 0, 16).await.expect("read"),
        Some(b"verified".to_vec())
    );
}

/// A process can stop between a commit's rename and its flush. Whoever then finds the blob in place
/// flushes every entry that reaches it, and gets no answer when that fails.
#[tokio::test]
async fn claiming_a_blob_found_in_place_flushes_it_first() {
    let target = address("ab12");
    for site in [FlushSite::Parent, FlushSite::Shard] {
        let temp = TempStore::open().await;
        std::fs::create_dir_all(shard_dir(&temp.root, &target)).expect("a shard");
        std::fs::write(blob_path(&temp.root, &target), b"renamed").expect("a blob");

        temp.fail_next_flush(site);
        let claimed = temp.store.claim(&target).await;
        assert!(
            matches!(claimed, Err(BlobError::FlushFailed { .. })),
            "{site:?}: {claimed:?}"
        );
        let again = temp.store.claim(&target).await;
        assert!(matches!(again, Err(BlobError::Degraded)), "{again:?}");

        let restarted = temp.restart().await;
        let claimed = restarted.claim(&target).await.expect("flushed");
        assert_eq!(claimed.map(|stat| stat.size), Some(7));
    }

    let temp = TempStore::open().await;
    assert_eq!(temp.store.claim(&target).await.expect("absent"), None);
    assert!(!shard_dir(&temp.root, &target).exists());
}

/// Prunes `ab/12` as `gc` in its own process does, and makes it again as another commit does before
/// it flushes anything.
fn prune_and_make_again(root: &Path) {
    let shard = shard_dir(root, &address("ab12"));
    std::fs::remove_dir(&shard).expect("the prune of an empty shard");
    std::fs::remove_dir(shard.parent().expect("a parent")).expect("the prune of its parent");
    std::fs::create_dir_all(&shard).expect("the other commit's mkdir");
}

/// A shard this process flushed once can have been pruned by another process and made again since,
/// and its entry in its parent is then nobody's yet: every write that lands there flushes it.
#[tokio::test]
async fn a_shard_another_process_pruned_and_made_again_is_flushed_again() {
    let target = address("ab12");
    for write in ["commit", "put", "claim"] {
        let temp = TempStore::open().await;
        let upload = UploadId::new("staged");
        temp.store.begin(&upload).await.expect("begin");
        temp.store
            .write_staged(&upload, 0, b"one")
            .await
            .expect("write");
        temp.store.put(&target, b"one").await.expect("put");

        let gc = temp.restart().await;
        assert!(gc.remove(&target).await.expect("remove"));
        std::fs::create_dir_all(shard_dir(&temp.root, &target)).expect("the other commit's mkdir");

        temp.fail_next_flush(FlushSite::Parent);
        let landed = match write {
            "commit" => temp.store.commit(&upload, &target).await.map(drop),
            "put" => temp.store.put(&target, b"one").await.map(drop),
            _ => {
                std::fs::write(blob_path(&temp.root, &target), b"one").expect("its rename");
                temp.store.claim(&target).await.map(drop)
            }
        };
        assert!(
            matches!(landed, Err(BlobError::FlushFailed { .. })),
            "{write}: {landed:?}"
        );
    }
}

/// The same prune can land between a commit's look at its shard and its rename, so what is flushed
/// before the rename vouches for nothing: each directory on the way to the blob is flushed after.
#[tokio::test]
async fn a_shard_pruned_and_made_again_under_a_commit_is_flushed_after_the_rename() {
    let target = address("ab12");
    // The steps from the rename on: the rename, the shard, its parent, `blobs/`, `incoming/`.
    for after_the_rename in 1..=4 {
        let temp = TempStore::open().await;
        let upload = UploadId::new("staged");
        temp.store.begin(&upload).await.expect("begin");
        temp.store
            .write_staged(&upload, 0, b"one")
            .await
            .expect("write");
        *temp.store.before_rename.lock().expect("unpoisoned") = Some(prune_and_make_again);

        temp.store.steps.arm(after_the_rename);
        let committed = temp.store.commit(&upload, &target).await;
        assert!(
            matches!(committed, Err(BlobError::FlushFailed { .. })),
            "step {after_the_rename}: {committed:?}"
        );
        assert!(
            blob_path(&temp.root, &target).exists(),
            "step {after_the_rename} is after the rename"
        );
    }
}

/// A prune that nobody followed with a new directory fails the commit, and its stage is still whole.
#[tokio::test]
async fn a_shard_pruned_under_a_commit_fails_it_and_keeps_the_stage() {
    let temp = TempStore::open().await;
    let target = address("ab12");
    let upload = UploadId::new("staged");
    temp.store.begin(&upload).await.expect("begin");
    temp.store
        .write_staged(&upload, 0, b"one")
        .await
        .expect("write");
    *temp.store.before_rename.lock().expect("unpoisoned") = Some(|root| {
        std::fs::remove_dir(shard_dir(root, &address("ab12"))).expect("the prune");
    });
    let committed = temp.store.commit(&upload, &target).await;
    assert!(
        matches!(committed, Err(BlobError::Backend { .. })),
        "{committed:?}"
    );
    temp.store.commit(&upload, &target).await.expect("again");
    assert_eq!(
        temp.store.read_at(&target, 0, 16).await.expect("read"),
        Some(b"one".to_vec())
    );
}

/// Below the reserve only new upload bytes are refused. What finishes an upload, records one or
/// frees space still runs.
#[tokio::test]
async fn below_the_reserve_only_new_upload_bytes_are_refused() {
    let mut temp = TempStore::open().await;
    let upload = UploadId::new("in-flight");
    temp.store.begin(&upload).await.expect("begin");
    temp.store
        .write_staged(&upload, 0, b"staged")
        .await
        .expect("above the reserve a range lands");

    temp.store.reserve = FreeSpaceReserve::Bytes(u64::MAX);
    let full = |result: Result<(), BlobError>| {
        assert!(
            matches!(result, Err(BlobError::StorageFull { .. })),
            "{result:?}"
        );
    };
    full(temp.store.admits_writes().await);
    full(temp.store.begin(&UploadId::new("new")).await);
    full(temp.store.write_staged(&upload, 6, b"more").await.map(drop));

    let address = address("aa");
    temp.store.commit(&upload, &address).await.expect("commit");
    temp.store
        .put(&address, b"metadata")
        .await
        .expect("a put lands");
    assert!(temp.store.remove(&address).await.expect("remove"));
}

/// An `ENOSPC` from any operation is the port's `StorageFull`, never a backend detail.
#[test]
fn a_full_filesystem_is_storage_full_wherever_it_is_met() {
    assert!(matches!(
        backend(
            "create a staging file",
            &std::io::Error::from(ErrorKind::StorageFull)
        ),
        BlobError::StorageFull {
            operation: "create a staging file"
        }
    ));
    assert!(matches!(
        backend(
            "create a staging file",
            &std::io::Error::from(ErrorKind::PermissionDenied)
        ),
        BlobError::Backend { .. }
    ));
}

/// Opening a root builds the three directories the layout names, and nothing else.
#[tokio::test]
async fn opening_a_root_creates_the_layout_and_leaves_server_metadata_alone() {
    let temp = TempStore::open().await;

    for directory in ["blobs", "incoming", "quarantine"] {
        assert!(
            temp.root.join(directory).is_dir(),
            "the layout's `{directory}/` must exist"
        );
    }
    assert!(
        !temp.root.join(".server").exists(),
        "`.server/` is the operator's plaintext metadata; this port neither creates nor reads it"
    );
}

/// The layout round-trip design/filesystem/server.md asks for, asserted against the real path.
#[tokio::test]
async fn a_committed_blob_lives_at_its_sharded_address_and_never_at_a_flat_one() {
    let temp = TempStore::open().await;
    let upload = UploadId::new("layout-round-trip");
    let address = address("abcdef12");
    let bytes = b"opaque ciphertext".to_vec();

    temp.store.begin(&upload).await.expect("begin");
    temp.store
        .write_staged(&upload, 0, &bytes)
        .await
        .expect("write_staged");
    temp.store.commit(&upload, &address).await.expect("commit");

    let sharded = temp
        .root
        .join("blobs")
        .join("ab")
        .join("cd")
        .join(format!("{address}.bin"));
    assert!(
        sharded.is_file(),
        "the blob must live at its two-level shard"
    );
    assert!(
        !temp
            .root
            .join("blobs")
            .join(format!("{address}.bin"))
            .exists(),
        "and never at the flat address the shard overturned"
    );
    assert_eq!(
        std::fs::read(&sharded).expect("read the blob back off disk"),
        bytes,
        "the bytes on disk are the bytes that were staged"
    );
    assert!(
        !temp
            .root
            .join("incoming")
            .join("layout-round-trip.bin")
            .exists(),
        "the staging file is the temp file, and the rename consumed it"
    );
}

/// A whole-blob write leaves no temp file, inside the shard or anywhere else.
#[tokio::test]
async fn a_direct_put_leaves_no_temporary_file_behind() {
    let temp = TempStore::open().await;
    let address = address("beef0011");
    temp.store
        .put(&address, b"a manifest envelope")
        .await
        .expect("put");

    let shard = temp.root.join("blobs").join("be").join("ef");
    let names: Vec<String> = std::fs::read_dir(&shard)
        .expect("the shard exists")
        .filter_map(|entry| Some(entry.ok()?.file_name().to_string_lossy().into_owned()))
        .collect();
    assert_eq!(
        names,
        vec![address.file_name()],
        "the shard holds the blob and nothing else"
    );
    let (_, debris) = {
        let page = temp.store.enumerate(None, 64).await.expect("enumerate");
        (page.entries, page.debris)
    };
    assert!(debris.is_empty(), "and the walk sees no debris: {debris:?}");
}

/// A crashed `put` leaves its temp inside the shard, where the walk inventories it.
#[tokio::test]
async fn a_temporary_file_left_by_a_crash_is_debris_inside_its_shard() {
    let temp = TempStore::open().await;
    let address = address("beef0011");
    temp.store
        .put(&address, b"a manifest envelope")
        .await
        .expect("put");

    let orphan = format!(".{address}.0191ab.tmp");
    std::fs::write(
        temp.root.join("blobs").join("be").join("ef").join(&orphan),
        b"half a blob",
    )
    .expect("plant a crashed temp file");

    let page = temp.store.enumerate(None, 64).await.expect("enumerate");
    assert_eq!(
        page.entries
            .iter()
            .map(|entry| entry.address.clone())
            .collect::<Vec<_>>(),
        vec![address],
        "a temp file is not a blob"
    );
    assert_eq!(page.debris, vec![format!("be/ef/{orphan}")]);
}

/// A blob filed under a shard it does not derive is debris, never served as an entry.
#[tokio::test]
async fn a_blob_filed_under_the_wrong_shard_is_debris() {
    let temp = TempStore::open().await;
    let address = address("cc99");
    let wrong = temp.root.join("blobs").join("ab").join("cd");
    std::fs::create_dir_all(&wrong).expect("make a shard by hand");
    std::fs::write(wrong.join(address.file_name()), b"misfiled").expect("misfile a blob");

    let page = temp.store.enumerate(None, 64).await.expect("enumerate");
    assert!(
        page.entries.is_empty(),
        "answering one content address with another's bytes is the failure the shard check exists for"
    );
    assert_eq!(page.debris, vec![format!("ab/cd/{}", address.file_name())]);
    assert_eq!(
        temp.store.stat(&address).await.expect("stat"),
        None,
        "and it is not reachable by lookup either"
    );
}

/// A directory name the layout could not have written is debris, and does not stop the walk.
#[tokio::test]
async fn a_shard_directory_that_is_not_hex_is_debris() {
    let temp = TempStore::open().await;
    let address = address("112233");
    temp.store.put(&address, b"a real blob").await.expect("put");
    std::fs::create_dir_all(temp.root.join("blobs").join("zz")).expect("plant a bad shard");

    let page = temp.store.enumerate(None, 64).await.expect("enumerate");
    assert_eq!(
        page.entries.len(),
        1,
        "the walk keeps going past what it cannot read"
    );
    assert_eq!(page.debris, vec!["zz".to_owned()]);
}

/// Emptying a shard takes its directories with it.
#[tokio::test]
async fn removing_the_last_blob_in_a_shard_prunes_its_directories() {
    let temp = TempStore::open().await;
    let first = address("aabb01");
    let second = address("aabb02");
    temp.store.put(&first, b"one").await.expect("put");
    temp.store.put(&second, b"two").await.expect("put");

    let shard = temp.root.join("blobs").join("aa").join("bb");
    assert!(temp.store.remove(&first).await.expect("remove"));
    assert!(shard.is_dir(), "a shard with a blob left in it stays");

    assert!(temp.store.remove(&second).await.expect("remove"));
    assert!(
        !shard.exists(),
        "an empty shard is not left to slow every later walk"
    );
    assert!(!temp.root.join("blobs").join("aa").exists());
    assert!(
        temp.root.join("blobs").is_dir(),
        "the store itself is not pruned away with its last blob"
    );
}

/// Quarantine writes the sibling rejection record the design names.
#[tokio::test]
async fn a_quarantined_blob_keeps_a_sibling_reason_record() {
    let temp = TempStore::open().await;
    let address = address("dead0001");
    temp.store
        .put(&address, b"a malformed envelope")
        .await
        .expect("put");

    let reason = QuarantineReason {
        code: "error.upload.envelope_malformed".to_owned(),
        detail: "amk_version is absent".to_owned(),
        at: Timestamp::UNIX_EPOCH,
    };
    assert!(
        temp.store
            .quarantine(&address, reason.clone())
            .await
            .expect("quarantine")
    );

    let held = temp.root.join("quarantine");
    assert_eq!(
        std::fs::read(held.join(format!("{address}.bin"))).expect("the held bytes"),
        b"a malformed envelope".to_vec(),
        "the bytes are preserved, not dropped"
    );
    let record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(held.join(format!("{address}.reason.json")))
            .expect("the sibling record"),
    )
    .expect("the record is JSON");
    assert_eq!(record["code"], "error.upload.envelope_malformed");
    assert_eq!(record["detail"], "amk_version is absent");
    assert_eq!(record["quarantined_at"], "1970-01-01T00:00:00Z");

    assert_eq!(
        temp.store.quarantined().await.expect("quarantined"),
        vec![QuarantinedBlob {
            address,
            reason,
            size: 20,
        }],
        "and the record round-trips back through the port"
    );
}

/// The reason lands before the blob moves, so a failure between the two never leaves an object the
/// listing cannot explain.
#[tokio::test]
async fn a_quarantine_that_cannot_write_its_reason_leaves_the_blob_in_place() {
    let temp = TempStore::open().await;
    let address = address("dead0003");
    temp.store.put(&address, b"held").await.expect("put");
    let reason = QuarantineReason {
        code: "error.upload.envelope_malformed".to_owned(),
        detail: "detail".to_owned(),
        at: Timestamp::UNIX_EPOCH,
    };
    let record = temp
        .root
        .join("quarantine")
        .join(format!("{address}.reason.json"));
    std::fs::create_dir(&record).expect("block the record");

    assert!(
        temp.store
            .quarantine(&address, reason.clone())
            .await
            .is_err()
    );
    assert!(temp.store.stat(&address).await.expect("stat").is_some());
    assert_eq!(temp.store.quarantined().await.expect("listing"), vec![]);

    std::fs::remove_dir(&record).expect("unblock");
    assert!(
        temp.store
            .quarantine(&address, reason.clone())
            .await
            .expect("quarantine")
    );
    // Asked again with nothing left to move, the recorded reason stands.
    let later = QuarantineReason {
        detail: "another".to_owned(),
        ..reason.clone()
    };
    assert!(
        !temp
            .store
            .quarantine(&address, later)
            .await
            .expect("absent")
    );
    assert_eq!(
        temp.store.quarantined().await.expect("listing"),
        vec![QuarantinedBlob {
            address,
            reason,
            size: 4,
        }]
    );
}

/// A rejection record an operator cannot read is a fault, reported rather than papered over.
#[tokio::test]
async fn an_unreadable_quarantine_record_is_reported_not_invented() {
    let temp = TempStore::open().await;
    let address = address("dead0002");
    temp.store.put(&address, b"held").await.expect("put");
    temp.store
        .quarantine(
            &address,
            QuarantineReason {
                code: "error.upload.envelope_malformed".to_owned(),
                detail: "detail".to_owned(),
                at: Timestamp::UNIX_EPOCH,
            },
        )
        .await
        .expect("quarantine");

    std::fs::write(
        temp.root
            .join("quarantine")
            .join(format!("{address}.reason.json")),
        b"{ not json",
    )
    .expect("corrupt the record");

    assert!(
        temp.store.quarantined().await.is_err(),
        "the listing says so rather than synthesizing a reason nobody wrote"
    );
    assert!(
        temp.root
            .join("quarantine")
            .join(format!("{address}.bin"))
            .is_file(),
        "the bytes are still preserved either way"
    );
}

/// The startup scrub sees every open stage and nothing a foreign name planted.
#[tokio::test]
async fn the_staged_listing_ignores_names_this_port_would_never_have_written() {
    let temp = TempStore::open().await;
    let upload = UploadId::new("scrub-me");
    temp.store.begin(&upload).await.expect("begin");
    std::fs::write(temp.root.join("incoming").join("not an upload.bin"), b"")
        .expect("plant a foreign name");
    std::fs::write(temp.root.join("incoming").join("no-suffix"), b"")
        .expect("plant a suffixless name");

    assert_eq!(temp.store.staged().await.expect("staged"), vec![upload]);
}

/// The address `bytes` hash to.
fn address_of(bytes: &[u8]) -> ContentAddress {
    ContentAddress::parse(&capsule_core::crypto::hash::hash_bytes(bytes).to_hex())
        .expect("a digest is an address")
}

/// A blob the device cannot read is held like one that reads wrong, and the listing says why
/// (#1370).
#[tokio::test]
async fn a_blob_the_device_cannot_read_is_quarantined() {
    let temp = TempStore::open().await;
    let address = address_of(b"on a bad sector");
    temp.store
        .put(&address, b"on a bad sector")
        .await
        .expect("put");
    *temp
        .store
        .fail_read
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = true;

    let found = temp
        .store
        .recheck(&address, Timestamp::UNIX_EPOCH)
        .await
        .expect("recheck");
    assert!(
        matches!(found, crate::blob::Recheck::Unreadable { .. }),
        "{found:?}"
    );
    assert_eq!(temp.store.stat(&address).await.expect("stat"), None);
    let held = temp.store.quarantined().await.expect("listing");
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].reason.code, crate::blob::UNREADABLE);
}

/// Bytes stored while the old ones were being condemned were hashed on the way in and may already
/// be attested, so however the two interleave they are what the address holds afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn condemning_old_bytes_never_takes_the_ones_that_replaced_them() {
    let temp = TempStore::open().await;
    let address = address_of(b"good");
    for round in 0..200 {
        std::fs::write(blob_path(&temp.root, &address), b"rot").unwrap_or_else(|_| {
            // The last round's shard was pruned.
            std::fs::create_dir_all(shard_dir(&temp.root, &address)).expect("a shard");
            std::fs::write(blob_path(&temp.root, &address), b"rot").expect("damage");
        });
        let (condemned, stored) = tokio::join!(
            temp.store.recheck(&address, Timestamp::UNIX_EPOCH),
            temp.store.put(&address, b"good"),
        );
        // A shard pruned under a write fails the write, which its caller retries.
        if stored.is_err() {
            continue;
        }
        condemned.expect("recheck");
        assert_eq!(
            temp.store.read_at(&address, 0, 8).await.expect("read"),
            Some(b"good".to_vec()),
            "round {round}"
        );
    }
}

/// The measurement #1244 asks for: a 1 GiB upload written chunk by chunk through the store, which
/// flushes each, and the same writes with one flush at the end. Prints; asserts nothing.
///
/// Run it on the disk in question, which `/tmp` often is not:
/// `CAPSULE_MEASURE_DIR=/srv/blobs cargo test --release -p capsule-server --lib -- --ignored
/// --nocapture measure_the_flush_of_each_chunk`.
#[tokio::test]
#[ignore = "a measurement, not a check"]
async fn measure_the_flush_of_each_chunk() {
    use std::time::Instant;

    use tokio::io::AsyncWriteExt as _;

    const MIB: usize = 1024 * 1024;
    let dir = std::env::var_os("CAPSULE_MEASURE_DIR").expect("CAPSULE_MEASURE_DIR names a disk");
    let root = tempfile::tempdir_in(dir).expect("a directory on that disk");
    let store = FilesystemBlobStore::open(root.path())
        .await
        .expect("a store");
    for (total, chunk) in [
        (64 * MIB, 64 * 1024),
        (1024 * MIB, MIB),
        (1024 * MIB, 4 * MIB),
        (1024 * MIB, 16 * MIB),
    ] {
        let bytes = vec![0xA5_u8; chunk];
        let chunks = total / chunk;

        let upload = UploadId::new(format!("each-{chunk}"));
        store.begin(&upload).await.expect("a stage");
        let started = Instant::now();
        for n in 0..chunks {
            store
                .write_staged(&upload, (n * chunk) as u64, &bytes)
                .await
                .expect("a chunk");
        }
        let each = started.elapsed();
        store.abandon(&upload).await.expect("the stage goes");

        let path = root.path().join("one-flush");
        let started = Instant::now();
        let mut file = tokio::fs::File::create(&path).await.expect("a file");
        for _ in 0..chunks {
            file.write_all(&bytes).await.expect("a chunk");
            file.flush().await.expect("the write is handed over");
        }
        file.sync_all().await.expect("one flush");
        let once = started.elapsed();
        tokio::fs::remove_file(&path).await.expect("the file goes");

        let rate = |took: std::time::Duration| chunks as f64 / took.as_secs_f64();
        println!(
            "{chunks} chunks of {} KiB: {:.0}/s flushed each ({each:?}), {:.0}/s flushed once ({once:?})",
            chunk / 1024,
            rate(each),
            rate(once),
        );
    }
}
