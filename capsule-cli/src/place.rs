//! Places as command-line values: `--near LAT,LON,DIST` and `--bbox S,W,N,E`, both in WGS-84.

use capsule_core::domain::{GeoBox, GeoDisc};

use crate::edit::parse_coordinate;

/// `N` comma-separated parts, spelled as `form` says.
fn parts<'a, const N: usize>(text: &'a str, form: &str) -> Result<[&'a str; N], String> {
    let parts: Vec<&str> = text.split(',').map(str::trim).collect();
    parts
        .try_into()
        .map_err(|_| format!("expected {form}, {N} values separated by commas"))
}

/// Parse `LAT,LON,DIST`: a point in degrees and a radius in metres, or with an `m` or `km` suffix.
///
/// # Errors
///
/// Not three values, not a point on Earth, or a radius outside 1 m to 20,000 km.
pub fn parse_near(text: &str) -> Result<GeoDisc, String> {
    let [lat, lon, distance] = parts(text, "LAT,LON,DIST")?;
    let (number, metres_per_unit) = if let Some(km) = distance.strip_suffix("km") {
        (km, 1_000.0)
    } else {
        (distance.strip_suffix('m').unwrap_or(distance), 1.0)
    };
    let radius = parse_coordinate(number)
        .map_err(|_| format!("{distance:?} is not a distance, such as 500, 500m or 5km"))?;
    GeoDisc::new(
        parse_coordinate(lat)?,
        parse_coordinate(lon)?,
        radius * metres_per_unit,
    )
    .map_err(|e| e.to_string())
}

/// Parse `S,W,N,E`, the edges of a box in degrees. West greater than east crosses the
/// antimeridian.
///
/// # Errors
///
/// Not four numbers, an edge out of range, or south north of north.
pub fn parse_bbox(text: &str) -> Result<GeoBox, String> {
    let [south, west, north, east] = parts(text, "S,W,N,E")?;
    GeoBox::new(
        parse_coordinate(south)?,
        parse_coordinate(west)?,
        parse_coordinate(north)?,
        parse_coordinate(east)?,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;
