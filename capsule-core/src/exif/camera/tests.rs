use exif::experimental::Writer;
use exif::{Exif, Field, In, Rational, Reader, SRational};

use super::*;

/// The record a camera writes, read back through the same parser a file goes through.
fn record(fields: Vec<(Tag, Value)>) -> Exif {
    let fields: Vec<Field> = fields
        .into_iter()
        .map(|(tag, value)| Field {
            tag,
            ifd_num: In::PRIMARY,
            value,
        })
        .collect();
    let mut writer = Writer::new();
    for field in &fields {
        writer.push_field(field);
    }
    let mut bytes = std::io::Cursor::new(Vec::new());
    writer.write(&mut bytes, false).unwrap();
    Reader::new().read_raw(bytes.into_inner()).unwrap()
}

fn ascii(text: &str) -> Value {
    Value::Ascii(vec![text.as_bytes().to_vec()])
}

fn ratio(num: u32, denom: u32) -> Value {
    Value::Rational(vec![Rational { num, denom }])
}

#[test]
fn the_body_the_lens_and_the_exposure_are_read_as_stored() {
    let exif = record(vec![
        (Tag::Make, ascii("Canon")),
        (Tag::Model, ascii("Canon EOS \"R5\"  ")),
        (Tag::BodySerialNumber, ascii("0123")),
        (Tag::LensMake, ascii("Canon")),
        (Tag::LensModel, ascii("RF50mm F1.2 L USM")),
        (Tag::FocalLength, ratio(500, 10)),
        (Tag::FocalLengthIn35mmFilm, Value::Short(vec![50])),
        (Tag::FNumber, ratio(12, 10)),
        (Tag::ExposureTime, ratio(10, 2500)),
        (Tag::PhotographicSensitivity, Value::Short(vec![400])),
        (
            Tag::ExposureBiasValue,
            Value::SRational(vec![SRational { num: -1, denom: 3 }]),
        ),
        (Tag::Flash, Value::Short(vec![0x19])),
    ]);
    let camera = camera_id(&exif).unwrap();
    assert_eq!(camera.model, "Canon EOS \"R5\"");
    assert_eq!(camera.serial, "0123");
    let expected = CaptureSettings {
        camera_make: Some("Canon".into()),
        lens_make: Some("Canon".into()),
        lens_model: Some("RF50mm F1.2 L USM".into()),
        focal_length: Some([500, 10]),
        focal_length_35mm: Some(50),
        f_number: Some([12, 10]),
        exposure_time: Some([10, 2500]),
        iso: Some(400),
        exposure_bias: Some([-1, 3]),
        flash_fired: Some(true),
        unknown: Default::default(),
    };
    assert_eq!(capture_settings(&exif), Some(expected));
    assert!(!is_screenshot(&exif));
}

#[test]
fn a_value_the_original_does_not_know_is_absent() {
    let exif = record(vec![
        (Tag::Model, ascii("  ")),
        (Tag::BodySerialNumber, ascii("0123")),
        (Tag::FocalLength, ratio(0, 0)),
        (Tag::FocalLengthIn35mmFilm, Value::Short(vec![0])),
        (Tag::ExposureTime, ratio(1, 0)),
    ]);
    assert_eq!(
        camera_id(&exif),
        None,
        "a serial number names no body alone"
    );
    assert_eq!(capture_settings(&exif), None);
}

#[test]
fn only_the_comment_a_phone_writes_marks_a_screenshot() {
    let comment = |text: &str| {
        let raw = [b"ASCII\0\0\0", text.as_bytes()].concat();
        is_screenshot(&record(vec![(Tag::UserComment, Value::Undefined(raw, 0))]))
    };
    assert!(comment("Screenshot"));
    assert!(comment("Screenshot\0"));
    assert!(!comment("Screenshot of the lake"));
    assert!(!comment(""));
}
