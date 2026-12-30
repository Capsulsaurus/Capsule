//! The snapshot of a real library, and the lists read from it.

use super::*;
use crate::testing::{Scratch, burst};

fn ids(page: &Page<'_>) -> Vec<Uuid> {
    page.entries.iter().map(|entry| entry.asset_id).collect()
}

/// Give the photos capture times, the first the newest.
fn newest_first(ws: &mut Workspace, ids: &[Uuid]) {
    for (hours, id) in (0..).zip(ids) {
        let taken: Timestamp = "2026-05-01T12:00:00Z".parse().expect("a time");
        let taken = taken - jiff::SignedDuration::from_hours(hours);
        ws.set_capture_timestamp(id, taken).expect("a time is set");
    }
}

#[test]
fn a_view_is_read_a_page_at_a_time_newest_first() {
    let scratch = Scratch::new();
    let (mut ws, photos) = scratch.with_photos(5);
    newest_first(&mut ws, &photos);
    let catalogue = Catalogue::read(&ws);
    let album = ws.default_album_id();
    for view in [
        View::Timeline,
        View::Pass,
        View::Album(album),
        View::AlbumPass(album),
    ] {
        let first = catalogue.page(view, 0, 2);
        assert_eq!((ids(&first), first.total), (photos[..2].to_vec(), 5));
        assert_eq!(ids(&catalogue.page(view, 4, 2)), photos[4..]);
        assert!(ids(&catalogue.page(view, 9, 2)).is_empty());
    }
    let nowhere = catalogue.page(View::Album(Uuid::nil()), 0, 2);
    assert_eq!((ids(&nowhere), nowhere.total), (vec![], 0));
}

#[test]
fn an_entry_has_the_flag_the_stars_and_the_stack() {
    let scratch = Scratch::new();
    let (mut ws, photos) = scratch.with_photos(2);
    ws.set_cull(&photos[0], CullFlag::Pick).unwrap();
    ws.set_rating(&photos[0], 4).unwrap();
    let stack_id = burst(&mut ws, &photos);
    let mut catalogue = Catalogue::read(&ws);

    let entry = catalogue.entry(photos[0]).expect("listed");
    assert_eq!((entry.flag, entry.rating), (CullFlag::Pick, Some(4)));
    assert_eq!(entry.ext, "jpg");
    let place = StackPlace {
        stack_id,
        role: StackRole::Primary,
        member_index: Some(0),
    };
    assert_eq!(entry.stack, Some(place));
    let stack = catalogue.stack(stack_id).expect("listed");
    assert_eq!(stack.members[0], (photos[0], StackRole::Primary));
    assert_eq!(stack.members.len(), 2);
    let album = catalogue.album(ws.default_album_id()).expect("listed");
    assert_eq!(album.name, "Imports");

    catalogue.set_flags(&[
        (photos[1], CullFlag::Reject),
        (Uuid::nil(), CullFlag::Reject),
    ]);
    let flag = catalogue.entry(photos[1]).map(|entry| entry.flag);
    assert_eq!(flag, Some(CullFlag::Reject));
    assert!(catalogue.newer().is_empty() && !catalogue.is_newer(photos[0]));
}

/// The timeline has a stack as its cover. The pass has every member that may be flagged.
#[test]
fn a_pass_has_the_members_of_a_stack_and_nothing_hidden_or_in_the_trash() {
    let scratch = Scratch::new();
    let (mut ws, photos) = scratch.with_photos(7);
    newest_first(&mut ws, &photos);
    burst(&mut ws, &photos[..4]);
    ws.set_hidden(&photos[2], true).unwrap();
    ws.soft_delete(&photos[3], None).unwrap();
    ws.set_hidden(&photos[4], true).unwrap();
    ws.soft_delete(&photos[5], None).unwrap();
    let catalogue = Catalogue::read(&ws);
    assert_eq!(catalogue.timeline(), [photos[0], photos[6]]);
    let shown = [photos[0], photos[1], photos[6]];
    assert_eq!(ids(&catalogue.page(View::Pass, 0, 9)), shown);
    let album = View::AlbumPass(ws.default_album_id());
    assert_eq!(ids(&catalogue.page(album, 0, 9)), shown);
}

/// The next member stands for the stack in the timeline, and it still wants a verdict.
#[test]
fn a_stack_whose_cover_is_in_the_trash_has_the_next_as_its_cover() {
    let scratch = Scratch::new();
    let (mut ws, photos) = scratch.with_photos(2);
    burst(&mut ws, &photos);
    ws.soft_delete(&photos[0], None).unwrap();
    let catalogue = Catalogue::read(&ws);
    assert_eq!(catalogue.timeline(), [photos[1]]);
    assert_eq!(ids(&catalogue.page(View::Pass, 0, 9)), [photos[1]]);
}

/// A photo of two albums is gone through once, each album's pass has its own entry.
#[test]
fn a_photo_in_two_albums_is_in_the_pass_once() {
    let scratch = Scratch::new();
    let (mut ws, photos) = scratch.with_photos(1);
    let trips = Uuid::now_v7();
    ws.create_album_with_id(trips, "Trips").unwrap();
    let other = ws.add_to_album(&photos[0], trips).unwrap().asset_id;
    let catalogue = Catalogue::read(&ws);
    assert_eq!(catalogue.entries().len(), 2);
    let pass = catalogue.page(View::Pass, 0, 9);
    assert_eq!(ids(&pass), catalogue.timeline());
    assert_eq!(pass.total, 1);
    assert_eq!(ids(&catalogue.page(View::AlbumPass(trips), 0, 9)), [other]);
}

/// The timeline has the cover as its entry in another album. The other member is in no other view,
/// so the pass has the stack, with the cover that a verdict on it writes too.
#[test]
fn a_pass_has_a_stack_whose_cover_the_timeline_has_from_another_album() {
    let scratch = Scratch::new();
    let (mut ws, photos) = scratch.with_photos(2);
    let trips = Uuid::now_v7();
    ws.create_album_with_id(trips, "Trips").unwrap();
    let copy = ws.add_to_album(&photos[0], trips).unwrap().asset_id;
    // The timeline keeps the entry that sorts first: here the one in no stack.
    newest_first(&mut ws, &[copy, photos[0], photos[1]]);
    burst(&mut ws, &photos);
    let catalogue = Catalogue::read(&ws);
    assert_eq!(catalogue.timeline(), [copy]);
    let pass = catalogue.page(View::Pass, 0, 9);
    assert_eq!(ids(&pass), [copy, photos[0], photos[1]]);

    // With the other member there from that album too, no photo of the stack is missing.
    let second = ws.add_to_album(&photos[1], trips).unwrap().asset_id;
    newest_first(&mut ws, &[copy, second, photos[0], photos[1]]);
    let catalogue = Catalogue::read(&ws);
    assert_eq!(catalogue.timeline(), [copy, second]);
    assert_eq!(ids(&catalogue.page(View::Pass, 0, 9)), [copy, second]);
}

/// Both stacks have their cover in the timeline from a third album, and share a photo that the
/// timeline lacks. One of them is enough to review it: the one whose entry of it sorts first, on
/// every read.
#[test]
fn a_pass_has_the_same_one_of_two_stacks_that_share_a_photo() {
    // A read that took the order of a hash map would pick either, so one read proves nothing.
    const READS: usize = 16;
    let scratch = Scratch::new();
    let (mut ws, photos) = scratch.with_photos(3);
    let [cover, second, shared] = photos[..] else {
        panic!("three photos");
    };
    let [trips, best] = [Uuid::now_v7(), Uuid::now_v7()];
    ws.create_album_with_id(trips, "Trips").unwrap();
    ws.create_album_with_id(best, "Best").unwrap();
    let mut add = |id: Uuid, album| ws.add_to_album(&id, album).unwrap().asset_id;
    let (trips_cover, trips_shared) = (add(second, trips), add(shared, trips));
    let shown = [add(cover, best), add(second, best)];
    burst(&mut ws, &[cover, shared]);
    burst(&mut ws, &[trips_cover, trips_shared]);

    let stacks = [[cover, shared], [trips_cover, trips_shared]];
    for [first, other] in [stacks, [stacks[1], stacks[0]]] {
        let order = [shown.as_slice(), &first, &other, &[second]].concat();
        newest_first(&mut ws, &order);
        for _ in 0..READS {
            let catalogue = Catalogue::read(&ws);
            assert_eq!(catalogue.timeline(), shown);
            let pass = ids(&catalogue.page(View::Pass, 0, 9));
            assert_eq!(pass, [shown, first].concat());
        }
    }
}

/// A library has one stack for every few photos, so what each one costs must not grow with the
/// library.
#[test]
fn more_stacks_take_no_more_looks_at_the_library() {
    let scratch = Scratch::new();
    let (mut ws, photos) = scratch.with_photos(12);
    let visits = |ws: &Workspace, stacks: usize| {
        let before = ws.asset_visits();
        assert_eq!(Catalogue::read(ws).stacks().len(), stacks);
        ws.asset_visits() - before
    };
    burst(&mut ws, &photos[..2]);
    let with_one = visits(&ws, 1);
    for pair in photos[2..].chunks(2) {
        burst(&mut ws, pair);
    }
    assert_eq!(visits(&ws, 6), with_one);
}
