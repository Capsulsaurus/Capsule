//! The account's keys on their way to a new device (SSoT: [Device Enrollment § The Key Transfer]).
//!
//! A encapsulates to B's device encryption key, which is hybrid and which the safety code covers,
//! so the relay cannot put its own key in its place. The secret wraps the master key and the sealed
//! identity under a key derived with everything the two devices compared as context: bytes sealed
//! in one ceremony open in no other.
//!
//! B trusts what it opens because the identity key inside is the one the safety code covered, and
//! only the account's own master key opens it. The seal itself says nothing about who made it.
//!
//! [Device Enrollment § The Key Transfer]: https://docs/design/device-enrollment/#the-key-transfer

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::{EnrolleeKeys, InitiatorKeys};
use crate::cbor;
use crate::crypto::encryption::{open_key_envelope, seal_key_envelope};
use crate::crypto::hash::hash_bytes;
use crate::crypto::keys::{
    Account, AccountKeys, DEK_P256_PUBLIC_LEN, DEK_PUBLIC_LEN, DekPublic, DeviceDek, MasterKey,
};
use crate::crypto::label::Label;
use crate::crypto::primitives::CRYPTO_SUITE_ID;
use crate::crypto::{CryptoError, kdf};

/// How the shared secret was agreed. It follows from the recipient's key and is named beside the
/// ciphertext, so that another can be added and an old build refuses it by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferKem {
    /// X25519 with ML-KEM-768, to a software device key.
    #[serde(rename = "x-wing")]
    XWing,
    /// P-256 with ML-KEM-768, to a device key a secure element holds.
    #[serde(rename = "mlkem768-p256")]
    Mlkem768P256,
}

impl TransferKem {
    /// The one that `key` calls for.
    fn of(key: &DekPublic) -> Result<Self, CryptoError> {
        match key.as_bytes().len() {
            DEK_PUBLIC_LEN => Ok(Self::XWing),
            DEK_P256_PUBLIC_LEN => Ok(Self::Mlkem768P256),
            _ => Err(CryptoError::Key(
                "published DEK length matches no known composition",
            )),
        }
    }
}

/// The account's keys, sealed to one new device in one ceremony.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedKeys {
    /// The crypto suite of the derivation and the seal.
    suite: u16,
    /// How the shared secret was agreed.
    kem: TransferKem,
    /// The KEM ciphertext.
    #[serde(with = "serde_bytes")]
    kem_ct: Vec<u8>,
    /// The sealed `KeyBundle`, as a key envelope.
    #[serde(with = "serde_bytes")]
    sealed: Vec<u8>,
}

/// What the key that seals the bundle is derived from besides the shared secret, hashed as
/// canonical CBOR.
#[derive(Serialize)]
struct TransferContext<'a> {
    suite: u16,
    kem: TransferKem,
    /// Whose keys these are to the recipient. A new device of the account is the one purpose.
    purpose: &'static str,
    #[serde(with = "serde_bytes")]
    kem_ct: &'a [u8],
    /// Both sides as the safety code covers them: ids, keys and nonces.
    initiator: &'a InitiatorKeys,
    enrollee: &'a EnrolleeKeys,
}

/// The purpose of a transfer to another device of the same account.
const OWN_DEVICE: &str = "own-device";

/// What is sealed.
#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
struct KeyBundle {
    #[serde(with = "serde_bytes")]
    master_key: Vec<u8>,
    /// The identity key and what is kept with it, sealed under the master key.
    #[serde(with = "serde_bytes")]
    sealed_identity: Vec<u8>,
}

/// The key that seals a bundle.
fn transfer_key(
    shared: &[u8; 32],
    kem: TransferKem,
    kem_ct: &[u8],
    initiator: &InitiatorKeys,
    enrollee: &EnrolleeKeys,
) -> Zeroizing<[u8; 32]> {
    let context = cbor::to_canonical_vec(&TransferContext {
        suite: CRYPTO_SUITE_ID,
        kem,
        purpose: OWN_DEVICE,
        kem_ct,
        initiator,
        enrollee,
    })
    .expect("a record of keys and bytes encodes");
    Zeroizing::new(kdf::derive_key32(
        shared,
        hash_bytes(&context).as_bytes(),
        Label::EnrollmentKeyTransfer,
    ))
}

impl SealedKeys {
    /// Seal `keys` for the device that advertised `enrollee`, in the ceremony where this one
    /// advertised `initiator`. Only after the user confirmed the safety code over the two.
    ///
    /// # Errors
    ///
    /// [`CryptoError::Key`] when the device's encryption key is of no known kind, or when `keys`
    /// are not those of the identity `initiator` advertised.
    pub fn seal(
        keys: &AccountKeys,
        initiator: &InitiatorKeys,
        enrollee: &EnrolleeKeys,
    ) -> Result<Self, CryptoError> {
        if keys.identity.key.verifying_key() != initiator.user_ik_public {
            return Err(CryptoError::Key(
                "the account's identity key is not the one this ceremony compared",
            ));
        }
        let kem = TransferKem::of(&enrollee.dek_public)?;
        let (kem_ct, shared) = enrollee.dek_public.encapsulate()?;
        let shared = Zeroizing::new(shared);
        let bundle = KeyBundle {
            master_key: keys.master.as_bytes().to_vec(),
            sealed_identity: keys.sealed_identity(initiator.user_id),
        };
        let plaintext = Zeroizing::new(
            cbor::to_canonical_vec(&bundle).expect("a record of byte strings encodes"),
        );
        let key = transfer_key(&shared, kem, &kem_ct, initiator, enrollee);
        Ok(Self {
            suite: CRYPTO_SUITE_ID,
            kem,
            sealed: seal_key_envelope(&key, &plaintext),
            kem_ct,
        })
    }

    /// Open the keys with this device's encryption key `dek`, in the ceremony where it advertised
    /// `enrollee` and received `initiator`.
    ///
    /// # Errors
    ///
    /// [`CryptoError::UnknownSuite`] for another suite, [`CryptoError::Malformed`] for a KEM that
    /// is not the one this device's key calls for, and [`CryptoError::Auth`] when the bytes were
    /// sealed in another ceremony, were altered, or hold keys of another identity than the one the
    /// safety code covered.
    pub fn open(
        &self,
        dek: &DeviceDek,
        initiator: &InitiatorKeys,
        enrollee: &EnrolleeKeys,
    ) -> Result<AccountKeys, CryptoError> {
        if self.suite != CRYPTO_SUITE_ID {
            tracing::warn!(suite = self.suite, "key transfer: unknown suite refused");
            return Err(CryptoError::UnknownSuite(self.suite));
        }
        if self.kem != TransferKem::of(&enrollee.dek_public)? {
            tracing::warn!(kem = ?self.kem, "key transfer: not the KEM of this device's key");
            return Err(CryptoError::Malformed(
                "the key transfer names another KEM than this device's key",
            ));
        }
        let shared = Zeroizing::new(dek.decapsulate(&self.kem_ct)?);
        let key = transfer_key(&shared, self.kem, &self.kem_ct, initiator, enrollee);
        let plaintext = open_key_envelope(&key, &self.sealed)?;
        let bundle: KeyBundle = cbor::from_slice(&plaintext)
            .map_err(|_| CryptoError::Malformed("transferred key bundle"))?;
        let master = Zeroizing::new(
            <[u8; 32]>::try_from(bundle.master_key.as_slice())
                .map_err(|_| CryptoError::Malformed("master key wrong length"))?,
        );
        let master = MasterKey::from_bytes(*master);
        let identity =
            Account::open_sealed_identity(&master, initiator.user_id, &bundle.sealed_identity)?;
        if identity.key.verifying_key() != initiator.user_ik_public {
            tracing::warn!("key transfer: the identity key is not the one the code covered");
            return Err(CryptoError::Auth(
                "the transferred identity key is not the one the safety code covered",
            ));
        }
        Ok(AccountKeys { master, identity })
    }
}

#[cfg(test)]
mod tests;
