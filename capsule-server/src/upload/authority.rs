//! [`WriteAuthority`] — the two durable facts the envelope gate cannot answer from the
//! request.
//!
//! # Why this is a port and not a lookup
//!
//! Eleven of the fifteen invariants the gate runs are pure functions of the request
//! ([`capsule_core::validation`] owns them). Two are not:
//!
//! - **Invariant 6** — the album must exist and the owner must have write capability on it,
//!   and the album's *pinned* protocol version is what the request is compared against. The
//!   Salvo gate compared the request's `protocol_version` against **itself**
//!   (`album_pin: &request.protocol_version`), so the first write to an album self-certified
//!   its own pin. Taking the pin from this port instead
//!   makes the self-check unrepresentable — there is no value in scope to compare a request
//!   with except the album's own.
//! - **Invariant 7** — the `created_by_device` on the envelope must be listed and unrevoked in
//!   the uploader's device directory **in the version in force when the server receives the
//!   write**. No time is compared: the manifest's `timestamp` is the signer's own claim, so a
//!   floor on it would be passed by backdating and would refuse an honest device whose clock runs
//!   behind.
//!
//! # No adapter here, deliberately
//!
//! There is no implementation in `src/`, for the reason [`crate::auth`] records for
//! [`AccountDirectory`](crate::auth::AccountDirectory): the real one is Postgres — the album
//! table, its pin column and the device directory — and
//! the test one is a double, which belongs in a test binary rather than inside a server
//! binary. This slice declares what the gate needs and refuses by default without it; wiring
//! the adapters is the work of the changes that own those tables.
//!
//! # One check for the device
//!
//! Upload create, finalization, drop adoption, a lifecycle op and a re-announcement all ask
//! [`WriteAuthority::device_in_force`], and the index transaction asks the same
//! [`DeviceInForce::judge`] again under the directory's lock. The answer is a value that only that
//! function makes, and [`GateContext`](super::GateContext) cannot be built without one, so a new
//! write path cannot forget the check or make a second version of it. An adapter supplies
//! [`WriteAuthority::device_directory`] and nothing else.
//!
//! "In force at receipt" needs no stored history here: each check reads the current directory
//! while it holds the write, so the version it reads is the one in force then. Only a rebuild
//! judges a write received earlier, and it takes the version from the owner ledger
//! ([`crate::ledger::directory`]).

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use capsule_core::crypto::keys::DeviceDirectory;
use uuid::Uuid;

use crate::store::{AlbumId, OwnerId, UserId};

/// The future every authority lookup returns.
///
/// Boxed rather than `async fn` in trait position for the reason [`crate::store`] boxes its
/// own: the application context holds an `Arc<dyn WriteAuthority>`, so the server does not
/// become generic over where albums are kept.
pub type AuthorityFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, AuthorityError>> + Send + 'a>>;

/// What can go wrong asking the authority.
///
/// One variant: from a route's point of view every failure here has the same shape — the
/// question was not answered, so the write must not proceed. Which backend failed and how is
/// the adapter's log line, not the route's decision.
#[derive(Debug, thiserror::Error)]
#[error("the write authority could not answer: {detail}")]
pub struct AuthorityError {
    /// The adapter's own description of the failure, for the operator's log.
    pub detail: String,
}

impl AuthorityError {
    /// An authority that could not answer, with `detail` for the log.
    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
        }
    }
}

/// In what capacity a caller may write to an album.
///
/// Two values, because the server decides two things from it and no more: under whose namespace
/// the write is filed (always the owner's) and whether the caller is that owner. The finer
/// MLS-side distinctions never reach the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteRole {
    /// The account the album was provisioned to.
    Owner,
    /// A writer on the album's current roster.
    Member,
}

/// Whether a caller may add a blob to an album, under whose namespace, and under which protocol
/// pin.
///
/// A missing album, somebody else's album, a reader's membership and a revoked one are **one
/// variant**, deliberately: the error taxonomy answers all of them with
/// `403 error.upload.album_access_denied`, and telling a caller which applied would turn the
/// endpoint into an oracle for album ids and rosters it cannot otherwise see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlbumWriteAccess {
    /// The album exists, the caller may write to it, and this is its immutable protocol pin.
    Writable {
        /// The account the album is filed under — the namespace every write lands in, whoever
        /// makes it. A member's asset is the owner's asset: the owner's feed is the one every
        /// device of every member reads, so filing elsewhere would make the write invisible.
        owner_id: OwnerId,
        /// Whether the caller is that owner or a writer member.
        role: WriteRole,
        /// The album's pinned protocol version (`YYYY-MM-DD`), set when it was provisioned.
        protocol_pin: String,
        /// The upgrade ceremony the album is quiescing under, if any.
        ///
        /// Carried on the *write access* rather than fetched separately, for the reason the
        /// serving path carries a hold on the blob reference: the answer has to come from the
        /// same read that decided the access, or an upgrade that began between the two is one a
        /// write slips past. `None` covers both "no ceremony" and "the ceremony's deadline has
        /// passed" — an expired quiescence aborts the upgrade, so it is indistinguishable from
        /// none by design.
        quiescing_under: Option<uuid::Uuid>,
        /// How long the album keeps a deleted asset, in seconds, fixed when it was provisioned.
        retention_secs: u64,
    },
    /// The album does not exist, or the caller may not write to it.
    Denied,
}

/// A device that the directory version in force lists and has not revoked (invariant 7).
///
/// Made only by [`Self::judge`], so holding one is holding the verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceInForce {
    device: Uuid,
    directory_version: u64,
}

/// Why a device may not sign what the server is receiving.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DeviceFault {
    /// The account has published no directory, or the stored one does not decode.
    #[error("the account has no device directory in force")]
    NoDirectory,
    /// The version in force does not list the device.
    #[error("the directory in force does not list the device")]
    Unlisted,
    /// The version in force lists the device as revoked. The entry is kept so that what it signed
    /// before stays verifiable, and it admits nothing new.
    #[error("the device is revoked in the directory in force")]
    Revoked,
}

impl DeviceInForce {
    /// Judge `device` by `directory`, the version in force when the write was received.
    ///
    /// # Errors
    ///
    /// The [`DeviceFault`] that keeps the device from signing it.
    pub fn judge(directory: Option<&DeviceDirectory>, device: Uuid) -> Result<Self, DeviceFault> {
        let directory = directory.ok_or(DeviceFault::NoDirectory)?;
        let entry = directory.device(&device).ok_or(DeviceFault::Unlisted)?;
        if entry.revoked_at.is_some() {
            return Err(DeviceFault::Revoked);
        }
        Ok(Self {
            device,
            directory_version: directory.core.directory_version,
        })
    }

    /// The device.
    #[must_use]
    pub fn device(&self) -> Uuid {
        self.device
    }

    /// The directory version it was judged by.
    #[must_use]
    pub fn directory_version(&self) -> u64 {
        self.directory_version
    }
}

/// The durable facts invariants 6 and 7 are decided against.
pub trait WriteAuthority: fmt::Debug + Send + Sync {
    /// Whether `caller` may add a blob to `album`, under whose namespace, and the album's
    /// protocol pin.
    ///
    /// Keyed on the **caller**, not on a declared owner: the authority is what knows whose album
    /// it is, and a route that asked "may this owner write" with an owner the caller named would
    /// be checking the caller's own claim.
    fn album_write_access<'a>(
        &'a self,
        caller: &'a UserId,
        album: &'a AlbumId,
    ) -> AuthorityFuture<'a, AlbumWriteAccess>;

    /// `device`, when `user`'s directory in force now lists it unrevoked, or `None` when it may
    /// not sign what the server is receiving.
    ///
    /// `None` is a refusal, not an absence to work around, and an account that has published no
    /// directory has no device. Which [`DeviceFault`] it was is logged and not returned: the wire
    /// answers all of them alike.
    fn device_in_force<'a>(
        &'a self,
        user: &'a UserId,
        device: Uuid,
    ) -> AuthorityFuture<'a, Option<DeviceInForce>> {
        Box::pin(async move {
            let directory = self.device_directory(user).await?;
            match DeviceInForce::judge(directory.as_ref(), device) {
                Ok(judged) => {
                    tracing::debug!(
                        %user,
                        %device,
                        directory_version = judged.directory_version,
                        "a write's device is in the directory in force"
                    );
                    Ok(Some(judged))
                }
                Err(fault) => {
                    tracing::info!(%user, %device, %fault, "a write's device may not sign it");
                    Ok(None)
                }
            }
        })
    }

    /// `user`'s published device directory as it is in force now, or `None` when the account
    /// has published none (or the stored one does not decode).
    ///
    /// The signer check ([`super::signer`]) verifies a signed manifest's `device_sig` under the
    /// key this directory publishes for the manifest's `created_by_device`. `None` is a refusal:
    /// a manifest whose signer has no published key cannot be verified, and an unverified
    /// manifest is never admitted on the uploader's identity alone.
    fn device_directory<'a>(
        &'a self,
        user: &'a UserId,
    ) -> AuthorityFuture<'a, Option<DeviceDirectory>>;

    /// `user`'s last published directory, in force or left by an account that has ended.
    ///
    /// For the owner's own delete or restore and nothing else ([`Self::device_for_owners_trash`]).
    fn last_directory<'a>(
        &'a self,
        user: &'a UserId,
    ) -> AuthorityFuture<'a, Option<DeviceDirectory>> {
        self.device_directory(user)
    }

    /// [`Self::device_in_force`] for the owner's delete or restore in their own album, which go on
    /// after the account ends (keys C3). The device must still be listed unrevoked.
    fn device_for_owners_trash<'a>(
        &'a self,
        user: &'a UserId,
        device: Uuid,
    ) -> AuthorityFuture<'a, Option<DeviceInForce>> {
        Box::pin(async move {
            let directory = self.last_directory(user).await?;
            Ok(DeviceInForce::judge(directory.as_ref(), device)
                .inspect_err(|fault| {
                    tracing::info!(%user, %device, %fault, "a delete's or a restore's device may not sign it");
                })
                .ok())
        })
    }
}

#[cfg(test)]
mod tests;
