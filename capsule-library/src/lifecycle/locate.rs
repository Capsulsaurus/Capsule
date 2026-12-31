//! Finding assets by where they were taken, through the location index
//! (SSoT: design/places § The Location Index).

use std::collections::HashSet;
use std::ops::RangeInclusive;

use capsule_core::domain::{GeoBox, GeoDisc, GpsDatum, Wgs84Location};
use uuid::Uuid;

use super::{LifecycleError, Result, Workspace, asset_is_deleted};
use crate::db::{DatabaseDriver, LocationRow};

/// Where to look: in a box, in a disc, or in both at once.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LocationQuery {
    /// Inside the box.
    Within(GeoBox),
    /// Inside the disc.
    Near(GeoDisc),
    /// Inside the box and the disc.
    Both(GeoBox, GeoDisc),
}

impl LocationQuery {
    /// The query for whichever of the two filters is given; `None` when neither is.
    #[must_use]
    pub fn new(within: Option<GeoBox>, near: Option<GeoDisc>) -> Option<Self> {
        match (within, near) {
            (Some(area), Some(disc)) => Some(Self::Both(area, disc)),
            (Some(area), None) => Some(Self::Within(area)),
            (None, Some(disc)) => Some(Self::Near(disc)),
            (None, None) => None,
        }
    }

    fn contains(self, at: Wgs84Location) -> bool {
        match self {
            Self::Within(area) => area.contains(at),
            Self::Near(disc) => disc.contains(at),
            Self::Both(area, disc) => area.contains(at) && disc.contains(at),
        }
    }

    /// Cell ranges every match falls in. With both filters, those of whichever is tighter; the
    /// exact test applies the other.
    fn cell_ranges(self) -> Vec<RangeInclusive<u64>> {
        let disc_ranges = |disc: GeoDisc| disc.bounding_box().cell_ranges();
        let cells = |ranges: &[RangeInclusive<u64>]| -> u64 {
            ranges.iter().map(|r| r.end() - r.start() + 1).sum()
        };
        match self {
            Self::Within(area) => area.cell_ranges(),
            Self::Near(disc) => disc_ranges(disc),
            Self::Both(area, disc) => {
                let (within, near) = (area.cell_ranges(), disc_ranges(disc));
                if cells(&within) < cells(&near) {
                    within
                } else {
                    near
                }
            }
        }
    }

    /// The matches in `db`'s location index.
    pub(super) fn run(self, db: &DatabaseDriver) -> rusqlite::Result<HashSet<Uuid>> {
        let ranges = self.cell_ranges();
        let candidates = db.locations_in(&ranges)?;
        let considered = candidates.len();
        let found: HashSet<Uuid> = candidates
            .into_iter()
            .filter(|&(_, lat, lon)| {
                // Index rows are WGS-84 and were valid when written.
                Wgs84Location::normalize(lat, lon, GpsDatum::Wgs84)
                    .is_ok_and(|at| self.contains(at))
            })
            .map(|(id, ..)| id)
            .collect();
        // Counts only: a coordinate says where the user lives.
        tracing::debug!(
            ranges = ranges.len(),
            considered,
            found = found.len(),
            "location query"
        );
        Ok(found)
    }
}

impl Workspace {
    /// The live, not-hidden assets whose effective location matches `query`: exactly those
    /// `GpsTerm::{Within, Near}` match, found without reading the others.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Db`] when the catalog cannot be read.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn assets_at(&self, query: LocationQuery) -> Result<HashSet<Uuid>> {
        query
            .run(&self.library.db)
            .map_err(|e| LifecycleError::Db(e.to_string()))
    }

    /// Bring the location index in line with the sidecars: after the upgrade that created it
    /// empty, a rebuild that was interrupted, or a crash between a sidecar's rename and the
    /// catalog write that follows it.
    ///
    /// Rows are compared, not counted, because that crash leaves a stale row and the right
    /// number of them. A failure is a `warn`, never a failed open: the sidecars are intact and
    /// the next open retries.
    #[tracing::instrument(skip_all, fields(root = %self.root.display()))]
    pub(super) fn reconcile_locations(&self) {
        let db = &self.library.db;
        let repaired = db.location_rows().and_then(|mut stored| {
            let stale: Vec<(Uuid, LocationRow)> = self
                .assets
                .iter()
                .filter_map(|(id, asset)| {
                    let row = LocationRow::project(
                        &asset.sidecar,
                        asset_is_deleted(asset) || self.counts_as_hidden(asset),
                    )?;
                    (stored.remove(id) != Some(row.columns())).then_some((*id, row))
                })
                .collect();
            // What is left names no asset that has a place.
            let surplus = stored;
            if stale.is_empty() && surplus.is_empty() {
                tracing::debug!("reconcile: the location index matches the sidecars");
                return Ok(());
            }
            db.with_transaction(|| {
                surplus
                    .keys()
                    .try_for_each(|id| db.replace_location(id, None))?;
                stale
                    .iter()
                    .try_for_each(|(id, row)| db.replace_location(id, Some(row)))
            })?;
            tracing::info!(
                written = stale.len(),
                removed = surplus.len(),
                "reconcile: location index repaired from the sidecars"
            );
            Ok(())
        });
        if let Err(e) = repaired {
            tracing::warn!(
                error = %e,
                "reconcile: repairing the location index failed; the next open retries"
            );
        }
    }
}

#[cfg(test)]
mod tests;
