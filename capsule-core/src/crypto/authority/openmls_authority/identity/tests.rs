use openmls_basic_credential::SignatureKeyPair;
use proptest::prelude::*;

use super::*;
use crate::cbor::arbitrary::{from_newer_writer, unknown_keys};

/// A device, and the set holding its verified directory.
fn listed_device() -> (MlsDeviceIdentity, VerifiedDirectories) {
    let device = MlsDeviceIdentity::generate(Uuid::from_u128(1), Uuid::from_u128(2)).unwrap();
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut directories = VerifiedDirectories::new();
    directories
        .insert(
            device.signed_directory(&ik, 1, "2026-06-01T00:00:00Z"),
            &ik.verifying_key(),
        )
        .unwrap();
    (device, directories)
}

fn verify(
    package: &SignedKeyPackage,
    directories: &VerifiedDirectories,
) -> Result<VerifiedKeyPackage, OpenMlsAuthorityError> {
    let provider = CapsuleMlsProvider::new().unwrap();
    verify_key_package(package, &provider, directories)
}

/// A valid MLS KeyPackage around fresh init and encryption keys, signed by `signer` alone.
fn mls_package(
    signer: &SignatureKeyPair,
    credential: Credential,
) -> (CapsuleMlsProvider, KeyPackage) {
    let provider = CapsuleMlsProvider::new().unwrap();
    let bundle = KeyPackage::builder()
        .leaf_node_capabilities(pinned_capabilities())
        .build(
            PINNED_CIPHERSUITE,
            &provider,
            signer,
            CredentialWithKey {
                credential,
                signature_key: signer.to_public_vec().into(),
            },
        )
        .unwrap();
    (provider, bundle.key_package().clone())
}

/// What ADR-0051 closes. An attacker who can sign as the leaf's Ed25519 key puts encryption keys
/// of its own beside everything genuine it can copy from a published package. MLS accepts the
/// result, and the device's hybrid signature does not cover it.
#[test]
fn a_genuine_key_package_with_swapped_encryption_keys_is_refused() {
    let (victim, directories) = listed_device();
    let genuine = victim.key_package().unwrap();
    verify(&genuine, &directories).unwrap();

    let credential = victim.credential_with_key().unwrap().credential;
    let (provider, swapped) = mls_package(&victim.mls_signer, credential);
    let swapped_bytes = swapped.tls_serialize_detached().unwrap();
    KeyPackageIn::tls_deserialize_exact(swapped_bytes.as_slice())
        .unwrap()
        .validate(provider.crypto(), ProtocolVersion::Mls10)
        .expect("MLS alone accepts the swapped package");

    let forged = SignedKeyPackage {
        key_package: swapped_bytes,
        ..genuine.clone()
    };
    assert!(matches!(
        verify(&forged, &directories),
        Err(OpenMlsAuthorityError::Binding(_))
    ));

    // Nor does the genuine leaf signature carry over to the swapped leaf by itself, which is all a
    // member or a joiner sees.
    let signatures =
        LeafSignatures::from([(leaf_hash(swapped.leaf_node()).unwrap(), genuine.leaf_sig)]);
    assert!(matches!(
        verify_leaf(swapped.leaf_node(), &signatures, &directories),
        Err(OpenMlsAuthorityError::Binding(_))
    ));
}

/// The two signatures of a package are over different kinds, so neither stands in for the other.
#[test]
fn a_leaf_signature_is_no_package_signature() {
    let (device, directories) = listed_device();
    let package = device.key_package().unwrap();
    let swapped = SignedKeyPackage {
        leaf_sig: package.package_sig.clone(),
        package_sig: package.leaf_sig.clone(),
        ..package
    };
    assert!(verify(&swapped, &directories).is_err());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// No byte of a published package can change under its signature.
    #[test]
    fn every_byte_of_a_key_package_is_signed(at in any::<prop::sample::Index>(), flip in 1..=u8::MAX) {
        let (device, directories) = listed_device();
        let mut package = device.key_package().unwrap();
        let at = at.index(package.key_package.len());
        package.key_package[at] ^= flip;
        prop_assert!(verify(&package, &directories).is_err());
    }

    /// A leaf whose credential says more than this build knows verifies, over what it says.
    #[test]
    fn a_leaf_from_a_newer_writer_verifies(unknown in unknown_keys()) {
        let (device, directories) = listed_device();
        let known = device.leaf_identity();
        let bytes = from_newer_writer(&known, &unknown, &[]);
        let (_, package) = mls_package(&device.mls_signer, BasicCredential::new(bytes).into());
        let signatures = LeafSignatures::from([device.sign_leaf(package.leaf_node()).unwrap()]);
        prop_assert_eq!(
            verify_leaf(package.leaf_node(), &signatures, &directories).unwrap(),
            known
        );
    }
}
