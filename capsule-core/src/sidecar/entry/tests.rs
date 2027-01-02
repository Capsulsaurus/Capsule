use super::*;
use crate::sidecar::sidecar_v1::tests::minimal;
use crate::sidecar::{ExportPrivacy, Fork, RegionShape, SIDECAR_SCHEMA_V1, sidecar_for_export};

const TS: &str = "2026-05-31T12:00:00Z";
const HERE: Uuid = Uuid::from_u128(0xA);
const THERE: Uuid = Uuid::from_u128(0xB);
const ENTRY: Uuid = Uuid::from_u128(0xE);

fn at(depth: u64, by: Uuid) -> Stamp {
    Stamp::new(depth, TS, by)
}

fn id(counter: u64) -> AddId {
    AddId {
        device: THERE,
        counter,
    }
}

/// The mark of a file that the photo has a copy of.
const COPIED: Uuid = Uuid::from_u128(0xC0);

/// A photo with something in every field, and a caption that displaced another.
fn source() -> SidecarV1 {
    let mut s = minimal();
    s.caption.set("draft".into(), at(1, THERE));
    s.caption.set("Lake".into(), at(2, THERE));
    s.rating.set(4, at(2, THERE));
    s.stack_membership.set(None, at(2, THERE));
    s.copied_files = [COPIED].into();
    s.tags_user.add("sea".into(), id(1));
    s.tags_user.add("gone".into(), id(2));
    s.tags_user.remove(id(2)).unwrap();
    let mut region = Region::new(RegionShape::Circle {
        cx: 0.5,
        cy: 0.5,
        r: 0.1,
    });
    region.labels.add("boat".into(), id(3));
    let register = s.regions.entry(Uuid::from_u128(0x7E)).or_default();
    write_region(register, Some(region), at(2, THERE));
    s
}

/// An entry says what the photo says, and nothing of who wrote it, what they had written before, or
/// which asset it was.
#[test]
fn an_entry_tells_nothing_of_the_album_it_came_from() {
    let source = source();
    let entry = source.copied_to(ENTRY);
    assert_eq!(entry.caption.get(), source.caption.get());
    assert_eq!(entry.rating.get(), Some(&4));
    assert_eq!(entry.tags_user.value(), source.tags_user.value());
    assert_eq!(entry.regions.len(), 1);
    assert!(entry.stack_membership.get().is_none());
    assert!(entry.copied_files.is_empty());
    assert_eq!(entry.deepest_write(), 1);
    assert!(entry.is_copy_of(&source.uuid));
    assert!(!entry.is_copy_of(&ENTRY));

    let bytes = entry.to_canonical_vec();
    let holds = |needle: &[u8]| bytes.windows(needle.len()).any(|window| window == needle);
    assert!(holds(b"sea"));
    for secret in [b"draft".as_slice(), b"gone"] {
        assert!(!holds(secret));
    }
    // `device_id` is what import recorded, of whoever took the photo in.
    for secret in [THERE, source.uuid, Uuid::from_u128(0x7E)] {
        assert!(!holds(secret.as_bytes()) && !holds(secret.to_string().as_bytes()));
    }
    let kept = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(kept.copied_from, entry.copied_from);
    let exported = sidecar_for_export(&entry, ExportPrivacy::default());
    assert!(exported.copied_from.is_none());
    let exported = sidecar_for_export(&source, ExportPrivacy::default());
    assert!(exported.copied_files.is_empty());
}

/// Who has only the entry cannot try out a device it knows, a mark's id or a rating against what
/// the entry records: nothing is derived from the link alone. Two entries of one photo share none.
#[test]
fn what_an_entry_records_cannot_be_guessed_at() {
    let source = source();
    let entry = source.copied_to(ENTRY);
    let from = entry.copied_from.as_ref().unwrap();
    let device = Uuid::new_v5(&from.link, THERE.as_bytes());
    let labels = entry.tags_user.entries();
    assert!(labels.iter().all(|(id, _)| id.device != device));
    let mark = Uuid::new_v5(&from.link, Uuid::from_u128(0x7E).as_bytes());
    assert!(!entry.regions.contains_key(&mark));
    let rating = |key: &str| hash_bytes(&cbor::to_canonical_vec(&(from.link, key, 4u8)).unwrap());
    assert!(!from.taken.contains(&rating("rating")));

    let other = source.copied_to(HERE);
    let theirs = other.copied_from.as_ref().unwrap();
    assert!(from.link != theirs.link && from.taken.is_disjoint(&theirs.taken));
    assert!(
        entry
            .regions
            .keys()
            .all(|id| !other.regions.contains_key(id))
    );
}

/// Taking is a function of the two states: again it changes nothing, and from another asset too.
#[test]
fn what_was_taken_is_not_taken_twice() {
    let mut source = source();
    let mut entry = source.copied_to(ENTRY);
    assert!(!entry.take_from(&source, 2));
    source.caption.set("Pond".into(), at(3, THERE));
    source.tags_user.add("late".into(), id(4));
    assert!(entry.take_from(&source, 2));
    assert_eq!(entry.caption.get().unwrap(), "Pond");
    assert_eq!(entry.tags_user.value().len(), 2);
    let once = entry.clone();
    assert!(!entry.take_from(&source, 3));
    assert_eq!(entry, once);

    let mut other = source.clone();
    other.uuid = HERE;
    other.caption.set("another photo's".into(), at(4, THERE));
    assert!(!entry.take_from(&other, 3));
}

/// Two devices take the same edit apart, and one of them also changed the caption on the entry. The
/// other's record adds nothing to the accepted one, and the user's caption is not under the taken
/// one, whichever way the two writes of one depth sort.
#[test]
fn a_taken_value_never_ends_on_top_of_the_entrys_own() {
    for user in [Uuid::nil(), Uuid::max()] {
        let mut source = source();
        let entry = source.copied_to(ENTRY);
        source.caption.set("Pond".into(), at(3, THERE));
        source.cull.set(Default::default(), at(4, THERE));

        let mut accepted = entry.clone();
        accepted.caption.set("mine".into(), at(2, user));
        let mut apart = entry.clone();
        assert!(apart.take_from(&source, 2));
        let fork = Fork {
            shared: 1,
            accepted: 2,
            device: HERE,
        };
        let mut merged = accepted.with_unaccepted(&apart, fork);
        merged.take_from(&source, fork.next());
        assert_eq!(merged.caption.get().unwrap(), "mine");
        assert!(merged.caption.writes().any(|write| write.value == "Pond"));
        assert!(!merged.take_from(&source, fork.next() + 1));

        // Both took it and nothing else: one record says it all.
        let again = apart.with_unaccepted(&apart, fork);
        assert_eq!(again, apart);
    }
}

/// Rate `source`, one record later than its last.
fn rate(source: &mut SidecarV1, stars: u8) {
    let depth = source.rating.deepest() + 1;
    source.rating.set(stars, at(depth, THERE));
}

/// Of the user's rating and the source's the higher stands, and what the source raises it to stays
/// when the source goes down again: there is no log to find the user's own in.
#[test]
fn a_later_rating_of_the_source_never_takes_the_entrys_own_down() {
    let mut source = source();
    let mut entry = source.copied_to(ENTRY);
    entry.rating.set(3, at(2, HERE));
    let before = entry.clone();

    rate(&mut source, 5);
    assert!(entry.take_from(&source, 3));
    assert_eq!(entry.rating.get(), Some(&5));
    rate(&mut source, 1);
    entry.take_from(&source, 4);
    assert_eq!(entry.rating.get(), Some(&5));

    // A device that only ever saw the source's last rating.
    let mut late = before;
    late.take_from(&source, 3);
    assert_eq!(late.rating.get(), Some(&3));

    // What the user writes after that is still the last word.
    entry.rating.set(2, at(5, HERE));
    assert!(!entry.take_from(&source, 6));
    assert_eq!(entry.rating.get(), Some(&2));
}

/// The user rates the entry while another device takes the source's rating. Whichever record is
/// accepted first and however the two writes sort, the higher stands, and as the user's own.
#[test]
fn a_rating_taken_apart_from_the_entrys_own_does_not_replace_it() {
    let fork = Fork {
        shared: 1,
        accepted: 2,
        device: HERE,
    };
    for user in [Uuid::nil(), HERE, Uuid::max()] {
        for (own, stands) in [(3, 5), (5, 5)] {
            let mut source = source();
            let entry = source.copied_to(ENTRY);
            let mut rated = entry.clone();
            rated.rating.set(own, at(2, user));
            rate(&mut source, 5);
            let mut took = entry.clone();
            assert!(took.take_from(&source, 2));
            rate(&mut source, 1);

            for (accepted, mine) in [(&rated, &took), (&took, &rated)] {
                let mut merged = accepted.with_unaccepted(mine, fork);
                assert_eq!(merged.rating.get(), Some(&stands), "{user}: {own}");
                assert!(merged.deepest_write() <= fork.next());
                merged.take_from(&source, fork.next() + 1);
                assert_eq!(merged.rating.get(), Some(&stands), "{user}: {own}");
            }
        }
    }
}

/// The same for an entry that was already rated before the two histories part, where what the
/// source raises is not the first value of the entry's own.
#[test]
fn a_raised_rating_does_not_replace_a_higher_one_written_apart() {
    let fork = Fork {
        shared: 2,
        accepted: 3,
        device: HERE,
    };
    for user in [Uuid::nil(), HERE, Uuid::max()] {
        for (before, own, theirs, stands) in [(1, 3, 2, 3), (3, 4, 5, 5), (1, 2, 2, 2)] {
            let mut source = source();
            source.rating = LwwLatest::new();
            let mut entry = source.copied_to(ENTRY);
            entry.rating.set(before, at(2, HERE));
            let mut rated = entry.clone();
            rated.rating.set(own, at(3, user));
            rate(&mut source, theirs);
            let mut took = entry.clone();
            assert!(took.take_from(&source, 3));
            assert_eq!(took.rating.get(), Some(&theirs));

            for (accepted, mine) in [(&rated, &took), (&took, &rated)] {
                let merged = accepted.with_unaccepted(mine, fork);
                let context = format!("{user}: {before}, {own} and {theirs}");
                assert_eq!(merged.rating.get(), Some(&stands), "{context}");
                assert!(merged.deepest_write() <= fork.next());
            }
        }
    }
}

/// Two devices take different ratings of the source over the entry's own. The higher stands, except
/// over the one of a device that had taken both and whose user lowered it in between.
#[test]
fn of_two_raised_ratings_the_one_that_knew_the_other_stands() {
    let mut source = source();
    source.rating = LwwLatest::new();
    let mut entry = source.copied_to(ENTRY);
    entry.rating.set(1, at(2, HERE));
    let taking = |entry: &SidecarV1, source: &SidecarV1, depth| {
        let mut took = entry.clone();
        assert!(took.take_from(source, depth));
        took
    };
    rate(&mut source, 5);
    let five = taking(&entry, &source, 3);
    let mut lowered = five.clone();
    lowered.rating.set(2, at(4, THERE));
    rate(&mut source, 3);
    let three = taking(&entry, &source, 3);
    let lowered = taking(&lowered, &source, 5);
    assert_eq!(lowered.rating.get(), Some(&3));

    let merged = |accepted: &SidecarV1, at, mine: &SidecarV1| {
        let fork = Fork {
            shared: 2,
            accepted: at,
            device: HERE,
        };
        accepted.with_unaccepted(mine, fork).rating.get().copied()
    };
    assert_eq!(merged(&five, 3, &three), Some(5));
    assert_eq!(merged(&three, 3, &five), Some(5));
    assert_eq!(merged(&five, 3, &lowered), Some(3));
    assert_eq!(merged(&lowered, 5, &five), Some(3));
}

/// A user who lowers the rating the entry took knew it, so the same rating taken apart on another
/// device does not come back over theirs.
#[test]
fn a_rating_lowered_after_the_source_was_taken_stands() {
    let mut source = source();
    let entry = source.copied_to(ENTRY);
    rate(&mut source, 5);
    let mut took = entry.clone();
    assert!(took.take_from(&source, 2));
    let mut lowered = took.clone();
    lowered.rating.set(2, at(3, THERE));
    let fork = |accepted| Fork {
        shared: 1,
        accepted,
        device: HERE,
    };
    let merged = lowered.with_unaccepted(&took, fork(3));
    assert_eq!(merged.rating.get(), Some(&2));
    let merged = took.with_unaccepted(&lowered, fork(2));
    assert_eq!(merged.rating.get(), Some(&2));
}
