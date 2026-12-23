//! Desktop (Linux / Windows) TPM 2.0 reference [`HardwareSigner`].
//!
//! Built only under the `tpm` feature (see `Cargo.toml`): it links the system `libtss2` through
//! [`tss-esapi`] and is **never** compiled in CI. Exercising it needs a real TPM or a software
//! TPM (`swtpm`); see `capsule-library/README-tpm.md` for the `swtpm` round-trip.
//!
//! # Algorithm (the same one Secure Enclave has)
//!
//! Shipping TPMs expose **ECDSA over NIST P-256**, not Ed25519, so this signer returns the `x‖y`
//! public point (64 bytes) and a DER-encoded ECDSA signature over `SHA-256(msg)`, as the Windows
//! signer ([`tbs`](super::tbs)) does. That is what
//! [`P256HybridSigningKey`](capsule_core::crypto::keys::P256HybridSigningKey) composes with the
//! software ML-DSA-65 half, and it converts the signature to its low-S form.
//!
//! The message is hashed here and the TPM signs the digest. A TPM hashes at most 1024 bytes in one
//! command, and a device signs sidecars longer than that. Only a restricted key needs the ticket
//! that proves the TPM made the digest itself, and this one is unrestricted.
//!
//! # Non-exportability
//!
//! The signing key is created with `fixedTPM | fixedParent | sensitiveDataOrigin` set, so its
//! private portion is generated inside the TPM and can never be duplicated out.
//! [`assert_non_exportable`](HardwareSigner::assert_non_exportable) re-reads the public area and
//! confirms those attributes, the TPM analogue of the Secure Enclave / StrongBox check.
//!
//! [`tss-esapi`]: https://docs.rs/tss-esapi

use std::collections::HashMap;
use std::sync::Mutex;

use capsule_core::crypto::keys::{HardwareSigner, HardwareSignerError};
use sha2::{Digest as _, Sha256};
use tss_esapi::attributes::ObjectAttributesBuilder;
use tss_esapi::constants::SessionType;
use tss_esapi::constants::tss::{TPM2_RH_NULL, TPM2_ST_HASHCHECK};
use tss_esapi::handles::{KeyHandle, PersistentTpmHandle, TpmHandle};
use tss_esapi::interface_types::algorithm::{HashingAlgorithm, PublicAlgorithm};
use tss_esapi::interface_types::dynamic_handles::Persistent;
use tss_esapi::interface_types::ecc::EccCurve;
use tss_esapi::interface_types::resource_handles::{Hierarchy, Provision};
use tss_esapi::structures::{
    Digest, EccPoint, EccScheme, HashScheme, HashcheckTicket, KeyDerivationFunctionScheme, Public,
    PublicBuilder, PublicEccParametersBuilder, Signature, SignatureScheme, SymmetricDefinition,
    SymmetricDefinitionObject,
};
use tss_esapi::tss2_esys::TPMT_TK_HASHCHECK;
use tss_esapi::{Context, TctiNameConf};

use super::p256_wire;

/// Base of the owner persistent-handle range (`0x8100_0000`..`0x817F_FFFF`).
const PERSISTENT_BASE: u32 = 0x8100_0000;

/// A TPM 2.0–backed [`HardwareSigner`]. The classical signing key lives in the TPM under a
/// per-alias persistent handle and never leaves it.
pub struct TpmSigner {
    context: Mutex<Context>,
    /// Loaded key handles by alias, cached for the process lifetime.
    loaded: Mutex<HashMap<String, KeyHandle>>,
}

impl TpmSigner {
    /// Open a TPM context from the `TCTI` environment configuration and install a reusable HMAC
    /// session. For `swtpm`, set e.g. `TPM2TOOLS_TCTI=swtpm:host=127.0.0.1,port=2321`.
    pub fn from_environment() -> Result<Self, HardwareSignerError> {
        let tcti = TctiNameConf::from_environment_variable()
            .map_err(|e| HardwareSignerError::Backend(format!("TCTI config: {e}")))?;
        let mut context = Context::new(tcti)
            .map_err(|e| HardwareSignerError::Backend(format!("TPM open: {e}")))?;
        // One unbound, unsalted HMAC session, reused for the signer's lifetime (an empty-auth
        // owner hierarchy is the common desktop case). It is freed when the context drops.
        let session = context
            .start_auth_session(
                None,
                None,
                None,
                SessionType::Hmac,
                SymmetricDefinition::AES_128_CFB,
                HashingAlgorithm::Sha256,
            )
            .map_err(backend)?
            .ok_or_else(|| HardwareSignerError::Backend("no auth session".into()))?;
        context.set_sessions((Some(session), None, None));
        Ok(Self {
            context: Mutex::new(context),
            loaded: Mutex::new(HashMap::new()),
        })
    }

    /// Map an alias to a stable persistent handle in the owner range.
    fn persistent_handle(key_alias: &str) -> Result<PersistentTpmHandle, HardwareSignerError> {
        let digest = Sha256::digest(key_alias.as_bytes());
        let offset = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) & 0x000F_FFFF;
        PersistentTpmHandle::new(PERSISTENT_BASE + offset)
            .map_err(|e| HardwareSignerError::Backend(format!("persistent handle: {e}")))
    }

    /// The public-area template for the unrestricted ECDSA-P256 device signing key.
    fn signing_key_template() -> Result<Public, HardwareSignerError> {
        let attrs = ObjectAttributesBuilder::new()
            .with_fixed_tpm(true)
            .with_fixed_parent(true)
            .with_sensitive_data_origin(true)
            .with_user_with_auth(true)
            .with_sign_encrypt(true)
            .with_decrypt(false)
            .with_restricted(false)
            .build()
            .map_err(backend)?;
        PublicBuilder::new()
            .with_public_algorithm(PublicAlgorithm::Ecc)
            .with_name_hashing_algorithm(HashingAlgorithm::Sha256)
            .with_object_attributes(attrs)
            .with_ecc_parameters(
                PublicEccParametersBuilder::new()
                    .with_ecc_scheme(EccScheme::EcDsa(HashScheme::new(HashingAlgorithm::Sha256)))
                    .with_curve(EccCurve::NistP256)
                    .with_key_derivation_function_scheme(KeyDerivationFunctionScheme::Null)
                    .with_is_signing_key(true)
                    .with_is_decryption_key(false)
                    .with_restricted(false)
                    .with_symmetric(SymmetricDefinitionObject::Null)
                    .build()
                    .map_err(backend)?,
            )
            .with_ecc_unique_identifier(EccPoint::default())
            .build()
            .map_err(backend)
    }

    /// The storage-parent (primary) template under the owner hierarchy.
    fn primary_template() -> Result<Public, HardwareSignerError> {
        let attrs = ObjectAttributesBuilder::new()
            .with_fixed_tpm(true)
            .with_fixed_parent(true)
            .with_sensitive_data_origin(true)
            .with_user_with_auth(true)
            .with_decrypt(true)
            .with_sign_encrypt(false)
            .with_restricted(true)
            .build()
            .map_err(backend)?;
        PublicBuilder::new()
            .with_public_algorithm(PublicAlgorithm::Ecc)
            .with_name_hashing_algorithm(HashingAlgorithm::Sha256)
            .with_object_attributes(attrs)
            .with_ecc_parameters(
                PublicEccParametersBuilder::new()
                    .with_ecc_scheme(EccScheme::Null)
                    .with_curve(EccCurve::NistP256)
                    .with_key_derivation_function_scheme(KeyDerivationFunctionScheme::Null)
                    .with_is_decryption_key(true)
                    .with_is_signing_key(false)
                    .with_restricted(true)
                    .with_symmetric(SymmetricDefinitionObject::AES_128_CFB)
                    .build()
                    .map_err(backend)?,
            )
            .with_ecc_unique_identifier(EccPoint::default())
            .build()
            .map_err(backend)
    }

    /// Load (creating + persisting on first use) the key for `key_alias`, returning its handle.
    fn ensure_loaded(&self, key_alias: &str) -> Result<KeyHandle, HardwareSignerError> {
        if let Some(h) = self.loaded.lock().expect("loaded lock").get(key_alias) {
            return Ok(*h);
        }
        let mut ctx = self.context.lock().expect("ctx lock");
        let persistent = Self::persistent_handle(key_alias)?;

        // If the persistent key already exists, adopt its handle (idempotent across runs).
        if let Ok(handle) = ctx.execute_without_session(|ctx| {
            ctx.tr_from_tpm_public(TpmHandle::Persistent(persistent))
        }) {
            let key: KeyHandle = handle.into();
            self.loaded
                .lock()
                .expect("loaded lock")
                .insert(key_alias.to_owned(), key);
            return Ok(key);
        }

        // Otherwise create it under a fresh primary and evict it to the persistent handle.
        let primary = ctx
            .create_primary(
                Hierarchy::Owner,
                Self::primary_template()?,
                None,
                None,
                None,
                None,
            )
            .map_err(backend)?;
        let created = ctx
            .create(
                primary.key_handle,
                Self::signing_key_template()?,
                None,
                None,
                None,
                None,
            )
            .map_err(backend)?;
        let transient = ctx
            .load(primary.key_handle, created.out_private, created.out_public)
            .map_err(backend)?;
        let evicted = ctx
            .evict_control(
                Provision::Owner,
                transient.into(),
                Persistent::Persistent(persistent),
            )
            .map_err(backend)?;
        ctx.flush_context(transient.into()).ok();
        ctx.flush_context(primary.key_handle.into()).ok();
        let key = KeyHandle::from(evicted);

        self.loaded
            .lock()
            .expect("loaded lock")
            .insert(key_alias.to_owned(), key);
        Ok(key)
    }

    /// The public area of a loaded key. Reading one takes no authorization, and a TPM refuses a
    /// session that is there for nothing.
    fn read_public(ctx: &mut Context, key: KeyHandle) -> Result<Public, HardwareSignerError> {
        let (public, _, _) = ctx
            .execute_without_session(|ctx| ctx.read_public(key))
            .map_err(backend)?;
        Ok(public)
    }

    /// The uncompressed `x‖y` P-256 public point for an already-loaded key.
    fn public_point(ctx: &mut Context, key: KeyHandle) -> Result<Vec<u8>, HardwareSignerError> {
        let public = Self::read_public(ctx, key)?;
        match public {
            Public::Ecc { unique, .. } => {
                Ok(p256_wire::point(unique.x().value(), unique.y().value())?.to_vec())
            }
            _ => Err(HardwareSignerError::Backend("not an ECC key".into())),
        }
    }
}

impl HardwareSigner for TpmSigner {
    fn enroll(&self, key_alias: String) -> Result<Vec<u8>, HardwareSignerError> {
        let key = self.ensure_loaded(&key_alias)?;
        let mut ctx = self.context.lock().expect("ctx lock");
        Self::public_point(&mut ctx, key)
    }

    fn classical_public_key(&self, key_alias: String) -> Result<Vec<u8>, HardwareSignerError> {
        let key = self.ensure_loaded(&key_alias)?;
        let mut ctx = self.context.lock().expect("ctx lock");
        Self::public_point(&mut ctx, key)
    }

    fn sign_classical(
        &self,
        key_alias: String,
        msg: Vec<u8>,
    ) -> Result<Vec<u8>, HardwareSignerError> {
        let key = self.ensure_loaded(&key_alias)?;
        let digest = Digest::try_from(Sha256::digest(&msg).to_vec()).map_err(backend)?;
        // The null ticket: the digest was not made by the TPM.
        let ticket = HashcheckTicket::try_from(TPMT_TK_HASHCHECK {
            tag: TPM2_ST_HASHCHECK,
            hierarchy: TPM2_RH_NULL,
            digest: Default::default(),
        })
        .map_err(backend)?;
        let mut ctx = self.context.lock().expect("ctx lock");
        let sig = ctx
            .sign(key, digest, SignatureScheme::Null, ticket)
            .map_err(backend)?;
        match sig {
            Signature::EcDsa(ecdsa) => {
                p256_wire::ecdsa_der(ecdsa.signature_r().value(), ecdsa.signature_s().value())
            }
            _ => Err(HardwareSignerError::Backend(
                "unexpected signature scheme".into(),
            )),
        }
    }

    fn assert_non_exportable(&self, key_alias: String) -> Result<(), HardwareSignerError> {
        let key = self.ensure_loaded(&key_alias)?;
        let mut ctx = self.context.lock().expect("ctx lock");
        let public = Self::read_public(&mut ctx, key)?;
        let attrs = match public {
            Public::Ecc {
                object_attributes, ..
            } => object_attributes,
            _ => return Err(HardwareSignerError::Backend("not an ECC key".into())),
        };
        if attrs.fixed_tpm() && attrs.fixed_parent() {
            Ok(())
        } else {
            Err(HardwareSignerError::Exportable)
        }
    }
}

/// Map any tss-esapi error into a [`HardwareSignerError::Backend`].
fn backend<E: std::fmt::Display>(e: E) -> HardwareSignerError {
    HardwareSignerError::Backend(e.to_string())
}

#[cfg(test)]
mod smoke;
