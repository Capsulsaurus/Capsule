#![allow(clippy::unwrap_used)]

use capsule_core::sidecar::info::{InfoSection, InfoSectionId};

use super::*;

/// The facts that `rows` make, all in one section: only the field of a row matters here.
fn facts(rows: impl IntoIterator<Item = (Field, InfoValue)>, bytes: Option<u64>) -> Facts {
    let rows = rows.into_iter().map(|(field, value)| InfoRow {
        field,
        content: InfoContent::Known(value),
        imported: None,
    });
    let section = InfoSection {
        id: InfoSectionId::Capture,
        rows: rows.collect(),
    };
    Facts {
        info: AssetInfo {
            asset_id: Uuid::nil(),
            sections: vec![section],
        },
        bytes,
    }
}

fn region() -> Region {
    Region {
        size: |bytes| format!("{bytes} B"),
        time: |time| Some(time.strftime("%Y-%m-%d %H:%M").to_string()),
    }
}

fn text(text: &str) -> InfoValue {
    InfoValue::Text {
        text: text.to_owned(),
    }
}

fn ratio(numerator: i64, denominator: i64) -> InfoValue {
    InfoValue::Rational {
        numerator,
        denominator,
    }
}

fn taken(time: &str) -> InfoValue {
    InfoValue::CaptureTime {
        time: time.to_owned(),
        floating: false,
    }
}

/// Every value that is told, whatever its row is called.
fn values(facts: &Facts) -> Vec<String> {
    let groups = describe(&Strings::for_languages(["en"]), region(), facts);
    let rows = groups.into_iter().flat_map(|group| group.rows);
    rows.map(|(_, value)| value).collect()
}

#[test]
fn a_photo_of_a_camera_is_told_as_photographers_write_it() {
    let found = facts(
        [
            (Field::CapturedAt, taken("2026-03-10T10:20:00.5+09:00")),
            (Field::CameraMake, text("FUJIFILM")),
            (Field::CameraModel, text("X-T5")),
            (Field::LensMake, text("Canon")),
            (Field::LensModel, text("Canon EF 50mm")),
            (Field::Aperture, ratio(28, 10)),
            (Field::ExposureTime, ratio(10, 2500)),
            (Field::Iso, InfoValue::Count { count: 400 }),
            (Field::FocalLength, ratio(35, 1)),
            (Field::ExposureBias, ratio(-1, 3)),
            (Field::Flash, InfoValue::Flag { flag: false }),
            (
                Field::Dimensions,
                InfoValue::Dimensions {
                    width: 6000,
                    height: 4000,
                },
            ),
        ],
        Some(12),
    );
    let expected = [
        "2026-03-10 10:20 (UTC+09:00)",
        "FUJIFILM X-T5",
        "Canon EF 50mm",
        "f/2.8",
        "1/250 s",
        "400",
        "35 mm",
        "-0.33 EV",
        "Did not fire",
        "6000 × 4000",
        "12 B",
    ];
    assert_eq!(values(&found), expected);
}

#[test]
fn a_video_is_told_with_how_long_it_is() {
    let found = facts(
        [
            (Field::Duration, ratio(3_725_900, 1000)),
            (Field::FrameRate, ratio(30_000, 1001)),
        ],
        None,
    );
    assert_eq!(values(&found), ["1:02:05", "29.97 fps"]);
    let short = facts([(Field::Duration, ratio(65_000, 1000))], None);
    assert_eq!(values(&short), ["1:05"]);
}

#[test]
fn a_long_exposure_and_one_of_no_time_are_numbers_of_seconds() {
    for (time, said) in [((5, 2), "2.5 s"), ((1, 1), "1 s"), ((0, 1), "0 s")] {
        let found = facts([(Field::ExposureTime, ratio(time.0, time.1))], None);
        assert_eq!(values(&found), [said]);
    }
}

/// Every source has its words, and those that only stand in for a date say so.
#[test]
fn where_a_date_is_from_is_told_until_the_user_gives_another() {
    use capsule_core::sidecar::CaptureSource as Source;
    let strings = Strings::for_languages(["en"]);
    for source in [
        Source::Embedded,
        Source::Exporter,
        Source::Container,
        Source::Filesystem,
        Source::ImportClock,
    ] {
        let choice = InfoValue::Choice {
            choice: source.as_str(),
        };
        let mut found = facts(
            [
                (Field::CapturedAt, taken("2024-02-03T04:05:06")),
                (Field::CaptureSource, choice),
            ],
            None,
        );
        let said = values(&found);
        let key = format!("app.viewer.info.date_from.{}", source.as_str());
        assert_eq!(said, ["2024-02-03 04:05".to_owned(), strings.get(&key)]);
        let is_unknown = said[1].to_lowercase().contains("unknown");
        assert_eq!(is_unknown, source.is_stand_in());

        found.info.sections[0].rows[0].imported = Some(InfoContent::NotRecorded);
        assert_eq!(values(&found).len(), 1, "the user gave the date");
    }
}

#[test]
fn a_photo_of_which_nothing_is_known_has_its_groups_without_rows() {
    let groups = describe(&Strings::for_languages(["en"]), region(), &facts([], None));
    assert_eq!(groups.len(), 5);
    assert!(groups.iter().all(|group| group.rows.is_empty()));
}

#[test]
fn a_time_is_read_with_and_without_a_zone() {
    let of = |time| clock(time).map(|(_, offset)| offset);
    assert_eq!(of("2026-03-10T10:20:00"), Some(None));
    assert_eq!(of("2026-03-10T10:20:00Z"), Some(Some(String::new())));
    let named = of("2026-03-10T10:20:00.123-05:00[America/New_York]");
    assert_eq!(named, Some(Some("-05:00".to_owned())));
    assert_eq!(of("yesterday"), None);
}
