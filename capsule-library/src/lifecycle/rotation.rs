//! The schedule an album rotates on (SSoT: [Rotation]).
//!
//! [Rotation]: https://docs/design/cryptography/album-keys/#rotation

use std::collections::HashSet;

use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use super::{Result, Workspace};

/// How long an epoch is written under before the schedule closes it.
pub const ROTATION_INTERVAL: SignedDuration = SignedDuration::from_hours(30 * 24);

impl Workspace {
    /// Rotate every album whose epoch is [`ROTATION_INTERVAL`] old at `now`, and return them.
    ///
    /// `unsettled` names the albums with something the server does not have yet. Their turn comes
    /// once it does, because the server refuses what an epoch before the album's newest signed.
    ///
    /// Nothing rotates while the account has another device. Two devices that each opened an epoch
    /// would hold different keys for it, and neither could take the other's.
    ///
    /// An epoch opened at a time this device does not know, or in the future, starts its interval
    /// now. An album that cannot rotate is logged and left, and stops no other.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::AlbumStore`](super::LifecycleError::AlbumStore) when the keystore cannot be
    /// written.
    #[tracing::instrument(skip_all)]
    pub fn rotate_due_albums(
        &mut self,
        now: Timestamp,
        unsettled: &HashSet<Uuid>,
    ) -> Result<Vec<Uuid>> {
        if self.has_another_device() {
            tracing::debug!("the account has another device; no album rotates on the schedule");
            return Ok(Vec::new());
        }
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
        let mut rotated = Vec::new();
        for album_id in due {
            if unsettled.contains(&album_id) {
                tracing::info!(%album_id, "an album is due to rotate, and waits until the server has all of it");
                continue;
            }
            match self.rotate_epoch(album_id) {
                Ok(epoch) => {
                    tracing::info!(%album_id, epoch, "an album rotated on its schedule");
                    rotated.push(album_id);
                }
                Err(error) => {
                    tracing::warn!(%album_id, %error, "an album is due to rotate and could not");
                }
            }
        }
        Ok(rotated)
    }

    /// Whether the account lists a device that is not this one and not revoked.
    fn has_another_device(&self) -> bool {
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
