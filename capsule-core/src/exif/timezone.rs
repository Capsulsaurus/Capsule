use std::sync::LazyLock;

use jiff::Timestamp;
use jiff::tz::{Offset, TimeZone};
use tzf_rs::DefaultFinder;

use crate::domain::{CaptureTime, CaptureTzSource};
use crate::exif::ExifExtract;
use crate::sidecar::CaptureTz;

/// A capture time, and how far its offset can be trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCapture {
    /// The time.
    pub time: CaptureTime,
    /// Where its offset came from. `None` when the time is not the original's own.
    pub tz: Option<CaptureTz>,
}

impl ResolvedCapture {
    /// An instant from outside the original: an exporter's record, or a clock.
    #[must_use]
    pub const fn outside(at: Timestamp) -> Self {
        Self {
            time: CaptureTime::utc(at),
            tz: None,
        }
    }
}

/// The capture time the original records, `None` when it records none.
///
/// EXIF holds what the camera's clock showed. That is an instant only beside an offset: the one the
/// camera wrote, else the one the fix's time zone had then. Without either, or where that zone's
/// clocks showed the time twice or never, the time stays floating. It is never taken for UTC.
pub fn resolve_timezone(extract: &ExifExtract) -> Option<ResolvedCapture> {
    let local = extract.date_time_original?;
    let at_offset = |offset: Offset| {
        Some(CaptureTime::Instant {
            at: offset.to_timestamp(local).ok()?,
            offset: Some(offset),
        })
    };

    if let Some(time) = extract
        .offset_time_original
        .as_deref()
        .and_then(parse_offset)
        .and_then(at_offset)
    {
        return Some(ResolvedCapture {
            time,
            tz: Some(CaptureTz::new(CaptureTzSource::OffsetExif)),
        });
    }

    // A GCJ-02 fix is at most ~700 m off its WGS-84 position, far below a time zone's
    // resolution, so it is looked up as is.
    let zone = extract
        .gps
        .as_ref()
        .and_then(|gps| lookup_timezone(gps.lat, gps.lon));
    let zoned = zone.as_ref().and_then(|(name, _)| {
        let zone = TimeZone::get(name)
            .inspect_err(|error| tracing::warn!(name, %error, "capture time: unknown time zone"))
            .ok()?;
        let offset = zone.to_ambiguous_timestamp(local).offset();
        match offset {
            jiff::tz::AmbiguousOffset::Unambiguous { offset } => at_offset(offset),
            _ => None,
        }
    });
    Some(match (zone, zoned) {
        (Some((name, version)), Some(time)) => ResolvedCapture {
            time,
            tz: Some(CaptureTz {
                zone: Some(name),
                zone_db: Some(version),
                ..CaptureTz::new(CaptureTzSource::GpsLookup)
            }),
        },
        (zone, _) => ResolvedCapture {
            time: CaptureTime::Floating(local),
            // A zone that could not settle the instant still says where the clock stood.
            tz: Some(CaptureTz {
                zone_db: zone.as_ref().map(|(_, version)| version.clone()),
                zone: zone.map(|(name, _)| name),
                ..CaptureTz::new(CaptureTzSource::Floating)
            }),
        },
    })
}

/// `±HH:MM`, as EXIF writes an offset. Blank, as it writes an unknown one, is none.
fn parse_offset(text: &str) -> Option<Offset> {
    let text = text.trim();
    let sign = match text.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (hours, minutes) = text[1..].split_once(':')?;
    let number = |digits: &str| {
        (digits.len() == 2 && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.parse::<i32>().ok())
            .flatten()
    };
    let minutes = number(minutes).filter(|minutes| *minutes < 60)?;
    Offset::from_seconds(sign * (number(hours)? * 3600 + minutes * 60)).ok()
}

/// The IANA zone at a position, and the version of the boundaries it was looked up in.
fn lookup_timezone(lat: f64, lon: f64) -> Option<(String, String)> {
    // Reading the boundaries takes far longer than asking them.
    static ZONES: LazyLock<DefaultFinder> = LazyLock::new(DefaultFinder::new);
    let name = ZONES.get_tz_name(lon, lat); // tzf-rs takes (lon, lat)
    (!name.is_empty()).then(|| (name.to_owned(), ZONES.data_version().to_owned()))
}

#[cfg(test)]
mod tests;
