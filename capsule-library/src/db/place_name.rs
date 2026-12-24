//! The place-name cache: `place_names`, one row per cell, or per asset where a leaf cell straddles
//! a boundary (SSoT: design/places § The Cache).
//!
//! A row at [`ASSET_LEVEL`] names one asset; every other row speaks for a whole cell at its level,
//! and `straddles` says that the cell has no one name and a finer row decides. A level-16 row of
//! the current dataset marks its cell as done, because a cell's rows are written together.
//!
//! The rows are derived from the location index and the geocoder's data. They never leave the
//! device, and no name or cell is ever logged.

use std::collections::BTreeSet;

use capsule_core::domain::{GridCell, LocationCell};
use rusqlite::{OptionalExtension as _, named_params, params};
use uuid::Uuid;

use crate::db::DatabaseDriver;
use crate::places::{Dataset, PlaceName};

/// The level names are first resolved at: cells of about 600 m.
pub(crate) const CELL_LEVEL: u8 = 16;

/// The level an asset's own row is stored at, one below the leaf cells, with the leaf's id.
const ASSET_LEVEL: u8 = LocationCell::LEVEL + 1;

/// The asset column of a row that speaks for a cell.
const WHOLE_CELL: &[u8] = &[];

/// How far to shift a leaf id to its [`CELL_LEVEL`] cell.
const CELL_SHIFT: u8 = 2 * (LocationCell::LEVEL - CELL_LEVEL);

/// What a cache row speaks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameKey {
    /// A whole cell.
    Cell(GridCell),
    /// One asset, in this leaf cell.
    Asset(GridCell, Uuid),
}

/// What a cache row says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NameEntry {
    /// The name, or that there is none here.
    Named(Option<PlaceName>),
    /// No one name holds all over the cell: a finer row decides.
    Straddles,
}

/// A cached name and what it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPlace {
    /// The name.
    pub name: PlaceName,
    /// The geocoder.
    pub dataset: String,
    /// The dataset's version.
    pub version: String,
    /// The languages it was asked for in, comma-separated.
    pub language: String,
}

/// The occupied cells whose row is missing, or is from another dataset. `INDEXED BY` makes a
/// missing cell index an error rather than a silent table scan.
const UNNAMED_CELLS: &str = "
     FROM asset_locations AS l INDEXED BY idx_asset_locations_cell
     WHERE l.cell >= :from AND NOT EXISTS (
         SELECT 1 FROM place_names AS p
         WHERE p.level = :level AND p.cell = (l.cell >> :shift) AND p.asset = x''
           AND p.language = :language
           AND p.dataset = :dataset AND p.version = :version AND p.tier = :tier)";

impl DatabaseDriver {
    /// Up to `limit` cells that hold an asset and have no name in `language` from `dataset` yet,
    /// in order, from the cell `from` on.
    pub(crate) fn unnamed_cells(
        &self,
        from: u64,
        language: &str,
        dataset: &Dataset,
        limit: usize,
    ) -> Result<Vec<u64>, rusqlite::Error> {
        self.conn
            .prepare_cached(&format!(
                "SELECT DISTINCT l.cell >> :shift AS cell {UNNAMED_CELLS} ORDER BY cell LIMIT :limit"
            ))?
            .query_map(
                named_params! {
                    ":from": (from << CELL_SHIFT) as i64,
                    ":level": CELL_LEVEL,
                    ":shift": CELL_SHIFT,
                    ":language": language,
                    ":dataset": dataset.name,
                    ":version": dataset.version,
                    ":tier": dataset.tier.as_str(),
                    ":limit": limit as i64,
                },
                |r| r.get::<_, i64>(0).map(|cell| cell as u64),
            )?
            .collect()
    }

    /// How many cells [`unnamed_cells`](Self::unnamed_cells) would list in all.
    pub(crate) fn count_unnamed_cells(
        &self,
        language: &str,
        dataset: &Dataset,
    ) -> Result<u64, rusqlite::Error> {
        self.conn
            .prepare_cached(&format!(
                "SELECT COUNT(DISTINCT l.cell >> :shift) {UNNAMED_CELLS}"
            ))?
            .query_row(
                named_params! {
                    ":from": 0,
                    ":level": CELL_LEVEL,
                    ":shift": CELL_SHIFT,
                    ":language": language,
                    ":dataset": dataset.name,
                    ":version": dataset.version,
                    ":tier": dataset.tier.as_str(),
                },
                |r| r.get::<_, i64>(0).map(|n| n as u64),
            )
    }

    /// Replace every row of `cell`, a [`CELL_LEVEL`] cell, in `language` with `rows`. The caller
    /// holds the transaction.
    pub(crate) fn replace_place_names(
        &self,
        cell: GridCell,
        language: &str,
        dataset: &Dataset,
        rows: &[(NameKey, NameEntry)],
    ) -> Result<(), rusqlite::Error> {
        let leaves = cell.leaves();
        let mut remove = self.conn.prepare_cached(
            "DELETE FROM place_names
             WHERE level = ?1 AND cell BETWEEN ?2 AND ?3 AND language = ?4",
        )?;
        for level in CELL_LEVEL..=ASSET_LEVEL {
            let shift = 2 * (LocationCell::LEVEL - level.min(LocationCell::LEVEL));
            remove.execute(params![
                level,
                (leaves.start() >> shift) as i64,
                (leaves.end() >> shift) as i64,
                language
            ])?;
        }
        let mut insert = self.conn.prepare_cached(
            "INSERT INTO place_names
             (level, cell, asset, language, straddles, label, country, admin1, city,
              dataset, version, tier)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        )?;
        for (key, entry) in rows {
            let (level, cell, asset) = match key {
                NameKey::Cell(cell) => (cell.level(), cell.id(), WHOLE_CELL),
                NameKey::Asset(leaf, asset) => (ASSET_LEVEL, leaf.id(), &asset.as_bytes()[..]),
            };
            let name = match entry {
                NameEntry::Named(name) => name.as_ref(),
                NameEntry::Straddles => None,
            };
            insert.execute(params![
                level,
                cell as i64,
                asset,
                language,
                *entry == NameEntry::Straddles,
                name.map(|n| &n.label),
                name.and_then(|n| n.country.as_ref()),
                name.and_then(|n| n.admin1.as_ref()),
                name.and_then(|n| n.city.as_ref()),
                dataset.name,
                dataset.version,
                dataset.tier.as_str(),
            ])?;
        }
        Ok(())
    }

    /// The cached name of where `asset` was taken, in `language`: its own row, else that of the
    /// finest cell around it. `None` when nothing is cached, or the place has no name. The name
    /// may be from an older dataset until the next pass replaces it.
    pub(crate) fn place_name(
        &self,
        asset: &Uuid,
        language: &str,
    ) -> Result<Option<StoredPlace>, rusqlite::Error> {
        let Some(leaf) = self.leaf_cell(asset)? else {
            return Ok(None);
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT label, country, admin1, city, dataset, version FROM place_names
             WHERE level = ?1 AND cell = ?2 AND asset = ?3 AND language = ?4 AND straddles = 0",
        )?;
        for level in (CELL_LEVEL..=ASSET_LEVEL).rev() {
            let (cell, whose) = if level == ASSET_LEVEL {
                (leaf, &asset.as_bytes()[..])
            } else {
                (leaf >> (2 * (LocationCell::LEVEL - level)), WHOLE_CELL)
            };
            let found = stmt
                .query_row(params![level, cell as i64, whose, language], |r| {
                    let Some(label) = r.get(0)? else {
                        return Ok(None);
                    };
                    Ok(Some(StoredPlace {
                        name: PlaceName {
                            label,
                            country: r.get(1)?,
                            admin1: r.get(2)?,
                            city: r.get(3)?,
                        },
                        dataset: r.get(4)?,
                        version: r.get(5)?,
                        language: language.to_owned(),
                    }))
                })
                .optional()?;
            if let Some(name) = found {
                return Ok(name);
            }
        }
        Ok(None)
    }

    /// Every city, region and country the cache has for `asset`, in every language it holds.
    pub(crate) fn cached_place_names(
        &self,
        asset: &Uuid,
    ) -> Result<BTreeSet<String>, rusqlite::Error> {
        let Some(leaf) = self.leaf_cell(asset)? else {
            return Ok(BTreeSet::new());
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT language, country, admin1, city FROM place_names
             WHERE level = ?1 AND cell = ?2 AND asset = ?3 AND straddles = 0",
        )?;
        let mut names = BTreeSet::new();
        let mut languages = BTreeSet::new();
        for level in (CELL_LEVEL..=ASSET_LEVEL).rev() {
            let (cell, whose) = if level == ASSET_LEVEL {
                (leaf, &asset.as_bytes()[..])
            } else {
                (leaf >> (2 * (LocationCell::LEVEL - level)), WHOLE_CELL)
            };
            let rows: Vec<(String, [Option<String>; 3])> = stmt
                .query_map(params![level, cell as i64, whose], |r| {
                    Ok((r.get(0)?, [r.get(1)?, r.get(2)?, r.get(3)?]))
                })?
                .collect::<Result<_, _>>()?;
            for (language, parts) in rows {
                // The finest row of a language decides.
                if languages.insert(language) {
                    names.extend(parts.into_iter().flatten());
                }
            }
        }
        Ok(names)
    }

    fn leaf_cell(&self, asset: &Uuid) -> Result<Option<u64>, rusqlite::Error> {
        self.conn
            .prepare_cached("SELECT cell FROM asset_locations WHERE uuid = ?1")?
            .query_row(params![asset.as_bytes()], |r| {
                r.get::<_, i64>(0).map(|cell| cell as u64)
            })
            .optional()
    }

    /// Forget what the cache knows of `asset` in the leaf cell it has just left, and of any cell
    /// around it that now holds no asset: a name must not outlive the last visible photo there.
    pub(in crate::db) fn forget_place(
        &self,
        asset: &Uuid,
        leaf: LocationCell,
    ) -> Result<(), rusqlite::Error> {
        self.conn
            .prepare_cached(
                "DELETE FROM place_names WHERE level = ?1 AND cell = ?2 AND asset = ?3",
            )?
            .execute(params![ASSET_LEVEL, leaf.id() as i64, asset.as_bytes()])?;
        let mut empty = self.conn.prepare_cached(
            "DELETE FROM place_names WHERE level = ?1 AND cell = ?2 AND NOT EXISTS (
                 SELECT 1 FROM asset_locations WHERE cell BETWEEN ?3 AND ?4)",
        )?;
        for cell in (CELL_LEVEL..=LocationCell::LEVEL).filter_map(|level| leaf.at_level(level)) {
            let leaves = cell.leaves();
            empty.execute(params![
                cell.level(),
                cell.id() as i64,
                *leaves.start() as i64,
                *leaves.end() as i64
            ])?;
        }
        Ok(())
    }

    /// Queue the cell an asset has just come to: a cell that straddles has rows only for where
    /// its assets were, so it is resolved again. A uniform cell already names the new asset.
    pub(in crate::db) fn enqueue_place(&self, leaf: LocationCell) -> Result<(), rusqlite::Error> {
        self.conn
            .prepare_cached(
                "DELETE FROM place_names
                 WHERE level = ?1 AND cell = ?2 AND asset = x'' AND straddles = 1",
            )?
            .execute(params![CELL_LEVEL, (leaf.id() >> CELL_SHIFT) as i64])?;
        Ok(())
    }

    /// Empty the cache.
    pub(in crate::db) fn clear_place_names(&self) -> Result<(), rusqlite::Error> {
        let removed = self.conn.execute("DELETE FROM place_names", [])?;
        self.drop_search_places()?;
        tracing::debug!(removed, "catalog: place-name cache emptied");
        Ok(())
    }
}

#[cfg(test)]
mod tests;
