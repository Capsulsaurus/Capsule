use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use capsule_core::crypto::verify_asset::VerifyOutcome;
use capsule_core::domain::StackType;
use capsule_core::metadata::crdt::Stamp;
use capsule_core::sidecar::sidecar_v1::CullFlag;
use capsule_core::sidecar::{RegionShape, StackMembership, StackRole};
use uuid::Uuid;

use super::super::sync_apply::tests::{
    Pair, Wire, adopted_pair, entry, head_wire, history_of, live_wire,
};
use super::*;
use crate::lifecycle::FeedRecords;
use crate::lifecycle::import::{WriteFault, with_write_fault};

/// What the server and the two devices do about `wire`, a record `a` had accepted: `b` pulls it.
fn pull(pair: &mut Pair, wire: &Wire, head: Option<Hash32>) -> Option<Adoption> {
    let (outcome, adoption) = pair
        .b
        .adopt_remote_head(entry(pair.album, wire, head).head())
        .unwrap();
    assert!(outcome.facts().is_some(), "{outcome:?}");
    adoption
}

fn head(ws: &Workspace, asset: Uuid) -> Option<Hash32> {
    ws.asset(&asset).unwrap().chain.head()
}

fn caption(ws: &Workspace, asset: Uuid) -> Option<String> {
    ws.asset(&asset).unwrap().sidecar.caption.get().cloned()
}

/// `a` takes the records `b` signed on top of its own, as it would from the feed.
fn a_takes_bs_records(pair: &mut Pair) {
    let known = pair.a.asset(&pair.asset).unwrap().chain.records().len();
    let records = pair.b.asset(&pair.asset).unwrap().chain.records().to_vec();
    assert_eq!(
        records[known - 1].record_hash(),
        head(&pair.a, pair.asset).unwrap(),
        "b builds on what a had accepted"
    );
    let wire = live_wire(&pair.b, pair.asset);
    let history = history_of(&pair.b, pair.asset);
    let prior = records.last().unwrap().prior_provenance_hash;
    let (_, adoption) = pair
        .a
        .adopt_remote_history(
            entry(pair.album, &wire, prior).head(),
            &history,
            Path::new("/nonexistent"),
        )
        .unwrap();
    assert!(adoption.is_some_and(Adoption::holds), "{adoption:?}");
}

/// Two devices edit one photo apart. The one the server took second makes its edits again on the
/// other's, and both hold the same photo with nothing lost.
#[test]
fn two_devices_edit_apart_and_converge() {
    let (mut pair, _) = adopted_pair();
    let asset = pair.asset;
    let shared = head(&pair.b, asset);

    pair.a.set_caption(&asset, "Lake").unwrap();
    let from_a = head_wire(&pair.a, asset);
    pair.a.tag_add(&asset, "a-only").unwrap();

    pair.b.tag_add(&asset, "b-only").unwrap();
    pair.b.set_caption(&asset, "Pond").unwrap();
    pair.b.set_cull(&asset, CullFlag::Pick).unwrap();
    let region = pair
        .b
        .add_region(
            &asset,
            RegionShape::Circle {
                cx: 0.5,
                cy: 0.5,
                r: 0.1,
            },
        )
        .unwrap();

    // Only a's caption was accepted when b pulls.
    assert_eq!(pull(&mut pair, &from_a, shared), Some(Adoption::Rebased));
    let held = pair.b.asset(&asset).unwrap();
    assert_eq!(
        held.chain.records().len(),
        3,
        "create, a's edit, b's edits in one"
    );
    assert!(held.sidecar.deepest_write() <= 3);
    assert_eq!(held.sidecar.caption.superseded[0].value, "Lake");
    assert_eq!(caption(&pair.b, asset).as_deref(), Some("Pond"));
    assert_eq!(pair.b.verify(&asset).unwrap(), VerifyOutcome::Accept);

    // Then a pulls b's, while holding a tag the server had not taken.
    let wire = live_wire(&pair.b, asset);
    let prior = pair.b.asset(&asset).unwrap().chain.records()[2].prior_provenance_hash;
    let (_, adoption) = pair
        .a
        .adopt_remote_head(entry(pair.album, &wire, prior).head())
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Rebased));

    // And b takes a's new record, which has everything.
    let wire = live_wire(&pair.a, asset);
    let prior = head(&pair.b, asset);
    assert_eq!(pull(&mut pair, &wire, prior), Some(Adoption::Advanced));
    assert_eq!(head(&pair.a, asset), head(&pair.b, asset));
    for ws in [&pair.a, &pair.b] {
        assert_eq!(caption(ws, asset).as_deref(), Some("Pond"));
        assert_eq!(ws.cull_flag(&asset), CullFlag::Pick);
        assert_eq!(ws.regions(&asset)[0].0, region);
        assert_eq!(
            ws.asset(&asset).unwrap().sidecar.tags_user.value(),
            BTreeSet::from(["harbour", "a-only", "b-only"].map(String::from))
        );
        assert_eq!(ws.verify(&asset).unwrap(), VerifyOutcome::Accept);
    }
}

/// A clock years ahead does not decide: the device that syncs second wins, and the edit that
/// follows wins over both.
#[test]
fn a_fast_clock_wins_nothing() {
    let (mut pair, _) = adopted_pair();
    let asset = pair.asset;
    let shared = head(&pair.b, asset);
    let device = pair.a.account.device.device_id;
    pair.a
        .append_lifecycle(&asset, Action::MetadataUpdate, None, |s, _| {
            s.caption.set(
                "from 2099".into(),
                Stamp::new(2, "2099-01-01T00:00:00Z", device),
            );
        })
        .unwrap();
    let from_a = head_wire(&pair.a, asset);
    pair.b.set_caption(&asset, "now").unwrap();
    assert_eq!(pull(&mut pair, &from_a, shared), Some(Adoption::Rebased));
    assert_eq!(caption(&pair.b, asset).as_deref(), Some("now"));
}

/// The rebased state is the one on disk: a reopened library holds it and goes on from it.
#[test]
fn a_rebased_asset_survives_a_reopen() {
    let (mut pair, _) = adopted_pair();
    let asset = pair.asset;
    let shared = head(&pair.b, asset);
    pair.a.set_caption(&asset, "Lake").unwrap();
    let from_a = head_wire(&pair.a, asset);
    pair.b.set_cull(&asset, CullFlag::Reject).unwrap();
    assert_eq!(pull(&mut pair, &from_a, shared), Some(Adoption::Rebased));
    let expected = head(&pair.b, asset);

    let root = pair.b.root().to_path_buf();
    let Pair { b, _libs, .. } = pair;
    drop(b);
    let mut b = Workspace::open(&root, b"device b", crate::lifecycle::FAST_PARAMS).unwrap();
    assert_eq!(head(&b, asset), expected);
    assert_eq!(caption(&b, asset).as_deref(), Some("Lake"));
    assert_eq!(b.cull_flag(&asset), CullFlag::Reject);
    b.set_caption(&asset, "again").unwrap();
    assert_eq!(b.verify(&asset).unwrap(), VerifyOutcome::Accept);
}

/// An edit the accepted record already has needs no record of its own.
#[test]
fn nothing_to_make_again_signs_nothing() {
    let (mut pair, _) = adopted_pair();
    let asset = pair.asset;
    let shared = head(&pair.b, asset);
    pair.a.soft_delete(&asset, 30).unwrap();
    pair.b.soft_delete(&asset, 7).unwrap();
    let mut from_a = head_wire(&pair.a, asset);
    // The feed serves the live metadata blob beside a record that binds none.
    from_a.metadata_blob = live_wire(&pair.a, asset).metadata_blob;
    assert_eq!(pull(&mut pair, &from_a, shared), Some(Adoption::Rebased));
    assert_eq!(head(&pair.a, asset), head(&pair.b, asset));
    assert!(pair.b.is_trashed(&asset));
}

/// A delete made apart from an edit is signed again on the edit, and keeps its retention.
#[test]
fn a_delete_is_made_again_on_the_other_devices_edit() {
    let (mut pair, _) = adopted_pair();
    let asset = pair.asset;
    let shared = head(&pair.b, asset);
    pair.a.set_caption(&asset, "Lake").unwrap();
    let from_a = head_wire(&pair.a, asset);
    pair.b.soft_delete(&asset, 7).unwrap();
    let until = pair.b.trash_entry(&asset).unwrap().retention_until;
    assert_eq!(pull(&mut pair, &from_a, shared), Some(Adoption::Rebased));
    assert!(pair.b.is_trashed(&asset));
    assert_eq!(pair.b.trash_entry(&asset).unwrap().retention_until, until);
    assert_eq!(caption(&pair.b, asset).as_deref(), Some("Lake"));
    a_takes_bs_records(&mut pair);
    assert!(pair.a.is_trashed(&asset));
}

/// An edit and a delete made again are one write, so a crash in it leaves the held chain whole and
/// the next pull makes both again. The original is not needed: it may have been evicted.
#[test]
fn records_made_again_land_together_without_the_original() {
    let (mut pair, _) = adopted_pair();
    let asset = pair.asset;
    std::fs::remove_file(pair.b.original_path(&asset).unwrap()).unwrap();
    let shared = head(&pair.b, asset);
    pair.a.set_caption(&asset, "Lake").unwrap();
    let from_a = head_wire(&pair.a, asset);
    pair.b.tag_add(&asset, "b-only").unwrap();
    pair.b.soft_delete(&asset, 7).unwrap();
    let before = head(&pair.b, asset);

    let wire = entry(pair.album, &from_a, shared);
    with_write_fault(WriteFault::Crash, 0, || {
        pair.b.adopt_remote_head(wire.head())
    })
    .expect_err("the process dies");
    assert_eq!(head(&pair.b, asset), before);
    let root = pair.b.root().to_path_buf();
    let Pair {
        a, b, album, _libs, ..
    } = pair;
    drop(b);
    let mut b = Workspace::open(&root, b"device b", crate::lifecycle::FAST_PARAMS).unwrap();
    assert_eq!(head(&b, asset), before);

    let wire = entry(album, &from_a, shared);
    // A second write would meet this fault.
    let (_, adoption) =
        with_write_fault(WriteFault::Crash, 1, || b.adopt_remote_head(wire.head())).unwrap();
    assert_eq!(adoption, Some(Adoption::Rebased));
    let held = b.asset(&asset).unwrap();
    assert_eq!(held.chain.records().len(), 4);
    assert!(held.sidecar.tags_user.value().contains("b-only"));
    assert_eq!(caption(&b, asset).as_deref(), Some("Lake"));
    assert!(b.is_trashed(&asset));
    assert!(!b.has_original(&asset));
    drop(a);
}

/// Several records behind, with an edit of its own: the fetched history fills the gap.
#[test]
fn a_device_several_records_behind_catches_up_from_the_history() {
    let (mut pair, _) = adopted_pair();
    let asset = pair.asset;
    pair.b.set_caption(&asset, "Pond").unwrap();
    for tag in ["one", "two", "three"] {
        pair.a.tag_add(&asset, tag).unwrap();
    }
    pair.a.set_caption(&asset, "Lake").unwrap();
    let wire = live_wire(&pair.a, asset);
    let mut history = history_of(&pair.a, asset);
    let prior = pair.a.asset(&asset).unwrap().chain.records()[4].prior_provenance_hash;
    // Without the history the entry cannot be placed, and nothing changes.
    let before = head(&pair.b, asset);
    assert_eq!(pull(&mut pair, &wire, prior), Some(Adoption::Diverged));
    assert_eq!(head(&pair.b, asset), before);

    // A history with a record missing does not fill it either.
    let whole = history.clone();
    history.remove(2);
    let none = Path::new("/nonexistent");
    let album = pair.album;
    let (outcome, adoption) = pair
        .b
        .adopt_remote_history(entry(album, &wire, prior).head(), &history, none)
        .unwrap();
    assert!(outcome.facts().is_none() && adoption.is_none());
    assert_eq!(head(&pair.b, asset), before);

    let (_, adoption) = pair
        .b
        .adopt_remote_history(entry(album, &wire, prior).head(), &whole, none)
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Rebased));
    assert_eq!(caption(&pair.b, asset).as_deref(), Some("Pond"));
    a_takes_bs_records(&mut pair);
    assert_eq!(head(&pair.a, asset), head(&pair.b, asset));
}

/// `ws` signs an edit of `asset` whose caption claims the depth `by` past the record's own.
fn sign_a_deeper_write(ws: &mut Workspace, asset: Uuid, by: u64) {
    let device = ws.account.device.device_id;
    let depth = ws.asset(&asset).unwrap().chain.records().len() as u64 + 1 + by;
    ws.append_lifecycle(&asset, Action::MetadataUpdate, None, |s, _| {
        s.caption.set(
            "forever".into(),
            Stamp::new(depth, "2026-01-01T00:00:00Z", device),
        );
    })
    .unwrap();
}

/// A held asset several records behind is caught up from the history, where the depth of the
/// accepted write is known only once the records are placed. One deeper than its record is not
/// built on; one exactly as deep is.
#[test]
fn a_write_deeper_than_its_record_is_not_rebased_onto() {
    for (by, expected) in [(1, Adoption::Diverged), (0, Adoption::Rebased)] {
        let (mut pair, _) = adopted_pair();
        let (asset, album) = (pair.asset, pair.album);
        pair.b.tag_add(&asset, "b-only").unwrap();
        let before = head(&pair.b, asset);
        pair.a.tag_add(&asset, "a-only").unwrap();
        sign_a_deeper_write(&mut pair.a, asset, by);

        let wire = live_wire(&pair.a, asset);
        let history = history_of(&pair.a, asset);
        let prior = pair.a.asset(&asset).unwrap().chain.records()[2].prior_provenance_hash;
        let (_, adoption) = pair
            .b
            .adopt_remote_history(
                entry(album, &wire, prior).head(),
                &history,
                Path::new("/nonexistent"),
            )
            .unwrap();
        assert_eq!(adoption, Some(expected), "{by} past its record");
        if by > 0 {
            assert_eq!(head(&pair.b, asset), before);
            assert_eq!(caption(&pair.b, asset), None);
        }
    }
}

/// A write deeper than its record would win over every later one. The record that carries it is
/// quarantined where it follows a record held here; the other paths have a test each.
#[test]
fn a_write_deeper_than_its_record_is_quarantined() {
    let (mut pair, _) = adopted_pair();
    let asset = pair.asset;
    let shared = head(&pair.b, asset);
    sign_a_deeper_write(&mut pair.a, asset, 1);
    let forged = head_wire(&pair.a, asset);
    let (outcome, adoption) = pair
        .b
        .adopt_remote_head(entry(pair.album, &forged, shared).head())
        .unwrap();
    assert!(
        matches!(
            &outcome,
            SyncApplyOutcome::Quarantined(super::super::QuarantineReason::MalformedSidecar(_))
        ),
        "{outcome:?}"
    );
    assert_eq!(adoption, None);
    assert_eq!(head(&pair.b, asset), shared);
    assert_eq!(caption(&pair.b, asset), None);
}

/// Edit `asset` until its chain ends in a checkpoint, with a delete and a restore on the way.
pub(in crate::lifecycle) fn edit_to_a_checkpoint(ws: &mut Workspace, asset: Uuid) {
    ws.tag_add(&asset, "first").unwrap();
    ws.soft_delete(&asset, 30).unwrap();
    ws.restore(&asset).unwrap();
    while !is_checkpoint(ws, asset) {
        let written = ws.asset(&asset).unwrap().chain.records().len();
        assert!(written < 70, "no checkpoint after {written} records");
        ws.set_caption(&asset, &format!("caption {written}"))
            .unwrap();
    }
}

fn is_checkpoint(ws: &Workspace, asset: Uuid) -> bool {
    let head = ws.asset(&asset).unwrap().chain.records().last().cloned();
    head.unwrap().manifest.core.checkpoint.is_some()
}

/// The records a server still serves before the head: those no checkpoint stands for.
fn kept_history_of(ws: &Workspace, asset: Uuid) -> Vec<Vec<u8>> {
    let records = ws.asset(&asset).unwrap().chain.records();
    let kept = records[..records.len() - 1]
        .iter()
        .filter(|record| !record.is_replaceable());
    kept.map(|record| capsule_core::cbor::to_canonical_vec(record).unwrap())
        .collect()
}

/// A device that never saw the replaced records holds the asset from its create and the
/// checkpoint, reopens it, and signs records the first device takes.
#[test]
fn a_device_that_never_saw_the_replaced_records_adopts_the_checkpoint() {
    let mut pair = super::super::sync_apply::tests::pair();
    let (asset, album) = (pair.asset, pair.album);
    edit_to_a_checkpoint(&mut pair.a, asset);
    let depth = pair.a.asset(&asset).unwrap().chain.depth();
    assert!(!pair.a.is_trashed(&asset));

    let wire = live_wire(&pair.a, asset);
    let history = kept_history_of(&pair.a, asset);
    assert_eq!(history.len(), 1, "the create alone");
    let plaintext = pair.staging.path().join("original");
    std::fs::write(&plaintext, &pair.original).unwrap();
    let (outcome, adoption) = pair
        .b
        .adopt_remote_history(entry(album, &wire, None).head(), &history, &plaintext)
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Adopted), "{outcome:?}");
    let held = pair.b.asset(&asset).unwrap();
    assert_eq!(held.chain.records().len(), 2);
    assert_eq!(held.chain.depth(), depth);
    assert_eq!(caption(&pair.b, asset), caption(&pair.a, asset));
    assert_eq!(pair.b.verify(&asset).unwrap(), VerifyOutcome::Accept);

    let prior = head(&pair.a, asset);
    pair.b.set_caption(&asset, "from b").unwrap();
    assert!(!is_checkpoint(&pair.b, asset));
    // This device cannot send the create, so its entry is put together here.
    let wire = Wire {
        manifest_cbor: capsule_core::cbor::to_canonical_vec(
            pair.b
                .asset(&asset)
                .unwrap()
                .chain
                .records()
                .last()
                .unwrap(),
        )
        .unwrap(),
        metadata_blob: pair.b.sealed_metadata(&asset).unwrap(),
        ciphertext: wire.ciphertext,
    };
    let (_, adoption) = pair
        .a
        .adopt_remote_head(entry(album, &wire, prior).head())
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Advanced));
    assert_eq!(caption(&pair.a, asset).as_deref(), Some("from b"));
}

/// A device that stopped part of the way, with an edit of its own, takes the checkpoint over the
/// records it holds, and its edit is made again.
#[test]
fn a_device_behind_a_checkpoint_keeps_its_own_edit() {
    let (mut pair, _) = adopted_pair();
    let (asset, album) = (pair.asset, pair.album);
    let shared = head(&pair.b, asset);
    pair.a.tag_add(&asset, "seen by both").unwrap();
    let seen = head_wire(&pair.a, asset);
    assert_eq!(pull(&mut pair, &seen, shared), Some(Adoption::Advanced));
    edit_to_a_checkpoint(&mut pair.a, asset);
    pair.b.tag_add(&asset, "b-only").unwrap();

    let wire = head_wire(&pair.a, asset);
    let prior = pair.a.asset(&asset).unwrap().chain.records()[0].record_hash();
    assert_eq!(pull(&mut pair, &wire, Some(prior)), Some(Adoption::Rebased));
    let held = pair.b.asset(&asset).unwrap();
    assert_eq!(
        held.chain.records().len(),
        4,
        "the create, the edit both hold, the checkpoint and b's edit again"
    );
    assert!(held.sidecar.tags_user.value().contains("b-only"));
    assert_eq!(caption(&pair.b, asset), caption(&pair.a, asset));
    assert_eq!(pair.b.verify(&asset).unwrap(), VerifyOutcome::Accept);

    let prior = head(&pair.a, asset);
    let wire = head_wire(&pair.b, asset);
    let (_, adoption) = pair
        .a
        .adopt_remote_head(entry(album, &wire, prior).head())
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Advanced));
    assert_eq!(head(&pair.a, asset), head(&pair.b, asset));
}

/// Two devices make a checkpoint at once. The one the server took second makes its edit again on
/// the other's.
#[test]
fn two_checkpoints_at_once_leave_one() {
    let (mut pair, _) = adopted_pair();
    let asset = pair.asset;
    for n in 0..65 {
        let prior = head(&pair.b, asset);
        pair.a.set_caption(&asset, &format!("caption {n}")).unwrap();
        let wire = head_wire(&pair.a, asset);
        assert_eq!(pull(&mut pair, &wire, prior), Some(Adoption::Advanced));
    }
    let shared = head(&pair.a, asset);
    pair.a.tag_add(&asset, "a-only").unwrap();
    pair.b.tag_add(&asset, "b-only").unwrap();
    assert!(is_checkpoint(&pair.a, asset) && is_checkpoint(&pair.b, asset));
    let wire = head_wire(&pair.a, asset);
    assert_eq!(pull(&mut pair, &wire, shared), Some(Adoption::Rebased));
    assert!(!is_checkpoint(&pair.b, asset));
    let tags = pair.b.asset(&asset).unwrap().sidecar.tags_user.value();
    assert!(tags.contains("a-only") && tags.contains("b-only"));
}

/// The index says the asset is live, written now or rebuilt from the files, though the restore it
/// went through is a record this device never saw.
#[test]
fn a_checkpoint_over_a_held_delete_leaves_the_asset_live() {
    let (mut pair, _) = adopted_pair();
    let (asset, album) = (pair.asset, pair.album);
    let shared = head(&pair.b, asset);
    pair.a.soft_delete(&asset, 30).unwrap();
    let delete = head_wire(&pair.a, asset);
    let (_, adoption) = pair
        .b
        .adopt_remote_head(entry(album, &delete, shared).head())
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Advanced));
    assert!(pair.b.is_trashed(&asset));
    pair.a.restore(&asset).unwrap();
    edit_to_a_checkpoint(&mut pair.a, asset);
    let wire = head_wire(&pair.a, asset);
    let prior = head(&pair.b, asset);
    assert_eq!(pull(&mut pair, &wire, prior), Some(Adoption::Advanced));
    assert!(!pair.b.is_trashed(&asset));
    let row = pair
        .b
        .db()
        .find_by_uuid(&asset.to_string())
        .unwrap()
        .unwrap();
    assert!(!row.is_deleted && row.deleted_at.is_none());
}

/// `b` edited the photo while `a` rotated the album. The server takes nothing below the new epoch,
/// so `b` signs its edits again under it, in one record that holds all of them, and `a` takes it.
#[test]
fn unsent_edits_of_a_closed_epoch_are_signed_again() {
    let (mut pair, _) = adopted_pair();
    let (album, asset) = (pair.album, pair.asset);
    let server = head(&pair.b, asset).unwrap();
    pair.b.set_caption(&asset, "Lake").unwrap();
    pair.b.set_caption(&asset, "Pond").unwrap();
    pair.b.set_cull(&asset, CullFlag::Pick).unwrap();
    assert_eq!(pair.b.sign_unsent_again(&asset, server).unwrap(), 0);
    pair.a.rotate_epoch(album, &FeedRecords::default()).unwrap();
    let escrow = pair.a.album_key_escrow(&album).unwrap();
    pair.b
        .take_newer_epochs(&BTreeMap::from([(album, escrow)]))
        .unwrap();
    let open = |ws: &Workspace| ws.authority(&album).unwrap().open_records().len();
    assert_eq!(open(&pair.b), 3, "admitted as they were first signed");

    assert_eq!(pair.b.sign_unsent_again(&asset, server).unwrap(), 1);
    assert_eq!(open(&pair.b), 0, "nobody was sent those");
    let held = pair.b.asset(&asset).unwrap();
    let last = held.chain.records().last().unwrap();
    assert_eq!(held.chain.records().len(), 2);
    assert_eq!(last.prior_provenance_hash, Some(server));
    assert_eq!(last.manifest.core.amk_version.0, 2);
    assert!(held.sidecar.deepest_write() <= 2);
    assert_eq!(caption(&pair.b, asset).as_deref(), Some("Pond"));
    assert_eq!(pair.b.cull_flag(&asset), CullFlag::Pick);
    assert_eq!(pair.b.verify(&asset).unwrap(), VerifyOutcome::Accept);
    assert_eq!(pair.b.sign_unsent_again(&asset, server).unwrap(), 0);

    a_takes_bs_records(&mut pair);
    assert_eq!(caption(&pair.a, asset).as_deref(), Some("Pond"));
    assert_eq!(head(&pair.a, asset), head(&pair.b, asset));
}

/// A delete asks for as long a window as it did, and a delete that was taken back is not sent.
#[test]
fn an_unsent_delete_keeps_its_window_when_it_is_signed_again() {
    for restored in [false, true] {
        let (mut pair, _) = adopted_pair();
        let (album, asset) = (pair.album, pair.asset);
        let server = head(&pair.b, asset).unwrap();
        pair.b.soft_delete(&asset, 30).unwrap();
        if restored {
            pair.b.restore(&asset).unwrap();
        }
        pair.b.rotate_epoch(album, &FeedRecords::default()).unwrap();
        let signed = pair.b.sign_unsent_again(&asset, server).unwrap();
        assert_eq!(signed, usize::from(!restored));
        let held = pair.b.asset(&asset).unwrap();
        assert_eq!(held.chain.records().len(), 1 + signed);
        let core = &held.chain.records().last().unwrap().manifest.core;
        // The deadline is taken a moment before the record's own time, as for any delete.
        let days = core
            .retention_window()
            .map(|window| (window.as_secs() + 60) / 86_400);
        assert_eq!(days, (!restored).then_some(30));
        assert_eq!(asset_is_deleted(held), !restored);
    }
}

/// Another device's record is that device's to sign, and so is a chain the server forked from.
#[test]
fn only_the_authors_own_unsent_records_are_signed_again() {
    let (mut pair, _) = adopted_pair();
    let (album, asset) = (pair.album, pair.asset);
    let server = head(&pair.b, asset).unwrap();
    pair.a.set_caption(&asset, "Lake").unwrap();
    let wire = head_wire(&pair.a, asset);
    pull(&mut pair, &wire, Some(server));
    pair.b.set_caption(&asset, "Pond").unwrap();
    pair.b.rotate_epoch(album, &FeedRecords::default()).unwrap();
    let before = head(&pair.b, asset);
    for server in [server, Hash32([9; 32])] {
        assert_eq!(pair.b.sign_unsent_again(&asset, server).unwrap(), 0);
        assert_eq!(head(&pair.b, asset), before);
    }
}

/// Another device puts a photo in a stack, moves it to a second one, and takes it out, while this
/// one has edits of its own. Each stack shows the member that is left, without another open.
#[test]
fn a_stack_changed_by_another_device_shows_one_after_a_rebase() {
    let (mut pair, _) = adopted_pair();
    let photo = pair.asset;
    let [first, second] = [Uuid::now_v7(), Uuid::now_v7()];
    let place = |stack_id, role| StackMembership {
        stack_id,
        stack_type: StackType::Burst,
        role,
        member_index: None,
        unknown: Default::default(),
    };
    // Another member of each, which this device alone holds.
    let others = [first, second].map(|stack| {
        let file = pair.staging.path().join(format!("{stack}.jpg"));
        std::fs::write(
            &file,
            [b"\xFF\xD8\xFF", stack.as_bytes().as_slice()].concat(),
        )
        .unwrap();
        let other = pair.b.import_asset(pair.album, &file).unwrap();
        let member = place(stack, StackRole::Member);
        pair.b.set_stack_membership(&other, Some(member)).unwrap();
        other
    });
    for (turn, stack) in [Some(first), Some(second), None].into_iter().enumerate() {
        let shared = head(&pair.b, photo);
        let primary = stack.map(|stack| place(stack, StackRole::Primary));
        pair.a.set_stack_membership(&photo, primary).unwrap();
        pair.b.set_caption(&photo, &format!("mine {turn}")).unwrap();
        let wire = head_wire(&pair.a, photo);
        assert_eq!(pull(&mut pair, &wire, shared), Some(Adoption::Rebased));

        let is_shown = |id: &Uuid| {
            let row = pair.b.db().find_by_uuid(&id.to_string()).unwrap().unwrap();
            let place = pair.b.stack_place(id);
            let is_primary = place.is_none_or(|place| place.role == StackRole::Primary);
            assert_eq!(is_primary, !row.is_stack_hidden, "turn {turn}");
            is_primary
        };
        assert!(is_shown(&photo), "turn {turn}");
        let expected = [first, second].map(|of| stack != Some(of));
        assert_eq!(others.each_ref().map(is_shown), expected, "turn {turn}");
        a_takes_bs_records(&mut pair);
    }
}
