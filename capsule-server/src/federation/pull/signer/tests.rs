use super::*;
use crate::federation::scheme::RequestSignature;

/// The vector `scheme`'s tests and `capsule-sdk` pin: what this server signs is what a peer
/// verifying the design doc's format reads.
const TOKEN: &str = "eyJhbGciOiJFZERTQSJ9.e30.c2lnbmF0dXJl";
const SIGNED_AT: i64 = 1_767_225_600;
const NONCE: &str = "AZQ3hW1ae6qB2vX9k0cR0w";
const HEADER_SHA256: &str = "be308a075e6b2e16b1dd284032bc25d39b6f54a70107c376a706a5ec250380d7";

/// The pinned vector's key, from its fixed seed.
fn seeded() -> OperationalKey {
    OperationalKey::from_seed(&[7; 32])
}

#[test]
fn the_header_matches_the_pinned_vector() {
    let at = Timestamp::from_second(SIGNED_AT).expect("an instant");
    let header =
        signature_header(&seeded(), "get", "/v1/blob/aaaa", TOKEN, at, NONCE).expect("signed");
    assert_eq!(
        capsule_core::crypto::hash::hash_bytes(header.as_bytes()).to_hex(),
        HEADER_SHA256
    );
}

#[test]
fn what_this_server_signs_its_own_verifier_admits() {
    let signer = OperationalKey::from_seed(&[9; 32]);
    let at = Timestamp::from_second(SIGNED_AT).expect("an instant");
    let nonce = fresh_nonce();
    let header = signature_header(&signer, "GET", "/v1/sync", TOKEN, at, &nonce).expect("signed");

    let parsed = RequestSignature::parse(&header).expect("the verifier parses it");
    assert_eq!(parsed.signed_at, SIGNED_AT);
    assert_eq!(parsed.nonce, nonce);
    let claim = RequestClaim::new("GET", "/v1/sync", TOKEN, SIGNED_AT, &nonce);
    parsed
        .verify(&claim, &signer.verifying_key())
        .expect("it verifies under the signer's public key");

    let other_path = RequestClaim::new("GET", "/v1/blob/aaaa", TOKEN, SIGNED_AT, &nonce);
    assert!(
        parsed.verify(&other_path, &signer.verifying_key()).is_err(),
        "a signature binds its path"
    );
}

#[test]
fn every_nonce_is_fresh_and_admissible() {
    let first = fresh_nonce();
    let second = fresh_nonce();
    assert_ne!(first, second);
    assert_eq!(
        first.len(),
        22,
        "sixteen bytes, the shortest the issuer accepts"
    );
    assert!(
        first
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    );
}
