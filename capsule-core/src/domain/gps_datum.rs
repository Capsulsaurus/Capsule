//! The coordinate datum a GPS fix is stored in, and how an entered coordinate reaches it
//! (SSoT: [Metadata — Geolocation] and [Metadata — Closed Enum Value Sets]).
//!
//! GPS is stored **verbatim in the datum the source supplied** — never converted at rest
//! (GCJ-02 → WGS-84 has no exact inverse, so converting on input would destroy the user's
//! ground truth). The value set is closed: adding a value requires a new, later-dated
//! `protocol_version`.
//!
//! **BD-09 is never a storable datum.** Baidu's BD-09 (a second obfuscation layer over
//! GCJ-02) exists only at the input edge: [`EntryDatum::to_storable`] folds it to GCJ-02 on
//! entry and it is stored as `datum = gcj02`. Only the forward GCJ-02 → BD-09 direction is
//! closed-form, so the fold is an error-bounded iterative inverse, held to a sub-metre bound.
//! The conversion is `geocoordinates`' (`geocoordinates::china`), which ships it with tested
//! bounds (ADR-0037).
//!
//! [Metadata — Geolocation]: https://docs/design/metadata/#geolocation
//! [Metadata — Closed Enum Value Sets]: https://docs/design/metadata/#closed-enum-value-sets

use geocoordinates::china::Bd09;
use geocoordinates::{Coordinate, Crs};
use serde::{Deserialize, Serialize};
use tracing::{debug, trace, warn};

/// The coordinate datum a stored GPS fix is expressed in.
///
/// A closed set per `protocol_version` (SSoT: [Closed Enum Value Sets]).
///
/// [`Wgs84`](GpsDatum::Wgs84) is the near-universal camera format and the **wire-absent
/// default** — a `gps` value with no `datum` key decodes as `Wgs84`, and a `Wgs84` fix
/// omits the key on encode, so every pre-`datum` sidecar and known-answer vector stays
/// byte-identical.
///
/// [Closed Enum Value Sets]: https://docs/design/metadata/#closed-enum-value-sets
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum GpsDatum {
    /// The near-universal camera datum, and the wire-absent default.
    #[default]
    #[serde(rename = "wgs84")]
    Wgs84,
    /// China's legally mandated obfuscated datum — user-entered coordinates from Chinese
    /// maps arrive in it. Also the target datum a BD-09 input is folded to on entry.
    #[serde(rename = "gcj02")]
    Gcj02,
}

impl GpsDatum {
    /// Whether this is the wire-absent default ([`Wgs84`](GpsDatum::Wgs84)). Used as the
    /// sidecar `skip_serializing_if` predicate so a `Wgs84` fix omits the `datum` key.
    #[must_use]
    pub fn is_wgs84(&self) -> bool {
        matches!(self, GpsDatum::Wgs84)
    }
}

/// The datum a coordinate is **entered** in: the closed set of datums a user's location edit
/// may name.
///
/// Distinct from [`GpsDatum`], the set a sidecar *stores*: [`Bd09`](EntryDatum::Bd09) is
/// accepted on entry but is never storable, so [`EntryDatum::to_storable`] folds it to GCJ-02.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryDatum {
    /// WGS-84, stored verbatim.
    Wgs84,
    /// GCJ-02, stored verbatim.
    Gcj02,
    /// Baidu's BD-09, folded to GCJ-02 on entry and stored as [`GpsDatum::Gcj02`].
    Bd09,
}

impl EntryDatum {
    /// The storable fix for a coordinate entered in this datum.
    ///
    /// WGS-84 and GCJ-02 are stored verbatim, bit for bit; BD-09 is folded to GCJ-02 within
    /// [`BD09_FOLD_BOUND_METRES`]. Deterministic: the same input yields bit-identical output.
    ///
    /// # Errors
    ///
    /// [`DatumFoldError::Invalid`] for a non-finite or out-of-range coordinate, or a BD-09
    /// point past the fold's domain; [`DatumFoldError::OutsideBound`] for a BD-09 fold that
    /// cannot be certified inside [`BD09_FOLD_BOUND_METRES`].
    pub fn to_storable(self, lat: f64, lon: f64) -> Result<StorableFix, DatumFoldError> {
        let crs = match self {
            EntryDatum::Wgs84 => Crs::Wgs84,
            EntryDatum::Gcj02 => Crs::Gcj02,
            EntryDatum::Bd09 => Crs::Bd09,
        };
        let coord = Coordinate::new(lat, lon, crs).map_err(|source| {
            debug!(lat, lon, datum = ?self, %source, "entered coordinate refused");
            DatumFoldError::Invalid { source }
        })?;
        storable(coord)
    }
}

/// Every storable datum is also an entry datum, stored verbatim.
impl From<GpsDatum> for EntryDatum {
    fn from(datum: GpsDatum) -> Self {
        match datum {
            GpsDatum::Wgs84 => EntryDatum::Wgs84,
            GpsDatum::Gcj02 => EntryDatum::Gcj02,
        }
    }
}

/// A coordinate in a storable [`GpsDatum`], with the bound the entry conversion introduced.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StorableFix {
    /// Latitude, in [`datum`](StorableFix::datum).
    pub lat: f64,
    /// Longitude, in [`datum`](StorableFix::datum).
    pub lon: f64,
    /// The datum to store `lat`/`lon` under.
    pub datum: GpsDatum,
    /// The worst-case horizontal error the conversion added, in metres: `0` when the input was
    /// stored verbatim.
    pub max_error_m: f64,
}

/// The documented accuracy bound on the BD-09 → GCJ-02 fold, in metres: a successful fold is
/// **sub-metre**, far below consumer-GPS noise, which is why the bounded inverse is accepted
/// rather than refusing BD-09 input at the edge. A fold whose reported bound exceeds it is
/// refused ([`DatumFoldError::OutsideBound`]).
pub const BD09_FOLD_BOUND_METRES: f64 = 1.0;

/// Error converting an entered coordinate to a storable datum.
///
/// A conversion that cannot be certified is a hard refusal: the coordinate can neither be
/// stored verbatim nor approximated past its bound.
#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum DatumFoldError {
    /// The coordinate is not a valid position (non-finite, out of range), or its datum shift
    /// left the transform's domain.
    #[error("coordinate cannot be stored: {source}")]
    Invalid {
        /// The geocoordinates error naming what was wrong.
        source: geocoordinates::Error,
    },
    /// The BD-09 fold's reported bound exceeds [`BD09_FOLD_BOUND_METRES`].
    #[error(
        "BD-09 → GCJ-02 fold bound {max_error_m} m exceeds the {BD09_FOLD_BOUND_METRES} m contract"
    )]
    OutsideBound {
        /// The bound geocoordinates reported, in metres.
        max_error_m: f64,
    },
}

/// The storable fix for a horizontal position in any datum geocoordinates models.
///
/// - WGS-84 and GCJ-02 are stored verbatim.
/// - BD-09 is folded to GCJ-02 (`Bd09::try_to_gcj02_refined`), refused past
///   [`BD09_FOLD_BOUND_METRES`].
/// - A classic datum (Tokyo, NAD27, Pulkovo-1942; EXIF can name only Tokyo) has no storable
///   [`GpsDatum`], so it is shifted to WGS-84 with its published Helmert accuracy as the
///   bound, never stored under a datum it is not in.
///
/// Any height is dropped first: a sidecar stores height beside the fix rather than in it, and the
/// stored position must not depend on whether the file recorded one.
pub(crate) fn storable(coord: Coordinate) -> Result<StorableFix, DatumFoldError> {
    let invalid = |source| DatumFoldError::Invalid { source };
    let horizontal = Coordinate::new(coord.lat(), coord.lon(), coord.crs()).map_err(invalid)?;
    let (converted, max_error_m) = match horizontal.crs() {
        Crs::Wgs84 | Crs::Gcj02 => (horizontal, 0.0),
        Crs::Bd09 => {
            let folded = Bd09::try_from_coordinate(horizontal)
                .and_then(Bd09::try_to_gcj02_refined)
                .map_err(invalid)?;
            let bound = folded.max_error().meters();
            if bound.is_nan() || bound > BD09_FOLD_BOUND_METRES {
                warn!(
                    lat = coord.lat(),
                    lon = coord.lon(),
                    max_error_m = bound,
                    "refusing BD-09 fold: bound exceeds the documented contract"
                );
                return Err(DatumFoldError::OutsideBound { max_error_m: bound });
            }
            (folded.into_inner().to_coordinate(), bound)
        }
        Crs::Tokyo | Crs::Nad27 | Crs::Pulkovo42 => {
            let shifted = horizontal.try_to_crs(Crs::Wgs84).map_err(invalid)?;
            let bound = shifted.max_error().meters();
            (shifted.into_inner(), bound)
        }
    };
    let datum = if converted.crs() == Crs::Gcj02 {
        GpsDatum::Gcj02
    } else {
        GpsDatum::Wgs84
    };
    let fix = StorableFix {
        lat: converted.lat(),
        lon: converted.lon(),
        datum,
        max_error_m,
    };
    trace!(
        from = ?coord.crs(),
        to = ?fix.datum,
        max_error_m,
        "entered coordinate made storable"
    );
    Ok(fix)
}

#[cfg(test)]
mod tests;
