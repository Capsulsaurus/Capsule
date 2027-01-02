//! The trash state machine (owner: [Organization — Deletion State Machine]): delete, restore,
//! purge, and the trash listing, each judged against the `retention_until` signed into the
//! asset's latest `delete` record rather than against an index column or a caller's clock
//! arithmetic.
//!
//! Every transition is a signed provenance record, so it syncs and survives a
//! [`rebuild_index`](crate::library::rebuild_index): the index row is a projection of the
//! chain, never the place a deletion is decided.
//!
//! [Organization — Deletion State Machine]: https://docs/design/organization/#deletion-state-machine

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::provenance::{Action, ProvenanceChain, ProvenanceRecord};
use capsule_core::derivative_format::is_original_marker;
use capsule_core::sidecar::link;
use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use super::super::derivatives::DerivativeRecord;
use super::super::entries::went_to;
use super::super::newer::newer_files;
use super::super::open::read_chain;
use super::super::original_names::OriginalNames;
use super::super::placement::is_month_folder;
use super::super::provenance::Deletion;
use super::super::record_files::Records;
use super::super::{
    AssetState, CREATE_METADATA_DIR, LifecycleError, Result, Workspace, asset_is_deleted,
};
use crate::library::media_name::{Record, asset_named, original_name};
use crate::library::paths::{
    ThumbnailSize, meta_cache_path, recorded_path_within, thumbnail_path, transcode_h264_path,
    transcode_live_path,
};
use crate::utils::paths::{sync_dir, write_durable};

/// How long a delete keeps an asset when the caller asks for nothing else, in an album that was
/// not made to keep its deleted photos for longer.
pub const DEFAULT_RETENTION_DAYS: i64 = 30;

/// One asset in the trash, as its latest signed `delete` record describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashEntry {
    /// The trashed asset.
    pub asset_id: Uuid,
    /// When the `delete` record was signed.
    pub deleted_at: Timestamp,
    /// The signed retention floor: a restore is refused at or after it, and a purge before it
    /// must first re-issue a shorter one. `None` for a `delete` that carries no readable
    /// window, which never expires and never refuses a restore, because a guessed deadline
    /// could only ever lose data.
    pub retention_until: Option<Timestamp>,
    /// Whether the asset is here because its photo was moved to another album.
    pub departed: bool,
}

impl TrashEntry {
    /// Whether a `trash-restore` is still accepted at `now`: strictly before `retention_until`.
    pub fn is_restorable_at(&self, now: Timestamp) -> bool {
        self.retention_until.is_none_or(|until| now < until)
    }

    /// Whether the retention window has closed at `now`, so a purge needs no re-issue.
    pub fn is_expired_at(&self, now: Timestamp) -> bool {
        self.retention_until.is_some_and(|until| now >= until)
    }
}

/// A sync that drained the feed to its head: the evidence a retention sweep needs before it
/// judges a deadline ([Peering — Sync]).
///
/// [Peering — Sync]: https://docs/design/peering/
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FeedDrain {
    /// The latest server `changed_at` the drain saw, or `None` for a drain that saw no entry.
    pub latest_changed_at: Option<Timestamp>,
    /// Every asset the drained feed lists (the assets the server has indexed), with the hash of
    /// the head record its latest entry carries, or `None` for an entry that carries none (a
    /// purged asset, or an older server). A record's hash is the SHA-256 of the entry's
    /// `manifest_cbor`, which is that record's canonical CBOR.
    ///
    /// It must cover the whole feed: a drain from the feed's start, or heads the caller kept
    /// across every cursored drain since one. A drain resumed from a cursor lists only what
    /// changed after it, so an asset whose `delete` an earlier sync indexed would be missing,
    /// judged held, and never expire.
    pub server_heads: BTreeMap<Uuid, Option<Hash32>>,
    /// When the server purges each asset in its trash, on its clock. It counts a window from when it
    /// received the delete, so the date the record signs is not the deadline. An asset with none
    /// here never expires. It covers as much of the feed as [`Self::server_heads`].
    pub deadlines: BTreeMap<Uuid, Timestamp>,
}

impl FeedDrain {
    /// The instant a deadline is judged at: the latest server `changed_at` the drain saw, and
    /// never this device's clock. A device clock running ahead would purge early, and its
    /// tombstone would then refuse a restore the server accepted in time; a late purge loses
    /// nothing. `None` for a drain that saw no entry: there is no reading of the server's clock
    /// to judge by, so nothing is judged expired.
    pub fn judged_at(&self) -> Option<Timestamp> {
        self.latest_changed_at
    }

    /// Whether the server has indexed the latest `delete` of `records` (an asset's chain, oldest
    /// first): the feed lists the asset, and the head it carries is that `delete` or a record
    /// after it. Anything else is a held delete, with no window running on the server: the
    /// asset is not listed, its head precedes the delete, the entry carries no record, or the
    /// head is one this chain does not hold.
    fn indexes_delete_of(&self, asset_id: &Uuid, records: &[ProvenanceRecord]) -> bool {
        let Some(delete) = records
            .iter()
            .rposition(|rec| rec.manifest.core.action == Action::Delete)
        else {
            return false;
        };
        let Some(Some(head)) = self.server_heads.get(asset_id) else {
            return false;
        };
        records
            .iter()
            .position(|rec| rec.record_hash() == *head)
            .is_some_and(|at| at >= delete)
    }
}

/// What a [`purge`](Workspace::purge) did.
#[derive(Debug, Clone)]
pub struct PurgeOutcome {
    /// The purged asset.
    pub asset_id: Uuid,
    /// The signed shorter-retention `delete` appended before an early purge, so the server may
    /// purge too. `None` when the window had already closed. It is the asset's final chain
    /// head and the record a client sends to the album's ops surface; a delivery that failed
    /// resends it from [`Workspace::purge_record`].
    pub reissue: Option<ProvenanceRecord>,
    /// The files removed, for the caller's log.
    pub removed_files: usize,
    /// Whether its record names pictures and none was found, as when `derivatives/` is on a disk that
    /// is not there. They may still exist ([`Workspace::remove_purged_pictures`]).
    pub pictures_not_found: bool,
}

/// What purging a set of assets frees on this device ([`Workspace::purge_sizes`]).
///
/// A file counts only when its last name goes. An original that another album's entry of the photo
/// names too keeps its space, so it counts for neither. What a snapshot, or a file cloned from
/// this one, still holds cannot be seen here and is counted as freed.
#[derive(Debug)]
pub struct PurgeSizes {
    /// The bytes purging each asset alone frees, in the order asked, or why its files could not be
    /// sized: [`LifecycleError::NotFound`] for an unknown asset, [`LifecycleError::Io`] when a file
    /// or directory cannot be read, and [`LifecycleError::Db`] when the index cannot be.
    pub each: Vec<Result<u64>>,
    /// The bytes purging all that could be sized frees. It can be more than the sum of `each`: two
    /// of them may share a file, which goes with the second.
    pub total: u64,
}

/// One file a purge removes, as far as its size goes.
struct Doomed {
    bytes: u64,
    /// The file itself, and how many names it has. `None` where the platform does not say.
    names: Option<((u64, u64), u64)>,
}

/// The derivative files of each shard directory listed so far, by the asset they are named for.
type Shards = HashMap<PathBuf, HashMap<String, Vec<PathBuf>>>;

/// The bytes that removing `files` frees.
fn freed<'a>(files: impl Iterator<Item = &'a Doomed>) -> u64 {
    let mut total = 0;
    let mut seen: HashMap<(u64, u64), u64> = HashMap::new();
    for file in files {
        let last = file.names.is_none_or(|(inode, names)| {
            let removed = seen.entry(inode).or_default();
            *removed += 1;
            *removed == names
        });
        if last {
            total += file.bytes;
        }
    }
    total
}

#[cfg(unix)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "a platform that does not count names has none to give"
)]
fn names_of(meta: &fs::Metadata) -> Option<((u64, u64), u64)> {
    use std::os::unix::fs::MetadataExt as _;
    Some(((meta.dev(), meta.ino()), meta.nlink()))
}

#[cfg(not(unix))]
fn names_of(_meta: &fs::Metadata) -> Option<((u64, u64), u64)> {
    None
}

/// The files in `dir`, a folder of pictures, whose name up to its first dot is `wanted`: those of any
/// tier and format, a later version's too.
fn derivative_files(dir: &Path, wanted: impl Fn(&str) -> bool) -> Result<Vec<(String, PathBuf)>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(LifecycleError::Io(format!(
                "purge: listing {}: {error}",
                dir.display()
            )));
        }
    };
    Ok(entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let (stem, _) = name.to_str()?.split_once('.')?;
            wanted(stem).then(|| (stem.to_owned(), entry.path()))
        })
        .collect())
}

/// What the removal of an asset's files did.
struct Removed {
    files: usize,
    pictures_not_found: bool,
}

/// Whether the record of derivatives in `dir` says that `asset_id` has a picture. One that is damaged
/// or cannot be read may.
fn names_pictures(dir: &Path, asset_id: Uuid) -> bool {
    let is_there = fs::symlink_metadata(DerivativeRecord::path(dir, asset_id)).is_ok();
    let is_only_markers = |record: DerivativeRecord| {
        let manifests = record.manifests();
        !manifests.is_empty() && manifests.iter().all(is_original_marker)
    };
    is_there && !DerivativeRecord::read(dir, asset_id).is_ok_and(is_only_markers)
}

/// The signed window of a delete now that keeps the asset for `window`.
pub(super) fn until_in(window: SignedDuration) -> String {
    // A window no date can hold ends at the last date.
    let now = Timestamp::now();
    now.checked_add(window)
        .unwrap_or(Timestamp::MAX)
        .to_string()
}

/// The trash entry `asset` is in, or `None` when its chain's lifecycle state is not deleted.
fn entry_of(asset: &AssetState) -> Option<TrashEntry> {
    if !asset_is_deleted(asset) {
        return None;
    }
    let record = asset
        .chain
        .records()
        .iter()
        .rev()
        .find(|rec| rec.manifest.core.action == Action::Delete)?;
    let core = &record.manifest.core;
    let retention_until = signed_until(record);
    Some(TrashEntry {
        asset_id: asset.asset_id,
        deleted_at: core.timestamp.parse().unwrap_or(Timestamp::UNIX_EPOCH),
        retention_until,
        departed: core.departed.is_some(),
    })
}

/// The end of the window that the delete `record` signs. `None` where it signs none that can be read,
/// so the window counts as open.
fn signed_until(record: &ProvenanceRecord) -> Option<Timestamp> {
    let core = &record.manifest.core;
    let until = core.retention_until.as_deref()?;
    until
        .parse()
        .inspect_err(|error| {
            tracing::warn!(file_id = %core.file_id, retention_until = %until, %error, "trash: unreadable retention_until; treating the window as open");
        })
        .ok()
}

/// Whether the delete at the head of `chain` lets a purge go on at `now`. One whose window is open was
/// not purged: a purge before the end signs a delete that ends at once.
pub(in crate::lifecycle) fn may_be_purged_at(chain: &ProvenanceChain, now: Timestamp) -> bool {
    let head = chain.records().last();
    head.filter(|head| head.manifest.core.action == Action::Delete)
        .and_then(signed_until)
        .is_some_and(|until| now >= until)
}

/// Whether the delete at the head of `chain` shows that no purge of this photo has ended. Its window is
/// open at `now`, and a purge before the end signs a delete that ends at once.
///
/// A clock that is before that delete is wrong, so it shows nothing.
pub(in crate::lifecycle) fn was_never_purged(chain: &ProvenanceChain, now: Timestamp) -> bool {
    let head = chain.records().last();
    let Some(head) = head.filter(|head| head.manifest.core.action == Action::Delete) else {
        return false;
    };
    let Ok(deleted_at) = head.manifest.core.timestamp.parse::<Timestamp>() else {
        return false;
    };
    let is_open = signed_until(head).is_none_or(|until| deleted_at < until && now < until);
    deleted_at <= now && is_open
}

/// Where a purge that has begun is recorded: `.library/purging/{uuid}`, outside the media
/// shards, where a client that predates it could take the file for an original.
const PURGING_DIR: &str = "purging";

/// Where an original on its way back from the server is held, below the library's root: a whole one
/// as `{asset}.{ext}`, and one still arriving under [`FETCH_STAGING_DIR`].
const FETCH_DIR: &str = ".library/fetch";

/// The directory, inside the one a fetch writes to, that holds decrypted originals still arriving
/// ([`fetch_staging_name`]).
pub const FETCH_STAGING_DIR: &str = ".capsule-restore";

/// The name of the file `asset_id`'s original at `ciphertext_hash` is decrypted into while it
/// arrives. A fetch that was cut off leaves it there, and a later one goes on from it. It leads
/// with the asset, so a purge finds it whichever original it is a part of.
#[must_use]
pub fn fetch_staging_name(asset_id: &Uuid, ciphertext_hash: &str) -> String {
    format!("{asset_id}.{ciphertext_hash}.opening")
}

fn purge_marker(root: &Path, asset_id: &Uuid) -> PathBuf {
    let dir = root.join(".library").join(PURGING_DIR);
    dir.join(asset_id.simple().to_string())
}

/// The assets with such a marker in the library at `root`, or `None` when that cannot be told.
pub(in crate::lifecycle) fn purges_begun(root: &Path) -> Option<HashSet<Uuid>> {
    let marked = match fs::read_dir(root.join(".library").join(PURGING_DIR)) {
        Ok(marked) => marked,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(HashSet::new()),
        Err(error) => {
            tracing::warn!(%error, "purge: the markers could not be listed; each asset is asked for");
            return None;
        }
    };
    marked
        .map(|entry| Some(asset_named(&entry.ok()?.path())))
        .collect::<Option<Vec<_>>>()
        .map(|named| named.into_iter().flatten().collect())
}

/// Remove a marker whose purge is finished or void. A failure leaves it for the next open,
/// which finds nothing left to remove, so it is logged and not returned.
fn remove_marker(marker: &Path) {
    if let Err(error) = fs::remove_file(marker) {
        tracing::warn!(marker = %marker.display(), %error, "purge: could not remove the marker");
    }
}

/// Remove `path` if it exists. A missing file is not an error: a purge that is retried after a
/// partial one finds some files already gone.
fn remove_if_present(path: &Path, removed: &mut usize) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => {
            *removed += 1;
            tracing::trace!(path = %path.display(), "purge: removed");
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(LifecycleError::Io(format!(
            "purge: removing {}: {error}",
            path.display()
        ))),
    }
}

impl Workspace {
    /// The directory `capsule` fetches originals of this library into before each is put in its
    /// place. A purge clears an asset's files from it.
    #[must_use]
    pub fn fetch_dir(&self) -> PathBuf {
        self.root.join(FETCH_DIR)
    }

    /// The decrypted copies a fetch of `asset_id` left in [`fetch_dir`](Self::fetch_dir), whole or
    /// cut off: every file there whose name leads with the asset.
    fn fetched_files(&self, asset_id: &Uuid) -> Result<Vec<PathBuf>> {
        let named = |path: &Path| {
            let name = path.file_name().and_then(|name| name.to_str())?;
            Uuid::parse_str(name.split('.').next()?).ok()
        };
        let whole = self.fetch_dir();
        let mut files = Vec::new();
        for dir in [whole.join(FETCH_STAGING_DIR), whole] {
            let failed = |e| LifecycleError::Io(format!("purge: listing {}: {e}", dir.display()));
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(failed(error)),
            };
            for entry in entries {
                let path = entry.map_err(failed)?.path();
                if named(&path) == Some(*asset_id) {
                    files.push(path);
                }
            }
        }
        Ok(files)
    }

    /// Remove each file an earlier build left cut off in [`fetch_dir`](Self::fetch_dir) under its
    /// ciphertext's address alone, `{hash}.opening`. No fetch goes on from one, and no purge can
    /// tell whose plaintext it is. A failure leaves the file for the next open, so it is logged and
    /// not returned.
    #[tracing::instrument(skip_all)]
    pub(in crate::lifecycle) fn remove_unnamed_fetches(&self) {
        let staging = self.fetch_dir().join(FETCH_STAGING_DIR);
        let entries = match fs::read_dir(&staging) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(staging = %staging.display(), %error, "workspace open: could not list the originals still arriving");
                return;
            }
        };
        let mut removed = 0;
        for path in entries.filter_map(|entry| Some(entry.ok()?.path())) {
            let unnamed = path
                .file_name()
                .and_then(|name| name.to_str()?.strip_suffix(".opening"))
                .is_some_and(|hash| Hash32::from_hex(hash).is_ok());
            if unnamed && let Err(error) = remove_if_present(&path, &mut removed) {
                tracing::warn!(%error, "workspace open: could not remove a cut-off fetch; the next open retries");
            }
        }
        if removed > 0 {
            tracing::info!(
                removed,
                "workspace open: removed cut-off fetches that name no asset"
            );
        }
    }

    /// How long a delete of `asset_id` keeps it: `retain_days`, or what its album keeps deleted
    /// photos for.
    pub(super) fn retention_window(
        &self,
        asset_id: &Uuid,
        retain_days: Option<i64>,
    ) -> SignedDuration {
        if let Some(days) = retain_days {
            // Timestamp arithmetic is absolute, so a retention "day" is exactly 24 h, the correct
            // semantic for a UTC retention window.
            return SignedDuration::from_secs(days.saturating_mul(24 * 60 * 60));
        }
        let album = self.assets.get(asset_id).map(|asset| asset.album_id);
        let secs = album.map_or(0, |album| self.album_retention_secs(&album));
        SignedDuration::from_secs(i64::try_from(secs).unwrap_or(i64::MAX))
    }

    /// `retain_days`, or as many as the album of `asset_id` was made to keep deleted photos when
    /// those are more: the window of an app that always asks for the same one.
    #[must_use]
    pub fn at_least_the_albums(&self, asset_id: &Uuid, retain_days: i64) -> i64 {
        let days = self.retention_window(asset_id, None).as_hours() / 24;
        if days > DEFAULT_RETENTION_DAYS {
            days.max(retain_days)
        } else {
            retain_days
        }
    }

    /// Soft-delete: emit a `delete` record carrying a signed retention window of `retain_days`, or
    /// `None` for the one its album was made with.
    pub fn soft_delete(
        &mut self,
        asset_id: &Uuid,
        retain_days: impl Into<Option<i64>>,
    ) -> Result<()> {
        let window = self.retention_window(asset_id, retain_days.into());
        self.append_lifecycle(
            asset_id,
            Action::Delete,
            Some(Deletion {
                until: until_in(window),
                departed: None,
            }),
            |_, _| {},
        )
    }

    /// `asset_id` once it is signed that it left its album: the `delete` that ends a move
    /// ([`move_to_album`](Self::move_to_album)), not written yet. It names `entry`, the one made from
    /// it, by their link. It keeps the ordinary window, so the album's
    /// other members, and the server until the photo's entry elsewhere is uploaded, keep the bytes
    /// as they would after any delete.
    pub(in crate::lifecycle) fn departed(
        &mut self,
        asset_id: &Uuid,
        entry: &Uuid,
    ) -> Result<AssetState> {
        let window = self.retention_window(asset_id, None);
        self.next_state(
            asset_id,
            Action::Delete,
            Some(Deletion {
                until: until_in(window),
                departed: Some(link(asset_id, entry)),
            }),
            |_, _| {},
        )
    }

    /// Restore a soft-deleted asset by this device's clock; see [`restore_at`](Self::restore_at).
    pub fn restore(&mut self, asset_id: &Uuid) -> Result<()> {
        self.restore_at(asset_id, Timestamp::now())
    }

    /// Restore a soft-deleted asset: emit a `trash-restore` record, judged at `now` by the window its
    /// own record signs. The server's may close later, because it starts when the delete reaches
    /// the server; a caller that has asked it uses [`restore_judged`](Self::restore_judged).
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an unknown asset, [`LifecycleError::NotInTrash`] for one
    /// that is not in the trash, and [`LifecycleError::RetentionElapsed`] at or after its signed
    /// `retention_until`. A refusal signs nothing. A photo that is back already and
    /// [left files behind](Self::left_behind) is not refused: it brings those.
    #[tracing::instrument(skip(self), fields(asset_id = %asset_id, now = %now))]
    pub fn restore_at(&mut self, asset_id: &Uuid, now: Timestamp) -> Result<()> {
        if !self.is_trashed(asset_id) && self.bring_left_behind(asset_id)? {
            return Ok(());
        }
        let entry = self.require_trashed(asset_id)?;
        if !entry.is_restorable_at(now) {
            let until = entry.retention_until.unwrap_or_default().to_string();
            tracing::warn!(retention_until = %until, "trash: restore refused, the retention window has closed");
            return Err(LifecycleError::RetentionElapsed {
                asset_id: *asset_id,
                retention_until: until,
            });
        }
        self.restore_judged(asset_id)
    }

    /// Restore a soft-deleted asset whose window the caller has already judged by the server's
    /// deadline.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an unknown asset and [`LifecycleError::NotInTrash`] for one
    /// that is not in the trash. A refusal signs nothing.
    pub fn restore_judged(&mut self, asset_id: &Uuid) -> Result<()> {
        self.require_trashed(asset_id)?;
        self.append_lifecycle(asset_id, Action::TrashRestore, None, |_, _| {})?;
        tracing::info!(%asset_id, "trash: restored");
        Ok(())
    }

    /// The trash entry `asset_id` is in, or `None` when it is unknown or not in the trash.
    pub fn trash_entry(&self, asset_id: &Uuid) -> Option<TrashEntry> {
        self.assets.get(asset_id).and_then(entry_of)
    }

    /// The trash as a user is shown it: [`trash`](Self::trash) without the assets a move left
    /// behind, for as long as the photo has another entry. Once it has none, what was left behind
    /// is all there is to restore. One that was edited since, whose edit has yet to reach the
    /// entry the photo went to because that one is not here, is shown too.
    #[must_use]
    pub fn trash_listing(&self) -> Vec<TrashEntry> {
        let mut entries = self.trash();
        entries.retain(|entry| {
            !entry.departed
                || self.holds_a_waiting_edit(&entry.asset_id)
                || self.photo_entries(&entry.asset_id).iter().all(|other| {
                    self.trash_entry(&other.asset_id)
                        .is_some_and(|other| other.departed)
                })
        });
        entries
    }

    /// Every asset in the trash, most recently deleted first (ties by id, for determinism).
    pub fn trash(&self) -> Vec<TrashEntry> {
        let mut entries: Vec<TrashEntry> = self.assets.values().filter_map(entry_of).collect();
        entries.sort_by(|a, b| {
            b.deleted_at
                .cmp(&a.deleted_at)
                .then(a.asset_id.cmp(&b.asset_id))
        });
        entries
    }

    /// What emptying the trash purges: every entry [`trash_listing`](Self::trash_listing) shows,
    /// and what a move left behind of a photo that is nowhere but in the trash. Without the second,
    /// emptying would only bring that to light, with the original still on the disk.
    ///
    /// An asset a newer version of Capsule wrote is never among them, since a purge refuses it.
    #[must_use]
    pub fn trash_to_empty(&self) -> Vec<TrashEntry> {
        let shown: BTreeSet<Uuid> = self
            .trash_listing()
            .iter()
            .map(|entry| entry.asset_id)
            .collect();
        let newer = |asset_id: &Uuid| self.newer.contains(asset_id);
        let mut entries = self.trash();
        entries.retain(|entry| {
            !newer(&entry.asset_id)
                && (shown.contains(&entry.asset_id)
                    || self
                        .photo_entries(&entry.asset_id)
                        .iter()
                        .all(|other| other.trashed && !newer(&other.asset_id)))
        });
        entries
    }

    /// What purging `assets` frees on this device. It reads the size of each file a purge would
    /// remove, and changes nothing. An asset whose files cannot be read says so in its own place,
    /// and the others are sized without it.
    #[tracing::instrument(skip_all, fields(assets = assets.len()))]
    #[must_use]
    pub fn purge_sizes(&self, assets: &[Uuid]) -> PurgeSizes {
        let mut superseded: HashMap<Uuid, Vec<PathBuf>> = HashMap::new();
        for held in self.superseded_originals() {
            superseded.entry(held.asset_id).or_default().push(held.path);
        }
        // Each shard directory is listed once, however many of the assets are in it.
        let mut shards = Shards::new();
        let doomed: Vec<Result<Vec<Doomed>>> = assets
            .iter()
            .map(|asset_id| {
                let held = superseded.remove(asset_id).unwrap_or_default();
                self.doomed_files(asset_id, held, &mut shards)
                    .inspect_err(|error| {
                        tracing::warn!(%asset_id, %error, "purge: an asset was not sized");
                    })
            })
            .collect();
        let total = freed(doomed.iter().flatten().flatten());
        tracing::debug!(bytes = total, "purge: sized");
        PurgeSizes {
            each: doomed
                .into_iter()
                .map(|files| files.map(|files| freed(files.iter())))
                .collect(),
            total,
        }
    }

    /// The files a purge of `asset_id` removes that are there, `superseded` among them.
    fn doomed_files(
        &self,
        asset_id: &Uuid,
        superseded: Vec<PathBuf>,
        shards: &mut Shards,
    ) -> Result<Vec<Doomed>> {
        let asset = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        self.ensure_in_place(asset_id)?;
        let dir = self.dir_of(asset);
        let pictures = self.pictures_dir(&dir);
        if !shards.contains_key(&pictures) {
            let mut by_asset: HashMap<String, Vec<PathBuf>> = HashMap::new();
            for (stem, path) in derivative_files(&pictures, |_| true)? {
                by_asset.entry(stem).or_default().push(path);
            }
            shards.insert(pictures.clone(), by_asset);
        }
        let mut files = superseded;
        files.extend(self.original_files(&dir, asset_id, Some(&asset.ext))?);
        files.extend(
            shards
                .get_mut(&pictures)
                .and_then(|shard| shard.remove(&asset_id.simple().to_string()))
                .unwrap_or_default(),
        );
        files.extend(self.record_files(&dir, asset_id)?);
        // A cache row may name a file the fixed layout has too.
        files.sort_unstable();
        files.dedup();
        let mut found = Vec::with_capacity(files.len());
        for path in files {
            match fs::symlink_metadata(&path) {
                Ok(meta) => found.push(Doomed {
                    bytes: meta.len(),
                    names: names_of(&meta),
                }),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(LifecycleError::Io(format!(
                        "purge: reading the size of {}: {error}",
                        path.display()
                    )));
                }
            }
        }
        Ok(found)
    }

    /// The trash entries whose signed retention window has closed at `now`: the retention
    /// sweep's input. Judged by `retention_until` alone, never by how long ago the delete was.
    ///
    /// A file that its photo [left behind](Self::left_behind) is not among them before the photo is.
    /// An asset a newer version of Capsule wrote is never among them. The delete read here may not
    /// be the last word on it, and a purge that waits for the app to be updated loses nothing.
    pub fn expired_trash(&self, now: Timestamp) -> Vec<TrashEntry> {
        let expired = self
            .trash()
            .into_iter()
            .filter(|entry| entry.is_expired_at(now) && !self.newer.contains(&entry.asset_id))
            .collect::<Vec<_>>();
        self.but_the_missed(expired)
    }

    /// `expired` without what a photo still misses, or would miss if it came back from the trash.
    fn but_the_missed(&self, mut expired: Vec<TrashEntry>) -> Vec<TrashEntry> {
        let ids: Vec<Uuid> = expired.iter().map(|entry| entry.asset_id).collect();
        let missed = self.still_missed(&ids);
        if !missed.is_empty() {
            tracing::warn!(
                ?missed,
                "trash: files that photos left behind are kept past their time"
            );
            expired.retain(|entry| !missed.contains(&entry.asset_id));
        }
        expired
    }

    /// The retention sweep's input after a sync: the entries past the deadline the server gave
    /// ([`FeedDrain::deadlines`]) at the instant [`FeedDrain::judged_at`] gives, less every held
    /// delete. Nothing at all
    /// when no sync drained the feed to its head (`drain` is `None`) or the drain saw no
    /// entry, which leaves no reading of the server's clock to judge by.
    ///
    /// Waiting for the drain means a restore on a later feed page lands before any deadline is
    /// judged, so the sweep never purges an asset that page restored. Judging by the server's
    /// clock alone means a device clock running ahead never purges early. A held delete (one
    /// the server has not indexed, [`FeedDrain::server_heads`]) never expires: the server has
    /// no window running for it, so only the user's own [`purge`](Self::purge) removes it.
    pub fn expired_trash_after_drain(&self, drain: Option<&FeedDrain>) -> Vec<TrashEntry> {
        let Some(drain) = drain else {
            tracing::debug!("trash: no drained feed; the retention sweep purges nothing");
            return Vec::new();
        };
        let Some(now) = drain.judged_at() else {
            tracing::debug!(
                "trash: the drain saw no server clock reading; the retention sweep purges nothing"
            );
            return Vec::new();
        };
        let mut held = 0usize;
        let expired: Vec<TrashEntry> = self
            .trash()
            .into_iter()
            .filter(|entry| !self.newer.contains(&entry.asset_id))
            .filter(|entry| {
                let deadline = drain.deadlines.get(&entry.asset_id);
                deadline.is_some_and(|deadline| now >= *deadline)
            })
            .filter(|entry| {
                let indexed = self.assets.get(&entry.asset_id).is_some_and(|asset| {
                    drain.indexes_delete_of(&entry.asset_id, asset.chain.records())
                });
                if !indexed {
                    held += 1;
                    tracing::debug!(asset_id = %entry.asset_id, retention_until = ?entry.retention_until, "trash: the server has not indexed this delete; held, so it never expires");
                }
                indexed
            })
            .collect();
        let expired = self.but_the_missed(expired);
        tracing::debug!(%now, expired = expired.len(), held, "trash: retention sweep judged after a drain");
        expired
    }

    /// Every asset this workspace has purged: the peering tombstones a backup import or a
    /// peer ingest must never resurrect.
    pub fn tombstones(&self) -> BTreeSet<Uuid> {
        self.purged.keys().copied().collect()
    }

    /// The head of a purged asset's kept provenance chain: the `delete` that ended it. After
    /// an early purge this is the shorter-retention re-issue, so a delivery that failed can be
    /// retried from it after [`purge`](Self::purge) returned, and after a reopen. `None` for
    /// an asset this workspace has not purged.
    pub fn purge_record(&self, asset_id: &Uuid) -> Option<&ProvenanceRecord> {
        self.purged
            .get(asset_id)
            .and_then(|chain| chain.records().last())
    }

    /// A purged asset's whole kept provenance chain, oldest first, headed by
    /// [`purge_record`](Self::purge_record). A held delivery reads the stretch after the
    /// server's head from it, so a `delete` the server never saw (and the shorter-retention
    /// re-issue an early purge appended) is sent from the tombstone once another device's
    /// upload of the create is indexed. `None` for an asset this workspace has not purged.
    pub fn purged_chain(&self, asset_id: &Uuid) -> Option<&[ProvenanceRecord]> {
        self.purged.get(asset_id).map(ProvenanceChain::records)
    }

    /// Purge a trashed asset by this device's clock; see [`purge_at`](Self::purge_at).
    pub fn purge(&mut self, asset_id: &Uuid) -> Result<PurgeOutcome> {
        self.purge_at(asset_id, Timestamp::now())
    }

    /// Hard-delete a trashed asset, judged at `now`.
    ///
    /// Before `retention_until` (an early purge, which the user asked for), a `delete` whose
    /// `retention_until` is `now` is signed and appended first: the server refuses a purge
    /// before the signed floor, so without the re-issue the server would keep the asset for the
    /// rest of the old window.
    ///
    /// Then the original, every derivative, every local cache entry, the signed sidecar and the
    /// sealed metadata blob are removed, and the asset leaves the index and this workspace. The
    /// provenance chain stays on disk: it is the record that the asset was deleted, and without
    /// it the purge could not be told from a lost file. The import records stay as they are too: they
    /// are the history of the runs (organization/deletion, rule P8). The original goes first, so a failure
    /// part-way leaves the asset in the trash for a retry rather than its bytes behind a
    /// vanished row. A marker written before the first removal lets the next open finish a
    /// purge the process did not live to finish.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an unknown asset, [`LifecycleError::NotInTrash`] for one
    /// that is not in the trash (a purge never skips the trash), [`LifecycleError::NewerVersion`]
    /// for one a newer version of Capsule wrote, expired or not, [`LifecycleError::Io`] when a file
    /// cannot be removed, and [`LifecycleError::Db`] when the index cannot be updated.
    #[tracing::instrument(skip(self), fields(asset_id = %asset_id, now = %now))]
    pub fn purge_at(&mut self, asset_id: &Uuid, now: Timestamp) -> Result<PurgeOutcome> {
        let entry = self.require_trashed(asset_id)?;
        // Here and not only where the re-issue is signed: an expired delete at the head signs nothing.
        self.ensure_editable(asset_id)?;
        // The kept chain is a tombstone by the delete at its head. An edit in the trash comes after that.
        let is_headed_by_delete = {
            let head = self.assets[asset_id].chain.records().last();
            head.is_some_and(|head| head.manifest.core.action == Action::Delete)
        };
        let reissue = if entry.is_expired_at(now) && is_headed_by_delete {
            None
        } else {
            self.append_lifecycle(
                asset_id,
                Action::Delete,
                Some(Deletion {
                    until: now.to_string(),
                    departed: went_to(&self.assets[asset_id]),
                }),
                |_, _| {},
            )?;
            tracing::info!(previous = ?entry.retention_until, "trash: signed the delete that a purge ends with");
            self.assets[asset_id].chain.records().last().cloned()
        };

        let marker = self.mark_purging(asset_id)?;
        let Removed {
            files: removed_files,
            pictures_not_found,
        } = self.remove_asset_files(asset_id)?;
        self.remove_index_rows(asset_id)?;
        remove_marker(&marker);
        if let Some(asset) = self.assets.remove(asset_id) {
            // The peering tombstone: the kept chain, headed by its `delete`, which a reopen
            // reads back from the provenance file.
            self.purged.insert(*asset_id, asset.chain);
        }
        tracing::info!(
            removed_files,
            reissued = reissue.is_some(),
            "trash: purged; provenance chain kept"
        );
        Ok(PurgeOutcome {
            asset_id: *asset_id,
            reissue,
            removed_files,
            pictures_not_found,
        })
    }

    /// The asset's trash entry, or why it has none.
    fn require_trashed(&self, asset_id: &Uuid) -> Result<TrashEntry> {
        let asset = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        entry_of(asset).ok_or(LifecycleError::NotInTrash(*asset_id))
    }

    /// Remove every file of `asset_id` but its provenance, receipt and attestation logs.
    fn remove_asset_files(&self, asset_id: &Uuid) -> Result<Removed> {
        let asset = &self.assets[asset_id];
        let dir = self.dir_of(asset);
        self.remove_superseded(asset_id)?;
        self.remove_files_in(&dir, asset_id, Some(&asset.ext))
    }

    /// [`remove_asset_files`](Self::remove_asset_files) from the shard directory alone, for an
    /// asset this workspace has not restored. `ext` is the original's, when one is left.
    fn remove_files_in(&self, dir: &Path, asset_id: &Uuid, ext: Option<&str>) -> Result<Removed> {
        let mut removed = 0;
        // Before anything goes: a purge that cannot see the pictures would leave them behind.
        let simple = asset_id.simple().to_string();
        let pictures = derivative_files(&self.pictures_dir(dir), |stem| stem == simple)?;
        let pictures_not_found = pictures.is_empty() && names_pictures(dir, *asset_id);
        if pictures_not_found {
            tracing::warn!(%asset_id, root = %self.derivatives.path().display(), "purge: the pictures of this asset were not found; a check with a repair removes them once they are there");
        }
        for path in self.original_files(dir, asset_id, ext)? {
            remove_if_present(&path, &mut removed)?;
        }
        #[cfg(test)]
        super::super::import::inject_write_fault(super::super::import::WriteFault::PurgeSidecar)?;

        for (_, path) in pictures {
            remove_if_present(&path, &mut removed)?;
        }
        for path in self.record_files(dir, asset_id)? {
            remove_if_present(&path, &mut removed)?;
        }
        self.record_copy().forget(asset_id);
        Ok(Removed {
            files: removed,
            pictures_not_found,
        })
    }

    /// Where the plaintext of `asset_id`'s original may be, in the order a purge removes it: the
    /// original in the shard directory `dir`, then what a fetch left. `ext` is the original's, when
    /// one is left.
    fn original_files(
        &self,
        dir: &Path,
        asset_id: &Uuid,
        ext: Option<&str>,
    ) -> Result<Vec<PathBuf>> {
        let mut files: Vec<PathBuf> = ext
            .map(|ext| dir.join(original_name(asset_id, ext)))
            .into_iter()
            .collect();
        files.extend(self.fetched_files(asset_id)?);
        Ok(files)
    }

    /// Where the rest of `asset_id` but its pictures may be, in the order a purge removes it:
    /// the cache entries, the record of its derivatives, then the sidecar and the metadata blobs in the shard directory `dir`.
    fn record_files(&self, dir: &Path, asset_id: &Uuid) -> Result<Vec<PathBuf>> {
        let mut files = self.cache_paths(asset_id)?;
        files.push(Record::DerivativeManifests.path_in(dir, asset_id));
        files.push(Record::Sidecar.path_in(dir, asset_id));
        files.push(Record::SealedMetadata.path_in(dir, asset_id));
        files.push(Record::CreateMetadata.path_in(&dir.join(CREATE_METADATA_DIR), asset_id));
        Ok(files)
    }

    /// Drop the purged asset's index rows.
    fn remove_index_rows(&self, asset_id: &Uuid) -> Result<()> {
        let id = asset_id.to_string();
        let db = &self.library.db;
        db.purge_asset(&id)
            .and_then(|()| db.delete_embeddings_for(&id))
            .map_err(|e| LifecycleError::Db(e.to_string()))
    }

    /// Durably record that `asset_id`'s purge has begun, before any of its files goes. The
    /// marker holds the hash of the chain head being purged, so one left behind can never
    /// purge an asset that was restored, or deleted again, since.
    fn mark_purging(&self, asset_id: &Uuid) -> Result<PathBuf> {
        let marker = purge_marker(&self.root, asset_id);
        let io = |e: std::io::Error| LifecycleError::Io(format!("purge: marking: {e}"));
        let dir = self.root.join(".library").join(PURGING_DIR);
        if !dir.is_dir() {
            fs::create_dir_all(&dir).map_err(io)?;
            sync_dir(&self.root.join(".library")).map_err(io)?;
        }
        let head = self.assets[asset_id].chain.records().last();
        let head = head.map(|record| record.record_hash().to_hex());
        write_durable(&marker, head.unwrap_or_default().as_bytes()).map_err(io)?;
        tracing::debug!(%asset_id, "purge: marked as begun");
        Ok(marker)
    }

    /// Finish the purge that a killed process began on the asset whose chain is at
    /// `provenance`, and return its tombstone. `None` when no purge of this chain head was
    /// begun; a marker that names another head is stale and is dropped. `None` too, with the marker
    /// left for a later version, when a newer one wrote the asset.
    #[tracing::instrument(skip_all, fields(%asset_id))]
    pub(in crate::lifecycle) fn resume_purge(
        &self,
        provenance: &Path,
        asset_id: Uuid,
    ) -> Result<Option<(Uuid, ProvenanceChain)>> {
        let Some(dir) = provenance.parent() else {
            return Ok(None);
        };
        let marker = purge_marker(&self.root, &asset_id);
        let Ok(marked) = fs::read_to_string(&marker) else {
            return Ok(None);
        };
        if let Some(newer) = newer_files(dir, &asset_id) {
            tracing::warn!(%newer, "purge: a newer version wrote this asset; the purge begun is left to it");
            return Ok(None);
        }
        let chain = read_chain(provenance)?;
        let begun = chain.records().last().is_some_and(|head| {
            head.manifest.core.action == Action::Delete && head.record_hash().to_hex() == marked
        });
        if !begun {
            tracing::warn!("purge: a marker names an older chain head; dropped, nothing purged");
            remove_marker(&marker);
            return Ok(None);
        }
        // Whoever moved the files since may have left the original, or a second set, elsewhere.
        let names = OriginalNames::default();
        let is_home =
            match self.restore_one_asset(dir, asset_id, &Records::read(dir, &asset_id), &names) {
                Ok(asset) => {
                    self.home_of(dir, &asset, &names) == dir && !self.is_apart(dir, &asset, &names)
                }
                // The sidecar goes after the original, so what is left here is not much.
                Err(_) => is_month_folder(&self.root, dir),
            };
        if !is_home {
            tracing::warn!(dir = %dir.display(), "purge: the files of an asset whose purge was begun are in another folder; it waits until they are back");
            return Ok(None);
        }
        let ext = names.ending(dir, &asset_id);
        let removed_files = self.remove_files_in(dir, &asset_id, ext.as_deref())?.files;
        self.remove_index_rows(&asset_id)?;
        remove_marker(&marker);
        tracing::info!(removed_files, "purge: finished one that was interrupted");
        Ok(Some((asset_id, chain)))
    }

    /// Every local cache path `asset_id` may occupy: the `index/` tree's fixed layout and every
    /// path the cache table recorded for it. A recorded path outside this library is skipped
    /// rather than trusted, so a corrupt row cannot point a purge at someone else's file.
    pub(in crate::lifecycle) fn cache_paths(&self, asset_id: &Uuid) -> Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        for size in [
            ThumbnailSize::Xs,
            ThumbnailSize::S,
            ThumbnailSize::M,
            ThumbnailSize::L,
            ThumbnailSize::Xl,
            ThumbnailSize::O,
        ] {
            let base = thumbnail_path(&self.root, asset_id, size);
            for ext in ["jxl", "webp"] {
                paths.push(base.with_extension(ext));
            }
        }
        paths.push(meta_cache_path(&self.root, asset_id));
        paths.push(transcode_h264_path(&self.root, asset_id));
        paths.push(transcode_live_path(&self.root, asset_id));

        let rows = self
            .library
            .db
            .representations_for(&asset_id.to_string())
            .map_err(|e| LifecycleError::Db(e.to_string()))?;
        for row in rows {
            if let Some(path) = recorded_path_within(&self.root, Path::new(&row.path)) {
                paths.push(path);
            } else {
                tracing::warn!(path = %row.path, tier = %row.tier, "purge: cache row names a path outside the library; left alone");
            }
        }
        Ok(paths)
    }
}

#[cfg(test)]
mod tests;
