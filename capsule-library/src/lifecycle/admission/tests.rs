use capsule_core::crypto::keys::AmkVersion;

use super::super::superseded::tests::Server;
use super::super::sync_apply::tests::{
    Pair, adopted_pair, entry, head_wire, history_of, live_wire, pair,
};
use super::*;
use crate::lifecycle::{Adoption, FAST_PARAMS};

const FIRST: AmkVersion = AmkVersion(1);

/// How `ws` stands to the create of the pair's asset.
fn admission(ws: &Workspace, pair: (Uuid, Uuid), statement_hash: &Hash32) -> Admission {
    let (album, asset) = pair;
    let authority = ws.authority(&album).unwrap();
    authority.admission(FIRST, &asset, statement_hash)
}

fn statement_hash(pair: &Pair) -> Hash32 {
    let create = &pair.a.asset(&pair.asset).unwrap().chain.records()[0];
    create.manifest.statement_hash()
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
    let hash = statement_hash(&pair);
    pair.a
        .rotate_epoch(pair.album, &FeedRecords::default())
        .unwrap();
    let authority = pair.a.authority(&pair.album).unwrap();
    let admitted = authority.records_of(FIRST).unwrap();
    assert!(admitted.contains(&pair.asset, &hash));
    assert_eq!(admitted.len(), 1);
    assert_eq!(pair.a.verify(&pair.asset).unwrap(), VerifyOutcome::Accept);
}

/// A purge keeps the chain, and another device that reads it judges the create first.
#[test]
fn a_rotation_admits_the_create_of_a_purged_asset() {
    let mut pair = pair();
    let hash = statement_hash(&pair);
    pair.a.soft_delete(&pair.asset, 30).unwrap();
    let long_after = "2100-01-01T00:00:00Z".parse().unwrap();
    pair.a.purge_at(&pair.asset, long_after).unwrap();
    assert!(pair.a.asset(&pair.asset).is_none());
    pair.a
        .rotate_epoch(pair.album, &FeedRecords::default())
        .unwrap();
    let ids = (pair.album, pair.asset);
    assert_eq!(admission(&pair.a, ids, &hash), Admission::Admitted);
}

/// A photo the last closing left out is admitted by the next one, while the device that made it is
/// live. After that its revocation changes nothing.
#[test]
fn a_rotation_admits_a_late_create_the_feed_holds() {
    let mut pair = pair();
    let hash = statement_hash(&pair);
    let ids = (pair.album, pair.asset);
    pair.b
        .rotate_epoch(pair.album, &FeedRecords::default())
        .unwrap();
    let wire = head_wire(&pair.a, pair.asset);
    let mut feed = FeedRecords::default();
    pair.b
        .note_feed_chain(
            &mut feed,
            pair.album,
            pair.asset,
            std::slice::from_ref(&wire.manifest_cbor),
        )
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
    let hash = statement_hash(&pair);
    let ids = (pair.album, pair.asset);
    pair.b
        .rotate_epoch(pair.album, &FeedRecords::default())
        .unwrap();
    assert_eq!(admission(&pair.b, ids, &hash), Admission::Late);
    pair.adopt_create();
    assert_eq!(admission(&pair.b, ids, &hash), Admission::Admitted);

    let Pair { b, _libs, .. } = pair;
    let root = b.root().to_path_buf();
    drop(b);
    let mut b = Workspace::open(&root, b"device b", FAST_PARAMS).unwrap();
    assert_eq!(admission(&b, ids, &hash), Admission::Admitted);
    b.rotate_epoch(ids.0, &FeedRecords::default()).unwrap();
    assert_eq!(admission(&b, ids, &hash), Admission::Admitted);
    assert_eq!(b.verify(&ids.1).unwrap(), VerifyOutcome::Accept);
}

/// A device revoked since may have made the photo before or after. Nothing in the bytes says
/// which, so it waits for the user, and is neither refused nor applied.
#[test]
fn a_late_create_of_a_revoked_device_waits_for_the_users_decision() {
    let mut pair = pair();
    pair.b
        .rotate_epoch(pair.album, &FeedRecords::default())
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
    let refused = pair.b.admit_late_records(head, &[]).unwrap();
    assert!(matches!(refused, LateAdmission::Refused(_)), "{refused:?}");

    let head = entry(pair.album, &wire, None).head();
    assert_eq!(
        pair.b.admit_late_records(head, &[]).unwrap(),
        LateAdmission::Admitted(1)
    );
    assert!(apply(&pair.b).facts().is_some());
    assert_eq!(waits(&pair.b), None);
    // Admitted once, it waits for nothing more.
    assert_eq!(
        pair.b.admit_late_records(head, &[]).unwrap(),
        LateAdmission::NothingLate
    );
}

/// A device that cannot write holds the late photo and cannot admit it, so nobody else may see it
/// yet: its local original is kept, whatever the server holds.
#[test]
fn an_original_is_kept_until_its_create_is_admitted() {
    let mut pair = pair();
    pair.b
        .rotate_epoch(pair.album, &FeedRecords::default())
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

/// Every record of the epoch is admitted: an edit and a delete as well as the create.
#[test]
fn a_rotation_admits_every_change_the_library_holds() {
    let mut pair = pair();
    pair.a.set_caption(&pair.asset, "Lake").unwrap();
    pair.a.soft_delete(&pair.asset, 30).unwrap();
    pair.a
        .rotate_epoch(pair.album, &FeedRecords::default())
        .unwrap();
    let admitted = pair.a.authority(&pair.album).unwrap().records_of(FIRST);
    assert_eq!(admitted.unwrap().len(), 3);
    assert_eq!(pair.a.verify(&pair.asset).unwrap(), VerifyOutcome::Accept);
}

/// What a removed writer can do: it keeps the write key of its last epoch and knows the current
/// head of a photo, and signs the next record on it. The record is held, the photo stands, and
/// once the user admits it, it applies.
#[test]
fn a_change_a_removed_writer_signs_on_the_current_head_is_held() {
    for delete in [false, true] {
        let (mut pair, _) = adopted_pair();
        pair.b
            .rotate_epoch(pair.album, &FeedRecords::default())
            .unwrap();
        revoke_a(&mut pair);
        let head = pair.b.asset(&pair.asset).unwrap().chain.head();
        if delete {
            pair.a.soft_delete(&pair.asset, 0).unwrap();
        } else {
            pair.a.set_caption(&pair.asset, "after removal").unwrap();
        }
        let wire = live_wire(&pair.a, pair.asset);
        let late = entry(pair.album, &wire, head).head();
        let (outcome, adoption) = pair.b.adopt_remote_head(late).unwrap();
        assert_eq!(
            outcome,
            SyncApplyOutcome::Pending(PendingReason::NotAdmitted)
        );
        assert_eq!(adoption, None);
        assert_eq!(pair.b.asset(&pair.asset).unwrap().chain.head(), head);

        let history = history_of(&pair.a, pair.asset);
        assert_eq!(
            pair.b.admit_late_records(late, &history).unwrap(),
            LateAdmission::Admitted(1)
        );
        let (_, adoption) = pair.b.adopt_remote_head(late).unwrap();
        assert_eq!(adoption, Some(Adoption::Advanced));
    }
}

/// A live device of the account edited the photo before it heard of the new epoch. Its edit is
/// taken, admitted, and closed over next time, so revoking the device later changes nothing.
#[test]
fn a_late_change_of_an_own_device_is_admitted_as_it_is_adopted() {
    let (mut pair, _) = adopted_pair();
    pair.b
        .rotate_epoch(pair.album, &FeedRecords::default())
        .unwrap();
    let head = pair.b.asset(&pair.asset).unwrap().chain.head();
    pair.a.set_caption(&pair.asset, "Lake").unwrap();
    let wire = head_wire(&pair.a, pair.asset);
    let late = pair.a.asset(&pair.asset).unwrap().chain.records()[1]
        .manifest
        .statement_hash();
    let ids = (pair.album, pair.asset);
    assert_eq!(admission(&pair.b, ids, &late), Admission::Late);
    let (_, adoption) = pair
        .b
        .adopt_remote_head(entry(pair.album, &wire, head).head())
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Advanced));
    assert_eq!(admission(&pair.b, ids, &late), Admission::Admitted);
    pair.b
        .rotate_epoch(pair.album, &FeedRecords::default())
        .unwrap();
    revoke_a(&mut pair);
    assert_eq!(pair.b.verify(&pair.asset).unwrap(), VerifyOutcome::Accept);
}

/// The feed holds an edit of a photo the library holds without it. The closing admits the edit,
/// so it applies after the device that made it is revoked.
#[test]
fn a_rotation_admits_a_change_only_the_feed_holds() {
    let (mut pair, create) = adopted_pair();
    let head = pair.b.asset(&pair.asset).unwrap().chain.head();
    pair.a.set_caption(&pair.asset, "Lake").unwrap();
    let wire = head_wire(&pair.a, pair.asset);
    let mut feed = FeedRecords::default();
    let chain = [create.manifest_cbor, wire.manifest_cbor.clone()];
    pair.b
        .note_feed_chain(&mut feed, pair.album, pair.asset, &chain)
        .unwrap();
    pair.b.rotate_epoch(pair.album, &feed).unwrap();
    revoke_a(&mut pair);
    let (_, adoption) = pair
        .b
        .adopt_remote_head(entry(pair.album, &wire, head).head())
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Advanced));
}

/// An epoch closed by a build that covered creates alone: the edits made under it are late now.
/// A live device's are taken as before, and a revoked one's wait for the user.
#[test]
fn an_edit_from_before_every_change_was_covered_waits_only_for_a_revoked_device() {
    let mut pair = pair();
    pair.a.set_caption(&pair.asset, "Lake").unwrap();
    let hash = statement_hash(&pair);
    let mut ledger = pair
        .b
        .authority(&pair.album)
        .unwrap()
        .as_reference()
        .unwrap()
        .clone();
    ledger.record_admitted([(pair.asset, hash)]);
    let admin = pair.b.album(&pair.album).unwrap().admin_signer().unwrap();
    let write = pair.b.album(&pair.album).unwrap().write_tier_signer();
    let write = write.unwrap().verifying_key();
    ledger.attest_epoch(admin, AmkVersion(2), &write, true);
    pair.b.authorities.insert(pair.album, ledger.into());

    let wire = head_wire(&pair.a, pair.asset);
    let prior = ProvenanceRecord::decode(&wire.manifest_cbor)
        .unwrap()
        .prior_provenance_hash;
    let apply = |b: &Workspace| {
        b.apply_remote_entry(entry(pair.album, &wire, prior))
            .unwrap()
    };
    assert!(apply(&pair.b).facts().is_some());
    revoke(&mut pair.b, pair.a.device_id());
    assert_eq!(
        apply(&pair.b),
        SyncApplyOutcome::Pending(PendingReason::NotAdmitted)
    );
}
