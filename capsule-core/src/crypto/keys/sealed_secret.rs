//! One shape for a private key its owner keeps on the server (SSoT: [Cryptography — Keys § Keys
//! kept on the server]).
//!
//! Some secrets are made by one device and needed by another before the two ever talk: the private
//! half of an upload link's Drop Key, which opens what guests sent. They all travel as a
//! [`SealedSecret`]: a versioned record that says what the secret is, which object it belongs to
//! and what it is sealed under, around ciphertext. The record is readable, the secret is not. The
//! server stores the bytes, reads none of them, and serves them to the owner's own sessions only.
//!
//! # Adding a kind
//!
//! A kind is a [`SealedSecretKind`] over a [`SealPurpose`] of its own, so a secret of one kind
//! never opens as another, nor under another object's id. Everything else (storage, transport, who
//! may read it) is the same for all of them, which is the point: there is one thing to guard.
//!
//! # What it is sealed under
//!
//! [`Recipient`] is part of the record because it will change. Today a secret is sealed under the
//! account master key, which every enrolled device holds. When the root keys leave the devices
//! (ADR-0050, #1710), a new recipient takes its place, and a reader can tell an old record from a
//! new one.
//!
//! [Cryptography — Keys § Keys kept on the server]: https://docs/design/cryptography/keys/#keys-kept-on-the-server

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::master::{MasterKey, SealPurpose};
use crate::cbor;
use crate::crypto::CryptoError;

/// Schema string of a [`SealedSecret`]. A reader refuses any other.
pub const SEALED_SECRET_VERSION: &str = "sealed-secret/v1";

/// The most bytes an encoded [`SealedSecret`] has. A store of them may refuse a longer one.
pub const MAX_SEALED_SECRET_LEN: usize = 1024;

/// What a sealed secret is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SealedSecretKind {
    /// The private half of an upload link's Drop Key. Its object is the link's opaque id.
    DropKey,
}

impl SealedSecretKind {
    /// The master key's purpose for this kind of secret, for the object `id`.
    fn purpose(self, id: Uuid) -> SealPurpose {
        match self {
            Self::DropKey => SealPurpose::DropKey {
                opaque_id: id.into_bytes(),
            },
        }
    }
}

/// What a secret is sealed under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Recipient {
    /// The account master key, under the kind's own subkey.
    AccountMaster,
}

/// A private key sealed for its owner, as the server stores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedSecret {
    /// Always [`SEALED_SECRET_VERSION`].
    version: String,
    /// What the secret is.
    kind: SealedSecretKind,
    /// The object it belongs to.
    id: Uuid,
    /// What it is sealed under.
    sealed_under: Recipient,
    /// The secret, sealed.
    #[serde(with = "serde_bytes")]
    sealed: Vec<u8>,
}

impl SealedSecret {
    /// Seal `secret`, the `kind` of secret that belongs to `id`, under `master`.
    #[must_use]
    pub fn seal(master: &MasterKey, kind: SealedSecretKind, id: Uuid, secret: &[u8]) -> Self {
        Self {
            version: SEALED_SECRET_VERSION.to_owned(),
            kind,
            id,
            sealed_under: Recipient::AccountMaster,
            sealed: master.seal(kind.purpose(id), secret),
        }
    }

    /// Open the `kind` of secret that belongs to `id`. The caller says which one it asked for, so a
    /// server that answers with another of the owner's secrets is refused.
    ///
    /// # Errors
    ///
    /// [`CryptoError::Malformed`] for a record of another version, kind or object, and
    /// [`CryptoError::Auth`] for one `master` did not seal.
    pub fn open(
        &self,
        master: &MasterKey,
        kind: SealedSecretKind,
        id: Uuid,
    ) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        if self.version != SEALED_SECRET_VERSION {
            return Err(CryptoError::Malformed("unknown sealed secret version"));
        }
        if self.kind != kind || self.id != id {
            return Err(CryptoError::Malformed(
                "the sealed secret belongs to something else",
            ));
        }
        match self.sealed_under {
            Recipient::AccountMaster => master.open(kind.purpose(id), &self.sealed),
        }
    }

    /// The record's canonical bytes.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("a record of strings and bytes encodes")
    }

    /// Read a record a server returned. Nothing in it is trusted until [`open`](Self::open).
    ///
    /// # Errors
    ///
    /// [`CryptoError::Malformed`] when the bytes are not a record, or are longer than one can be.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CryptoError> {
        if bytes.len() > MAX_SEALED_SECRET_LEN {
            return Err(CryptoError::Malformed("sealed secret too long"));
        }
        cbor::from_slice(bytes).map_err(|_| CryptoError::Malformed("sealed secret"))
    }
}

#[cfg(test)]
mod tests;
