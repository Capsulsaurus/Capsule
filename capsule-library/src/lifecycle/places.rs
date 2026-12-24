//! Naming where assets were taken, cell by cell (SSoT: design/places § Place Names).
//!
//! The work left is always read from the catalog: the occupied cells with no current row. So a
//! pass that stops anywhere, a crash included, resumes at the first cell it had not finished, and
//! a new dataset or a moved asset needs no other record of what to redo.

use std::ops::ControlFlow;

use capsule_core::domain::GridCell;
use uuid::Uuid;

use super::{LifecycleError, Result, Workspace};
use crate::db::{CELL_LEVEL, NameEntry, NameKey, StoredPlace};
use crate::places::{CellAnswer, Languages, PlaceError, PlaceResolver};

/// Cells resolved, then written, in one transaction. It bounds what a crash repeats.
const BATCH: usize = 64;

/// How far a pass has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NamingProgress {
    /// The cells that needed a name when the pass began.
    pub cells: u64,
    /// The cells resolved so far.
    pub resolved: u64,
    /// Those of them that straddle a boundary, and so were resolved more finely.
    pub straddling: u64,
    /// The assets named at their exact location, inside a straddling leaf cell.
    pub assets: u64,
}

impl Workspace {
    /// Name every cell that holds an asset and has no name in `languages` from the resolver's
    /// dataset. `on_batch` hears of each batch once it is durable, and may stop the pass there;
    /// that is where a caller applies its power and thermal gates. The next pass goes on from
    /// where this one stopped.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Place`] when the resolver fails, [`LifecycleError::Db`] when the catalog
    /// does. Finished batches are kept.
    #[tracing::instrument(level = "debug", skip_all, fields(language = %languages))]
    pub fn name_places(
        &self,
        resolver: &dyn PlaceResolver,
        languages: &Languages,
        mut on_batch: impl FnMut(NamingProgress) -> ControlFlow<()>,
    ) -> Result<NamingProgress> {
        let db = &self.library.db;
        let sql = |e: rusqlite::Error| LifecycleError::Db(e.to_string());
        let dataset = resolver.dataset();
        let language = languages.to_string();

        let mut progress = NamingProgress {
            cells: db.count_unnamed_cells(&language, dataset).map_err(sql)?,
            ..NamingProgress::default()
        };
        tracing::info!(cells = progress.cells, version = %dataset.version, "places: pass started");
        let mut from = 0;
        loop {
            let cells = db
                .unnamed_cells(from, &language, dataset, BATCH)
                .map_err(sql)?;
            let Some(last) = cells.last() else { break };
            from = last + 1;

            let mut named = Vec::with_capacity(cells.len());
            for id in cells {
                let cell = GridCell::new(CELL_LEVEL, id)
                    .ok_or_else(|| LifecycleError::Db("a location row has no such cell".into()))?;
                let mut rows = Vec::new();
                self.name_cell(cell, resolver, languages, &mut rows)?;
                progress.resolved += 1;
                progress.straddling += u64::from(
                    rows.first()
                        .is_some_and(|(_, entry)| *entry == NameEntry::Straddles),
                );
                progress.assets += rows
                    .iter()
                    .filter(|(key, _)| matches!(key, NameKey::Asset(..)))
                    .count() as u64;
                named.push((cell, rows));
            }
            db.with_transaction(|| {
                named.iter().try_for_each(|(cell, rows)| {
                    db.replace_place_names(*cell, &language, dataset, rows)?;
                    db.locations_in(&[cell.leaves()])?
                        .into_iter()
                        .try_for_each(|(asset, ..)| db.index_search_places(&asset))
                })
            })
            .map_err(sql)?;
            tracing::debug!(
                resolved = progress.resolved,
                cells = progress.cells,
                "places: batch written"
            );
            if on_batch(progress).is_break() {
                tracing::info!(resolved = progress.resolved, "places: pass stopped");
                return Ok(progress);
            }
        }
        tracing::info!(
            resolved = progress.resolved,
            straddling = progress.straddling,
            assets = progress.assets,
            "places: pass finished"
        );
        Ok(progress)
    }

    /// Push the rows of `cell` onto `rows`: one when it is uniform, else its own, those of the
    /// occupied cells inside it, and those of the assets in a leaf that still straddles.
    fn name_cell(
        &self,
        cell: GridCell,
        resolver: &dyn PlaceResolver,
        languages: &Languages,
        rows: &mut Vec<(NameKey, NameEntry)>,
    ) -> Result<()> {
        // A cell with no bounds reaches to the pole, so no one box stands for it.
        if let Some(area) = cell.bounds()
            && let CellAnswer::Uniform(name) = resolver.cell(area, languages)?
        {
            rows.push((NameKey::Cell(cell), NameEntry::Named(name)));
            return Ok(());
        }
        rows.push((NameKey::Cell(cell), NameEntry::Straddles));
        let located = |cell: GridCell| {
            self.library
                .db
                .locations_in(&[cell.leaves()])
                .map_err(|e| LifecycleError::Db(e.to_string()))
        };
        let Some(children) = cell.children() else {
            for (asset, lat, lon) in located(cell)? {
                let name = resolver.point(lat, lon, languages)?;
                rows.push((NameKey::Asset(cell, asset), NameEntry::Named(name)));
            }
            return Ok(());
        };
        for child in children {
            if !located(child)?.is_empty() {
                self.name_cell(child, resolver, languages, rows)?;
            }
        }
        Ok(())
    }

    /// The cached name of where `asset` was taken, in `languages`. `None` when no pass has named
    /// it yet, when it has no location, and when it is hidden or trashed.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Db`] when the catalog cannot be read.
    pub fn place_of(&self, asset: &Uuid, languages: &Languages) -> Result<Option<StoredPlace>> {
        self.library
            .db
            .place_name(asset, &languages.to_string())
            .map_err(|e| LifecycleError::Db(e.to_string()))
    }
}

impl From<PlaceError> for LifecycleError {
    fn from(error: PlaceError) -> Self {
        Self::Place(error)
    }
}

#[cfg(test)]
mod tests;
