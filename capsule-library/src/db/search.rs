//! The search index: every name once, who carries it, and each asset's caption
//! (SSoT: design/search § The Index).
//!
//! The rows are derived from the sidecars, the album and stack records and the place-name cache.
//! They never leave the device, and no name, caption or query is ever logged. Text is stored
//! folded, so a match here is what the core's own comparison confirms.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use capsule_core::search::compile::NameKind;
use capsule_core::search::fold;
use rusqlite::{OptionalExtension as _, params};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::db::DatabaseDriver;

/// The rows a scan for one or two characters reads before it gives up.
const SCAN_ROWS: usize = 20_000;
/// The time such a scan takes before it gives up.
const SCAN_TIME: Duration = Duration::from_millis(50);
/// The recent searches kept.
const RECENT: i64 = 20;
/// Part of every stamp. Raise it when the same asset would be indexed differently.
const PROJECTION: u8 = 1;

/// The kinds of name a sidecar or a record gives an asset. A place comes from the cache.
const OWN_KINDS: [NameKind; 4] = [
    NameKind::Label,
    NameKind::Album,
    NameKind::Camera,
    NameKind::Lens,
];

/// Which view an asset is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum View {
    /// The library: neither hidden nor trashed.
    Visible = 0,
    /// Hidden, and not trashed.
    Hidden = 1,
    /// Trashed.
    Trash = 2,
}

/// One asset as the index holds it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SearchRow {
    pub view: View,
    /// As written.
    pub caption: String,
    /// The capture's wall-clock time, in seconds.
    pub captured: i64,
    /// Every name but its places, as written.
    pub names: BTreeSet<(NameKind, String)>,
}

/// A name in the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NameRow {
    pub id: i64,
    pub kind: NameKind,
    pub key: String,
    pub name: String,
    /// How many assets of the view asked about carry it.
    pub carriers: u64,
}

/// What was found, and whether there may be more.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Found<T> {
    pub rows: Vec<T>,
    pub complete: bool,
}

const fn code(kind: NameKind) -> i64 {
    match kind {
        NameKind::Label => 0,
        NameKind::Place => 1,
        NameKind::Album => 2,
        NameKind::Camera => 3,
        NameKind::Lens => 4,
    }
}

fn kind(code: i64) -> NameKind {
    match code {
        0 => NameKind::Label,
        1 => NameKind::Place,
        2 => NameKind::Album,
        3 => NameKind::Camera,
        _ => NameKind::Lens,
    }
}

/// The column that counts a name's carriers in `view`.
const fn counter(view: View) -> &'static str {
    match view {
        View::Visible => "visible",
        View::Hidden => "hidden",
        View::Trash => "trashed",
    }
}

impl SearchRow {
    /// What tells this row from another version of itself.
    fn stamp(&self) -> i64 {
        let mut digest = Sha256::new_with_prefix([PROJECTION, self.view as u8]);
        digest.update(self.captured.to_le_bytes());
        for (kind, name) in &self.names {
            digest.update([1, code(*kind) as u8]);
            digest.update((name.len() as u64).to_le_bytes());
            digest.update(name);
        }
        digest.update([0]);
        digest.update(&self.caption);
        let bytes: [u8; 32] = digest.finalize().into();
        i64::from_le_bytes(bytes[..8].try_into().expect("eight of 32 bytes"))
    }
}

/// `text` as one quoted FTS5 string, which has no syntax inside it (F4).
fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\"\""))
}

impl DatabaseDriver {
    /// Write `asset`'s row and its names, unless they are already these.
    pub(crate) fn index_search(&self, asset: &Uuid, row: &SearchRow) -> rusqlite::Result<()> {
        let stamp = row.stamp();
        let stored: Option<i64> = self
            .conn
            .prepare_cached("SELECT stamp FROM search_assets WHERE asset = ?1")?
            .query_row(params![asset.as_bytes()], |r| r.get(0))
            .optional()?;
        if stored == Some(stamp) {
            return Ok(());
        }
        self.with_transaction(|| {
            self.remove_search(asset)?;
            self.conn
                .prepare_cached(
                    "INSERT INTO search_assets (asset, view, caption, captured, stamp)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )?
                .execute(params![
                    asset.as_bytes(),
                    row.view as i64,
                    fold(&row.caption),
                    row.captured,
                    stamp
                ])?;
            let id = self.conn.last_insert_rowid();
            self.carry(id, row.view, &row.names)
        })
    }

    /// Replace the places `asset` carries by those the cache has for it, in every language.
    pub(crate) fn index_search_places(&self, asset: &Uuid) -> rusqlite::Result<()> {
        let stored: Option<(i64, i64)> = self
            .conn
            .prepare_cached("SELECT id, view FROM search_assets WHERE asset = ?1")?
            .query_row(params![asset.as_bytes()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        // The cache names visible assets alone.
        let Some((id, 0)) = stored else {
            return Ok(());
        };
        let places: BTreeSet<_> = self
            .cached_place_names(asset)?
            .into_iter()
            .map(|name| (NameKind::Place, name))
            .collect();
        self.with_transaction(|| {
            self.drop_names(id, View::Visible, &[NameKind::Place])?;
            self.carry(id, View::Visible, &places)
        })
    }

    /// Forget `asset`, and every name nobody else carries.
    pub(crate) fn remove_search(&self, asset: &Uuid) -> rusqlite::Result<()> {
        let stored: Option<(i64, i64)> = self
            .conn
            .prepare_cached("SELECT id, view FROM search_assets WHERE asset = ?1")?
            .query_row(params![asset.as_bytes()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((id, view)) = stored else {
            return Ok(());
        };
        let view = match view {
            0 => View::Visible,
            1 => View::Hidden,
            _ => View::Trash,
        };
        self.with_transaction(|| {
            self.drop_names(id, view, &OWN_KINDS)?;
            self.drop_names(id, view, &[NameKind::Place])?;
            self.conn
                .prepare_cached("DELETE FROM search_assets WHERE id = ?1")?
                .execute(params![id])?;
            Ok(())
        })
    }

    fn carry(
        &self,
        id: i64,
        view: View,
        names: &BTreeSet<(NameKind, String)>,
    ) -> rusqlite::Result<()> {
        let counter = counter(view);
        for (kind, name) in names {
            let name_id: i64 = self
                .conn
                .prepare_cached(&format!(
                    "INSERT INTO search_names (kind, key, name, {counter}) VALUES (?1, ?2, ?3, 1)
                     ON CONFLICT (kind, name) DO UPDATE SET {counter} = {counter} + 1
                     RETURNING id"
                ))?
                .query_row(params![code(*kind), fold(name), name], |r| r.get(0))?;
            self.conn
                .prepare_cached("INSERT INTO search_carriers (name_id, asset_id) VALUES (?1, ?2)")?
                .execute(params![name_id, id])?;
        }
        Ok(())
    }

    fn drop_names(&self, id: i64, view: View, kinds: &[NameKind]) -> rusqlite::Result<()> {
        let carried: Vec<(i64, i64)> = self
            .conn
            .prepare_cached(
                "SELECT n.id, n.kind FROM search_carriers c JOIN search_names n ON n.id = c.name_id
                 WHERE c.asset_id = ?1",
            )?
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let counter = counter(view);
        for (name_id, _) in carried
            .into_iter()
            .filter(|(_, code)| kinds.contains(&kind(*code)))
        {
            self.conn
                .prepare_cached("DELETE FROM search_carriers WHERE name_id = ?1 AND asset_id = ?2")?
                .execute(params![name_id, id])?;
            self.conn
                .prepare_cached(&format!(
                    "UPDATE search_names SET {counter} = {counter} - 1 WHERE id = ?1"
                ))?
                .execute(params![name_id])?;
            self.conn
                .prepare_cached(
                    "DELETE FROM search_names
                     WHERE id = ?1 AND visible = 0 AND hidden = 0 AND trashed = 0",
                )?
                .execute(params![name_id])?;
        }
        Ok(())
    }

    /// Forget every place, whoever carries it.
    pub(crate) fn drop_search_places(&self) -> rusqlite::Result<()> {
        let place = code(NameKind::Place);
        self.conn.execute(
            "DELETE FROM search_carriers
             WHERE name_id IN (SELECT id FROM search_names WHERE kind = ?1)",
            params![place],
        )?;
        self.conn
            .execute("DELETE FROM search_names WHERE kind = ?1", params![place])?;
        Ok(())
    }

    /// The indexed assets, for finding those that no longer exist.
    pub(crate) fn searchable_assets(&self) -> rusqlite::Result<HashSet<Uuid>> {
        self.conn
            .prepare_cached("SELECT asset FROM search_assets")?
            .query_map([], |r| uuid(r, 0))?
            .collect()
    }

    /// The names that `view` holds and whose folded form contains `key`.
    pub(crate) fn names_containing(
        &self,
        key: &str,
        view: View,
    ) -> rusqlite::Result<Found<NameRow>> {
        let counter = counter(view);
        if indexed(key) {
            let rows = self
                .conn
                .prepare_cached(&format!(
                    "SELECT id, kind, key, name, {counter} FROM search_names
                     WHERE {counter} > 0
                       AND id IN (SELECT rowid FROM search_names_fts WHERE key MATCH ?1)
                     ORDER BY id"
                ))?
                .query_map(params![quoted(key)], name_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            return Ok(Found {
                rows: rows.into_iter().filter(|n| n.key.contains(key)).collect(),
                complete: true,
            });
        }
        self.scan(
            &format!(
                "SELECT id, kind, key, name, {counter} FROM search_names
                 WHERE {counter} > 0 ORDER BY id"
            ),
            name_row,
            |name| name.key.contains(key),
        )
    }

    /// The assets of `view` whose caption contains `key`.
    pub(crate) fn captions_containing(
        &self,
        key: &str,
        view: View,
    ) -> rusqlite::Result<Found<Uuid>> {
        let row = |r: &rusqlite::Row<'_>| Ok((uuid(r, 0)?, r.get::<_, String>(1)?));
        let sql = |filter: &str| {
            format!(
                "SELECT asset, caption FROM search_assets
                 WHERE view = {} AND caption <> '' {filter} ORDER BY id",
                view as i64
            )
        };
        let found = if indexed(key) {
            Found {
                rows: self
                    .conn
                    .prepare_cached(&sql(
                        "AND id IN (SELECT rowid FROM search_captions_fts WHERE caption MATCH ?1)",
                    ))?
                    .query_map(params![quoted(key)], row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
                complete: true,
            }
        } else {
            self.scan(&sql(""), row, |(_, caption)| caption.contains(key))?
        };
        Ok(Found {
            complete: found.complete,
            rows: found
                .rows
                .into_iter()
                .filter(|(_, caption)| caption.contains(key))
                .map(|(asset, _)| asset)
                .collect(),
        })
    }

    /// The rows of `sql` that `keep`s, until the budget is spent (F3).
    fn scan<T>(
        &self,
        sql: &str,
        read: fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
        keep: impl Fn(&T) -> bool,
    ) -> rusqlite::Result<Found<T>> {
        let started = Instant::now();
        let mut found = Found {
            rows: Vec::new(),
            complete: true,
        };
        let mut stmt = self.conn.prepare_cached(sql)?;
        let mut rows = stmt.query([])?;
        let mut seen = 0;
        while let Some(row) = rows.next()? {
            if seen == SCAN_ROWS || started.elapsed() > SCAN_TIME {
                found.complete = false;
                break;
            }
            seen += 1;
            let row = read(row)?;
            if keep(&row) {
                found.rows.push(row);
            }
        }
        Ok(found)
    }

    /// The names whose folded form is `key` and that `view` holds.
    pub(crate) fn names_with_key(&self, key: &str, view: View) -> rusqlite::Result<Vec<NameRow>> {
        let counter = counter(view);
        self.conn
            .prepare_cached(&format!(
                "SELECT id, kind, key, name, {counter} FROM search_names
                 WHERE key = ?1 AND {counter} > 0 ORDER BY kind, name"
            ))?
            .query_map(params![key], name_row)?
            .collect()
    }

    /// Whose name each of `names` is, in `view`.
    pub(crate) fn carriers(
        &self,
        names: impl IntoIterator<Item = i64>,
        view: View,
    ) -> rusqlite::Result<HashMap<i64, Vec<Uuid>>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT a.asset FROM search_carriers c JOIN search_assets a ON a.id = c.asset_id
             WHERE c.name_id = ?1 AND a.view = ?2",
        )?;
        names
            .into_iter()
            .map(|name| {
                let assets = stmt
                    .query_map(params![name, view as i64], |r| uuid(r, 0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok((name, assets))
            })
            .collect()
    }

    /// The assets of `view` whose wall-clock capture time is in `[from, to)`.
    pub(crate) fn captured_between(
        &self,
        from: i64,
        to: i64,
        view: View,
    ) -> rusqlite::Result<HashSet<Uuid>> {
        self.conn
            .prepare_cached(
                "SELECT asset FROM search_assets
                 WHERE view = ?1 AND captured >= ?2 AND captured < ?3",
            )?
            .query_map(params![view as i64, from, to], |r| uuid(r, 0))?
            .collect()
    }

    /// The distinct keys added after the name `id`, in order, at most `limit`.
    pub(crate) fn keys_after(&self, id: i64, limit: usize) -> rusqlite::Result<Vec<String>> {
        self.conn
            .prepare_cached(
                "SELECT DISTINCT key FROM search_names WHERE id > ?1 ORDER BY key LIMIT ?2",
            )?
            .query_map(params![id, limit as i64], |r| r.get(0))?
            .collect()
    }

    /// The id of the newest name; 0 when there is none.
    pub(crate) fn newest_name(&self) -> rusqlite::Result<i64> {
        self.conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM search_names", [], |r| {
                r.get(0)
            })
    }

    /// Remember `query` as the latest search, and forget all but the last few.
    pub(crate) fn remember_search(&self, query: &str) -> rusqlite::Result<()> {
        self.with_transaction(|| {
            self.conn.execute(
                "INSERT OR REPLACE INTO search_recent (query, turn)
                 VALUES (?1, (SELECT COALESCE(MAX(turn), 0) + 1 FROM search_recent))",
                params![query],
            )?;
            self.conn.execute(
                "DELETE FROM search_recent WHERE query NOT IN
                 (SELECT query FROM search_recent ORDER BY turn DESC LIMIT ?1)",
                params![RECENT],
            )?;
            Ok(())
        })
    }

    /// The recent searches, newest first.
    pub(crate) fn recent_searches(&self) -> rusqlite::Result<Vec<String>> {
        self.conn
            .prepare_cached("SELECT query FROM search_recent ORDER BY turn DESC")?
            .query_map([], |r| r.get(0))?
            .collect()
    }

    /// Forget every recent search, returning how many there were.
    pub(crate) fn forget_searches(&self) -> rusqlite::Result<usize> {
        self.conn.execute("DELETE FROM search_recent", [])
    }
}

/// Whether trigrams can find `key`. SQLite reads a query up to its first NUL.
fn indexed(key: &str) -> bool {
    key.chars().nth(2).is_some() && !key.contains('\0')
}

fn name_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<NameRow> {
    Ok(NameRow {
        id: r.get(0)?,
        kind: kind(r.get(1)?),
        key: r.get(2)?,
        name: r.get(3)?,
        carriers: r.get::<_, i64>(4)? as u64,
    })
}

fn uuid(r: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Uuid> {
    r.get::<_, [u8; 16]>(column).map(Uuid::from_bytes)
}

#[cfg(test)]
mod tests;
