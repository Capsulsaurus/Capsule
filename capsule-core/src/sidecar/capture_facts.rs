//! What the original says about itself beyond its pixels, place and time: the name it came with,
//! the kind of capture it is, and the lens and exposure (SSoT: [Metadata — Capture Settings]).
//!
//! All of it is as imported and has no user register.
//!
//! [Metadata — Capture Settings]: https://docs/design/metadata/#capture-settings

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::cbor::{Unknown, closed_value, open_record};
use crate::domain::CaptureTzSource;

/// The longest stored EXIF string, in bytes (K4).
pub const MAX_EXIF_TEXT_BYTES: usize = 128;

/// The longest caption a write stores, in bytes (L7).
pub const MAX_CAPTION_BYTES: usize = 4096;

/// The longest stored file name, in bytes (N3).
pub const MAX_FILE_NAME_BYTES: usize = 255;

/// The kind of capture, where it is not an ordinary one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum MediaSubtype {
    /// A screenshot.
    Screenshot,
    /// A screen recording.
    ScreenRecording,
}

closed_value!(CaptureTzSource, MediaSubtype);

/// The lens and the exposure, from the original's EXIF. Every rational is kept as stored
/// (K3) and every string cleaned and bounded (K4).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CaptureSettings {
    /// EXIF `Make`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<String>,
    /// EXIF `LensMake`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lens_make: Option<String>,
    /// EXIF `LensModel`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lens_model: Option<String>,
    /// EXIF `FocalLength`: millimetres, the rational as stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focal_length: Option<[u32; 2]>,
    /// EXIF `FocalLengthIn35mmFilm`. Absent when the original says it does not know.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focal_length_35mm: Option<u32>,
    /// EXIF `FNumber`: the rational as stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub f_number: Option<[u32; 2]>,
    /// EXIF `ExposureTime`: seconds, the rational as stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposure_time: Option<[u32; 2]>,
    /// EXIF `PhotographicSensitivity`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iso: Option<u32>,
    /// EXIF `ExposureBiasValue`: EV, the signed rational as stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposure_bias: Option<[i32; 2]>,
    /// EXIF `Flash`, bit 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flash_fired: Option<bool>,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(CaptureSettings {
    optional camera_make,
    optional lens_make,
    optional lens_model,
    optional focal_length,
    optional focal_length_35mm,
    optional f_number,
    optional exposure_time,
    optional iso,
    optional exposure_bias,
    optional flash_fired,
});

/// How the capture time got its offset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CaptureTz {
    /// Where the offset came from.
    pub source: CaptureTzSource,
    /// The IANA name of the time zone at the original's fix, when it was looked up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    /// The version of the zone boundaries `zone` was looked up in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zone_db: Option<String>,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(CaptureTz { required source, optional zone, optional zone_db, });

impl CaptureTz {
    /// An offset from `source`, with no zone looked up.
    #[must_use]
    pub fn new(source: CaptureTzSource) -> Self {
        Self {
            source,
            zone: None,
            zone_db: None,
            unknown: Unknown::default(),
        }
    }
}

/// The first `max` bytes of `text`, cut back to a character boundary.
fn cut(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

/// An EXIF string as the sidecar keeps it (K4): up to its first NUL, NFC, without control
/// characters, trimmed, and at most [`MAX_EXIF_TEXT_BYTES`]. `None` when nothing is left.
#[must_use]
pub fn clean_exif_text(raw: &[u8]) -> Option<String> {
    let raw = raw.split(|byte| *byte == 0).next().unwrap_or_default();
    let text: String = String::from_utf8_lossy(raw)
        .nfc()
        .filter(|c| !c.is_control())
        .collect();
    let text = cut(text.trim(), MAX_EXIF_TEXT_BYTES).trim_end();
    (!text.is_empty()).then(|| text.to_owned())
}

/// A base name as the sidecar keeps it (N3): NFC, without control characters or separators, and
/// at most [`MAX_FILE_NAME_BYTES`] with its extension kept. `None` when nothing is left that
/// names a file.
#[must_use]
pub fn clean_file_name(raw: &str) -> Option<String> {
    let name: String = raw
        .nfc()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\'))
        .collect();
    let name = name.trim();
    if matches!(name, "" | "." | "..") {
        return None;
    }
    if name.len() <= MAX_FILE_NAME_BYTES {
        return Some(name.to_owned());
    }
    let extension = name
        .rfind('.')
        .map(|dot| &name[dot..])
        .filter(|extension| extension.len() < MAX_FILE_NAME_BYTES)
        .unwrap_or_default();
    let stem = cut(name, MAX_FILE_NAME_BYTES - extension.len());
    Some(format!("{stem}{extension}"))
}

#[cfg(test)]
mod tests;
