//! What the two devices of an upload hand-off sign for the server (SSoT: [Hand-off Registration]).
//!
//! A server cannot tell which device of an account sent a request. So the device that sealed a
//! bundle registers it over its own signature, and the device that carries it signs its start.
//! The server checks both under the account's published directory, as it checks a manifest's
//! signer. A registration is coordination and no access control: without one, any device of the
//! account may still upload the same bytes.
//!
//! [Hand-off Registration]: https://docs/design/peering-delegation/#hand-off-registration

use std::collections::BTreeSet;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cbor::{self, CanonicalError};
use crate::crypto::CryptoError;
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{DeviceDirectory, HybridSignature, Signer};
use crate::crypto::signed_kind::SignedKind;

/// The most members one hand-off has.
pub const MAX_MEMBERS: usize = 256;

/// The longest either window lasts, in seconds: 30 days.
pub const MAX_WINDOW_SECS: u64 = 30 * 24 * 60 * 60;

/// The most bytes a signed statement takes: the members' hashes and one hybrid signature.
pub const MAX_STATEMENT_BYTES: usize = 16 * 1024;

/// Something a party to a hand-off signs.
pub trait Statement: Serialize + DeserializeOwned {
    /// What the signature is over.
    const KIND: SignedKind;

    /// The device that must have signed it.
    fn signer(&self) -> Uuid;

    /// The bytes the signature is over.
    fn signed_bytes(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("a hand-off statement serializes")
    }

    /// Whether its values are ones a server keeps.
    fn is_well_formed(&self) -> bool {
        true
    }
}

/// The origin's: this bundle goes to that courier, for this long.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    /// The hand-off, as the bundle's own header names it.
    pub hand_off_id: Uuid,
    /// The asset the bundle uploads.
    pub asset_id: Uuid,
    /// The device that sealed the bundle, and signs this.
    pub origin_device: Uuid,
    /// The device it is sealed for.
    pub courier_device: Uuid,
    /// The content address of the bundle's file.
    pub address: Hash32,
    /// The content address of every member, each once.
    pub members: Vec<Hash32>,
    /// How long the courier has to start, in seconds from the server's receipt of this.
    pub start_within_secs: u64,
    /// How long it may go without progress once it has started, in seconds.
    pub liveness_secs: u64,
}

/// The courier's: I hold the bundle of that address, and start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    /// The hand-off.
    pub hand_off_id: Uuid,
    /// The device that signs this.
    pub courier_device: Uuid,
    /// The address it computed over the file it holds.
    pub address: Hash32,
}

/// The origin's: I take the upload back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Withdrawal {
    /// The hand-off.
    pub hand_off_id: Uuid,
    /// The device that signs this.
    pub origin_device: Uuid,
}

impl Statement for Registration {
    const KIND: SignedKind = SignedKind::HandOffRegistration;

    fn signer(&self) -> Uuid {
        self.origin_device
    }

    fn is_well_formed(&self) -> bool {
        let windows = [self.start_within_secs, self.liveness_secs];
        self.origin_device != self.courier_device
            && (1..=MAX_MEMBERS).contains(&self.members.len())
            && self.members.iter().collect::<BTreeSet<_>>().len() == self.members.len()
            && windows.iter().all(|w| (1..=MAX_WINDOW_SECS).contains(w))
    }
}

impl Statement for Start {
    const KIND: SignedKind = SignedKind::HandOffStart;

    fn signer(&self) -> Uuid {
        self.courier_device
    }
}

impl Statement for Withdrawal {
    const KIND: SignedKind = SignedKind::HandOffWithdrawal;

    fn signer(&self) -> Uuid {
        self.origin_device
    }
}

/// A statement and its signer's hybrid signature over its canonical bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signed<T> {
    /// What is said.
    pub statement: T,
    /// By [`Statement::signer`].
    pub signature: HybridSignature,
}

/// Why a statement was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StatementError {
    /// The bytes are not the canonical encoding of such a statement, or a value is out of range.
    #[error("not a well-formed hand-off statement")]
    Malformed,
    /// The signer is not a live device of the directory.
    #[error("the signing device is not a live device of the account")]
    SignerNotLive,
    /// The signature is not the signer's over this statement.
    #[error("the statement is not signed by the device it names")]
    BadSignature,
}

impl From<CanonicalError> for StatementError {
    fn from(_: CanonicalError) -> Self {
        Self::Malformed
    }
}

/// Whether `device` is listed in `directory` and not revoked.
#[must_use]
pub fn is_live(directory: &DeviceDirectory, device: &Uuid) -> bool {
    directory
        .device(device)
        .is_some_and(|entry| entry.revoked_at.is_none())
}

impl<T: Statement> Signed<T> {
    /// Sign `statement` with the key of the device it names.
    ///
    /// # Errors
    ///
    /// [`CryptoError`] when the signer fails.
    pub fn new(statement: T, signer: &dyn Signer) -> Result<Self, CryptoError> {
        let signature = signer.sign(T::KIND, &statement.signed_bytes())?;
        Ok(Self {
            statement,
            signature,
        })
    }

    /// The canonical bytes that are sent and kept.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("a signed hand-off statement serializes")
    }

    /// Read a statement back. Nothing is verified.
    ///
    /// # Errors
    ///
    /// [`StatementError::Malformed`].
    pub fn decode(bytes: &[u8]) -> Result<Self, StatementError> {
        if bytes.len() > MAX_STATEMENT_BYTES {
            return Err(StatementError::Malformed);
        }
        let signed: Self = cbor::from_slice(bytes)?;
        if signed.encode() != bytes || !signed.statement.is_well_formed() {
            return Err(StatementError::Malformed);
        }
        Ok(signed)
    }

    /// Check that the device the statement names signed it, and is live in `directory`.
    ///
    /// # Errors
    ///
    /// [`StatementError::SignerNotLive`] or [`StatementError::BadSignature`].
    pub fn verify(&self, directory: &DeviceDirectory) -> Result<(), StatementError> {
        let signer = self.statement.signer();
        let entry = directory
            .device(&signer)
            .filter(|_| is_live(directory, &signer))
            .ok_or(StatementError::SignerNotLive)?;
        let key = &entry.dsk_public;
        let verified = self.signature.classical_algorithm() == key.classical_algorithm()
            && key.verify(T::KIND, &self.statement.signed_bytes(), &self.signature);
        verified.then_some(()).ok_or(StatementError::BadSignature)
    }
}

#[cfg(test)]
mod tests;
