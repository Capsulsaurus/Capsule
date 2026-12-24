//! Moving an account that holds nothing to the id of a library that began offline (#1720; SSoT:
//! [Authentication — Adopting a Library's Id]).
//!
//! A library signs every asset under the account id it minted when it was created. The server
//! mints another id at registration, and it admits nothing signed under any but its own. Changing
//! the server's id is what lets such a library upload without signing its history again.
//!
//! The move is one transaction, for an account that holds nothing, once. An id this server has
//! ever used is never taken, so nobody can inherit what an earlier account of that id was granted.
//!
//! [Authentication — Adopting a Library's Id]: https://docs/design/authentication/#adopting-a-librarys-id

pub mod conformance;
mod postgres;

use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use jiff::Timestamp;

pub use self::postgres::PostgresAccountIds;
use super::totp::{EnrollmentState, TotpStore};
use crate::directory::DeviceDirectoryStore;
use crate::escrow::EscrowStore;
use crate::store::{AuthStateStore, StoreError, StoreFuture, UserId};

/// One request to move an account to another id. The route has verified the key's proof.
#[derive(Debug, Clone)]
pub struct Adoption {
    /// The id the account has.
    pub from: UserId,
    /// The id it asks for.
    pub to: UserId,
    /// The key that signed the request.
    pub identity_key: Vec<u8>,
    /// When it was asked.
    pub at: Timestamp,
}

/// What asking for another id did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptOutcome {
    /// The account has the id it asked for, and every session of it is closed.
    Adopted,
    /// The account holds something, or was moved before.
    NotEmpty,
    /// The id is, or was, another account's.
    IdUsed,
    /// The account registered another identity key.
    AnotherKey,
    /// No such account.
    NoSuchAccount,
}

/// Where an account's id is changed.
pub trait AccountIds: fmt::Debug + Send + Sync {
    /// Move `adoption.from` to `adoption.to`: every check, the rename of everything the account
    /// keeps, and the closing of its sessions, as one operation. Any outcome but
    /// [`AdoptOutcome::Adopted`] changes nothing.
    fn adopt<'a>(&'a self, adoption: &'a Adoption) -> StoreFuture<'a, AdoptOutcome>;
}

/// An account directory held in memory, as far as [`InMemoryAccountIds`] needs one.
pub trait RenameAccount: fmt::Debug + Send + Sync {
    /// Give account `from` the id `to`, unless it registered a key other than `identity_key` or
    /// `to` is taken.
    fn rename(&self, from: &UserId, to: &UserId, identity_key: &[u8]) -> AdoptOutcome;
}

/// The stores [`InMemoryAccountIds`] reads and changes.
#[derive(Debug, Clone)]
pub struct InMemoryAccountStores {
    /// The accounts themselves.
    pub accounts: Arc<dyn RenameAccount>,
    /// Their sessions.
    pub sessions: Arc<dyn AuthStateStore>,
    /// Their second factors.
    pub totp: Arc<dyn TotpStore>,
    /// Their device directories.
    pub directories: Arc<dyn DeviceDirectoryStore>,
    /// Their escrows.
    pub escrows: Arc<dyn EscrowStore>,
}

/// The adapter of the memory profile.
///
/// An account with no directory has uploaded nothing, because an upload is refused from a device
/// no directory lists, so the directory and the escrows are the whole question here.
#[derive(Debug)]
pub struct InMemoryAccountIds {
    stores: InMemoryAccountStores,
    used: Mutex<BTreeSet<UserId>>,
    moved: Mutex<BTreeSet<UserId>>,
}

impl InMemoryAccountIds {
    /// An adapter over `stores`.
    pub fn new(stores: InMemoryAccountStores) -> Self {
        Self {
            stores,
            used: Mutex::default(),
            moved: Mutex::default(),
        }
    }

    async fn holds_something(&self, user: &UserId) -> Result<bool, StoreError> {
        let escrows = &self.stores.escrows;
        Ok(self.stores.directories.fetch(user).await?.is_some()
            || escrows
                .fetch_root(user, jiff::Timestamp::MIN)
                .await?
                .is_some()
            || !escrows.list_album_keys(user).await?.is_empty())
    }

    async fn move_totp(&self, from: &UserId, to: &UserId) -> Result<(), super::DirectoryError> {
        let totp = &self.stores.totp;
        if let Some(mut held) = totp.read(from).await? {
            let active = held.state == EnrollmentState::Active;
            let (step, at) = (held.last_step.unwrap_or(0), held.activated_at);
            held.user_id = to.clone();
            totp.disable(from).await?;
            totp.begin(held).await?;
            if active && let Some(at) = at {
                totp.activate(to, step, at).await?;
            }
        }
        Ok(())
    }
}

impl AccountIds for InMemoryAccountIds {
    fn adopt<'a>(&'a self, adoption: &'a Adoption) -> StoreFuture<'a, AdoptOutcome> {
        Box::pin(async move {
            let Adoption { from, to, .. } = adoption;
            let held = |set: &Mutex<BTreeSet<UserId>>, id: &UserId| {
                set.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .contains(id)
            };
            if held(&self.moved, from) || self.holds_something(from).await? {
                return Ok(AdoptOutcome::NotEmpty);
            }
            if held(&self.used, to) || self.holds_something(to).await? {
                return Ok(AdoptOutcome::IdUsed);
            }
            let outcome = self
                .stores
                .accounts
                .rename(from, to, &adoption.identity_key);
            if outcome != AdoptOutcome::Adopted {
                return Ok(outcome);
            }
            let note = |set: &Mutex<BTreeSet<UserId>>, id: &UserId| {
                set.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(id.clone());
            };
            note(&self.used, from);
            note(&self.moved, to);
            if let Err(error) = self.move_totp(from, to).await {
                tracing::error!(%error, %from, %to, "a second factor did not follow its account");
            }
            self.stores.sessions.close_all_for_user(from).await?;
            tracing::info!(%from, %to, "an account took the id of its library");
            Ok(AdoptOutcome::Adopted)
        })
    }
}

#[cfg(test)]
mod tests;
