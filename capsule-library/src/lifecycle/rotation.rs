//! The schedule an album rotates on (SSoT: [Rotation]).
//!
//! [Rotation]: https://docs/design/cryptography/album-keys/#rotation

use std::collections::HashSet;

use capsule_core::crypto::keys::albumstore::AlbumStoreError;
use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use super::{FeedCreates, LifecycleError, Result, Workspace};

/// How long an epoch is written under before the schedule closes it.
pub const ROTATION_INTERVAL: SignedDuration = SignedDuration::from_hours(30 * 24);

/// What [`Workspace::rotate_albums`] did.
#[derive(Debug, Default)]
pub struct Rotations {
    /// The albums that opened a new epoch.
    pub rotated: Vec<Uuid>,
    /// The albums that stay at their epoch, each with the reason. The next run tries them again.
    pub waiting: Vec<(Uuid, LifecycleError)>,
}

impl Workspace {
    /// The albums whose epoch is [`ROTATION_INTERVAL`] old at `now`, for
    /// [`rotate_albums`](Self::rotate_albums).
    ///
    /// `unsettled` names the albums with something the server does not have yet. Their turn comes
    /// once it does, because the server refuses what an epoch before the album's newest signed.
    ///
    /// An epoch opened at a time this device does not know, or in the future, starts its interval
    /// now.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::AlbumStore`] when the keystore cannot be written.
    #[tracing::instrument(skip_all)]
    pub fn albums_due(&mut self, now: Timestamp, unsettled: &HashSet<Uuid>) -> Result<Vec<Uuid>> {
        let second = now.as_second();
        let mut due = Vec::new();
        let mut started = false;
        for album in self
            .albums
            .values_mut()
            .filter(|album| album.admin.is_some())
        {
            match album.epoch_opened_at.filter(|opened| *opened <= second) {
                None => {
                    album.epoch_opened_at = Some(second);
                    started = true;
                }
                Some(opened) if is_due(opened, second) => due.push(album.album_id),
                Some(_) => {}
            }
        }
        if started {
            self.persist_albums()?;
        }
        due.retain(|album_id| {
            let settled = !unsettled.contains(album_id);
            if !settled {
                tracing::info!(%album_id, "an album is due to rotate, and waits until the server has all of it");
            }
            settled
        });
        due.sort_unstable();
        Ok(due)
    }

    /// Make every album due to rotate, because somebody who should not have its keys any more does.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::AlbumStore`] when the keystore cannot be written.
    pub fn make_albums_due(&mut self) -> Result<()> {
        for album in self.albums.values_mut() {
            album.epoch_opened_at = Some(0);
        }
        self.persist_albums()
    }

    /// Rotate the albums `due`, each closing its epoch over the creates this library holds and
    /// those `feed` names.
    ///
    /// Nothing rotates while the account [has another device](Self::has_another_device). An album
    /// that cannot rotate is reported and left, and stops no other.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::AlbumStore`] when the keystore cannot be written. That album stays at its
    /// epoch, and those after it are not tried.
    #[tracing::instrument(skip_all, fields(due = due.len()))]
    pub fn rotate_albums(&mut self, due: &[Uuid], feed: &FeedCreates) -> Result<Rotations> {
        let mut done = Rotations::default();
        if self.has_another_device() {
            tracing::debug!("the account has another device; no album rotates on the schedule");
            return Ok(done);
        }
        for &album_id in due {
            match self.rotate_epoch(album_id, feed) {
                Ok(epoch) => {
                    tracing::info!(%album_id, epoch, "an album rotated on its schedule");
                    done.rotated.push(album_id);
                }
                // The one failure of the store that is the album's own, and not of the write.
                Err(LifecycleError::AlbumStore(error))
                    if !matches!(error, AlbumStoreError::MalformedSeed(_)) =>
                {
                    return Err(error.into());
                }
                Err(error) => {
                    tracing::warn!(%album_id, %error, "an album is due to rotate and could not");
                    done.waiting.push((album_id, error));
                }
            }
        }
        Ok(done)
    }

    /// Whether the account lists a device that is not this one and not revoked. The schedule stands
    /// still then: two devices that each opened an epoch would hold different keys for it, and
    /// neither could take the other's.
    #[must_use]
    pub fn has_another_device(&self) -> bool {
        let own = self.account.device.device_id;
        self.directory
            .core
            .devices
            .iter()
            .any(|device| device.device_id != own && device.revoked_at.is_none())
    }
}

/// Whether an epoch opened at `opened` has had its interval by `now`, both in unix seconds.
fn is_due(opened: i64, now: i64) -> bool {
    now.saturating_sub(opened) >= ROTATION_INTERVAL.as_secs()
}

#[cfg(test)]
mod tests;
