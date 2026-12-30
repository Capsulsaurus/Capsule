//! What the original says about itself beyond its pixels, place and time: the name it came with,
//! the dates its file had, the kind of capture it is, and the lens and exposure (SSoT:
//! [Metadata — Source Times] and [Metadata — Capture Settings]).
//!
//! All of it is as imported and has no user register.
//!
//! [Metadata — Source Times]: https://docs/design/metadata/#source-times
//! [Metadata — Capture Settings]: https://docs/design/metadata/#capture-settings

use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::cbor::{Unknown, closed_value, open_record};
use crate::domain::{CaptureTime, CaptureTzSource};

/// The longest stored EXIF string, in bytes (K4).
pub const MAX_EXIF_TEXT_BYTES: usize = 128;

/// The longest stored codec identifier, in bytes (I4).
pub const MAX_CODEC_BYTES: usize = 32;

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

/// What an imported capture time was taken from (A11).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CaptureSource {
    /// The original's own metadata, or that of the photo it is an edit of.
    Embedded,
    /// The record of the service or program it was exported from.
    Exporter,
    /// The time the container of a video states for the whole file, in UTC or on a clock nobody
    /// names. A program that wrote the file anew can have set it to when it did.
    Container,
    /// The date of the file, because nothing says when the photo was taken.
    Filesystem,
    /// The clock at the import, because the file had no date that can be true.
    ImportClock,
}

impl CaptureSource {
    /// Its name on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Embedded => "embedded",
            Self::Exporter => "exporter",
            Self::Container => "container",
            Self::Filesystem => "filesystem",
            Self::ImportClock => "import_clock",
        }
    }

    /// Whether the time says nothing of when the photo was taken, and only stands in for that.
    #[must_use]
    pub const fn is_stand_in(self) -> bool {
        matches!(self, Self::Filesystem | Self::ImportClock)
    }
}

closed_value!(CaptureSource, CaptureTzSource, MediaSubtype);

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

/// What a video's container says about its main video track (I1–I4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct VideoInfo {
    /// The container's codec identifier: an ISO BMFF sample entry (`hvc1`), a Matroska CodecID
    /// (`V_VP9`) or an AVI FourCC (`MJPG`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    /// Frames per second, as a numerator and a denominator (30000/1001).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_rate: Option<[u32; 2]>,
    /// The presentation duration in milliseconds, rounded down.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(VideoInfo { optional codec, optional frame_rate, optional duration_ms, });

impl VideoInfo {
    /// What is kept of the facts a container states (I3, I4). `None` when nothing is.
    #[must_use]
    pub fn new(
        codec: Option<&[u8]>,
        frame_rate: Option<[u32; 2]>,
        duration: Option<Duration>,
    ) -> Option<Self> {
        let info = Self {
            codec: codec.and_then(clean_codec),
            frame_rate: frame_rate.filter(|rate| !rate.contains(&0)),
            duration_ms: duration
                .filter(|time| !time.is_zero())
                .and_then(|time| u64::try_from(time.as_millis()).ok()),
            unknown: Unknown::default(),
        };
        (info != Self::default()).then_some(info)
    }
}

/// A codec identifier as the sidecar keeps it (I4). `None` when nothing is left.
fn clean_codec(raw: &[u8]) -> Option<String> {
    let codec: String = String::from_utf8_lossy(raw)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let codec = cut(&codec, MAX_CODEC_BYTES);
    (!codec.is_empty()).then(|| codec.to_owned())
}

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

/// The dates the source file had, as its file system or its archive gave them. They say when a
/// file was written, not when a photo was taken (M2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SourceTimes {
    /// When the file was last modified, at the precision read. Without an offset when an archive
    /// gave none (M4).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(extend("x-type" = "RFC3339")))]
    pub modified: Option<String>,
    /// When the file was created where it was imported from, which for a copy is when it was
    /// copied. Absent where the platform does not tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(extend("x-type" = "RFC3339")))]
    pub created: Option<String>,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(SourceTimes { optional modified, optional created, });

impl SourceTimes {
    /// What is kept of the times a source gave an import that runs at `now`: those that can be
    /// true (M3). `None` when neither can.
    #[must_use]
    pub fn new(
        modified: Option<CaptureTime>,
        created: Option<CaptureTime>,
        now: Timestamp,
    ) -> Option<Self> {
        let kept = |time: Option<CaptureTime>| {
            time.filter(|time| is_possible(time, now))
                .map(|time| time.to_string())
        };
        let times = Self {
            modified: kept(modified),
            created: kept(created),
            unknown: Unknown::default(),
        };
        (times != Self::default()).then_some(times)
    }

    /// The date of the file, for a photo nothing else dates (M2): the earlier of the two, to the
    /// second. The photo is as old as the file at least, and a copy or an edit only moves one of
    /// them forward.
    #[must_use]
    pub fn earliest(&self) -> Option<CaptureTime> {
        let read = |time: &Option<String>| time.as_ref()?.parse::<CaptureTime>().ok();
        let times = [read(&self.modified), read(&self.created)];
        let earliest = times.into_iter().flatten().min_by_key(CaptureTime::order)?;
        Some(earliest.whole_second())
    }
}

const DAY_SECS: i64 = 86_400;

/// The start of 1826, the year of the oldest photograph there is. A file given the date of the
/// picture on it has none before that, and the zero of Windows, 1601, is.
const OLDEST_PHOTO_SECS: i64 = -4_544_208_000;

/// Where the clocks of file systems and archives start, which is what they give for a time they do
/// not have: HFS+ in 1904, Unix in 1970, and FAT and ZIP in 1980.
const CLOCK_ZEROS_SECS: [i64; 3] = [-2_082_844_800, 0, 315_532_800];

/// Whether `time` can be when a file was written or a video recorded, for a clock that shows `now`
/// (M3). A day is allowed on every side, because a time zone may be missing or wrong.
pub(crate) fn is_possible(time: &CaptureTime, now: Timestamp) -> bool {
    let at = time.order().as_second();
    at >= OLDEST_PHOTO_SECS
        && at <= now.as_second().saturating_add(DAY_SECS)
        && CLOCK_ZEROS_SECS
            .iter()
            .all(|zero| (at - zero).abs() > DAY_SECS)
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
