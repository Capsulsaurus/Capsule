//! What was sent from this device ([`capsule_app::sent`]), for a command: it reads the feed through the
//! CLI's database, which it creates and brings up to date.

use capsule_app::sent::{Known, note_known};
use capsule_library::lifecycle::Workspace;
use uuid::Uuid;

use crate::{db, syncstore};

async fn known(device: Uuid) -> Known {
    Known::of(device, listed().await)
}

async fn listed() -> eyre::Result<Vec<Uuid>> {
    let db = db::init_sqlite().await?;
    Ok(syncstore::listed_assets(&db).await?)
}

/// Tell `ws` what was sent, before the pictures it lacks are made. Returns what could not be read, as
/// [`note_known`] does.
pub(crate) async fn note(ws: &Workspace) -> Vec<String> {
    note_known(ws, known(ws.device_id()).await)
}

/// What was sent, before a push. It goes on without what cannot be read: the library knows by itself
/// of its receipts and of each bundle it built. A push with `--force` reads no feed, so this is all
/// it is told.
pub(crate) async fn known_for_push(device: Uuid) -> Vec<Uuid> {
    known(device).await.sent
}
