use capsule_core::crypto::keys::{AmkVersion, HybridSigningKey};
use capsule_core::crypto::verify_asset::{RejectReason, VerifyOutcome};
use tempfile::TempDir;

use super::super::sync_apply::tests::{Pair, entry, head_wire, pair};
use super::*;
use crate::lifecycle::{FAST_PARAMS, FeedRecords, QuarantineReason, SyncApplyOutcome};

/// The escrow of `album` as `ws` stores it.
fn escrow_of(ws: &Workspace, album: Uuid) -> BTreeMap<Uuid, Vec<u8>> {
    BTreeMap::from([(album, ws.album_key_escrow(&album).unwrap())])
}

/// Import a photo of `bytes` into `album` on `ws`.
fn import(staging: &TempDir, ws: &mut Workspace, album: Uuid, bytes: &[u8]) -> Uuid {
    let photo = staging.path().join(format!("{}.jpg", Uuid::now_v7()));
    std::fs::write(&photo, bytes).unwrap();
    ws.import_asset(album, &photo).unwrap()
}

/// #1491: the device was offline while another one rotated the album. The new key comes with the
/// escrow. The other device's new photo then applies, and the photo imported here in the meantime
/// is sealed at the new epoch.
#[test]
fn a_device_behind_takes_the_new_epoch_and_seals_its_photo_again() {
    let mut pair = pair();
    let album = pair.album;
    let stranded = import(
        &pair.staging,
        &mut pair.b,
        album,
        b"\xFF\xD8\xFF while offline",
    );
    assert_eq!(
        pair.a.rotate_epoch(album, &FeedRecords::default()).unwrap(),
        2
    );
    let later = import(
        &pair.staging,
        &mut pair.a,
        album,
        b"\xFF\xD8\xFF taken after it",
    );
    let wire = head_wire(&pair.a, later);
    let escrowed = escrow_of(&pair.a, album);
    let Pair { mut b, _libs, .. } = pair;
    assert_eq!(
        b.apply_remote_entry(entry(album, &wire, None)).unwrap(),
        SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(RejectReason::WrongEpoch))
    );
    assert_eq!(
        b.waiting_for(album, &wire.manifest_cbor).unwrap(),
        Some(SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(
            RejectReason::WrongEpoch
        )))
    );
    assert!(b.reseal_create(&stranded).is_err());

    assert_eq!(b.take_newer_epochs(&escrowed).unwrap(), [album]);
    assert!(b.take_newer_epochs(&escrowed).unwrap().is_empty());
    let root = b.root().to_path_buf();
    drop(b);
    let mut b = Workspace::open(&root, b"device b", FAST_PARAMS).unwrap();
    assert_eq!(b.waiting_for(album, &wire.manifest_cbor).unwrap(), None);
    let applied = b.apply_remote_entry(entry(album, &wire, None)).unwrap();
    assert!(applied.facts().is_some(), "{applied:?}");
    assert_eq!(b.verify(&stranded).unwrap(), VerifyOutcome::Accept);
    assert_eq!(b.reseal_create(&stranded).unwrap().to_epoch, 2);
    let create = b.asset(&stranded).unwrap().chain.records()[0].clone();
    assert_eq!(create.manifest.core.amk_version, AmkVersion(2));

    // The next epoch closes over the create as it was sealed the second time.
    b.rotate_epoch(album, &FeedRecords::default()).unwrap();
    assert_eq!(b.verify(&stranded).unwrap(), VerifyOutcome::Accept);
    // Its own escrow is the newer one now, and the older one changes nothing.
    assert!(b.take_newer_epochs(&escrowed).unwrap().is_empty());
    assert_eq!(b.album(&album).unwrap().current_epoch, 3);
}

/// An escrow that disagrees, one that does not open and one with another ledger root are not
/// followed.
#[test]
fn an_escrow_that_may_not_be_followed_changes_nothing() {
    let mut pair = pair();
    let album = pair.album;
    pair.a.rotate_epoch(album, &FeedRecords::default()).unwrap();
    let state = pair.a.album_store_snapshot().unwrap();
    let mut other_root = state.get(&album).unwrap().clone();
    let Some(PersistedAuthority::Reference(ledger)) = &mut other_root.authority else {
        panic!("the album runs on its ledger");
    };
    ledger.admin_pub = HybridSigningKey::generate().verifying_key();
    let other_root = other_root.seal_escrow(&pair.a.account.master).unwrap();

    let before = pair.b.album_key_escrow(&album).unwrap();
    for blob in [other_root, b"not an escrow".to_vec()] {
        let escrowed = BTreeMap::from([(album, blob)]);
        assert!(pair.b.take_newer_epochs(&escrowed).unwrap().is_empty());
        assert_eq!(pair.b.album(&album).unwrap().current_epoch, 1);
    }
    let held = pair.b.album_store_snapshot().unwrap();
    let held = held.get(&album).unwrap();
    assert!(held.escrow_matches(&before, &pair.b.account.master));

    // Two devices that each opened an epoch: neither takes the other's.
    pair.b.rotate_epoch(album, &FeedRecords::default()).unwrap();
    pair.a.rotate_epoch(album, &FeedRecords::default()).unwrap();
    let ahead = escrow_of(&pair.a, album);
    assert!(pair.b.take_newer_epochs(&ahead).unwrap().is_empty());
    assert_eq!(pair.b.album(&album).unwrap().current_epoch, 2);
}
