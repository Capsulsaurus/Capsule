//! The location terms of a smart album: `gps` `exists` / `within` / `near`, and `gps.datum`
//! `eq` / `in` (SSoT: [Smart Albums], rule E4).
//!
//! [Smart Albums]: https://docs/design/organization/smart-albums/

use serde::{Deserialize, Serialize};

use crate::domain::{GeoBox, GeoDisc, GpsDatum, Wgs84Location};
use crate::sidecar::sidecar_v1::{Gps, SidecarV1};

/// One location term. It reads the effective location: the user's edit when one is written, else
/// the imported fix.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpsTerm {
    /// Whether the asset has a location.
    Exists(bool),
    /// The stored datum is this one.
    DatumEq(GpsDatum),
    /// The stored datum is one of these.
    DatumIn(Vec<GpsDatum>),
    /// The location, normalized to WGS-84, is in the box.
    Within(#[serde(with = "area")] GeoBox),
    /// The location, normalized to WGS-84, is in the disc.
    Near(#[serde(with = "disc")] GeoDisc),
}

/// A box as `[south, west, north, east]`, refused unless it is one.
mod area {
    use serde::de::Error;
    use serde::{Deserialize as _, Deserializer, Serialize as _, Serializer};

    use crate::domain::GeoBox;

    pub(super) fn serialize<S: Serializer>(area: &GeoBox, to: S) -> Result<S::Ok, S::Error> {
        area.edges().serialize(to)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<GeoBox, D::Error> {
        let [south, west, north, east] = <[f64; 4]>::deserialize(from)?;
        GeoBox::new(south, west, north, east).map_err(|_| D::Error::custom("not a box on Earth"))
    }
}

/// A disc as `[latitude, longitude, metres]`, refused unless it is one.
mod disc {
    use serde::de::Error;
    use serde::{Deserialize as _, Deserializer, Serialize as _, Serializer};

    use crate::domain::GeoDisc;

    pub(super) fn serialize<S: Serializer>(disc: &GeoDisc, to: S) -> Result<S::Ok, S::Error> {
        disc.parts().serialize(to)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<GeoDisc, D::Error> {
        let [lat, lon, metres] = <[f64; 3]>::deserialize(from)?;
        GeoDisc::new(lat, lon, metres).map_err(|_| D::Error::custom("not a disc on Earth"))
    }
}

impl GpsTerm {
    /// Whether the term matches the asset. An asset with no location matches only
    /// [`Exists(false)`](Self::Exists).
    #[must_use]
    pub fn matches(&self, sidecar: &SidecarV1) -> bool {
        let gps = sidecar.effective_gps();
        match self {
            Self::Exists(wanted) => gps.is_some() == *wanted,
            Self::DatumEq(datum) => gps.is_some_and(|g| g.datum == *datum),
            Self::DatumIn(datums) => gps.is_some_and(|g| datums.contains(&g.datum)),
            Self::Within(area) => gps
                .and_then(Gps::normalized)
                .is_some_and(|at| area.contains(at)),
            Self::Near(disc) => gps
                .and_then(Gps::normalized)
                .is_some_and(|at| disc.contains(at)),
        }
    }
}

impl Gps {
    /// The fix in WGS-84, or `None` when its coordinates are not a position on Earth, which only
    /// a faulty writer produces: such a fix can be shown but never placed.
    #[must_use]
    pub fn normalized(&self) -> Option<Wgs84Location> {
        Wgs84Location::normalize(self.lat, self.lon, self.datum)
            .inspect_err(|_| tracing::warn!(datum = ?self.datum, "stored location is not a valid coordinate"))
            .ok()
    }
}

#[cfg(test)]
mod tests;
