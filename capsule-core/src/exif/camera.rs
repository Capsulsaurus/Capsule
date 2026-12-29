//! The camera body, the lens and the exposure of an EXIF record, and whether it marks a
//! screenshot, in the shapes the sidecar stores them.

use exif::{Tag, Value};

use super::raw::Fields;
use crate::sidecar::{CameraId, CaptureSettings, clean_exif_text};

/// The camera body: the model and the serial number, empty when the record holds none. `None`
/// without a model.
pub(super) fn camera_id(exif: &impl Fields) -> Option<CameraId> {
    Some(CameraId {
        model: text(exif, Tag::Model)?,
        serial: text(exif, Tag::BodySerialNumber).unwrap_or_default(),
        unknown: Default::default(),
    })
}

/// The lens and the exposure. `None` when the record holds none of them.
pub(super) fn capture_settings(exif: &impl Fields) -> Option<CaptureSettings> {
    let settings = CaptureSettings {
        camera_make: text(exif, Tag::Make),
        lens_make: text(exif, Tag::LensMake),
        lens_model: text(exif, Tag::LensModel),
        focal_length: rational(exif, Tag::FocalLength),
        // Zero is the standard's "unknown", not a length.
        focal_length_35mm: number(exif, Tag::FocalLengthIn35mmFilm).filter(|mm| *mm > 0),
        f_number: rational(exif, Tag::FNumber),
        exposure_time: rational(exif, Tag::ExposureTime),
        iso: number(exif, Tag::PhotographicSensitivity),
        exposure_bias: match exif.value(Tag::ExposureBiasValue) {
            Some(Value::SRational(terms)) => terms
                .first()
                .filter(|term| term.denom != 0)
                .map(|term| [term.num, term.denom]),
            _ => None,
        },
        flash_fired: number(exif, Tag::Flash).map(|flash| flash & 1 == 1),
        unknown: Default::default(),
    };
    (settings != CaptureSettings::default()).then_some(settings)
}

/// Whether the record is one a phone writes into a screenshot: its comment is that one word.
pub(super) fn is_screenshot(exif: &impl Fields) -> bool {
    // Eight bytes name the comment's character set.
    matches!(exif.value(Tag::UserComment), Some(Value::Undefined(raw, _))
        if raw.get(8..).and_then(clean_exif_text).as_deref() == Some("Screenshot"))
}

/// The bytes of a string, never its display form, which quotes and escapes them.
pub(super) fn text(exif: &impl Fields, tag: Tag) -> Option<String> {
    match exif.value(tag)? {
        Value::Ascii(parts) => clean_exif_text(parts.first()?),
        _ => None,
    }
}

pub(super) fn number(exif: &impl Fields, tag: Tag) -> Option<u32> {
    exif.value(tag)?.get_uint(0)
}

fn rational(exif: &impl Fields, tag: Tag) -> Option<[u32; 2]> {
    match exif.value(tag)? {
        Value::Rational(terms) => terms
            .first()
            .filter(|term| term.denom != 0)
            .map(|term| [term.num, term.denom]),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
