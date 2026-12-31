//! The location index: `asset_locations`, one row per asset a place query may return
//! (SSoT: design/places § The Location Index).
//!
//! The rows are derived from the signed sidecars by [`LocationRow::project`], the one projection
//! every writer uses, in the transaction that writes the asset's own row. They never leave the
//! device, and no coordinate is ever logged.

use std::collections::HashMap;
use std::ops::RangeInclusive;

use capsule_core::domain::{GpsDatum, Wgs84Location};
use capsule_core::sidecar::sidecar_v1::SidecarV1;
use rusqlite::{OptionalExtension as _, params};
use uuid::Uuid;

use crate::db::DatabaseDriver;

/// A stored row without its id: cell, latitude, longitude, approximate, capture time.
pub(crate) type LocationColumns = (i64, f64, f64, bool, i64);

/// One asset's row in the location index.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocationRow {
    /// The effective location, in WGS-84.
    pub location: Wgs84Location,
    /// The effective capture time, in Unix seconds; the epoch when it does not parse, as in the
    /// asset's own row.
    pub capture_utc: i64,
}

impl LocationRow {
    /// The row `sidecar` has in the index: `None` for an asset that is trashed or hidden, so a
    /// place query can never show it, or that has no location to place. `is_kept_out` is of one in the
    /// trash or in a hidden stack.
    #[must_use]
    pub fn project(sidecar: &SidecarV1, is_kept_out: bool) -> Option<Self> {
        if is_kept_out || sidecar.hidden.get().copied().unwrap_or(false) {
            return None;
        }
        Some(Self {
            location: sidecar.effective_gps()?.normalized()?,
            capture_utc: sidecar
                .effective_capture_time()
                .map_or(0, |time| time.order().as_second()),
        })
    }

    /// The row as the table stores it.
    pub(crate) fn columns(&self) -> LocationColumns {
        (
            self.location.cell().id() as i64,
            self.location.lat(),
            self.location.lon(),
            self.location.approximate(),
            self.capture_utc,
        )
    }
}

impl DatabaseDriver {
    /// Write `asset`'s row in the location index, or remove it with `None`. When that changes
    /// where the asset is, what the place-name cache knew of the old place is forgotten and the
    /// new place's cell is queued, in the same transaction.
    pub fn replace_location(
        &self,
        asset: &Uuid,
        row: Option<&LocationRow>,
    ) -> Result<(), rusqlite::Error> {
        self.with_transaction(|| {
            let before = self.place_coordinates(asset)?;
            self.write_location(asset, row)?;
            let after = row.map(|r| (r.location.lat(), r.location.lon()));
            if before == after {
                return Ok(());
            }
            // Stored coordinates are WGS-84 and were valid when written.
            if let Some((lat, lon)) = before
                && let Ok(left) = Wgs84Location::normalize(lat, lon, GpsDatum::Wgs84)
            {
                self.forget_place(asset, left.cell())?;
            }
            row.map_or(Ok(()), |r| self.enqueue_place(r.location.cell()))
        })
    }

    fn place_coordinates(&self, asset: &Uuid) -> Result<Option<(f64, f64)>, rusqlite::Error> {
        self.conn
            .prepare_cached("SELECT latitude, longitude FROM asset_locations WHERE uuid = ?1")?
            .query_row(params![asset.as_bytes()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
    }

    fn write_location(
        &self,
        asset: &Uuid,
        row: Option<&LocationRow>,
    ) -> Result<(), rusqlite::Error> {
        if let Some(row) = row {
            let (cell, lat, lon, approximate, capture_utc) = row.columns();
            self.conn
                .prepare_cached(
                    "INSERT OR REPLACE INTO asset_locations
                     (uuid, cell, latitude, longitude, approximate, capture_utc)
                     VALUES (?1,?2,?3,?4,?5,?6)",
                )?
                .execute(params![
                    asset.as_bytes(),
                    cell,
                    lat,
                    lon,
                    approximate,
                    capture_utc,
                ])?;
        } else {
            self.conn
                .prepare_cached("DELETE FROM asset_locations WHERE uuid = ?1")?
                .execute(params![asset.as_bytes()])?;
        }
        tracing::trace!(asset_id = %asset, placed = row.is_some(), "catalog: location written");
        Ok(())
    }

    /// Remove the location row of the asset `uuid` names. An id that is not a UUID has none.
    pub(in crate::db) fn unplace_asset(&self, uuid: &str) -> Result<(), rusqlite::Error> {
        match Uuid::parse_str(uuid) {
            Ok(asset) => self.replace_location(&asset, None),
            Err(_) => Ok(()),
        }
    }

    /// Empty the location index, and with it the place-name cache, which is derived from it.
    pub fn clear_locations(&self) -> Result<(), rusqlite::Error> {
        let removed = self.conn.execute("DELETE FROM asset_locations", [])?;
        tracing::debug!(removed, "catalog: location index emptied");
        self.clear_place_names()
    }

    /// Every row, by asset.
    pub(crate) fn location_rows(&self) -> Result<HashMap<Uuid, LocationColumns>, rusqlite::Error> {
        self.conn
            .prepare(
                "SELECT uuid, cell, latitude, longitude, approximate, capture_utc
                 FROM asset_locations",
            )?
            .query_map([], |r| {
                Ok((
                    Uuid::from_bytes(r.get(0)?),
                    (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?),
                ))
            })?
            .collect()
    }

    /// The assets whose cell falls in one of `ranges`, which are disjoint. Candidates only: the
    /// caller confirms each against the box or disc the ranges were drawn from.
    pub fn locations_in(
        &self,
        ranges: &[RangeInclusive<u64>],
    ) -> Result<Vec<(Uuid, f64, f64)>, rusqlite::Error> {
        let mut stmt = self.conn.prepare_cached(LOCATIONS_IN_SQL)?;
        let mut found = Vec::new();
        for range in ranges {
            let rows = stmt
                .query_map(params![*range.start() as i64, *range.end() as i64], |r| {
                    Ok((Uuid::from_bytes(r.get(0)?), r.get(1)?, r.get(2)?))
                })?;
            for row in rows {
                found.push(row?);
            }
        }
        Ok(found)
    }
}

/// `INDEXED BY` makes a missing cell index an error rather than a silent table scan.
const LOCATIONS_IN_SQL: &str = "SELECT uuid, latitude, longitude
     FROM asset_locations INDEXED BY idx_asset_locations_cell
     WHERE cell BETWEEN ?1 AND ?2";

#[cfg(test)]
mod tests;
