//! [`ProvisionedAuthority`] — the two facts a write request cannot carry, answered from stores.
//!
//! [`WriteAuthority`] is the seam invariants 6 and 7 are decided
//! at. Until now the only implementation was a test double, which meant every write path was
//! proven against facts a fixture asserted rather than facts the server holds. This is the
//! production one.
//!
//! # Invariant 6, from the album store
//!
//! An album is writable by the account it was provisioned to, pinned to the protocol the server
//! spoke when it was created — and by a **writer** on its current roster
//! ([`crate::membership`]). Either way the write is filed under the *owner's* namespace, which is
//! the one every member's devices read. A reader, a former member, a stranger and an
//! unprovisioned id are all [`AlbumWriteAccess::Denied`], one answer, which is the safe direction:
//! a write that should have been allowed is refused, never the reverse, and the refusal says
//! nothing about which of the four it was.
//!
//! # Invariant 7, from the published device directory
//!
//! This adapter answers with the account's published [`DeviceDirectory`], and the port judges the
//! device by it ([`crate::upload::DeviceInForce`]): listed and not revoked in the version in force
//! while the write is received. The entry's `added_at` is not read, because the only time a
//! manifest offers to set against it is one its signer chose.
//!
//! **An account with no published directory has no device, and is refused.** A client publishes
//! its directory at first-device enrollment, so the state is transient by design.

use std::sync::Arc;

use capsule_core::crypto::keys::DeviceDirectory;

use super::AlbumStore;
use crate::directory::DeviceDirectoryStore;
use crate::membership::{MemberRole, Membership, MembershipStore};
use crate::store::{AlbumId, UserId};
use crate::upload::{AlbumWriteAccess, AuthorityError, AuthorityFuture, WriteAuthority, WriteRole};

/// The write authority the server runs on.
#[derive(Debug, Clone)]
pub struct ProvisionedAuthority {
    albums: Arc<dyn AlbumStore>,
    directories: Arc<dyn DeviceDirectoryStore>,
    members: Arc<dyn MembershipStore>,
    clock: Arc<dyn crate::store::Clock>,
}

impl ProvisionedAuthority {
    /// Assembles the authority over the stores that hold its facts.
    ///
    /// The clock is here because an upgrade ceremony's window is evaluated on the **server's**
    /// clock and nowhere else — the deadline is a duration precisely so that a member's
    /// clock cannot move it.
    pub fn new(
        albums: Arc<dyn AlbumStore>,
        directories: Arc<dyn DeviceDirectoryStore>,
        members: Arc<dyn MembershipStore>,
        clock: Arc<dyn crate::store::Clock>,
    ) -> Self {
        Self {
            albums,
            directories,
            members,
            clock,
        }
    }
}

/// Map a store failure onto the authority's own error.
///
/// The authority does not report *which* store could not answer: a caller can only act on "no
/// decision was reached", and the store's own detail is already in the log line it wrote.
fn unavailable(error: &crate::store::StoreError) -> AuthorityError {
    AuthorityError::unavailable(error.to_string())
}

impl ProvisionedAuthority {
    /// The capacity `caller`'s roster seat gives them on `album`, if any.
    ///
    /// Only a *writer* member writes; a reader, a former member and a stranger are one `None`,
    /// which the caller renders as the same `Denied` an unprovisioned album gets.
    async fn member_role(
        &self,
        album: &AlbumId,
        caller: &UserId,
    ) -> Result<Option<WriteRole>, AuthorityError> {
        let membership = self
            .members
            .membership(album, caller)
            .await
            .map_err(|error| {
                tracing::error!(%error, %album, "the membership store could not answer");
                unavailable(&error)
            })?;
        Ok(match membership {
            Membership::Member {
                role: MemberRole::Writer,
                ..
            } => Some(WriteRole::Member),
            Membership::Member { .. } | Membership::Revoked(_) | Membership::Never => None,
        })
    }
}

impl WriteAuthority for ProvisionedAuthority {
    fn album_write_access<'a>(
        &'a self,
        caller: &'a UserId,
        album: &'a AlbumId,
    ) -> AuthorityFuture<'a, AlbumWriteAccess> {
        Box::pin(async move {
            let Some(record) = self.albums.read(album).await.map_err(|error| {
                tracing::error!(%error, %album, "the album store could not answer");
                unavailable(&error)
            })?
            else {
                // Unprovisioned. One answer with every other refusal: the id is client-derived
                // and unguessable, and distinguishing would say whether it is taken.
                return Ok(AlbumWriteAccess::Denied);
            };

            let role = if record.owner_id.as_str() == caller.as_str() {
                WriteRole::Owner
            } else {
                // Somebody else's album: the roster decides.
                match self.member_role(album, caller).await? {
                    Some(role) => role,
                    None => return Ok(AlbumWriteAccess::Denied),
                }
            };

            let now = self.clock.now();
            Ok(AlbumWriteAccess::Writable {
                owner_id: record.owner_id,
                role,
                // An expired ceremony is reported as none, because the deadline
                // passing *is* the abort. Nothing has to run to clear it, which is what stops
                // a proposer who vanished from freezing an album forever.
                quiescing_under: record
                    .upgrade
                    .as_ref()
                    .filter(|quiescence| !quiescence.is_expired(now))
                    .map(|quiescence| quiescence.intent.intent_id),
                protocol_pin: record.protocol_version,
                retention_secs: record.retention_secs,
            })
        })
    }

    fn device_directory<'a>(
        &'a self,
        user: &'a UserId,
    ) -> AuthorityFuture<'a, Option<DeviceDirectory>> {
        Box::pin(async move { self.published_directory(user, false).await })
    }

    fn last_directory<'a>(
        &'a self,
        user: &'a UserId,
    ) -> AuthorityFuture<'a, Option<DeviceDirectory>> {
        Box::pin(async move { self.published_directory(user, true).await })
    }
}

impl ProvisionedAuthority {
    /// `user`'s published device directory, decoded, or `None` when there is none. An account
    /// that has ended has none, unless `even_ended`.
    async fn published_directory(
        &self,
        user: &UserId,
        even_ended: bool,
    ) -> Result<Option<DeviceDirectory>, AuthorityError> {
        let Some(published) = self
            .directories
            .fetch(user)
            .await
            .map_err(|error| {
                tracing::error!(%error, %user, "the device directory store could not answer");
                unavailable(&error)
            })?
            .filter(|published| even_ended || published.revoked.is_none())
        else {
            tracing::info!(%user, "no device directory in force, so none of its devices may write");
            return Ok(None);
        };

        // The bytes are the account's own signed document. Failing to decode one the server
        // itself accepted is a server-side inconsistency, so it is logged loudly and answered as
        // "no directory" — the refusing direction.
        let Ok(directory) = capsule_core::cbor::from_slice::<DeviceDirectory>(&published.document)
        else {
            tracing::error!(%user, "a stored device directory does not decode");
            return Ok(None);
        };
        Ok(Some(directory))
    }
}
