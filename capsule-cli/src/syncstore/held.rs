//! The entries the store holds because they are not settled, beside the head it verified.
//!
//! An asset has at most one verified head, its row in `synced_assets`, and any number of held
//! entries, a row in `synced_held` for each record the feed served. Two things are kept of a held
//! entry beside why it waits. `newer` says that a newer version of Capsule made it and that this
//! build has not refused it since: while that is set the asset is neither edited nor purged. `passed`
//! says that a later entry of the asset verified and became the head.
//!
//! No event drops an entry that is not judged yet. What each does to the held entries of its asset:
//!
//! | Event | Not judged yet | From a newer version, unread | Refused |
//! | --- | --- | --- | --- |
//! | A page serves an entry that cannot be judged, or is refused | stays | stays | gives way to it |
//! | A page serves an entry that does not follow the head (a resync) | stays | stays | dropped |
//! | A later entry verifies and moves the head | dropped if it is that record or the one before it, else `passed` | the same | dropped |
//! | The head is served again | stays | stays | dropped |
//! | The server purges the asset | dropped | dropped | dropped |
//! | A resync begins | stays, with no position until it is served again | the same | the same |
//! | A sync judges it: it verifies | becomes the head | cannot | becomes the head |
//! | A sync judges it: a key, an admission or the library is missing | stays, waiting for that | cannot | the same |
//! | A sync judges it: the server says its history is gone | stays, or is dropped if `passed` | cannot | the same |
//! | A sync judges it: its history cannot be had now | stays | cannot | the same |
//! | A sync judges it: refused | refused, or dropped if `passed` | cannot | the same |
//! | The app is updated | judged by the next sync | judged by the next sync, `newer` still set | the same |
//! | The user names it to [`forget`] | dropped | dropped | dropped |
//!
//! An entry is judged from the head, so one the server served before a later one and that follows
//! that one all the same verifies, or waits for its key: `passed` alone drops nothing. During a
//! resync an entry that was not served again has no position, and nothing says what is later than
//! it. The server may be going through what came before it, so it is not `passed`.

use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::provenance::ProvenanceRecord;
use capsule_library::lifecycle::VerifiedHead;
use capsule_sdk::sync::{ChangeKind, FeedEntry};
use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension as _, params};
use thiserror::Error;

use super::{
    LocalDb, SyncStoreError, SyncedAssetRow, decode_id, encode_id, kind_label, prior_of,
    retention_of, verified_heads, wrapped_key_of,
};
use crate::peering_state::feed_asset_uuid;
use crate::syncverify::{Claim, Hold, HoldState};

/// An entry kept because it is not settled, as stored.
#[derive(Debug, Clone)]
pub(super) struct HeldRow {
    claim: Claim,
    sync_seq: i64,
    kind: String,
    original_held: bool,
    /// The deadline of a delete, as [`SyncedAssetRow::retention_until`] stores it.
    retention_until: Option<i64>,
}

/// What the store knows of a held entry beside the entry.
#[derive(Debug, Clone, Copy, Default)]
struct Standing {
    waiting_since: Option<i64>,
    newer: bool,
    passed: bool,
}

impl HeldRow {
    pub(super) fn new(entry: &FeedEntry) -> Self {
        Self {
            claim: Claim::of(entry),
            sync_seq: entry.sync_seq as i64,
            kind: kind_label(entry.kind).to_owned(),
            original_held: entry.original_held,
            retention_until: retention_of(entry).stored(),
        }
    }

    /// Keep the entry a page served under `asset_id` for `hold`, beside what is held and in place of
    /// what was refused.
    pub(super) fn land(
        &self,
        conn: &Connection,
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
        // Served again, it is the server's latest word on the asset.
        let before = Standing {
            passed: false,
            ..self.standing(conn, asset_id)?.unwrap_or_default()
        };
        drop_refused(conn, asset_id)?;
        self.write(conn, asset_id, hold, before)
    }

    /// What is known of it, when it is held.
    fn standing(&self, conn: &Connection, asset_id: &str) -> rusqlite::Result<Option<Standing>> {
        conn.query_row(
            "SELECT waiting_since, newer, passed FROM synced_held \
             WHERE asset_id = ?1 AND record = ?2",
            params![asset_id, self.claim.record],
            |row| {
                Ok(Standing {
                    waiting_since: row.get(0)?,
                    newer: row.get(1)?,
                    passed: row.get(2)?,
                })
            },
        )
        .optional()
    }

    /// Store it under `hold`, with what was known of it `before`.
    fn write(
        &self,
        conn: &Connection,
        asset_id: &str,
        hold: &Hold,
        before: Standing,
    ) -> rusqlite::Result<()> {
        // The wait goes on through a sync that judged nothing of the entry, and from the entry
        // before it to the next one that needs the key. Any other reason ends it.
        let waiting_since = if hold.waits_for_a_key() {
            let first: Option<i64> = conn.query_row(
                "SELECT MIN(waiting_since) FROM synced_held WHERE asset_id = ?1",
                [asset_id],
                |row| row.get(0),
            )?;
            Some(first.unwrap_or_else(|| Timestamp::now().as_second()))
        } else {
            before.waiting_since.filter(|_| hold.judged_nothing())
        };
        let newer =
            hold.reason == Hold::NEWER || (before.newer && hold.state == HoldState::Pending);
        conn.execute(
            "INSERT OR REPLACE INTO synced_held \
             (asset_id, album_id, sync_seq, kind, original_held, original, record, \
              state, reason, detail, waiting_since, newer, passed, \
              retention_until) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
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
                newer,
                before.passed && !hold.follows_the_head(),
                self.retention_until,
            ],
        )?;
        Ok(())
    }

    /// The row it becomes once its record verified.
    fn verified(&self, asset_id: &str) -> SyncedAssetRow {
        SyncedAssetRow {
            asset_id: asset_id.to_owned(),
            album_id: encode_id(&self.claim.album),
            sync_seq: self.sync_seq,
            kind: self.kind.clone(),
            original_held: self.original_held,
            tombstoned: self.claim.deleted,
            retention_until: self.retention_until,
            head: Some(hash_bytes(&self.claim.record).as_bytes().to_vec()),
            wrapped_key: wrapped_key_of(&self.claim.record),
            verified: true,
        }
    }
}

/// Drop what was judged and refused of the asset stored as `asset_id`: another entry was served.
pub(super) fn drop_refused(conn: &Connection, asset_id: &str) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM synced_held WHERE asset_id = ?1 AND state = ?2")?
        .execute([asset_id, HoldState::Quarantined.as_str()])?;
    Ok(())
}

/// Drop everything held of an asset the server purged.
pub(super) fn purge(conn: &Connection, asset_id: &str) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM synced_held WHERE asset_id = ?1")?
        .execute([asset_id])?;
    Ok(())
}

/// Settle what is held beside `row`, whose record verified, before it is stored as the head. `prior`
/// is the record that one names. `after_all` says that `row` was served after every held entry, those
/// with no position included.
pub(super) fn settle(
    conn: &Connection,
    row: &SyncedAssetRow,
    prior: Option<Hash32>,
    after_all: bool,
) -> rusqlite::Result<()> {
    drop_refused(conn, &row.asset_id)?;
    let head: Option<Vec<u8>> = conn
        .prepare_cached("SELECT head FROM synced_assets WHERE asset_id = ?1 AND verified = 1")?
        .query_row([&row.asset_id], |row| row.get(0))
        .optional()?
        .flatten();
    let moved = head != row.head;
    let held: Vec<(Vec<u8>, i64)> = conn
        .prepare_cached("SELECT record, sync_seq FROM synced_held WHERE asset_id = ?1")?
        .query_map([&row.asset_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (record, sync_seq) in held {
        let hash = hash_bytes(&record);
        let later = sync_seq < row.sync_seq && (sync_seq > 0 || after_all);
        let sql = if row.head.as_deref() == Some(hash.as_bytes().as_slice()) || prior == Some(hash)
        {
            "DELETE FROM synced_held WHERE asset_id = ?1 AND record = ?2"
        } else if moved && later {
            "UPDATE synced_held SET passed = 1 WHERE asset_id = ?1 AND record = ?2"
        } else {
            continue;
        };
        conn.execute(sql, params![row.asset_id, record])?;
    }
    Ok(())
}

/// The assets the local store at `path` holds from a newer version of Capsule, for a library
/// opened beside it to refuse their edits.
///
/// Read-only, and nothing is created or migrated: a library also opens where nothing ever synced,
/// and before the store of an older build is brought up to date. A store that cannot be read names
/// none, with a warning: the edit then forks the asset, which loses nothing.
#[must_use]
pub(crate) fn newer_held(path: &std::path::Path) -> Vec<uuid::Uuid> {
    let read = || -> rusqlite::Result<Vec<String>> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let marked = conn
            .prepare("SELECT 1 FROM pragma_table_info('synced_held') WHERE name = 'newer'")?
            .exists([])?;
        let sql = if marked {
            "SELECT DISTINCT asset_id FROM synced_held WHERE newer = 1"
        } else {
            // Schema 4 kept one entry of an asset, and its reason was the mark.
            "SELECT asset_id FROM synced_held WHERE reason = 'newer_version'"
        };
        conn.prepare(sql)?
            .query_map([], |row| row.get(0))?
            .collect()
    };
    if !path.is_file() {
        return Vec::new();
    }
    match read() {
        Ok(ids) => asset_uuids(&ids),
        Err(error) => {
            tracing::warn!(%error, "sync: which assets a newer version wrote is unknown");
            Vec::new()
        }
    }
}

/// The same of the open store `db`, for a library that is open while a sync changes what is held.
///
/// # Errors
///
/// [`SyncStoreError::Db`] when the store cannot be read.
pub(crate) async fn newer_assets(db: &LocalDb) -> Result<Vec<uuid::Uuid>, SyncStoreError> {
    let ids: Vec<String> = db
        .call(|conn| {
            conn.prepare("SELECT DISTINCT asset_id FROM synced_held WHERE newer = 1")?
                .query_map([], |row| row.get(0))?
                .collect()
        })
        .await?;
    Ok(asset_uuids(&ids))
}

/// The assets the stored `ids` name, without one that is no UUID: no library holds that.
fn asset_uuids(ids: &[String]) -> Vec<uuid::Uuid> {
    ids.iter()
        .filter_map(|id| feed_asset_uuid(&decode_id(id).ok()?))
        .collect()
}

/// An entry to judge again.
#[derive(Debug)]
pub(super) struct Unjudged {
    /// The asset's stored id.
    id: String,
    held: HeldRow,
}

/// Which held entries to judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Which {
    /// Every one.
    All,
    /// Those a later entry of their asset passed.
    Passed,
    /// Those that came after their epoch closed and wait for an admission.
    Late,
}

impl Which {
    /// The condition on the row.
    const fn filter(self) -> &'static str {
        match self {
            Self::All => "1",
            Self::Passed => "passed = 1",
            Self::Late => "reason = 'not_admitted'",
        }
    }
}

/// The entries held because their record came after its epoch closed, those of an asset in the
/// order the feed served them.
///
/// # Errors
///
/// [`SyncStoreError::Db`] when the store cannot be read, and an id in it that does not decode.
pub(crate) async fn late_entries(db: &LocalDb) -> Result<Vec<Claim>, SyncStoreError> {
    let late = unjudged(db, Which::Late).await?;
    Ok(late.into_iter().map(|entry| entry.held.claim).collect())
}

/// The held entries to judge, those of an asset in the order the feed served them: each may be the
/// one the next follows.
pub(super) async fn unjudged(db: &LocalDb, which: Which) -> Result<Vec<Unjudged>, SyncStoreError> {
    let held = db
        .call(move |conn| {
            conn.prepare(&format!(
                "SELECT asset_id, album_id, sync_seq, kind, original_held, original, record, \
                 retention_until FROM synced_held WHERE {} ORDER BY asset_id, sync_seq, rowid",
                which.filter(),
            ))?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, Option<[u8; 32]>>(5)?,
                    row.get::<_, Vec<u8>>(6)?,
                    row.get::<_, Option<i64>>(7)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .await?;
    held.into_iter()
        .map(
            |(id, album, sync_seq, kind, original_held, original, record, retention_until)| {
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
                        retention_until,
                    },
                })
            },
        )
        .collect()
}

/// Judge the held entries `which` says by `judge`, which gives the verdict on a claim from the head
/// verified for its asset. An entry that verifies passes the ones before it, so those are judged
/// once more from the new head.
pub(crate) async fn judge_held(
    db: &LocalDb,
    which: Which,
    judge: impl AsyncFn(&Claim, Option<VerifiedHead>) -> Result<(), Hold>,
) -> Result<(), SyncStoreError> {
    let mut entries = unjudged(db, which).await?;
    while !entries.is_empty() {
        let mut heads = verified_heads(db).await?;
        let mut moved = false;
        for entry in entries {
            let claim = &entry.held.claim;
            let verdict = judge(claim, heads.get(&claim.asset).copied()).await;
            tracing::debug!(
                asset = %String::from_utf8_lossy(&claim.asset),
                verdict = verdict.as_ref().err().map_or("verified", |hold| hold.reason),
                "sync: a held entry was judged again"
            );
            if verdict.is_ok()
                && let Ok(record) = ProvenanceRecord::decode(&claim.record)
            {
                heads.insert(claim.asset.clone(), VerifiedHead::of(&record));
                moved = true;
            }
            record_verdict(db, entry, verdict).await?;
        }
        if !moved {
            break;
        }
        entries = unjudged(db, Which::Passed).await?;
    }
    Ok(())
}

/// Record the verdict on `entry`: verified and listed, held for the reason given, or let go because
/// a later entry took its place and it does not follow that one.
pub(super) async fn record_verdict(
    db: &LocalDb,
    entry: Unjudged,
    verdict: Result<(), Hold>,
) -> Result<(), SyncStoreError> {
    db.call(move |conn| {
        let txn = conn.transaction()?;
        let Unjudged { id, held } = entry;
        // The verdict on another entry of the asset may have settled it since it was read.
        let Some(before) = held.standing(&txn, &id)? else {
            return Ok(());
        };
        match verdict {
            Ok(()) => {
                let row = held.verified(&id);
                let prior = prior_of(&held.claim.record);
                settle(&txn, &row, prior, false)?;
                row.upsert(&txn)?;
            }
            Err(hold) if before.passed && hold.gives_way() => {
                tracing::info!(
                    asset = %id,
                    entry = %hash_bytes(&held.claim.record).to_hex(),
                    reason = hold.reason,
                    detail = %hold.detail,
                    "sync: a held entry is let go; a later one of its asset verified"
                );
                delete(&txn, &id, &held.claim.record)?;
            }
            Err(hold) => held.write(&txn, &id, &hold, before)?,
        }
        txn.commit()
    })
    .await?;
    Ok(())
}

fn delete(conn: &Connection, asset_id: &str, record: &[u8]) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM synced_held WHERE asset_id = ?1 AND record = ?2",
        params![asset_id, record],
    )?;
    Ok(())
}

/// A held entry the user dropped.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Forgotten {
    /// The asset it was of.
    pub asset: String,
    /// The hash of its record, in hex.
    pub entry: String,
    /// Why it was held.
    pub reason: String,
    /// What was found, in English.
    pub detail: String,
    /// How many entries of the asset are still held.
    pub left: usize,
    /// Whether a newer version of Capsule was taken to have made it.
    pub newer_version: bool,
    /// How many of those still held a newer version made. While there is one the asset is neither
    /// edited nor purged.
    pub newer_left: usize,
}

impl Forgotten {
    /// What to tell the user when nothing the sync holds keeps the asset closed any more.
    #[must_use]
    pub fn opened(&self) -> Option<String> {
        (self.newer_version && self.newer_left == 0).then(|| {
            "This photo can be edited, deleted and purged again, unless the library itself holds \
             files of it from a newer version. An edit made now does not include what the dropped \
             entry said."
                .to_owned()
        })
    }
}

/// Why no held entry was dropped.
#[derive(Debug, Error)]
pub enum ForgetError {
    /// The store could not be read or written.
    #[error(transparent)]
    Store(#[from] SyncStoreError),
    /// Nothing is held for the asset. What verified is not dropped.
    #[error("nothing is held for asset {0}; what verified is never dropped")]
    NothingHeld(String),
    /// The asset has no such entry.
    #[error("asset {asset} has no held entry {entry}; it has {held}")]
    NoSuchEntry {
        /// The asset.
        asset: String,
        /// The hash given.
        entry: String,
        /// Those it has.
        held: String,
    },
    /// The asset has several, and none was named.
    #[error("asset {asset} has several held entries, name one with --entry: {held}")]
    SeveralHeld {
        /// The asset.
        asset: String,
        /// Those it has.
        held: String,
    },
}

/// Drop the held entry of `asset` whose record has the hash `entry`, or the only one it has. This is
/// the user's way out of an entry that can never be settled.
///
/// The verified head, the cursor and the high-water marks stay as they are, so the server cannot
/// use it to take the asset back. It serves the entry again only when the asset changes or in a
/// resync, and the entry is then held again.
///
/// # Errors
///
/// [`ForgetError`], and nothing was dropped.
pub async fn forget(
    db: &LocalDb,
    asset: &str,
    entry: Option<&str>,
) -> Result<Forgotten, ForgetError> {
    let rows: Vec<(String, Vec<u8>, String, String, bool)> = db
        .call(|conn| {
            conn.prepare(
                "SELECT asset_id, record, reason, detail, newer FROM synced_held \
                 ORDER BY sync_seq, rowid",
            )?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })?
            .collect()
        })
        .await
        .map_err(SyncStoreError::from)?;
    let mut held = Vec::new();
    for (id, record, reason, detail, newer) in rows {
        if String::from_utf8_lossy(&decode_id(&id)?) == asset {
            held.push((
                hash_bytes(&record).to_hex(),
                id,
                record,
                reason,
                detail,
                newer,
            ));
        }
    }
    let named = || {
        let named: Vec<String> = held
            .iter()
            .map(|(hash, _, _, reason, ..)| format!("{hash} ({reason})"))
            .collect();
        named.join(", ")
    };
    let at = match (entry, held.len()) {
        (_, 0) => return Err(ForgetError::NothingHeld(asset.to_owned())),
        (Some(entry), _) => held
            .iter()
            .position(|(hash, ..)| hash.eq_ignore_ascii_case(entry))
            .ok_or_else(|| ForgetError::NoSuchEntry {
                asset: asset.to_owned(),
                entry: entry.to_owned(),
                held: named(),
            })?,
        (None, 1) => 0,
        (None, _) => {
            return Err(ForgetError::SeveralHeld {
                asset: asset.to_owned(),
                held: named(),
            });
        }
    };
    let left = held.len() - 1;
    let (entry, id, record, reason, detail, newer_version) = held.swap_remove(at);
    let newer_left = held.iter().filter(|(.., newer)| *newer).count();
    db.call(move |conn| delete(conn, &id, &record))
        .await
        .map_err(SyncStoreError::from)?;
    tracing::info!(%asset, %entry, %reason, %detail, newer_left, "sync: a held entry was dropped by the user");
    Ok(Forgotten {
        asset: asset.to_owned(),
        entry,
        reason,
        detail,
        left,
        newer_version,
        newer_left,
    })
}
