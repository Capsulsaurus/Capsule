//! Which photos may have left this device, by what is known outside the library: the hand-off ledger
//! and the feed as the last sync stored it. The library is told ([`Workspace::note_sent`]) before it
//! makes a derivative, so that no chain others may hold is begun again (design/thumbnails, M4).
//!
//! [`Workspace::note_sent`]: capsule_library::lifecycle::Workspace::note_sent

use eyre::Result;
use uuid::Uuid;

use crate::{db, peer, syncstore};

/// The assets that `device` handed to another or that a feed listed to it.
///
/// # Errors
///
/// The ledger or the stored feed cannot be read.
pub(crate) async fn known(device: Uuid) -> Result<Vec<Uuid>> {
    let mut sent = peer::handed_off(device)?;
    let db = db::init_sqlite().await?;
    sent.extend(syncstore::listed_assets(&db).await?);
    Ok(sent)
}

/// [`known`] before a push, which goes on without it: the library knows by itself of its receipts and
/// of each bundle it built. A push with `--force` reads no feed, so this is all it is told.
pub(crate) async fn known_for_push(device: Uuid) -> Vec<Uuid> {
    known(device).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "push: what was sent before could not be read; it is not noted");
        Vec::new()
    })
}
