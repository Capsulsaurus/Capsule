//! Where an asset was taken, in the one form every client can grid and measure
//! (SSoT: [Places — The Location Index] and [Smart Albums], rule E4).
//!
//! A stored fix keeps the datum it was given ([`GpsDatum`]). Comparing two of them needs one
//! datum, so a fix is normalized to WGS-84 here, gridded into a [`LocationCell`], and tested
//! against a [`GeoBox`] or a [`GeoDisc`]. The arithmetic is `geocoordinates`', which goes through
//! pure-Rust `libm`: every target assigns a location to the same cell, bit for bit.
//!
//! The cells make an index possible without changing an answer. [`GeoBox::cell_ranges`] names the
//! cells that may hold a match, as integer ranges a B-tree can scan, and never misses one;
//! [`GeoBox::contains`] and [`GeoDisc::contains`] decide.
//!
//! [Places — The Location Index]: https://docs/design/places/#the-location-index
//! [Smart Albums]: https://docs/design/organization/smart-albums/

use std::ops::RangeInclusive;

use geocoordinates::china::Gcj02;
use geocoordinates::geodesy::{GeoBounds, geodesic_distance};
use geocoordinates::map::Tile;
use geocoordinates::{Coordinate, Crs, Length};

use super::GpsDatum;

/// The most ranges [`GeoBox::cell_ranges`] returns. More ranges fit a box more tightly but cost a
/// seek each; the exact test drops what a looser fit lets in.
const MAX_RANGES: usize = 64;

/// The radii a [`GeoDisc`] takes, in metres: 1 m to 20,000 km, half the Earth's girth.
const RADIUS_METRES: RangeInclusive<f64> = 1.0..=20_000_000.0;

/// Why a location, box or disc was refused.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum LocationError {
    /// A coordinate is not finite or out of range, or a box's south lies north of its north.
    #[error("invalid location: {0}")]
    Invalid(#[from] geocoordinates::Error),
    /// The radius is not finite or outside 1 m to 20,000 km.
    #[error("a radius must be between 1 m and 20,000 km, not {0} m")]
    Radius(f64),
}

/// A location normalized to WGS-84.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Wgs84Location {
    point: Coordinate,
    approximate: bool,
}

impl Wgs84Location {
    /// Normalize a stored fix. WGS-84 passes through bit for bit; GCJ-02 has no exact inverse, so
    /// its result is [approximate](Self::approximate), though identical on every device.
    ///
    /// # Errors
    ///
    /// [`LocationError::Invalid`] for a coordinate that is not finite or out of range.
    pub fn normalize(lat: f64, lon: f64, datum: GpsDatum) -> Result<Self, LocationError> {
        Ok(match datum {
            GpsDatum::Wgs84 => Self {
                point: Coordinate::wgs84(lat, lon)?,
                approximate: false,
            },
            GpsDatum::Gcj02 => Self {
                point: Gcj02::new(lat, lon)?
                    .to_wgs84_refined()
                    .into_inner()
                    .to_coordinate(),
                approximate: true,
            },
        })
    }

    /// Latitude, in WGS-84 degrees.
    #[must_use]
    pub fn lat(self) -> f64 {
        self.point.lat()
    }

    /// Longitude, in WGS-84 degrees.
    #[must_use]
    pub fn lon(self) -> f64 {
        self.point.lon()
    }

    /// Whether normalizing lost precision: the fix was stored in GCJ-02.
    #[must_use]
    pub fn approximate(self) -> bool {
        self.approximate
    }

    /// The leaf cell this location falls in.
    #[must_use]
    pub fn cell(self) -> LocationCell {
        LocationCell::at(self.point)
    }
}

/// A leaf cell of the Places grid: a Web Mercator tile at level [`LEVEL`](Self::LEVEL), about
/// 153 m across at the equator, addressed by its Z-order integer.
///
/// Every cell of a coarser tile is one contiguous integer range. A latitude beyond the Mercator
/// limit takes the edge row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocationCell(u64);

impl LocationCell {
    /// The leaf level.
    pub const LEVEL: u8 = 18;

    fn at(point: Coordinate) -> Self {
        let (x, y) = column_row(point);
        Self(interleave(x, y))
    }

    /// The Z-order integer, below 2³⁶: bit `2i` is bit `i` of the column, bit `2i + 1` of the row.
    #[must_use]
    pub const fn id(self) -> u64 {
        self.0
    }
}

impl LocationCell {
    /// The tile at `level` this cell is in; `None` below the leaf level.
    #[must_use]
    pub const fn at_level(self, level: u8) -> Option<GridCell> {
        if level > Self::LEVEL {
            return None;
        }
        GridCell::new(level, self.0 >> (2 * (Self::LEVEL - level)))
    }
}

/// A tile of the Places grid at any level down to the leaf, addressed by its Z-order integer at
/// that level. Place names are resolved over these ([Places — Place Names]).
///
/// [Places — Place Names]: https://docs/design/places/#place-names
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GridCell {
    level: u8,
    id: u64,
}

/// The level and no id: a cell says where a photo was taken, and `Debug` output reaches logs.
impl std::fmt::Debug for GridCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GridCell(level {}, redacted)", self.level)
    }
}

impl GridCell {
    /// The tile at `level` with this Z-order integer. `None` below the leaf level, or for an id
    /// the level does not have.
    #[must_use]
    pub const fn new(level: u8, id: u64) -> Option<Self> {
        if level > LocationCell::LEVEL || id >> (2 * level) != 0 {
            return None;
        }
        Some(Self { level, id })
    }

    /// The level, 0 (the whole world) to [`LocationCell::LEVEL`].
    #[must_use]
    pub const fn level(self) -> u8 {
        self.level
    }

    /// The Z-order integer at [`level`](Self::level).
    #[must_use]
    pub const fn id(self) -> u64 {
        self.id
    }

    /// The four tiles one level down; `None` for a leaf.
    #[must_use]
    pub fn children(self) -> Option<[Self; 4]> {
        (self.level < LocationCell::LEVEL).then(|| {
            [0, 1, 2, 3].map(|quarter| Self {
                level: self.level + 1,
                id: self.id << 2 | quarter,
            })
        })
    }

    /// The [`LocationCell::id`]s inside this tile, one contiguous range.
    #[must_use]
    pub const fn leaves(self) -> RangeInclusive<u64> {
        let shift = 2 * (LocationCell::LEVEL - self.level);
        self.id << shift..=((self.id + 1) << shift) - 1
    }

    /// The WGS-84 box every location in this tile lies in, or `None` for a tile of the first or
    /// last row: those also hold every location beyond the Mercator limit, up to the pole.
    #[must_use]
    pub fn bounds(self) -> Option<GeoBox> {
        let (x, y) = deinterleave(self.id);
        if y == 0 || y == (1 << self.level) - 1 {
            return None;
        }
        let tile = Tile::new(self.level, x, y).expect("a Z-order id of the level names a tile");
        Some(GeoBox(tile.bounds(Crs::Wgs84)))
    }
}

/// The leaf column and row of `point`.
fn column_row(point: Coordinate) -> (u32, u32) {
    let tile = Tile::from_coordinate(point, LocationCell::LEVEL)
        .expect("the leaf level is below the deepest tile zoom");
    (tile.x(), tile.y())
}

fn interleave(x: u32, y: u32) -> u64 {
    (0..LocationCell::LEVEL).fold(0, |id, bit| {
        id | u64::from(x >> bit & 1) << (2 * bit) | u64::from(y >> bit & 1) << (2 * bit + 1)
    })
}

/// The column and row a Z-order integer interleaves: [`interleave`]'s inverse.
fn deinterleave(id: u64) -> (u32, u32) {
    (0..LocationCell::LEVEL).fold((0, 0), |(x, y), bit| {
        (
            x | ((id >> (2 * bit) & 1) as u32) << bit,
            y | ((id >> (2 * bit + 1) & 1) as u32) << bit,
        )
    })
}

/// A WGS-84 box with inclusive edges. West greater than east crosses the antimeridian.
#[derive(Clone, Copy, PartialEq)]
pub struct GeoBox(GeoBounds);

/// No edges: a search area says where the user lives, and `Debug` output reaches logs.
impl std::fmt::Debug for GeoBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GeoBox(redacted)")
    }
}

impl GeoBox {
    /// The box between these edges, in degrees.
    ///
    /// # Errors
    ///
    /// [`LocationError::Invalid`] when an edge is not finite or out of range, or south lies north
    /// of north.
    pub fn new(south: f64, west: f64, north: f64, east: f64) -> Result<Self, LocationError> {
        Ok(Self(GeoBounds::from_corners(
            Coordinate::wgs84(south, west)?,
            Coordinate::wgs84(north, east)?,
        )?))
    }

    /// The edges in degrees: south, west, north, east. They say where the user has been, so they
    /// never reach a log.
    #[must_use]
    pub const fn edges(self) -> [f64; 4] {
        [self.0.south(), self.0.west(), self.0.north(), self.0.east()]
    }

    /// Whether `location` is in the box. Longitudes 180 and -180 are one meridian, and a pole is
    /// one point whatever its longitude.
    #[must_use]
    pub fn contains(self, location: Wgs84Location) -> bool {
        self.0
            .contains(location.point)
            .expect("both sides are WGS-84")
    }

    /// The cells that may hold a location in the box: ascending, disjoint ranges of
    /// [`LocationCell::id`], at most 64. A superset, so a match is confirmed with
    /// [`contains`](Self::contains); never missing a cell that holds one.
    #[must_use]
    pub fn cell_ranges(self) -> Vec<RangeInclusive<u64>> {
        ranges_covering(&self.cell_rects())
    }

    /// The box as rectangles of leaf cells.
    fn cell_rects(self) -> Vec<CellRect> {
        const LAST: u32 = (1 << LocationCell::LEVEL) - 1;
        let bounds = self.0;
        let corner = |lat, lon| {
            column_row(Coordinate::wgs84(lat, lon).expect("a box's edges are valid coordinates"))
        };
        let (west, top) = corner(bounds.north(), bounds.west());
        let (east, bottom) = corner(bounds.south(), bounds.east());
        // `libm`'s sine and logarithm are not proven monotonic to the last bit, so a point a hair
        // inside an edge could round into the next row. One spare row on each side rules it out.
        let rows = (top.saturating_sub(1), (bottom + 1).min(LAST));
        let rect = |x0, x1| CellRect {
            x: (x0, x1),
            y: rows,
        };

        let mut rects = if bounds.crosses_antimeridian() {
            vec![rect(west, LAST), rect(0, east)]
        } else {
            vec![rect(west, east)]
        };
        // Longitude 180 is stored in the last column and -180 in the first, yet they are one
        // meridian: a box that touches either must look in both.
        if bounds.west().abs() >= 180.0 || bounds.east().abs() >= 180.0 {
            rects.extend([rect(0, 0), rect(LAST, LAST)]);
        }
        // A pole is in the box at any longitude, so its whole edge row is.
        if bounds.north() >= 90.0 {
            rects.push(CellRect {
                x: (0, LAST),
                y: (0, 0),
            });
        }
        if bounds.south() <= -90.0 {
            rects.push(CellRect {
                x: (0, LAST),
                y: (LAST, LAST),
            });
        }
        rects
    }
}

/// Every location within a geodesic distance of a WGS-84 point, on the WGS-84 ellipsoid.
#[derive(Clone, Copy, PartialEq)]
pub struct GeoDisc {
    centre: Coordinate,
    radius: Length,
}

/// No centre, for the reason [`GeoBox`] prints no edges.
impl std::fmt::Debug for GeoDisc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GeoDisc(redacted)")
    }
}

impl GeoDisc {
    /// The disc of `radius_m` metres around a point in degrees.
    ///
    /// # Errors
    ///
    /// [`LocationError::Invalid`] for an invalid point, [`LocationError::Radius`] for a radius
    /// outside 1 m to 20,000 km.
    pub fn new(lat: f64, lon: f64, radius_m: f64) -> Result<Self, LocationError> {
        let centre = Coordinate::wgs84(lat, lon)?;
        if !RADIUS_METRES.contains(&radius_m) {
            return Err(LocationError::Radius(radius_m));
        }
        Ok(Self {
            centre,
            radius: Length::from_meters(radius_m),
        })
    }

    /// The centre's latitude and longitude in degrees, and the radius in metres. Like a box's
    /// edges, they never reach a log.
    #[must_use]
    pub fn parts(self) -> [f64; 3] {
        [self.centre.lat(), self.centre.lon(), self.radius.meters()]
    }

    /// Whether `location` is at most the radius away.
    #[must_use]
    pub fn contains(self, location: Wgs84Location) -> bool {
        let distance =
            geodesic_distance(self.centre, location.point).expect("both sides are WGS-84");
        distance.meters() <= self.radius.meters()
    }

    /// A box holding the whole disc.
    #[must_use]
    pub fn bounding_box(self) -> GeoBox {
        GeoBox(
            GeoBounds::from_corners(self.centre, self.centre)
                .and_then(|point| point.expand_by(self.radius))
                .expect("a valid WGS-84 point and radius have a bounding box"),
        )
    }
}

/// A rectangle of leaf cells, both ends of each axis inclusive.
#[derive(Debug, Clone, Copy)]
struct CellRect {
    x: (u32, u32),
    y: (u32, u32),
}

/// A quadtree node: the tile at `level` whose leaf cells are one Z-order range.
#[derive(Debug, Clone, Copy)]
struct Node {
    level: u8,
    x: u32,
    y: u32,
}

impl Node {
    /// This node's leaf columns and rows.
    fn rect(self) -> CellRect {
        let shift = LocationCell::LEVEL - self.level;
        let span = |at: u32| (at << shift, ((at + 1) << shift) - 1);
        CellRect {
            x: span(self.x),
            y: span(self.y),
        }
    }

    fn range(self) -> RangeInclusive<u64> {
        let shift = 2 * (LocationCell::LEVEL - self.level);
        let id = interleave(self.x, self.y);
        id << shift..=((id + 1) << shift) - 1
    }

    fn children(self) -> [Self; 4] {
        [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(dx, dy)| Self {
            level: self.level + 1,
            x: self.x << 1 | dx,
            y: self.y << 1 | dy,
        })
    }
}

impl CellRect {
    fn holds(self, inner: Self) -> bool {
        self.x.0 <= inner.x.0
            && inner.x.1 <= self.x.1
            && self.y.0 <= inner.y.0
            && inner.y.1 <= self.y.1
    }

    fn meets(self, other: Self) -> bool {
        self.x.0 <= other.x.1
            && other.x.0 <= self.x.1
            && self.y.0 <= other.y.1
            && other.y.0 <= self.y.1
    }
}

/// At most [`MAX_RANGES`] ascending, disjoint Z-order ranges holding every cell of `rects`.
///
/// Descends the quadtree a level at a time, keeping nodes inside a rectangle and splitting those
/// on an edge, until another level would exceed the budget. Edge nodes are then taken whole.
fn ranges_covering(rects: &[CellRect]) -> Vec<RangeInclusive<u64>> {
    let mut inside: Vec<Node> = Vec::new();
    let mut edge = vec![Node {
        level: 0,
        x: 0,
        y: 0,
    }];
    while edge.first().is_some_and(|n| n.level < LocationCell::LEVEL) {
        let (whole, split): (Vec<Node>, Vec<Node>) = edge
            .iter()
            .flat_map(|node| node.children())
            .filter(|node| rects.iter().any(|r| r.meets(node.rect())))
            .partition(|node| rects.iter().any(|r| r.holds(node.rect())));
        if inside.len() + whole.len() + split.len() > MAX_RANGES {
            break;
        }
        inside.extend(whole);
        edge = split;
    }

    let mut ranges: Vec<_> = inside.into_iter().chain(edge).map(Node::range).collect();
    ranges.sort_by_key(|r| *r.start());
    let mut merged: Vec<RangeInclusive<u64>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if *last.end() + 1 == *range.start() => {
                *last = *last.start()..=*range.end();
            }
            _ => merged.push(range),
        }
    }
    merged
}

#[cfg(test)]
mod tests;
