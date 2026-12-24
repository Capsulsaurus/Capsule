use super::*;
use crate::metadata::crdt::{AddId, Stamp};
use crate::sidecar::sidecar_v1::tests::minimal;
use crate::sidecar::{Region, RegionShape, live_region, write_region};

const TS: &str = "2026-05-31T12:00:00Z";
const A: Uuid = Uuid::from_u128(0xA);
const B: Uuid = Uuid::from_u128(0xB);
const REGION: Uuid = Uuid::from_u128(0x7E);

/// A holds records 1 to 3, of which the server accepted the first; it accepted B's 2 instead.
const FORK: Fork = Fork {
    shared: 1,
    accepted: 2,
    device: A,
};

fn base() -> SidecarV1 {
    let mut s = minimal();
    s.caption.set("base".into(), Stamp::new(1, TS, A));
    s
}

fn region(x: f32) -> Option<Region> {
    Some(Region::new(RegionShape::Rect {
        x,
        y: 0.1,
        w: 0.1,
        h: 0.1,
    }))
}

#[test]
fn nothing_of_ones_own_leaves_the_accepted_sidecar() {
    let mut accepted = base();
    accepted.caption.set("B's".into(), Stamp::new(2, TS, B));
    let merged = accepted.with_unaccepted(&base(), FORK);
    assert_eq!(merged, accepted);
}

#[test]
fn an_edit_to_another_field_is_kept_beside_the_accepted_one() {
    let mut accepted = base();
    accepted.caption.set("B's".into(), Stamp::new(2, TS, B));
    let mut mine = base();
    mine.rating.set(4, Stamp::new(2, TS, A));
    let id = AddId {
        device: A,
        counter: 7,
    };
    mine.tags_user.add("beach".into(), id);

    let merged = accepted.with_unaccepted(&mine, FORK);
    assert_eq!(merged.caption.get(), Some(&"B's".to_string()));
    assert_eq!(merged.rating.get(), Some(&4));
    assert!(merged.tags_user.value().contains("beach"));
    assert!(merged.deepest_write() <= FORK.next());
}

#[test]
fn an_edit_to_the_same_field_is_made_again_and_wins() {
    let mut accepted = base();
    accepted.caption.set("B's".into(), Stamp::new(2, TS, B));
    let mut mine = base();
    mine.caption.set("draft".into(), Stamp::new(2, TS, A));
    mine.caption.set("A's".into(), Stamp::new(3, TS, A));

    let merged = accepted.with_unaccepted(&mine, FORK);
    assert_eq!(merged.caption.get(), Some(&"A's".to_string()));
    assert_eq!(merged.caption.deepest(), FORK.next());
    assert_eq!(merged.caption.superseded[0].value, "B's");
}

/// A rating keeps no log, so the accepted history cannot show that it saw a write and moved on.
/// Where the write was made can: one at or before the fork is history already.
#[test]
fn a_rating_made_apart_is_made_again_and_one_history_overwrote_is_not() {
    let mut accepted = base();
    accepted.rating.set(5, Stamp::new(2, TS, B));
    let mut mine = base();
    mine.rating.set(4, Stamp::new(2, TS, A));
    let merged = accepted.with_unaccepted(&mine, FORK);
    assert_eq!(merged.rating.get(), Some(&4));
    assert_eq!(merged.rating.deepest(), FORK.next());

    let mut mine = base();
    mine.rating.set(3, Stamp::new(FORK.shared, TS, A));
    let merged = accepted.with_unaccepted(&mine, FORK);
    assert_eq!(merged.rating, accepted.rating);
}

/// The device's edit is on a base the server never accepted, so its depths are not positions in
/// history. They must not beat an accepted write, nor leave a write deeper than the record.
#[test]
fn depths_that_never_became_history_order_nothing() {
    let mut accepted = base();
    accepted.rating.set(5, Stamp::new(2, TS, B));
    let mut mine = base();
    // Not A's own: another device's write that A's unaccepted records happened to carry.
    mine.rating.set(1, Stamp::new(40, TS, Uuid::from_u128(1)));
    let merged = accepted.with_unaccepted(&mine, FORK);
    assert_eq!(merged.rating.get(), Some(&5));
    assert!(merged.deepest_write() <= FORK.next());
}

#[test]
fn a_region_moved_on_both_sides_takes_the_shape_made_again_and_a_delete_stands() {
    let written = |value: Option<Region>, depth, by| {
        let mut s = base();
        let register = s.regions.entry(REGION).or_default();
        write_region(register, value, Stamp::new(depth, TS, by));
        s
    };
    let mine = written(region(0.3), 3, A);
    let shape = |s: &SidecarV1| live_region(&s.regions[&REGION]).map(|r| r.shape);

    let moved = written(region(0.6), 2, B).with_unaccepted(&mine, FORK);
    assert_eq!(shape(&moved), region(0.3).map(|r| r.shape));
    assert_eq!(moved.deepest_write(), FORK.next());

    let deleted = written(None, 2, B).with_unaccepted(&mine, FORK);
    assert_eq!(shape(&deleted), None);
}
