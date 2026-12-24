//! The grid an exported location is snapped to: 1,000 m in both axes, at every latitude.
//!
//! [Metadata — Coarse location]: https://docs/design/metadata/privacy/#coarse-location

/// The grid's pitch, in metres.
const PITCH_M: f64 = 1_000.0;
/// Metres in a degree of latitude.
const DEGREE_M: f64 = 111_195.0;

/// The point of the grid nearest to `(lat, lon)`, in the datum they are given in.
pub(super) fn snap(lat: f64, lon: f64) -> (f64, f64) {
    let step = PITCH_M / DEGREE_M;
    let lat = ((lat / step).round() * step).clamp(-90.0, 90.0);
    // Adding zero makes a negative zero positive.
    (lat + 0.0, snap_longitude(lat, lon) + 0.0)
}

/// `lon` on the grid's row at the snapped latitude `lat`.
fn snap_longitude(lat: f64, lon: f64) -> f64 {
    // The step is infinite at a pole, and longer than the row beside one.
    if lat.abs() >= 90.0 {
        return 0.0;
    }
    // `libm` and not the platform's own cosine, so every device snaps to the same bits.
    let step = PITCH_M / (DEGREE_M * libm::cos(lat.to_radians()));
    if step >= 360.0 {
        return 0.0;
    }
    let nearest = (lon / step).round();
    if (nearest * step).abs() > 180.0 {
        (nearest - nearest.signum()) * step
    } else {
        nearest * step
    }
}

#[cfg(test)]
mod tests;
