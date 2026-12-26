//! The rotation a push over the whole library ends with
//! ([Rotation](https://docs/design/cryptography/album-keys/#rotation)).
//!
//! Closing an epoch fixes what it admitted, so the device that closes one must have read the
//! account's feed to its head. The feed is read page by page. Every record of an album that is due, or
//! of a photo the library holds and cannot read, is verified as it comes, with those before it, when
//! the library does not hold it. The read ends with a page that holds nothing more, asked for after
//! the last record was judged, so a record that arrives meanwhile is on a page of its own. Where the
//! feed cannot be read, or holds a record that may still verify, the album stays at its epoch and
//! the summary says so. The push itself has done its work by then and does not fail for it.

use std::collections::HashSet;

use capsule_core::crypto::hash::hash_bytes;
use capsule_library::lifecycle::{FeedRecords, LifecycleError, Workspace};
use capsule_sdk::auth::Session;
use capsule_sdk::fetch::{HttpBlobSource, RangedFetcher};
use capsule_sdk::net::ConnectionClass;
use capsule_sdk::sync::{
    FeedEntry, HistoryError, SyncConsumer, SyncCursor, SyncState, fetch_history,
};
use serde::Serialize;
use uuid::Uuid;

use super::held::local_chain;
use super::{
    DEFAULT_SYNC_PAGE_SIZE, PushSummary, RemoteConfig, RemoteError, blob_source, refresh_directory,
};
use crate::peering_state::feed_asset_uuid;
use crate::syncstore;

/// An album that was due to rotate and stays at its epoch. The next push tries again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RotationWait {
    /// The album.
    pub album_id: String,
    /// The stable reason.
    pub reason: RotationWaitReason,
    /// What was found, in English.
    pub detail: String,
}

/// Why an album that is due does not rotate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RotationWaitReason {
    /// The account's device list or its feed could not be read to the end.
    FeedUnread,
    /// The feed or the library holds photos of the album that this device could not verify yet.
    CreatesUnsettled,
    /// The album's keys do not let this device open an epoch.
    Refused,
}

impl RotationWait {
    fn new(album_id: Uuid, reason: RotationWaitReason, detail: impl ToString) -> Self {
        Self {
            album_id: album_id.to_string(),
            reason,
            detail: detail.to_string(),
        }
    }
}

impl PushSummary {
    /// Rotate the albums of `workspace` that are due at `now`, but for those with something this
    /// run left to send.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Lifecycle`] when the keystore cannot be written.
    pub(super) async fn rotate_due_albums(
        &mut self,
        remote: &RemoteConfig,
        session: Session,
        workspace: &mut Workspace,
        now: jiff::Timestamp,
    ) -> Result<(), RemoteError> {
        let unsettled: HashSet<Uuid> = self.unsettled_albums(workspace);
        let due = workspace.albums_due(now, &unsettled)?;
        if due.is_empty() {
            return Ok(());
        }
        let feed = match feed_records(remote, session, workspace, &due).await {
            Ok(Some(feed)) => feed,
            Ok(None) => return Ok(()),
            Err(error) => {
                tracing::warn!(%error, due = due.len(), "the feed was not read to its head; no album rotates");
                let wait =
                    |id: &Uuid| RotationWait::new(*id, RotationWaitReason::FeedUnread, &error);
                self.waiting_rotations = due.iter().map(wait).collect();
                return Ok(());
            }
        };
        let done = workspace.rotate_albums(&due, &feed)?;
        self.rotated_albums = done.rotated.len();
        self.waiting_rotations = done
            .waiting
            .into_iter()
            .map(|(album_id, error)| {
                let reason = match error {
                    LifecycleError::CreatesUnsettled { .. }
                    | LifecycleError::CreatesUnread { .. } => RotationWaitReason::CreatesUnsettled,
                    _ => RotationWaitReason::Refused,
                };
                RotationWait::new(album_id, reason, error)
            })
            .collect();
        Ok(())
    }
}

/// Read the account's feed to its head for the records of the albums `due` that `workspace` does
/// not hold. `None` when the account has another device, and no album may rotate.
///
/// The device list comes first: it says whether there is another device, and by whom a record may
/// be signed.
async fn feed_records(
    remote: &RemoteConfig,
    session: Session,
    workspace: &mut Workspace,
    due: &[Uuid],
) -> Result<Option<FeedRecords>, RemoteError> {
    refresh_directory(remote, session.clone(), workspace, false).await?;
    if workspace.has_another_device() {
        tracing::debug!("the account has another device; no album rotates on the schedule");
        return Ok(None);
    }
    let chains = blob_source(remote, session.clone());
    let fetcher = RangedFetcher::new(ConnectionClass::Unmetered);
    let consumer = SyncConsumer::with_session(&remote.sync_endpoint, session)?;
    let mut state = SyncState::restore(SyncCursor::start(), Vec::new());
    let mut feed = FeedRecords::default();
    loop {
        let page = consumer
            .pull_into(&mut state, DEFAULT_SYNC_PAGE_SIZE)
            .await?;
        if page.entries.is_empty() {
            return Ok(Some(feed));
        }
        for entry in &page.entries {
            // A photo the library holds and cannot read keeps every album waiting that it may be of,
            // so what the feed says of it counts whatever album the feed gives.
            let unread = || {
                feed_asset_uuid(&entry.asset_id).is_some_and(|asset| workspace.is_unread(&asset))
            };
            let album =
                feed_asset_uuid(&entry.album_id).filter(|album| due.contains(album) || unread());
            if let Some(album) = album {
                note_entry(workspace, &chains, &fetcher, &mut feed, album, entry).await?;
            }
        }
    }
}

/// Note in `feed` the chain of the asset `entry` names, unless the library holds the entry's record.
async fn note_entry(
    workspace: &Workspace,
    chains: &HttpBlobSource,
    fetcher: &RangedFetcher,
    feed: &mut FeedRecords,
    album: Uuid,
    entry: &FeedEntry,
) -> Result<(), RemoteError> {
    let Some(asset) = feed_asset_uuid(&entry.asset_id) else {
        tracing::warn!(%album, "a feed entry names no asset; it has no record to admit");
        return Ok(());
    };
    if syncstore::is_bare_purge(entry) {
        feed.purged(&asset);
        return Ok(());
    }
    // The record's hash is the digest of the bytes the feed serves.
    let head = hash_bytes(&entry.manifest_cbor);
    let held = local_chain(workspace, &asset)
        .is_some_and(|chain| chain.records.iter().any(|held| held.record_hash() == head));
    if held {
        return Ok(());
    }
    match fetch_history(fetcher, chains, &entry.manifest_cbor).await {
        Ok(mut chain) => {
            chain.push(entry.manifest_cbor.clone());
            workspace.note_feed_chain(feed, album, asset, &chain)?;
        }
        Err(error) if may_still_verify(&error) => {
            tracing::warn!(%album, %asset, %error, "the history of a feed entry could not be read; the album waits");
            feed.unsettle(album, asset);
        }
        Err(error) => {
            tracing::warn!(%album, %asset, %error, "a feed entry has a history that never verifies; it holds up nothing");
        }
    }
    Ok(())
}

/// Whether an entry whose history ended in `error` may verify at a later run: its records could not
/// be had, or a newer version of Capsule wrote one. A damaged history and one longer than any client
/// reads stay what they are, and a server could otherwise keep an album at its epoch with one.
fn may_still_verify(error: &HistoryError) -> bool {
    match error {
        HistoryError::Fetch { .. } | HistoryError::Newer { .. } => true,
        HistoryError::Malformed { .. } | HistoryError::TooLong { .. } | HistoryError::Unbound => {
            false
        }
    }
}

#[cfg(test)]
mod tests;
