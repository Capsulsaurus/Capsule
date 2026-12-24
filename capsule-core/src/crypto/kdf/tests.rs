use super::*;
use crate::crypto::label::Label;

#[test]
fn derivation_is_deterministic() {
    let ikm = [7u8; 32];
    let a = derive_key32(&ikm, b"file-123", Label::AssetFile);
    let b = derive_key32(&ikm, b"file-123", Label::AssetFile);
    assert_eq!(a, b, "same (ikm, salt, info) must produce identical output");
}

#[test]
fn scope_uniqueness_by_salt_and_info() {
    let ikm = [7u8; 32];
    let base = derive_key32(&ikm, b"file-123", Label::AssetFile);
    // Different salt (file_id) → different key.
    assert_ne!(base, derive_key32(&ikm, b"file-124", Label::AssetFile));
    // Different info label (domain separation) → different key.
    assert_ne!(base, derive_key32(&ikm, b"file-123", Label::MetadataBlob));
    // Different ikm (AMK) → different key.
    assert_ne!(
        base,
        derive_key32(&[8u8; 32], b"file-123", Label::AssetFile)
    );
}

#[test]
fn truncation_is_a_prefix_of_the_full_expand() {
    // Deriving 32 bytes must equal the first 32 bytes of a 64-byte expansion, so the
    // 512→256 truncation is well-defined and stable across platforms.
    let ikm = [3u8; 32];
    let k32 = derive_key32(&ikm, b"album-1", Label::AssetFile);
    let k64 = hkdf_sha512(&ikm, b"album-1", Label::AssetFile, 64);
    assert_eq!(&k32[..], &k64[..32]);
}

#[test]
fn golden_vector_pins_the_wiring() {
    // Pins the exact HKDF-SHA512 construction (extract+expand, label, salt) so an
    // accidental algorithm/label change is caught. Cross-checked once on first run.
    let key = derive_key32(&[0u8; 32], b"salt", Label::AssetFile);
    assert_eq!(
        hex::encode(key),
        "cb54d8d1556baf00a1fb03103adaa63d7cd5fb108a4e418d76b5a5d724f75587"
    );
}

/// Every HKDF-SHA512 label against an implementation that shares no code with this one, and none
/// left out: a new label fails here until the generator knows it.
#[test]
fn every_label_matches_the_independent_vectors() {
    use std::collections::HashSet;

    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/vectors/vectors.json")).unwrap();
    let mut covered = HashSet::new();
    for section in ["amk_scoped_hkdf_sha512", "hkdf_sha512"] {
        for case in vectors[section].as_array().unwrap() {
            let text = |name: &str| case[name].as_str().unwrap();
            let bytes = |name: &str| hex::decode(text(name)).unwrap();
            let label = *Label::ALL
                .iter()
                .find(|label| label.as_str() == text("label"))
                .expect("a vector for a label that is registered");
            let salt = if section == "hkdf_sha512" {
                bytes("salt")
            } else {
                [bytes("id"), bytes("fold")].concat()
            };
            let okm = derive_key32(&bytes("ikm"), &salt, label);
            assert_eq!(hex::encode(okm), text("okm"), "{}", label.as_str());
            covered.insert(label);
        }
    }
    let elsewhere = [
        // Derived by the native signers themselves.
        Label::SoftwareSignerP256,
        Label::SoftwareKeyAgreementP256,
        // HKDF-SHA256, under a server's own secrets, which no other implementation derives.
        Label::ServerSyncCursorMac,
        Label::ServerAttestationSeed,
        Label::ServerAccountKey,
        Label::ServerTotpSeal,
        Label::ServerAddressHash,
        Label::ServerDeviceToken,
        Label::ServerOperationalMlDsa,
        // In an HMAC's message, with a vector of its own in `drop-proof.json`.
        Label::DropPassphraseProof,
        // Associated data, combiners, exporters and tagged hashes.
        Label::PasswordWrapEscrow,
        Label::PasswordWrapLibrary,
        Label::PasswordWrapShare,
        Label::XWing,
        Label::Mlkem768P256,
        Label::PeeringBinding,
        Label::PeeringArtifact,
        Label::MlsAmk,
        Label::MlsWriteTier,
        Label::EpochCreates,
        Label::ClosingHistory,
        Label::KeyHistory,
        Label::AmkCommitment,
        Label::SafetyCode,
        Label::ContactNumber,
        Label::KeyCommitment,
        Label::PeerAdvert,
        Label::DeviceCohort,
        Label::MachineIdPrehash,
        Label::ImportScope,
    ];
    for label in Label::ALL {
        assert_ne!(
            covered.contains(label),
            elsewhere.contains(label),
            "{} has a vector or a reason to have none, and not both",
            label.as_str()
        );
    }
}
