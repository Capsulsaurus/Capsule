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
//! Each component is a semilattice, so [`merge_regions`] is commutative, associative and
//! idempotent. A merged register keeps no superseded log: every displaced label survives in the
//! union, and a displaced shape is not a value a user authored alone.
//!
//! [Organization — Labels]: https://docs/design/organization/#labels
//! [Metadata — Grouping Convergence]: https://docs/design/metadata/#grouping-convergence-requirement

use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::cbor;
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

    fn hash(&self) -> Hash32 {
        hash_bytes(&cbor::to_canonical_vec(self).expect("a region shape serializes"))
    }
}

/// One labelled region of an image.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Region {
    /// The outline.
    pub shape: RegionShape,
    /// The region's labels.
    pub labels: OrSet<String>,
}

impl Region {
    /// A region with no labels yet.
    pub fn new(shape: RegionShape) -> Self {
        Self {
            shape,
            labels: OrSet::new(),
        }
    }
}

/// The order between two writes that both delete or both keep a region: depth, then device, then
/// the hash of the shape, not of the labels, which merge. The time comes last, so that one write with two times has one
/// winner; it decides nothing between two writes.
fn later(a: &Stamped<Option<Region>>, b: &Stamped<Option<Region>>) -> Ordering {
    fn key(write: &Stamped<Option<Region>>) -> (u64, Uuid, Option<Hash32>, &str) {
        let shape = write.value.as_ref().map(|r| r.shape.hash());
        (write.depth, write.by, shape, write.ts.as_str())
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
    Lww {
        current,
        superseded: Vec::new(),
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
/// the prior state into `value`.
pub fn write_region(register: &mut Lww<Option<Region>>, value: Option<Region>, stamp: Stamp) {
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
            && current.shape != region.shape
        {
            let again = Region {
                shape: region.shape,
                labels: current.labels.clone(),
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
