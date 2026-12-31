//! Which photos may have left this device, by what is known outside the library: the hand-off ledger
//! and the feed as the last sync stored it. The library is told ([`Workspace::note_sent`]) before it
//! makes a derivative, so that no chain others may hold is begun again (design/thumbnails, M4).
//!
//! [`Workspace::note_sent`]: capsule_library::lifecycle::Workspace::note_sent

use std::path::Path;

use capsule_app::open::sync_store_path;
use capsule_library::lifecycle::Workspace;
use uuid::Uuid;

use crate::{db, peer, syncstore};

const LEDGER: &str = "the ledger of what was handed to other devices";
const DATABASE: &str = "the CLI's database";

/// What is known outside the library.
#[derive(Debug, Default)]
struct Known {
    /// The assets that were handed to another device or that a feed listed to this one.
    sent: Vec<Uuid>,
    /// What could not be read, and why.
    unread: Vec<String>,
}

impl Known {
    /// [`read`](Self::read) without a runtime, and without creating the CLI's database or bringing
    /// an older one up to date.
    fn from_disk(device: Uuid, database: Option<&Path>) -> Self {
        let mut known = Self::default();
        known.take(LEDGER, peer::handed_off(device));
        let listed = database.map_or_else(|| Ok(Vec::new()), syncstore::listed_at);
        known.take(DATABASE, listed);
        known
    }

    /// Of `device`. One source that cannot be read does not hide the other.
    async fn read(device: Uuid) -> Self {
        let mut known = Self::default();
        known.take(LEDGER, peer::handed_off(device));
        known.take(DATABASE, listed().await);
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

async fn listed() -> eyre::Result<Vec<Uuid>> {
    let db = db::init_sqlite().await?;
    Ok(syncstore::listed_assets(&db).await?)
}

/// Tell `ws` what was sent, before the pictures it lacks are made. Returns what could not be read:
/// every photo is then noted as sent, so that no second chain is begun. A library that is on no
/// server sent nothing, so nothing is missing there and none is noted on a guess.
pub(crate) async fn note(ws: &Workspace) -> Vec<String> {
    let known = Known::read(ws.device_id()).await;
    note_known(ws, known)
}

/// Tell `ws` what was sent, as `capsule library previews` does, for the desktop app: it does this each
/// time that it looks for missing pictures, and is not in an async context. Only reads. Returns what
/// could not be read: every photo is then noted as sent, unless the library is on no server.
pub fn note_from_disk(ws: &Workspace) -> Vec<String> {
    let database = sync_store_path();
    note_known(ws, Known::from_disk(ws.device_id(), database.as_deref()))
}

fn note_known(ws: &Workspace, known: Known) -> Vec<String> {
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

/// What was sent, before a push. It goes on without what cannot be read: the library knows by itself
/// of its receipts and of each bundle it built. A push with `--force` reads no feed, so this is all
/// it is told.
pub(crate) async fn known_for_push(device: Uuid) -> Vec<Uuid> {
    Known::read(device).await.sent
}

#[cfg(test)]
mod tests;
