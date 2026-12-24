use super::super::tests::sidecar;
use super::*;
use crate::metadata::crdt::Stamp;
use crate::sidecar::sidecar_v1::GpsSource;

fn gps(lat: f64, lon: f64, datum: GpsDatum) -> Gps {
    Gps {
        lat,
        lon,
        source: GpsSource::Exif,
        datum,
        unknown: Default::default(),
    }
}

fn at(lat: f64, lon: f64, datum: GpsDatum) -> SidecarV1 {
    SidecarV1 {
        gps: Some(gps(lat, lon, datum)),
        ..sidecar()
    }
}

fn near(lat: f64, lon: f64, radius_m: f64) -> GpsTerm {
    GpsTerm::Near(GeoDisc::new(lat, lon, radius_m).unwrap())
}

fn within(south: f64, west: f64, north: f64, east: f64) -> GpsTerm {
    GpsTerm::Within(GeoBox::new(south, west, north, east).unwrap())
}

#[test]
fn an_asset_with_no_location_matches_only_exists_false() {
    let none = sidecar();
    assert!(GpsTerm::Exists(false).matches(&none));
    for term in [
        GpsTerm::Exists(true),
        GpsTerm::DatumEq(GpsDatum::Wgs84),
        GpsTerm::DatumIn(vec![GpsDatum::Wgs84, GpsDatum::Gcj02]),
        within(-90.0, -180.0, 90.0, 180.0),
        near(0.0, 0.0, 20_000_000.0),
    ] {
        assert!(!term.matches(&none), "{term:?}");
    }
}

#[test]
fn the_users_edit_is_read_over_the_imported_fix() {
    let mut s = at(48.85, 2.35, GpsDatum::Wgs84);
    let device = s.device_id;
    let paris = near(48.85, 2.35, 1_000.0);
    assert!(paris.matches(&s));

    let moved = gps(-33.86, 151.21, GpsDatum::Wgs84);
    s.gps_user
        .set(Some(moved), Stamp::new(2, "2026-06-01T00:00:00Z", device));
    assert!(!paris.matches(&s));
    assert!(near(-33.86, 151.21, 1_000.0).matches(&s));

    s.gps_user
        .set(None, Stamp::new(3, "2026-06-02T00:00:00Z", device));
    assert!(
        GpsTerm::Exists(false).matches(&s),
        "a cleared location is none"
    );
    assert!(!paris.matches(&s));
}

#[test]
fn datum_terms_read_the_stored_datum() {
    let (world, china) = (
        at(39.9, 116.4, GpsDatum::Wgs84),
        at(39.9, 116.4, GpsDatum::Gcj02),
    );
    assert!(GpsTerm::DatumEq(GpsDatum::Gcj02).matches(&china));
    assert!(!GpsTerm::DatumEq(GpsDatum::Gcj02).matches(&world));
    assert!(GpsTerm::DatumIn(vec![GpsDatum::Wgs84, GpsDatum::Gcj02]).matches(&china));
    assert!(!GpsTerm::DatumIn(vec![]).matches(&world));
}

/// The same numbers in two datums are places about 560 m apart: spatial terms must normalize.
#[test]
fn spatial_terms_normalize_gcj02() {
    let china = at(39.916_404, 116.410_244, GpsDatum::Gcj02);
    let world = at(39.916_404, 116.410_244, GpsDatum::Wgs84);
    let truth = near(39.915, 116.404, 10.0);
    assert!(truth.matches(&china));
    assert!(!truth.matches(&world));
    let around_truth = within(39.914, 116.403, 39.916, 116.405);
    assert!(around_truth.matches(&china));
    assert!(!around_truth.matches(&world));
}

#[test]
fn near_is_geodesic_and_crosses_the_antimeridian_and_the_pole() {
    // A quarter meridian of WGS-84 is 10,001,965.729 m; on a sphere it is 10,007,543 m or more.
    let pole = at(90.0, 0.0, GpsDatum::Wgs84);
    assert!(near(0.0, 0.0, 10_001_966.0).matches(&pole));
    assert!(!near(0.0, 0.0, 10_001_965.0).matches(&pole));

    assert!(near(0.0, 179.999, 300.0).matches(&at(0.0, -179.999, GpsDatum::Wgs84)));
    assert!(near(89.999, 0.0, 300.0).matches(&at(89.999, 180.0, GpsDatum::Wgs84)));
    assert!(within(-1.0, 179.0, 1.0, -179.0).matches(&at(0.0, 180.0, GpsDatum::Wgs84)));
    assert!(!within(-1.0, 179.0, 1.0, -179.0).matches(&at(0.0, 0.0, GpsDatum::Wgs84)));
}

#[test]
fn an_unplaceable_fix_exists_but_is_nowhere() {
    let bad = at(f64::NAN, 400.0, GpsDatum::Wgs84);
    assert!(GpsTerm::Exists(true).matches(&bad));
    assert!(!within(-90.0, -180.0, 90.0, 180.0).matches(&bad));
    assert!(!near(0.0, 0.0, 20_000_000.0).matches(&bad));
}
