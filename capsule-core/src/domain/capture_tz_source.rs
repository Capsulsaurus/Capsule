use serde::{Deserialize, Serialize};

/// Where the offset of a capture time came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CaptureTzSource {
    /// The original records it.
    OffsetExif,
    /// The time zone at the original's own fix had it then.
    GpsLookup,
    /// Nobody knows it: the time is what the clock showed.
    Floating,
}

impl CaptureTzSource {
    /// Its name on the wire and in the index.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OffsetExif => "offset_exif",
            Self::GpsLookup => "gps_lookup",
            Self::Floating => "floating",
        }
    }
}

#[cfg(test)]
mod tests;
