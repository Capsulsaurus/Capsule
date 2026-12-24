//! The EXIF GPS IFD to a storable location: kamadak-exif reads the tags, `geocoordinates::exif`
//! turns their values into a validated fix, and this module maps that fix onto Capsule's
//! sidecar types (SSoT: [Metadata — Geolocation]).
//!
//! No degrees/minutes/seconds arithmetic, hemisphere logic or range checking lives here: the
//! adapter only moves tag values between the two crates, and every rule (an invalid Ref is an
//! error, never a guessed sign; a DOP invents no metres; a partial time stamp gives no time) is
//! geocoordinates'. An invalid **auxiliary** tag (altitude, accuracy, time, direction, speed)
//! is dropped under `AuxiliaryTagPolicy::Drop`, so it never costs a photo a location that is
//! itself valid. A position geocoordinates rejects yields no location, as a file without GPS
//! does.
//!
//! [Metadata — Geolocation]: https://docs/design/metadata/#geolocation

use exif::{Exif, In, Tag, Value};
use geocoordinates::exif::{
    AuxiliaryTagPolicy, CaptureGeo, ExifGps, ExifOptions, ExifRational, NorthReference as GeoNorth,
};
use geocoordinates::fix::{AccuracyKind as GeoAccuracyKind, DatumAmbiguity as GeoAmbiguity};
use geocoordinates::{Crs, Error as GeoError, Height, ParseErrorKind};
use tracing::{debug, info, trace};

use crate::domain::{GpsDatum, storable};
use crate::sidecar::gps_capture::{
    AccuracyKind, Altitude, Bearing, DatumAmbiguity, GpsAccuracy, GpsCapture, HeightReference,
    NorthReference,
};

/// A location read from a file's EXIF GPS IFD, in a storable datum.
#[derive(Debug, Clone, PartialEq)]
pub struct ExifLocation {
    /// Latitude, in [`datum`](ExifLocation::datum).
    pub lat: f64,
    /// Longitude, in [`datum`](ExifLocation::datum).
    pub lon: f64,
    /// The datum to store `lat`/`lon` under: the file's own `GPSMapDatum` when it is storable,
    /// GCJ-02 for a folded BD-09 fix, WGS-84 for a shifted classic datum or an unstated one.
    pub datum: GpsDatum,
    /// What else the file recorded about the fix; `None` when it recorded nothing more.
    pub capture: Option<GpsCapture>,
}

/// The conversion options: a malformed auxiliary tag is dropped with a note, never allowed to
/// reject a valid position; 0°, 0° is accepted, as before the adapter existed.
const OPTIONS: ExifOptions = ExifOptions::new().with_invalid_auxiliary(AuxiliaryTagPolicy::Drop);

/// The location `exif`'s GPS IFD records, or `None` when it has none Capsule can store.
pub(super) fn read_location(exif: &Exif) -> Option<ExifLocation> {
    location_from_tags(&read_tags(exif))
}

/// The raw GPS IFD tag values, exactly as stored. A tag of an unexpected type reads as absent.
fn read_tags(exif: &Exif) -> ExifGps {
    let mut gps = ExifGps::default();
    gps.latitude = triple(exif, Tag::GPSLatitude);
    gps.latitude_ref = text(exif, Tag::GPSLatitudeRef);
    gps.longitude = triple(exif, Tag::GPSLongitude);
    gps.longitude_ref = text(exif, Tag::GPSLongitudeRef);
    gps.altitude = single(exif, Tag::GPSAltitude);
    gps.altitude_ref = byte(exif, Tag::GPSAltitudeRef);
    gps.map_datum = text(exif, Tag::GPSMapDatum);
    gps.h_positioning_error = single(exif, Tag::GPSHPositioningError);
    gps.dop = single(exif, Tag::GPSDOP);
    gps.date_stamp = text(exif, Tag::GPSDateStamp);
    gps.time_stamp = triple(exif, Tag::GPSTimeStamp);
    gps.img_direction = single(exif, Tag::GPSImgDirection);
    gps.img_direction_ref = text(exif, Tag::GPSImgDirectionRef);
    gps.speed = single(exif, Tag::GPSSpeed);
    gps.speed_ref = text(exif, Tag::GPSSpeedRef);
    gps.track = single(exif, Tag::GPSTrack);
    gps.track_ref = text(exif, Tag::GPSTrackRef);
    gps
}

/// The storable location a set of GPS tag values describes.
pub(crate) fn location_from_tags(tags: &ExifGps) -> Option<ExifLocation> {
    let capture = match CaptureGeo::from_exif_with(tags, OPTIONS) {
        Ok(capture) => capture,
        Err(GeoError::Parse {
            kind: ParseErrorKind::NoFix,
            ..
        }) => {
            trace!("EXIF carries no GPS fix");
            return None;
        }
        Err(error) => {
            // Not `debug`: a file that carried GPS tags yet imports without a location must be
            // tellable from one that carried none, after the fact.
            info!(%error, "EXIF GPS position rejected; importing without a location");
            return None;
        }
    };
    let source = capture.fix.source.as_ref();
    for note in source.iter().flat_map(|source| &source.notes) {
        debug!(note = %note, "EXIF GPS conversion note");
    }
    for dropped in &capture.dropped {
        debug!(tag = ?dropped.tag, reason = ?dropped.reason, "EXIF GPS auxiliary tag dropped");
    }
    let coord = capture.fix.coord;
    let fix = match storable(coord) {
        Ok(fix) => fix,
        Err(error) => {
            info!(%error, crs = ?coord.crs(), "EXIF GPS datum not storable; importing without a location");
            return None;
        }
    };
    // An ellipsoidal height is over the fix's own datum ellipsoid. A classic datum's (Tokyo's
    // Bessel) is not the stored WGS-84 one, so that height would be mislabelled: it is dropped.
    let height = coord.height().filter(|height| {
        let stays_on_its_ellipsoid = matches!(coord.crs(), Crs::Wgs84 | Crs::Gcj02 | Crs::Bd09);
        let keep = stays_on_its_ellipsoid || matches!(height, Height::Orthometric(_));
        if !keep {
            debug!(crs = ?coord.crs(), "ellipsoidal height over a classic datum dropped");
        }
        keep
    });
    let gps_capture = GpsCapture {
        alt: height.map(altitude),
        accuracy: capture.fix.accuracy.and_then(|accuracy| {
            accuracy.horizontal().map(|radius| GpsAccuracy {
                m: radius.meters(),
                kind: accuracy_kind(accuracy.kind()),
                unknown: Default::default(),
            })
        }),
        gps_time: capture
            .fix
            .timestamp
            .and_then(|time| jiff::Timestamp::try_from(time).ok())
            .map(|time| time.to_string()),
        direction: capture.direction.map(|bearing| Bearing {
            deg: bearing.degrees(),
            reference: bearing.reference().map(north_reference),
            unknown: Default::default(),
        }),
        datum_ambiguity: source
            .and_then(|source| source.datum_ambiguity)
            .map(datum_ambiguity),
        unknown: Default::default(),
    };
    let location = ExifLocation {
        lat: fix.lat,
        lon: fix.lon,
        datum: fix.datum,
        capture: Some(gps_capture).filter(|capture| !capture.is_empty()),
    };
    trace!(
        from = ?coord.crs(),
        datum = ?location.datum,
        max_error_m = fix.max_error_m,
        capture = location.capture.is_some(),
        "EXIF GPS location read"
    );
    Some(location)
}

fn altitude(height: Height) -> Altitude {
    match height {
        Height::Orthometric(m) => Altitude {
            m,
            reference: HeightReference::Msl,
            unknown: Default::default(),
        },
        Height::Ellipsoidal(m) => Altitude {
            m,
            reference: HeightReference::Ellipsoid,
            unknown: Default::default(),
        },
    }
}

const fn accuracy_kind(kind: GeoAccuracyKind) -> AccuracyKind {
    match kind {
        GeoAccuracyKind::Bound => AccuracyKind::Bound,
        GeoAccuracyKind::OneSigma => AccuracyKind::OneSigma,
        GeoAccuracyKind::Cep50 => AccuracyKind::Cep50,
        GeoAccuracyKind::Unspecified => AccuracyKind::Unspecified,
    }
}

const fn north_reference(reference: GeoNorth) -> NorthReference {
    match reference {
        GeoNorth::True => NorthReference::True,
        GeoNorth::Magnetic => NorthReference::Magnetic,
    }
}

const fn datum_ambiguity(ambiguity: GeoAmbiguity) -> DatumAmbiguity {
    match ambiguity {
        GeoAmbiguity::PossiblyGcj02 => DatumAmbiguity::PossiblyGcj02,
    }
}

/// The rationals of a tag, as stored: `RATIONAL` or `SRATIONAL`.
fn rationals(exif: &Exif, tag: Tag) -> Option<Vec<ExifRational>> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    match &field.value {
        Value::Rational(values) => Some(
            values
                .iter()
                .map(|r| ExifRational::Unsigned(r.num, r.denom))
                .collect(),
        ),
        Value::SRational(values) => Some(
            values
                .iter()
                .map(|r| ExifRational::Signed(r.num, r.denom))
                .collect(),
        ),
        other => {
            trace!(%tag, value = ?other, "EXIF GPS tag is not a rational; read as absent");
            None
        }
    }
}

/// A one-rational tag.
fn single(exif: &Exif, tag: Tag) -> Option<ExifRational> {
    rationals(exif, tag)?.first().copied()
}

/// A three-rational tag (degrees/minutes/seconds, hours/minutes/seconds).
fn triple(exif: &Exif, tag: Tag) -> Option<[ExifRational; 3]> {
    let values = rationals(exif, tag)?;
    if let [a, b, c, ..] = values.as_slice() {
        Some([*a, *b, *c])
    } else {
        trace!(%tag, count = values.len(), "EXIF GPS tag has fewer than 3 rationals; read as absent");
        None
    }
}

/// An `ASCII` tag's first string. NUL padding is left for geocoordinates to clean.
fn text(exif: &Exif, tag: Tag) -> Option<String> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    match &field.value {
        Value::Ascii(values) => values
            .first()
            .map(|raw| String::from_utf8_lossy(raw).into_owned()),
        other => {
            trace!(%tag, value = ?other, "EXIF GPS tag is not ASCII; read as absent");
            None
        }
    }
}

/// A `BYTE` tag's first value.
fn byte(exif: &Exif, tag: Tag) -> Option<u8> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    match &field.value {
        Value::Byte(values) => values.first().copied(),
        other => {
            trace!(%tag, value = ?other, "EXIF GPS tag is not a byte; read as absent");
            None
        }
    }
}

#[cfg(test)]
mod tests;
