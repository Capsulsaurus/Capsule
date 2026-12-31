//! The sync-fed local store: the durable half of `capsule sync`.
//!
//! `capsule-sdk`'s [`SyncState`] is the *pure* anti-rewind state
//! machine; it is network-free and, by itself, in-memory. This
//! module is the CLI's durable backing for it: it rehydrates a `SyncState` from the
//! CLI's SQLite (the opaque cursor plus the per-album high-water marks, which every
//! landed page raises),
//! and it lands each validated [`SyncPage`] into the `synced_assets` table that
//! `capsule list` queries client-side.
//!
//! Only an asset whose records verified is listed ([`crate::syncverify`]). Any other entry is kept in
//! `synced_held` with the reason, and changes nothing that was verified for its asset. `syncstore::held` says
//! what each event does to them.
//!
//! Persistence is validate-then-apply, mirroring the SDK: the caller applies a page
//! to the in-memory `SyncState` first (which enforces anti-rewind), and only a page
//! that passed is handed here to persist. Each page is written in one transaction —
//! all its assets plus the advanced cursor — so a crash never leaves the cursor
//! ahead of the assets it names.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use base64::Engine as _;
use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::provenance::{Action, ProvenanceRecord};
use capsule_library::lifecycle::VerifiedHead;
use capsule_sdk::sync::{
    ChangeKind, FeedEntry, HeldHead, SyncCursor, SyncPage, SyncState, served_head,
};
use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use thiserror::Error;
use tracing::instrument;
use uuid::Uuid;

use crate::db::{DbError, LocalDb};
use crate::peering_state::{feed_asset_uuid, record_purged};
use crate::syncverify::{Hold, HoldState};

mod held;
#[cfg(test)]
pub(crate) use capsule_app::open::newer_held;
use held::HeldRow;
pub use held::{ForgetError, Forgotten, forget};
pub(crate) use held::{Which, judge_held, late_entries, newer_assets};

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
            let mut stmt = conn.prepare("SELECT album_id, sync_seq FROM sync_marks")?;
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

    let high_water = albums
        .into_iter()
        .map(|(album_id, sync_seq)| Ok((decode_id(&album_id)?, sync_seq as u64)))
        .collect::<Result<HashMap<Vec<u8>, u64>, SyncStoreError>>()?;

    Ok(SyncState::restore(cursor, high_water).in_epoch(epoch))
}

/// Start the durable sync state over in sync `epoch`, which the server moved the library to
/// (#697): the stored cursor goes back to the start, the store is marked as resyncing and every
/// synced asset's `sync_seq` is zeroed, in one transaction.
///
/// The rows stay, and so does each asset's head: the anti-rewind floor [`load_sync_state`]
/// reads goes, because the rebuilt numbering may sit below it, and what the resync delivers is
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
        txn.execute("UPDATE sync_marks SET sync_seq = 0", [])?;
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
    Ok(db.call(|conn| resyncing(conn)).await?)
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

/// Record that a sync read the feed to its end at `at`.
pub async fn record_completed_sync(db: &LocalDb, at: Timestamp) -> Result<(), SyncStoreError> {
    db.call(move |conn| {
        conn.execute(
            "INSERT INTO sync_completed (id, at) VALUES (?1, ?2) \
             ON CONFLICT (id) DO UPDATE SET at = excluded.at",
            rusqlite::params![CURSOR_ROW_ID, at.as_second()],
        )
    })
    .await?;
    Ok(())
}

/// When a sync last read the feed to its end. `None` when none has since this device began to
/// remember it.
pub async fn last_completed_sync(db: &LocalDb) -> Result<Option<Timestamp>, SyncStoreError> {
    let at: Option<i64> = db
        .call(|conn| {
            conn.query_row(
                "SELECT at FROM sync_completed WHERE id = ?1",
                [CURSOR_ROW_ID],
                |row| row.get(0),
            )
            .optional()
        })
        .await?;
    Ok(at.and_then(|at| Timestamp::from_second(at).ok()))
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
/// Otherwise the server serves a tombstone with its signed delete record as the manifest, and says
/// how long after it received that delete it refuses a `trash-restore`
/// ([Organization § Retention Window]). A delete with no manifest, or whose record does not
/// decode or is not a delete of this asset, and one the server gives no deadline for, is
/// [`Retention::Open`]:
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
    if !is_delete_of(&entry.manifest_cbor, &entry.asset_id) {
        return Retention::Open;
    }
    entry.trash_deadline().map_or(Retention::Open, |until| {
        Retention::Until(ceil_second(until))
    })
}

/// Whether `manifest_cbor` is a delete record of `asset`.
fn is_delete_of(manifest_cbor: &[u8], asset: &[u8]) -> bool {
    let record = match ProvenanceRecord::decode(manifest_cbor) {
        Ok(record) => record,
        Err(error) => {
            tracing::warn!(%error, "sync: a delete's manifest does not decode; it is held in trash with no deadline");
            return false;
        }
    };
    let core = &record.manifest.core;
    if core.action != Action::Delete || feed_asset_uuid(asset) != Some(record.asset_id) {
        tracing::warn!(asset = %record.asset_id, action = ?core.action, "sync: a delete's manifest is not a delete of this asset; it is held in trash with no deadline");
        return false;
    }
    true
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

/// How one entry of a page lands. By default it applies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Landing {
    /// In a resync, it does not descend from what is held for its asset, or nothing says whether it
    /// does: what is held stands.
    pub kept: bool,
    /// Why it is not settled, when it is not.
    pub hold: Option<Hold>,
}

impl Landing {
    /// Whether the entry is applied: it verified, or it is a purge.
    #[must_use]
    pub fn applies(&self) -> bool {
        !self.kept && self.hold.is_none()
    }
}

/// Land a validated page: upsert every asset and advance the stored cursor, in one transaction.
/// Returns the number of entries applied.
///
/// A `Deleted` entry marks the asset tombstoned and stores its retention deadline, as
/// the server counts it from its receipt of the delete: a delete moves the asset to trash, which a
/// `trash-restore` reverses until that deadline, so the delete alone is not a peering tombstone.
/// A tombstone carrying the server's purge signal stores a deadline that has always passed.
/// Any other entry clears the deadline, which is how a restore takes the asset out of the sweep.
/// `landings` says how each entry lands, in the order of the page. The entries of one asset land one
/// after the other, each by its own verdict. One that is `kept` out moves only the asset's position:
/// what is held for it stands, because the entry does not descend from it
/// ([`continuity`](capsule_sdk::sync::continuity)). One with a hold is not settled: it is kept with
/// its reason beside what is held already, and moves only the position too. It may be both, when
/// whether it descends could not be
/// told. Every other entry that serves a record becomes the asset's head, verified. A purge serves
/// none: it tombstones the asset and leaves whether it was verified as it was. What either does to
/// the entries held for the asset is the table in `syncstore::held`.
///
/// Landing a page records no purge: a restore of the same asset may sit on a later page, so the
/// sweep ([`record_elapsed_purges`]) runs only once the drain has reached the feed's head.
///
/// # Panics
///
/// When `landings` has not one for each entry.
#[instrument(level = "debug", skip_all, fields(entries = page.entries.len()), err)]
pub async fn persist_page(
    db: &LocalDb,
    page: &SyncPage,
    landings: &[Landing],
) -> Result<usize, SyncStoreError> {
    assert_eq!(
        page.entries.len(),
        landings.len(),
        "each entry of a page has a verdict"
    );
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
    let priors: Vec<Option<Hash32>> = page
        .entries
        .iter()
        .map(|entry| prior_of(&entry.manifest_cbor))
        .collect();
    let cursor = page.next_cursor.as_bytes().to_vec();
    let epoch = page.sync_epoch as i64;
    let held: Vec<HeldRow> = page.entries.iter().map(HeldRow::new).collect();
    let applied = landings.iter().filter(|landing| landing.applies()).count();
    let landings = landings.to_vec();

    db.call(move |conn| {
        let txn = conn.transaction()?;
        {
            let mut keep = txn.prepare(
                "UPDATE synced_assets SET album_id = ?2, sync_seq = ?3 WHERE asset_id = ?1",
            )?;
            let mut mark = txn.prepare(
                "INSERT INTO sync_marks (album_id, sync_seq) VALUES (?1, ?2) \
                 ON CONFLICT (album_id) DO UPDATE SET \
                 sync_seq = MAX(sync_marks.sync_seq, excluded.sync_seq)",
            )?;
            // An entry that lands outside a resync was served after everything held.
            let after_all = !resyncing(&txn)?;
            let entries = rows.iter().zip(priors).zip(held).zip(landings);
            for (((row, prior), entry), Landing { kept, hold }) in entries {
                mark.execute(rusqlite::params![row.album_id, row.sync_seq])?;
                if kept {
                    keep.execute(rusqlite::params![row.asset_id, row.album_id, row.sync_seq])?;
                }
                if let Some(hold) = hold {
                    entry.land(&txn, &row.asset_id, &hold)?;
                } else if kept {
                    held::drop_refused(&txn, &row.asset_id)?;
                } else {
                    if row.verified {
                        held::settle(&txn, row, prior, after_all)?;
                    } else {
                        held::purge(&txn, &row.asset_id)?;
                    }
                    row.upsert(&txn)?;
                }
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
/// with an entry held beside it that is not judged yet does not: that entry may be the restore. The
/// server refuses a `trash-restore` at or after the deadline, by its own clock, and a purge ends
/// the asset, so once the deadline has passed nothing brings the asset back and no peer may
/// ([`record_purged`]). An asset whose id is not a UUID is skipped: no peer can name it. A swept
/// row's deadline is cleared once its tombstone is written, so each purge is recorded once;
/// recording an asset again would keep its first record anyway, so the sweep is safe to repeat. A
/// sync run runs it once the drain has reached the feed's head, and only then: a delete on one page
/// may be restored on a later one, and the restore clears the deadline only when that page lands.
/// `at` is the latest server `changed_at` the drain saw ([`latest_changed_at`]), so a run that
/// landed no entry has no reading to judge by and does not sweep: a window the server's clock has
/// closed is recorded by the next drain that lands one, and a late record loses nothing.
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
                 (SELECT asset_id FROM synced_held WHERE state = ?3)))",
            )?;
            stmt.query_map(
                rusqlite::params![judged_at, PURGED_DEADLINE, HoldState::Pending.as_str()],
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
                 (SELECT asset_id FROM synced_held WHERE state = ?3)))",
                rusqlite::params![judged_at, PURGED_DEADLINE, HoldState::Pending.as_str()],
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

/// The record the record `cbor` names as the one before it.
fn prior_of(cbor: &[u8]) -> Option<Hash32> {
    ProvenanceRecord::decode(cbor).ok()?.prior_provenance_hash
}

/// Whether a resync has begun and not yet reached the feed's head, by `conn`.
fn resyncing(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    let resyncing = conn
        .query_row(
            "SELECT resyncing FROM sync_cursor WHERE id = ?1",
            [CURSOR_ROW_ID],
            |row| row.get(0),
        )
        .optional()?;
    Ok(resyncing.unwrap_or(false))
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

/// An entry of the feed that is not settled, and why. An asset may have several.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Unverified {
    /// The asset's id, as the feed gives it.
    pub asset: String,
    /// The hash of the entry's record in hex, which names it to `capsule sync forget`. `None` for an
    /// asset with no entry held.
    pub entry: Option<String>,
    /// Whether it may still verify as it is.
    pub state: HoldState,
    /// The stable name of the reason.
    pub reason: String,
    /// What was found, in English.
    pub detail: String,
    /// Whether a newer version of Capsule made it and this one has not judged it since, whatever it
    /// waits for now. The asset is then listed with a notice, and neither edited nor purged.
    pub newer_version: bool,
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
            entry: None,
            state: hold.state,
            reason: hold.reason.to_owned(),
            detail: hold.detail.clone(),
            newer_version: hold.reason == Hold::NEWER,
            waiting_since: None,
            overdue: false,
        }
    }

    /// Whether this version of Capsule cannot read it, so that only an update helps.
    #[must_use]
    pub fn needs_an_update(&self) -> bool {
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

/// How many assets have an entry in `unverified` that `is` holds for.
pub(crate) fn assets(unverified: &[Unverified], is: impl Fn(&Unverified) -> bool) -> usize {
    let named: HashSet<&str> = unverified
        .iter()
        .filter(|entry| is(entry))
        .map(|entry| entry.asset.as_str())
        .collect();
    named.len()
}

/// What to do about the assets in `unverified`, a line for each way out.
#[must_use]
pub fn unverified_advice(unverified: &[Unverified]) -> Vec<String> {
    let others = assets(unverified, |entry| {
        entry.reason != Hold::SERVER_BEHIND && !entry.needs_an_update()
    });
    let verify = (others > 0).then(|| {
        format!(
            "{others} synced asset(s) did not verify. What did not verify is not shown. Run \
             `capsule sync --library PATH` to verify them."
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
    let newer = assets(unverified, Unverified::needs_an_update);
    (newer > 0).then(|| {
        format!(
            "{newer} synced asset(s) were {}. They are kept as they are, and this version cannot \
             edit them. Update Capsule, then sync again. If no version can read one, `capsule sync \
             forget ASSET` drops it.",
            crate::show::MADE_BY_NEWER
        )
    })
}

/// What to do about those of `unverified` whose key has not come for longer than
/// [`KEY_WAIT_LIMIT`].
#[must_use]
pub fn overdue_advice(unverified: &[Unverified]) -> Option<String> {
    let overdue = assets(unverified, |entry| entry.overdue);
    (overdue > 0).then(|| {
        format!(
            "{overdue} synced asset(s) have waited more than {} days for the key of their album. \
             Run `capsule push` on a device that holds the album, then `capsule sync --library \
             PATH` here.",
            KEY_WAIT_LIMIT.as_hours() / 24
        )
    })
}

/// What to do about those of `unverified` that no sync can verify, because the server is behind.
#[must_use]
pub fn server_behind_advice(unverified: &[Unverified]) -> Option<String> {
    let behind = assets(unverified, |entry| entry.reason == Hold::SERVER_BEHIND);
    (behind > 0).then(|| {
        format!(
            "{behind} synced asset(s) are not shown, because the server's copy is behind the one \
             this device synced before. Run `capsule sync reannounce --library PATH` to give it \
             back what your library holds, then sync again."
        )
    })
}

/// Every entry that is not settled, by the id of its asset: one held, or an asset synced by a build
/// that did not verify.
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
                .prepare(
                    "SELECT asset_id, state, reason, detail, waiting_since, newer, record \
                     FROM synced_held ORDER BY sync_seq, rowid",
                )?
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                        row.get::<_, bool>(5)?,
                        row.get::<_, Vec<u8>>(6)?,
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
    for (asset, state, reason, detail, since, newer_version, record) in held {
        let held = Unverified {
            asset: String::from_utf8_lossy(&decode_id(&asset)?).into_owned(),
            entry: Some(hash_bytes(&record).to_hex()),
            state: HoldState::from_name(&state),
            reason,
            detail,
            newer_version,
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

/// Every asset the feed has listed, whether or not its entry verified.
pub(crate) async fn listed_assets(db: &LocalDb) -> Result<Vec<Uuid>, SyncStoreError> {
    decoded(db.call(|conn| listed_ids(conn)).await?)
}

/// [`listed_assets`] of the database at `path`, which is only read. Without one nothing was synced,
/// and nothing was in one that holds no table yet. Every schema has had the table since the first, so
/// a database with others and not with this one is damaged, or no database of ours.
pub(crate) fn listed_at(path: &Path) -> Result<Vec<Uuid>, SyncStoreError> {
    if matches!(path.try_exists(), Ok(false)) {
        return Ok(Vec::new());
    }
    let read = || {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let tables = "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'";
        if conn.query_row(tables, [], |row| row.get::<_, i64>(0))? == 0 {
            return Ok(Vec::new());
        }
        listed_ids(&conn)
    };
    decoded(read().map_err(DbError::from)?)
}

fn listed_ids(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    conn.prepare("SELECT asset_id FROM synced_assets")?
        .query_map([], |row| row.get(0))?
        .collect()
}

fn decoded(ids: Vec<String>) -> Result<Vec<Uuid>, SyncStoreError> {
    let ids = ids.iter().map(|asset| decode_id(asset));
    ids.filter_map(|id| id.map(|id| feed_asset_uuid(&id)).transpose())
        .collect()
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

/// The verified head of an asset, as a library is brought up to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyncedHead {
    pub(crate) asset: Uuid,
    pub(crate) album: Uuid,
    /// The hash of the head's record, which is its address on the server.
    pub(crate) record: Hash32,
    /// Whether the asset is deleted.
    pub(crate) deleted: bool,
    /// Whether the server holds the original.
    pub(crate) original_held: bool,
    /// Whether nothing of this head was left on the server when a library asked for it
    /// ([`pass_head`]).
    pub(crate) passed: bool,
}

/// Every verified head, in the order the feed served them. One whose ids are not UUIDs is left out:
/// no library can hold it.
///
/// # Errors
///
/// [`SyncStoreError`] when the store cannot be read or holds an id that does not decode.
pub(crate) async fn synced_heads(db: &LocalDb) -> Result<Vec<SyncedHead>, SyncStoreError> {
    type Row = (String, String, [u8; 32], bool, bool, bool);
    let rows: Vec<Row> = db
        .call(|conn| {
            conn.prepare(
                "SELECT asset_id, album_id, head, tombstoned, original_held, \
                 COALESCE(passed_head = head, 0) FROM synced_assets \
                 WHERE verified = 1 AND head IS NOT NULL ORDER BY sync_seq, rowid",
            )?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect()
        })
        .await?;
    let mut heads = Vec::with_capacity(rows.len());
    for (asset, album, record, deleted, original_held, passed) in rows {
        let ids = feed_asset_uuid(&decode_id(&asset)?).zip(feed_asset_uuid(&decode_id(&album)?));
        let Some((asset, album)) = ids else {
            tracing::debug!(%asset, %album, "sync: an asset with an id that is no UUID is in no library");
            continue;
        };
        heads.push(SyncedHead {
            asset,
            album,
            record: Hash32::from_bytes(record),
            deleted,
            original_held,
            passed,
        });
    }
    Ok(heads)
}

/// Remember that the server has nothing left of `head`, the delete of an asset it purged, so that no
/// later sync asks for it. The asset's next head is asked for again.
///
/// # Errors
///
/// [`SyncStoreError::Db`] when the store cannot be written.
pub(crate) async fn pass_head(db: &LocalDb, head: Hash32) -> Result<(), SyncStoreError> {
    db.call(move |conn| {
        conn.execute(
            "UPDATE synced_assets SET passed_head = head WHERE head = ?1",
            [head.as_bytes()],
        )
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
