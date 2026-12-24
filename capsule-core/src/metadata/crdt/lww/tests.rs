use super::*;

const NOON: &str = "2026-05-31T12:00:00Z";

fn dev(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn written(value: &str, depth: u64, by: Uuid) -> Lww<String> {
    let mut register = Lww::new();
    assert!(register.set(value.to_string(), Stamp::new(depth, NOON, by)));
    register
}

#[test]
fn the_deeper_write_wins_whatever_the_clocks_say() {
    let mut r = Lww::new();
    r.set(
        "deep".to_string(),
        Stamp::new(3, "1999-01-01T00:00:00Z", dev(1)),
    );
    r.set(
        "from a fast clock".to_string(),
        Stamp::new(2, "2099-01-01T00:00:00Z", dev(9)),
    );
    assert_eq!(r.get(), Some(&"deep".to_string()));
    assert_eq!(r.superseded.len(), 1);
    assert_eq!(r.superseded[0].value, "from a fast clock");
    assert_eq!(r.deepest(), 3);
}

#[test]
fn the_larger_device_wins_at_one_depth() {
    let mut r = written("from-9", 2, dev(9));
    r.merge(&written("from-1", 2, dev(1)));
    assert_eq!(r.get(), Some(&"from-9".to_string()));
    assert_eq!(r.superseded[0].value, "from-1");
}

#[test]
fn the_value_decides_between_two_writes_of_one_device_at_one_depth() {
    let (a, b) = (written("a", 2, dev(1)), written("b", 2, dev(1)));
    let mut ab = a.clone();
    ab.merge(&b);
    let mut ba = b.clone();
    ba.merge(&a);
    assert_eq!(ab, ba);
    assert_eq!(ab.superseded.len(), 1, "neither write is lost");
}

#[test]
fn the_log_holds_the_highest_writes_once_each() {
    let depths = 1..=(SUPERSEDED_CAP as u64 + 5);
    let mut up = Lww::new();
    let mut down = Lww::new();
    for depth in depths.clone() {
        up.merge(&written(&format!("v{depth}"), depth, dev(1)));
    }
    for depth in depths.rev() {
        down.merge(&written(&format!("v{depth}"), depth, dev(1)));
    }
    assert_eq!(up, down, "the order of arrival leaves no trace");
    assert_eq!(up.superseded.len(), SUPERSEDED_CAP);
    assert_eq!(up.superseded[0].depth, SUPERSEDED_CAP as u64 + 4);

    let before = up.clone();
    up.merge(&down);
    up.merge(&written("v1", 1, dev(1)));
    assert_eq!(up, before, "a write seen before adds nothing");
}

#[test]
fn one_write_with_two_times_is_one_write() {
    let mut a = Lww::new();
    a.set("v".to_string(), Stamp::new(1, NOON, dev(1)));
    a.set(
        "v".to_string(),
        Stamp::new(1, "2026-05-31T13:00:00Z", dev(1)),
    );
    assert!(a.superseded.is_empty());
}

#[test]
fn a_stamp_that_does_not_parse_changes_nothing() {
    let mut r = written("ok", 1, dev(1));
    let before = r.clone();
    assert!(!r.set("bad".to_string(), Stamp::new(5, "not-a-date", dev(2))));
    assert!(!r.set("bad".to_string(), Stamp::new(0, NOON, dev(2))));
    // Nor when another replica holds it.
    let forged = Lww {
        current: Some(Stamp::new(5, "not-a-date", dev(2)).on("bad".to_string())),
        superseded: vec![Stamp::new(0, NOON, dev(2)).on("bad".to_string())],
        unknown: Default::default(),
    };
    r.merge(&forged);
    assert_eq!(r, before);
}

#[test]
fn a_device_writes_its_own_displaced_value_again() {
    let mine = written("mine", 2, dev(1));
    let theirs = written("theirs", 2, dev(9));
    let mut merged = mine.clone();
    merged.merge(&theirs);
    assert_eq!(merged.get(), Some(&"theirs".to_string()));

    let mut other = merged.clone();
    assert!(
        !other.write_again(&mine, &theirs, dev(9), 3),
        "another device's write is that device's to repeat"
    );
    assert!(merged.write_again(&mine, &theirs, dev(1), 3));
    assert_eq!(merged.get(), Some(&"mine".to_string()));
    assert_eq!(merged.deepest(), 3);

    // What the other side had seen and replaced, it replaced knowingly.
    let mut seen = mine.clone();
    seen.merge(&written("theirs", 3, dev(9)));
    let mut merged = mine.clone();
    merged.merge(&seen);
    assert!(!merged.write_again(&mine, &seen, dev(1), 4));
    assert_eq!(merged.get(), Some(&"theirs".to_string()));
}

/// Every rating written before the register lost its log carries one, under a signature.
#[test]
fn a_log_an_earlier_build_wrote_beside_a_rating_is_given_back() {
    let mut logged = Lww::new();
    assert!(logged.set(2u8, Stamp::new(1, NOON, dev(1))));
    assert!(logged.set(4u8, Stamp::new(2, NOON, dev(1))));
    let bytes = crate::cbor::to_canonical_vec(&logged).unwrap();
    let mut rating: LwwLatest<u8> = crate::cbor::from_slice(&bytes).unwrap();
    assert_eq!(rating.get(), Some(&4));
    assert_eq!(crate::cbor::to_canonical_vec(&rating).unwrap(), bytes);

    assert!(rating.set(5, Stamp::new(3, NOON, dev(1))));
    assert_eq!(rating.unknown.iter().count(), 1);
    let fresh = crate::cbor::to_canonical_vec(&{
        let mut fresh = LwwLatest::new();
        fresh.set(5u8, Stamp::new(3, NOON, dev(1)));
        fresh
    });
    assert!(!fresh.unwrap().windows(10).any(|w| w == b"superseded"));
}
