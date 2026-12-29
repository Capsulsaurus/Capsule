use capsule_core::sidecar::info::InfoSection;
use uuid::Uuid;

use super::*;

fn page(rows: Vec<InfoRow>) -> AssetInfo {
    AssetInfo {
        asset_id: Uuid::nil(),
        sections: vec![InfoSection {
            id: InfoSectionId::Location,
            rows,
        }],
    }
}

fn row(field: InfoField, value: InfoValue) -> InfoRow {
    InfoRow {
        field,
        content: InfoContent::Known(value),
        imported: None,
    }
}

fn text(field: InfoField, value: InfoValue, region: &str) -> String {
    rows(&page(vec![row(field, value)]), region).remove(0).1
}

fn metres(metres: f64, reference: &'static str) -> InfoValue {
    InfoValue::Metres { metres, reference }
}

/// i18n L4: the region decides the unit, and its number is rounded for reading.
#[test]
fn a_length_is_in_the_regions_units() {
    let altitude = |region| text(InfoField::Altitude, metres(-12.5, "sea-level"), region);
    assert_eq!(altitude("en_US.UTF-8"), "-41 ft (MSL)");
    assert_eq!(altitude("en_CA.UTF-8"), "-13 m (MSL)");
    assert_eq!(
        text(InfoField::Accuracy, metres(4.8, "bound"), "C"),
        "±4.8 m (bound)"
    );
}

#[test]
fn the_region_is_the_terminals() {
    let set = |pairs: &'static [(&str, &str)]| {
        region_from(|name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        })
    };
    assert_eq!(set(&[("LANG", "en_US.UTF-8")]), "en_US.UTF-8");
    assert_eq!(
        set(&[("LANG", "en_US.UTF-8"), ("LC_MEASUREMENT", "en_GB.UTF-8")]),
        "en_GB.UTF-8",
        "language and region are two settings"
    );
    assert_eq!(set(&[("LC_ALL", ""), ("LANG", "fr_FR")]), "fr_FR");
    assert_eq!(set(&[]), "");
}

#[test]
fn an_empty_row_and_a_corrected_one_are_spelled_out() {
    let empty = |field, content| InfoRow {
        field,
        content,
        imported: None,
    };
    let printed = render(
        &page(vec![
            empty(InfoField::Caption, InfoContent::NotSet),
            empty(InfoField::LensModel, InfoContent::NotRecorded),
            InfoRow {
                field: InfoField::CapturedAt,
                content: InfoContent::Known(InfoValue::CaptureTime {
                    time: "2019-03-04T05:06:07".into(),
                    floating: true,
                }),
                imported: Some(InfoContent::Known(InfoValue::CaptureTime {
                    time: "2001-09-09T01:46:40Z".into(),
                    floating: false,
                })),
            },
        ]),
        "",
    );
    assert!(
        printed.contains(
            "  Caption:         (not set)\n  \
             Lens:            (not recorded)\n  \
             Captured:        2019-03-04T05:06:07 (local time, offset unknown)\n  \
             Orig. capture:   2001-09-09T01:46:40Z\n"
        ),
        "{printed}"
    );
    assert!(printed.contains("Location"), "{printed}");
}

#[test]
fn each_value_reads_with_its_unit() {
    let ratio = |numerator, denominator| InfoValue::Rational {
        numerator,
        denominator,
    };
    for (field, value, expected) in [
        (InfoField::ExposureTime, ratio(10, 2500), "1/250 s"),
        (InfoField::ExposureTime, ratio(5, 2), "2.5 s"),
        (InfoField::Aperture, ratio(14, 10), "f/1.4"),
        (InfoField::FrameRate, ratio(30_000, 1001), "29.97 fps"),
        (InfoField::FrameRate, ratio(25, 1), "25 fps"),
        (InfoField::Duration, ratio(7_590, 1000), "0:07.5"),
        (InfoField::Duration, ratio(60_000, 1000), "1:00"),
        (InfoField::Duration, ratio(3_723_999, 1000), "1:02:03"),
        (InfoField::FocalLength, ratio(500, 10), "50.0 mm"),
        (InfoField::ExposureBias, ratio(-1, 3), "-0.3 EV"),
        (InfoField::Rating, InfoValue::Count { count: 5 }, "5/5"),
        (
            InfoField::DatumUncertain,
            InfoValue::Flag { flag: true },
            "possibly GCJ-02 (pin approximate)",
        ),
        (
            InfoField::Coordinates,
            InfoValue::Coordinates {
                lat: 39.9,
                lon: 116.4,
                datum: GpsDatum::Gcj02,
                source: "manual",
            },
            "39.900000, 116.400000 (GCJ-02, manual)",
        ),
    ] {
        assert_eq!(text(field, value, ""), expected);
    }
}
