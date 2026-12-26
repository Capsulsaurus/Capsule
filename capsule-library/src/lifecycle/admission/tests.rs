use capsule_core::crypto::keys::AmkVersion;

use super::super::rebase::tests::edit_to_a_checkpoint;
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

/// Close the first epoch of `album` in `ws` over `admitted` and nothing else, as another build or
/// a device that held no more would.
fn close_over(ws: &mut Workspace, album: Uuid, admitted: impl IntoIterator<Item = (Uuid, Hash32)>) {
    let mut ledger = ws
        .authority(&album)
        .unwrap()
        .as_reference()
        .unwrap()
        .clone();
    ledger.record_admitted(admitted);
    let keys = ws.albums.get_mut(&album).unwrap();
    let write = keys.write_tier_signer().unwrap().verifying_key();
    ledger.attest_epoch(keys.admin_signer().unwrap(), AmkVersion(2), &write, true);
    keys.amks.insert(2, [7; 32]);
    keys.current_epoch = 2;
    ws.authorities.insert(album, ledger.into());
}

/// The library made an edit itself, and a build that covered creates alone closed its epoch. The
/// edit is not the user's to decide on: a sync, a push and a rotation each admit it, and it stays
/// admitted when the device that made it is revoked.
#[test]
fn an_own_edit_that_an_older_closing_left_out_is_admitted_without_a_question() {
    type Admit = fn(&mut Workspace, Uuid);
    let ways: [(&str, Admit); 3] = [
        ("sync", |ws, _| {
            ws.rebuild_admitted().unwrap();
        }),
        ("push", |ws, _| {
            ws.take_newer_epochs(&BTreeMap::new()).unwrap();
        }),
        ("rotation", |ws, album| {
            ws.rotate_epoch(album, &FeedRecords::default()).unwrap();
        }),
    ];
    for (way, admit) in ways {
        let mut pair = pair();
        pair.a.set_caption(&pair.asset, "Lake").unwrap();
        let create = statement_hash(&pair);
        close_over(&mut pair.a, pair.album, [(pair.asset, create)]);
        let whole = |ws: &Workspace| ws.chain_is_admitted(ws.asset(&pair.asset).unwrap());
        assert!(!whole(&pair.a), "{way}: the edit is late");
        assert_eq!(pair.a.late_assets(), [], "{way}: and no question");

        admit(&mut pair.a, pair.album);

        assert!(whole(&pair.a), "{way}");
        let maker = pair.a.device_id();
        revoke(&mut pair.a, maker);
        assert_eq!(pair.a.late_assets(), [], "{way}");
        let verdict = pair.a.verify(&pair.asset).unwrap();
        assert_eq!(verdict, VerifyOutcome::Accept, "{way}");
    }
}

/// Whoever reads the chain is given an admitted checkpoint in place of the records it replaced, so
/// a late one among those holds nothing back. A late checkpoint stands for nothing, and a late
/// record that no checkpoint replaced counts as ever.
#[test]
fn a_late_record_behind_an_admitted_checkpoint_holds_nothing_back() {
    let mut pair = pair();
    edit_to_a_checkpoint(&mut pair.a, pair.asset);
    let records = pair.a.asset(&pair.asset).unwrap().chain.records().to_vec();
    let named = |record: &ProvenanceRecord| (pair.asset, record.manifest.statement_hash());
    let create = named(&records[0]);
    let checkpoint = named(records.last().unwrap());
    let replaced = &records.last().unwrap().manifest.core.checkpoint;
    assert_eq!(
        replaced.as_ref().unwrap().replaced.len(),
        records.len() - 2,
        "it replaced all but the create"
    );
    let open = pair.a.authority(&pair.album).unwrap().as_reference();
    let open = open.unwrap().clone();
    let mut whole_over = |admitted: Vec<(Uuid, Hash32)>| {
        pair.a.authorities.insert(pair.album, open.clone().into());
        close_over(&mut pair.a, pair.album, admitted);
        pair.a.chain_is_admitted(pair.a.asset(&pair.asset).unwrap())
    };
    assert!(whole_over(vec![create, checkpoint]));
    assert!(!whole_over(vec![checkpoint]), "the create is late");
    assert!(!whole_over(vec![create]), "the checkpoint is late too");
    let all_before = records[..records.len() - 1].iter().map(named).collect();
    assert!(!whole_over(all_before), "the checkpoint alone is late");
}

/// An epoch closed by a build that covered creates alone: the edits made under it are late now.
/// A live device's are taken as before, and a revoked one's wait for the user.
#[test]
fn an_edit_from_before_every_change_was_covered_waits_only_for_a_revoked_device() {
    let mut pair = pair();
    pair.a.set_caption(&pair.asset, "Lake").unwrap();
    let hash = statement_hash(&pair);
    close_over(&mut pair.b, pair.album, [(pair.asset, hash)]);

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

/// A photo that another account's device put in the pair's album, with that account's workspace.
fn members_photo(pair: &Pair) -> (tempfile::TempDir, Workspace, Uuid) {
    let dir = tempfile::TempDir::new().unwrap();
    let mut member =
        Workspace::create_with_params(&dir.path().join("lib"), b"member", FAST_PARAMS).unwrap();
    member.apply_album_store(&pair.b.album_store_snapshot().unwrap());
    let file = dir.path().join("theirs.jpg");
    std::fs::write(&file, b"\xFF\xD8\xFF a member's photo").unwrap();
    let photo = member.import_asset(pair.album, &file).unwrap();
    (dir, member, photo)
}

/// How `b` stands to the create of `photo`, which `maker` holds, once `b` rotated over a feed that
/// lists it. `None` when the album had to wait.
fn rotated_over(
    b: &mut Workspace,
    maker: &Workspace,
    album: Uuid,
    photo: Uuid,
) -> Option<Admission> {
    let mut feed = FeedRecords::default();
    let chain = [head_wire(maker, photo).manifest_cbor];
    b.note_feed_chain(&mut feed, album, photo, &chain).unwrap();
    match b.rotate_epoch(album, &feed) {
        Ok(_) => {}
        Err(crate::lifecycle::LifecycleError::CreatesUnsettled { creates: 1, .. }) => return None,
        Err(error) => panic!("{error}"),
    }
    let create = &maker.asset(&photo).unwrap().chain.records()[0];
    Some(admission(
        b,
        (album, photo),
        &create.manifest.statement_hash(),
    ))
}

/// #1803: a member's photo is admitted where the member's devices are known here, and otherwise
/// left out. Either way it does not stop the owner's rotation.
#[test]
fn a_members_photo_is_admitted_where_its_devices_are_known_and_never_stops_a_rotation() {
    let mut pair = pair();
    let (_dir, member, photo) = members_photo(&pair);
    let album = pair.album;
    let unknown = rotated_over(&mut pair.b, &member, album, photo);
    assert_eq!(unknown, Some(Admission::Late));

    let mut next = crate::lifecycle::sync_apply::tests::pair();
    let (_other, member, photo) = members_photo(&next);
    next.b
        .trust_author(
            member.user_id(),
            &member.user_ik_public(),
            member.device_directory(),
        )
        .unwrap();
    let album = next.album;
    let known = rotated_over(&mut next.b, &member, album, photo);
    assert_eq!(known, Some(Admission::Admitted));
}

/// Nothing new is taken from an account that was ended, so a closing leaves its photo out.
#[test]
fn a_photo_of_an_ended_account_is_left_out_of_a_closing() {
    let mut pair = pair();
    let (_dir, member, photo) = members_photo(&pair);
    pair.b
        .trust_author(
            member.user_id(),
            &member.user_ik_public(),
            member.device_directory(),
        )
        .unwrap();
    pair.b
        .note_revocation(member.user_id(), &member.revoke_own_account())
        .unwrap();
    let ended = rotated_over(&mut pair.b, &member, pair.album, photo);
    assert_eq!(ended, Some(Admission::Late));
}

/// A photo made before the server gave the account its id names the id the library had then. The
/// device that signed it is still the account's own, so it is admitted and not dropped.
#[test]
fn a_photo_signed_under_the_accounts_former_id_is_admitted() {
    let mut pair = pair();
    let now = pair.a.account.user_id;
    pair.a.account.user_id = Uuid::now_v7();
    let mut core = pair.a.directory.core.clone();
    core.user_id = pair.a.account.user_id;
    pair.a.directory = core.sign(&pair.a.account.user_ik);
    let file = pair.staging.path().join("before.jpg");
    std::fs::write(&file, b"\xFF\xD8\xFF before the account had its id").unwrap();
    let photo = pair.a.import_asset(pair.album, &file).unwrap();
    let core = &pair.a.asset(&photo).unwrap().chain.records()[0]
        .manifest
        .core;
    assert_ne!(core.created_by_user, now);
    let album = pair.album;
    let former = rotated_over(&mut pair.b, &pair.a, album, photo);
    assert_eq!(former, Some(Admission::Admitted));
}

/// A device of the account that this one has not heard of may be an honest new one, so the epoch
/// stays open until its record can be verified.
#[test]
fn a_photo_of_an_own_device_not_listed_yet_keeps_the_epoch_open() {
    let mut pair = pair();
    let maker = pair.a.device_id();
    let mut core = pair.b.directory.core.clone();
    core.devices.retain(|device| device.device_id != maker);
    pair.b.directory = core.sign(&pair.b.account.user_ik);
    let (album, photo) = (pair.album, pair.asset);
    assert_eq!(rotated_over(&mut pair.b, &pair.a, album, photo), None);
}
