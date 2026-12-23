use super::*;

fn fixed_key() -> HybridSigningKey {
    HybridSigningKey::from_seed_bytes(&[1u8; 32], &[2u8; 32])
}

#[test]
fn sign_verify_round_trip() {
    let sk = HybridSigningKey::generate();
    let vk = sk.verifying_key();
    let msg = b"asset manifest bytes";
    let sig = sk.sign(SignedKind::AssetManifest, msg);
    assert!(vk.verify(SignedKind::AssetManifest, msg, &sig));
}

#[test]
fn software_key_is_ed25519_tagged() {
    let sk = fixed_key();
    assert_eq!(
        sk.verifying_key().classical_algorithm(),
        ClassicalAlgorithm::Ed25519
    );
    assert_eq!(
        sk.sign(SignedKind::AssetManifest, b"msg")
            .classical_algorithm(),
        ClassicalAlgorithm::Ed25519
    );
}

#[test]
fn rejects_wrong_message() {
    let sk = fixed_key();
    let sig = sk.sign(SignedKind::AssetManifest, b"original");
    assert!(
        !sk.verifying_key()
            .verify(SignedKind::AssetManifest, b"tampered", &sig)
    );
}

#[test]
fn rejects_wrong_key() {
    let sig = fixed_key().sign(SignedKind::AssetManifest, b"msg");
    let other = HybridSigningKey::from_seed_bytes(&[9u8; 32], &[9u8; 32]);
    assert!(
        !other
            .verifying_key()
            .verify(SignedKind::AssetManifest, b"msg", &sig)
    );
}

// ── Both halves are required (the load-bearing property) ─────────────────────

#[test]
fn corrupting_only_the_ed25519_half_is_rejected() {
    let sk = fixed_key();
    let mut sig = sk.sign(SignedKind::AssetManifest, b"msg");
    match &mut sig.classical {
        ClassicalSignature::Ed25519(ed) => ed[0] ^= 0x01, // ML-DSA half still valid
        ClassicalSignature::EcdsaP256(_) => unreachable!("software key is Ed25519"),
    }
    assert!(
        !sk.verifying_key()
            .verify(SignedKind::AssetManifest, b"msg", &sig),
        "a valid ML-DSA half must not rescue a broken Ed25519 half"
    );
}

#[test]
fn corrupting_only_the_mldsa_half_is_rejected() {
    let sk = fixed_key();
    let mut sig = sk.sign(SignedKind::AssetManifest, b"msg");
    let last = sig.ml.len() - 1;
    sig.ml[last] ^= 0x01; // Ed25519 half still valid
    assert!(
        !sk.verifying_key()
            .verify(SignedKind::AssetManifest, b"msg", &sig),
        "a valid Ed25519 half must not rescue a broken ML-DSA half"
    );
}

#[test]
fn swapping_halves_between_two_signatures_is_rejected() {
    let sk = fixed_key();
    let vk = sk.verifying_key();
    let sig_a = sk.sign(SignedKind::AssetManifest, b"message A");
    let sig_b = sk.sign(SignedKind::AssetManifest, b"message B");
    // Graft A's Ed25519 half onto B's ML-DSA half: neither message verifies.
    let frankenstein = HybridSignature {
        classical: sig_a.classical,
        ml: sig_b.ml,
    };
    assert!(!vk.verify(SignedKind::AssetManifest, b"message A", &frankenstein));
    assert!(!vk.verify(SignedKind::AssetManifest, b"message B", &frankenstein));
}

#[test]
fn truncated_mldsa_half_is_rejected_not_panicking() {
    let sk = fixed_key();
    let mut sig = sk.sign(SignedKind::AssetManifest, b"msg");
    sig.ml.truncate(10);
    assert!(
        !sk.verifying_key()
            .verify(SignedKind::AssetManifest, b"msg", &sig)
    );
}

// ── Determinism + serialization stability ────────────────────────────────────

#[test]
fn seeds_reconstruct_an_identical_key() {
    let sk = fixed_key();
    let seeds = sk.to_seed_bytes();
    let sk2 = HybridSigningKey::from_seed64(&seeds);
    assert_eq!(sk.verifying_key(), sk2.verifying_key());
    // And a signature from the reconstructed key verifies under the original's vk.
    let sig = sk2.sign(SignedKind::AssetManifest, b"x");
    assert!(
        sk.verifying_key()
            .verify(SignedKind::AssetManifest, b"x", &sig)
    );
}

#[test]
fn verifying_key_byte_round_trip() {
    let vk = fixed_key().verifying_key();
    let bytes = vk.to_bytes();
    assert_eq!(bytes.len(), 32 + 1952);
    assert_eq!(HybridVerifyingKey::from_bytes(&bytes).unwrap(), vk);
}

#[test]
fn signature_serde_uses_byte_strings_and_round_trips() {
    let sk = fixed_key();
    let sig = sk.sign(SignedKind::AssetManifest, b"msg");
    let bytes = crate::cbor::to_canonical_vec(&sig).unwrap();
    // Map with byte-string values: map(2) head 0xa2; first key "ed" (text) -> 0x62 6564.
    assert_eq!(bytes[0], 0xa2);
    let back: HybridSignature = crate::cbor::from_slice(&bytes).unwrap();
    assert_eq!(back, sig);
    assert!(
        sk.verifying_key()
            .verify(SignedKind::AssetManifest, b"msg", &back)
    );
}

#[test]
fn verifying_key_serde_round_trips() {
    let vk = fixed_key().verifying_key();
    let bytes = crate::cbor::to_canonical_vec(&vk).unwrap();
    let back: HybridVerifyingKey = crate::cbor::from_slice(&bytes).unwrap();
    assert_eq!(back, vk);
}

/// Ed25519 is deterministic, so a release of its crate that changed one byte here would change
/// every signature Capsule writes. Checked against another Ed25519 implementation.
#[test]
fn ed25519_half_is_pinned() {
    let sk = fixed_key();
    assert_eq!(
        hex::encode(sk.verifying_key().classical_bytes()),
        "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
    );
    let ClassicalSignature::Ed25519(ed) = sk
        .sign(SignedKind::AssetManifest, b"asset manifest bytes")
        .classical
    else {
        unreachable!("software key is Ed25519");
    };
    assert_eq!(
        hex::encode(ed),
        "53ed0acca4db62a20fc7ab086f4e41eb25f355706c472280c01461008dec4e20cae4041846b27d680e1ac33d1923ff838bf0e5af60bc629484f1322cd1af4600"
    );
}

/// Each half on its own: were the kind in one of them only, a break of the other algorithm would
/// be enough to read a signature as another object's.
#[test]
fn each_half_covers_the_kind_by_itself() {
    let sk = fixed_key();
    let vk = sk.verifying_key();
    let sig = sk.sign(SignedKind::Sidecar, b"msg");
    let ClassicalVerifyingKey::Ed25519(ed_key) = &vk.classical else {
        unreachable!("software key is Ed25519");
    };
    let ClassicalSignature::Ed25519(ed) = &sig.classical else {
        unreachable!("software key is Ed25519");
    };
    let ed = EdSignature::from_bytes(ed);
    let encoded = EncodedSignature::<MlDsa65>::try_from(sig.ml.as_slice()).unwrap();
    let ml = MlSignature::<MlDsa65>::decode(&encoded).unwrap();
    let covers = |message: &[u8]| {
        (
            ed_key.verify(message, &ed).is_ok(),
            vk.ml.verify(message, &ml).is_ok(),
        )
    };
    assert_eq!(covers(b"capsule/sidecar/v1\0msg"), (true, true));
    assert_eq!(covers(b"capsule/album-doc/v1\0msg"), (false, false));
    assert_eq!(covers(b"msg"), (false, false));
}

#[test]
fn a_signature_round_trips_through_bytes_and_one_half_is_not_one() {
    let ed = fixed_key().sign(SignedKind::Sidecar, b"signed");
    let bytes = ed.to_bytes();
    assert_eq!(bytes.len(), ED_SIG_LEN + ML_SIG_LEN);
    assert_eq!(HybridSignature::from_bytes(&bytes).expect("it reads"), ed);
    for half in [&bytes[..ED_SIG_LEN], &bytes[ED_SIG_LEN..], &[]] {
        assert!(HybridSignature::from_bytes(half).is_err());
    }
}
