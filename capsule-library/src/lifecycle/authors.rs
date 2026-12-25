//! Other accounts' identity keys and device directories: who may have signed what is read from
//! an album this account does not own.
//!
//! A document names its author, and a document that names its own signer proves nothing. So the
//! caller says which account it expects, and that account's devices are read from here.

use std::fs;
use std::path::PathBuf;

use capsule_core::cbor;
use capsule_core::crypto::account_revocation::{AccountRevocation, RevocationCore};
use capsule_core::crypto::keys::{DeviceDirectory, HybridVerifyingKey, safety_number};
use capsule_core::crypto::recovery_key::{Followed, RecoveryStanding, follow};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{LifecycleError, Result, Workspace, now_rfc3339};
use crate::utils::paths::write_durable;

/// The folder under `.library/` that holds one file per known account.
const AUTHORS_DIR: &str = "authors";

/// What this device holds of another account.
#[derive(Serialize, Deserialize)]
struct KnownAuthor {
    /// The identity key pinned at first contact, or the one a pinned recovery key signed into its
    /// place since.
    identity: HybridVerifyingKey,
    /// The recovery key pinned with it. Another one is pinned only when this one signed the
    /// change, so it is not always the one `directory` names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<HybridVerifyingKey>,
    /// The newest directory seen under it.
    directory: DeviceDirectory,
    /// The identity key the person confirmed by its safety number, if they did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verified: Option<HybridVerifyingKey>,
    /// The certificate that ended the account, once it was seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revoked: Option<AccountRevocation>,
}

/// How sure this device is of another account's identity key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactStanding {
    /// Never seen here.
    Unknown,
    /// Pinned as the server first gave it, or followed from there. Nobody compared it.
    Unverified,
    /// The person compared its safety number.
    Verified,
    /// The owner ended the account. What it signed before stays readable, and nothing new is taken.
    Ended,
    /// The person compared another one, and this one is refused until they compare it.
    Changed,
}

/// Why another account's identity key or device directory was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AuthorRefusal {
    /// The account is known under another identity key, and its recovery key signed no change.
    #[error("its identity key is not the one this device pinned")]
    IdentityChanged,
    /// The account's owner ended it.
    #[error("its owner ended it")]
    Ended,
    /// The person confirmed this account's identity key, and it is another one now. Even a change
    /// its recovery key signed waits until they compare the new safety number.
    #[error("its identity key changed since you compared its safety number")]
    VerifiedKeyChanged,
    /// The directory does not verify under the identity key sent with it.
    #[error("its device directory does not verify under its identity key")]
    Unsigned,
    /// The directory names another account.
    #[error("its device directory names another account")]
    AnotherAccount,
    /// The directory is older than one already seen, or differs from it at the same version.
    #[error("its device directory is version {offered}, and this device has seen version {seen}")]
    RolledBack {
        /// The newest version this device holds.
        seen: u64,
        /// The version refused.
        offered: u64,
    },
}

/// What changed when [`Workspace::trust_author`] took a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthorChange {
    /// This device had never seen the account, and took its keys on trust.
    pub first_contact: bool,
    /// The account's recovery key replaced its identity key. The person is told.
    pub rotated: bool,
    /// What became of the account's recovery key. An [`Unendorsed`](RecoveryStanding::Unendorsed)
    /// one deserves the warning of a first contact: whoever holds the account's identity key could
    /// have named it. The key pinned before stays pinned.
    pub recovery: RecoveryStanding,
}

impl Workspace {
    /// Take `directory` as the devices of the account `user_id`, whose identity key the server
    /// gave as `identity`.
    ///
    /// The first key seen for an account is pinned, on trust. From then on another key is
    /// refused unless the account's pinned recovery key signed it into place, and so is a
    /// directory older than the newest one seen. Both survive a restart. Once the person
    /// [compared](Self::verify_contact) the key, any other is refused until they compare that too.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::UntrustedAuthor`] with the reason; what this device held is unchanged.
    #[tracing::instrument(
        skip(self, identity, directory),
        fields(directory_version = directory.core.directory_version)
    )]
    pub fn trust_author(
        &mut self,
        user_id: Uuid,
        identity: &HybridVerifyingKey,
        directory: &DeviceDirectory,
    ) -> Result<AuthorChange> {
        let known = self.known_author(&user_id)?;
        let followed = judge(&user_id, known.as_ref(), identity, directory).map_err(|reason| {
            tracing::warn!(%reason, "author refused");
            LifecycleError::UntrustedAuthor { user_id, reason }
        })?;
        let change = AuthorChange {
            first_contact: known.is_none(),
            rotated: followed.rotated,
            recovery: followed.recovery,
        };
        if change.recovery == RecoveryStanding::Unendorsed {
            tracing::warn!(
                "the account names another recovery key, which the pinned one did not sign; the pin stays"
            );
        }
        if user_id == self.account.user_id {
            // Its own devices are the workspace's directory, which has its own way in.
            return Ok(change);
        }
        if known
            .as_ref()
            .is_some_and(|known| known.directory == *directory)
        {
            return Ok(change);
        }
        let verified = known.as_ref().and_then(|known| known.verified.clone());
        let named = directory
            .core
            .recovery
            .as_ref()
            .map(|recovery| recovery.anchor.key.clone());
        let recovery = match change.recovery {
            RecoveryStanding::Unendorsed => known.as_ref().and_then(|known| known.recovery.clone()),
            RecoveryStanding::Unchanged | RecoveryStanding::First | RecoveryStanding::Endorsed => {
                named
            }
        };
        let author = KnownAuthor {
            identity: followed.identity,
            recovery,
            directory: directory.clone(),
            verified,
            revoked: None,
        };
        self.write_author(&user_id, &author)?;
        tracing::info!(
            first_contact = change.first_contact,
            rotated = change.rotated,
            devices = directory.core.devices.len(),
            "author's device directory adopted"
        );
        Ok(change)
    }

    /// Take note of `certificate`, which ends the account `user_id`: nothing new is accepted from it
    /// afterwards, across restarts. Answers whether it was news.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] when this device never pinned a key for the account, and
    /// [`LifecycleError::UntrustedAuthor`] when the pinned key did not sign the certificate. It is
    /// then somebody's attempt to cut the account off, or it follows a rotation not seen here.
    #[tracing::instrument(skip(self, certificate))]
    pub fn note_revocation(
        &mut self,
        user_id: Uuid,
        certificate: &AccountRevocation,
    ) -> Result<bool> {
        let mut known = self
            .known_author(&user_id)?
            .ok_or_else(|| LifecycleError::NotFound(format!("contact {user_id}")))?;
        if !certificate.verify(user_id, &known.identity) {
            tracing::warn!("an account revocation the pinned key did not sign; ignored");
            return Err(LifecycleError::UntrustedAuthor {
                user_id,
                reason: AuthorRefusal::IdentityChanged,
            });
        }
        if known.revoked.is_some() {
            return Ok(false);
        }
        known.revoked = Some(certificate.clone());
        self.write_author(&user_id, &known)?;
        tracing::warn!("this account was ended by its owner");
        Ok(true)
    }

    /// The certificate that ends this library's own account. Publishing it cannot be taken back.
    #[must_use]
    pub fn revoke_own_account(&self) -> AccountRevocation {
        RevocationCore {
            user_id: self.account.user_id,
            revoked_at: now_rfc3339(),
        }
        .sign(&self.account.user_ik)
    }

    /// The number that this account and `user_id` compare, were `identity` the other's key.
    #[must_use]
    pub fn safety_number(&self, user_id: Uuid, identity: &HybridVerifyingKey) -> String {
        safety_number(
            (self.account.user_id, &self.account.user_ik.verifying_key()),
            (user_id, identity),
        )
    }

    /// How sure this device is that `identity` is the key of `user_id`.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Cbor`] or [`LifecycleError::Io`] when what it holds does not read.
    pub fn contact_standing(
        &self,
        user_id: &Uuid,
        identity: &HybridVerifyingKey,
    ) -> Result<ContactStanding> {
        Ok(match self.known_author(user_id)? {
            None => ContactStanding::Unknown,
            Some(known) if known.revoked.is_some() => ContactStanding::Ended,
            Some(known) => match known.verified {
                Some(verified) if verified == *identity => ContactStanding::Verified,
                Some(_) => ContactStanding::Changed,
                None => ContactStanding::Unverified,
            },
        })
    }

    /// Pin `identity` as the key of `user_id`, because the person compared its safety number:
    /// `number` is the one the other person reads out. With it goes the recovery key `directory`
    /// names. Both replace whatever was pinned, since no key vouches for a person as well as the
    /// person does.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::SafetyNumberDiffers`] when `number` is another one, and
    /// [`LifecycleError::UntrustedAuthor`] when `directory` is not signed by `identity`, is another
    /// account's or older than one seen under the same key. Nothing changes then.
    #[tracing::instrument(skip(self, identity, directory, number))]
    pub fn verify_contact(
        &mut self,
        user_id: Uuid,
        identity: &HybridVerifyingKey,
        directory: &DeviceDirectory,
        number: &str,
    ) -> Result<()> {
        let digits = |text: &str| -> String { text.split_whitespace().collect() };
        if digits(number) != digits(&self.safety_number(user_id, identity)) {
            tracing::warn!("the safety number compared is another one; nothing is pinned");
            return Err(LifecycleError::SafetyNumberDiffers);
        }
        // Judged as a first contact, but for a rollback under the key already held.
        let known = self.known_author(&user_id)?;
        if known.as_ref().is_some_and(|known| known.revoked.is_some()) {
            return Err(LifecycleError::UntrustedAuthor {
                user_id,
                reason: AuthorRefusal::Ended,
            });
        }
        let known = known
            .filter(|known| known.identity == *identity)
            .map(|known| KnownAuthor {
                recovery: None,
                verified: None,
                ..known
            });
        judge(&user_id, known.as_ref(), identity, directory)
            .map_err(|reason| LifecycleError::UntrustedAuthor { user_id, reason })?;
        self.write_author(
            &user_id,
            &KnownAuthor {
                identity: identity.clone(),
                recovery: directory
                    .core
                    .recovery
                    .as_ref()
                    .map(|recovery| recovery.anchor.key.clone()),
                directory: directory.clone(),
                verified: Some(identity.clone()),
                revoked: None,
            },
        )?;
        tracing::info!("the person confirmed this account's identity key");
        Ok(())
    }

    fn write_author(&self, user_id: &Uuid, author: &KnownAuthor) -> Result<()> {
        let bytes =
            cbor::to_canonical_vec(author).map_err(|e| LifecycleError::Cbor(e.to_string()))?;
        let path = self.author_path(user_id);
        let io = |e: std::io::Error| LifecycleError::Io(e.to_string());
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io)?;
        }
        write_durable(&path, &bytes).map_err(io)
    }

    /// The devices of the account `user_id`: this account's own, or those
    /// [`trust_author`](Self::trust_author) took last.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::UnknownAuthor`] when this device has never seen that account.
    pub fn author_directory(&self, user_id: &Uuid) -> Result<DeviceDirectory> {
        self.known_author(user_id)?
            .map(|known| known.directory)
            .ok_or(LifecycleError::UnknownAuthor(*user_id))
    }

    /// Whether this device holds a certificate that ended `user_id`.
    pub(super) fn author_ended(&self, user_id: &Uuid) -> Result<bool> {
        Ok(self
            .known_author(user_id)?
            .is_some_and(|known| known.revoked.is_some()))
    }

    /// What this device holds of `user_id`, itself included. A file that does not read is an
    /// error and not a first contact, which would pin whatever key came next.
    fn known_author(&self, user_id: &Uuid) -> Result<Option<KnownAuthor>> {
        if *user_id == self.account.user_id {
            return Ok(Some(KnownAuthor {
                identity: self.account.user_ik.verifying_key(),
                recovery: self
                    .directory
                    .core
                    .recovery
                    .as_ref()
                    .map(|recovery| recovery.anchor.key.clone()),
                directory: self.directory.clone(),
                revoked: None,
                // Nobody compares a number with themselves.
                verified: None,
            }));
        }
        match fs::read(self.author_path(user_id)) {
            Ok(bytes) => cbor::from_slice(&bytes)
                .map(Some)
                .map_err(|e| LifecycleError::Cbor(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(LifecycleError::Io(e.to_string())),
        }
    }

    /// Where `user_id`'s identity key and directory are kept.
    fn author_path(&self, user_id: &Uuid) -> PathBuf {
        self.root
            .join(".library")
            .join(AUTHORS_DIR)
            .join(format!("{user_id}.cbor"))
    }
}

/// Follow what is known of `user_id` to `directory`, offered under `identity`.
fn judge(
    user_id: &Uuid,
    known: Option<&KnownAuthor>,
    identity: &HybridVerifyingKey,
    directory: &DeviceDirectory,
) -> std::result::Result<Followed, AuthorRefusal> {
    if known.is_some_and(|known| known.revoked.is_some()) {
        return Err(AuthorRefusal::Ended);
    }
    let pinned = known.map_or(identity, |known| &known.identity);
    let followed = follow(
        pinned,
        known.and_then(|known| known.recovery.as_ref()),
        directory,
    );
    let followed = match followed {
        Some(followed) if followed.identity == *identity => followed,
        None if pinned == identity => return Err(AuthorRefusal::Unsigned),
        Some(_) | None => {
            let compared = known.is_some_and(|known| known.verified.is_some());
            return Err(if compared {
                AuthorRefusal::VerifiedKeyChanged
            } else {
                AuthorRefusal::IdentityChanged
            });
        }
    };
    if known
        .and_then(|known| known.verified.as_ref())
        .is_some_and(|verified| *verified != followed.identity)
    {
        return Err(AuthorRefusal::VerifiedKeyChanged);
    }
    if directory.core.user_id != *user_id {
        return Err(AuthorRefusal::AnotherAccount);
    }
    let Some(known) = known else {
        return Ok(followed);
    };
    let seen = &known.directory;
    let offered = directory.core.directory_version;
    let version = seen.core.directory_version;
    // A signature is not deterministic, so the same version is the same signed core.
    if offered < version || (offered == version && directory.core != seen.core) {
        return Err(AuthorRefusal::RolledBack {
            seen: version,
            offered,
        });
    }
    Ok(followed)
}

#[cfg(test)]
mod tests;
