//! The authority an index write is decided under: [`WritePrecondition`].
//!
//! # Why the index asks again
//!
//! Invariants 6 and 7 are decided by the route that opens a write and once more before
//! finalization commits bytes ([`crate::upload::finalize`], F3). Both are reads taken outside
//! the index transaction, so a roster, an album or a directory written between the read and the
//! transaction would not be seen. Invariant 15 therefore has them decided again **inside** the
//! index transaction, under the locks the writers of those facts take: whichever of the two
//! commits first, the other sees it.
//!
//! # One order for the locks
//!
//! Device directory, album, membership, then the asset row, the album's index lock and the
//! counters. The writers of the first three hold one lock each and take none of the index's, so
//! nothing can wait on an index write that is waiting on it. An index write only reads those
//! facts, so it takes their locks **shared**: concurrent finalizations never wait on each other
//! for them.
//!
//! # What a held write answers
//!
//! The verdict is applied after the idempotency check and before any other rule. A write the
//! index already committed is answered as held or replayed whatever has changed since, because
//! nothing is being written; only a write that would change a row is refused
//! ([`super::BlobOutcome::Unauthorized`], [`super::OpOutcome::Unauthorized`]).

use std::sync::Arc;

use capsule_core::crypto::keys::DeviceDirectory;
use uuid::Uuid;

use crate::album::{AlbumRecord, InMemoryAlbums};
use crate::directory::{InMemoryDeviceDirectory, PublishedDirectory};
use crate::membership::memory::InMemoryMembership;
use crate::membership::{MemberRole, Membership};
use crate::moderation::InMemoryModeration;
use crate::store::{AlbumId, OwnerId, StoreError, UserId};
use crate::upload::DeviceInForce;

/// Who is writing, with which device, to which album — and what the caller was told about that
/// album when it passed the earlier check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritePrecondition {
    /// The account the write is made by.
    pub uploader: UserId,
    /// The device its manifest names.
    pub device: Uuid,
    /// The album it is written to.
    pub album: AlbumId,
    /// The owner the album answered with; the namespace the row is filed under.
    pub owner: OwnerId,
    /// The protocol date the album answered with.
    pub protocol_pin: String,
    /// Whether the write is a delete or a restore by the album's owner, the two writes that go on
    /// after the account ended (keys C3).
    pub owners_trash: bool,
}

/// Which half of a [`WritePrecondition`] no longer holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorityFault {
    /// The device is not listed, or is revoked, in the directory in force (invariant 7).
    DeviceNotAuthorized,
    /// The album does not exist, is another owner's or at another pin, or the account is neither
    /// its owner nor a writer on its roster (invariant 6).
    AlbumNotWritable,
}

impl WritePrecondition {
    /// Judge the facts in force. One definition, so the two adapters cannot differ.
    ///
    /// # Errors
    ///
    /// The [`AuthorityFault`] naming the half that does not hold.
    pub fn judge(
        &self,
        album: Option<&AlbumRecord>,
        membership: &Membership,
        directory: Option<&PublishedDirectory>,
    ) -> Result<(), AuthorityFault> {
        let verdict = self
            .judge_device(directory)
            .and_then(|()| self.judge_album(album, membership));
        if let Err(fault) = verdict {
            tracing::info!(
                uploader = %self.uploader,
                device = %self.device,
                album = %self.album,
                ?fault,
                "a write's authority no longer holds inside its index transaction"
            );
        }
        verdict
    }

    /// Invariant 7's half, by the check every route and finalization make.
    fn judge_device(&self, directory: Option<&PublishedDirectory>) -> Result<(), AuthorityFault> {
        let outlives_the_account =
            self.owners_trash && self.uploader.as_str() == self.owner.as_str();
        let in_force =
            directory.filter(|published| outlives_the_account || published.revoked.is_none());
        let decoded = in_force.and_then(|published| {
            capsule_core::cbor::from_slice::<DeviceDirectory>(&published.document)
                .map_err(|error| {
                    tracing::error!(user = %self.uploader, %error, "a stored device directory does not decode");
                })
                .ok()
        });
        DeviceInForce::judge(decoded.as_ref(), self.device)
            .map(|_| ())
            .map_err(|fault| {
                tracing::debug!(user = %self.uploader, device = %self.device, %fault, "the directory in force refuses a write's device");
                AuthorityFault::DeviceNotAuthorized
            })
    }

    /// Invariant 6's half. Upgrade quiescence is not asked again: a session opened before the
    /// freeze is what the ceremony's drain waits for, so it is let finish.
    fn judge_album(
        &self,
        album: Option<&AlbumRecord>,
        membership: &Membership,
    ) -> Result<(), AuthorityFault> {
        let unchanged = album.is_some_and(|record| {
            record.owner_id == self.owner && record.protocol_version == self.protocol_pin
        });
        let writes = self.uploader.as_str() == self.owner.as_str()
            || matches!(
                membership,
                Membership::Member {
                    role: MemberRole::Writer,
                    ..
                }
            );
        if unchanged && writes {
            Ok(())
        } else {
            Err(AuthorityFault::AlbumNotWritable)
        }
    }
}

/// The facts a [`WritePrecondition`] is judged on, held still for the length of one write.
///
/// What [`super::memory::InMemoryAssetIndex`] is built over. The PostgreSQL adapter needs no
/// such seam: its facts are rows of the same database, read inside the same transaction.
pub trait AuthorityFacts: std::fmt::Debug + Send + Sync {
    /// Call `write` exactly once with the verdict on `precondition`, while no writer of the
    /// facts it was judged on can commit.
    ///
    /// # Errors
    ///
    /// [`StoreError`] when the facts could not be read; `write` was then not called.
    fn while_held(
        &self,
        precondition: &WritePrecondition,
        write: &mut dyn FnMut(Result<(), AuthorityFault>),
    ) -> Result<(), StoreError>;
}

/// [`AuthorityFacts`] over the in-memory stores.
#[derive(Debug, Clone)]
pub struct InMemoryFacts {
    /// Device directories.
    pub directories: Arc<InMemoryDeviceDirectory>,
    /// Albums.
    pub albums: Arc<InMemoryAlbums>,
    /// Rosters.
    pub members: Arc<InMemoryMembership>,
    /// Account standing, which the rosters are decided on.
    pub moderation: Arc<InMemoryModeration>,
}

impl Default for InMemoryFacts {
    fn default() -> Self {
        let moderation = Arc::new(InMemoryModeration::new());
        Self {
            directories: Arc::default(),
            albums: Arc::default(),
            members: Arc::new(InMemoryMembership::new().with_standing(moderation.clone())),
            moderation,
        }
    }
}

impl AuthorityFacts for InMemoryFacts {
    fn while_held(
        &self,
        precondition: &WritePrecondition,
        write: &mut dyn FnMut(Result<(), AuthorityFault>),
    ) -> Result<(), StoreError> {
        let directories = self.directories.held();
        let albums = self.albums.held();
        let members = self.members.held();
        write(precondition.judge(
            albums.get(&precondition.album),
            &members.membership(&precondition.album, &precondition.uploader),
            directories.get(&precondition.uploader),
        ));
        Ok(())
    }
}

#[cfg(test)]
mod tests;
