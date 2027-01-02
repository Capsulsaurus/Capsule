use std::collections::BTreeSet;

use capsule_app::sent::listed_at;
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::{AmkVersion, HybridSigningKey};
use capsule_core::crypto::primitives::{CRYPTO_SUITE_ID, PROTOCOL_VERSION};
use capsule_core::crypto::provenance::{ASSET_MANIFEST_VERSION, KeyMode, ManifestCore};
use capsule_sdk::sync::{BlobManifest, FeedEntry};
use rusqlite::Connection;

use super::*;
use crate::db::test_support::{TempDb, land_page, synced_rows, tombstone_row, tombstone_rows};
use crate::peering_state::load_tombstones;

/// A new database and its file, which has to outlive it.
async fn temp_db() -> (TempDb, LocalDb) {
    let file = TempDb::new();
    let db = file.connect().await;
    (file, db)
}

fn ts(text: &str) -> Timestamp {
    text.parse().expect("a timestamp")
}

/// The canonical CBOR of `asset`'s signed provenance record for `action`, naming `retention_until`.
fn record(asset: Uuid, action: Action, retention_until: Option<&str>) -> Vec<u8> {
    capsule_core::cbor::to_canonical_vec(&signed(core(asset, action, retention_until)))
        .expect("encodes")
}

fn signed(core: ManifestCore) -> ProvenanceRecord {
    let signer = HybridSigningKey::from_seed64(&[7; 64]);
    let (asset, prior) = (core.file_id, core.prior_provenance_hash);
    ProvenanceRecord::new(asset, core.sign(&signer, &signer).expect("signs"), prior)
}

fn core(asset: Uuid, action: Action, retention_until: Option<&str>) -> ManifestCore {
    ManifestCore {
        version: ASSET_MANIFEST_VERSION.into(),
        crypto_suite_id: CRYPTO_SUITE_ID,
        protocol_version: PROTOCOL_VERSION.into(),
        file_id: asset,
        album_id: Uuid::from_u128(0xA1),
        amk_version: AmkVersion(1),
        ciphertext_hash: Hash32([1; 32]),
        plaintext_size: 1,
        chunk_size: 1,
        nonce_prefix: [0; 7],
        key_commitment: Hash32([0; 32]),
        chunk_root: Hash32([0; 32]),
        key_mode: KeyMode::Derived,
        wrapped_file_key: None,
        key_epoch: None,
        sealed_epoch: None,
        departed: None,
        metadata_blob_hash: None,
        metadata_key_commitment: None,
        created_by_user: Uuid::from_u128(0xB1),
        created_by_device: Uuid::from_u128(0xD1),
        client_version: "t".into(),
        timestamp: "2026-01-01T00:00:00Z".into(),
        action,
        prior_provenance_hash: Some(Hash32([2; 32])),
        retention_until: retention_until.map(str::to_string),
        upgraded_from: None,
        checkpoint: None,
        unknown: Default::default(),
    }
}

/// A `Deleted` entry for `asset` carrying `manifest_cbor`, changed at `changed_at`.
fn delete(asset: Uuid, seq: u64, manifest_cbor: Vec<u8>, changed_at: &str) -> FeedEntry {
    FeedEntry {
        retention_secs: secs_after(changed_at, &manifest_cbor),
        manifest_cbor,
        changed_at: changed_at.to_string(),
        ..entry(b"album", asset.as_bytes(), seq, ChangeKind::Deleted)
    }
}

/// How long after `changed_at` the date the record signs is: what a server that received the delete
/// as it was signed says.
fn secs_after(changed_at: &str, manifest_cbor: &[u8]) -> Option<u64> {
    let record = ProvenanceRecord::decode(manifest_cbor).ok()?;
    let until: Timestamp = record.manifest.core.retention_until?.parse().ok()?;
    let left = until.duration_since(ts(changed_at));
    let secs = u64::try_from(left.as_secs()).unwrap_or(0);
    Some(secs + u64::from(left.subsec_nanos() > 0))
}

fn retention_stored(rows: &[SyncedAssetRow], asset: Uuid) -> Option<i64> {
    rows.iter()
        .find(|row| row.asset_id == encode_id(asset.as_bytes()))
        .expect("a row")
        .retention_until
}

fn entry(album: &[u8], asset: &[u8], seq: u64, kind: ChangeKind) -> FeedEntry {
    FeedEntry {
        album_id: album.to_vec(),
        sync_seq: seq,
        protocol_version: "2026-05-31".to_string(),
        kind,
        asset_id: asset.to_vec(),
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

/// Persisting a page and reloading the state round-trips the cursor and the
/// derived per-album high-water marks across a simulated process restart.
#[tokio::test]
async fn persist_then_reload_round_trips_cursor_and_high_water() {
    let (_file, db) = temp_db().await;
    let album_a = b"album-a".to_vec();
    let album_b = b"album-b".to_vec();

    // A fresh store starts at the sentinel with no high-water marks.
    let mut state = load_sync_state(&db).await.unwrap();
    assert!(state.cursor().is_start());

    let page1 = page(
        vec![
            entry(&album_a, b"a1", 1, ChangeKind::Created),
            entry(&album_a, b"a2", 2, ChangeKind::Created),
            entry(&album_b, b"b1", 7, ChangeKind::Created),
        ],
        0x11,
    );
    state.apply_page(&page1).unwrap();
    let written = land_page(&db, &page1).await.unwrap();
    assert_eq!(written, 3);

    // Simulate a restart: reload the state from disk.
    let reloaded = load_sync_state(&db).await.unwrap();
    assert_eq!(reloaded.cursor().as_bytes(), &[0x11u8; 41]);
    assert_eq!(reloaded.high_water(&album_a), Some(2));
    assert_eq!(reloaded.high_water(&album_b), Some(7));

    // Landed assets are queryable client-side.
    let listed = list_assets(&db, false).await.unwrap();
    assert_eq!(listed.len(), 3);
    assert!(listed.iter().all(|row| !row.tombstoned));
}

/// An asset the feed lists counts as listed though its entry was never verified.
#[tokio::test]
async fn an_unverified_entry_is_a_listed_asset() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::now_v7();
    assert!(listed_assets(&db).await.unwrap().is_empty());
    let entries = vec![entry(b"album", asset.as_bytes(), 1, ChangeKind::Created)];
    land_page(&db, &page(entries, 0x11)).await.unwrap();
    assert!(verified_heads(&db).await.unwrap().is_empty());
    assert_eq!(listed_assets(&db).await.unwrap(), [asset]);
}

/// The desktop app reads the database while a command may have it open, and creates none.
#[tokio::test]
async fn the_listed_assets_are_read_from_the_file_alone() {
    let (file, db) = temp_db().await;
    let asset = Uuid::now_v7();
    let entries = vec![entry(b"album", asset.as_bytes(), 1, ChangeKind::Created)];
    land_page(&db, &page(entries, 0x11)).await.unwrap();
    assert_eq!(listed_at(&file.path()).unwrap(), [asset]);

    let folder = tempfile::tempdir().unwrap();
    let absent = folder.path().join("capsule.sqlite");
    assert!(listed_at(&absent).unwrap().is_empty() && !absent.exists());
    std::fs::write(&absent, "no database").unwrap();
    assert!(listed_at(&absent).is_err());
}

/// The app opens a database that an older version left, and does not bring it up to date.
#[test]
fn the_listed_assets_of_an_older_database_are_read_and_a_lost_table_is_an_error() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("capsule.sqlite");
    let older = Connection::open(&path).unwrap();
    older.execute("PRAGMA user_version = 0", []).unwrap();
    assert!(listed_at(&path).unwrap().is_empty(), "no table yet");
    let other = "CREATE TABLE sync_cursor (id INTEGER)";
    older.execute(other, []).unwrap();
    assert!(listed_at(&path).is_err());

    let asset = Uuid::now_v7();
    let table = "CREATE TABLE synced_assets (asset_id TEXT PRIMARY KEY NOT NULL)";
    older.execute(table, []).unwrap();
    let row = "INSERT INTO synced_assets VALUES (?1)";
    older.execute(row, [encode_id(asset.as_bytes())]).unwrap();
    assert_eq!(listed_at(&path).unwrap(), [asset]);
}

/// A reset for a new sync epoch drops the cursor and the floor and keeps every row (#697).
#[tokio::test]
async fn a_reset_for_a_new_epoch_drops_the_floor_and_keeps_the_rows() {
    let (_file, db) = temp_db().await;
    let album = b"album-e".to_vec();
    let held = page(
        vec![
            entry(&album, b"e1", 8, ChangeKind::Created),
            entry(&album, b"e2", 9, ChangeKind::Created),
        ],
        0x31,
    );
    land_page(&db, &held).await.unwrap();

    begin_resync(&db, 1).await.unwrap();
    assert!(is_resyncing(&db).await.unwrap());

    let mut reloaded = load_sync_state(&db).await.unwrap();
    assert!(reloaded.cursor().is_start());
    assert_eq!(reloaded.high_water(&album), Some(0));
    assert_eq!(list_assets(&db, true).await.unwrap().len(), 2);

    // The rebuilt numbering, lower than what was held, applies.
    let rebuilt = SyncPage {
        sync_epoch: 1,
        ..page(vec![entry(&album, b"e1", 3, ChangeKind::Created)], 0x32)
    };
    reloaded.apply_page(&rebuilt).unwrap();
    land_page(&db, &rebuilt).await.unwrap();
    let reloaded = load_sync_state(&db).await.unwrap();
    assert_eq!(reloaded.high_water(&album), Some(3));
    assert_eq!(reloaded.epoch(), Some(1), "the epoch survives a restart");
    assert!(
        is_resyncing(&db).await.unwrap(),
        "and so does the mark, until the drain reaches the feed's head"
    );
    finish_resync(&db).await.unwrap();
    assert!(!is_resyncing(&db).await.unwrap());
}

/// A metadata update advances the same asset row (upsert, not duplicate), and a
/// delete tombstones it — excluded from the default listing but still counted
/// toward the album high-water mark.
#[tokio::test]
async fn upsert_advances_and_delete_tombstones() {
    let (_file, db) = temp_db().await;
    let album = b"album".to_vec();

    let p1 = page(vec![entry(&album, b"x", 1, ChangeKind::Created)], 0x21);
    land_page(&db, &p1).await.unwrap();
    let p2 = page(vec![entry(&album, b"x", 2, ChangeKind::Updated)], 0x22);
    land_page(&db, &p2).await.unwrap();

    // One row (upserted), now at seq 2.
    let all = list_assets(&db, true).await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].sync_seq, 2);
    assert_eq!(all[0].kind, "metadata_updated");

    // Delete tombstones it.
    let p3 = page(vec![entry(&album, b"x", 3, ChangeKind::Deleted)], 0x23);
    land_page(&db, &p3).await.unwrap();

    assert!(
        list_assets(&db, false).await.unwrap().is_empty(),
        "tombstoned assets are hidden by default"
    );
    assert_eq!(
        list_assets(&db, true).await.unwrap().len(),
        1,
        "tombstoned assets are still present when requested"
    );
    // The high-water mark still reflects the delete's sequence.
    let reloaded = load_sync_state(&db).await.unwrap();
    assert_eq!(reloaded.high_water(&album), Some(3));
}

#[tokio::test]
async fn a_delete_whose_window_has_closed_is_a_tombstone_after_a_restart() {
    let (file, db) = temp_db().await;
    let closed = Uuid::from_u128(1);
    let open = Uuid::from_u128(2);
    let by_text = Uuid::from_u128(3);
    let mut by_text_entry = delete(
        by_text,
        3,
        record(by_text, Action::Delete, Some("2026-01-01T00:00:00Z")),
        "2025-12-01T00:00:00Z",
    );
    by_text_entry.asset_id = by_text.hyphenated().to_string().into_bytes();
    let landed = page(
        vec![
            delete(
                closed,
                1,
                record(closed, Action::Delete, Some("2026-01-01T00:00:00Z")),
                "2025-12-01T00:00:00Z",
            ),
            delete(
                open,
                2,
                record(open, Action::Delete, Some("2026-03-01T00:00:00Z")),
                "2025-12-01T00:00:00Z",
            ),
            by_text_entry,
        ],
        0x31,
    );
    land_page(&db, &landed).await.unwrap();
    assert!(
        load_tombstones(&db).await.unwrap().is_empty(),
        "landing a page records no purge; the sweep does, at the feed's head"
    );
    assert_eq!(
        record_elapsed_purges(&db, ts("2026-02-01T00:00:00Z"))
            .await
            .unwrap(),
        2
    );
    drop(db);

    let db = file.connect().await;
    assert_eq!(
        load_tombstones(&db).await.unwrap(),
        BTreeSet::from([closed, by_text]),
        "only the deletes whose window has closed are purged"
    );
    let rows = synced_rows(&db).await;
    assert_eq!(
        retention_stored(&rows, open),
        Some(ts("2026-03-01T00:00:00Z").as_second())
    );
}

#[tokio::test]
async fn a_restore_inside_the_window_clears_the_deadline_and_leaves_no_tombstone() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::from_u128(4);
    let deleted = page(
        vec![delete(
            asset,
            1,
            record(asset, Action::Delete, Some("2026-03-01T00:00:00Z")),
            "2026-01-01T00:00:00Z",
        )],
        0x41,
    );
    land_page(&db, &deleted).await.unwrap();
    let restored = page(
        vec![entry(b"album", asset.as_bytes(), 2, ChangeKind::Updated)],
        0x42,
    );
    land_page(&db, &restored).await.unwrap();

    let rows = synced_rows(&db).await;
    assert_eq!(retention_stored(&rows, asset), None);
    assert_eq!(
        record_elapsed_purges(&db, ts("2027-01-01T00:00:00Z"))
            .await
            .unwrap(),
        0,
        "a restored asset is out of the sweep however late it runs"
    );
    assert!(tombstone_rows(&db).await.is_empty());
}

/// A device back after a deadline drains a delete on one page and its on-time restore on a
/// later one. Landing the first page must not tombstone the asset: the sweep waits for the head.
#[tokio::test]
async fn a_restore_on_a_later_page_beats_a_deadline_passed_on_the_device_clock() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::from_u128(14);
    let deleted = page(
        vec![delete(
            asset,
            1,
            record(asset, Action::Delete, Some("2026-02-01T00:00:00Z")),
            "2026-01-01T00:00:00Z",
        )],
        0x91,
    );
    land_page(&db, &deleted).await.unwrap();
    assert!(
        load_tombstones(&db).await.unwrap().is_empty(),
        "the drain has not reached the head, so nothing is swept yet"
    );
    let restored = page(
        vec![FeedEntry {
            changed_at: "2026-01-15T00:00:00Z".to_string(),
            ..entry(b"album", asset.as_bytes(), 2, ChangeKind::Updated)
        }],
        0x92,
    );
    land_page(&db, &restored).await.unwrap();

    // Even judged past the deadline (as a device clock far ahead would), the restore that
    // landed has taken the asset out of the sweep.
    assert_eq!(
        record_elapsed_purges(&db, ts("2026-06-01T00:00:00Z"))
            .await
            .unwrap(),
        0
    );
    assert!(
        tombstone_rows(&db).await.is_empty(),
        "an on-time restore leaves no tombstone, however late the device comes back"
    );
}

#[tokio::test]
async fn a_window_closes_at_its_deadline_and_not_before() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::from_u128(5);
    let deleted = page(
        vec![delete(
            asset,
            1,
            record(asset, Action::Delete, Some("2026-01-01T00:00:00.5Z")),
            "1970-01-01T00:00:00Z",
        )],
        0x51,
    );
    land_page(&db, &deleted).await.unwrap();
    assert_eq!(
        record_elapsed_purges(&db, ts("2026-01-01T00:00:00Z"))
            .await
            .unwrap(),
        0
    );
    assert!(load_tombstones(&db).await.unwrap().is_empty());
    assert_eq!(
        record_elapsed_purges(&db, ts("2026-01-01T00:00:00.9Z"))
            .await
            .unwrap(),
        0,
        "a fractional deadline is rounded up, never down"
    );
    assert_eq!(
        record_elapsed_purges(&db, ts("2026-01-01T00:00:01Z"))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        record_elapsed_purges(&db, ts("2026-01-02T00:00:00Z"))
            .await
            .unwrap(),
        0,
        "a recorded purge leaves the sweep"
    );
    let rows = synced_rows(&db).await;
    assert_eq!(retention_stored(&rows, asset), None);
    assert_eq!(load_tombstones(&db).await.unwrap(), BTreeSet::from([asset]));
}

#[tokio::test]
async fn the_sweep_judges_at_the_latest_server_clock_reading_in_the_page() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::from_u128(6);
    let other = Uuid::from_u128(7);
    let landed = page(
        vec![
            delete(
                asset,
                1,
                record(asset, Action::Delete, Some("2026-02-01T00:00:00Z")),
                "2026-01-01T00:00:00Z",
            ),
            FeedEntry {
                changed_at: "2026-03-01T00:00:00Z".to_string(),
                ..entry(b"album", other.as_bytes(), 2, ChangeKind::Created)
            },
        ],
        0x61,
    );
    land_page(&db, &landed).await.unwrap();
    let at = latest_changed_at(&landed).expect("a server clock reading");
    assert_eq!(at, ts("2026-03-01T00:00:00Z"));
    record_elapsed_purges(&db, at).await.unwrap();
    assert_eq!(load_tombstones(&db).await.unwrap(), BTreeSet::from([asset]));
    let tombstone = tombstone_row(&db, &asset.hyphenated().to_string())
        .await
        .expect("a row");
    assert_eq!(
        tombstone.recorded_at,
        ts("2026-03-01T00:00:00Z").to_string(),
        "the purge is recorded at the time it was judged at"
    );
}

#[test]
fn an_unparsable_changed_at_is_no_server_clock_reading() {
    let unparsable = page(
        vec![FeedEntry {
            changed_at: "yesterday".to_string(),
            ..entry(b"album", b"a", 1, ChangeKind::Created)
        }],
        0x62,
    );
    assert_eq!(
        latest_changed_at(&unparsable),
        None,
        "an unparsable changed_at is no reading, so the sweep judges nothing"
    );
}

/// A device that first syncs after a purge never sees the delete record: the purge dropped it.
/// The server's purge signal alone records the tombstone, at the time the sweep judges (#885).
#[tokio::test]
async fn a_device_first_syncing_after_a_purge_records_its_tombstone() {
    let (_file, db) = temp_db().await;
    let purged = Uuid::from_u128(15);
    let by_text = Uuid::from_u128(16);
    let mut by_text_entry = FeedEntry {
        purged: true,
        ..delete(by_text, 2, Vec::new(), "2026-01-01T00:00:00Z")
    };
    by_text_entry.asset_id = by_text.hyphenated().to_string().into_bytes();
    let landed = page(
        vec![
            FeedEntry {
                purged: true,
                ..delete(purged, 1, Vec::new(), "2026-01-01T00:00:00Z")
            },
            by_text_entry,
        ],
        0xa1,
    );
    land_page(&db, &landed).await.unwrap();
    assert!(
        load_tombstones(&db).await.unwrap().is_empty(),
        "landing a page records no purge; the sweep does, at the feed's head"
    );
    let at = latest_changed_at(&landed).expect("a server clock reading");
    assert_eq!(record_elapsed_purges(&db, at).await.unwrap(), 2);
    assert_eq!(
        load_tombstones(&db).await.unwrap(),
        BTreeSet::from([purged, by_text]),
        "the signal alone is evidence of a purge, whatever the device's clock says"
    );
    let tombstone = tombstone_row(&db, &purged.hyphenated().to_string())
        .await
        .expect("a row");
    assert_eq!(tombstone.recorded_at, at.to_string());
    let rows = synced_rows(&db).await;
    assert!(rows.iter().all(|row| row.tombstoned));
    assert_eq!(
        retention_stored(&rows, purged),
        None,
        "a recorded purge leaves the sweep"
    );
}

/// The signal outranks the record: a purged tombstone is recorded even when the delete record it
/// still carries names a deadline this device's clock has not reached.
#[tokio::test]
async fn the_purge_signal_closes_a_window_the_device_clock_holds_open() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::from_u128(17);
    let landed = page(
        vec![FeedEntry {
            purged: true,
            ..delete(
                asset,
                1,
                record(asset, Action::Delete, Some("2030-01-01T00:00:00Z")),
                "2026-01-01T00:00:00Z",
            )
        }],
        0xa2,
    );
    land_page(&db, &landed).await.unwrap();
    assert_eq!(
        record_elapsed_purges(&db, ts("2026-01-02T00:00:00Z"))
            .await
            .unwrap(),
        1
    );
    assert_eq!(load_tombstones(&db).await.unwrap(), BTreeSet::from([asset]));
}

/// The signal means something only on a tombstone: a live entry carrying it stays live and out
/// of the sweep.
#[tokio::test]
async fn the_purge_signal_on_a_live_entry_records_nothing() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::from_u128(18);
    let landed = page(
        vec![FeedEntry {
            purged: true,
            ..entry(b"album", asset.as_bytes(), 1, ChangeKind::Updated)
        }],
        0xa3,
    );
    land_page(&db, &landed).await.unwrap();
    assert_eq!(
        record_elapsed_purges(&db, ts("2030-01-01T00:00:00Z"))
            .await
            .unwrap(),
        0
    );
    assert!(load_tombstones(&db).await.unwrap().is_empty());
}

/// A tombstone with no manifest and no purge signal: a server that predates serving the record
/// or the signal, or one that could not produce the record. Neither is positive evidence of a
/// purge, so neither records a permanent tombstone, exactly as before the signal existed.
#[tokio::test]
async fn a_delete_served_without_a_manifest_stays_in_trash() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::from_u128(8);
    let landed = page(
        vec![delete(asset, 1, Vec::new(), "2026-01-01T00:00:00Z")],
        0x71,
    );
    land_page(&db, &landed).await.unwrap();
    assert_eq!(
        record_elapsed_purges(&db, ts("2030-01-01T00:00:00Z"))
            .await
            .unwrap(),
        0
    );
    assert!(load_tombstones(&db).await.unwrap().is_empty());
    let rows = synced_rows(&db).await;
    assert!(rows[0].tombstoned, "the asset is in trash");
    assert_eq!(retention_stored(&rows, asset), None);
}

#[tokio::test]
async fn a_delete_this_device_cannot_read_stays_in_trash() {
    let (_file, db) = temp_db().await;
    let unreadable = Uuid::from_u128(9);
    let foreign = Uuid::from_u128(10);
    let not_a_delete = Uuid::from_u128(11);
    let no_deadline = Uuid::from_u128(12);
    let bad_deadline = Uuid::from_u128(13);
    let past = Some("2000-01-01T00:00:00Z");
    let landed = page(
        vec![
            delete(unreadable, 1, vec![0xa0], "2026-01-01T00:00:00Z"),
            delete(
                foreign,
                2,
                record(Uuid::from_u128(99), Action::Delete, past),
                "2026-01-01T00:00:00Z",
            ),
            delete(
                not_a_delete,
                3,
                record(not_a_delete, Action::MetadataUpdate, past),
                "2026-01-01T00:00:00Z",
            ),
            delete(
                no_deadline,
                4,
                record(no_deadline, Action::Delete, None),
                "2026-01-01T00:00:00Z",
            ),
            delete(
                bad_deadline,
                5,
                record(bad_deadline, Action::Delete, Some("soon")),
                "2026-01-01T00:00:00Z",
            ),
        ],
        0x81,
    );
    land_page(&db, &landed).await.unwrap();
    record_elapsed_purges(&db, ts("2030-01-01T00:00:00Z"))
        .await
        .unwrap();
    assert!(
        load_tombstones(&db).await.unwrap().is_empty(),
        "a tombstone is permanent, so a delete with no readable deadline records none"
    );
    let rows = synced_rows(&db).await;
    assert!(
        rows.iter()
            .all(|row| row.tombstoned && row.retention_until.is_none())
    );
}

#[test]
fn a_whole_second_deadline_is_kept_as_it_is() {
    assert_eq!(ceil_second(ts("2026-01-01T00:00:00Z")), 1_767_225_600);
    assert_eq!(
        ceil_second(ts("2026-01-01T00:00:00.000000001Z")),
        1_767_225_601
    );
}

/// The head a page landed outlives a resync, and an entry kept against it moves nothing but the
/// asset's position: a held delete is still a delete, at the deadline it signed.
#[tokio::test]
async fn an_entry_kept_out_of_a_resync_moves_only_the_position() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::from_u128(0x99);
    let deletion = delete(
        asset,
        9,
        record(asset, Action::Delete, Some("2026-03-01T00:00:00Z")),
        "2026-02-01T00:00:00Z",
    );
    let head = served_head(&deletion).expect("the delete serves a head");
    land_page(&db, &page(vec![deletion], 0x31)).await.unwrap();
    begin_resync(&db, 1).await.unwrap();
    let held = held_heads(&db).await.unwrap();
    let id = asset.as_bytes().to_vec();
    assert_eq!(
        held.get(&id),
        Some(&HeldHead {
            hash: head,
            deleted: true
        })
    );

    let before = synced_rows(&db).await;
    let earlier = page(
        vec![entry(b"album", asset.as_bytes(), 3, ChangeKind::Created)],
        0x32,
    );
    let applied = persist_page(
        &db,
        &earlier,
        &[Landing {
            kept: true,
            hold: None,
        }],
    )
    .await
    .unwrap();
    assert_eq!(applied, 0);
    let after = synced_rows(&db).await;
    assert_eq!(
        after,
        [SyncedAssetRow {
            sync_seq: 3,
            ..before[0].clone()
        }]
    );
    assert!(after[0].tombstoned);

    // A page that serves no record does not take the head away.
    land_page(
        &db,
        &page(
            vec![delete(asset, 10, Vec::new(), "2026-02-02T00:00:00Z")],
            0x33,
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        held_heads(&db)
            .await
            .unwrap()
            .get(&id)
            .map(|held| held.hash),
        Some(head)
    );
}

/// The store holds `asset` from a newer version, over `verified`, an entry it had applied.
async fn hold_newer(db: &LocalDb, verified: FeedEntry, newer: FeedEntry) {
    let hold = Hold::pending(Hold::NEWER, "a newer version made it");
    for (entry, hold) in [(verified, None), (newer, Some(hold))] {
        persist_page(
            db,
            &page(vec![entry], 0x41),
            &[Landing { kept: false, hold }],
        )
        .await
        .unwrap();
    }
}

/// The records held, in the order they were served.
async fn held_records(db: &LocalDb) -> Vec<Vec<u8>> {
    db.call(|conn| {
        conn.prepare("SELECT record FROM synced_held ORDER BY sync_seq, rowid")?
            .query_map([], |row| row.get(0))?
            .collect()
    })
    .await
    .unwrap()
}

/// What a newer version made is let go by an entry that follows it and by the server's purge, and
/// by no other page. An entry that did not verify is held beside it, and the asset stays closed to
/// edits.
#[tokio::test]
async fn what_a_newer_version_made_is_let_go_only_by_what_follows_it() {
    let asset = Uuid::from_u128(0x55);
    let with = |seq, manifest_cbor: Vec<u8>| FeedEntry {
        manifest_cbor,
        ..entry(b"album", asset.as_bytes(), seq, ChangeKind::Updated)
    };
    let prior_of = |prior: &[u8]| {
        let mut core = core(asset, Action::MetadataUpdate, None);
        core.prior_provenance_hash = Some(hash_bytes(prior));
        capsule_core::cbor::to_canonical_vec(&signed(core)).unwrap()
    };
    let first = record(asset, Action::MetadataUpdate, None);
    let mut later = core(asset, Action::MetadataUpdate, None);
    later.protocol_version = "2999-01-01".into();
    let unread = capsule_core::cbor::to_canonical_vec(&signed(later)).unwrap();
    let read = prior_of(&first);
    let refused = Hold {
        state: HoldState::Quarantined,
        reason: "wrong_change",
        detail: String::new(),
    };

    let purge = FeedEntry {
        purged: true,
        ..delete(asset, 3, Vec::new(), "2026-02-02T00:00:00Z")
    };
    let other = with(3, prior_of(b"another"));
    let none = Hold::no_library;
    // What is held, the entry after it, its verdict, and the records then held.
    let cases = [
        (
            "applied, unrelated",
            &unread,
            other.clone(),
            None,
            vec![&unread],
        ),
        (
            "applied, following",
            &unread,
            with(3, prior_of(&unread)),
            None,
            Vec::new(),
        ),
        ("purged", &unread, purge, None, Vec::new()),
        (
            "unjudged",
            &unread,
            other.clone(),
            Some(none()),
            vec![&unread, &other.manifest_cbor],
        ),
        (
            "unjudged, read",
            &read,
            other.clone(),
            Some(none()),
            vec![&read, &other.manifest_cbor],
        ),
        (
            "refused",
            &read,
            other.clone(),
            Some(refused),
            vec![&read, &other.manifest_cbor],
        ),
    ];
    for (case, held, next, verdict, expected) in cases {
        let (_file, db) = temp_db().await;
        hold_newer(&db, with(1, first.clone()), with(2, held.clone())).await;
        let landing = Landing {
            kept: false,
            hold: verdict,
        };
        persist_page(&db, &page(vec![next], 0x42), &[landing])
            .await
            .unwrap();
        let now = held_records(&db).await;
        assert_eq!(now.iter().collect::<Vec<_>>(), expected, "{case}");
        let held = unverified(&db).await.unwrap();
        let newer = held.iter().filter(|entry| entry.newer_version).count();
        assert_eq!(newer, usize::from(!expected.is_empty()), "{case}");
        let state = load_sync_state(&db).await.unwrap();
        assert_eq!(state.high_water(b"album"), Some(3), "{case}");
    }
}

/// Two entries of one asset on one page land each by its own verdict: both that cannot be judged
/// yet are held, though the cursor moves past them, and one that verifies is applied beside the one
/// that waits.
#[tokio::test]
async fn the_entries_of_one_asset_on_a_page_land_each_by_its_own_verdict() {
    let asset = Uuid::from_u128(0x56);
    let served = |seq| {
        let mut core = core(asset, Action::MetadataUpdate, None);
        core.timestamp = format!("2026-01-0{seq}T00:00:00Z");
        FeedEntry {
            manifest_cbor: capsule_core::cbor::to_canonical_vec(&signed(core)).unwrap(),
            ..entry(b"album", asset.as_bytes(), seq, ChangeKind::Updated)
        }
    };
    let (first, second) = (served(1), served(2));
    let both = page(vec![first.clone(), second.clone()], 0x44);
    let waits = Landing {
        kept: false,
        hold: Some(Hold::no_library()),
    };
    let applies = Landing::default();
    // The verdicts, the records held, and the head.
    let cases = [
        ([waits.clone(), waits.clone()], vec![&first, &second], None),
        (
            [waits.clone(), applies.clone()],
            vec![&first],
            Some(&second),
        ),
        ([applies, waits], vec![&second], Some(&first)),
    ];
    for (landings, held, head) in cases {
        let (_file, db) = temp_db().await;
        let applied = persist_page(&db, &both, &landings).await.unwrap();
        assert_eq!(applied, usize::from(head.is_some()));
        let held: Vec<_> = held
            .iter()
            .map(|entry| entry.manifest_cbor.clone())
            .collect();
        assert_eq!(held_records(&db).await, held);
        let verified = verified_heads(&db).await.unwrap();
        let verified = verified.get(asset.as_bytes().as_slice());
        assert_eq!(verified.map(|head| head.record), head.and_then(served_head));
        let state = load_sync_state(&db).await.unwrap();
        assert_eq!(state.high_water(b"album"), Some(2));
    }
}

/// An entry this version can read after an update, but cannot verify yet, stays a newer version's.
#[tokio::test]
async fn a_newer_versions_entry_says_what_it_waits_for() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::from_u128(0x56);
    let made = |seq| FeedEntry {
        manifest_cbor: record(asset, Action::MetadataUpdate, None),
        ..entry(b"album", asset.as_bytes(), seq, ChangeKind::Updated)
    };
    hold_newer(&db, made(1), made(2)).await;
    // D10: the reason says what it waits for, and the wait for a key begins.
    let hold = Hold::pending(Hold::AWAITING_KEYS, "");
    judge_held(&db, Which::All, async |_, _| Err(hold.clone()))
        .await
        .unwrap();
    let held = unverified(&db).await.unwrap().remove(0);
    assert!(held.newer_version && held.waiting_since.is_some());
    assert_eq!(held.reason, Hold::AWAITING_KEYS);
    let advice = unverified_advice(&[held]).join("\n");
    assert!(!advice.contains("Update Capsule"), "{advice}");

    judge_held(&db, Which::All, async |_, _| Ok(()))
        .await
        .unwrap();
    assert!(unverified(&db).await.unwrap().is_empty());
}

/// The window of a verified delete has closed, and a newer version's record is held beside it: it
/// may be the restore, so no purge is recorded, until the server states one.
#[tokio::test]
async fn an_elapsed_window_is_no_purge_while_a_newer_record_is_held() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::from_u128(0x57);
    let until = Some("2026-03-01T00:00:00Z");
    let deletion = delete(
        asset,
        1,
        record(asset, Action::Delete, until),
        "2026-02-01T00:00:00Z",
    );
    let newer = entry(b"album", asset.as_bytes(), 2, ChangeKind::Updated);
    hold_newer(&db, deletion, newer).await;
    // The same for an entry this version reads and has not judged: it may be the restore too.
    let hold = Hold::no_library();
    judge_held(&db, Which::All, async |_, _| Err(hold.clone()))
        .await
        .unwrap();
    let at = ts("2026-04-01T00:00:00Z");
    assert_eq!(record_elapsed_purges(&db, at).await.unwrap(), 0);
    assert!(load_tombstones(&db).await.unwrap().is_empty());
    assert!(retention_stored(&synced_rows(&db).await, asset).is_some());

    let purge = FeedEntry {
        purged: true,
        ..delete(asset, 3, Vec::new(), "2026-04-01T00:00:00Z")
    };
    land_page(&db, &page(vec![purge], 0x43)).await.unwrap();
    assert_eq!(record_elapsed_purges(&db, at).await.unwrap(), 1);
}

/// A verified head is remembered with the wrapped key it binds, so that the record after it can be
/// held to M6. A replace that leaves the wrapped key leaves its binding too.
#[tokio::test]
async fn a_verified_head_is_remembered_with_its_wrapped_key() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::from_u128(5);
    let mut wrapped = core(asset, Action::MetadataUpdate, None);
    wrapped.key_mode = KeyMode::Wrapped;
    wrapped.wrapped_file_key = Some(capsule_core::crypto::provenance::WrappedFileKey(vec![
        1;
        60
    ]));
    let mut rewrapped = wrapped.clone();
    rewrapped.wrapped_file_key = Some(capsule_core::crypto::provenance::WrappedFileKey(vec![
        2;
        60
    ]));
    let derived = core(asset, Action::Replace, None);

    for (seq, core, binds) in [
        (1, wrapped, true),
        (2, rewrapped, true),
        (3, derived, false),
    ] {
        let record = signed(core);
        let entry = FeedEntry {
            manifest_cbor: capsule_core::cbor::to_canonical_vec(&record).expect("encodes"),
            ..entry(b"album", asset.as_bytes(), seq, ChangeKind::Updated)
        };
        let page = page(vec![entry], seq as u8);
        land_page(&db, &page).await.unwrap();
        let held = verified_heads(&db).await.unwrap()[asset.as_bytes().as_slice()];
        assert_eq!(held, VerifiedHead::of(&record));
        assert_eq!(held.wrapped_key.is_some(), binds);
    }
}

/// The user drops one held entry by its hash. What verified, the marks and the other entries stay,
/// and an asset with several is asked which.
#[tokio::test]
async fn a_held_entry_is_dropped_by_name_and_nothing_else_is() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::from_u128(0x58).to_string();
    let with = |seq, manifest_cbor: Vec<u8>| FeedEntry {
        manifest_cbor,
        ..entry(b"album", asset.as_bytes(), seq, ChangeKind::Updated)
    };
    assert!(matches!(
        forget(&db, &asset, None).await,
        Err(ForgetError::NothingHeld(_))
    ));
    let verified = with(1, record(Uuid::from_u128(0x58), Action::Create, None));
    let (first, second) = (with(2, b"one".to_vec()), with(3, b"two".to_vec()));
    hold_newer(&db, verified.clone(), first.clone()).await;
    let hold = Some(Hold::no_library());
    persist_page(
        &db,
        &page(vec![second.clone()], 0x42),
        &[Landing { kept: false, hold }],
    )
    .await
    .unwrap();

    assert!(matches!(
        forget(&db, &asset, None).await,
        Err(ForgetError::SeveralHeld { .. })
    ));
    let head = hash_bytes(&verified.manifest_cbor).to_hex();
    assert!(matches!(
        forget(&db, &asset, Some(&head)).await,
        Err(ForgetError::NoSuchEntry { .. })
    ));
    let last = hash_bytes(&second.manifest_cbor).to_hex();
    let forgotten = forget(&db, &asset, Some(&last)).await.unwrap();
    // The newer version's entry is still there, so the photo stays closed and nothing says that it
    // opened.
    assert!(!forgotten.newer_version && forgotten.newer_left == 1);
    assert_eq!(forgotten.opened(), None);
    assert_eq!((forgotten.entry, forgotten.left), (last, 1));
    assert_eq!(held_records(&db).await, [first.manifest_cbor]);
    let last_newer = forget(&db, &asset, None).await.unwrap();
    assert_eq!(last_newer.reason, Hold::NEWER);
    assert!(last_newer.newer_version && last_newer.newer_left == 0);
    let opened = last_newer.opened().expect("the photo is open again");
    assert!(opened.contains("edited, deleted and purged"), "{opened}");

    assert!(held_records(&db).await.is_empty());
    let rows = synced_rows(&db).await;
    assert!(rows.len() == 1 && rows[0].verified && rows[0].sync_seq == 1);
    // The position of a dropped entry is still a floor.
    let state = load_sync_state(&db).await.unwrap();
    assert_eq!(state.high_water(b"album"), Some(3));
}

/// Of two entries a newer version made, dropping the first opens nothing. It is the newer entries
/// left that keep the photo closed: one that waits for something else does not.
#[tokio::test]
async fn the_warning_of_a_drop_counts_only_what_a_newer_version_made() {
    let (_file, db) = temp_db().await;
    let asset = Uuid::from_u128(0x57);
    let held = |seq, at: &str| {
        let mut core = core(asset, Action::MetadataUpdate, None);
        core.timestamp = at.to_owned();
        FeedEntry {
            manifest_cbor: capsule_core::cbor::to_canonical_vec(&signed(core)).unwrap(),
            ..entry(b"album", asset.as_bytes(), seq, ChangeKind::Updated)
        }
    };
    let entries = [held(1, "one"), held(2, "two"), held(3, "three")];
    let newer = || Hold::pending(Hold::NEWER, "a newer version made it");
    let landings = [newer(), newer(), Hold::no_library()].map(|hold| Landing {
        kept: false,
        hold: Some(hold),
    });
    persist_page(&db, &page(entries.to_vec(), 0x45), &landings)
        .await
        .unwrap();
    let named = String::from_utf8_lossy(asset.as_bytes()).into_owned();
    for (at, left, opens) in [(0, (2, 1), false), (1, (1, 0), true), (2, (0, 0), false)] {
        let entry = hash_bytes(&entries[at].manifest_cbor).to_hex();
        let forgotten = forget(&db, &named, Some(&entry)).await.unwrap();
        assert_eq!((forgotten.left, forgotten.newer_left), left);
        assert_eq!(forgotten.opened().is_some(), opens, "entry {at}");
    }
}

mod model;
