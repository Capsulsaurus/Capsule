use super::*;
use crate::domain::CaptureTzSource;
use crate::metadata::crdt::Stamp;
use crate::sidecar::gps_capture::{Altitude, GpsCapture};
use crate::sidecar::sidecar_v1::tests::minimal;
use crate::sidecar::{CaptureSettings, CaptureSource, CaptureTz, VideoInfo};

fn facts() -> CatalogFacts {
    CatalogFacts {
        album_id: Uuid::from_u128(0xA1),
        album_name: Some("Camera Roll".into()),
        other_albums: vec!["Trip".into(), "Family".into()],
        place: None,
        original_here: false,
        in_trash: false,
        signed_records: 1,
    }
}

fn stamp() -> Stamp {
    Stamp {
        ts: "2026-06-01T00:00:00Z".into(),
        by: Uuid::from_u128(0xD1),
        depth: 1,
    }
}

fn fix(lat: f64, source: GpsSource) -> Gps {
    Gps {
        lat,
        lon: 20.0,
        source,
        datum: GpsDatum::Wgs84,
        unknown: Default::default(),
    }
}

fn fields(info: &AssetInfo) -> Vec<InfoField> {
    info.sections
        .iter()
        .flat_map(|section| section.rows.iter().map(|row| row.field))
        .collect()
}

fn content(info: &AssetInfo, field: InfoField) -> InfoContent {
    info.row(field)
        .expect("every asset has every row")
        .content
        .clone()
}

/// **The same page for every asset** (clients I2, I3): an asset with everything and one with
/// nothing have the same sections and rows, in the same order, and each field once.
#[test]
fn every_asset_has_every_row_in_one_order() {
    let bare = AssetInfo::project(&minimal(), &facts());
    assert_eq!(
        bare.sections.iter().map(|s| s.id).collect::<Vec<_>>(),
        [
            InfoSectionId::Caption,
            InfoSectionId::Capture,
            InfoSectionId::Camera,
            InfoSectionId::Location,
            InfoSectionId::Organization,
            InfoSectionId::Library,
        ]
    );
    let mut full = minimal();
    full.gps = Some(fix(10.0, GpsSource::Exif));
    full.gps_user
        .set(Some(fix(11.0, GpsSource::Manual)), stamp());
    full.caption.set("Beach".into(), stamp());
    full.capture_settings = Some(CaptureSettings {
        iso: Some(400),
        ..CaptureSettings::default()
    });
    assert_eq!(fields(&bare), fields(&AssetInfo::project(&full, &facts())));
    let mut once = std::collections::HashSet::new();
    assert!(fields(&bare).into_iter().all(|field| once.insert(field)));
}

/// What the user may set reads *not set*; what the file never said reads *not recorded*.
#[test]
fn an_empty_row_says_whose_silence_it_is() {
    let mut sidecar = minimal();
    sidecar.gps = None;
    // Cleared again: as good as never written.
    sidecar.caption.set(String::new(), stamp());
    let info = AssetInfo::project(&sidecar, &facts());
    for field in [InfoField::Caption, InfoField::Labels, InfoField::Rating] {
        assert_eq!(content(&info, field), InfoContent::NotSet, "{field:?}");
    }
    for field in [
        InfoField::LensModel,
        InfoField::ExposureTime,
        InfoField::Coordinates,
        InfoField::Altitude,
        InfoField::FileName,
        InfoField::CaptureSource,
        InfoField::CaptureOffset,
        InfoField::VideoCodec,
        InfoField::FrameRate,
        InfoField::Duration,
    ] {
        assert_eq!(content(&info, field), InfoContent::NotRecorded, "{field:?}");
    }
    // Known, though it is nothing: these always have an answer.
    assert_eq!(
        content(&info, InfoField::OriginalHere),
        InfoContent::Known(InfoValue::Flag { flag: false })
    );
}

/// A correction stands beside what it corrects, and what the camera said of its own fix never
/// describes the user's pin.
#[test]
fn a_correction_is_shown_beside_the_original() {
    let mut sidecar = minimal();
    let imported = sidecar.capture_timestamp.clone();
    sidecar
        .capture_timestamp_user
        .set("2019-03-04T05:06:07".into(), stamp());
    sidecar.gps = Some(fix(10.0, GpsSource::Exif));
    sidecar.gps_capture = Some(GpsCapture {
        alt: Some(Altitude {
            m: -12.5,
            reference: HeightReference::Msl,
            unknown: Default::default(),
        }),
        ..GpsCapture::default()
    });
    let depth = InfoContent::Known(InfoValue::Metres {
        metres: -12.5,
        reference: "sea-level",
    });
    let info = AssetInfo::project(&sidecar, &facts());
    assert_eq!(content(&info, InfoField::Altitude), depth);
    let taken = info.row(InfoField::CapturedAt).unwrap();
    assert_eq!(
        taken.content,
        InfoContent::Known(InfoValue::CaptureTime {
            time: "2019-03-04T05:06:07".into(),
            floating: true
        })
    );
    assert_eq!(
        taken.imported,
        Some(InfoContent::Known(InfoValue::CaptureTime {
            time: imported,
            floating: false
        }))
    );

    // The user says it has no location.
    sidecar.gps_user.set(None, stamp());
    let info = AssetInfo::project(&sidecar, &facts());
    let pin = info.row(InfoField::Coordinates).unwrap();
    assert_eq!(pin.content, InfoContent::NotSet);
    assert!(matches!(
        pin.imported,
        Some(InfoContent::Known(InfoValue::Coordinates { lat, .. })) if (lat - 10.0).abs() < 1e-9
    ));
    let altitude = info.row(InfoField::Altitude).unwrap();
    assert_eq!(altitude.content, InfoContent::NotRecorded);
    assert_eq!(altitude.imported, Some(depth));
}

/// A video says what it is without its original.
#[test]
fn a_video_gives_its_codec_frame_rate_and_duration() {
    let mut sidecar = minimal();
    sidecar.video = Some(VideoInfo {
        codec: Some("hvc1".into()),
        frame_rate: Some([30_000, 1001]),
        duration_ms: Some(7_590),
        unknown: Default::default(),
    });
    let info = AssetInfo::project(&sidecar, &facts());
    let rational = |numerator, denominator| {
        InfoContent::Known(InfoValue::Rational {
            numerator,
            denominator,
        })
    };
    assert_eq!(
        content(&info, InfoField::VideoCodec),
        InfoContent::Known(text("hvc1"))
    );
    assert_eq!(content(&info, InfoField::FrameRate), rational(30_000, 1001));
    assert_eq!(content(&info, InfoField::Duration), rational(7_590, 1000));

    // Another client's, which no reader could divide by.
    sidecar.video.as_mut().unwrap().frame_rate = Some([30, 0]);
    let info = AssetInfo::project(&sidecar, &facts());
    assert_eq!(
        content(&info, InfoField::FrameRate),
        InfoContent::NotRecorded
    );
}

/// Values cross as types and not as sentences, and one no client could divide by is no value.
#[test]
fn values_are_typed() {
    let mut sidecar = minimal();
    sidecar.capture_tz = Some(CaptureTz {
        source: CaptureTzSource::OffsetExif,
        zone: None,
        zone_db: None,
        unknown: Default::default(),
    });
    sidecar.capture_source = Some(CaptureSource::Filesystem);
    sidecar.capture_settings = Some(CaptureSettings {
        exposure_time: Some([1, 250]),
        f_number: Some([28, 0]),
        exposure_bias: Some([-1, 3]),
        ..CaptureSettings::default()
    });
    let info = AssetInfo::project(&sidecar, &facts());
    assert_eq!(
        content(&info, InfoField::CaptureSource),
        InfoContent::Known(InfoValue::Choice {
            choice: "filesystem"
        })
    );
    assert_eq!(
        content(&info, InfoField::ExposureTime),
        InfoContent::Known(InfoValue::Rational {
            numerator: 1,
            denominator: 250
        })
    );
    assert_eq!(
        content(&info, InfoField::Aperture),
        InfoContent::NotRecorded
    );
    let json = serde_json::to_value(info.row(InfoField::ExposureBias).unwrap()).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "field": "exposure-bias",
            "state": "known",
            "value": {"type": "rational", "numerator": -1, "denominator": 3},
        })
    );
    let json = serde_json::to_value(info.row(InfoField::Caption).unwrap()).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"field": "caption", "state": "not-set"})
    );
}
