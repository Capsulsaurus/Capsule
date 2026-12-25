//! A device's MLS participation identity, and the **hybrid leaf signatures** that tie an MLS
//! LeafNode to Capsule's device identity layer.
//!
//! SSoT: [Cryptography — MLS](https://docs/design/cryptography/mls/) (leaf/identity binding) and
//! [Devices — Device Directory](https://docs/design/cryptography/devices/#device-directory).
//!
//! The X-Wing suite signs leaves and KeyPackages with **Ed25519** alone, so the post-quantum half
//! of Capsule's [hybrid signature scheme](https://docs/design/cryptography/primitives/#signature-scheme)
//! lives at the **identity layer**: a device's DSK, published in the signed
//! [device directory](crate::crypto::keys::DeviceDirectory), signs the *whole encoded* LeafNode and
//! the *whole encoded* KeyPackage, encryption and init keys included. Signing the leaf's signature
//! key alone would not do: whoever breaks Ed25519 could reuse a genuine binding beside encryption
//! keys of their own and be sent the album's next secrets.
//!
//! A leaf's keys are drawn inside OpenMLS while it builds a commit, so the hybrid signature cannot
//! be part of the leaf. It travels beside the MLS message, in a [`SignedHandshake`](super::SignedHandshake) or a
//! [`SignedKeyPackage`], keyed by the hash of the leaf it covers, and [`verify_leaf`] is the gate
//! every ceremony runs before a leaf enters the group.

use std::sync::Arc;

use openmls::prelude::tls_codec::{Deserialize as _, Serialize as _};
use openmls::prelude::{
    BasicCredential, Credential, CredentialType, CredentialWithKey, KeyPackage, KeyPackageBundle,
    KeyPackageIn, LeafNode, ProtocolVersion,
};
use openmls_basic_credential::SignatureKeyPair;
use openmls_traits::OpenMlsProvider as _;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::messages::{LeafSignatures, SignedKeyPackage};
use super::provider::CapsuleMlsProvider;
use super::{OpenMlsAuthorityError, PINNED_CIPHERSUITE, pinned_capabilities};
use crate::crypto::hash::{self, Hash32};
use crate::crypto::keys::directory::{DeviceEntry, DirectoryCore};
use crate::crypto::keys::{
    DeviceDirectory, HybridSignature, HybridSigningKey, Signer, VerifiedDirectories,
};
use crate::crypto::signed_kind::SignedKind;

/// The device a leaf says it is: the identity bytes of the leaf's `BasicCredential`, in canonical
/// CBOR. It is inside the leaf, so the leaf's signatures cover it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct LeafIdentity {
    /// The account the device belongs to.
    pub user_id: Uuid,
    /// The device whose DSK signs the leaf.
    pub device_id: Uuid,
}

impl LeafIdentity {
    /// The credential that names this device.
    fn to_credential(self) -> Result<Credential, OpenMlsAuthorityError> {
        let bytes = crate::cbor::to_canonical_vec(&self)
            .map_err(|e| OpenMlsAuthorityError::Binding(format!("encode: {e}")))?;
        Ok(BasicCredential::new(bytes).into())
    }

    /// The device `credential` names. Nothing is verified here.
    pub(super) fn of(credential: &Credential) -> Result<Self, OpenMlsAuthorityError> {
        if credential.credential_type() != CredentialType::Basic {
            return Err(OpenMlsAuthorityError::Binding(
                "leaf credential does not name a Capsule device".into(),
            ));
        }
        crate::cbor::from_slice(credential.serialized_content())
            .map_err(|e| OpenMlsAuthorityError::Binding(format!("credential: {e}")))
    }
}

/// The bytes a device signs for a leaf: its whole TLS encoding, Ed25519 signature included.
fn leaf_bytes(leaf: &LeafNode) -> Result<Vec<u8>, OpenMlsAuthorityError> {
    leaf.tls_serialize_detached()
        .map_err(|e| OpenMlsAuthorityError::Binding(format!("encode leaf: {e}")))
}

/// The name a leaf's signature travels under: the hash of the bytes it covers.
pub(super) fn leaf_hash(leaf: &LeafNode) -> Result<Hash32, OpenMlsAuthorityError> {
    leaf_bytes(leaf).map(|bytes| hash::hash_bytes(&bytes))
}

/// Verify the hybrid signature of the device `who` names over `signed`, under its account's entry
/// in `directories`. Refused, each as its own error where the caller can act on it: an account with
/// no directory in the set, a device the directory does not list or marks revoked, and a signature
/// of which either half fails.
fn verify_device_signature(
    who: LeafIdentity,
    kind: SignedKind,
    signed: &[u8],
    signature: &HybridSignature,
    directories: &VerifiedDirectories,
) -> Result<(), OpenMlsAuthorityError> {
    let directory = directories
        .get(&who.user_id)
        .ok_or(OpenMlsAuthorityError::NoDirectory(who.user_id))?;
    let entry = directory.device(&who.device_id).ok_or_else(|| {
        OpenMlsAuthorityError::Binding(format!(
            "device {} is not in its account's directory",
            who.device_id
        ))
    })?;
    if entry.revoked_at.is_some() {
        return Err(OpenMlsAuthorityError::RevokedDevice(who.device_id));
    }
    if !entry.dsk_public.verify(kind, signed, signature) {
        return Err(OpenMlsAuthorityError::Binding(format!(
            "the hybrid signature of device {} does not verify",
            who.device_id
        )));
    }
    Ok(())
}

/// Verify one leaf: the device its credential names signed exactly this leaf, both halves, and is
/// listed and not revoked in `directories`. Returns the device.
pub(super) fn verify_leaf(
    leaf: &LeafNode,
    signatures: &LeafSignatures,
    directories: &VerifiedDirectories,
) -> Result<LeafIdentity, OpenMlsAuthorityError> {
    let who = LeafIdentity::of(leaf.credential())?;
    let bytes = leaf_bytes(leaf)?;
    let signature = signatures.get(&hash::hash_bytes(&bytes)).ok_or_else(|| {
        OpenMlsAuthorityError::Binding(format!(
            "the leaf of device {} came with no hybrid signature",
            who.device_id
        ))
    })?;
    verify_device_signature(who, SignedKind::LeafNode, &bytes, signature, directories)?;
    Ok(who)
}

/// A KeyPackage whose hybrid and MLS signatures both verified, ready to be added.
#[derive(Debug, Clone)]
pub(super) struct VerifiedKeyPackage {
    pub key_package: KeyPackage,
    pub who: LeafIdentity,
    pub leaf_sig: (Hash32, HybridSignature),
}

/// Verify a published KeyPackage. The hybrid signature over the whole package is checked first, so
/// no key in it is used before a listed device has vouched for all of them.
pub(super) fn verify_key_package(
    published: &SignedKeyPackage,
    provider: &CapsuleMlsProvider,
    directories: &VerifiedDirectories,
) -> Result<VerifiedKeyPackage, OpenMlsAuthorityError> {
    let unverified = KeyPackageIn::tls_deserialize_exact(published.key_package.as_slice())
        .map_err(|e| OpenMlsAuthorityError::KeyPackage(format!("decode: {e}")))?;
    let who = LeafIdentity::of(&unverified.unverified_credential().credential)?;
    verify_device_signature(
        who,
        SignedKind::KeyPackage,
        &published.key_package,
        &published.package_sig,
        directories,
    )?;
    let key_package = unverified
        .validate(provider.crypto(), ProtocolVersion::Mls10)
        .map_err(|e| OpenMlsAuthorityError::KeyPackage(format!("validate: {e:?}")))?;
    let leaf_hash = leaf_hash(key_package.leaf_node())?;
    let signatures = LeafSignatures::from([(leaf_hash, published.leaf_sig.clone())]);
    verify_leaf(key_package.leaf_node(), &signatures, directories)?;
    Ok(VerifiedKeyPackage {
        key_package,
        who,
        leaf_sig: (leaf_hash, published.leaf_sig.clone()),
    })
}

/// One device's MLS participation identity: the owned OpenMLS provider (`CapsuleMlsProvider`)
/// (crypto + rand + serializable storage), the device's **MLS Ed25519 leaf signer**, and the
/// device's **DSK**, which signs every leaf and KeyPackage this device makes.
///
/// This is the unit that founds an album ([`OpenMlsAuthority::create_album`](super::OpenMlsAuthority::create_album))
/// or joins one ([`OpenMlsAuthority::join_via_welcome`](super::OpenMlsAuthority::join_via_welcome));
/// a would-be joiner uses it to publish a [`key_package`](Self::key_package) first.
pub struct MlsDeviceIdentity {
    pub(super) user_id: Uuid,
    pub(super) device_id: Uuid,
    /// The device signing key, published in the device directory. A handle and never the key's
    /// bytes, since a hardware element will not give them up.
    pub(super) dsk: Arc<dyn Signer>,
    /// The MLS Ed25519 leaf signature keypair that authors this device's commits.
    pub(super) mls_signer: SignatureKeyPair,
    /// The owned crypto/rand/storage provider (its storage is the durable group state).
    pub(super) provider: CapsuleMlsProvider,
}

impl MlsDeviceIdentity {
    /// Create a device identity with a freshly-generated DSK (software Ed25519 + ML-DSA-65).
    pub fn generate(user_id: Uuid, device_id: Uuid) -> Result<Self, OpenMlsAuthorityError> {
        Self::with_dsk(user_id, device_id, Arc::new(HybridSigningKey::generate()))
    }

    /// Create a device identity around a caller-supplied DSK — the device identity key that is (or
    /// will be) published in the user's [`DeviceDirectory`]. The MLS leaf signer is minted fresh
    /// and stored in the provider so the group can author commits with it.
    pub fn with_dsk(
        user_id: Uuid,
        device_id: Uuid,
        dsk: Arc<dyn Signer>,
    ) -> Result<Self, OpenMlsAuthorityError> {
        let provider = CapsuleMlsProvider::new()?;
        let mls_signer = Self::new_signer()?;
        Ok(Self {
            user_id,
            device_id,
            dsk,
            mls_signer,
            provider,
        })
    }

    /// The account this device belongs to.
    pub fn user_id(&self) -> Uuid {
        self.user_id
    }

    /// This device's id.
    pub fn device_id(&self) -> Uuid {
        self.device_id
    }

    /// Persist the MLS leaf signer into the provider storage so the group can load it. Idempotent.
    pub(super) fn store_signer(&self) -> Result<(), OpenMlsAuthorityError> {
        self.mls_signer
            .store(<CapsuleMlsProvider as openmls_traits::OpenMlsProvider>::storage(&self.provider))
            .map_err(|e| OpenMlsAuthorityError::Signature(format!("store: {e:?}")))
    }

    /// A new MLS leaf signature key.
    pub(super) fn new_signer() -> Result<SignatureKeyPair, OpenMlsAuthorityError> {
        SignatureKeyPair::new(PINNED_CIPHERSUITE.signature_algorithm())
            .map_err(|e| OpenMlsAuthorityError::Signature(format!("{e:?}")))
    }

    /// The MLS [`CredentialWithKey`] for this device: the credential that names it, with its MLS
    /// Ed25519 leaf key.
    pub(super) fn credential_with_key(&self) -> Result<CredentialWithKey, OpenMlsAuthorityError> {
        self.credential_for(&self.mls_signer)
    }

    /// This device's credential with `signer` as its leaf key.
    pub(super) fn credential_for(
        &self,
        signer: &SignatureKeyPair,
    ) -> Result<CredentialWithKey, OpenMlsAuthorityError> {
        Ok(CredentialWithKey {
            credential: self.leaf_identity().to_credential()?,
            signature_key: signer.to_public_vec().into(),
        })
    }

    /// What this device's leaves name.
    pub(super) fn leaf_identity(&self) -> LeafIdentity {
        LeafIdentity {
            user_id: self.user_id,
            device_id: self.device_id,
        }
    }

    /// Sign `signed` with the DSK, as an object of `kind`.
    pub(super) fn sign(
        &self,
        kind: SignedKind,
        signed: &[u8],
    ) -> Result<HybridSignature, OpenMlsAuthorityError> {
        self.dsk
            .sign(kind, signed)
            .map_err(|e| OpenMlsAuthorityError::Signature(format!("device key: {e}")))
    }

    /// Sign one of this device's own leaves, whole.
    pub(super) fn sign_leaf(
        &self,
        leaf: &LeafNode,
    ) -> Result<(Hash32, HybridSignature), OpenMlsAuthorityError> {
        let bytes = leaf_bytes(leaf)?;
        let signature = self.sign(SignedKind::LeafNode, &bytes)?;
        Ok((hash::hash_bytes(&bytes), signature))
    }

    /// Make a fresh [`SignedKeyPackage`] for this device so an admin can add it to an album. The
    /// bundle (with its private init/encryption keys) is stored in the provider for later Welcome
    /// processing; what is returned is public and is what the admin consumes.
    pub fn key_package(&self) -> Result<SignedKeyPackage, OpenMlsAuthorityError> {
        self.store_signer()?;
        let cwk = self.credential_with_key()?;
        let bundle: KeyPackageBundle = KeyPackage::builder()
            .leaf_node_capabilities(pinned_capabilities())
            .build(PINNED_CIPHERSUITE, &self.provider, &self.mls_signer, cwk)
            .map_err(|e| OpenMlsAuthorityError::KeyPackage(format!("{e:?}")))?;
        let key_package = bundle
            .key_package()
            .tls_serialize_detached()
            .map_err(|e| OpenMlsAuthorityError::KeyPackage(format!("encode: {e}")))?;
        let (_, leaf_sig) = self.sign_leaf(bundle.key_package().leaf_node())?;
        let package_sig = self.sign(SignedKind::KeyPackage, &key_package)?;
        Ok(SignedKeyPackage {
            key_package,
            leaf_sig,
            package_sig,
        })
    }

    /// This device's [`DeviceEntry`] (its DSK public half) for inclusion in a directory.
    pub fn directory_entry(&self, added_at: &str) -> DeviceEntry {
        DeviceEntry {
            device_id: self.device_id,
            dsk_public: self.dsk.verifying_key(),
            dek_public: None,
            added_at: added_at.to_string(),
            revoked_at: None,
            unknown: Default::default(),
        }
    }

    /// A single-device [`DeviceDirectory`] for this device, signed by the user IK `ik` — the trust
    /// anchor `verify_leaf` (and `verify_asset`) resolve the device's DSK through.
    pub fn signed_directory(
        &self,
        ik: &HybridSigningKey,
        directory_version: u64,
        updated_at: &str,
    ) -> DeviceDirectory {
        DirectoryCore {
            user_id: self.user_id,
            directory_version,
            updated_at: updated_at.to_string(),
            devices: vec![self.directory_entry(updated_at)],
            recovery: None,
            unknown: Default::default(),
        }
        .sign(ik)
    }
}

#[cfg(test)]
mod tests;
