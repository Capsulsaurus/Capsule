//! The rows an asset has in the index: what its signed files say, and where its original is and whose.
//!
//! No row is the only record of a photo: a new index is made from the files. The rows of an asset are
//! one transaction, so it is indexed or it is not.

use capsule_core::crypto::provenance::trashed_by;
use capsule_core::sidecar::sidecar_v1::StackRole;
use jiff::Timestamp;
use uuid::Uuid;

use super::super::held_assets::stack_of;
use super::super::search::Records;
use super::super::{AssetState, LifecycleError, Result, Workspace, asset_is_deleted};
use super::content_type::asset_type_for;
use crate::db::rows::CaptureColumns;
use crate::db::{AssetRow, CachedRepresentationRow, LocationRow};

pub(super) fn rfc3339_to_secs(s: &str) -> i64 {
    s.parse::<Timestamp>().map_or(0, Timestamp::as_second)
}

/// Map a managed asset's in-memory state to its queryable `assets` index row. Deletion state is
/// derived from the provenance chain's lifecycle actions; media-derived fields (dimensions,
/// duration, chromahash) stay NULL — they are out of scope in this offline core.
pub(super) fn asset_row_from_state(asset: &AssetState) -> AssetRow {
    let deleted_at = trashed_by(asset.chain.records())
        .map(|delete| rfc3339_to_secs(&delete.manifest.core.timestamp));
    let is_deleted = deleted_at.is_some();
    // Stack columns are a projection of the signed `stack_membership` register — the
    // same projection `library::rebuild::signed_asset_row` applies, so the write path and a
    // rebuild agree on what the views show. A *written* register is authoritative in both arms:
    // `Some(m)` is a placement, a stamped `None` is an explicit departure from a stack. Only a
    // never-written register falls back to `AssetState::stack`, the index-only placement a
    // import from before the register existed left behind. Which member is shown depends on the
    // others too, so [`Workspace::asset_row`] asks them.
    let (stack_id, is_stack_hidden) = match asset.sidecar.stack_membership.get() {
        Some(membership) => membership.as_ref().map_or((None, false), |m| {
            (Some(m.stack_id.to_string()), m.role != StackRole::Primary)
        }),
        None => asset
            .stack
            .as_ref()
            .map_or((None, false), |s| (Some(s.stack_id.clone()), s.hidden)),
    };
    // Capture time is projected from the **signed sidecar**, not from `AssetState::capture_utc`
    // — exactly as `library::rebuild::signed_asset_row` projects it, so the write path and a
    // rebuild agree. The two values are equal at import; they part ways after a capture-time
    // correction (`Workspace::set_capture_timestamp`), which by design re-signs the
    // sidecar and leaves the `media/{YYYY}/{YYYY-MM}` shard — and therefore `capture_utc`,
    // which names it — where the files already are. Reading the shard here would keep the
    // timeline on the wrong date until the next rebuild while the rebuild read the right one.
    // The instant projected is the *effective* one: the user's correction when one was written,
    // else the as-imported value.
    let capture = CaptureColumns::of(&asset.sidecar);
    AssetRow {
        uuid: asset.asset_id.to_string(),
        asset_type: asset_type_for(&asset.sidecar.content_type),
        capture_timestamp: capture.local,
        capture_utc: capture.utc,
        capture_tz_source: capture.tz_source,
        import_timestamp: rfc3339_to_secs(&asset.sidecar.import_timestamp),
        hash_sha256: asset.sidecar.hash.to_hex(),
        width: asset.sidecar.dimensions.as_ref().map(|d| d.width as i64),
        height: asset.sidecar.dimensions.as_ref().map(|d| d.height as i64),
        duration_ms: None,
        stack_id,
        is_stack_hidden,
        chromahash: None,
        dominant_color: None,
        album_id: Some(asset.album_id.to_string()),
        rating: asset.sidecar.rating.get().copied().unwrap_or(0) as i64,
        is_deleted,
        deleted_at,
        // Projection of the sidecar `hidden` LWW register: a never-written register
        // means visible, the wire-absent default.
        is_hidden: asset.sidecar.hidden.get().copied().unwrap_or(false),
        // Projections of the `caption` register and the effective location — the same rule
        // `library::rebuild::signed_asset_row` applies, so a rebuild agrees with this row.
        caption: asset
            .sidecar
            .caption
            .get()
            .filter(|c| !c.is_empty())
            .cloned(),
        latitude: asset.sidecar.effective_gps().map(|g| g.lat),
        longitude: asset.sidecar.effective_gps().map(|g| g.lon),
        attached_to: asset.sidecar.photo().map(|photo| photo.to_string()),
    }
}

/// Whose copy an original in the library is, which decides whether the sweep may take it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::lifecycle) enum OriginalOwner {
    /// This device is the source: only the release gate gives it up.
    Device,
    /// Fetched from the server for an asset another device made: it can be fetched again.
    Server,
}

impl Workspace {
    /// Write the queryable index row + user tags for `asset` into `library.sqlite`. Re-syncs on
    /// every change (import, metadata edit, soft-delete/restore), so the index reflects the
    /// asset's current rating, tags, and deletion state. Upsert keeps it conflict-safe even
    /// though the legacy importer shares the same `assets` table.
    ///
    /// Atomic: the row and the tag replace are one
    /// [`with_transaction`](crate::db::DatabaseDriver::with_transaction) scope, so a failure
    /// part-way leaves the previous row and tags rather than a new row with half its tags. Inside
    /// an import batch it nests as a savepoint.
    pub(in crate::lifecycle) fn index_asset_row(&self, asset: &AssetState) -> Result<()> {
        let db = &self.library.db;
        db.with_transaction(|| self.write_asset_row(asset))
            .map_err(|e| LifecycleError::Db(e.to_string()))?;
        tracing::debug!(asset_id = %asset.asset_id, "index: asset row and tags written");
        Ok(())
    }

    /// [`index_asset_row`](Self::index_asset_row) and
    /// [`index_original_representation`](Self::index_original_representation) as **one**
    /// atomic catalog write: a newly placed asset is either fully indexed or not at all, never a
    /// row without its original's cache entry.
    pub(in crate::lifecycle) fn index_asset_with_original(
        &self,
        asset: &AssetState,
        original_bytes: usize,
        owner: OriginalOwner,
    ) -> Result<()> {
        let db = &self.library.db;
        let representation = self.original_representation_row(asset, original_bytes, owner);
        db.with_transaction(|| {
            self.write_asset_row(asset)?;
            db.upsert_representation(&representation)
        })
        .map_err(|e| LifecycleError::Db(e.to_string()))?;
        tracing::debug!(
            asset_id = %asset.asset_id,
            original_bytes,
            "index: asset row, tags and original representation written"
        );
        Ok(())
    }

    /// The row of `asset`, hidden behind its stack when another member of that stands for it.
    pub(in crate::lifecycle) fn asset_row(&self, asset: &AssetState) -> AssetRow {
        let mut row = asset_row_from_state(asset);
        row.is_hidden = self.counts_as_hidden(asset);
        if let Some(stack) = stack_of(asset) {
            let shown = self.assets.stands_for(&stack, Some(asset));
            row.is_stack_hidden = shown != Some(asset.asset_id);
        }
        row
    }

    /// The row, tag, location and search writes [`index_asset_row`](Self::index_asset_row) wraps, unwrapped so a
    /// caller can fold them into a larger scope.
    pub(in crate::lifecycle) fn write_asset_row(&self, asset: &AssetState) -> rusqlite::Result<()> {
        let db = &self.library.db;
        db.upsert_asset(&self.asset_row(asset))?;
        // What it is now may give another member its place, or take it.
        if let Some(stack) = stack_of(asset)
            && let Some(shown) = self.assets.stands_for(&stack, Some(asset))
        {
            db.show_of_stack(&stack.to_string(), &shown.to_string())?;
        }
        db.set_file_name(
            &asset.asset_id.to_string(),
            asset.sidecar.original_filename.as_deref(),
        )?;
        let tags: Vec<String> = asset.sidecar.tags_user.value().into_iter().collect();
        db.replace_asset_tags(&asset.asset_id.to_string(), &tags)?;
        db.replace_location(
            &asset.asset_id,
            LocationRow::project(
                &asset.sidecar,
                asset_is_deleted(asset) || self.counts_as_hidden(asset),
            )
            .as_ref(),
        )?;
        self.write_search_row(asset, &mut Records::default())
    }

    /// Record the asset's original in the cache index: exempt from the automatic eviction sweep
    /// when this device is its owner, and the sweep's to take when the server is.
    ///
    /// The row also says which folder the asset belongs in, so nothing is written for one whose folder
    /// only its files name ([`folder_is_told`](Self::folder_is_told)): that would make a guess, or the
    /// folder that somebody moved it to, look like knowledge.
    pub(in crate::lifecycle) fn index_original_representation(
        &self,
        asset: &AssetState,
        bytes: usize,
        owner: OriginalOwner,
    ) -> Result<()> {
        if !self.folder_is_told(asset) {
            tracing::debug!(asset_id = %asset.asset_id, "index: no row for this original; nothing names the folder it is in");
            return Ok(());
        }
        self.write_original_row(asset, bytes, owner)
    }

    /// The write of [`index_original_representation`](Self::index_original_representation), for an asset
    /// whose folder is known to be told.
    pub(in crate::lifecycle) fn write_original_row(
        &self,
        asset: &AssetState,
        bytes: usize,
        owner: OriginalOwner,
    ) -> Result<()> {
        self.library
            .db
            .upsert_representation(&self.original_representation_row(asset, bytes, owner))
            .map_err(|e| LifecycleError::Db(e.to_string()))
    }

    /// Whether `asset_id`'s original was fetched from the server rather than made here. An
    /// original with no row is taken for this device's own.
    pub(in crate::lifecycle) fn original_is_fetched(&self, asset_id: &Uuid) -> bool {
        self.recorded_owner(asset_id) == Some(OriginalOwner::Server)
    }

    /// The owner the cache row of `asset_id`'s original names, or `None` without a row.
    pub(in crate::lifecycle) fn recorded_owner(&self, asset_id: &Uuid) -> Option<OriginalOwner> {
        let rows = self
            .library
            .db
            .representations_for(&asset_id.to_string())
            .ok()?;
        let row = rows.iter().find(|row| row.tier == "original")?;
        Some(if row.is_owned_original {
            OriginalOwner::Device
        } else {
            OriginalOwner::Server
        })
    }

    /// Whose an original of `asset` is when its bytes came from the server: this device's when it
    /// made the asset, whatever receipt it holds, and the server's otherwise.
    pub(in crate::lifecycle) fn owner_once_fetched(&self, asset: &AssetState) -> OriginalOwner {
        if asset.sidecar.device_id == self.account.device.device_id {
            OriginalOwner::Device
        } else {
            OriginalOwner::Server
        }
    }

    fn original_representation_row(
        &self,
        asset: &AssetState,
        bytes: usize,
        owner: OriginalOwner,
    ) -> CachedRepresentationRow {
        CachedRepresentationRow {
            uuid: asset.asset_id.to_string(),
            tier: "original".to_string(),
            format: Some(asset.ext.clone()),
            bytes: bytes as i64,
            path: self.media_path(asset).to_string_lossy().into_owned(),
            last_accessed_at: Timestamp::now().as_second(),
            pinned: false,
            is_owned_original: owner == OriginalOwner::Device,
        }
    }
}
