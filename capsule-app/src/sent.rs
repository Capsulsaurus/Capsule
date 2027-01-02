//! Which photos may have left this device, by what is known outside the library: the hand-off ledger
//! and the feed as the last sync stored it. The library is told ([`Workspace::note_sent`]) before it
//! makes a derivative, so that no chain others may hold is begun again
//! ([Thumbnails](https://docs/design/thumbnails/), rule M4).
//!
//! Both are files of the CLI's data directory, whichever client wrote them last. They are only read
//! here.

use std::path::{Path, PathBuf};
use std::{fs, io};

use base64::Engine as _;
use capsule_library::lifecycle::Workspace;
use capsule_sdk::peering::OriginLedger;
use rusqlite::{Connection, OpenFlags};
use uuid::Uuid;

use crate::open::{feed_asset_uuid, sync_store_path};

/// How [`Known::unread`] names the ledger.
const LEDGER: &str = "the ledger of what was handed to other devices";
/// How it names the feed.
const DATABASE: &str = "the CLI's database";

/// Why the hand-off ledger could not be read.
#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    /// The system names no folder for it.
    #[error("no data directory")]
    NoFolder,
    /// Its file could not be read.
    #[error("read the origin ledger: {0}")]
    Read(#[source] io::Error),
    /// Its file is no ledger.
    #[error("the origin ledger: {0}")]
    Corrupt(#[source] serde_json::Error),
}

/// An id of the sync store that is no base64.
#[derive(Debug, thiserror::Error)]
#[error("corrupt stored id {value:?}: {source}")]
pub struct CorruptId {
    /// What is stored.
    pub value: String,
    /// What is wrong with it.
    pub source: base64::DecodeError,
}

/// Why the assets that the feed has listed could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ListedError {
    /// The sync store could not be read.
    #[error("sync store database error: {0}")]
    Store(#[from] rusqlite::Error),
    /// It holds an id that is none.
    #[error(transparent)]
    CorruptId(#[from] CorruptId),
}

/// The folder with what `device` keeps of its peers. `None` on a system that has no place for it.
#[must_use]
pub fn peer_folder(device: Uuid) -> Option<PathBuf> {
    let store = sync_store_path()?;
    let data = store.parent()?;
    Some(data.join("peer").join(device.simple().to_string()))
}

/// The origin ledger in the [folder](peer_folder) of a device.
#[must_use]
pub fn ledger_path(folder: &Path) -> PathBuf {
    folder.join("origin.json")
}

/// The origin ledger in `folder`, empty when none was written yet.
///
/// # Errors
///
/// [`LedgerError`] when it cannot be read or does not parse.
pub fn load_ledger(folder: &Path) -> Result<OriginLedger, LedgerError> {
    match fs::read(ledger_path(folder)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(LedgerError::Corrupt),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(OriginLedger::new()),
        Err(error) => Err(LedgerError::Read(error)),
    }
}

/// The assets `device` handed to another device, whatever became of each hand-off since.
fn handed_off(device: Uuid) -> Result<Vec<Uuid>, LedgerError> {
    let ledger = load_ledger(&peer_folder(device).ok_or(LedgerError::NoFolder)?)?;
    Ok(ledger.delegations().map(|d| d.asset_id).collect())
}

/// Every asset the feed has listed, by the sync store at `path`, which is only read. Without one
/// nothing was synced, and nothing was in one that holds no table yet. Every schema has had the table
/// since the first, so a database with others and not with this one is damaged, or no database of ours.
///
/// # Errors
///
/// [`ListedError`].
pub fn listed_at(path: &Path) -> Result<Vec<Uuid>, ListedError> {
    if matches!(path.try_exists(), Ok(false)) {
        return Ok(Vec::new());
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tables = "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'";
    if conn.query_row(tables, [], |row| row.get::<_, i64>(0))? == 0 {
        return Ok(Vec::new());
    }
    Ok(decoded(&listed_ids(&conn)?)?)
}

/// The ids of every asset the feed has listed, whether or not its entry verified, as they are stored.
///
/// # Errors
///
/// What `SQLite` refuses.
pub fn listed_ids(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    conn.prepare("SELECT asset_id FROM synced_assets")?
        .query_map([], |row| row.get(0))?
        .collect()
}

/// The assets of stored `ids`. One that is no UUID is left out, because no library holds it.
///
/// # Errors
///
/// [`CorruptId`] for the first that is no base64.
pub fn decoded(ids: &[String]) -> Result<Vec<Uuid>, CorruptId> {
    let ids = ids.iter().map(|asset| decode_id(asset));
    ids.filter_map(|id| id.map(|id| feed_asset_uuid(&id)).transpose())
        .collect()
}

/// The feed's own bytes of the id that is stored as `value`.
///
/// # Errors
///
/// [`CorruptId`] when it is no base64.
pub fn decode_id(value: &str) -> Result<Vec<u8>, CorruptId> {
    base64::engine::general_purpose::STANDARD
        .decode(value)
        .map_err(|source| CorruptId {
            value: value.to_owned(),
            source,
        })
}

/// What is known outside the library.
#[derive(Debug, Default)]
pub struct Known {
    /// The assets that were handed to another device or that a feed listed to this one.
    pub sent: Vec<Uuid>,
    /// What could not be read, and why.
    pub unread: Vec<String>,
}

impl Known {
    /// What is known of `device` by its files, with the sync store at `database`. Neither is created,
    /// and an older store is not brought up to date.
    #[must_use]
    pub fn from_disk(device: Uuid, database: Option<&Path>) -> Self {
        Self::of(device, database.map_or_else(|| Ok(Vec::new()), listed_at))
    }

    /// What is known of `device` by its ledger, and by the assets `listed` in the feed. One source that
    /// cannot be read does not hide the other.
    #[must_use]
    pub fn of<E: std::fmt::Display>(device: Uuid, listed: Result<Vec<Uuid>, E>) -> Self {
        let mut known = Self::default();
        let handed = handed_off(device).map_err(|error| format!("peer state: {error}"));
        known.take(LEDGER, handed);
        known.take(DATABASE, listed);
        known
    }

    fn take<E: std::fmt::Display>(&mut self, what: &str, read: Result<Vec<Uuid>, E>) {
        match read {
            Ok(sent) => self.sent.extend(sent),
            Err(error) => {
                tracing::warn!(%error, what, "what was sent before could not be read in full");
                self.unread.push(format!("{what} ({error})"));
            }
        }
    }
}

/// Tell `ws` what was sent, by what is on the disk. Only reads, and needs no async context, so a client
/// can do it each time that it looks for missing pictures. Returns what [`note_known`] does.
pub fn note_from_disk(ws: &Workspace) -> Vec<String> {
    let database = sync_store_path();
    note_known(ws, Known::from_disk(ws.device_id(), database.as_deref()))
}

/// Tell `ws` what is `known` to be sent, before the pictures it lacks are made. Returns what could not
/// be read: every photo is then noted as sent, so that no second chain is begun. A library that is on
/// no server sent nothing, so nothing is missing there and none is noted on a guess.
pub fn note_known(ws: &Workspace, known: Known) -> Vec<String> {
    ws.note_sent(known.sent);
    if known.unread.is_empty() {
        return Vec::new();
    }
    if ws.is_on_no_server() {
        tracing::info!("the library has no account; nothing of it counts as sent");
        return Vec::new();
    }
    ws.note_sent(ws.asset_ids());
    known.unread
}

#[cfg(test)]
mod tests;
