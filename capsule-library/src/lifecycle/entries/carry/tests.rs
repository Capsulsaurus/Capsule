//! No edit is ever only on the entry a move left behind, nothing removed comes back, and nothing
//! the entry it went to had of its own is lost: at every point of the move an edit can be made, by
//! this device or another, and wherever a write is cut. `model` tries it on random histories.

mod model;

use std::collections::BTreeSet;

use capsule_core::domain::GpsDatum;
use capsule_core::sidecar::sidecar_v1::CullFlag;
use capsule_core::sidecar::{RegionShape, live_region};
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

fn has_departed(asset: &AssetState) -> bool {
    went_to(asset).is_some()
}

/// Mark a region labelled `label`.
fn mark(ws: &mut Workspace, asset: &Uuid, cx: f32, label: &str) -> Uuid {
    let region = ws.add_region(asset, circle(cx)).unwrap();
    ws.add_region_label(asset, &region, label).unwrap();
    region
}

/// Write a first value in every field a user can.
fn write_all(ws: &mut Workspace, asset: &Uuid) {
    ws.set_caption(asset, "Lake").unwrap();
    ws.set_rating(asset, 4).unwrap();
    ws.set_cull(asset, CullFlag::Pick).unwrap();
    ws.set_hidden(asset, true).unwrap();
    ws.set_location(asset, 10.0, 20.0, GpsDatum::Wgs84).unwrap();
    let taken = "2020-01-01T00:00:00Z".parse().unwrap();
    ws.set_capture_timestamp(asset, taken).unwrap();
    ws.tag_add(asset, "stays").unwrap();
    ws.tag_add(asset, "goes").unwrap();
    mark(ws, asset, 0.3, "stays");
    mark(ws, asset, 0.5, "goes");
}

/// Change every one of them.
fn change_all(ws: &mut Workspace, asset: &Uuid) {
    ws.set_caption(asset, "Pond").unwrap();
    ws.set_rating(asset, 2).unwrap();
    ws.set_cull(asset, CullFlag::Reject).unwrap();
    ws.set_hidden(asset, false).unwrap();
    ws.set_location(asset, 30.0, 40.0, GpsDatum::Wgs84).unwrap();
    let taken = "2021-01-01T00:00:00Z".parse().unwrap();
    ws.set_capture_timestamp(asset, taken).unwrap();
    ws.tag_remove(asset, "goes").unwrap();
    ws.tag_add(asset, "comes").unwrap();
    ws.delete_region(asset, &labelled(ws, asset, "goes").unwrap())
        .unwrap();
    mark(ws, asset, 0.7, "comes");
}

/// The live region of `asset` that has `label`.
fn labelled(ws: &Workspace, asset: &Uuid, label: &str) -> Option<Uuid> {
    ws.regions(asset)
        .into_iter()
        .find_map(|(id, region)| region.labels.value().contains(label).then_some(id))
}

/// Everything the user wrote on `asset`, without the ids and stamps it is written under.
fn wrote(ws: &Workspace, asset: &Uuid) -> impl PartialEq + std::fmt::Debug + use<> {
    let sidecar = &ws.asset(asset).unwrap().sidecar;
    let regions: BTreeSet<_> = sidecar
        .regions
        .values()
        .filter_map(live_region)
        .map(|region| (format!("{:?}", region.shape), region.labels.value()))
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

fn records(ws: &Workspace, asset: &Uuid) -> usize {
    ws.asset(asset).unwrap().chain.records().len()
}

/// A move that was cut off after the entry was made, and an edit of every field before it is asked
/// for again. What the second half leaves in the target is what the user last wrote.
#[test]
fn an_edit_between_the_steps_of_a_move_goes_with_the_photo() {
    for written_before in [true, false] {
        let (_lib, mut ws, family, asset) = library();
        if written_before {
            write_all(&mut ws, &asset);
        } else {
            mark(&mut ws, &asset, 0.5, "goes");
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
        let before = records(&ws, &entry);
        ws.move_to_album(&asset, family).unwrap();
        assert_eq!(records(&ws, &entry), before);
    }
}

/// A field changed on both keeps the entry's own value, and the other one is offered back. One
/// changed only on the entry is left alone, also when the source is written elsewhere later.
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

    ws.set_rating(&entry, 1).unwrap();
    ws.tag_add(&asset, "late").unwrap();
    let sidecar = &ws.asset(&entry).unwrap().sidecar;
    assert_eq!(sidecar.rating.get(), Some(&1), "it had the five already");
    assert!(sidecar.tags_user.value().contains("late"));
}

/// The album has the photo from a third one. What that entry says is its own and is not touched,
/// and what was written on the photo that goes is in the trash where the user sees it.
#[test]
fn an_entry_made_from_a_third_album_keeps_all_it_says() {
    let (_lib, mut ws, family, asset) = library();
    let work = ws.create_album("Work").unwrap();
    ws.set_caption(&asset, "Trip's").unwrap();
    let in_work = ws.add_to_album(&asset, work).unwrap().asset_id;
    ws.tag_add(&in_work, "work's").unwrap();
    mark(&mut ws, &in_work, 0.4, "work's");
    let in_family = ws.add_to_album(&in_work, family).unwrap().asset_id;
    let before = wrote(&ws, &in_family);

    let moved = ws.move_to_album(&asset, family).unwrap();
    assert_eq!((moved.asset_id, moved.created), (in_family, false));
    assert_eq!(moved.trashed, Some(vec![]), "that entry has the caption");
    let again = ws.move_to_album(&asset, family).unwrap();
    assert_eq!(
        (again.asset_id, again.trashed),
        (in_family, None),
        "asked again, it changes nothing"
    );
    assert_eq!(wrote(&ws, &in_family), before);
    assert!(labelled(&ws, &in_family, "work's").is_some());
    assert_eq!(ws.photo_albums(&asset), [work, family]);
    let trash = ws.trash_listing();
    assert_eq!(trash.len(), 1, "it is not hidden as a departure is");
    assert_eq!((trash[0].asset_id, trash[0].departed), (asset, false));
    // An edit of it is there too, and nowhere else.
    ws.set_caption(&asset, "late").unwrap();
    assert_eq!(wrote(&ws, &in_family), before);
}

/// The album has the photo from elsewhere, and says nothing of what was written on the one that
/// goes. Each field a user can write is named, and none that the two agree on.
#[test]
fn a_move_to_an_entry_from_elsewhere_names_what_that_one_does_not_say() {
    for agree in [false, true] {
        let (_lib, mut ws, family, asset) = library();
        let work = ws.create_album("Work").unwrap();
        let in_work = ws.add_to_album(&asset, work).unwrap().asset_id;
        let in_family = ws.add_to_album(&in_work, family).unwrap().asset_id;
        write_all(&mut ws, &asset);
        if agree {
            write_all(&mut ws, &in_family);
        }
        let moved = ws.move_to_album(&asset, family).unwrap();
        assert_eq!(moved.asset_id, in_family);
        let named = [
            "caption",
            "place",
            "regions",
            "labels",
            "rating",
            "capture_time",
            "cull",
            "hidden",
        ];
        let fields = moved.trashed.expect("the photo is in the trash");
        let fields: Vec<_> = fields.iter().map(|field| field.as_str()).collect();
        assert_eq!(fields, if agree { &[][..] } else { &named[..] });
        assert!(ws.is_trashed(&asset));
    }
}

/// A label or a region taken away and given back is a new one each time, and each reaches the
/// entry.
#[test]
fn what_is_added_again_after_a_removal_is_taken_again() {
    let (_lib, mut ws, family, asset) = library();
    let region = mark(&mut ws, &asset, 0.5, "boat");
    ws.tag_add(&asset, "sea").unwrap();
    let entry = ws.move_to_album(&asset, family).unwrap().asset_id;
    for _ in 0..2 {
        ws.tag_remove(&asset, "sea").unwrap();
        ws.remove_region_label(&asset, &region, "boat").unwrap();
        assert!(labelled(&ws, &entry, "boat").is_none());
        assert_eq!(ws.regions(&entry).len(), 1);
        assert_eq!(wrote(&ws, &entry), wrote(&ws, &asset));
        ws.tag_add(&asset, "sea").unwrap();
        ws.add_region_label(&asset, &region, "boat").unwrap();
        assert!(labelled(&ws, &entry, "boat").is_some());
        assert_eq!(wrote(&ws, &entry), wrote(&ws, &asset));
    }
    // Removed on the entry it stays removed, until it is added once more.
    ws.tag_remove(&entry, "sea").unwrap();
    ws.set_rating(&asset, 3).unwrap();
    let tags = |ws: &Workspace| ws.asset(&entry).unwrap().sidecar.tags_user.value();
    assert!(tags(&ws).is_empty());
    ws.tag_remove(&asset, "sea").unwrap();
    ws.tag_add(&asset, "sea").unwrap();
    assert_eq!(tags(&ws).len(), 1);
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

    let adoption = pull(&pair.a, &mut pair.b, asset);
    assert_eq!(
        adoption,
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
/// entry and reaches the new one, also when both devices take it there: it is one region, and one
/// value. Until the entry is here the trash shows what waits.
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
        assert_eq!(pair.b.holds_a_waiting_edit(&asset), !knows_the_entry);
        assert_eq!(pair.b.trash_listing().is_empty(), knows_the_entry);
        if !knows_the_entry {
            pull(&pair.a, &mut pair.b, entry);
        }
        assert!(pair.b.trash_listing().is_empty());
        assert_eq!(wrote(&pair.b, &entry), last, "{knows_the_entry}");

        // The device that moved it takes the edit too, whether or not the other could.
        assert_eq!(pull(&pair.b, &mut pair.a, asset), Some(Adoption::Advanced));
        assert_eq!(wrote(&pair.a, &entry), last, "{knows_the_entry}");
        // Both wrote the same, so what one signed again adds nothing.
        pull(&pair.b, &mut pair.a, entry);
        assert_eq!(
            pair.a.asset(&entry).unwrap().sidecar.regions,
            pair.b.asset(&entry).unwrap().sidecar.regions
        );
        assert_eq!(wrote(&pair.a, &entry), last);
    }
}

/// The entry was changed before the other device ever saw it, so that one does not have what it
/// was made with. An unrelated edit there brings back nothing that was removed, in either order.
#[test]
fn an_unrelated_edit_elsewhere_brings_back_nothing_removed_from_the_entry() {
    for entry_first in [true, false] {
        let (mut pair, family) = two_devices();
        let asset = pair.asset;
        write_all(&mut pair.a, &asset);
        pull(&pair.a, &mut pair.b, asset);
        let entry = pair.a.move_to_album(&asset, family).unwrap().asset_id;
        let goes = labelled(&pair.a, &entry, "goes").unwrap();
        pair.a.tag_remove(&entry, "goes").unwrap();
        pair.a.delete_region(&entry, &goes).unwrap();
        pair.a.set_rating(&entry, 1).unwrap();
        pair.a.set_caption(&entry, "Sea").unwrap();
        pair.b.set_cull(&asset, CullFlag::Reject).unwrap();

        let order = if entry_first {
            [entry, asset]
        } else {
            [asset, entry]
        };
        for id in order {
            pull(&pair.a, &mut pair.b, id);
        }
        let sidecar = &pair.b.asset(&entry).unwrap().sidecar;
        assert_eq!(sidecar.cull.get(), Some(&CullFlag::Reject));
        assert_eq!(sidecar.rating.get(), Some(&1));
        assert_eq!(sidecar.caption.get().map(String::as_str), Some("Sea"));
        assert!(!sidecar.tags_user.value().contains("goes"));
        assert!(labelled(&pair.b, &entry, "goes").is_none());
        assert!(labelled(&pair.b, &entry, "stays").is_some());
    }
}

/// A device that never saw the entry's edits holds its create and the checkpoint that stands for
/// them. An edit of the old entry there still comes after them all, because it counts the records
/// that were replaced.
#[test]
fn an_edit_goes_with_the_photo_to_an_entry_known_from_its_checkpoint() {
    let (mut pair, family) = two_devices();
    let asset = pair.asset;
    let entry = pair.a.move_to_album(&asset, family).unwrap().asset_id;
    let ends_in_a_checkpoint = |ws: &Workspace| {
        let last = ws.asset(&entry).unwrap().chain.records().last().cloned();
        last.unwrap().manifest.core.checkpoint.is_some()
    };
    for nth in 0..60 {
        pair.a.set_rating(&entry, nth % 4 + 1).unwrap();
    }
    // The last ones are edits of the old entry, which the new one takes.
    for nth in 0..10 {
        if ends_in_a_checkpoint(&pair.a) {
            break;
        }
        let caption = format!("caption {nth}");
        pair.a.set_caption(&asset, &caption).unwrap();
    }
    assert!(ends_in_a_checkpoint(&pair.a));
    pull(&pair.a, &mut pair.b, asset);

    let wire = live_wire(&pair.a, entry);
    let signed = pair.a.asset(&entry).unwrap().chain.records().to_vec();
    let create = capsule_core::cbor::to_canonical_vec(&signed[0]).unwrap();
    let prior = signed.last().unwrap().prior_provenance_hash;
    let original = pair.a.original_path(&entry).unwrap();
    let feed = sent(family, &wire, prior);
    let (outcome, _) = (pair.b)
        .adopt_remote_history(feed.head(), &[create], &original)
        .unwrap();
    assert!(outcome.facts().is_some(), "{outcome:?}");
    assert_eq!(records(&pair.b, &entry), 2);
    assert_eq!(wrote(&pair.b, &entry), wrote(&pair.a, &entry));

    pair.b.set_caption(&asset, "from b").unwrap();
    let caption = |ws: &Workspace| ws.asset(&entry).unwrap().sidecar.caption.get().cloned();
    assert_eq!(caption(&pair.b).as_deref(), Some("from b"));
    pair.b.set_rating(&asset, 5).unwrap();
    let rating = |ws: &Workspace| ws.asset(&entry).unwrap().sidecar.rating.get().copied();
    assert_eq!(
        rating(&pair.b),
        Some(5),
        "the higher one is the later write"
    );
    // One record each: a write that counted only what is held would lose to those replaced, and be
    // tried again until it had passed them all.
    assert_eq!(records(&pair.b, &entry), 4);
    pull(&pair.b, &mut pair.a, asset);
    assert_eq!(caption(&pair.a).as_deref(), Some("from b"));
    assert_eq!(rating(&pair.a), Some(5));
}

/// An edit of the old entry after the move, by an app that still showed it, also when the photo
/// has moved on.
#[test]
fn an_edit_of_what_a_move_left_behind_goes_with_the_photo() {
    let (_lib, mut ws, family, asset) = library();
    let work = ws.create_album("Work").unwrap();
    write_all(&mut ws, &asset);
    let entry = ws.move_to_album(&asset, family).unwrap().asset_id;
    let last = ws.move_to_album(&entry, work).unwrap().asset_id;
    change_all(&mut ws, &asset);
    assert_eq!(wrote(&ws, &entry), wrote(&ws, &asset));
    assert_eq!(wrote(&ws, &last), wrote(&ws, &asset));
    // A photo that was deleted and not moved keeps its edits to itself.
    ws.restore(&asset).unwrap();
    ws.soft_delete(&asset, 30).unwrap();
    ws.set_caption(&asset, "only here").unwrap();
    let caption = &ws.asset(&entry).unwrap().sidecar.caption;
    assert_eq!(caption.get().map(String::as_str), Some("Pond"));
}
