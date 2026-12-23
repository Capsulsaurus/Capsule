//! Adaptive cache eviction — the client-side "Space Recovery" sweep.
//!
//! Keeps the reclaimable cache (the `cache/` tree plus fetched-but-unpinned originals) within a
//! byte budget by evicting least-recently-accessed representations first, with tier order
//! (original → preview → thumbnail) breaking recency ties. Pinned representations, device-owned
//! originals, the canonical `media/` files, and the `library.sqlite` index are never touched.
//! The budget is a plain parameter: `capsule-sdk::cache_budget` derives it from the current
//! connection class and passes it in, so this sweep stays a pure function of the index and budget.
//!
//! SSoT: design/filesystem/client § Space Recovery.

use std::fs;
use std::path::Path;

use crate::db::DatabaseDriver;
use crate::db::rows::CachedRepresentationRow;

/// What an eviction sweep reclaimed.
#[derive(Debug, Default, PartialEq)]
pub struct EvictionReport {
    /// The representations evicted, worst-first (least-recently-accessed).
    pub evicted: Vec<CachedRepresentationRow>,
    /// Total bytes reclaimed.
    pub bytes_reclaimed: i64,
}

/// Reclaim cached representations until the reclaimable set fits within `budget_bytes`. Deletes
/// each evicted representation's cache file from disk and removes its index row. A cache file that
/// is already gone is treated as reclaimed (not an error) and its stale row is still dropped. One
/// that cannot be deleted keeps its row and is not counted: it still takes the space.
/// Pinned and device-owned originals are never evicted by this automatic path. The one file under
/// `media/` it takes is an original this device fetched from the server, which the server holds
/// and the asset opens without.
pub fn cache_sweep(
    db: &DatabaseDriver,
    budget_bytes: i64,
) -> Result<EvictionReport, rusqlite::Error> {
    let candidates = db.eviction_candidates(budget_bytes)?;
    let mut report = EvictionReport::default();
    for row in candidates {
        if let Err(error) = fs::remove_file(Path::new(&row.path))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                asset_id = %row.uuid,
                tier = %row.tier,
                %error,
                "cache sweep: a representation could not be deleted; it stays"
            );
            continue;
        }
        db.remove_representation(&row.uuid, &row.tier)?;
        report.bytes_reclaimed += row.bytes;
        report.evicted.push(row);
    }
    Ok(report)
}

#[cfg(test)]
mod tests;
