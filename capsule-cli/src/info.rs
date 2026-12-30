//! The words of `capsule show` and of the library browser's detail pane.
//!
//! The rows are [`AssetInfo`]'s, computed by the core (design/clients § Asset Info Page); this
//! module only words them, in English and in the units of the region the terminal is set to.
//! `--json` prints the projection itself, which is metric.

use std::fmt::Write as _;

use capsule_core::domain::GpsDatum;
use capsule_core::sidecar::info::{
    AssetInfo, InfoContent, InfoField, InfoRow, InfoSectionId, InfoValue,
};
use capsule_i18n::Bundle;
use capsule_i18n::measure::Length;
use colored::Colorize as _;

/// The region the terminal formats measurements for, as `locale(7)` orders its variables.
pub fn region() -> String {
    region_from(|name| std::env::var(name).ok())
}

fn region_from(variable: impl Fn(&str) -> Option<String>) -> String {
    ["LC_ALL", "LC_MEASUREMENT", "LANG"]
        .into_iter()
        .find_map(|name| variable(name).filter(|value| !value.is_empty()))
        .unwrap_or_default()
}

/// A length for a reader in `region`.
pub fn length(metres: f64, region: &str) -> String {
    let length = Length::of(metres, region);
    let value = format!("{:.*}", usize::from(length.decimals), length.value);
    // A no-break space would defeat a search of the output.
    Bundle::for_locale("en")
        .format(
            length.unit.key(),
            &[("value", capsule_i18n::Value::Str(&value))],
        )
        .replace('\u{a0}', " ")
}

/// The page `capsule show` prints.
#[must_use]
pub fn render(info: &AssetInfo, region: &str) -> String {
    let mut out = format!("{}\n", format!("Asset {}", info.asset_id).green());
    for section in &info.sections {
        let _ = writeln!(out, "\n{}", section_name(section.id).bold());
        for (label, value) in section.rows.iter().flat_map(|row| lines(row, region)) {
            let _ = writeln!(out, "  {label:<17}{value}");
        }
    }
    out
}

/// Every row of every section, for a pane without headings.
#[must_use]
pub fn rows(info: &AssetInfo, region: &str) -> Vec<(&'static str, String)> {
    info.sections
        .iter()
        .flat_map(|section| &section.rows)
        .flat_map(|row| lines(row, region))
        .collect()
}

/// A row, and after it what the original said when a correction overrides that.
fn lines(row: &InfoRow, region: &str) -> impl Iterator<Item = (&'static str, String)> {
    let (label, original) = labels(row.field);
    let imported = row
        .imported
        .as_ref()
        .map(|content| (original, content_text(row.field, content, region)));
    std::iter::once((label, content_text(row.field, &row.content, region))).chain(imported)
}

const fn section_name(id: InfoSectionId) -> &'static str {
    match id {
        InfoSectionId::Caption => "Caption",
        InfoSectionId::Capture => "Capture",
        InfoSectionId::Camera => "Camera",
        InfoSectionId::Location => "Location",
        InfoSectionId::Organization => "Organization",
        InfoSectionId::Library => "Library",
    }
}

/// A field's label, and the one its as-imported value has beside a correction.
const fn labels(field: InfoField) -> (&'static str, &'static str) {
    match field {
        InfoField::Caption => ("Caption:", "Orig. caption:"),
        InfoField::CapturedAt => ("Captured:", "Orig. capture:"),
        InfoField::CaptureSource => ("Dated by:", "Orig. dated by:"),
        InfoField::CaptureOffset => ("Offset from:", "Orig. offset:"),
        InfoField::Kind => ("Kind:", "Orig. kind:"),
        InfoField::ContentType => ("Content type:", "Orig. type:"),
        InfoField::Dimensions => ("Dimensions:", "Orig. size:"),
        InfoField::VideoCodec => ("Video codec:", "Orig. codec:"),
        InfoField::FrameRate => ("Frame rate:", "Orig. rate:"),
        InfoField::Duration => ("Duration:", "Orig. duration:"),
        InfoField::CameraMake => ("Camera make:", "Orig. make:"),
        InfoField::CameraModel => ("Camera:", "Orig. camera:"),
        InfoField::CameraSerial => ("Camera serial:", "Orig. serial:"),
        InfoField::LensMake => ("Lens make:", "Orig. lens make:"),
        InfoField::LensModel => ("Lens:", "Orig. lens:"),
        InfoField::FocalLength => ("Focal length:", "Orig. focal:"),
        InfoField::FocalLength35mm => ("35 mm equiv.:", "Orig. 35 mm:"),
        InfoField::Aperture => ("Aperture:", "Orig. aperture:"),
        InfoField::ExposureTime => ("Exposure:", "Orig. exposure:"),
        InfoField::Iso => ("ISO:", "Orig. ISO:"),
        InfoField::ExposureBias => ("Exposure bias:", "Orig. bias:"),
        InfoField::Flash => ("Flash:", "Orig. flash:"),
        InfoField::Coordinates => ("GPS:", "Orig. GPS:"),
        InfoField::Place => ("Place:", "Orig. place:"),
        InfoField::Altitude => ("GPS altitude:", "Orig. altitude:"),
        InfoField::Accuracy => ("GPS accuracy:", "Orig. accuracy:"),
        InfoField::GpsTime => ("GPS time:", "Orig. GPS time:"),
        InfoField::Direction => ("GPS direction:", "Orig. direction:"),
        InfoField::DatumUncertain => ("GPS datum:", "Orig. datum:"),
        InfoField::Album => ("Album:", "Orig. album:"),
        InfoField::OtherAlbums => ("Also in:", "Orig. also in:"),
        InfoField::Labels => ("User tags:", "Orig. tags:"),
        InfoField::AiTags => ("AI tags:", "Orig. AI tags:"),
        InfoField::Rating => ("Rating:", "Orig. rating:"),
        InfoField::Cull => ("Cull flag:", "Orig. flag:"),
        InfoField::Hidden => ("Hidden:", "Orig. hidden:"),
        InfoField::Stack => ("Stack:", "Orig. stack:"),
        InfoField::Regions => ("Regions:", "Orig. regions:"),
        InfoField::FileName => ("File name:", "Orig. name:"),
        InfoField::ImportedAt => ("Imported:", "Orig. import:"),
        InfoField::Hash => ("SHA-256:", "Orig. SHA-256:"),
        InfoField::OriginalHere => ("On this device:", "Orig. here:"),
        InfoField::InTrash => ("In trash:", "Orig. trash:"),
        InfoField::Placeholder => ("Placeholder:", "Orig. holder:"),
        InfoField::SignedRecords => ("Provenance:", "Orig. records:"),
    }
}

/// How a row without a value reads.
pub const NOT_SET: &str = "(not set)";
/// How a row whose source recorded nothing reads.
pub const NOT_RECORDED: &str = "(not recorded)";

fn content_text(field: InfoField, content: &InfoContent, region: &str) -> String {
    match content {
        InfoContent::Known(value) => value_text(field, value, region),
        InfoContent::NotSet => NOT_SET.to_owned(),
        InfoContent::NotRecorded => NOT_RECORDED.to_owned(),
    }
}

fn value_text(field: InfoField, value: &InfoValue, region: &str) -> String {
    match value {
        InfoValue::Text { text } => text.clone(),
        InfoValue::Texts { texts } => texts.join(", "),
        InfoValue::Choice { choice } => choice_text(choice).to_owned(),
        InfoValue::CaptureTime {
            time,
            floating: true,
        } => format!("{time} (local time, offset unknown)"),
        InfoValue::CaptureTime { time, .. } | InfoValue::Instant { time } => time.clone(),
        InfoValue::Dimensions { width, height } => format!("{width}×{height}"),
        InfoValue::Rational {
            numerator,
            denominator,
        } => rational_text(field, *numerator, *denominator),
        InfoValue::Metres { metres, reference } => match field {
            InfoField::Accuracy => format!("±{} ({reference})", length(*metres, region)),
            _ => format!(
                "{} ({})",
                length(*metres, region),
                match *reference {
                    "sea-level" => "MSL",
                    other => other,
                }
            ),
        },
        InfoValue::Bearing { degrees, north } => match north {
            Some(north) => format!("{degrees:.1}° ({north} north)"),
            None => format!("{degrees:.1}°"),
        },
        InfoValue::Coordinates {
            lat,
            lon,
            datum,
            source,
        } => format!(
            "{lat:.6}, {lon:.6} ({}, {})",
            match datum {
                GpsDatum::Wgs84 => "WGS-84",
                GpsDatum::Gcj02 => "GCJ-02",
            },
            match *source {
                "exif" => "EXIF",
                other => other,
            }
        ),
        InfoValue::Named { id, name } => match name {
            Some(name) => format!("{name} ({id})"),
            None => id.to_string(),
        },
        InfoValue::StackPlace { stack_id, role } => format!("{stack_id} ({role})"),
        InfoValue::Count { count } => match field {
            InfoField::Rating => format!("{count}/5"),
            InfoField::FocalLength35mm => format!("{count} mm"),
            InfoField::SignedRecords => format!("{count} signed record(s)"),
            _ => count.to_string(),
        },
        InfoValue::Flag { flag } => match (field, flag) {
            (InfoField::Placeholder, true) => "present",
            (InfoField::Placeholder, false) => "none",
            (InfoField::Flash, true) => "fired",
            (InfoField::Flash, false) => "did not fire",
            (InfoField::DatumUncertain, true) => "possibly GCJ-02 (pin approximate)",
            (InfoField::DatumUncertain, false) => "as recorded",
            (_, true) => "yes",
            (_, false) => "no",
        }
        .to_owned(),
    }
}

fn choice_text(choice: &str) -> &str {
    match choice {
        "screen_recording" => "screen recording",
        "embedded" => "its own metadata",
        "exporter" => "the record of its export",
        "container" => "the header of the video",
        "filesystem" => "the date of the file (when it was taken is not known)",
        "import_clock" => "the time of the import (when it was taken is not known)",
        "offset_exif" => "the camera",
        "gps_lookup" => "the time zone of the location",
        "floating" => "nobody (offset unknown)",
        other => other,
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "EXIF rationals and frame rates are 32-bit, which a double holds, and so are the \
              milliseconds of any video"
)]
fn rational_text(field: InfoField, numerator: i64, denominator: i64) -> String {
    let value = numerator as f64 / denominator as f64;
    match field {
        InfoField::FocalLength => format!("{value:.1} mm"),
        InfoField::Aperture => format!("f/{value:.1}"),
        InfoField::ExposureTime if value > 0.0 && value < 1.0 => {
            format!("1/{:.0} s", value.recip())
        }
        InfoField::ExposureTime => format!("{value:.1} s"),
        InfoField::ExposureBias => format!("{value:+.1} EV"),
        // 29.97 and 30, never 30.00.
        InfoField::FrameRate => format!("{} fps", (value * 100.0).round() / 100.0),
        InfoField::Duration => clock(value),
        _ => format!("{value}"),
    }
}

/// `seconds` as a player shows them: `1:02:03`, or `0:07.5` under a minute, where the tenth tells
/// two clips apart.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a duration is never negative, and `as` stops at the largest number"
)]
fn clock(seconds: f64) -> String {
    let whole = seconds as u64;
    let (hours, minutes, rest) = (whole / 3600, whole / 60 % 60, whole % 60);
    if whole < 60 {
        let tenth = (seconds * 10.0) as u64 % 10;
        format!("0:{rest:02}.{tenth}")
    } else if hours == 0 {
        format!("{minutes}:{rest:02}")
    } else {
        format!("{hours}:{minutes:02}:{rest:02}")
    }
}

#[cfg(test)]
mod tests;
