//! A capture time as the sidecar's text holds it: an instant, or a wall-clock time whose offset
//! nobody recorded (SSoT: [Metadata — As-Imported and User Values]).
//!
//! [Metadata — As-Imported and User Values]: https://docs/design/metadata/#as-imported-and-user-values

use std::fmt;
use std::str::FromStr;

use jiff::civil::DateTime;
use jiff::fmt::temporal::{DateTimePrinter, Pieces};
use jiff::tz::{Offset, TimeZone};
use jiff::{SignedDuration, Timestamp};

/// How a floating time is written: RFC 3339 without the offset it does not know.
const FLOATING: &str = "%Y-%m-%dT%H:%M:%S";

/// When a photo was taken, as far as anybody knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureTime {
    /// A moment, and the offset of the clock that recorded it where that is known.
    Instant {
        /// The moment.
        at: Timestamp,
        /// The recording clock's offset from UTC. `None` is written as `Z`.
        offset: Option<Offset>,
    },
    /// What the clock on the wall showed. Which moment that was is unknown.
    Floating(DateTime),
}

/// The text is neither an RFC 3339 instant nor a local date and time.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not a capture time")]
pub struct InvalidCaptureTime;

impl CaptureTime {
    /// The moment `at`, from a source that records no offset.
    #[must_use]
    pub const fn utc(at: Timestamp) -> Self {
        Self::Instant { at, offset: None }
    }

    /// Where the time stands among others. A floating time stands where its wall clock would in
    /// UTC, which is at most a day from the truth: never show this as the moment.
    #[must_use]
    pub fn order(&self) -> Timestamp {
        match self {
            Self::Instant { at, .. } => *at,
            Self::Floating(local) => clock_reading(*local),
        }
    }

    /// The moment, in Unix seconds. `None` for a floating time.
    #[must_use]
    pub fn instant_seconds(&self) -> Option<i64> {
        match self {
            Self::Instant { at, .. } => Some(at.as_second()),
            Self::Floating(_) => None,
        }
    }

    /// What the recording clock showed, as if it had been UTC, in Unix seconds.
    #[must_use]
    pub fn local_seconds(&self) -> i64 {
        match self {
            Self::Instant { at, offset } => {
                clock_reading(offset.unwrap_or(Offset::UTC).to_datetime(*at)).as_second()
            }
            Self::Floating(local) => clock_reading(*local).as_second(),
        }
    }

    /// The time `by` later, or earlier when `by` is negative, on the same clock. `None` past the
    /// calendar's ends.
    #[must_use]
    pub fn shifted(&self, by: SignedDuration) -> Option<Self> {
        match self {
            Self::Instant { at, offset } => Some(Self::Instant {
                at: at.checked_add(by).ok()?,
                offset: *offset,
            }),
            Self::Floating(local) => local.checked_add(by).ok().map(Self::Floating),
        }
    }

    /// The time without the fraction of its second.
    #[must_use]
    pub fn whole_second(self) -> Self {
        match self {
            Self::Instant { at, offset } => Self::Instant {
                at: Timestamp::from_second(at.as_second()).unwrap_or(at),
                offset,
            },
            Self::Floating(local) => {
                Self::Floating(local.with().subsec_nanosecond(0).build().unwrap_or(local))
            }
        }
    }

    /// What the clock on the wall showed, taken to have stood in `zone`. A time whose clock is
    /// unknown (`Z`) already names its moment, so it keeps that and gains the zone's offset.
    /// Where `zone`'s clocks went back, an hour that came twice is its first; where they went
    /// forward, a time they skipped is as much later as they skipped. `None` past the calendar's
    /// ends.
    #[must_use]
    pub fn in_zone(&self, zone: &TimeZone) -> Option<Self> {
        let at = match self {
            Self::Instant { at, offset: None } => *at,
            Self::Instant {
                at,
                offset: Some(offset),
            } => zone.to_timestamp(offset.to_datetime(*at)).ok()?,
            Self::Floating(local) => zone.to_timestamp(*local).ok()?,
        };
        Some(Self::Instant {
            at,
            offset: Some(zone.to_offset(at)),
        })
    }
}

/// `local` read as UTC. Only the last hours of the year 9999 have no such moment.
fn clock_reading(local: DateTime) -> Timestamp {
    Offset::UTC.to_timestamp(local).unwrap_or(Timestamp::MAX)
}

impl fmt::Display for CaptureTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Instant { at, offset: None } => write!(f, "{at}"),
            Self::Instant {
                at,
                offset: Some(offset),
            } => f.write_str(&DateTimePrinter::new().timestamp_with_offset_to_string(at, *offset)),
            Self::Floating(local) => write!(f, "{}", local.strftime(FLOATING)),
        }
    }
}

impl FromStr for CaptureTime {
    type Err = InvalidCaptureTime;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if let Ok(at) = text.parse::<Timestamp>() {
            // The same text, so it parses: this reads the offset the timestamp dropped.
            let offset = Pieces::parse(text)
                .ok()
                .and_then(|pieces| pieces.to_numeric_offset())
                .filter(|_| !text.ends_with(['Z', 'z']));
            return Ok(Self::Instant { at, offset });
        }
        DateTime::strptime(FLOATING, text)
            .map(Self::Floating)
            .map_err(|_| InvalidCaptureTime)
    }
}

#[cfg(test)]
mod tests;
