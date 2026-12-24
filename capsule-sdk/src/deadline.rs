//! Deadlines as they cross the wire: a number of seconds, never an instant ([Server clock], CK1).
//!
//! The server judges every deadline on its own clock. A client that needs an instant, to show one
//! or to plan a refresh, places the seconds on its own clock as the answer arrives, so a clock that
//! is wrong by a day is a day wrong on both ends and the length stays right.
//!
//! [Server clock]: https://docs/design/filesystem/operations/#server-clock

use jiff::{SignedDuration, Timestamp};

/// The instant `seconds` after `now`, on the clock `now` was read from. Clamped to the end of
/// representable time, which is as good as never.
#[must_use]
pub fn instant_after(now: Timestamp, seconds: u64) -> Timestamp {
    let span = SignedDuration::from_secs(i64::try_from(seconds).unwrap_or(i64::MAX));
    now.checked_add(span).unwrap_or(Timestamp::MAX)
}

/// [`instant_after`] as RFC 3339 in whole seconds, for a person to read.
#[must_use]
pub fn shown_after(now: Timestamp, seconds: u64) -> String {
    let whole = Timestamp::from_second(now.as_second()).unwrap_or(now);
    instant_after(whole, seconds).to_string()
}

/// The whole seconds from `now` to `expiry` (RFC 3339), and zero for one that has passed.
///
/// # Errors
///
/// When `expiry` is not an instant. Never read as "no expiry": a link that was to end would then
/// live forever.
pub(crate) fn seconds_until(expiry: &str, now: Timestamp) -> Result<u64, jiff::Error> {
    let at: Timestamp = expiry.parse()?;
    Ok(u64::try_from(at.duration_since(now).as_secs()).unwrap_or(0))
}

#[cfg(test)]
mod tests;
