use capsule_core::crypto::keys::AmkVersion;

use super::super::superseded::tests::Server;
use super::super::sync_apply::tests::{Pair, entry, head_wire, pair};
use super::*;
use crate::lifecycle::FAST_PARAMS;

const FIRST: AmkVersion = AmkVersion(1);

/// How `ws` stands to the create of the pair's asset.
fn admission(ws: &Workspace, pair: (Uuid, Uuid), create_hash: &Hash32) -> Admission {
    let (album, asset) = pair;
    let authority = ws.authority(&album).unwrap();
    authority.admission(FIRST, &asset, create_hash)
}

fn create_hash(pair: &Pair) -> Hash32 {
    create_of(pair.a.asset(&pair.asset).unwrap())
        .unwrap()
        .statement_hash()
}

/// Mark `a`, the device that made the asset, revoked in the directory `b` goes by.
fn revoke_a(pair: &mut Pair) {
    revoke(&mut pair.b, pair.a.account.device.device_id);
}

/// Mark `revoked` as such in the directory `ws` goes by.
pub(in crate::lifecycle) fn revoke(ws: &mut Workspace, revoked: Uuid) {
    let mut core = ws.directory.core.clone();
    core.directory_version += 1;
    for device in &mut core.devices {
        if device.device_id == revoked {
            device.revoked_at = Some("2026-06-01T00:00:00Z".into());
        }
    }
    ws.directory = core.sign(&ws.account.user_ik);
}

#[test]
fn a_rotation_admits_every_create_the_library_holds() {
    let mut pair = pair();
    let hash = create_hash(&pair);
    pair.a
        .rotate_epoch(pair.album, &FeedCreates::default())
        .unwrap();
    let authority = pair.a.authority(&pair.album).unwrap();
    let admitted = authority.creates_of(FIRST).unwrap();
    assert!(admitted.contains(&pair.asset, &hash));
    assert_eq!(admitted.len(), 1);
    assert_eq!(pair.a.verify(&pair.asset).unwrap(), VerifyOutcome::Accept);
}

/// A purge keeps the chain, and another device that reads it judges the create first.
#[test]
fn a_rotation_admits_the_create_of_a_purged_asset() {
    let mut pair = pair();
    let hash = create_hash(&pair);
    pair.a.soft_delete(&pair.asset, 30).unwrap();
    let later = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24 * 31);
    pair.a.purge_at(&pair.asset, later).unwrap();
    assert!(pair.a.asset(&pair.asset).is_none());
    pair.a
        .rotate_epoch(pair.album, &FeedCreates::default())
        .unwrap();
    let ids = (pair.album, pair.asset);
    assert_eq!(admission(&pair.a, ids, &hash), Admission::Admitted);
}

/// A photo the last closing left out is admitted by the next one, while the device that made it is
/// live. After that its revocation changes nothing.
#[test]
fn a_rotation_admits_a_late_create_the_feed_holds() {
    let mut pair = pair();
    let hash = create_hash(&pair);
    let ids = (pair.album, pair.asset);
    pair.b
        .rotate_epoch(pair.album, &FeedCreates::default())
        .unwrap();
    let wire = head_wire(&pair.a, pair.asset);
    let mut feed = FeedCreates::default();
    pair.b
        .note_feed_create(&mut feed, pair.album, pair.asset, &wire.manifest_cbor)
        .unwrap();
    assert_eq!(admission(&pair.b, ids, &hash), Admission::Late);
    pair.b.rotate_epoch(pair.album, &feed).unwrap();
    revoke_a(&mut pair);
    let applied = pair.b.apply_remote_entry(entry(pair.album, &wire, None));
    assert!(applied.as_ref().unwrap().facts().is_some(), "{applied:?}");
}

/// The other device rotated before it heard of the photo. The photo is the account's own, so
/// syncing it admits it, and it stays admitted across a reopen and the next rotation.
#[test]
fn a_late_create_of_an_own_device_is_admitted_as_it_is_adopted() {
    let mut pair = pair();
    let hash = create_hash(&pair);
    let ids = (pair.album, pair.asset);
    pair.b
        .rotate_epoch(pair.album, &FeedCreates::default())
        .unwrap();
    assert_eq!(admission(&pair.b, ids, &hash), Admission::Late);
    pair.adopt_create();
    assert_eq!(admission(&pair.b, ids, &hash), Admission::Admitted);

    let Pair { b, _libs, .. } = pair;
    let root = b.root().to_path_buf();
    drop(b);
    let mut b = Workspace::open(&root, b"device b", FAST_PARAMS).unwrap();
    assert_eq!(admission(&b, ids, &hash), Admission::Admitted);
    b.rotate_epoch(ids.0, &FeedCreates::default()).unwrap();
    assert_eq!(admission(&b, ids, &hash), Admission::Admitted);
    assert_eq!(b.verify(&ids.1).unwrap(), VerifyOutcome::Accept);
}

/// A device revoked since may have made the photo before or after. Nothing in the bytes says
/// which, so it waits for the user, and is neither refused nor applied.
#[test]
fn a_late_create_of_a_revoked_device_waits_for_the_users_decision() {
    let mut pair = pair();
    pair.b
        .rotate_epoch(pair.album, &FeedCreates::default())
        .unwrap();
    revoke_a(&mut pair);
    let wire = head_wire(&pair.a, pair.asset);
    let apply = |b: &Workspace| {
        b.apply_remote_entry(entry(pair.album, &wire, None))
            .unwrap()
    };
    assert_eq!(
        apply(&pair.b),
        SyncApplyOutcome::Pending(PendingReason::NotAdmitted)
    );
    let waits = |b: &Workspace| b.waiting_for(pair.album, &wire.manifest_cbor).unwrap();
    assert_eq!(
        waits(&pair.b),
        Some(SyncApplyOutcome::Pending(PendingReason::NotAdmitted))
    );

    let mut torn = head_wire(&pair.a, pair.asset);
    torn.metadata_blob[0] ^= 1;
    let head = entry(pair.album, &torn, None).head();
    assert!(!pair.b.admit_late_create(head).unwrap());

    let head = entry(pair.album, &wire, None).head();
    assert!(pair.b.admit_late_create(head).unwrap());
    assert!(apply(&pair.b).facts().is_some());
    assert_eq!(waits(&pair.b), None);
    // Admitted once, it waits for nothing more.
    assert!(!pair.b.admit_late_create(head).unwrap());
}

/// A device that cannot write holds the late photo and cannot admit it, so nobody else may see it
/// yet: its local original is kept, whatever the server holds.
#[test]
fn an_original_is_kept_until_its_create_is_admitted() {
    let mut pair = pair();
    pair.b
        .rotate_epoch(pair.album, &FeedCreates::default())
        .unwrap();
    let write_key = pair
        .b
        .albums
        .get_mut(&pair.album)
        .unwrap()
        .write_tier
        .take();
    pair.adopt_create();
    let release = |b: &Workspace| {
        b.release_superseded(&Server { holds: true }, pair.asset)
            .unwrap()
            .is_release()
    };
    assert_eq!(pair.b.verify(&pair.asset).unwrap(), VerifyOutcome::Accept);
    assert!(!release(&pair.b));

    pair.b.albums.get_mut(&pair.album).unwrap().write_tier = write_key;
    pair.b.admit_if_late(&pair.asset).unwrap();
    assert!(release(&pair.b));
}
