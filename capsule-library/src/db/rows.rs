use capsule_core::sidecar::SidecarV1;

/// The capture-time columns of a sidecar's row: one projection, so the write path and a rebuild
/// date an asset alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CaptureColumns {
    /// `capture_timestamp`.
    pub(crate) local: i64,
    /// `capture_utc`.
    pub(crate) utc: Option<i64>,
    /// `capture_tz_source`.
    pub(crate) tz_source: Option<String>,
}

impl CaptureColumns {
    /// Of the effective capture time: the user's correction when there is one, else the
    /// as-imported time. One that does not parse is the epoch.
    pub(crate) fn of(sidecar: &SidecarV1) -> Self {
        let Some(time) = sidecar.effective_capture_time() else {
            tracing::warn!(
                asset_id = %sidecar.uuid,
                capture_timestamp = %sidecar.effective_capture_timestamp(),
                "index: unparseable capture timestamp; indexing it as the epoch"
            );
            return Self {
                local: 0,
                utc: Some(0),
                tz_source: None,
            };
        };
        let imported = sidecar.capture_timestamp_user.get().is_none();
        Self {
            local: time.local_seconds(),
            utc: time.instant_seconds(),
            tz_source: sidecar
                .capture_tz
                .as_ref()
                .filter(|_| imported)
                .map(|tz| tz.source.as_str().to_owned()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AssetRow {
    pub uuid: String,
    pub asset_type: String,
    /// What the clock that recorded the capture showed, as if it had been UTC.
    pub capture_timestamp: i64,
    /// The moment of the capture; `None` when only the clock's reading is known.
    pub capture_utc: Option<i64>,
    /// Where the offset of the as-imported capture time came from; `None` for a time the user
    /// set or an exporter gave.
    pub capture_tz_source: Option<String>,
    pub import_timestamp: i64,
    pub hash_sha256: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration_ms: Option<i64>,
    pub stack_id: Option<String>,
    pub is_stack_hidden: bool,
    pub chromahash: Option<String>,
    pub dominant_color: Option<String>,
    pub album_id: Option<String>,
    pub rating: i64,
    pub is_deleted: bool,
    pub deleted_at: Option<i64>,
    /// Projection of the sidecar `hidden` LWW register (SSoT: design/organization
    /// § Hidden Assets). Excluded from every default view; served only by the gated
    /// Hidden view. Distinct from `is_stack_hidden`, which suppresses non-primary
    /// members of a collapsed stack.
    pub is_hidden: bool,
    /// Projection of the sidecar `caption` LWW register. `None` is no caption; an empty
    /// caption is stored as `None`.
    pub caption: Option<String>,
    /// Latitude of the sidecar's effective location (`gps_user` over the as-imported `gps`),
    /// in signed decimal degrees, verbatim in the sidecar's datum.
    pub latitude: Option<f64>,
    /// Longitude of the same effective location; `None` exactly when `latitude` is.
    pub longitude: Option<f64>,
    /// Projection of the sidecar `attached_to` LWW register: the asset of the photo this file is a
    /// sidecar of. While the library has that photo, no default view shows this row.
    pub attached_to: Option<String>,
}

/// An asset with the bytes that were looked for, and the photo it is attached to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedHash {
    pub uuid: String,
    pub is_deleted: bool,
    /// The photo's asset, whether or not the library has it.
    pub attached_to: Option<String>,
    /// The digest of that photo's original, when the library has it.
    pub photo_hash: Option<String>,
    /// The name it was imported under. `None` when that is unknown.
    pub file_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AssetStackRow {
    pub id: String,
    pub stack_type: String,
    pub primary_asset_id: String,
    pub cover_asset_id: Option<String>,
    pub is_collapsed: bool,
    pub is_auto_generated: bool,
    pub created_at: i64,
    pub modified_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StackMemberRow {
    pub id: String,
    pub stack_id: String,
    pub asset_id: String,
    pub sequence_order: i64,
    pub member_role: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AssetTagRow {
    pub uuid: String,
    pub tag: String,
}

/// A user-defined album. Membership is tracked via `assets.album_id`
/// (one album per asset, per the filesystem design doc).
#[derive(Debug, Clone, PartialEq)]
pub struct AlbumRow {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    pub modified_at: i64,
    pub cover_asset_id: Option<String>,
}

/// One cached, reclaimable representation of an asset. The eviction sweep ranks these by
/// `last_accessed_at` (LRU) with `tier` as the tiebreaker; `pinned` and `is_owned_original`
/// rows are exempt. `path` is the on-disk cache file the sweep deletes.
#[derive(Debug, Clone, PartialEq)]
pub struct CachedRepresentationRow {
    pub uuid: String,
    /// `"original"` | `"preview"` | `"thumbnail"`.
    pub tier: String,
    pub format: Option<String>,
    pub bytes: i64,
    pub path: String,
    pub last_accessed_at: i64,
    pub pinned: bool,
    /// An original this device itself owns as source of truth — never auto-evicted.
    pub is_owned_original: bool,
}
