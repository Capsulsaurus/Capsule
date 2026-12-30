use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use capsule_core::cbor::to_canonical_vec;
use capsule_core::crypto::primitives::{Argon2Params, PROTOCOL_VERSION};
use capsule_core::crypto::verify_asset::PendingReason;
use capsule_library::lifecycle::FeedRecords;
use capsule_sdk::fetch::RangeOutcome;
use capsule_sdk::net::ConnectionClass;
use capsule_sdk::sync::{BlobManifest, ChangeKind, FeedEntry, SyncCursor, SyncPage};
use tempfile::TempDir;
use uuid::Uuid;

use super::*;
use crate::db::test_support::{land_page, open};
use crate::restore::{RESTORE_RANGE_WINDOW, fetcher};
use crate::syncstore::{Landing, forget, persist_page};
use crate::syncverify::Hold;

const PASSPHRASE: &[u8] = b"passphrase";
const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// The blobs of a server, by address, and what was asked of it.
#[derive(Default)]
struct Blobs {
    held: HashMap<String, Vec<u8>>,
    /// Answer every request with this status.
    down: Option<u16>,
    asked: Mutex<Vec<String>>,
}

impl Blobs {
    /// What was asked for since the last call.
    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().expect("the log"))
    }
}

impl BlobSource for Blobs {
    async fn get_range(&self, hash: &str, start: u64, max_len: Option<u64>) -> RangeOutcome {
        self.asked.lock().expect("the log").push(hash.to_owned());
        let blob = match (self.down, self.held.get(hash)) {
            (None, Some(blob)) => blob,
            (down, _) => {
                return RangeOutcome::Status {
                    status: down.unwrap_or(404),
                    code: None,
                };
            }
        };
        let start = usize::try_from(start).expect("a small blob");
        let window = max_len.map_or(blob.len(), |len| usize::try_from(len).expect("small"));
        let end = blob.len().min(start.saturating_add(window));
        let bytes = blob[start..end].to_vec();
        if end == blob.len() {
            RangeOutcome::Complete { bytes }
        } else {
            RangeOutcome::Partial { bytes }
        }
    }
}

/// Two libraries of one account, `a` that makes photos and `b` that syncs, and the server between
/// them.
struct World {
    dir: TempDir,
    a: Workspace,
    b: Workspace,
    album: Uuid,
    server: Blobs,
    db: LocalDb,
    seq: u64,
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("a folder");
    for entry in std::fs::read_dir(from).expect("a folder") {
        let entry = entry.expect("an entry");
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).expect("copies");
        }
    }
}

impl World {
    async fn new() -> Self {
        let dir = tempfile::tempdir().expect("a scratch folder");
        let (root_a, root_b) = (dir.path().join("a"), dir.path().join("b"));
        let mut a =
            Workspace::create_with_params(&root_a, PASSPHRASE, FAST_KDF).expect("a library");
        let album = a.create_album("Trip").expect("an album");
        drop(a);
        copy(&root_a, &root_b);
        let a = Workspace::open(&root_a, PASSPHRASE, FAST_KDF).expect("a opens");
        let b = Workspace::open(&root_b, PASSPHRASE, FAST_KDF).expect("b opens");
        let db = open(&dir.path().join("cli.sqlite")).await;
        Self {
            dir,
            a,
            b,
            album,
            server: Blobs::default(),
            db,
            seq: 0,
        }
    }

    fn import(&mut self, name: &str) -> Uuid {
        let photo = self.dir.path().join(name);
        std::fs::write(&photo, format!("\u{1}{name}").repeat(9000)).expect("a photo");
        self.a.import_asset(self.album, &photo).expect("imports")
    }

    /// `a` pushes what it holds of `asset`: the server has its head and everything it names.
    fn push(&mut self, asset: Uuid) -> FeedEntry {
        let state = self.a.asset(&asset).expect("a holds it");
        let mut metadata = None;
        for record in state.chain.records() {
            let bytes = to_canonical_vec(record).expect("encodes");
            self.server
                .held
                .insert(record.record_hash().to_hex(), bytes);
            metadata = record.manifest.core.metadata_blob_hash.or(metadata);
        }
        let metadata = metadata.expect("a create binds metadata").to_hex();
        self.server.held.insert(
            metadata.clone(),
            self.a.sealed_metadata(&asset).expect("its blob"),
        );
        let head = state.chain.records().last().expect("a head");
        let deleted = head.manifest.core.action == Action::Delete;
        let manifest_cbor = to_canonical_vec(head).expect("encodes");
        let bundle = self.a.upload_bundle(&asset).expect("a bundle");
        self.server.held.insert(
            bundle.ciphertext_hash.to_hex(),
            bundle.original.to_vec().expect("the original"),
        );
        self.seq += 1;
        FeedEntry {
            album_id: self.album.to_string().into_bytes(),
            sync_seq: self.seq,
            protocol_version: PROTOCOL_VERSION.to_owned(),
            kind: if deleted {
                ChangeKind::Deleted
            } else {
                ChangeKind::Updated
            },
            asset_id: asset.to_string().into_bytes(),
            manifest_cbor,
            metadata_blob: metadata.into_bytes(),
            blobs: BlobManifest::default(),
            derivative_manifests: Vec::new(),
            original_held: true,
            purged: false,
            retention_secs: deleted.then_some(86_400),
            changed_at: "2026-10-21T00:00:00Z".to_owned(),
        }
    }

    /// A drain that verified `entries`.
    async fn drain(&self, entries: Vec<FeedEntry>) {
        land_page(&self.db, &page(entries)).await.expect("lands");
    }

    /// `a` pushes `asset`, and `b`'s machine drains it.
    async fn relay(&mut self, asset: Uuid) {
        let entry = self.push(asset);
        self.drain(vec![entry]).await;
    }

    async fn apply(&mut self) -> LibrarySync {
        let fetcher = fetcher(ConnectionClass::Unmetered, RESTORE_RANGE_WINDOW);
        apply(&self.db, &mut self.b, &self.server, &fetcher)
            .await
            .expect("the store reads")
    }

    fn converged(&self, asset: Uuid) {
        let head = |ws: &Workspace| ws.asset(&asset).and_then(|state| state.chain.head());
        assert!(head(&self.a).is_some());
        assert_eq!(head(&self.a), head(&self.b));
    }
}

fn page(entries: Vec<FeedEntry>) -> SyncPage {
    SyncPage {
        entries,
        next_cursor: SyncCursor::from_bytes(vec![1; 41]),
        has_more: false,
        sync_epoch: 0,
    }
}

fn reasons(assets: &[NotApplied]) -> Vec<&str> {
    assets.iter().map(|asset| asset.reason).collect()
}

/// A photo comes in with its original, its later records come in without it, and a sync with
/// nothing new asks the server for nothing.
#[tokio::test]
async fn a_photo_and_what_follows_it_come_into_the_library() {
    let mut world = World::new().await;
    let asset = world.import("beach.jpg");
    world.relay(asset).await;
    let first = world.apply().await;
    assert_eq!((first.applied, first.originals), (1, 1), "{first:?}");
    world.converged(asset);
    let (a, b) = (world.a.upload_bundle(&asset), world.b.upload_bundle(&asset));
    assert_eq!(a.unwrap().ciphertext_hash, b.unwrap().ciphertext_hash);
    let left = std::fs::read_dir(world.b.fetch_dir()).expect("the fetch folder");
    assert!(
        left.flatten().all(|entry| entry.path().is_dir()),
        "a fetched original stayed"
    );

    // Two records at once, so the second needs the one before it.
    world.a.set_caption(&asset, "Low tide").expect("an edit");
    world.a.set_caption(&asset, "High tide").expect("an edit");
    world.relay(asset).await;
    let edited = world.apply().await;
    assert_eq!((edited.applied, edited.originals), (1, 0), "{edited:?}");
    world.converged(asset);

    world.server.asked();
    assert_eq!(world.apply().await, LibrarySync::default());
    assert!(world.server.asked().is_empty());
}

/// A photo first heard of when it is deleted comes in as a deleted one, so its restore can follow.
#[tokio::test]
async fn a_photo_first_seen_at_its_delete_can_be_restored() {
    let mut world = World::new().await;
    let asset = world.import("beach.jpg");
    world.push(asset);
    world.a.soft_delete(&asset, 30).expect("a delete");
    world.relay(asset).await;
    assert_eq!(world.apply().await.applied, 1);
    world.converged(asset);

    world.a.restore(&asset).expect("a restore");
    world.relay(asset).await;
    let restored = world.apply().await;
    assert_eq!((restored.applied, restored.originals), (1, 0));
    world.converged(asset);
}

/// A photo whose original is on the other device only waits. It is no failure, and it comes in with
/// the entry that says the original has landed.
#[tokio::test]
async fn an_original_not_yet_uploaded_is_waited_for() {
    let mut world = World::new().await;
    let asset = world.import("beach.jpg");
    let mut entry = world.push(asset);
    entry.original_held = false;
    world.drain(vec![entry.clone()]).await;
    let early = world.apply().await;
    assert_eq!(reasons(&early.waiting), ["awaiting_original"], "{early:?}");
    assert!(early.failed_run_reason().is_none());
    assert!(world.b.asset(&asset).is_none());

    entry.original_held = true;
    entry.sync_seq += 1;
    world.drain(vec![entry]).await;
    assert_eq!(world.apply().await.applied, 1);
    world.converged(asset);
}

/// Edits made apart are both kept: this device's are made again on the other's.
#[tokio::test]
async fn an_edit_made_apart_is_made_again() {
    let mut world = World::new().await;
    let asset = world.import("beach.jpg");
    world.relay(asset).await;
    world.apply().await;
    world.b.tag_add(&asset, "tide").expect("an edit");
    world.a.set_caption(&asset, "Low tide").expect("an edit");
    world.relay(asset).await;
    let synced = world.apply().await;
    assert_eq!((synced.applied, synced.remade), (1, 1), "{synced:?}");
    let sidecar = &world.b.asset(&asset).expect("held").sidecar;
    assert_eq!(sidecar.caption.get().map(String::as_str), Some("Low tide"));
    assert!(sidecar.tags_user.value().contains("tide"));
    // What it made again is not on the server yet, and is no reason to ask again.
    assert_eq!(world.apply().await, LibrarySync::default());
}

/// A server that does not answer stops the run at the first asset, and the next run brings all of
/// them in.
#[tokio::test]
async fn an_outage_stops_the_run_and_the_next_one_goes_on() {
    let mut world = World::new().await;
    for name in ["one.jpg", "two.jpg", "three.jpg"] {
        let asset = world.import(name);
        world.relay(asset).await;
    }
    world.server.down = Some(401);
    let cut = world.apply().await;
    assert_eq!(reasons(&cut.failed), ["fetch"], "{cut:?}");
    assert_eq!(cut.not_tried, 2);
    assert!(cut.failed_run_reason().is_some_and(|r| r.starts_with("3 ")));

    world.server.down = None;
    assert_eq!(world.apply().await.applied, 3);
}

/// A disk that takes no photo stops the run at the first one, so the originals of the others are not
/// downloaded only to fail. The next run brings all of them in.
#[tokio::test]
async fn a_disk_that_takes_no_photo_stops_the_run() {
    let mut world = World::new().await;
    let mut originals = Vec::new();
    for name in ["one.jpg", "two.jpg", "three.jpg"] {
        let asset = world.import(name);
        world.relay(asset).await;
        let bundle = world.a.upload_bundle(&asset).expect("a bundle");
        originals.push(bundle.ciphertext_hash.to_hex());
    }
    // A file where the library keeps its photos: no photo can be written there.
    let media = world.b.root().join("media");
    std::fs::remove_dir_all(&media).expect("an empty folder");
    std::fs::write(&media, b"").expect("a file");
    let cut = world.apply().await;
    assert_eq!(reasons(&cut.failed), ["write"], "{cut:?}");
    assert_eq!((cut.applied, cut.not_tried), (0, 2));
    let asked = world.server.asked();
    let fetched = originals.iter().filter(|hash| asked.contains(hash));
    assert_eq!(fetched.count(), 1, "one original was downloaded");

    std::fs::remove_file(&media).expect("the file");
    std::fs::create_dir(&media).expect("the folder");
    assert_eq!(world.apply().await.applied, 3);
}

/// Nothing is left of a deleted photo the server purged, so it is passed once and not asked for
/// again. A live photo the server says it does not have is a failure each time.
#[tokio::test]
async fn a_deleted_photo_with_nothing_left_is_passed_and_a_live_one_is_not() {
    let mut world = World::new().await;
    let (deleted, live) = (world.import("one.jpg"), world.import("two.jpg"));
    world.a.soft_delete(&deleted, 30).expect("a delete");
    world.relay(deleted).await;
    world.relay(live).await;
    let held = std::mem::take(&mut world.server.held);
    let synced = world.apply().await;
    assert_eq!((synced.gone, synced.applied), (1, 0), "{synced:?}");
    assert_eq!(reasons(&synced.failed), ["fetch"]);
    assert_eq!(synced.not_tried, 0);

    world.server.asked();
    let again = world.apply().await;
    assert_eq!((again.gone, again.failed.len()), (0, 1), "{again:?}");
    assert_eq!(world.server.asked().len(), 1, "the live photo only");

    // The delete was passed, not the photo: its restore comes in.
    world.server.held = held;
    world.a.restore(&deleted).expect("a restore");
    world.relay(deleted).await;
    assert_eq!(world.apply().await.applied, 2);
    world.converged(deleted);
}

/// A purge takes back no live copy: a photo the library holds stays when nothing of its delete is
/// left on the server.
#[tokio::test]
async fn a_purge_leaves_a_photo_the_library_holds() {
    let mut world = World::new().await;
    let asset = world.import("beach.jpg");
    world.relay(asset).await;
    world.apply().await;
    world.a.soft_delete(&asset, 30).expect("a delete");
    world.relay(asset).await;
    world.server.held.clear();
    assert_eq!(world.apply().await.gone, 1);
    assert!(world.b.asset(&asset).is_some());
    assert_eq!(world.apply().await, LibrarySync::default());
}

/// An album whose keys are not here waits, and nothing of it is fetched.
#[tokio::test]
async fn a_photo_of_an_album_without_keys_waits_unfetched() {
    let mut world = World::new().await;
    world.album = world.a.create_album("Later").expect("an album");
    let asset = world.import("beach.jpg");
    world.relay(asset).await;
    let synced = world.apply().await;
    assert_eq!(reasons(&synced.waiting), ["unknown_album"], "{synced:?}");
    assert!(world.server.asked().is_empty());
}

/// The other machine moved the album to a new epoch, and its key is not here yet. That is a wait
/// and not a failure, so the sync succeeds.
#[tokio::test]
async fn a_photo_of_an_epoch_without_its_key_waits() {
    let mut world = World::new().await;
    world
        .a
        .rotate_epoch(world.album, &FeedRecords::default())
        .expect("a new epoch");
    let asset = world.import("beach.jpg");
    world.relay(asset).await;
    let synced = world.apply().await;
    assert_eq!(reasons(&synced.waiting), ["keys_unavailable"], "{synced:?}");
    assert!(synced.failed_run_reason().is_none());
    assert!(world.b.asset(&asset).is_none());
}

/// A record that does not verify fails its photo and the run, and the others still come in.
#[tokio::test]
async fn a_photo_that_does_not_verify_fails_the_run_and_stops_nothing() {
    let mut world = World::new().await;
    let (bad, good) = (world.import("one.jpg"), world.import("two.jpg"));
    let mut entry = world.push(bad);
    let mut record = ProvenanceRecord::decode(&entry.manifest_cbor).expect("a record");
    record.manifest.core.plaintext_size += 1;
    entry.manifest_cbor = to_canonical_vec(&record).expect("encodes");
    world
        .server
        .held
        .insert(record.record_hash().to_hex(), entry.manifest_cbor.clone());
    world.drain(vec![entry]).await;
    world.relay(good).await;
    let synced = world.apply().await;
    assert_eq!(reasons(&synced.failed), ["quarantined"], "{synced:?}");
    assert_eq!((synced.applied, synced.not_tried), (1, 0));
    assert!(synced.failed_run_reason().is_some());
    assert!(world.b.asset(&bad).is_none());
    world.converged(good);
}

/// This library sealed the photo's create again at a newer epoch, so it shares no record with the
/// server's chain. Both stay as they are, and the run fails.
#[tokio::test]
async fn a_photo_with_no_record_in_common_diverges() {
    let mut world = World::new().await;
    let asset = world.import("beach.jpg");
    world.relay(asset).await;
    world.apply().await;
    world
        .b
        .rotate_epoch(world.album, &FeedRecords::default())
        .expect("a new epoch");
    world.b.reseal_create(&asset).expect("sealed again");
    let held = world.b.asset(&asset).expect("held").chain.head();
    world.a.set_caption(&asset, "Low tide").expect("an edit");
    world.relay(asset).await;
    let synced = world.apply().await;
    assert_eq!(reasons(&synced.failed), ["diverged"], "{synced:?}");
    assert!(synced.failed_run_reason().is_some());
    assert_eq!(world.b.asset(&asset).expect("held").chain.head(), held);
}

/// Which answers of the library wait and which fail. The ones no sync of two live machines reaches,
/// such as a late record of a revoked device, are judged here alone.
#[tokio::test]
async fn an_answer_waits_only_for_what_can_still_come() {
    let world = World::new().await;
    let head = SyncedHead {
        asset: Uuid::now_v7(),
        album: world.album,
        record: capsule_core::crypto::hash::hash_bytes(b"a record"),
        deleted: false,
        original_held: true,
        passed: false,
    };
    let rejected = |reason| SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(reason));
    let answers = [
        (
            SyncApplyOutcome::Pending(PendingReason::AmkNotYetLocal),
            Ok("keys_unavailable"),
        ),
        (
            SyncApplyOutcome::Pending(PendingReason::NotAdmitted),
            Ok("not_admitted"),
        ),
        (
            SyncApplyOutcome::Quarantined(QuarantineReason::UnknownAlbum(head.album)),
            Ok("keys_unavailable"),
        ),
        (rejected(RejectReason::WrongEpoch), Ok("keys_unavailable")),
        (rejected(RejectReason::BadDeviceSig), Err("quarantined")),
        (rejected(RejectReason::ForgedChain), Err("quarantined")),
        (
            SyncApplyOutcome::Quarantined(QuarantineReason::Purged(head.asset)),
            Err("quarantined"),
        ),
    ];
    for (answer, expected) in answers {
        let judged = match settled(&world.b, &head, &answer, None, false) {
            Ok(Step::Waits(reason, _)) => Ok(reason),
            Ok(_) => panic!("{answer:?} is no success"),
            Err(failure) => Err(failure.kind),
        };
        assert_eq!(judged, expected, "{answer:?}");
    }
}

/// What a drain holds of a newer version closes the photo in the library that is open, and what it
/// let go opens it again.
#[tokio::test]
async fn the_open_library_hears_what_a_newer_version_made() {
    let mut world = World::new().await;
    let asset = world.import("beach.jpg");
    world.relay(asset).await;
    world.apply().await;
    let mut newer = world.push(asset);
    newer.manifest_cbor = vec![0xa0];
    let hold = Hold::pending(Hold::NEWER, "a newer version made it");
    let landing = Landing {
        kept: false,
        hold: Some(hold),
    };
    persist_page(&world.db, &page(vec![newer]), &[landing])
        .await
        .expect("lands");
    world.apply().await;
    assert!(world.b.set_caption(&asset, "x").is_err());

    forget(&world.db, &asset.to_string(), None)
        .await
        .expect("dropped");
    world.apply().await;
    world.b.set_caption(&asset, "x").expect("open again");
}

/// Entries verified before a library was given are brought in by the first sync that has it: the
/// store is asked for its heads, not for what is new.
#[tokio::test]
async fn heads_of_earlier_syncs_are_brought_in() {
    let mut world = World::new().await;
    let assets = ["one.jpg", "two.jpg"].map(|name| world.import(name));
    for asset in assets {
        world.relay(asset).await;
    }
    world.drain(Vec::new()).await;
    assert_eq!(world.apply().await.applied, 2);
    for asset in assets {
        world.converged(asset);
    }
}
