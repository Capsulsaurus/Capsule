//! The sync-fed local store: the durable half of `capsule sync`.
//!
//! `capsule-sdk`'s [`SyncState`] is the *pure* anti-rewind state
//! machine; it is network-free and, by itself, in-memory. This
//! module is the CLI's durable backing for it: it rehydrates a `SyncState` from the
//! CLI's SQLite (the opaque cursor plus the per-album high-water marks, the latter
//! *derived* from `MAX(sync_seq)` so every applied entry re-establishes the mark),
//! and it lands each validated [`SyncPage`] into the `synced_assets` table that
//! `capsule list` queries client-side.
//!
//! Only an asset whose records verified is listed ([`crate::syncverify`]). Any other entry is kept in
//! `synced_held` with the reason, and changes nothing that was verified for its asset.
//!
//! Persistence is validate-then-apply, mirroring the SDK: the caller applies a page
//! to the in-memory `SyncState` first (which enforces anti-rewind), and only a page
//! that passed is handed here to persist. Each page is written in one transaction —
//! all its assets plus the advanced cursor — so a crash never leaves the cursor
//! ahead of the assets it names.

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::provenance::{Action, ProvenanceRecord};
use capsule_library::lifecycle::VerifiedHead;
use capsule_sdk::sync::{
    ChangeKind, FeedEntry, HeldHead, SyncCursor, SyncPage, SyncState, served_head,
};
use jiff::{SignedDuration, Timestamp};
use rusqlite::OptionalExtension;
use thiserror::Error;
use tracing::instrument;
use uuid::Uuid;

use crate::db::{DbError, LocalDb};
use crate::peering_state::{feed_asset_uuid, record_purged};
use crate::syncverify::{Claim, Hold, HoldState, newer_version};

/// The singleton row id for the one opaque feed cursor.
const CURSOR_ROW_ID: i64 = 0;

/// How long an asset waits for its album's key before the user is told
/// ([Three Outcomes](https://docs/design/cryptography/write-authorization/#three-outcomes)). The key
/// comes from another device of the account, which may be switched off for some days.
pub const KEY_WAIT_LIMIT: SignedDuration = SignedDuration::from_hours(7 * 24);

/// Everything the sync store can fail with.
#[derive(Debug, Error)]
pub enum SyncStoreError {
    /// A database operation failed.
    #[error("sync store database error: {0}")]
    Db(#[from] DbError),
    /// A stored id was not valid base64 (store corruption).
    #[error("corrupt stored id {value:?}: {source}")]
    CorruptId {
        /// The offending stored value.
        value: String,
        /// The decode error.
        source: base64::DecodeError,
    },
}

/// Base64 the feed's opaque id bytes for lossless text storage.
fn encode_id(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Recover the feed's opaque id bytes from their stored base64 form.
pub(crate) fn decode_id(value: &str) -> Result<Vec<u8>, SyncStoreError> {
    base64::engine::general_purpose::STANDARD
        .decode(value)
        .map_err(|source| SyncStoreError::CorruptId {
            value: value.to_string(),
            source,
        })
}

/// The stable string form of a change kind, as stored and displayed.
fn kind_label(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Created => "created",
        ChangeKind::Updated => "metadata_updated",
        ChangeKind::Deleted => "deleted",
    }
}

/// Rehydrate a [`SyncState`] from the durable store. A fresh store yields the first-sync sentinel.
pub async fn load_sync_state(db: &LocalDb) -> Result<SyncState, SyncStoreError> {
    let (stored, albums) = db
        .call(|conn| {
            let stored: Option<(Vec<u8>, Option<i64>)> = conn
                .query_row(
                    "SELECT cursor, epoch FROM sync_cursor WHERE id = ?1",
                    [CURSOR_ROW_ID],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let mut stmt = conn.prepare(
                "SELECT album_id, sync_seq FROM synced_assets \
                 UNION ALL SELECT album_id, sync_seq FROM synced_held",
            )?;
            let albums = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok((stored, albums))
        })
        .await?;
    // A cursor stored with no epoch is one from before the store kept it: epoch 0, so the next
    // one the server names is above it.
    let epoch = stored.as_ref().map(|(_, epoch)| epoch.unwrap_or(0) as u64);
    let cursor = stored.map_or_else(SyncCursor::start, |(cursor, _)| {
        SyncCursor::from_bytes(cursor)
    });

    // The per-album high-water mark is MAX(sync_seq) — every applied entry was
    // recorded, so this reconstructs the anti-rewind floor exactly.
    let mut high_water: HashMap<Vec<u8>, u64> = HashMap::new();
    for (album_id, sync_seq) in albums {
        let album = decode_id(&album_id)?;
        let seq = sync_seq as u64;
        let slot = high_water.entry(album).or_insert(0);
        *slot = (*slot).max(seq);
    }

    Ok(SyncState::restore(cursor, high_water).in_epoch(epoch))
}

/// Start the durable sync state over in sync `epoch`, which the server moved the library to
/// (#697): the stored cursor goes back to the start, the store is marked as resyncing and every
/// synced asset's `sync_seq` is zeroed, in one transaction.
///
/// The rows stay, and so does each asset's head: the anti-rewind floor [`load_sync_state`]
/// derives goes, because the rebuilt numbering may sit below it, and what the resync delivers is
/// judged against the heads instead ([`held_heads`]). The mark outlives a run that stops half
/// way, so the pages after the break are judged the same way ([`finish_resync`] clears it).
pub async fn begin_resync(db: &LocalDb, epoch: u64) -> Result<(), SyncStoreError> {
    db.call(move |conn| {
        let txn = conn.transaction()?;
        txn.execute(
            "INSERT INTO sync_cursor (id, cursor, epoch, resyncing) VALUES (?1, x'', ?2, 1) \
             ON CONFLICT (id) DO UPDATE SET cursor = x'', epoch = excluded.epoch, resyncing = 1",
            rusqlite::params![CURSOR_ROW_ID, epoch as i64],
        )?;
        txn.execute("UPDATE synced_assets SET sync_seq = 0", [])?;
        txn.execute("UPDATE synced_held SET sync_seq = 0", [])?;
        txn.commit()
    })
    .await?;
    tracing::info!(
        epoch,
        "the sync cursor and high-water marks were reset for a new sync epoch"
    );
    Ok(())
}

/// Whether a resync has begun and not yet reached the feed's head.
pub async fn is_resyncing(db: &LocalDb) -> Result<bool, SyncStoreError> {
    Ok(db
        .call(|conn| {
            conn.query_row(
                "SELECT resyncing FROM sync_cursor WHERE id = ?1",
                [CURSOR_ROW_ID],
                |row| row.get(0),
            )
            .optional()
        })
        .await?
        .unwrap_or(false))
}

/// Record that the resync reached the feed's head.
pub async fn finish_resync(db: &LocalDb) -> Result<(), SyncStoreError> {
    db.call(|conn| {
        conn.execute(
            "UPDATE sync_cursor SET resyncing = 0 WHERE id = ?1",
            [CURSOR_ROW_ID],
        )
    })
    .await?;
    Ok(())
}

/// The head held for every asset that has one, by the feed's own id bytes.
pub async fn held_heads(db: &LocalDb) -> Result<HashMap<Vec<u8>, HeldHead>, SyncStoreError> {
    let rows = db
        .call(|conn| {
            let mut stmt = conn.prepare(
                "SELECT asset_id, head, tombstoned FROM synced_assets WHERE head IS NOT NULL",
            )?;
            stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, [u8; 32]>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .await?;
    rows.into_iter()
        .map(|(asset, head, deleted)| {
            let held = HeldHead {
                hash: Hash32::from_bytes(head),
                deleted,
            };
            Ok((decode_id(&asset)?, held))
        })
        .collect()
}

/// What a feed entry says about the asset's retention window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retention {
    /// The asset is live, or its delete names no deadline this device can read: nothing to
    /// purge on.
    Open,
    /// The asset is in trash until this deadline, in unix seconds rounded up.
    Until(i64),
    /// The server says it has purged the asset: its window has closed whatever any clock says.
    Purged,
}

impl Retention {
    /// The deadline the store keeps for it.
    fn stored(self) -> Option<i64> {
        match self {
            Self::Open => None,
            Self::Until(until) => Some(until),
            Self::Purged => Some(PURGED_DEADLINE),
        }
    }
}

/// The deadline stored for a [`Retention::Purged`] asset: one every judging time has passed, so
/// the sweep ([`record_elapsed_purges`]) records it on its next run, like any closed window.
const PURGED_DEADLINE: i64 = i64::MIN;

/// The retention window `entry` names. Only a `Deleted` entry has one.
///
/// A tombstone carrying the server's purge signal is [`Retention::Purged`] on that signal alone
/// (#885): the server purges only once the window has closed, so this is how a device that first
/// syncs after a purge, and so never saw the delete record, records its tombstone.
///
/// Otherwise the server serves a tombstone with its signed delete record as the manifest, whose
/// `retention_until` is the deadline after which the server refuses a `trash-restore`
/// ([Organization § Retention Window]). A delete with no manifest, or whose record does not
/// decode, is not a delete of this asset, or names no readable deadline is [`Retention::Open`]:
/// a tombstone is permanent, so a delete this device cannot read is left in trash rather than
/// recorded. That includes every tombstone from a server that predates serving the record or the
/// signal, and one whose record the server could not produce, since none is positive evidence of
/// a purge.
///
/// [Organization § Retention Window]: https://docs/design/organization/#retention-window
fn retention_of(entry: &FeedEntry) -> Retention {
    if entry.kind != ChangeKind::Deleted {
        return Retention::Open;
    }
    if entry.purged {
        tracing::debug!("sync: the server has purged a deleted asset; its window has closed");
        return Retention::Purged;
    }
    if entry.manifest_cbor.is_empty() {
        tracing::debug!("sync: a delete carries no manifest; it is held in trash with no deadline");
        return Retention::Open;
    }
    deadline_of(&entry.manifest_cbor, &entry.asset_id)
}

/// The retention window the delete record `manifest_cbor` of `asset` names.
fn deadline_of(manifest_cbor: &[u8], asset: &[u8]) -> Retention {
    let record = match ProvenanceRecord::decode(manifest_cbor) {
        Ok(record) => record,
        Err(error) => {
            tracing::warn!(%error, "sync: a delete's manifest does not decode; it is held in trash with no deadline");
            return Retention::Open;
        }
    };
    let core = &record.manifest.core;
    if core.action != Action::Delete || feed_asset_uuid(asset) != Some(record.asset_id) {
        tracing::warn!(asset = %record.asset_id, action = ?core.action, "sync: a delete's manifest is not a delete of this asset; it is held in trash with no deadline");
        return Retention::Open;
    }
    let Some(until) = core.retention_until.as_deref() else {
        return Retention::Open;
    };
    match until.parse::<Timestamp>() {
        Ok(until) => Retention::Until(ceil_second(until)),
        Err(error) => {
            tracing::warn!(asset = %record.asset_id, until, %error, "sync: a delete's retention_until does not parse; it is held in trash with no deadline");
            Retention::Open
        }
    }
}

/// `at` in unix seconds, rounded up: a deadline read this way never passes early.
fn ceil_second(at: Timestamp) -> i64 {
    let second = at.as_second();
    if at.subsec_nanosecond() > 0 {
        second.saturating_add(1)
    } else {
        second
    }
}

/// The latest `changed_at` among `page`'s entries, or `None` when none parses. A `changed_at`
/// is a reading of the server's clock, the one that refuses a late `trash-restore`, and the
/// latest one a drain saw is the only instant retention deadlines are judged at
/// ([`record_elapsed_purges`]): never this device's clock, which running ahead would record a
/// purge early and then refuse a peer's copy of an asset the server restored in time.
#[must_use]
pub fn latest_changed_at(page: &SyncPage) -> Option<Timestamp> {
    page.entries
        .iter()
        .filter_map(|entry| entry.changed_at.parse::<Timestamp>().ok())
        .max()
}

/// Land a validated page: upsert every asset and advance the stored cursor, in one transaction.
/// Returns the number of entries applied.
///
/// A `Deleted` entry marks the asset tombstoned and stores its retention deadline, the
/// `retention_until` of its delete record: a delete moves the asset to trash, which a
/// `trash-restore` reverses until that deadline, so the delete alone is not a peering tombstone.
/// A tombstone carrying the server's purge signal stores a deadline that has always passed.
/// Any other entry clears the deadline, which is how a restore takes the asset out of the sweep.
/// An entry whose asset is in `kept` moves only the asset's position: what is held for it stands,
/// because the entry does not descend from it ([`continuity`](capsule_sdk::sync::continuity)).
/// An entry in `held` did not verify: it is kept with its reason, and it too moves only the
/// position. Every other entry that serves a record becomes the asset's head, verified. A purge
/// serves none: it tombstones the asset and leaves whether it was verified as it was.
///
/// What is held from a newer version of Capsule is let go only by the server's purge, or by an
/// entry that is its record, follows it, or comes from a newer version too. Any other may be what
/// a rebuilt server went back to, and this build cannot say: it lands as above beside what is held,
/// which a later version judges.
///
/// Landing a page records no purge: a restore of the same asset may sit on a later page, so the
/// sweep ([`record_elapsed_purges`]) runs only once the drain has reached the feed's head.
#[instrument(level = "debug", skip_all, fields(entries = page.entries.len()), err)]
pub async fn persist_page<S: std::hash::BuildHasher, H: std::hash::BuildHasher>(
    db: &LocalDb,
    page: &SyncPage,
    kept: &HashSet<Vec<u8>, S>,
    held: &HashMap<Vec<u8>, Hold, H>,
) -> Result<usize, SyncStoreError> {
    let rows: Vec<SyncedAssetRow> = page
        .entries
        .iter()
        .map(|entry| SyncedAssetRow {
            asset_id: encode_id(&entry.asset_id),
            album_id: encode_id(&entry.album_id),
            sync_seq: entry.sync_seq as i64,
            kind: kind_label(entry.kind).to_string(),
            original_held: entry.original_held,
            tombstoned: entry.kind == ChangeKind::Deleted,
            retention_until: retention_of(entry).stored(),
            head: served_head(entry).map(|head| head.as_bytes().to_vec()),
            wrapped_key: wrapped_key_of(&entry.manifest_cbor),
            verified: !is_bare_purge(entry),
        })
        .collect();
    // The records each entry is known to stand at or past: its own and the one that names. `None`
    // is the server's purge, which stands past any.
    let supersedes: HashMap<String, Option<[Option<Hash32>; 2]>> = page
        .entries
        .iter()
        .map(|entry| {
            let records = (!is_bare_purge(entry)).then(|| {
                let prior = ProvenanceRecord::decode(&entry.manifest_cbor)
                    .ok()
                    .and_then(|record| record.prior_provenance_hash);
                [Some(hash_bytes(&entry.manifest_cbor)), prior]
            });
            (encode_id(&entry.asset_id), records)
        })
        .collect();
    let cursor = page.next_cursor.as_bytes().to_vec();
    let epoch = page.sync_epoch as i64;
    let kept: HashSet<String> = kept.iter().map(|asset| encode_id(asset)).collect();
    let held: HashMap<String, (HeldRow, Hold)> = page
        .entries
        .iter()
        .filter_map(|entry| {
            let hold = held.get(&entry.asset_id)?.clone();
            Some((encode_id(&entry.asset_id), (HeldRow::new(entry), hold)))
        })
        .collect();
    let applied = rows
        .iter()
        .filter(|row| !kept.contains(&row.asset_id) && !held.contains_key(&row.asset_id))
        .count();

    db.call(move |conn| {
        let txn = conn.transaction()?;
        {
            let mut keep = txn.prepare(
                "UPDATE synced_assets SET album_id = ?2, sync_seq = ?3 WHERE asset_id = ?1",
            )?;
            let mut release = txn.prepare("DELETE FROM synced_held WHERE asset_id = ?1")?;
            let mut stay = txn.prepare(
                "UPDATE synced_held SET album_id = ?2, sync_seq = ?3 WHERE asset_id = ?1",
            )?;
            for row in &rows {
                let newer = newer_record_held(&txn, &row.asset_id)?;
                if let Some((entry, hold)) = held.get(&row.asset_id) {
                    match newer.filter(|_| hold.reason != Hold::NEWER) {
                        None => entry.hold(&txn, &row.asset_id, hold)?,
                        // The app was updated and reads the one held, but could not judge this one:
                        // an edit would still fork the asset.
                        Some(record)
                            if hold.state == HoldState::Pending
                                && newer_version(&record).is_none() =>
                        {
                            entry.hold(&txn, &row.asset_id, &hold.still_newer())?;
                        }
                        Some(_) => {
                            stay.execute(rusqlite::params![
                                row.asset_id,
                                row.album_id,
                                row.sync_seq
                            ])?;
                        }
                    }
                    continue;
                }
                let stays = newer.is_some_and(|record| {
                    kept.contains(&row.asset_id)
                        || !supersedes[&row.asset_id]
                            .is_none_or(|records| records.contains(&Some(hash_bytes(&record))))
                });
                if stays {
                    tracing::info!(
                        asset = %row.asset_id,
                        "sync: what a newer version wrote stays held; this entry does not follow it"
                    );
                    stay.execute(rusqlite::params![row.asset_id, row.album_id, row.sync_seq])?;
                } else {
                    // What was held for it is older than this entry.
                    release.execute([&row.asset_id])?;
                }
                if kept.contains(&row.asset_id) {
                    keep.execute(rusqlite::params![row.asset_id, row.album_id, row.sync_seq])?;
                    continue;
                }
                row.upsert(&txn)?;
            }
        }
        txn.execute(
            "INSERT INTO sync_cursor (id, cursor, epoch) VALUES (?1, ?2, ?3) \
             ON CONFLICT (id) DO UPDATE SET cursor = excluded.cursor, epoch = excluded.epoch",
            rusqlite::params![CURSOR_ROW_ID, cursor, epoch],
        )?;
        txn.commit()
    })
    .await?;
    Ok(applied)
}

/// Record as purged every asset in trash whose retention deadline has passed at `at`, and return
/// how many there are. Only a delete that verified counts, or a purge the server states. A delete
/// with a record from a newer version of Capsule held beside it does not: that record may be the
/// restore. The server refuses a `trash-restore` at or after the deadline, by its own clock, and a purge ends the asset, so once the deadline has passed nothing brings the asset
/// back and no peer may ([`record_purged`]). An asset whose id is not a UUID is skipped: no peer
/// can name it. A swept row's deadline is cleared once its tombstone is written, so each purge is
/// recorded once; recording an asset again would keep its first record anyway, so the sweep is
/// safe to repeat. A sync run runs it once the drain has reached the feed's head, and only
/// then: a delete on one page may be restored on a later one, and the restore clears the
/// deadline only when that page lands. `at` is the latest server `changed_at` the drain saw
/// ([`latest_changed_at`]), so a run that landed no entry has no reading to judge by and does
/// not sweep: a window the server's clock has closed is recorded by the next drain that lands
/// one, and a late record loses nothing.
///
/// # Errors
///
/// [`SyncStoreError::Db`] when the store cannot be read or written,
/// [`SyncStoreError::CorruptId`] when a stored id does not decode.
#[instrument(level = "debug", skip(db), err)]
pub async fn record_elapsed_purges(db: &LocalDb, at: Timestamp) -> Result<usize, SyncStoreError> {
    let judged_at = at.as_second();
    let rows: Vec<String> = db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT asset_id FROM synced_assets \
                 WHERE tombstoned = 1 AND retention_until <= ?1 \
                 AND (retention_until = ?2 OR (verified = 1 AND asset_id NOT IN \
                 (SELECT asset_id FROM synced_held WHERE reason = ?3)))",
            )?;
            stmt.query_map(
                rusqlite::params![judged_at, PURGED_DEADLINE, Hold::NEWER],
                |row| row.get(0),
            )?
            .collect::<Result<Vec<_>, _>>()
        })
        .await?;
    let mut elapsed: Vec<Uuid> = Vec::with_capacity(rows.len());
    for asset_id in &rows {
        if let Some(asset) = feed_asset_uuid(&decode_id(asset_id)?) {
            elapsed.push(asset);
        } else {
            tracing::debug!(
                %asset_id,
                "sync: an elapsed asset's id is not a UUID, so no peer can offer it"
            );
        }
    }
    if !elapsed.is_empty() {
        record_purged(db, &elapsed, at).await?;
    }
    if !rows.is_empty() {
        // Recorded, so off the sweep: the next run does not record them again. Cleared after the
        // record, so a crash between the two only repeats a record that keeps its first stamp.
        db.call(move |conn| {
            conn.execute(
                "UPDATE synced_assets SET retention_until = NULL \
                 WHERE tombstoned = 1 AND retention_until <= ?1 \
                 AND (retention_until = ?2 OR (verified = 1 AND asset_id NOT IN \
                 (SELECT asset_id FROM synced_held WHERE reason = ?3)))",
                rusqlite::params![judged_at, PURGED_DEADLINE, Hold::NEWER],
            )
        })
        .await?;
    }
    tracing::debug!(
        %at,
        elapsed = elapsed.len(),
        "sync: elapsed retention windows are recorded as purges"
    );
    Ok(elapsed.len())
}

/// The record held for the asset stored as `asset_id`, when a newer version of Capsule wrote it.
fn newer_record_held(
    conn: &rusqlite::Connection,
    asset_id: &str,
) -> rusqlite::Result<Option<Vec<u8>>> {
    conn.prepare_cached("SELECT record FROM synced_held WHERE asset_id = ?1 AND reason = ?2")?
        .query_row([asset_id, Hold::NEWER], |row| row.get(0))
        .optional()
}

/// What the record `cbor` binds of a wrapped file key, as stored beside the head it is.
fn wrapped_key_of(cbor: &[u8]) -> Option<Vec<u8>> {
    let record = ProvenanceRecord::decode(cbor).ok()?;
    let binding = record.manifest.core.wrapped_key_binding()?;
    Some(binding.as_bytes().to_vec())
}

/// A `synced_assets` row as stored: ids in their base64 text form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyncedAssetRow {
    pub(crate) asset_id: String,
    pub(crate) album_id: String,
    pub(crate) sync_seq: i64,
    pub(crate) kind: String,
    pub(crate) original_held: bool,
    pub(crate) tombstoned: bool,
    pub(crate) retention_until: Option<i64>,
    pub(crate) head: Option<Vec<u8>>,
    /// The wrapped key the head binds, and `None` for a derived one.
    pub(crate) wrapped_key: Option<Vec<u8>>,
    pub(crate) verified: bool,
}

impl SyncedAssetRow {
    /// Write the row over what is there. An entry that serves no record leaves the head, and
    /// whether the asset was verified, as they were; a head nothing verified goes with it.
    fn upsert(&self, conn: &rusqlite::Connection) -> rusqlite::Result<()> {
        conn.prepare_cached(
            "INSERT INTO synced_assets \
             (asset_id, album_id, sync_seq, kind, original_held, tombstoned, \
              retention_until, head, verified, wrapped_key) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT (asset_id) DO UPDATE SET \
             album_id = excluded.album_id, sync_seq = excluded.sync_seq, \
             kind = excluded.kind, original_held = excluded.original_held, \
             tombstoned = excluded.tombstoned, retention_until = excluded.retention_until, \
             head = CASE WHEN excluded.verified OR synced_assets.verified \
                    THEN COALESCE(excluded.head, synced_assets.head) END, \
             wrapped_key = CASE WHEN excluded.head IS NULL \
                    THEN synced_assets.wrapped_key ELSE excluded.wrapped_key END, \
             verified = MAX(excluded.verified, synced_assets.verified)",
        )?
        .execute(rusqlite::params![
            self.asset_id,
            self.album_id,
            self.sync_seq,
            self.kind,
            self.original_held,
            self.tombstoned,
            self.retention_until,
            self.head,
            self.verified,
            self.wrapped_key,
        ])?;
        Ok(())
    }
}

/// Run `sql`, a `SELECT *` over `synced_assets`, and read each row by column name.
pub(crate) fn query_synced_assets<P: rusqlite::Params>(
    conn: &rusqlite::Connection,
    sql: &str,
    params: P,
) -> rusqlite::Result<Vec<SyncedAssetRow>> {
    let mut stmt = conn.prepare(sql)?;
    stmt.query_map(params, |row| {
        Ok(SyncedAssetRow {
            asset_id: row.get("asset_id")?,
            album_id: row.get("album_id")?,
            sync_seq: row.get("sync_seq")?,
            kind: row.get("kind")?,
            original_held: row.get("original_held")?,
            tombstoned: row.get("tombstoned")?,
            retention_until: row.get("retention_until")?,
            head: row.get("head")?,
            wrapped_key: row.get("wrapped_key")?,
            verified: row.get("verified")?,
        })
    })?
    .collect()
}

/// A row of the sync-fed local store, decoded back to feed-native shapes.
#[derive(Debug, Clone)]
pub struct SyncedAssetView {
    /// The asset id (opaque feed bytes).
    pub asset_id: Vec<u8>,
    /// The owning album id (opaque feed bytes).
    pub album_id: Vec<u8>,
    /// The per-album feed sequence.
    pub sync_seq: u64,
    /// The stored change-kind label.
    pub kind: String,
    /// Whether the original blob is finalized server-side.
    pub original_held: bool,
    /// Whether the asset is tombstoned.
    pub tombstoned: bool,
}

/// The verified assets of the sync-fed local store, ordered by album then sequence. Tombstoned
/// assets are included only when `include_tombstoned` is set. The rest are in [`unverified`].
pub async fn list_assets(
    db: &LocalDb,
    include_tombstoned: bool,
) -> Result<Vec<SyncedAssetView>, SyncStoreError> {
    let rows = db
        .call(move |conn| {
            let sql = if include_tombstoned {
                "SELECT * FROM synced_assets WHERE verified = 1 ORDER BY album_id, sync_seq"
            } else {
                "SELECT * FROM synced_assets WHERE verified = 1 AND tombstoned = 0 \
                 ORDER BY album_id, sync_seq"
            };
            query_synced_assets(conn, sql, [])
        })
        .await?;

    rows.into_iter()
        .map(|row| {
            Ok(SyncedAssetView {
                asset_id: decode_id(&row.asset_id)?,
                album_id: decode_id(&row.album_id)?,
                sync_seq: row.sync_seq as u64,
                kind: row.kind,
                original_held: row.original_held,
                tombstoned: row.tombstoned,
            })
        })
        .collect()
}

/// Whether `entry` is the server's word that it purged the asset, with no record to verify. Only that
/// is taken unsigned: it lists nothing, and it ends an asset the server no longer has.
#[must_use]
pub(crate) fn is_bare_purge(entry: &FeedEntry) -> bool {
    entry.kind == ChangeKind::Deleted && entry.purged && entry.manifest_cbor.is_empty()
}

/// An entry kept because it did not verify, as stored.
#[derive(Debug, Clone)]
struct HeldRow {
    claim: Claim,
    sync_seq: i64,
    kind: String,
    original_held: bool,
}

impl HeldRow {
    fn new(entry: &FeedEntry) -> Self {
        Self {
            claim: Claim::of(entry),
            sync_seq: entry.sync_seq as i64,
            kind: kind_label(entry.kind).to_owned(),
            original_held: entry.original_held,
        }
    }

    /// Keep it under `asset_id` for `hold`, in place of what was kept before.
    fn hold(
        &self,
        conn: &rusqlite::Connection,
        asset_id: &str,
        hold: &Hold,
    ) -> rusqlite::Result<()> {
        // Nothing says what a row from before entries were verified is, once an entry for it does
        // not verify. A purge the server stated stays.
        conn.execute(
            "DELETE FROM synced_assets WHERE asset_id = ?1 AND verified = 0 \
             AND (tombstoned = 0 OR head IS NOT NULL)",
            [asset_id],
        )?;
        // The wait goes on through a sync that judged nothing of the entry. Any other reason than a
        // missing key ends it.
        let waits = hold.waits_for_a_key();
        let waiting_since: Option<i64> = if waits || hold.judged_nothing() {
            conn.query_row(
                "SELECT waiting_since FROM synced_held WHERE asset_id = ?1",
                [asset_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten()
            .or_else(|| waits.then(|| Timestamp::now().as_second()))
        } else {
            None
        };
        conn.execute(
            "INSERT OR REPLACE INTO synced_held \
             (asset_id, album_id, sync_seq, kind, original_held, original, record, \
              state, reason, detail, waiting_since) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                asset_id,
                encode_id(&self.claim.album),
                self.sync_seq,
                self.kind,
                self.original_held,
                self.claim.original.map(|hash| hash.as_bytes().to_vec()),
                self.claim.record,
                hold.state.as_str(),
                hold.reason,
                hold.detail,
                waiting_since,
            ],
        )?;
        Ok(())
    }

    /// The row it becomes once its record verified.
    fn verified(&self, asset_id: &str) -> SyncedAssetRow {
        let retention = if self.claim.deleted {
            deadline_of(&self.claim.record, &self.claim.asset)
        } else {
            Retention::Open
        };
        SyncedAssetRow {
            asset_id: asset_id.to_owned(),
            album_id: encode_id(&self.claim.album),
            sync_seq: self.sync_seq,
            kind: self.kind.clone(),
            original_held: self.original_held,
            tombstoned: self.claim.deleted,
            retention_until: retention.stored(),
            head: Some(hash_bytes(&self.claim.record).as_bytes().to_vec()),
            wrapped_key: wrapped_key_of(&self.claim.record),
            verified: true,
        }
    }
}

/// An asset the feed named that is not listed, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Unverified {
    /// The asset's id, as the feed gives it.
    pub asset: String,
    /// Whether it may still verify as it is.
    pub state: HoldState,
    /// The stable name of the reason.
    pub reason: String,
    /// What was found, in English.
    pub detail: String,
    /// When it was first found to wait for its album's key (RFC 3339), while it waits for one.
    pub waiting_since: Option<String>,
    /// Whether it has waited longer than [`KEY_WAIT_LIMIT`].
    pub overdue: bool,
}

impl Unverified {
    /// `asset`, held under `hold`.
    #[must_use]
    pub fn new(asset: &[u8], hold: &Hold) -> Self {
        Self {
            asset: String::from_utf8_lossy(asset).into_owned(),
            state: hold.state,
            reason: hold.reason.to_owned(),
            detail: hold.detail.clone(),
            waiting_since: None,
            overdue: false,
        }
    }

    /// Whether a newer version of Capsule wrote it: it is listed, with a notice, and not edited.
    #[must_use]
    pub fn is_newer_version(&self) -> bool {
        self.reason == Hold::NEWER
    }

    /// The same, waiting for a key since `since` (unix seconds) and judged at `now`.
    fn waiting(mut self, since: Option<i64>, now: Timestamp) -> Self {
        let since = since.and_then(|since| Timestamp::from_second(since).ok());
        self.waiting_since = since.map(|since| since.to_string());
        self.overdue = since.is_some_and(|since| now.duration_since(since) >= KEY_WAIT_LIMIT);
        self
    }
}

/// What to do about the assets in `unverified`, a line for each way out.
#[must_use]
pub fn unverified_advice(unverified: &[Unverified]) -> Vec<String> {
    let judged =
        |asset: &&Unverified| asset.reason != Hold::SERVER_BEHIND && !asset.is_newer_version();
    let others = unverified.iter().filter(judged).count();
    let verify = (others > 0).then(|| {
        format!(
            "{others} synced asset(s) did not verify and are not shown. Run `capsule sync \
             --library PATH` to verify them."
        )
    });
    verify
        .into_iter()
        .chain(server_behind_advice(unverified))
        .chain(newer_version_advice(unverified))
        .chain(overdue_advice(unverified))
        .collect()
}

/// What to do about those of `unverified` a newer version of Capsule wrote.
#[must_use]
pub fn newer_version_advice(unverified: &[Unverified]) -> Option<String> {
    let newer = unverified.iter().filter(|a| a.is_newer_version()).count();
    (newer > 0).then(|| {
        format!(
            "{newer} synced asset(s) were {}. They are kept as they are, and this version cannot \
             edit them. Update Capsule, then sync again.",
            crate::show::MADE_BY_NEWER
        )
    })
}

/// What to do about those of `unverified` whose key has not come for longer than
/// [`KEY_WAIT_LIMIT`].
#[must_use]
pub fn overdue_advice(unverified: &[Unverified]) -> Option<String> {
    let overdue = unverified.iter().filter(|asset| asset.overdue).count();
    (overdue > 0).then(|| {
        format!(
            "{overdue} synced asset(s) have waited more than {} days for the key of their album. \
             Run `capsule push` on a device that holds the album, then `capsule sync --library \
             PATH` here.",
            KEY_WAIT_LIMIT.as_hours() / 24
        )
    })
}

/// The assets the local store at `path` holds from a newer version of Capsule, for a library
/// opened beside it to refuse their edits.
///
/// Read-only, and nothing is created or migrated: a library also opens where nothing ever synced.
/// A store that cannot be read names none, with a warning: the edit then forks the asset, which
/// loses nothing.
#[must_use]
pub(crate) fn newer_held(path: &std::path::Path) -> Vec<uuid::Uuid> {
    let read = || -> rusqlite::Result<Vec<String>> {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        conn.prepare("SELECT asset_id FROM synced_held WHERE reason = ?1")?
            .query_map([Hold::NEWER], |row| row.get(0))?
            .collect()
    };
    if !path.is_file() {
        return Vec::new();
    }
    match read() {
        Ok(ids) => ids
            .iter()
            .filter_map(|id| String::from_utf8(decode_id(id).ok()?).ok()?.parse().ok())
            .collect(),
        Err(error) => {
            tracing::warn!(%error, "sync: which assets a newer version wrote is unknown");
            Vec::new()
        }
    }
}

/// What to do about those of `unverified` that no sync can verify, because the server is behind.
#[must_use]
pub fn server_behind_advice(unverified: &[Unverified]) -> Option<String> {
    let behind = unverified
        .iter()
        .filter(|asset| asset.reason == Hold::SERVER_BEHIND)
        .count();
    (behind > 0).then(|| {
        format!(
            "{behind} synced asset(s) are not shown, because the server's copy is behind the one \
             this device synced before. Run `capsule sync reannounce --library PATH` to give it \
             back what your library holds, then sync again."
        )
    })
}

/// Every asset with an entry that did not verify, by id: one held, or one synced by a build that
/// did not verify.
///
/// # Errors
///
/// [`SyncStoreError`] when the store cannot be read or holds an id that does not decode.
pub async fn unverified(db: &LocalDb) -> Result<Vec<Unverified>, SyncStoreError> {
    unverified_at(db, Timestamp::now()).await
}

/// [`unverified`], with how long each has waited judged at `now`.
pub(crate) async fn unverified_at(
    db: &LocalDb,
    now: Timestamp,
) -> Result<Vec<Unverified>, SyncStoreError> {
    let (held, older, resyncing) = db
        .call(|conn| {
            let held = conn
                .prepare("SELECT asset_id, state, reason, detail, waiting_since FROM synced_held")?
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let older = conn
                .prepare(
                    "SELECT asset_id FROM synced_assets \
                     WHERE verified = 0 AND (head IS NOT NULL OR tombstoned = 0)",
                )?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            // The upgrade that began to verify also began a resync, so until that is over the feed
            // may still serve them.
            let resyncing: Option<bool> = conn
                .query_row(
                    "SELECT resyncing FROM sync_cursor WHERE id = ?1",
                    [CURSOR_ROW_ID],
                    |row| row.get(0),
                )
                .optional()?;
            Ok((held, older, resyncing.unwrap_or(true)))
        })
        .await?;
    let mut assets = Vec::with_capacity(held.len() + older.len());
    for (asset, state, reason, detail, since) in held {
        let held = Unverified {
            asset: String::from_utf8_lossy(&decode_id(&asset)?).into_owned(),
            state: HoldState::from_name(&state),
            reason,
            detail,
            waiting_since: None,
            overdue: false,
        };
        assets.push(held.waiting(since, now));
    }
    let older_hold = if resyncing {
        Hold::never_judged()
    } else {
        Hold::server_behind()
    };
    for asset in older {
        assets.push(Unverified::new(&decode_id(&asset)?, &older_hold));
    }
    assets.sort_by(|a, b| a.asset.cmp(&b.asset));
    Ok(assets)
}

/// An entry to judge again.
#[derive(Debug)]
pub(crate) struct Unjudged {
    /// The asset's stored id.
    id: String,
    held: HeldRow,
}

impl Unjudged {
    /// What it claims.
    pub(crate) fn claim(&self) -> &Claim {
        &self.held.claim
    }
}

/// Every entry held because it did not verify.
pub(crate) async fn unjudged(db: &LocalDb) -> Result<Vec<Unjudged>, SyncStoreError> {
    let held = db
        .call(|conn| {
            conn.prepare(
                "SELECT asset_id, album_id, sync_seq, kind, original_held, original, record \
                 FROM synced_held ORDER BY asset_id",
            )?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, Option<[u8; 32]>>(5)?,
                    row.get::<_, Vec<u8>>(6)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .await?;
    held.into_iter()
        .map(
            |(id, album, sync_seq, kind, original_held, original, record)| {
                let claim = Claim {
                    asset: decode_id(&id)?,
                    album: decode_id(&album)?,
                    record,
                    original: original.map(Hash32::from_bytes),
                    deleted: kind == kind_label(ChangeKind::Deleted),
                };
                Ok(Unjudged {
                    id,
                    held: HeldRow {
                        claim,
                        sync_seq,
                        kind,
                        original_held,
                    },
                })
            },
        )
        .collect()
}

/// Record the verdict on `entry`: verified and listed, or held for the reason given.
pub(crate) async fn record_verdict(
    db: &LocalDb,
    entry: Unjudged,
    verdict: Result<(), Hold>,
) -> Result<(), SyncStoreError> {
    db.call(move |conn| {
        let txn = conn.transaction()?;
        match verdict {
            Ok(()) => {
                txn.execute("DELETE FROM synced_held WHERE asset_id = ?1", [&entry.id])?;
                entry.held.verified(&entry.id).upsert(&txn)?;
            }
            Err(hold) => {
                // Not judged after all: what is known of it is still that a newer version made it.
                let newer = hold.state == HoldState::Pending
                    && newer_record_held(&txn, &entry.id)?.is_some();
                let hold = if newer { hold.still_newer() } else { hold };
                entry.held.hold(&txn, &entry.id, &hold)?;
            }
        }
        txn.commit()
    })
    .await?;
    Ok(())
}

/// What is remembered of the head of every asset that verified, by the feed's own id bytes.
pub(crate) async fn verified_heads(
    db: &LocalDb,
) -> Result<HashMap<Vec<u8>, VerifiedHead>, SyncStoreError> {
    let rows: Vec<(String, [u8; 32], Option<[u8; 32]>)> = db
        .call(|conn| {
            let mut stmt = conn.prepare(
                "SELECT asset_id, head, wrapped_key FROM synced_assets \
                 WHERE verified = 1 AND head IS NOT NULL",
            )?;
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect()
        })
        .await?;
    rows.into_iter()
        .map(|(asset, head, wrapped_key)| {
            let head = VerifiedHead {
                record: Hash32::from_bytes(head),
                wrapped_key: wrapped_key.map(Hash32::from_bytes),
            };
            Ok((decode_id(&asset)?, head))
        })
        .collect()
}

#[cfg(test)]
mod tests;
