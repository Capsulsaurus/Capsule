//! Publishing more than one attestation key: the history an operator supplies at boot, and the
//! command that writes it.
//!
//! The server keeps no key history of its own. An operator rotates by running
//! `capsule-server rotate-attestation-key` while they still hold the old seed. It prints a new
//! history, in which the old key signs the new one in, as the same JSON document
//! `/.well-known/capsule/attestation-keys` serves. They store it, point
//! `ATTESTATION_KEY_HISTORY` at it and start `serve` with the new seed. The history holds public
//! keys only, so the old seed can be destroyed.
//!
//! A history that the server's own key does not end, or in which a signature is wrong, stops the
//! boot: serving it would tell every client that this server's receipts are not to be trusted.

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::cbor;
use capsule_core::crypto::attestation_keys::{
    AttestationKeyEntry, AttestationKeyHistory, attestation_key_id, sign_succession,
};
use capsule_core::crypto::keys::{HybridSigningKey, HybridVerifyingKey};
use jiff::Timestamp;

use super::PublishedKey;
use crate::routes::well_known::{AttestationKeysResponse, PublishedKeyResponse};

/// The algorithm identifier the hybrid attestation signature is published under.
const ALGORITHM: &str = "hybrid-ed25519-mldsa65";

/// Why a key history cannot be published.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HistoryError {
    /// The file could not be read.
    #[error("it could not be read: {0}")]
    Unreadable(String),
    /// The file is not the document this server serves, or a key in it does not decode.
    #[error("it is not an attestation-key history: {0}")]
    Malformed(String),
    /// The history names another server.
    #[error("it is the history of {found}, and this server is {expected}")]
    OtherServer {
        /// The origin the document names.
        found: String,
        /// This server's.
        expected: String,
    },
    /// The last key is not the one this server signs with.
    #[error("it does not end in the key ATTESTATION_KEY_SEED makes")]
    NotTheActiveKey,
    /// The next key is one the server has signed with before.
    #[error("the key ATTESTATION_KEY_NEXT_SEED makes is already in it")]
    AlreadyPublished,
    /// A key's succession is there and does not verify under the key before it.
    #[error("the succession of key {position} does not verify under the key before it")]
    BrokenSuccession {
        /// Its place in the document, from 1.
        position: usize,
    },
}

/// A history this server may publish: it ends in the key that signs, and every succession in it
/// verifies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyHistory(Vec<PublishedKey>);

impl KeyHistory {
    /// Check `keys`, oldest first, as `server_id`'s history. `active` is the key the server signs
    /// with, when the host holds it.
    ///
    /// A later key with no succession at all is published with a warning, because a server that
    /// lost its key has no other way on. Clients do not pin it until their users do.
    ///
    /// # Errors
    ///
    /// [`HistoryError::NotTheActiveKey`] and [`HistoryError::BrokenSuccession`].
    pub fn checked(
        server_id: &str,
        keys: Vec<PublishedKey>,
        active: Option<&HybridVerifyingKey>,
    ) -> Result<Self, HistoryError> {
        if keys.is_empty() || active.is_some_and(|key| keys.last().map(|k| &k.public) != Some(key))
        {
            return Err(HistoryError::NotTheActiveKey);
        }
        let history = AttestationKeyHistory {
            server_id: server_id.to_owned(),
            keys: keys
                .iter()
                .map(|key| AttestationKeyEntry {
                    key: key.public.clone(),
                    active_from: key.active_from.to_string(),
                    succession: key.succession.clone(),
                })
                .collect(),
        };
        for (index, key) in keys.iter().enumerate() {
            if key.succession.is_some() && !history.follows(index) {
                return Err(HistoryError::BrokenSuccession {
                    position: index + 1,
                });
            }
            if index > 0 && key.succession.is_none() {
                tracing::warn!(
                    key_id = %key.key_id,
                    "this attestation key was signed in by no other; clients that pinned an \
                     earlier one will not trust it until their users pin it"
                );
            }
        }
        Ok(Self(keys))
    }

    /// Read and check the document at `path`.
    ///
    /// # Errors
    ///
    /// Any [`HistoryError`].
    pub fn read(
        path: &Path,
        server_id: &str,
        active: Option<&HybridVerifyingKey>,
    ) -> Result<Self, HistoryError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| HistoryError::Unreadable(error.to_string()))?;
        let document: AttestationKeysResponse = serde_json::from_str(&text)
            .map_err(|error| HistoryError::Malformed(error.to_string()))?;
        if document.server_id != server_id {
            return Err(HistoryError::OtherServer {
                found: document.server_id,
                expected: server_id.to_owned(),
            });
        }
        let keys = document
            .keys
            .iter()
            .map(from_wire)
            .collect::<Result<Vec<_>, _>>()?;
        Self::checked(server_id, keys, active)
    }

    /// This history with `next` signed in after its last key by `signing`, which must be that
    /// key.
    ///
    /// # Errors
    ///
    /// [`HistoryError::NotTheActiveKey`] when `signing` is not the last key, and
    /// [`HistoryError::AlreadyPublished`] when `next` is already in the history.
    pub fn succeeded_by(
        self,
        server_id: &str,
        signing: &HybridSigningKey,
        next: &HybridVerifyingKey,
        from: Timestamp,
    ) -> Result<Self, HistoryError> {
        let mut keys = self.0;
        if keys.iter().any(|key| key.public == *next) {
            return Err(HistoryError::AlreadyPublished);
        }
        let last = keys.last_mut().ok_or(HistoryError::NotTheActiveKey)?;
        if last.public != signing.verifying_key() {
            return Err(HistoryError::NotTheActiveKey);
        }
        last.active_to = Some(from);
        let succession = sign_succession(signing, server_id, next, &from.to_string())
            .expect("a software key signs");
        keys.push(PublishedKey {
            key_id: attestation_key_id(next),
            public: next.clone(),
            active_from: from,
            active_to: None,
            succession: Some(succession),
        });
        Self::checked(server_id, keys, Some(next))
    }

    /// The keys, oldest first.
    pub fn into_keys(self) -> Vec<PublishedKey> {
        self.0
    }
}

/// The published document over `keys`.
pub fn document(server_id: &str, keys: &[PublishedKey]) -> AttestationKeysResponse {
    AttestationKeysResponse {
        server_id: server_id.to_owned(),
        keys: keys
            .iter()
            .map(|key| PublishedKeyResponse {
                key_id: key.key_id.to_hex(),
                public: BASE64.encode(key.public.to_bytes()),
                algorithm: ALGORITHM.to_owned(),
                active_from: key.active_from.to_string(),
                active_to: key.active_to.map(|at| at.to_string()),
                succession: key.succession.as_ref().map(|signature| {
                    BASE64
                        .encode(cbor::to_canonical_vec(signature).expect("a signature serializes"))
                }),
            })
            .collect(),
    }
}

fn from_wire(key: &PublishedKeyResponse) -> Result<PublishedKey, HistoryError> {
    let malformed =
        |what: &str, detail: String| HistoryError::Malformed(format!("{what}: {detail}"));
    let bytes = BASE64
        .decode(&key.public)
        .map_err(|error| malformed("public", error.to_string()))?;
    let public = HybridVerifyingKey::from_bytes(&bytes)
        .map_err(|error| malformed("public", error.to_string()))?;
    let at = |text: &str| {
        text.parse::<Timestamp>()
            .map_err(|error| malformed("active_from or active_to", error.to_string()))
    };
    let succession = key
        .succession
        .as_deref()
        .map(|text| {
            let bytes = BASE64
                .decode(text)
                .map_err(|error| malformed("succession", error.to_string()))?;
            cbor::from_slice(&bytes).map_err(|error| malformed("succession", error.to_string()))
        })
        .transpose()?;
    Ok(PublishedKey {
        key_id: attestation_key_id(&public),
        public,
        active_from: at(&key.active_from)?,
        active_to: key.active_to.as_deref().map(at).transpose()?,
        succession,
    })
}

#[cfg(test)]
mod tests;
