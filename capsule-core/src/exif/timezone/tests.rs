use jiff::civil;

use super::*;
use crate::domain::GpsDatum;
use crate::exif::ExifLocation;

fn taken(at: &str) -> ExifExtract {
    ExifExtract {
        date_time_original: Some(at.parse::<civil::DateTime>().unwrap()),
        ..ExifExtract::default()
    }
}

fn beside_offset(at: &str, offset: &str) -> ExifExtract {
    ExifExtract {
        offset_time_original: Some(offset.into()),
        ..taken(at)
    }
}

fn beside_fix(at: &str, lat: f64, lon: f64) -> ExifExtract {
    ExifExtract {
        gps: Some(ExifLocation {
            lat,
            lon,
            datum: GpsDatum::Wgs84,
            capture: None,
        }),
        ..taken(at)
    }
}

fn resolved(extract: &ExifExtract) -> (String, CaptureTz) {
    let ResolvedCapture { time, tz } = resolve_timezone(extract).unwrap();
    (time.to_string(), tz.unwrap())
}

const NEW_YORK: (f64, f64) = (40.7128, -74.0060);

#[test]
fn the_offset_the_camera_wrote_makes_an_instant_and_is_kept() {
    let (time, tz) = resolved(&beside_offset("2024-07-15T10:30:00", "+09:00"));
    assert_eq!(time, "2024-07-15T10:30:00+09:00");
    assert_eq!(tz, CaptureTz::new(CaptureTzSource::OffsetExif));

    // It wins over what the fix would say.
    let extract = ExifExtract {
        offset_time_original: Some("-05:30".into()),
        ..beside_fix("2024-07-15T10:30:00", NEW_YORK.0, NEW_YORK.1)
    };
    assert_eq!(resolved(&extract).0, "2024-07-15T10:30:00-05:30");
}

#[test]
fn the_zone_at_the_fix_gives_the_offset_it_had_that_day() {
    let at = |time| resolved(&beside_fix(time, NEW_YORK.0, NEW_YORK.1));
    let (summer, tz) = at("2024-07-15T10:30:00");
    assert_eq!(summer, "2024-07-15T10:30:00-04:00");
    assert_eq!(tz.source, CaptureTzSource::GpsLookup);
    assert_eq!(tz.zone.as_deref(), Some("America/New_York"));
    assert!(tz.zone_db.is_some_and(|version| !version.is_empty()));
    assert_eq!(at("2024-01-15T10:30:00").0, "2024-01-15T10:30:00-05:00");
}

/// On those two nights a year the zone cannot say which moment the clock meant.
#[test]
fn a_time_the_zone_showed_twice_or_never_stays_floating() {
    for time in ["2024-11-03T01:30:00", "2024-03-10T02:30:00"] {
        let (written, tz) = resolved(&beside_fix(time, NEW_YORK.0, NEW_YORK.1));
        assert_eq!(written, time);
        assert_eq!(tz.source, CaptureTzSource::Floating);
        assert_eq!(tz.zone.as_deref(), Some("America/New_York"));
    }
}

#[test]
fn a_time_with_neither_stays_what_the_clock_showed() {
    let floating = CaptureTz::new(CaptureTzSource::Floating);
    for extract in [
        taken("2024-07-15T10:30:00"),
        beside_offset("2024-07-15T10:30:00", "   :  "),
        beside_offset("2024-07-15T10:30:00", ""),
        beside_offset("2024-07-15T10:30:00", "+09"),
        beside_offset("2024-07-15T10:30:00", "+99:99"),
    ] {
        let expected = ("2024-07-15T10:30:00".to_owned(), floating.clone());
        assert_eq!(resolved(&extract), expected, "{extract:?}");
    }
}

#[test]
fn an_original_without_a_time_resolves_to_none() {
    assert_eq!(resolve_timezone(&ExifExtract::default()), None);
}
