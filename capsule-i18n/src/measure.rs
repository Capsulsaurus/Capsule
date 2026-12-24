//! Lengths in the units of the reader's region (design/i18n, L4).
//!
//! Everything stored, sent or printed for a machine is in metres. This turns metres into what a
//! person in a region reads, and nothing turns it back: the rounding is for reading.

/// The unit a length is shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LengthUnit {
    /// Metres.
    Metre,
    /// Kilometres.
    Kilometre,
    /// Feet.
    Foot,
    /// Miles.
    Mile,
}

impl LengthUnit {
    /// The catalog key of a value in this unit. Its one argument is `value`, already formatted
    /// for the region.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Metre => "measure.length.metres",
            Self::Kilometre => "measure.length.kilometres",
            Self::Foot => "measure.length.feet",
            Self::Mile => "measure.length.miles",
        }
    }
}

/// A length as a person reads it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Length {
    /// How many of `unit`, rounded to `decimals`.
    pub value: f64,
    /// The unit.
    pub unit: LengthUnit,
    /// How many decimals to show: 0 or 1.
    pub decimals: u8,
}

const METRES_PER_FOOT: f64 = 0.3048;
const FEET_PER_MILE: f64 = 5280.0;

/// The regions that measure in feet and miles: CLDR's `US` measurement system.
const FEET_AND_MILES: [&str; 3] = ["LR", "MM", "US"];

impl Length {
    /// `metres` in the units of `region`, an ISO 3166 code or a locale tag that ends in one
    /// (`US`, `en-US`, `en_US.UTF-8`). A region nobody names measures in metres.
    #[must_use]
    pub fn of(metres: f64, region: &str) -> Self {
        let (small, unit_small, unit_large, per_large) = if FEET_AND_MILES
            .iter()
            .any(|code| region_of(region).is_some_and(|region| region.eq_ignore_ascii_case(code)))
        {
            (
                metres / METRES_PER_FOOT,
                LengthUnit::Foot,
                LengthUnit::Mile,
                FEET_PER_MILE,
            )
        } else {
            (metres, LengthUnit::Metre, LengthUnit::Kilometre, 1000.0)
        };
        let (value, unit) = if small.abs() >= per_large {
            (small / per_large, unit_large)
        } else {
            (small, unit_small)
        };
        // A decimal says something under ten, and is noise above it.
        let decimals = u8::from(value.abs() < 9.95);
        let scale = 10_f64.powi(decimals.into());
        // `+ 0.0` so that nothing reads as minus zero.
        Self {
            value: (value * scale).round() / scale + 0.0,
            unit,
            decimals,
        }
    }
}

/// The region a tag names: the whole of `US`, the second part of `en-US`, the third of
/// `zh-Hans-CN`.
fn region_of(tag: &str) -> Option<&str> {
    let tag = tag.split(['.', '@']).next()?;
    let mut parts = tag.split(['-', '_']);
    let first = parts.next()?;
    let is_region = |part: &&str| part.len() == 2 || (part.len() == 3 && first.len() != 3);
    if first.len() == 2
        && first.chars().all(|c| c.is_ascii_uppercase())
        && !tag.contains(['-', '_'])
    {
        return Some(first);
    }
    parts.take(2).find(is_region)
}

#[cfg(test)]
mod tests;
