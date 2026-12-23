use proptest::prelude::*;

use super::*;

/// Computed outside this crate from the rule's own text. A build whose arithmetic drifts gives
/// two recipients of one photo two places.
#[test]
fn a_fix_lands_on_its_fixed_vector() {
    for (from, to) in [
        // The equator, where a half rounds away from zero.
        ((0.0, 0.0), (0.0, 0.0)),
        ((0.0, 100.0), (0.0, 100.004_496_605_063_17)),
        (
            (0.0045, -0.0045),
            (0.008_993_210_126_354_602, -0.008_993_210_237_136_541),
        ),
        // 60°, where a degree of longitude is half as long.
        ((60.0, 10.0), (60.002_697_963_037_9, 10.001_265_368_737_162)),
        (
            (-60.0, -10.0),
            (-60.002_697_963_037_9, -10.001_265_368_737_162),
        ),
        ((89.9, 45.0), (89.896_128_423_040_6, 44.646_086_413_948_31)),
        // The poles have one longitude.
        ((90.0, 45.0), (90.0, 0.0)),
        ((-90.0, -45.0), (-90.0, 0.0)),
        // The antimeridian is not crossed.
        ((0.0, 180.0), (0.0, 179.999_100_678_987_36)),
        ((0.0, -180.0), (0.0, -179.999_100_678_987_36)),
        (
            (60.0, 179.999),
            (60.002_697_963_037_9, 179.986_800_862_561_24),
        ),
        // A city.
        (
            (40.712_776, -74.005_974),
            (40.712_262_242_007_284, -74.010_597_171_808_58),
        ),
    ] {
        assert_eq!(snap(from.0, from.1), to, "{from:?}");
    }
}

proptest! {
    #[test]
    fn a_snap_stays_on_the_map_within_half_a_pitch_and_is_final(
        lat in -90.0..=90.0f64,
        lon in -180.0..=180.0f64,
    ) {
        let (to_lat, to_lon) = snap(lat, lon);
        prop_assert!((-90.0..=90.0).contains(&to_lat) && (-180.0..=180.0).contains(&to_lon));
        prop_assert_eq!(snap(to_lat, to_lon), (to_lat, to_lon));

        let half = PITCH_M / 2.0 + 1e-6;
        prop_assert!((to_lat - lat).abs() * DEGREE_M <= half);
        let step = PITCH_M / (DEGREE_M * libm::cos(to_lat.to_radians()));
        if to_lat.abs() < 89.0 && lon.abs() + step < 180.0 {
            let metres = DEGREE_M * libm::cos(to_lat.to_radians());
            prop_assert!((to_lon - lon).abs() * metres <= half);
        }
    }
}
