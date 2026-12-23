use super::*;
use crate::metadata::crdt::{AddId, Stamp};

const DEV_A: Uuid = Uuid::from_u128(0xA);
const DEV_B: Uuid = Uuid::from_u128(0xB);

fn rect() -> RegionShape {
    RegionShape::Rect {
        x: 0.25,
        y: 0.25,
        w: 0.5,
        h: 0.5,
    }
}

fn labelled(shape: RegionShape, labels: &[(&str, AddId)]) -> Region {
    let mut region = Region::new(shape);
    for (label, id) in labels {
        region.labels.add((*label).to_string(), *id);
    }
    region
}

fn register(value: Option<Region>, depth: u64, by: Uuid) -> Lww<Option<Region>> {
    let mut reg = Lww::new();
    write_region(
        &mut reg,
        value,
        Stamp::new(depth, "2026-05-31T10:00:00Z", by),
    );
    reg
}

fn add(device: Uuid, counter: u64) -> AddId {
    AddId { device, counter }
}

#[test]
fn shape_validation_enforces_the_normalized_contract() {
    assert_eq!(rect().validate(), Ok(()));
    assert_eq!(
        RegionShape::Circle {
            cx: 0.5,
            cy: 0.5,
            r: 0.1
        }
        .validate(),
        Ok(())
    );
    assert_eq!(
        RegionShape::Circle {
            cx: 1.5,
            cy: 0.5,
            r: 0.1
        }
        .validate(),
        Err(RegionError::OutOfRange)
    );
    assert_eq!(
        RegionShape::Circle {
            cx: f32::NAN,
            cy: 0.5,
            r: 0.1
        }
        .validate(),
        Err(RegionError::OutOfRange)
    );
    assert_eq!(
        RegionShape::Rect {
            x: 0.1,
            y: 0.1,
            w: 0.0,
            h: 0.2
        }
        .validate(),
        Err(RegionError::Empty)
    );
    assert_eq!(
        RegionShape::Rect {
            x: 0.8,
            y: 0.1,
            w: 0.3,
            h: 0.2
        }
        .validate(),
        Err(RegionError::PastEdge)
    );
}

#[test]
fn a_circles_radius_is_a_fraction_of_the_shorter_side() {
    let circle = |cx: f32, cy: f32, r: f32| RegionShape::Circle { cx, cy, r }.validate();
    // `r` spans exactly `r` of `min(width, height)`, so `r = 0.5` centred is the inscribed
    // circle on any aspect ratio, and a circle touching the edges is inside the image.
    assert_eq!(circle(0.5, 0.5, 0.5), Ok(()));
    assert_eq!(circle(0.25, 0.75, 0.25), Ok(()));
    // Which axis is shorter is not recorded, so the circle must fit `r` from its centre on
    // both: on the shorter one it spans exactly that, on the longer one less.
    assert_eq!(circle(0.5, 0.5, 0.51), Err(RegionError::PastEdge));
    assert_eq!(circle(0.1, 0.5, 0.2), Err(RegionError::PastEdge));
    assert_eq!(circle(0.5, 0.9, 0.2), Err(RegionError::PastEdge));
    assert_eq!(circle(0.9, 0.5, 0.2), Err(RegionError::PastEdge));
    assert_eq!(circle(0.5, 0.1, 0.2), Err(RegionError::PastEdge));
}

#[test]
fn concurrent_label_adds_on_one_region_both_survive() {
    let a = register(
        Some(labelled(rect(), &[("Alice", add(DEV_A, 0))])),
        1,
        DEV_A,
    );
    let b = register(Some(labelled(rect(), &[("Bob", add(DEV_B, 0))])), 1, DEV_B);
    let ab = merge_region_register(&a, &b);
    let ba = merge_region_register(&b, &a);
    assert_eq!(ab, ba);
    let labels = live_region(&ab).unwrap().labels.value();
    assert!(labels.contains("Alice") && labels.contains("Bob"));
}

#[test]
fn concurrent_add_and_remove_converge() {
    // Both devices observed Alice's add; A removes it while B adds Bob.
    let base = labelled(rect(), &[("Alice", add(DEV_A, 0))]);
    let mut removed = base.clone();
    removed.labels.remove(add(DEV_A, 0)).unwrap();
    let mut added = base;
    added.labels.add("Bob".into(), add(DEV_B, 0));

    let a = register(Some(removed), 1, DEV_A);
    let b = register(Some(added), 1, DEV_B);
    let ab = merge_region_register(&a, &b);
    assert_eq!(ab, merge_region_register(&b, &a));
    let labels = live_region(&ab).unwrap().labels.value();
    assert_eq!(
        labels.into_iter().collect::<Vec<_>>(),
        vec!["Bob".to_string()]
    );
}

#[test]
fn a_delete_absorbs_a_deeper_edit() {
    let edit = register(
        Some(labelled(rect(), &[("Alice", add(DEV_A, 0))])),
        2,
        DEV_A,
    );
    let delete = register(None, 1, DEV_B);
    let merged = merge_region_register(&edit, &delete);
    assert_eq!(merged, merge_region_register(&delete, &edit));
    assert!(live_region(&merged).is_none());
    assert_eq!(merged.get(), Some(&None));
}

#[test]
fn the_deeper_shape_wins_between_live_writes() {
    let moved = RegionShape::Circle {
        cx: 0.1,
        cy: 0.1,
        r: 0.05,
    };
    let a = register(Some(Region::new(rect())), 1, DEV_A);
    let b = register(Some(Region::new(moved)), 2, DEV_B);
    assert_eq!(
        live_region(&merge_region_register(&a, &b)).unwrap().shape,
        moved
    );
    assert_eq!(
        live_region(&merge_region_register(&b, &a)).unwrap().shape,
        moved
    );
}

#[test]
fn map_merge_unions_region_ids() {
    let r1 = Uuid::from_u128(1);
    let r2 = Uuid::from_u128(2);
    let mut local: Regions = BTreeMap::new();
    local.insert(r1, register(Some(Region::new(rect())), 1, DEV_A));
    let mut remote: Regions = BTreeMap::new();
    remote.insert(r2, register(Some(Region::new(rect())), 1, DEV_B));
    merge_regions(&mut local, &remote);
    assert_eq!(local.keys().copied().collect::<Vec<_>>(), vec![r1, r2]);
}

#[test]
fn a_region_write_whose_stamp_does_not_parse_changes_nothing() {
    let good = register(Some(Region::new(rect())), 1, DEV_A);
    let mut bad = Lww::new();
    write_region(&mut bad, None, Stamp::new(9, "not-a-date", DEV_B));
    assert_eq!(merge_region_register(&good, &bad), good);
    assert_eq!(merge_region_register(&bad, &good), good);
}

/// Two devices each hold a region with a key the other never saw, and neither knows what it is.
#[test]
fn a_join_keeps_the_unknown_keys_of_both_sides() {
    let keys = |key: &str| {
        let map = BTreeMap::from([(key.to_owned(), Value::Bool(true))]);
        Unknown::try_from(map).unwrap()
    };
    let with = |key: &str, depth, by| {
        let mut region = labelled(rect(), &[]);
        region.unknown = keys(key);
        register(Some(region), depth, by)
    };
    let joined = merge_region_register(&with("one", 1, DEV_A), &with("two", 2, DEV_B));
    let region = live_region(&joined).unwrap();
    let names: Vec<_> = region.unknown.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(names, ["one", "two"]);
}
