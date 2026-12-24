//! What the camera recorded about its GPS fix beyond the position: altitude, horizontal
//! accuracy, the GPS clock and the capture direction, plus the datum-ambiguity signal (SSoT:
//! [Metadata — Geolocation]).
//!
//! Stored under the sidecar's top-level `gps_capture` key rather than inside `gps`. Written once at
//! import, beside the as-imported `gps`; a user's location edit never touches it.
//!
//! Every field is optional and wire-absent when unknown; every value set below is closed. A key a
//! later version adds inside `gps_capture`, at any depth, is kept in the [`Unknown`] of the value
//! that holds it (System Invariant 2).
//!
//! [Metadata — Geolocation]: https://docs/design/metadata/#geolocation

use serde::{Deserialize, Serialize};

use crate::cbor::{Unknown, closed_value, open_record};

/// What the original recorded about its GPS fix beyond the position (A7).
///
/// A writer stores `None` rather than an
/// [`is_empty`](Self::is_empty) capture, so a fix with no extra data encodes as it always did.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GpsCapture {
    /// Altitude of the fix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt: Option<Altitude>,
    /// Horizontal accuracy of the fix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accuracy: Option<GpsAccuracy>,
    /// The GPS receiver's own UTC time of the fix. Independent of the camera clock,
    /// which `capture_timestamp` comes from.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(extend("x-type" = "RFC3339")))]
    pub gps_time: Option<String>,
    /// The direction the camera faced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<Bearing>,
    /// Why the stored datum may be wrong, so a client can mark the pin approximate (J6).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub datum_ambiguity: Option<DatumAmbiguity>,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(GpsCapture {
    optional alt,
    optional accuracy,
    optional gps_time,
    optional direction,
    optional datum_ambiguity,
});

impl GpsCapture {
    /// Whether no field is set, in which case the sidecar omits the key.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// An altitude in metres, with the surface it is measured from.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Altitude {
    /// Metres above (positive) or below (negative) the reference surface.
    pub m: f64,
    /// The surface `m` is measured from.
    pub reference: HeightReference,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(Altitude { required m, required reference, });

/// The surface an altitude is measured from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum HeightReference {
    /// Mean sea level (orthometric): EXIF `GPSAltitudeRef` 0 and 1.
    Msl,
    /// The reference ellipsoid (ellipsoidal height): Exif 3.0 `GPSAltitudeRef` 2 and 3.
    Ellipsoid,
}

/// A horizontal accuracy in metres, with what the number means.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GpsAccuracy {
    /// The horizontal radius, in metres.
    pub m: f64,
    /// The statistical meaning of `m`.
    pub kind: AccuracyKind,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(GpsAccuracy { required m, required kind, });

/// The statistical meaning of a horizontal accuracy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum AccuracyKind {
    /// A stated bound the true position lies within: EXIF `GPSHPositioningError`.
    Bound,
    /// One standard deviation.
    OneSigma,
    /// The radius holding half the fixes.
    Cep50,
    /// A radius whose level the source did not state.
    Unspecified,
}

/// A direction in degrees clockwise from north, `[0, 360)`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Bearing {
    /// Degrees clockwise from north.
    pub deg: f64,
    /// Which north `deg` is measured from; absent when the source did not say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<NorthReference>,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(Bearing { required deg, optional reference, });

/// The north a direction is measured from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum NorthReference {
    /// Geographic north.
    True,
    /// Magnetic north.
    Magnetic,
}

/// Why a fix's stored datum may not be the one it was taken in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum DatumAmbiguity {
    /// The file named no datum and the fix lies inside China, where a Chinese-market device may
    /// have written GCJ-02: the fix is stored as WGS-84, but may be offset by up to ~700 m.
    PossiblyGcj02,
}

closed_value!(
    HeightReference,
    AccuracyKind,
    NorthReference,
    DatumAmbiguity
);

#[cfg(test)]
mod tests;
