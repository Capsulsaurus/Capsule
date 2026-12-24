//! No edit is ever only on the entry a move left behind: at every point of the move an edit can
//! be made, by this device or another, and wherever the move is cut.

use std::collections::BTreeSet;

use capsule_core::sidecar::RegionShape;
use capsule_core::sidecar::sidecar_v1::CullFlag;
use tempfile::TempDir;

use super::*;
use crate::lifecycle::import::{WriteFault, with_write_fault};
use crate::lifecycle::sync_apply::Adoption;
use crate::lifecycle::sync_apply::tests::{
    Pair, adopted_pair, entry as sent, history_of, live_wire,
};
use crate::lifecycle::{FAST_PARAMS, fast_workspace};

fn circle(cx: f32) -> RegionShape {
    RegionShape::Circle {
        cx,
        cy: 0.5,
        r: 0.1,
    }
}

/// Write a first value in every field a user can.
fn write_all(ws: &mut Workspace, asset: &Uuid) {
    ws.set_caption(asset, "Lake").unwrap();
    ws.set_rating(asset, 4).unwrap();
    ws.set_cull(asset, CullFlag::Pick).unwrap();
    ws.set_hidden(asset, true).unwrap();
    ws.set_location(asset, 10.0, 20.0, capsule_core::domain::GpsDatum::Wgs84)
        .unwrap();
    let taken = "2020-01-01T00:00:00Z".parse().unwrap();
    ws.set_capture_timestamp(asset, taken).unwrap();
    ws.tag_add(asset, "stays").unwrap();
    ws.tag_add(asset, "goes").unwrap();
    for (cx, label) in [(0.3, "stays"), (0.5, "goes")] {
        let region = ws.add_region(asset, circle(cx)).unwrap();
        ws.add_region_label(asset, &region, label).unwrap();
    }
}

/// Change every one of them.
fn change_all(ws: &mut Workspace, asset: &Uuid) {
    ws.set_caption(asset, "Pond").unwrap();
    ws.set_rating(asset, 2).unwrap();
    ws.set_cull(asset, CullFlag::Reject).unwrap();
    ws.set_hidden(asset, false).unwrap();
    ws.set_location(asset, 30.0, 40.0, capsule_core::domain::GpsDatum::Wgs84)
        .unwrap();
    let taken = "2021-01-01T00:00:00Z".parse().unwrap();
    ws.set_capture_timestamp(asset, taken).unwrap();
    ws.tag_remove(asset, "goes").unwrap();
    ws.tag_add(asset, "comes").unwrap();
    for (id, region) in ws.regions(asset) {
        if region.labels.value().contains("goes") {
            ws.delete_region(asset, &id).unwrap();
        }
    }
    let region = ws.add_region(asset, circle(0.7)).unwrap();
    ws.add_region_label(asset, &region, "comes").unwrap();
}

/// Everything the user wrote on `asset`, without the ids and stamps it is written under.
fn wrote(ws: &Workspace, asset: &Uuid) -> impl PartialEq + std::fmt::Debug + use<> {
    let sidecar = &ws.asset(asset).unwrap().sidecar;
    let regions: BTreeSet<_> = sidecar
        .regions
        .values()
        .filter_map(live_region)
        .map(said)
        .collect();
    (
        sidecar.caption.get().cloned(),
        sidecar.rating.get().copied(),
        (sidecar.cull.get().copied(), sidecar.hidden.get().copied()),
        sidecar.gps_user.get().cloned(),
        sidecar.capture_timestamp_user.get().cloned(),
        sidecar.tags_user.value(),
        regions,
    )
}

/// A library with a photo in Trip, and an album Family.
fn library() -> (TempDir, Workspace, Uuid, Uuid) {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let file = src.path().join("photo.jpg");
    std::fs::write(&file, b"\xFF\xD8\xFF a photo").unwrap();
    let mut ws = fast_workspace(lib.path());
    let trip = ws.create_album("Trip").unwrap();
    let family = ws.create_album("Family").unwrap();
    let asset = ws.import_asset(trip, &file).unwrap();
    (lib, ws, family, asset)
}

/// A move that was cut off after the entry was made, and an edit of every field before it is asked
/// for again. What the second half leaves in the target is what the user last wrote.
#[test]
fn an_edit_between_the_steps_of_a_move_goes_with_the_photo() {
    for written_before in [true, false] {
        let (_lib, mut ws, family, asset) = library();
        if written_before {
            write_all(&mut ws, &asset);
        }
        let entry = ws.add_to_album(&asset, family).unwrap().asset_id;
        change_all(&mut ws, &asset);
        let last = wrote(&ws, &asset);

        ws.move_to_album(&asset, family).unwrap();
        assert!(has_departed(ws.asset(&asset).unwrap()));
        assert_eq!(wrote(&ws, &entry), last, "written before: {written_before}");
        assert_eq!(ws.photo_albums(&asset), [family]);

        // Asked again it changes nothing, whatever the user has written on the entry since.
        ws.set_rating(&entry, 1).unwrap();
        ws.tag_remove(&entry, "comes").unwrap();
        let records = ws.asset(&entry).unwrap().chain.records().len();
        ws.move_to_album(&asset, family).unwrap();
        assert_eq!(ws.asset(&entry).unwrap().chain.records().len(), records);
    }
}

/// A field changed on both keeps the entry's own value, and the other one is offered back. One
/// changed only on the entry is left alone.
#[test]
fn an_edit_of_both_loses_neither() {
    let (_lib, mut ws, family, asset) = library();
    write_all(&mut ws, &asset);
    let entry = ws.add_to_album(&asset, family).unwrap().asset_id;
    ws.set_caption(&entry, "Sea").unwrap();
    ws.set_hidden(&entry, false).unwrap();
    ws.set_rating(&entry, 3).unwrap();
    ws.tag_remove(&entry, "goes").unwrap();
    ws.set_caption(&asset, "Pond").unwrap();
    ws.set_rating(&asset, 5).unwrap();
    ws.set_cull(&asset, CullFlag::Reject).unwrap();
    ws.move_to_album(&asset, family).unwrap();

    let sidecar = &ws.asset(&entry).unwrap().sidecar;
    assert_eq!(sidecar.caption.get().map(String::as_str), Some("Sea"));
    assert_eq!(sidecar.caption.superseded[0].value, "Pond");
    assert_eq!(sidecar.hidden.get(), Some(&false));
    assert_eq!(sidecar.rating.get(), Some(&5));
    assert_eq!(sidecar.cull.get(), Some(&CullFlag::Reject));
    let tags = sidecar.tags_user.value();
    assert_eq!(tags, BTreeSet::from(["stays".to_owned()]));
}

/// Wherever the write that ends a move is cut, the edit is on the entry when the old one is gone,
/// and the move asked for again is finished.
#[test]
fn a_cut_at_every_write_leaves_the_edit_with_the_photo() {
    let mut finished = false;
    for cut in 0..32 {
        let (lib, mut ws, family, asset) = library();
        write_all(&mut ws, &asset);
        let entry = ws.add_to_album(&asset, family).unwrap().asset_id;
        change_all(&mut ws, &asset);
        let last = wrote(&ws, &asset);

        let moved = with_write_fault(WriteFault::Crash, cut, || ws.move_to_album(&asset, family));
        drop(ws);
        let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
        assert_eq!(wrote(&ws, &asset), last, "cut {cut}");
        if has_departed(ws.asset(&asset).unwrap()) {
            assert_eq!(wrote(&ws, &entry), last, "cut {cut}");
        }
        ws.move_to_album(&asset, family).unwrap();
        assert_eq!(ws.photo_albums(&asset), [family]);
        assert_eq!(wrote(&ws, &entry), last, "cut {cut}");
        if moved.is_ok() {
            finished = true;
            break;
        }
    }
    assert!(finished, "every write of the move was cut once");
}

/// Two devices that both have the photo in Trip, and an album Family neither has it in.
fn two_devices() -> (Pair, Uuid) {
    let (mut pair, _) = adopted_pair();
    let family = pair.a.create_album("Family").unwrap();
    let albums = pair.a.album_store_snapshot().unwrap();
    pair.b.apply_album_store(&albums);
    pair.b.persist_albums().unwrap();
    (pair, family)
}

/// `to` takes what `from` has of `asset`, as from a feed that served `from`'s records first.
fn pull(from: &Workspace, to: &mut Workspace, asset: Uuid) -> Option<Adoption> {
    let album = from.asset(&asset).unwrap().album_id;
    let wire = live_wire(from, asset);
    let records = from.asset(&asset).unwrap().chain.records().to_vec();
    let prior = records.last().unwrap().prior_provenance_hash;
    let original = from.original_path(&asset).unwrap();
    let feed = sent(album, &wire, prior);
    let (outcome, adoption) = to
        .adopt_remote_history(feed.head(), &history_of(from, asset), &original)
        .unwrap();
    assert!(outcome.facts().is_some(), "{outcome:?}");
    adoption
}

/// Another device's edit reaches this one after it signed the departure and before that is
/// accepted: the departure is signed again over it, and the edit goes to the entry.
#[test]
fn an_edit_accepted_before_the_departure_goes_with_the_photo() {
    let (mut pair, family) = two_devices();
    let asset = pair.asset;
    write_all(&mut pair.a, &asset);
    pull(&pair.a, &mut pair.b, asset);
    let entry = pair.b.move_to_album(&asset, family).unwrap().asset_id;
    change_all(&mut pair.a, &asset);
    let last = wrote(&pair.a, &asset);

    assert_eq!(
        pull(&pair.a, &mut pair.b, asset),
        Some(Adoption::Rebased),
        "the departure is made again"
    );
    assert!(has_departed(pair.b.asset(&asset).unwrap()));
    assert_eq!(wrote(&pair.b, &entry), last);
}

/// Wherever the write that signs the departure again is cut, neither entry has changed, and the next
/// pull does both.
#[test]
fn a_departure_made_again_and_its_edit_land_together() {
    let mut finished = false;
    for cut in 0..32 {
        let (mut pair, family) = two_devices();
        let asset = pair.asset;
        let entry = pair.b.move_to_album(&asset, family).unwrap().asset_id;
        let heads = |ws: &Workspace| [asset, entry].map(|id| ws.asset(&id).unwrap().chain.head());
        let before = heads(&pair.b);
        pair.a.set_caption(&asset, "Pond").unwrap();
        let wire = live_wire(&pair.a, asset);
        let prior = pair.a.asset(&asset).unwrap().chain.records()[1].prior_provenance_hash;
        let feed = sent(pair.album, &wire, prior);
        let pulled = with_write_fault(WriteFault::Crash, cut, || {
            pair.b.adopt_remote_head(feed.head())
        });

        let root = pair.b.root().to_path_buf();
        let Pair { a, b, _libs, .. } = pair;
        drop(b);
        let mut b = Workspace::open(&root, b"device b", FAST_PARAMS).unwrap();
        if pulled.is_err() {
            assert_eq!(heads(&b), before, "cut {cut}");
            assert_eq!(pull(&a, &mut b, asset), Some(Adoption::Rebased));
        }
        assert!(has_departed(b.asset(&asset).unwrap()));
        assert_eq!(wrote(&b, &entry), wrote(&a, &asset), "cut {cut}");
        if pulled.is_ok() {
            finished = true;
            break;
        }
    }
    assert!(finished, "every write was cut once");
}

/// The device that edits hears of the departure afterwards. Its edit is made again on the old
/// entry and on the new one, also when both devices take it there: it is one region, and one value.
#[test]
fn an_edit_made_before_hearing_of_the_departure_goes_with_the_photo() {
    for knows_the_entry in [true, false] {
        let (mut pair, family) = two_devices();
        let asset = pair.asset;
        write_all(&mut pair.a, &asset);
        pull(&pair.a, &mut pair.b, asset);
        let entry = pair.a.move_to_album(&asset, family).unwrap().asset_id;
        change_all(&mut pair.b, &asset);
        let last = wrote(&pair.b, &asset);

        // The two albums' feeds arrive in either order.
        if knows_the_entry {
            pull(&pair.a, &mut pair.b, entry);
        }
        assert_eq!(pull(&pair.a, &mut pair.b, asset), Some(Adoption::Rebased));
        if !knows_the_entry {
            pull(&pair.a, &mut pair.b, entry);
        }
        assert!(has_departed(pair.b.asset(&asset).unwrap()));
        assert_eq!(wrote(&pair.b, &entry), last, "{knows_the_entry}");

        // The device that moved it takes the edit too, whether or not the other could.
        assert_eq!(pull(&pair.b, &mut pair.a, asset), Some(Adoption::Advanced));
        assert_eq!(wrote(&pair.a, &entry), last, "{knows_the_entry}");
        // And what each signed on the entry merges into one of everything.
        assert_eq!(pull(&pair.b, &mut pair.a, entry), Some(Adoption::Rebased));
        assert_eq!(wrote(&pair.a, &entry), last);
        assert_eq!(pair.a.regions(&entry).len(), 2);
    }
}

/// An edit of the old entry after the move, by an app that still showed it.
#[test]
fn an_edit_of_what_a_move_left_behind_goes_with_the_photo() {
    let (_lib, mut ws, family, asset) = library();
    write_all(&mut ws, &asset);
    let entry = ws.move_to_album(&asset, family).unwrap().asset_id;
    change_all(&mut ws, &asset);
    assert_eq!(wrote(&ws, &entry), wrote(&ws, &asset));
    // A photo that was deleted and not moved keeps its edits to itself.
    ws.restore(&asset).unwrap();
    ws.soft_delete(&asset, 30).unwrap();
    ws.set_caption(&asset, "only here").unwrap();
    let caption = &ws.asset(&entry).unwrap().sidecar.caption;
    assert_eq!(caption.get().map(String::as_str), Some("Pond"));
}
