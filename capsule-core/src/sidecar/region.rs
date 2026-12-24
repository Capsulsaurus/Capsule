//! Labelled image regions — the sidecar's `regions` map (SSoT: [Organization — Labels] and
//! [Metadata — Grouping Convergence]).
//!
//! A region is a circle or rectangle in coordinates normalized to `[0, 1]` over the original's
//! **display orientation** (after EXIF orientation), so it survives every derivative size. Each
//! region has a UUIDv7 and its own labels OR-set. On the wire the map is
//! `Map<UUIDv7, Lww<Option<Region>>>`: a stamped `Some` is a live region, a stamped `None` is a
//! deleted one.
//!
//! # Merge
//!
//! A region register does not merge as a plain [`Lww`]. Two concurrent label edits on one
//! region must both survive ("labels as tags"), and folding label sets into a last-writer-wins
//! value is not associative once a delete sits between them. The register therefore merges as a
//! join-semilattice:
//!
//! - **Delete is final.** A tombstone absorbs every live write, whatever its stamp; between two
//!   tombstones the higher stamp wins. A region id is minted fresh per create, so no create ever
//!   races an earlier delete of the same id — the only write a tombstone overrides is an edit
//!   concurrent with or after the delete.
//! - **Live ⊔ live** takes the shape of the higher stamp (depth in signed history, then device,
//!   then the hash of the shape) and the **union** of the two label OR-sets.
//!
//! - Keys inside a live region that this build does not know are kept from both; inside its shape,
//!   they are part of the shape.
//!
//! Each component is a semilattice, so [`merge_regions`] is commutative, associative and
//! idempotent. A merged register keeps no superseded log: every displaced label survives in the
//! union, and a displaced shape is not a value a user authored alone.
//!
//! [Organization — Labels]: https://docs/design/organization/#labels
//! [Metadata — Grouping Convergence]: https://docs/design/metadata/#grouping-convergence-requirement

use std::cmp::Ordering;
use std::collections::BTreeMap;

use ciborium::value::Value;
use serde::de::Error as _;
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use uuid::Uuid;

use crate::cbor::{self, OpenMap, OpenValue, Unknown};
use crate::crypto::hash::{Hash32, hash_bytes};
use crate::metadata::crdt::{Lww, OrSet, Stamp, Stamped};

/// The sidecar's region map: region id (UUIDv7) to its register.
pub type Regions = BTreeMap<Uuid, Lww<Option<Region>>>;

/// A region's outline, in coordinates normalized to `[0, 1]` over the display orientation.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum RegionShape {
    /// A circle centred at `(cx, cy)` (fractions of width / height) with radius `r`, a fraction
    /// of the image's shorter side, `min(width, height)`, so it is round on any aspect ratio
    /// and `r = 0.5` centred is the inscribed circle.
    Circle {
        /// Centre, horizontal.
        cx: f32,
        /// Centre, vertical.
        cy: f32,
        /// Radius.
        r: f32,
    },
    /// A rectangle with top-left `(x, y)`, width `w` and height `h`.
    Rect {
        /// Left edge.
        x: f32,
        /// Top edge.
        y: f32,
        /// Width.
        w: f32,
        /// Height.
        h: f32,
    },
}

/// Why a region shape was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RegionError {
    /// A coordinate is not a finite number in `[0, 1]`.
    #[error("region coordinate out of range [0, 1]")]
    OutOfRange,
    /// A radius, width or height is zero.
    #[error("region has no area")]
    Empty,
    /// A rectangle extends past the right or bottom edge, or a circle past an edge.
    #[error("region extends past the image edge")]
    PastEdge,
}

impl RegionShape {
    /// Check the normalized-coordinate contract: every value finite and in `[0, 1]`, a positive
    /// extent, and the shape wholly inside the image. A circle spans exactly `r` of the shorter
    /// axis, and the shape does not record which axis that is, so it must fit `r` from its
    /// centre on both: on the longer axis it spans less.
    ///
    /// # Errors
    ///
    /// The [`RegionError`] naming the first violated rule.
    pub fn validate(&self) -> Result<(), RegionError> {
        let unit = |v: f32| v.is_finite() && (0.0..=1.0).contains(&v);
        match *self {
            Self::Circle { cx, cy, r } => {
                if ![cx, cy, r].into_iter().all(unit) {
                    return Err(RegionError::OutOfRange);
                }
                if r <= 0.0 {
                    return Err(RegionError::Empty);
                }
                if cx < r || cy < r || cx + r > 1.0 || cy + r > 1.0 {
                    return Err(RegionError::PastEdge);
                }
            }
            Self::Rect { x, y, w, h } => {
                if ![x, y, w, h].into_iter().all(unit) {
                    return Err(RegionError::OutOfRange);
                }
                if w <= 0.0 || h <= 0.0 {
                    return Err(RegionError::Empty);
                }
                if x + w > 1.0 || y + h > 1.0 {
                    return Err(RegionError::PastEdge);
                }
            }
        }
        Ok(())
    }
}

/// One labelled region of an image.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Region {
    /// The outline.
    pub shape: RegionShape,
    /// Keys inside the outline that this build does not know, beside its coordinates on the wire.
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub shape_unknown: Unknown,
    /// The region's labels.
    pub labels: OrSet<String>,
    /// Keys inside this value that this build does not know.
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

/// The coordinates each shape has, under its name.
const CIRCLE_KEYS: [&str; 3] = ["cx", "cy", "r"];
/// See [`CIRCLE_KEYS`].
const RECT_KEYS: [&str; 4] = ["x", "y", "w", "h"];

/// A shape with its unknown keys, as one value.
struct Outline {
    shape: RegionShape,
    unknown: Unknown,
}

impl Serialize for Outline {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut shape = Value::serialized(&self.shape).map_err(S::Error::custom)?;
        if let Value::Map(kinds) = &mut shape
            && let [(_, Value::Map(coordinates))] = kinds.as_mut_slice()
        {
            let unknown = self.unknown.iter();
            coordinates.extend(unknown.map(|(k, v)| (Value::Text(k.clone()), v.clone())));
        }
        shape.serialize(s)
    }
}

impl<'de> Deserialize<'de> for Outline {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let refused = || D::Error::custom("a region shape is a circle or a rect, and one of them");
        let Value::Map(kinds) = Value::deserialize(d)? else {
            return Err(refused());
        };
        let Ok([(Value::Text(kind), Value::Map(coordinates))]) =
            <[(Value, Value); 1]>::try_from(kinds)
        else {
            return Err(refused());
        };
        let keys = match kind.as_str() {
            "circle" => CIRCLE_KEYS.as_slice(),
            "rect" => RECT_KEYS.as_slice(),
            _ => return Err(refused()),
        };
        let mut unknown = BTreeMap::new();
        let mut known = Vec::new();
        for (key, value) in coordinates {
            match key {
                Value::Text(key) if !keys.contains(&key.as_str()) => {
                    if unknown.insert(key.clone(), value).is_some() {
                        return Err(D::Error::custom(format!("duplicate {kind} field {key}")));
                    }
                }
                key => known.push((key, value)),
            }
        }
        let shape = Value::Map(vec![(Value::Text(kind), Value::Map(known))]);
        Ok(Self {
            shape: shape.deserialized().map_err(D::Error::custom)?,
            unknown: Unknown::try_from(unknown).map_err(D::Error::custom)?,
        })
    }
}

impl Serialize for Region {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Encoded<'a> {
            shape: Outline,
            labels: &'a OrSet<String>,
            #[serde(flatten)]
            unknown: &'a Unknown,
        }
        Encoded {
            shape: self.outline(),
            labels: &self.labels,
            unknown: &self.unknown,
        }
        .serialize(s)
    }
}

impl<'de> Deserialize<'de> for Region {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut map = OpenMap::deserialize_record("Region", &["shape", "labels"], d)?;
        let outline: Outline = map.take::<_, D::Error>("shape")?;
        Ok(Self {
            shape: outline.shape,
            shape_unknown: outline.unknown,
            labels: map.take::<_, D::Error>("labels")?,
            unknown: map.into_nested_unknown()?,
        })
    }
}

impl OpenValue for Region {
    fn carry(&mut self, replaced: &Self) {
        self.shape_unknown.carry(&replaced.shape_unknown);
        self.labels.carry(&replaced.labels);
        self.unknown.carry(&replaced.unknown);
    }

    fn forget_unknown(&mut self) -> usize {
        self.shape_unknown.forget() + self.labels.forget_unknown() + self.unknown.forget()
    }
}

impl Region {
    /// A region with no labels yet.
    pub fn new(shape: RegionShape) -> Self {
        Self {
            shape,
            shape_unknown: Unknown::default(),
            labels: OrSet::new(),
            unknown: Unknown::default(),
        }
    }

    fn outline(&self) -> Outline {
        Outline {
            shape: self.shape,
            unknown: self.shape_unknown.clone(),
        }
    }

    /// The hash of the shape as it is encoded, the keys in it this build does not know included.
    fn shape_hash(&self) -> Hash32 {
        hash_bytes(&cbor::to_canonical_vec(&self.outline()).expect("a region shape serializes"))
    }
}

/// The order between two writes that both delete or both keep a region: depth, then device, then
/// the hash of the shape, not of the labels, which merge. The time and the keys beside it that this
/// build does not know come last, so that one write with two of them has one winner; they decide
/// nothing between two writes.
fn later(a: &Stamped<Option<Region>>, b: &Stamped<Option<Region>>) -> Ordering {
    fn key(write: &Stamped<Option<Region>>) -> (u64, Uuid, Option<Hash32>, &str, &Unknown) {
        let shape = write.value.as_ref().map(Region::shape_hash);
        let ts = write.ts.as_str();
        (write.depth, write.by, shape, ts, &write.unknown)
    }
    key(a).cmp(&key(b))
}

/// Merge two writes to one region register into their join (see the module docs).
fn join(a: &Stamped<Option<Region>>, b: &Stamped<Option<Region>>) -> Stamped<Option<Region>> {
    let winner = match (&a.value, &b.value) {
        // A tombstone absorbs a live write.
        (None, Some(_)) => a,
        (Some(_), None) => b,
        _ if later(a, b) == Ordering::Less => b,
        _ => a,
    };
    let mut joined = winner.clone();
    if let (Some(region), Some(ra), Some(rb)) = (&mut joined.value, &a.value, &b.value) {
        region.labels = ra.labels.clone();
        region.labels.merge(&rb.labels);
        region.unknown = ra.unknown.clone();
        region.unknown.merge(&rb.unknown);
    }
    joined
}

/// Merge two registers for one region id. A never-written register is the identity.
pub fn merge_region_register(
    a: &Lww<Option<Region>>,
    b: &Lww<Option<Region>>,
) -> Lww<Option<Region>> {
    let written = |register: &Lww<Option<Region>>| register.current.clone().filter(Stamped::parses);
    let current = match (written(a), written(b)) {
        (None, None) => None,
        (Some(x), None) | (None, Some(x)) => Some(x),
        (Some(x), Some(y)) => Some(join(&x, &y)),
    };
    let mut unknown = a.unknown.clone();
    unknown.merge(&b.unknown);
    Lww {
        current,
        superseded: Vec::new(),
        unknown,
    }
}

/// Merge `other`'s region map into `local`: the union of region ids, each register merged by
/// [`merge_region_register`]. Commutative, associative and idempotent.
pub fn merge_regions(local: &mut Regions, other: &Regions) {
    for (id, theirs) in other {
        let merged = match local.get(id) {
            Some(ours) => merge_region_register(ours, theirs),
            None => merge_region_register(&Lww::new(), theirs),
        };
        local.insert(*id, merged);
    }
}

/// Write `value` into a region register as a new local write: the register's current value
/// becomes `value` at `stamp`, and nothing is logged as superseded — a local edit already folded
/// the prior state into `value`. The keys in the prior state that this build does not know are
/// kept, as [`Lww::set`] keeps them.
pub fn write_region(register: &mut Lww<Option<Region>>, mut value: Option<Region>, stamp: Stamp) {
    if let Some(replaced) = register.get() {
        value.carry(replaced);
    }
    register.current = Some(stamp.on(value));
    register.superseded.clear();
}

/// After [`merge_regions`] joined `mine` into `merged`: write `device`'s own shape of a region
/// again at `depth`, where it was made after `fork` and the merge displaced it. A delete stands.
pub(crate) fn write_regions_again(
    merged: &mut Regions,
    mine: &Regions,
    device: Uuid,
    fork: u64,
    depth: u64,
) {
    for (id, ours) in mine {
        let Some(Stamped {
            value: Some(region),
            depth: at,
            by,
            ts,
            ..
        }) = &ours.current
        else {
            continue;
        };
        if *by != device || *at <= fork {
            continue;
        }
        let Some(register) = merged.get_mut(id) else {
            continue;
        };
        if let Some(current) = live_region(register)
            && current.shape_hash() != region.shape_hash()
        {
            // The join holds the labels and the unknown keys of both. The shape is mine alone.
            let again = Region {
                shape: region.shape,
                shape_unknown: region.shape_unknown.clone(),
                ..current.clone()
            };
            write_region(register, Some(again), Stamp::new(depth, ts.clone(), device));
        }
    }
}

/// The live region a register holds, if it is neither unwritten nor deleted.
pub fn live_region(register: &Lww<Option<Region>>) -> Option<&Region> {
    register.get().and_then(Option::as_ref)
}

#[cfg(test)]
mod tests;
