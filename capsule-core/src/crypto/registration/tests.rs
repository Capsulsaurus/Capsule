use super::*;

fn key(n: u8) -> HybridSigningKey {
    HybridSigningKey::from_seed_bytes(&[n; 32], &[n + 1; 32])
}

#[test]
fn a_proof_names_its_server_and_its_address() {
    let proof = RegistrationProof::sign(&key(1), "photos.example", "a@example.test");
    assert!(proof.verify("photos.example", "a@example.test"));
    assert!(!proof.verify("other.example", "a@example.test"));
    assert!(!proof.verify("photos.example", "b@example.test"));
    // The two are separate fields: text cannot move from one to the other.
    assert!(!proof.verify("photos.examplea", "@example.test"));
}

#[test]
fn a_proof_does_not_verify_under_another_key_or_as_another_kind() {
    let mut proof = RegistrationProof::sign(&key(1), "photos.example", "a@example.test");
    let signed = signed_bytes("photos.example", "a@example.test");
    for kind in SignedKind::ALL {
        proof.signature = key(1).sign(*kind, &signed);
        assert_eq!(
            proof.verify("photos.example", "a@example.test"),
            *kind == SignedKind::Registration,
            "{kind:?}"
        );
    }
    let mut proof = RegistrationProof::sign(&key(1), "photos.example", "a@example.test");
    proof.identity_key = key(3).verifying_key();
    assert!(!proof.verify("photos.example", "a@example.test"));
}

#[test]
fn a_proof_reads_back_from_its_bytes() {
    let proof = RegistrationProof::sign(&key(1), "photos.example", "a@example.test");
    let read =
        RegistrationProof::from_bytes(&proof.identity_key.to_bytes(), &proof.signature.to_bytes())
            .expect("the bytes read");
    assert_eq!(read, proof);
    RegistrationProof::from_bytes(b"short", &proof.signature.to_bytes())
        .expect_err("a truncated key is refused");
}
