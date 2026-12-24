//! What a client signs to store a recovery blob, and the form the blobs travel and are served in
//! (SSoT: [Backup — Master-Key Escrow]).
//!
//! The server cannot open an escrow, so all it can judge is who stores one and whether it is the
//! next. Every store therefore names the account, the slot, the hash of what is stored and a
//! generation one above the slot's. The two slots differ in who signs:
//!
//! - The **root** slot holds the wrapped master key with the sealed identity, and the recovery key
//!   both follow from. It is written with the recovery secret at hand, so the new recovery key
//!   always signs, and beside it either the recovery key in force or the identity key.
//! - An **album** slot is written on a push, so a device signs.
//!
//! [Backup — Master-Key Escrow]: https://docs/design/backup-recovery/#master-key-escrow

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cbor::{self, CanonicalError};
use crate::crypto::hash::hash_bytes;
use crate::crypto::keys::{
    Author, DeviceDirectory, HybridSignature, HybridSigningKey, HybridVerifyingKey, Signer,
};
use crate::crypto::recovery_key::RecoveryAnchor;
use crate::crypto::signed_kind::SignedKind;

/// The highest generation that may be the first in an empty slot.
///
/// A slot is empty because nothing was ever stored, or because the server lost what was. After a
/// loss the writer goes on from the generation it last saw instead of starting at 1, so that an
/// older signed escrow a server kept is behind the slot and not the next in line. The bound leaves
/// the owner room above whatever anybody stores first.
pub const MAX_FIRST_GENERATION: u64 = 1 << 32;

/// Whether a write of `next` may follow a slot at `at`, where 0 is an empty slot or one stored
/// before stores were signed.
#[must_use]
pub fn follows(at: u64, next: u64) -> bool {
    if at == 0 {
        (1..=MAX_FIRST_GENERATION).contains(&next)
    } else {
        at.checked_add(1) == Some(next)
    }
}

/// The generation to sign over a slot that shows `at`, when `seen` is the highest one this
/// client knows the slot to have held.
#[must_use]
pub fn next_generation(at: u64, seen: u64) -> u64 {
    if at == 0 {
        seen.saturating_add(1).min(MAX_FIRST_GENERATION)
    } else {
        at.saturating_add(1)
    }
}

/// The wrapped master key and what it opens, stored and replaced together so that no crash leaves
/// one that does not open the other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootBlobs {
    /// The master key wrapped under the recovery secret, as the canonical CBOR of a
    /// [`WrappedSecret`](crate::crypto::pwkdf::WrappedSecret).
    #[serde(with = "serde_bytes")]
    pub wrapped_master: Vec<u8>,
    /// The account's identity sealed under that master key.
    #[serde(with = "serde_bytes")]
    pub sealed_identity: Vec<u8>,
}

/// Which key let a root write replace what was stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootAuthority {
    /// The identity key, which every device holds. The server delays the change.
    Identity,
    /// The recovery key in force, which only the recovery secret derives.
    Recovery,
}

/// The signed statement over one write of the root slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootWrite {
    /// The account.
    pub user_id: Uuid,
    /// One above the generation the slot holds.
    pub generation: u64,
    /// The recovery key derived from the secret the blobs are wrapped under.
    pub recovery: RecoveryAnchor,
    /// Which key signed as `authorization`.
    pub authority: RootAuthority,
    /// The signature of the new recovery key: whoever stored this knew the secret.
    pub confirmation: HybridSignature,
    /// The signature of the key `authority` names.
    pub authorization: HybridSignature,
}

#[derive(Serialize)]
struct RootCore<'a> {
    user_id: Uuid,
    slot: &'static str,
    generation: u64,
    #[serde(with = "serde_bytes")]
    blob_hash: &'a [u8],
    recovery: &'a RecoveryAnchor,
    authority: RootAuthority,
}

/// The root slot as it is sent, stored and served.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootEscrow {
    /// What the statement is over.
    pub blobs: RootBlobs,
    /// The statement. Absent on one stored before escrow writes were signed, which is
    /// generation 0; a store without one is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<RootWrite>,
}

impl RootBlobs {
    /// The hash a statement and a device's memory of the slot name these blobs by.
    #[must_use]
    pub fn digest(&self) -> [u8; 32] {
        *hash_bytes(&cbor::to_canonical_vec(self).expect("root blobs serialize")).as_bytes()
    }
}

fn root_bytes(
    blobs: &RootBlobs,
    user_id: Uuid,
    generation: u64,
    recovery: &RecoveryAnchor,
    authority: RootAuthority,
) -> Vec<u8> {
    cbor::to_canonical_vec(&RootCore {
        user_id,
        slot: "root",
        generation,
        blob_hash: &blobs.digest(),
        recovery,
        authority,
    })
    .expect("a root escrow statement serializes")
}

impl RootEscrow {
    /// Sign `blobs` into the root slot of `user_id` as `generation`. `recovery_key` is the private
    /// half of `recovery`, and `authorizer` the key `authority` names.
    #[must_use]
    pub fn sign(
        blobs: RootBlobs,
        user_id: Uuid,
        generation: u64,
        recovery: RecoveryAnchor,
        recovery_key: &HybridSigningKey,
        authority: RootAuthority,
        authorizer: &HybridSigningKey,
    ) -> Self {
        let bytes = root_bytes(&blobs, user_id, generation, &recovery, authority);
        Self {
            write: Some(RootWrite {
                user_id,
                generation,
                authority,
                confirmation: recovery_key.sign(SignedKind::EscrowWrite, &bytes),
                authorization: authorizer.sign(SignedKind::EscrowWrite, &bytes),
                recovery,
            }),
            blobs,
        }
    }

    /// The generation the slot is at with this in it.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.write.as_ref().map_or(0, |write| write.generation)
    }

    /// Whether this was signed for `user_id`, by the recovery key it names and by `authorizer`.
    #[must_use]
    pub fn verify(&self, user_id: Uuid, authorizer: &HybridVerifyingKey) -> bool {
        self.confirmed(user_id)
            && self.write.as_ref().is_some_and(|write| {
                authorizer.verify(
                    SignedKind::EscrowWrite,
                    &self.signed_bytes(write),
                    &write.authorization,
                )
            })
    }

    /// Whether the recovery key this names signed it for `user_id`.
    ///
    /// A device that recovers has only the secret, so this is what it can check: that the anchor
    /// is the key its secret derives, and that this key signed the blobs.
    #[must_use]
    pub fn confirmed(&self, user_id: Uuid) -> bool {
        self.write.as_ref().is_some_and(|write| {
            write.user_id == user_id
                && write.recovery.key.verify(
                    SignedKind::EscrowWrite,
                    &self.signed_bytes(write),
                    &write.confirmation,
                )
        })
    }

    fn signed_bytes(&self, write: &RootWrite) -> Vec<u8> {
        root_bytes(
            &self.blobs,
            write.user_id,
            write.generation,
            &write.recovery,
            write.authority,
        )
    }

    /// Canonical CBOR.
    ///
    /// # Panics
    ///
    /// Never: every field serializes.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("a root escrow serializes")
    }

    /// Read what [`to_bytes`](Self::to_bytes) wrote.
    ///
    /// # Errors
    ///
    /// [`CanonicalError`] when the bytes are not a root escrow.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CanonicalError> {
        cbor::from_slice(bytes)
    }
}

#[derive(Serialize)]
struct AlbumCore<'a> {
    user_id: Uuid,
    slot: &'static str,
    album_id: Uuid,
    generation: u64,
    #[serde(with = "serde_bytes")]
    blob_hash: &'a [u8],
    device_id: Uuid,
}

fn album_bytes(album_id: Uuid, sealed: &[u8], generation: u64, author: &Author) -> Vec<u8> {
    cbor::to_canonical_vec(&AlbumCore {
        user_id: author.user_id,
        slot: "album",
        album_id,
        generation,
        blob_hash: hash_bytes(sealed).as_bytes(),
        device_id: author.device_id,
    })
    .expect("an album escrow statement serializes")
}

/// One album's sealed keys as they are sent, stored and served.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumEscrow {
    /// The album's key state, sealed under the master key.
    #[serde(with = "serde_bytes")]
    pub sealed: Vec<u8>,
    /// One above the generation the slot held.
    pub generation: u64,
    /// The device that signed.
    pub device_id: Uuid,
    /// Its signature.
    pub signature: HybridSignature,
}

impl AlbumEscrow {
    /// Sign `sealed` into `album_id`'s slot as `generation`.
    ///
    /// # Errors
    ///
    /// [`CryptoError`](crate::crypto::CryptoError) when the device's signer refuses.
    pub fn sign(
        sealed: Vec<u8>,
        album_id: Uuid,
        generation: u64,
        author: &Author,
        signer: &dyn Signer,
    ) -> Result<Self, crate::crypto::CryptoError> {
        let bytes = album_bytes(album_id, &sealed, generation, author);
        Ok(Self {
            signature: signer.sign(SignedKind::EscrowWrite, &bytes)?,
            sealed,
            generation,
            device_id: author.device_id,
        })
    }

    /// Whether a device that `directory` lists, and has not revoked, signed this for `album_id`.
    /// The directory must already be trusted.
    #[must_use]
    pub fn verify(&self, album_id: Uuid, directory: &DeviceDirectory) -> bool {
        let author = Author {
            user_id: directory.core.user_id,
            device_id: self.device_id,
        };
        directory
            .device(&self.device_id)
            .is_some_and(|entry| entry.revoked_at.is_none())
            && directory.verify_authored(
                Some(&author),
                SignedKind::EscrowWrite,
                &album_bytes(album_id, &self.sealed, self.generation, &author),
                Some(&self.signature),
            )
    }

    /// Canonical CBOR.
    ///
    /// # Panics
    ///
    /// Never: every field serializes.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("an album escrow serializes")
    }

    /// Read what [`to_bytes`](Self::to_bytes) wrote. Bytes in another form are an escrow stored
    /// before escrow writes were signed: the sealed keys alone, at generation 0.
    ///
    /// # Errors
    ///
    /// [`CanonicalError`] when the bytes are not a signed album escrow.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CanonicalError> {
        cbor::from_slice(bytes)
    }
}

#[cfg(test)]
mod tests;
