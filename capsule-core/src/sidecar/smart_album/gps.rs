//! The location terms of a smart album: `gps` `exists` / `within` / `near`, and `gps.datum`
//! `eq` / `in` (SSoT: [Smart Albums], rule E4).
//!
//! [Smart Albums]: https://docs/design/organization/smart-albums/

use crate::domain::{GeoBox, GeoDisc, GpsDatum, Wgs84Location};
use crate::sidecar::sidecar_v1::{Gps, SidecarV1};

/// One location term. It reads the effective location: the user's edit when one is written, else
/// the imported fix.
#[derive(Debug, Clone, PartialEq)]
pub enum GpsTerm {
    /// Whether the asset has a location.
    Exists(bool),
    /// The stored datum is this one.
    DatumEq(GpsDatum),
    /// The stored datum is one of these.
    DatumIn(Vec<GpsDatum>),
    /// The location, normalized to WGS-84, is in the box.
    Within(GeoBox),
    /// The location, normalized to WGS-84, is in the disc.
    Near(GeoDisc),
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
