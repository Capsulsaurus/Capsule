//! Pure reconciliation tests for the client-side halves of the sync doc's
//! Validation bullets: rewind
//! rejection, and the client-side of cursor authenticity (a validly-MAC'd but
//! *older* cursor is refused by the high-water mark). No network — the
//! anti-rewind contract is exercised entirely through [`SyncState::apply_page`].
//!
//! The wire round-trip (opaque cursor, high-water anti-rewind against the real
//! served feed) is covered by the real-server integration test in
//! `capsule-api/sync/src/tests/sdk_client.rs`.

#![allow(clippy::unwrap_used)]

use super::*;

fn album(tag: u8) -> Vec<u8> {
    vec![tag; 8]
}

fn entry(album_id: &[u8], sync_seq: u64, protocol: &str) -> FeedEntry {
    FeedEntry {
        album_id: album_id.to_vec(),
        sync_seq,
        protocol_version: protocol.to_string(),
        kind: ChangeKind::Created,
        asset_id: vec![0xaa; 8],
        manifest_cbor: vec![0xa0],
        metadata_blob: Vec::new(),
        blobs: BlobManifest::default(),
        derivative_manifests: Vec::new(),
        original_held: true,
        purged: false,
        retention_secs: None,
        changed_at: "1970-01-01T00:00:00Z".to_string(),
    }
}

fn page(entries: Vec<FeedEntry>, cursor_tag: u8) -> SyncPage {
    SyncPage {
        entries,
        next_cursor: SyncCursor::from_bytes(vec![cursor_tag; 41]),
        has_more: false,
        sync_epoch: 0,
    }
}

/// The feed's `protocol_version` is a word nobody signed. Whatever it says, it stops neither its own
/// entry nor the others on the page: the record's signed date is what holds an entry.
#[test]
fn an_unsigned_protocol_date_stops_nothing() {
    let a = album(1);
    let mut state = SyncState::new();
    let entries = vec![
        entry(&a, 1, "2026-05-31"),
        entry(&a, 2, "2999-01-01"),
        entry(&a, 3, "not a date"),
    ];
    state
        .apply_page(&page(entries, 0x10))
        .expect("the page applies");
    assert_eq!(state.high_water(&a), Some(3));
}

/// **Sync feed rewind rejection.** After applying a page that advances the
/// per-album high-water mark, a later page whose `sync_seq` regresses is surfaced,
/// not applied — and the state is left untouched.
#[test]
fn regressing_sync_seq_is_surfaced_not_applied() {
    let a = album(4);
    let mut state = SyncState::new();
    state
        .apply_page(&page(
            vec![
                entry(&a, 1, "2026-05-31"),
                entry(&a, 2, "2026-05-31"),
                entry(&a, 3, "2026-05-31"),
            ],
            0x40,
        ))
        .expect("initial page applies");
    assert_eq!(state.high_water(&a), Some(3));
    let cursor_after = state.cursor().clone();

    // A page whose sequences regress against the high-water mark (3).
    let rewind = page(
        vec![entry(&a, 2, "2026-05-31"), entry(&a, 3, "2026-05-31")],
        0x41,
    );
    let err = state.apply_page(&rewind).unwrap_err();
    assert!(matches!(
        err,
        SyncError::Rewind {
            entry_seq: 2,
            high_water: 3,
            ..
        }
    ));
    // State unchanged: high-water still 3, cursor not advanced to the rewind page.
    assert_eq!(state.high_water(&a), Some(3));
    assert_eq!(state.cursor(), &cursor_after);
}

/// **Sync cursor authenticity (client-side).** A malicious server can hand back
/// one of its own *older*, validly-MAC'd cursors; the page it yields replays
/// already-seen sequences, and the client's per-album high-water mark refuses the
/// rewind even though the cursor itself is authentic.
#[test]
fn older_valid_cursor_is_refused_by_the_high_water_mark() {
    let a = album(5);
    let mut state = SyncState::new();

    // Client advances through two pages (seqs 1..=4).
    state
        .apply_page(&page(
            vec![entry(&a, 1, "2026-05-31"), entry(&a, 2, "2026-05-31")],
            0x50,
        ))
        .unwrap();
    state
        .apply_page(&page(
            vec![entry(&a, 3, "2026-05-31"), entry(&a, 4, "2026-05-31")],
            0x51,
        ))
        .unwrap();
    assert_eq!(state.high_water(&a), Some(4));

    // The server replays the FIRST page's authentic cursor → seqs 1,2 again.
    let replay = page(
        vec![entry(&a, 1, "2026-05-31"), entry(&a, 2, "2026-05-31")],
        0x50,
    );
    let err = state.apply_page(&replay).unwrap_err();
    assert!(matches!(err, SyncError::Rewind { high_water: 4, .. }));
    assert_eq!(state.high_water(&a), Some(4));
}

/// Within a single page, per-album `sync_seq` must strictly increase; a
/// non-increasing pair inside one page is rejected.
#[test]
fn within_page_non_monotonic_is_rejected() {
    let a = album(6);
    let mut state = SyncState::new();
    let err = state
        .apply_page(&page(
            vec![
                entry(&a, 5, "2026-05-31"),
                entry(&a, 5, "2026-05-31"), // equal ⇒ not strictly increasing
            ],
            0x60,
        ))
        .unwrap_err();
    assert!(matches!(err, SyncError::Rewind { entry_seq: 5, .. }));
    assert_eq!(state.high_water(&a), None);
}

/// Distinct albums keep independent high-water marks: a low `sync_seq` in album B
/// is fine even after album A advanced far, and the cursor round-trips.
#[test]
fn per_album_high_water_is_independent_and_cursor_round_trips() {
    let a = album(7);
    let b = album(8);
    let mut state = SyncState::new();
    state
        .apply_page(&page(
            vec![
                entry(&a, 1, "2026-05-31"),
                entry(&a, 2, "2026-05-31"),
                entry(&b, 1, "2026-05-31"),
            ],
            0x70,
        ))
        .unwrap();
    assert_eq!(state.high_water(&a), Some(2));
    assert_eq!(state.high_water(&b), Some(1));

    // The cursor advanced to the page's next_cursor and is handed back verbatim.
    assert_eq!(state.cursor().as_bytes(), &[0x70u8; 41]);

    // Album B advancing does not require album A to move.
    state
        .apply_page(&page(vec![entry(&b, 2, "2026-05-31")], 0x71))
        .unwrap();
    assert_eq!(state.high_water(&a), Some(2));
    assert_eq!(state.high_water(&b), Some(2));
    assert_eq!(state.cursor().as_bytes(), &[0x71u8; 41]);
}

/// **Persistence round-trip.** A state advanced by a page is torn
/// down to its persistable parts (cursor + per-album high-water marks) and
/// rehydrated through [`SyncState::restore`]; the restored state enforces the same
/// anti-rewind floor — an older authentic cursor's page is still refused — proving
/// the high-water mark survives a process restart, not just an in-memory run.
#[test]
fn restore_rehydrates_cursor_and_high_water_and_still_refuses_rewind() {
    let a = album(9);
    let b = album(10);
    let mut state = SyncState::new();
    state
        .apply_page(&page(
            vec![
                entry(&a, 1, "2026-05-31"),
                entry(&a, 2, "2026-05-31"),
                entry(&b, 5, "2026-05-31"),
            ],
            0x90,
        ))
        .unwrap();

    // Snapshot exactly what a client persists to its durable store.
    let cursor = state.cursor().clone();
    let marks: Vec<(Vec<u8>, u64)> = state
        .high_water_marks()
        .map(|(album, seq)| (album.to_vec(), seq))
        .collect();

    // Rehydrate as if on the next `capsule sync` run.
    let mut restored = SyncState::restore(cursor, marks);
    assert_eq!(restored.cursor().as_bytes(), &[0x90u8; 41]);
    assert_eq!(restored.high_water(&a), Some(2));
    assert_eq!(restored.high_water(&b), Some(5));

    // The restored high-water mark refuses a replayed older page (anti-rewind).
    let err = restored
        .apply_page(&page(vec![entry(&a, 1, "2026-05-31")], 0x91))
        .unwrap_err();
    assert!(matches!(err, SyncError::Rewind { high_water: 2, .. }));
    // A genuine forward entry still applies and advances the mark + cursor.
    restored
        .apply_page(&page(vec![entry(&a, 3, "2026-05-31")], 0x92))
        .unwrap();
    assert_eq!(restored.high_water(&a), Some(3));
    assert_eq!(restored.cursor().as_bytes(), &[0x92u8; 41]);
}

// ─── Wire decoding: derivative manifests (#556) ──────────────────────────────

/// A wire entry as the server renders it, with `extra` merged in.
fn wire_entry(extra: serde_json::Value) -> rest::types::SyncEntry {
    let mut entry = serde_json::json!({
        "asset_id": "asset",
        "album_id": "album",
        "protocol_version": "2026-05-31",
        "sync_seq": 1,
        "change": "created",
        "manifest_cbor": BASE64.encode([0xa0]),
        "metadata_blob": "metadata",
        "blobs": [{ "role": "derivative", "hash": "thumb", "size": 8 }],
        "original_held": false,
        "changed_at": "1970-01-01T00:00:00Z",
    });
    for (key, value) in extra.as_object().unwrap() {
        entry[key] = value.clone();
    }
    serde_json::from_value(entry).unwrap()
}

/// Each inlined manifest decodes to its exact bytes, in the order the server sent them.
#[test]
fn derivative_manifests_decode_to_their_exact_bytes() {
    let thumbnail = b"signed thumbnail manifest".to_vec();
    let preview = b"signed preview manifest".to_vec();
    let decoded = decode_entry(wire_entry(serde_json::json!({
        "derivative_manifests": [BASE64.encode(&thumbnail), BASE64.encode(&preview)],
    })))
    .unwrap();
    assert_eq!(decoded.derivative_manifests, vec![thumbnail, preview]);
    assert_eq!(
        decoded.blobs.derivatives.len(),
        1,
        "the blob list is unchanged"
    );
}

/// A server that predates the field sends no key, and that is an asset with no manifests yet,
/// not a malformed entry — native clients stay lenient across versions.
#[test]
fn an_entry_without_derivative_manifests_decodes_to_none() {
    let decoded = decode_entry(wire_entry(serde_json::json!({}))).unwrap();
    assert!(decoded.derivative_manifests.is_empty());
}

// ─── Wire decoding: the purge signal (#885) ──────────────────────────────────

/// A purged tombstone decodes with its signal set.
#[test]
fn a_purged_tombstone_decodes_with_the_signal() {
    let decoded = decode_entry(wire_entry(serde_json::json!({
        "change": "deleted",
        "manifest_cbor": null,
        "purged": true,
    })))
    .unwrap();
    assert_eq!(decoded.kind, ChangeKind::Deleted);
    assert!(decoded.purged);
    assert!(decoded.manifest_cbor.is_empty());
}

/// A server that predates the signal sends no key, and that is no purge: the tombstone behaves
/// as it did before the signal existed.
#[test]
fn a_tombstone_without_the_signal_is_not_purged() {
    let decoded = decode_entry(wire_entry(serde_json::json!({
        "change": "deleted",
        "manifest_cbor": null,
    })))
    .unwrap();
    assert!(!decoded.purged);
}

/// The signal means something only on a tombstone; a live entry carrying it is not purged.
#[test]
fn the_signal_on_a_live_entry_is_ignored() {
    let decoded = decode_entry(wire_entry(serde_json::json!({ "purged": true }))).unwrap();
    assert_eq!(decoded.kind, ChangeKind::Created);
    assert!(!decoded.purged);
}

// ─── Wire decoding: what a restore needs (#1192) ─────────────────────────────

/// A tombstone in trash names its live metadata blob and its original, and both decode as they
/// do on a live entry: they are what a device that first sees the asset at its delete fetches,
/// with the records before it, to adopt the asset and restore it.
#[test]
fn a_tombstone_in_trash_decodes_the_blobs_a_restore_needs() {
    let decoded = decode_entry(wire_entry(serde_json::json!({
        "change": "deleted",
        "metadata_blob": "live-metadata",
        "blobs": [{ "role": "original", "hash": "original", "size": 4096 }],
        "original_held": true,
    })))
    .unwrap();
    assert_eq!(decoded.kind, ChangeKind::Deleted);
    assert!(!decoded.purged);
    assert_eq!(decoded.metadata_blob, b"live-metadata");
    assert_eq!(
        decoded.blobs.original,
        Some(BlobRef {
            ciphertext_hash: "original".into(),
            role: "original".into(),
            size: 4096,
        })
    );
    assert!(decoded.blobs.derivatives.is_empty());
    assert!(decoded.original_held);
}

/// A server that predates naming them sends a tombstone with none, which decodes to a delete
/// carrying no blob to fetch rather than to a malformed entry.
#[test]
fn a_tombstone_naming_no_blob_decodes_to_none() {
    let decoded = decode_entry(wire_entry(serde_json::json!({
        "change": "deleted",
        "metadata_blob": null,
        "blobs": [],
    })))
    .unwrap();
    assert!(decoded.metadata_blob.is_empty());
    assert_eq!(decoded.blobs, BlobManifest::default());
    assert!(!decoded.original_held);
}

// ─── Sync epoch (#697) ───────────────────────────────────────────────────────

/// A stale cursor is recognised by its code, and nothing else is.
#[test]
fn a_stale_cursor_is_recognised_by_its_code() {
    let stale = SyncError::Rejected {
        code: Some(error_codes::SYNC_CURSOR_STALE.to_owned()),
        message: String::new(),
    };
    assert!(stale.is_stale_cursor());
    let invalid = SyncError::Rejected {
        code: Some(error_codes::SYNC_CURSOR_INVALID.to_owned()),
        message: String::new(),
    };
    assert!(!invalid.is_stale_cursor());
    assert!(!SyncError::Transport("down".to_owned()).is_stale_cursor());
}

/// After an epoch change the client starts from zero with no floor, so the rebuilt numbering —
/// which may sit below the marks it held — applies rather than reading as a rewind.
#[test]
fn a_resync_to_a_higher_epoch_drops_the_cursor_and_the_marks() {
    let a = album(11);
    let mut state = SyncState::new();
    state
        .apply_page(&page(vec![entry(&a, 9, "2026-05-31")], 0x40))
        .unwrap();
    assert_eq!(state.high_water(&a), Some(9));
    assert_eq!(state.epoch(), Some(0));

    state.begin_resync(1).unwrap();
    assert!(state.cursor().is_start());
    assert_eq!(state.high_water(&a), None);
    assert_eq!(state.epoch(), Some(1));

    // The rebuilt library numbers the same asset lower; it applies and becomes the new floor.
    let rebuilt = |seq, tag| SyncPage {
        sync_epoch: 1,
        ..page(vec![entry(&a, seq, "2026-05-31")], tag)
    };
    state.apply_page(&rebuilt(4, 0x41)).unwrap();
    assert_eq!(state.high_water(&a), Some(4));
    let err = state.apply_page(&rebuilt(3, 0x42)).unwrap_err();
    assert!(
        matches!(err, SyncError::Rewind { high_water: 4, .. }),
        "the anti-rewind layer is re-established from the new epoch's first page"
    );
}

/// A resync to an epoch that does not increase resets nothing: the marks still refuse an older
/// number, whatever the server answered.
#[test]
fn an_epoch_that_does_not_increase_resets_nothing() {
    let a = album(21);
    let mut state = SyncState::new();
    let at = |epoch, seq, tag| SyncPage {
        sync_epoch: epoch,
        ..page(vec![entry(&a, seq, "2026-05-31")], tag)
    };
    state.apply_page(&at(3, 9, 0x40)).unwrap();
    for served in [0, 2, 3] {
        assert!(matches!(
            state.begin_resync(served),
            Err(SyncError::EpochNotAdvanced { held: 3, .. })
        ));
    }
    assert_eq!(state.high_water(&a), Some(9));
    assert!(matches!(
        state.apply_page(&at(3, 3, 0x41)),
        Err(SyncError::Rewind { .. })
    ));
    // A page of an earlier epoch is refused, and one of a later epoch asks for the resync.
    assert!(matches!(
        state.apply_page(&at(2, 10, 0x41)),
        Err(SyncError::EpochNotAdvanced { held: 3, served: 2 })
    ));
    let ahead = state.apply_page(&at(4, 10, 0x41)).unwrap_err();
    assert!(ahead.is_stale_cursor(), "{ahead:?}");
    assert_eq!(state.high_water(&a), Some(9));
    assert_eq!(state.cursor().as_bytes(), &[0x40; 41]);
    // And the epoch a client persisted is the one it is held to after a restart.
    let mut restored = SyncState::restore(state.cursor().clone(), []).in_epoch(Some(3));
    assert!(restored.begin_resync(3).is_err());
}

/// A manifest that is not base64 is a server that cannot be talked to, as for `manifest_cbor`.
#[test]
fn a_derivative_manifest_that_is_not_base64_is_malformed() {
    let refused = decode_entry(wire_entry(serde_json::json!({
        "derivative_manifests": ["not base64!"],
    })));
    assert!(matches!(refused, Err(SyncError::MalformedManifest(_))));
}

/// **The protocol window (issue #674).** A feed pull is a read: it is served whatever window
/// the server advertises, and the window it carried is latched, so the next write to that
/// origin is judged against it.
#[tokio::test]
async fn a_feed_pull_is_served_and_latches_the_window() {
    let server = crate::testmock::MockServer::start(|_req| {
        crate::testmock::MockResponse::new(200, "OK")
            .header("X-Capsule-Protocol-Min", "2026-01-01")
            .header("X-Capsule-Protocol-Max", "2099-12-31")
            .header("X-Capsule-Min-Client-Build", "999.0.0")
            .json_body(r#"{"entries":[],"next_cursor":"c1","has_more":false}"#)
    })
    .await;
    let consumer = SyncConsumer::with_static_token(&server.base_url(), "test-token").unwrap();
    let page = consumer.pull(&SyncCursor::start(), 10).await.unwrap();
    assert!(page.entries.is_empty(), "the read is served");

    let origin = reqwest::Url::parse(&server.base_url()).unwrap();
    let latched = crate::net::negotiation::advertised(&origin).expect("the window was latched");
    assert_eq!(latched.min_client_build.as_deref(), Some("999.0.0"));
    assert_eq!(
        crate::net::negotiation::upgrade_required_for(&origin).map(|refusal| refusal.reason),
        Some(crate::net::negotiation::UpgradeReason::BuildBelowFloor)
    );
}

/// **An unreachable server is backed off and retried.** The generated taxonomy files a refused
/// connection under `Transport`, which the feed's retry engine treats as transient, so a pull
/// rides out a server that is briefly not listening within its interactive budget rather than
/// failing on the first refusal.
#[tokio::test]
async fn a_refused_connection_is_retried_as_transient() {
    // Bind, read the port, then drop the listener: the address is now certain to refuse.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    crate::net::negotiation::forget_addr(listener.local_addr().unwrap());
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let consumer =
        SyncConsumer::with_static_token(&format!("http://{addr}"), "test-token").unwrap();

    let error = consumer
        .call(&SyncCursor::start(), 10, None, None)
        .await
        .expect_err("nothing is listening there");
    assert!(
        matches!(error, rest::Error::Transport(_)),
        "a refused connection is a transport failure, got {error:?}"
    );
    assert!(is_transient(&error), "and one the feed retries");
}

// ─── Provenance history ──────────────────────────────────────────────────────

/// A blob source holding a set of blobs at their addresses, answering `404` for any other, and
/// counting what it was asked for.
struct Blobs {
    held: HashMap<String, Vec<u8>>,
    asked: std::sync::Mutex<Vec<String>>,
}

impl Blobs {
    fn new(blobs: impl IntoIterator<Item = Vec<u8>>) -> Self {
        Self {
            held: blobs
                .into_iter()
                .map(|bytes| {
                    (
                        capsule_core::crypto::hash::hash_bytes(&bytes).to_hex(),
                        bytes,
                    )
                })
                .collect(),
            asked: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

impl crate::fetch::BlobSource for Blobs {
    async fn get_range(
        &self,
        hash: &str,
        start: u64,
        _max_len: Option<u64>,
    ) -> crate::fetch::RangeOutcome {
        self.asked.lock().unwrap().push(hash.to_owned());
        match self.held.get(hash) {
            Some(bytes) => crate::fetch::RangeOutcome::Complete {
                bytes: bytes[usize::try_from(start).unwrap().min(bytes.len())..].to_vec(),
            },
            None => crate::fetch::RangeOutcome::Status {
                status: 404,
                code: None,
            },
        }
    }
}

/// A real asset's chain: created, edited twice and deleted, each record its canonical CBOR,
/// oldest first. The library is returned so it outlives the bytes' borrow-free contents.
fn real_chain() -> (tempfile::TempDir, Vec<Vec<u8>>) {
    chain_after_edits(0)
}

/// [`real_chain`] with `edits` more edits before its two tags.
fn chain_after_edits(edits: usize) -> (tempfile::TempDir, Vec<Vec<u8>>) {
    use capsule_library::lifecycle::Workspace;

    let dir = tempfile::TempDir::new().unwrap();
    let lib = dir.path().join("library");
    std::fs::create_dir_all(&lib).unwrap();
    let src = dir.path().join("photo.jpg");
    std::fs::write(&src, b"\xFF\xD8\xFF a chain walked back to its create").unwrap();
    let fast = capsule_core::crypto::primitives::Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let mut ws = Workspace::create_with_params(&lib, b"passphrase", fast).unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Imports").unwrap();
    let asset = ws.import_asset(album, &src).unwrap();
    for n in 0..edits {
        ws.set_caption(&asset, &n.to_string()).unwrap();
    }
    ws.tag_add(&asset, "dusk").unwrap();
    ws.tag_add(&asset, "night").unwrap();
    ws.soft_delete(&asset, 30).unwrap();
    let records = ws
        .asset(&asset)
        .unwrap()
        .chain
        .records()
        .iter()
        .map(|record| capsule_core::cbor::to_canonical_vec(record).unwrap())
        .collect();
    (dir, records)
}

fn fetcher() -> crate::fetch::RangedFetcher {
    crate::fetch::RangedFetcher::new(crate::net::ConnectionClass::Unmetered)
}

/// The walk follows each record's link back to the create and hands the records before the
/// head over oldest first, byte for byte as the server holds them, asking for each once.
#[tokio::test]
async fn the_history_walk_follows_the_links_back_to_the_create() {
    let (_lib, chain) = real_chain();
    let (head, before) = chain.split_last().unwrap();
    let source = Blobs::new(chain.clone());

    let history = fetch_history(&fetcher(), &source, head).await.unwrap();
    assert_eq!(history, before.to_vec());
    assert_eq!(source.asked().len(), before.len(), "{:?}", source.asked());
}

/// A create is its own start: nothing to walk, and nothing asked for.
#[tokio::test]
async fn a_create_has_no_history_to_fetch() {
    let (_lib, chain) = real_chain();
    let source = Blobs::new(chain.clone());
    let history = fetch_history(&fetcher(), &source, &chain[0]).await.unwrap();
    assert!(history.is_empty());
    assert!(source.asked().is_empty());
}

/// A record the server will not serve stops the walk and names the link it could not follow.
#[tokio::test]
async fn a_record_the_server_refuses_stops_the_walk_at_its_link() {
    let (_lib, chain) = real_chain();
    let missing = capsule_core::crypto::hash::hash_bytes(&chain[1]).to_hex();
    let source = Blobs::new([chain[0].clone(), chain[2].clone()]);
    match fetch_history(&fetcher(), &source, &chain[3]).await {
        Err(HistoryError::Fetch { hash, source }) => {
            assert_eq!(hash, missing);
            assert!(source.is_permanent(), "{source:?}");
        }
        other => panic!("{other:?}"),
    }
}

/// `404` and `410` are the server's word that a record is gone. A refusal that may pass, such as a
/// membership that is not there now, is not, and neither is a chain that does not decode.
#[test]
fn only_a_missing_record_is_gone() {
    use crate::fetch::FetchError;

    let fetch = |source| HistoryError::Fetch {
        hash: "a record".to_owned(),
        source,
    };
    assert!(fetch(FetchError::Gone).is_gone());
    for passing in [
        FetchError::AuthorizationChanged { code: None },
        FetchError::Transient("the connection dropped".to_owned()),
        FetchError::PendingUpload,
    ] {
        assert!(!fetch(passing).is_gone());
    }
    assert!(!HistoryError::Unbound.is_gone());
}

/// A record of a newer version is not a damaged one: it is named with what of it is newer, whether
/// it is the head or a record on the way.
#[tokio::test]
async fn a_newer_versions_record_is_not_a_damaged_one() {
    use capsule_core::crypto::provenance::{NewerVersion, ProvenanceRecord};

    let (_lib, chain) = real_chain();
    let mut newer = chain[1].clone();
    // The record's own version is a small integer, and its manifest's, under the same key, is text.
    let key = b"\x67version";
    let at = (0..newer.len() - key.len())
        .find(|at| newer[*at..].starts_with(key) && newer[at + key.len()] < 0x18)
        .expect("the record names its version");
    newer[at + key.len()] = 0x17;
    let address = capsule_core::crypto::hash::hash_bytes(&newer);

    match fetch_history(&fetcher(), &Blobs::new([]), &newer).await {
        Err(HistoryError::Newer { hash, newer }) => {
            assert_eq!((hash.as_str(), newer), ("head", NewerVersion::Record(0x17)));
        }
        other => panic!("{other:?}"),
    }
    let mut head = ProvenanceRecord::decode(&chain[2]).unwrap();
    head.manifest.core.prior_provenance_hash = Some(address);
    let head = capsule_core::cbor::to_canonical_vec(&head).unwrap();
    match fetch_history(&fetcher(), &Blobs::new([newer]), &head).await {
        Err(HistoryError::Newer { hash, .. }) => assert_eq!(hash, address.to_hex()),
        other => panic!("{other:?}"),
    }
}

/// Bytes that are not the record a link names are refused by the fetch's content check, and a
/// head that is not a record is refused before anything is fetched.
#[tokio::test]
async fn what_is_not_the_named_record_is_refused() {
    let (_lib, chain) = real_chain();
    let wanted = capsule_core::crypto::hash::hash_bytes(&chain[2]).to_hex();
    let mut source = Blobs::new(chain.clone());
    source.held.insert(wanted.clone(), chain[0].clone());
    match fetch_history(&fetcher(), &source, &chain[3]).await {
        Err(HistoryError::Fetch {
            hash,
            source: crate::fetch::FetchError::IntegrityFailed { .. },
        }) => assert_eq!(hash, wanted),
        other => panic!("{other:?}"),
    }

    let source = Blobs::new(chain);
    match fetch_history(&fetcher(), &source, b"not a record").await {
        Err(HistoryError::Malformed { hash, .. }) => assert_eq!(hash, "head"),
        other => panic!("{other:?}"),
    }
    assert!(source.asked().is_empty());
}

fn core_of(bytes: &[u8]) -> capsule_core::crypto::provenance::ManifestCore {
    capsule_core::crypto::provenance::ProvenanceRecord::decode(bytes)
        .unwrap()
        .manifest
        .core
}

/// A delete binds no metadata blob, so the live one is the newest record before it that binds
/// one (the second edit's, not the create's), and the original is the one the delete commits
/// to, sized to its exact ciphertext.
#[test]
fn a_delete_names_the_newest_bound_metadata_blob_and_its_original() {
    let (_lib, chain) = real_chain();
    let (head, before) = chain.split_last().unwrap();

    let sources = history_sources(head, before).unwrap();
    let delete = core_of(head);
    assert_eq!(delete.metadata_blob_hash, None, "a delete binds none");
    assert_eq!(
        Some(sources.metadata_blob_hash),
        core_of(&chain[2]).metadata_blob_hash
    );
    assert_ne!(
        Some(sources.metadata_blob_hash),
        core_of(&chain[0]).metadata_blob_hash,
        "the create's blob is superseded"
    );
    assert_eq!(sources.original_hash, delete.ciphertext_hash);
    assert_eq!(
        sources.original_size,
        capsule_core::crypto::encryption::ciphertext_len(delete.plaintext_size)
    );
}

/// A head that binds a metadata blob names its own and reads none of its history; a create
/// needs none.
#[test]
fn a_head_that_binds_a_metadata_blob_names_its_own() {
    let (_lib, chain) = real_chain();
    let sources = history_sources(&chain[2], &[b"not a record".to_vec()]).unwrap();
    assert_eq!(
        Some(sources.metadata_blob_hash),
        core_of(&chain[2]).metadata_blob_hash
    );
    let create = history_sources(&chain[0], &[]).unwrap();
    assert_eq!(
        Some(create.metadata_blob_hash),
        core_of(&chain[0]).metadata_blob_hash
    );
}

/// A delete with no history binds nothing, and bytes that are not a record are named by where
/// they sit.
#[test]
fn an_unbound_or_malformed_chain_names_no_sources() {
    let (_lib, chain) = real_chain();
    assert!(matches!(
        history_sources(&chain[3], &[]),
        Err(HistoryError::Unbound)
    ));
    match history_sources(&chain[3], &[chain[0].clone(), b"not a record".to_vec()]) {
        Err(HistoryError::Malformed { hash, .. }) => assert_eq!(hash, "history[1]"),
        other => panic!("{other:?}"),
    }
    match history_sources(b"not a record", &chain[..3]) {
        Err(HistoryError::Malformed { hash, .. }) => assert_eq!(hash, "head"),
        other => panic!("{other:?}"),
    }
}

/// A delete is over when the server receives it only when it asks for no time: a window that is
/// days long is open however late it arrives. A record that is not a delete has no window.
#[test]
fn a_delete_is_over_on_receipt_only_when_it_asks_for_no_time() {
    let (_lib, chain) = real_chain();
    let received = "2999-01-01T00:00:00Z".parse().unwrap();
    for record in &chain {
        assert!(!retention_closed(record, received).unwrap());
    }
    let mut purge = capsule_core::crypto::provenance::ProvenanceRecord::decode(&chain[3]).unwrap();
    let core = &mut purge.manifest.core;
    core.retention_until = Some(core.timestamp.clone());
    let purge = capsule_core::cbor::to_canonical_vec(&purge).unwrap();
    assert!(retention_closed(&purge, received).unwrap());
}

/// The deadline is counted from the server's receipt, and a tombstone with no length, or one whose
/// receipt cannot be read, has none.
#[test]
fn a_trash_deadline_is_the_receipt_and_the_length() {
    let deleted = FeedEntry {
        kind: ChangeKind::Deleted,
        changed_at: "2026-10-01T00:00:00Z".to_owned(),
        retention_secs: Some(90),
        ..entry(&album(31), 1, "2026-05-31")
    };
    let until = "2026-10-01T00:01:30Z".parse().unwrap();
    assert_eq!(deleted.trash_deadline(), Some(until));
    let endless = FeedEntry {
        retention_secs: None,
        ..deleted.clone()
    };
    assert_eq!(endless.trash_deadline(), None);
    let unread = FeedEntry {
        changed_at: "soon".to_owned(),
        ..deleted
    };
    assert_eq!(unread.trash_deadline(), None);
}

/// A head that is not a record is named as the head, as the history walk names it.
#[test]
fn a_malformed_head_has_no_window_to_judge() {
    match retention_closed(b"not a record", jiff::Timestamp::UNIX_EPOCH) {
        Err(HistoryError::Malformed { hash, .. }) => assert_eq!(hash, "head"),
        other => panic!("{other:?}"),
    }
}

/// An entry serving `record` of the chain's asset.
fn serving(record: &[u8], kind: ChangeKind) -> FeedEntry {
    let asset = capsule_core::crypto::provenance::ProvenanceRecord::decode(record)
        .unwrap()
        .asset_id;
    FeedEntry {
        asset_id: asset.to_string().into_bytes(),
        manifest_cbor: record.to_vec(),
        kind,
        ..entry(&album(31), 1, "2026-05-31")
    }
}

fn held_at(record: &[u8], deleted: bool) -> HeldHead {
    HeldHead {
        hash: capsule_core::crypto::hash::hash_bytes(record),
        deleted,
    }
}

/// Across a resync the chain orders what the numbers no longer do: the held head is a no-op, a
/// record naming it applies, and everything else is unproven, an older record above all.
#[test]
fn a_resynced_entry_is_judged_by_its_chain() {
    let (_lib, chain) = real_chain();
    let [create, edit, again, delete] = &chain[..] else {
        panic!("a chain of four");
    };
    let held = held_at(edit, false);
    let judge = |held: &HeldHead, entry: &FeedEntry| continuity(Some(held), entry);
    let updated = |record| serving(record, ChangeKind::Updated);

    assert_eq!(continuity(None, &updated(create)), Continuity::New);
    assert_eq!(judge(&held, &updated(edit)), Continuity::Same);
    assert_eq!(judge(&held, &updated(again)), Continuity::Extends);
    assert_eq!(judge(&held, &updated(create)), Continuity::Unproven);
    let deleted = serving(delete, ChangeKind::Deleted);
    assert_eq!(
        judge(&held, &deleted),
        Continuity::Unproven,
        "two records on"
    );
    assert_eq!(judge(&held_at(again, false), &deleted), Continuity::Extends);

    // A held delete: an older record is unproven, and the head it was landed beside does not
    // bring the asset back by being served as live.
    let gone = held_at(delete, true);
    assert_eq!(judge(&gone, &updated(create)), Continuity::Unproven);
    assert_eq!(judge(&gone, &deleted), Continuity::Same);
    assert_eq!(
        judge(&held_at(edit, true), &updated(edit)),
        Continuity::Unproven
    );

    // A purge carries no record: it ends what is deleted here and takes back nothing live.
    let purge = FeedEntry {
        manifest_cbor: Vec::new(),
        purged: true,
        ..deleted.clone()
    };
    assert_eq!(judge(&gone, &purge), Continuity::Extends);
    assert_eq!(judge(&held, &purge), Continuity::Unproven);
    let bare = FeedEntry {
        purged: false,
        ..purge
    };
    assert_eq!(judge(&gone, &bare), Continuity::Unproven);

    // Another asset's record under this asset's id serves no head at all.
    let mut foreign = updated(again);
    foreign.asset_id = b"018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e09".to_vec();
    assert_eq!(served_head(&foreign), None);
    assert_eq!(judge(&held, &foreign), Continuity::Unproven);
}

/// Records between the held head and a resynced entry are walked; a chain that does not hold the
/// head, or cannot be walked, proves nothing.
#[tokio::test]
async fn a_longer_stretch_is_proven_by_walking_it() {
    let (_lib, chain) = real_chain();
    let (_other, other) = real_chain();
    let deleted = serving(&chain[3], ChangeKind::Deleted);
    let source = Blobs::new(chain.clone());
    assert!(matches!(
        descends(&fetcher(), &source, &held_at(&chain[0], false), &deleted).await,
        Ok(true)
    ));
    assert!(matches!(
        descends(&fetcher(), &source, &held_at(&other[1], false), &deleted).await,
        Ok(false)
    ));
    // The entry's own head is not its ancestor.
    assert!(matches!(
        descends(&fetcher(), &source, &held_at(&chain[3], true), &deleted).await,
        Ok(false)
    ));
    let broken = Blobs::new([chain[0].clone()]);
    assert!(
        descends(&fetcher(), &broken, &held_at(&chain[0], false), &deleted)
            .await
            .is_err()
    );
}

/// A server that let go of what a checkpoint stands for still serves the whole history, and a
/// reader held at one of those records is brought forward by it.
#[tokio::test]
async fn the_history_walk_steps_over_what_a_checkpoint_replaced() {
    let (_lib, chain) = chain_after_edits(65);
    let checkpoint = chain
        .iter()
        .position(|record| {
            let record = capsule_core::crypto::provenance::ProvenanceRecord::decode(record);
            record.unwrap().manifest.core.checkpoint.is_some()
        })
        .expect("a checkpoint");
    let served = [&chain[..1], &chain[checkpoint..]].concat();
    let (head, before) = served.split_last().unwrap();
    let source = Blobs::new(served.clone());
    let history = fetch_history(&fetcher(), &source, head).await.unwrap();
    assert_eq!(history, before.to_vec());

    let entry = serving(head, ChangeKind::Deleted);
    for held in [&chain[0], &chain[7], &chain[checkpoint]] {
        let held = held_at(held, false);
        assert!(descends(&fetcher(), &source, &held, &entry).await.unwrap());
    }
    let elsewhere = held_at(b"elsewhere", false);
    assert!(
        !descends(&fetcher(), &source, &elsewhere, &entry)
            .await
            .unwrap()
    );
}
