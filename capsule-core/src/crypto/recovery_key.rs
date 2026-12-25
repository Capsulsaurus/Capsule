//! The recovery key: a signing key derived from the recovery secret, which no device stores
//! (SSoT: [Cryptography — Keys § Identity Rotation]).
//!
//! A thief who copies a device holds the account's identity key, and can sign as the account. The
//! recovery key is what the thief lacks. It signs every change of the identity key, and every
//! change of the recovery key that is to take effect at once. Its public half travels as a
//! [`RecoveryAnchor`], with the salt and cost that derive the private one again.
//!
//! The signed device directory carries the anchor and the [`KeyChange`]s that led to it, so a
//! reader that pinned an earlier directory can [`follow`] the account to its present keys.
//!
//! [Cryptography — Keys § Identity Rotation]: https://docs/design/cryptography/keys/#identity-rotation

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::cbor;
use crate::crypto::keys::{DeviceDirectory, HybridSignature, HybridSigningKey, HybridVerifyingKey};
use crate::crypto::label::Label;
use crate::crypto::primitives::Argon2Params;
use crate::crypto::signed_kind::SignedKind;
use crate::crypto::{CryptoError, kdf, pwkdf, rng};

/// A recovery key as the server and other accounts hold it: the public half, and what derives the
/// private one from the secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryAnchor {
    /// The recovery key's public half.
    pub key: HybridVerifyingKey,
    /// The Argon2id salt. Not the escrow's, so the two never share an output.
    #[serde(with = "serde_bytes")]
    pub salt: [u8; 32],
    /// Argon2id memory cost, in KiB.
    pub mem_kib: u32,
    /// Argon2id iteration cost.
    pub t_cost: u32,
    /// Argon2id parallelism.
    pub p_cost: u32,
}

fn derive(
    secret: &[u8],
    salt: &[u8; 32],
    params: Argon2Params,
    user_id: Uuid,
) -> Result<HybridSigningKey, CryptoError> {
    let stretched = pwkdf::derive_wrap_key(secret, salt, params)?;
    let seed = Zeroizing::new(kdf::hkdf_sha512(
        stretched.as_slice(),
        user_id.as_bytes(),
        Label::RecoveryAnchor,
        64,
    ));
    let seed: Zeroizing<[u8; 64]> = Zeroizing::new(
        seed.as_slice()
            .try_into()
            .expect("the derivation is 64 bytes long"),
    );
    Ok(HybridSigningKey::from_seed64(&seed))
}

impl RecoveryAnchor {
    /// Derive the recovery key of account `user_id` from `secret` under a fresh salt.
    ///
    /// # Errors
    ///
    /// [`CryptoError::PasswordCost`] when `params` is outside the accepted bounds.
    pub fn mint(
        secret: &[u8],
        params: Argon2Params,
        user_id: Uuid,
    ) -> Result<(HybridSigningKey, Self), CryptoError> {
        let salt = rng::random_array::<32>();
        let key = derive(secret, &salt, params, user_id)?;
        let anchor = Self {
            key: key.verifying_key(),
            salt,
            mem_kib: params.mem_kib,
            t_cost: params.t_cost,
            p_cost: params.p_cost,
        };
        Ok((key, anchor))
    }

    /// The private half, from the secret this anchor was made from.
    ///
    /// # Errors
    ///
    /// [`CryptoError::Auth`] when `secret` derives another key, and [`CryptoError::PasswordCost`]
    /// when the anchor names a cost outside the accepted bounds, before anything is derived.
    pub fn open(&self, secret: &[u8], user_id: Uuid) -> Result<HybridSigningKey, CryptoError> {
        let params = Argon2Params {
            mem_kib: self.mem_kib,
            t_cost: self.t_cost,
            p_cost: self.p_cost,
        };
        let key = derive(secret, &self.salt, params, user_id)?;
        if key.verifying_key() == self.key {
            Ok(key)
        } else {
            Err(CryptoError::Auth("the secret derives another recovery key"))
        }
    }
}

/// Which of an account's two root keys a [`KeyChange`] replaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangedKey {
    /// The user identity key.
    Identity,
    /// The recovery key.
    Recovery,
}

impl ChangedKey {
    const fn kind(self) -> SignedKind {
        match self {
            Self::Identity => SignedKind::IdentityRotation,
            Self::Recovery => SignedKind::RecoveryKeyChange,
        }
    }
}

#[derive(Serialize)]
struct KeyChangeCore<'a> {
    user_id: Uuid,
    from: &'a HybridVerifyingKey,
    to: &'a HybridVerifyingKey,
    directory_version: u64,
}

/// One replacement of an identity or recovery key, signed by the recovery key in force before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyChange {
    /// Which key.
    pub changed: ChangedKey,
    /// The key replaced.
    pub from: HybridVerifyingKey,
    /// Its successor.
    pub to: HybridVerifyingKey,
    /// The directory version that first carries the change.
    pub directory_version: u64,
    /// The signature of the recovery key in force before the change.
    pub signature: HybridSignature,
}

impl KeyChange {
    fn signed_bytes(&self, user_id: Uuid) -> Vec<u8> {
        signed_bytes(user_id, &self.from, &self.to, self.directory_version)
    }

    /// Sign the replacement of `from` by `to`, for account `user_id`.
    #[must_use]
    pub fn sign(
        recovery: &HybridSigningKey,
        user_id: Uuid,
        changed: ChangedKey,
        from: HybridVerifyingKey,
        to: HybridVerifyingKey,
        directory_version: u64,
    ) -> Self {
        let bytes = signed_bytes(user_id, &from, &to, directory_version);
        let signature = match changed {
            ChangedKey::Identity => recovery.sign(SignedKind::IdentityRotation, &bytes),
            ChangedKey::Recovery => recovery.sign(SignedKind::RecoveryKeyChange, &bytes),
        };
        Self {
            changed,
            from,
            to,
            directory_version,
            signature,
        }
    }

    /// Whether `recovery` signed this change for account `user_id`.
    #[must_use]
    pub fn verify(&self, recovery: &HybridVerifyingKey, user_id: Uuid) -> bool {
        recovery.verify(
            self.changed.kind(),
            &self.signed_bytes(user_id),
            &self.signature,
        )
    }
}

fn signed_bytes(
    user_id: Uuid,
    from: &HybridVerifyingKey,
    to: &HybridVerifyingKey,
    directory_version: u64,
) -> Vec<u8> {
    cbor::to_canonical_vec(&KeyChangeCore {
        user_id,
        from,
        to,
        directory_version,
    })
    .expect("a key change serializes")
}

/// What a device directory says of the account's recovery key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryRecovery {
    /// The recovery key.
    pub anchor: RecoveryAnchor,
    /// Every signed change of an identity or recovery key so far, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<KeyChange>,
}

/// How a directory's recovery key relates to the one a reader held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryStanding {
    /// The same one, or none on either side.
    Unchanged,
    /// The reader held none, and takes this one on the identity key's word.
    First,
    /// Another one, and the one the reader held signed the change.
    Endorsed,
    /// Another one or none, and the one the reader held signed nothing. Whoever holds the
    /// identity key could have done it.
    Unendorsed,
}

/// Where [`follow`] arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Followed {
    /// The identity key the directory verifies under.
    pub identity: HybridVerifyingKey,
    /// Whether that is another key than the reader held.
    pub rotated: bool,
    /// What became of the recovery key.
    pub recovery: RecoveryStanding,
}

/// Follow an account from the keys a reader holds to those `next` is signed under and carries.
///
/// `None` when `next` verifies neither under `identity` nor under a key that `recovery` signed
/// into its place. A directory of another account, or one whose changes claim a version it has
/// not reached, is not followed either.
#[must_use]
pub fn follow(
    identity: &HybridVerifyingKey,
    recovery: Option<&HybridVerifyingKey>,
    next: &DeviceDirectory,
) -> Option<Followed> {
    let carried = next.core.recovery.as_ref();
    let mut at_identity = identity;
    let mut at_recovery = recovery;
    let mut endorsed = false;
    for change in carried.map_or(&[][..], |carried| &carried.changes) {
        let Some(signer) = at_recovery else { break };
        let applies = match change.changed {
            ChangedKey::Identity => change.from == *at_identity,
            ChangedKey::Recovery => change.from == *signer,
        };
        if !applies || change.directory_version > next.core.directory_version {
            continue;
        }
        if !change.verify(signer, next.core.user_id) {
            tracing::warn!(user_id = %next.core.user_id, changed = ?change.changed, "a key change is not signed by the recovery key it follows");
            continue;
        }
        match change.changed {
            ChangedKey::Identity => at_identity = &change.to,
            ChangedKey::Recovery => {
                at_recovery = Some(&change.to);
                endorsed = true;
            }
        }
    }
    if !next.verify(at_identity) {
        return None;
    }
    let standing = match (recovery, carried.map(|carried| &carried.anchor.key)) {
        (None, None) => RecoveryStanding::Unchanged,
        (None, Some(_)) => RecoveryStanding::First,
        (Some(held), Some(now)) if held == now => RecoveryStanding::Unchanged,
        (Some(_), now) if endorsed && now == at_recovery => RecoveryStanding::Endorsed,
        (Some(_), _) => RecoveryStanding::Unendorsed,
    };
    Some(Followed {
        identity: at_identity.clone(),
        rotated: at_identity != identity,
        recovery: standing,
    })
}

#[cfg(test)]
mod tests;
