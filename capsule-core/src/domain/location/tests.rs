use proptest::prelude::*;

use super::*;

fn wgs(lat: f64, lon: f64) -> Wgs84Location {
    Wgs84Location::normalize(lat, lon, GpsDatum::Wgs84).unwrap()
}

fn covered(ranges: &[RangeInclusive<u64>], location: Wgs84Location) -> bool {
    ranges.iter().any(|r| r.contains(&location.cell().id()))
}

/// The inverse of the interleaving, written the other way round.
fn deinterleave(id: u64) -> (u32, u32) {
    let pick = |offset: u32| (0..18).fold(0, |v, i| v | ((id >> (2 * i + offset) & 1) as u32) << i);
    (pick(0), pick(1))
}

/// The fixed point set whose cells every target must agree on (Places, rule I3). CI runs this on
/// x86_64 and on arm64. The named cells follow from the grid's definition: the equator and the
/// prime meridian meet in the middle, and a latitude past the Mercator limit takes an edge row.
#[test]
fn location_cells_are_identical_on_every_target() {
    const LAST: u32 = (1 << 18) - 1;
    const MID: u32 = 1 << 17;
    let edges = [
        ((0.0, 0.0), (MID, MID)),
        ((90.0, -180.0), (0, 0)),
        ((-90.0, 180.0), (LAST, LAST)),
        ((85.06, 0.0), (MID, 0)),
        ((-85.06, 0.0), (MID, LAST)),
        ((0.0, 180.0), (LAST, MID)),
        ((0.0, -180.0), (0, MID)),
    ];
    for ((lat, lon), want) in edges {
        assert_eq!(
            deinterleave(wgs(lat, lon).cell().id()),
            want,
            "({lat}, {lon})"
        );
    }

    // Denver, whose level-14 tile is the published 14/3413/6202.
    let (x, y) = deinterleave(wgs(40.0, -105.0).cell().id());
    assert_eq!((x >> 4, y >> 4), (3413, 6202));

    // Every result of a dense sweep, folded into one number: a one-bit difference in a cell or a
    // normalized coordinate on any target changes it.
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    let mut fold = |v: u64| digest = (digest ^ v).wrapping_mul(0x0100_0000_01b3);
    for i in 0..=360 {
        for j in 0..=360 {
            let (lat, lon) = (f64::from(i) * 0.5 - 90.0, f64::from(j) - 180.0);
            fold(wgs(lat, lon).cell().id());
            let (lat, lon) = (18.0 + f64::from(i) * 0.1, 73.0 + f64::from(j) * 0.17);
            let shifted = Wgs84Location::normalize(lat, lon, GpsDatum::Gcj02).unwrap();
            fold(shifted.lat().to_bits());
            fold(shifted.lon().to_bits());
            fold(shifted.cell().id());
        }
    }
    assert_eq!(
        digest, 12_111_104_765_810_500_476,
        "the pinned digest of the sweep"
    );
}

#[test]
fn wgs84_is_verbatim_and_gcj02_is_shifted_and_approximate() {
    let exact = wgs(39.9, 116.4);
    assert_eq!((exact.lat(), exact.lon()), (39.9, 116.4));
    assert!(!exact.approximate());

    let china = Wgs84Location::normalize(39.916_404, 116.410_244, GpsDatum::Gcj02).unwrap();
    assert!(china.approximate());
    assert!((china.lon() - 116.404).abs() < 1e-5, "{}", china.lon());
    assert!((china.lat() - 39.915).abs() < 1e-5, "{}", china.lat());
}

#[test]
fn invalid_operands_are_refused() {
    assert!(Wgs84Location::normalize(f64::NAN, 0.0, GpsDatum::Wgs84).is_err());
    assert!(Wgs84Location::normalize(91.0, 0.0, GpsDatum::Gcj02).is_err());
    assert!(GeoBox::new(10.0, 0.0, 5.0, 1.0).is_err(), "south of north");
    assert!(GeoBox::new(0.0, 0.0, 1.0, 181.0).is_err());
    assert!(GeoDisc::new(0.0, 999.0, 5.0).is_err());
    for radius in [0.0, 0.99, -1.0, 20_000_001.0, f64::NAN, f64::INFINITY] {
        assert!(
            matches!(
                GeoDisc::new(0.0, 0.0, radius),
                Err(LocationError::Radius(_))
            ),
            "{radius}"
        );
    }
    assert!(GeoDisc::new(0.0, 0.0, 1.0).is_ok());
    assert!(GeoDisc::new(0.0, 0.0, 20_000_000.0).is_ok());
}

/// 180 and -180 are stored in opposite columns and name one meridian.
#[test]
fn a_box_touching_the_antimeridian_covers_both_spellings_of_it() {
    for (west, east) in [
        (180.0, -170.0),
        (170.0, -180.0),
        (170.0, 180.0),
        (-180.0, -170.0),
        (180.0, 180.0),
    ] {
        let area = GeoBox::new(-1.0, west, 1.0, east).unwrap();
        let ranges = area.cell_ranges();
        for lon in [180.0, -180.0] {
            assert!(area.contains(wgs(0.0, lon)), "{west}..{east} holds {lon}");
            assert!(covered(&ranges, wgs(0.0, lon)), "{west}..{east} at {lon}");
        }
    }
}

/// A pole is one point, so a box that reaches it holds it under any longitude.
#[test]
fn a_box_reaching_a_pole_covers_it_at_every_longitude() {
    for (south, north, pole) in [(80.0, 90.0, 90.0), (-90.0, -80.0, -90.0)] {
        let area = GeoBox::new(south, 10.0, north, 20.0).unwrap();
        let ranges = area.cell_ranges();
        for lon in [-180.0, -90.0, 0.0, 15.0, 180.0] {
            assert!(area.contains(wgs(pole, lon)));
            assert!(covered(&ranges, wgs(pole, lon)), "pole {pole} at {lon}");
        }
    }
}

/// The ranges narrow the search: a city-sized box must not scan the continent around it.
#[test]
fn a_small_box_covers_few_cells() {
    let area = GeoBox::new(48.80, 2.25, 48.90, 2.42).unwrap();
    let cells: u64 = area
        .cell_ranges()
        .iter()
        .map(|r| r.end() - r.start() + 1)
        .sum();
    // The box is about 124 x 111 leaf cells.
    assert!((13_000..40_000).contains(&cells), "{cells}");
}

#[test]
fn the_whole_world_is_one_range() {
    let world = GeoBox::new(-90.0, -180.0, 90.0, 180.0).unwrap();
    let whole = 0..=(1 << 36) - 1;
    assert_eq!(world.cell_ranges(), std::slice::from_ref(&whole));
}

fn latitude() -> impl Strategy<Value = f64> {
    prop_oneof![
        4 => -90.0..=90.0,
        2 => 84.9..=90.0,
        2 => -90.0..=-84.9,
        1 => prop::sample::select(vec![90.0, -90.0, 0.0, 85.051_128_78, -85.051_128_78]),
    ]
}

fn longitude() -> impl Strategy<Value = f64> {
    prop_oneof![
        4 => -180.0..=180.0,
        2 => 179.9..=180.0,
        2 => -180.0..=-179.9,
        1 => prop::sample::select(vec![180.0, -180.0, 0.0]),
    ]
}

proptest! {
    #[test]
    fn ranges_hold_every_point_of_the_box(
        (a, b, point_lat) in (latitude(), latitude(), latitude()),
        (west, east, point_lon) in (longitude(), longitude(), longitude()),
        (t, u) in (0.0..=1.0f64, 0.0..=1.0f64),
    ) {
        let area = GeoBox::new(a.min(b), west, a.max(b), east).unwrap();
        let ranges = area.cell_ranges();
        prop_assert!(ranges.len() <= MAX_RANGES);
        prop_assert!(ranges.windows(2).all(|w| *w[0].end() < *w[1].start()));
        let blend = |p: f64, q: f64, t: f64| (p + (q - p) * t).clamp(p.min(q), p.max(q));
        for (lat, lon) in [
            (point_lat, point_lon),
            (a, west), (b, east), (a, point_lon), (point_lat, west),
            (blend(a, b, t), blend(west, east, u)),
        ] {
            let at = wgs(lat, lon);
            prop_assert!(!area.contains(at) || covered(&ranges, at), "({lat}, {lon})");
        }
    }

    #[test]
    fn ranges_hold_every_point_of_the_disc(
        (lat, lon) in (latitude(), longitude()),
        (dlat, dlon) in (-1.0..=1.0f64, -1.0..=1.0f64),
        scale in prop::sample::select(vec![0.0001, 0.01, 1.0, 90.0]),
        radius in prop_oneof![1.0..=1_000.0f64, 1_000.0..=20_000_000.0f64],
    ) {
        let disc = GeoDisc::new(lat, lon, radius).unwrap();
        let ranges = disc.bounding_box().cell_ranges();
        let at = wgs(
            (lat + dlat * scale).clamp(-90.0, 90.0),
            (lon + dlon * scale + 540.0).rem_euclid(360.0) - 180.0,
        );
        prop_assert!(disc.contains(wgs(lat, lon)));
        prop_assert!(covered(&ranges, wgs(lat, lon)));
        prop_assert!(!disc.contains(at) || covered(&ranges, at));
    }
}

#[test]
fn a_search_area_never_prints_where_it_is() {
    let area = GeoBox::new(48.0, 2.0, 49.0, 3.0).unwrap();
    let disc = GeoDisc::new(48.0, 2.0, 5.0).unwrap();
    assert_eq!(
        format!("{area:?} {disc:#?}"),
        "GeoBox(redacted) GeoDisc(redacted)"
    );
}

/// A grid cell's box and its leaf range are two views of the same square.
#[test]
fn a_grid_cell_bounds_the_locations_in_its_leaves() {
    for (lat, lon) in [
        (0.5, 0.5),
        (-33.8568, 151.2153),
        (51.4779, -0.0015),
        (-16.8, 179.999),
    ] {
        let at = wgs(lat, lon);
        for level in [4, 16, 17, 18] {
            let cell = at.cell().at_level(level).unwrap();
            assert_eq!(GridCell::new(level, cell.id()), Some(cell));
            assert!(
                cell.leaves().contains(&at.cell().id()),
                "{lat}, {lon} at {level}"
            );
            assert!(
                cell.bounds().unwrap().contains(at),
                "{lat}, {lon} at {level}"
            );
        }
        let cell = at.cell().at_level(16).unwrap();
        let children = cell.children().unwrap();
        assert_eq!(children[0].leaves().start(), cell.leaves().start());
        assert_eq!(children[3].leaves().end(), cell.leaves().end());
        assert!(
            children
                .windows(2)
                .all(|w| *w[0].leaves().end() + 1 == *w[1].leaves().start())
        );
        // The neighbour to the east holds none of it.
        let [_, _, _, east] = cell.bounds().unwrap().edges();
        assert!(
            wgs(lat, (east + 1e-4).min(180.0)).cell().at_level(16) != Some(cell)
                || east >= 179.9999
        );
    }
}

#[test]
fn an_edge_row_has_no_bounds_and_a_leaf_no_children() {
    for lat in [89.0, -90.0, 85.06] {
        let cell = wgs(lat, 10.0).cell().at_level(16).unwrap();
        assert_eq!(cell.bounds(), None, "{lat}");
    }
    let leaf = wgs(1.0, 1.0).cell().at_level(18).unwrap();
    assert_eq!(leaf.children(), None);
    assert_eq!(leaf.leaves().count(), 1);
    assert_eq!(GridCell::new(19, 0), None);
    assert_eq!(GridCell::new(1, 4), None);
    assert_eq!(format!("{leaf:?}"), "GridCell(level 18, redacted)");
}
