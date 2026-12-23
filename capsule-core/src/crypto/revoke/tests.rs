use super::*;
use crate::crypto::keys::HybridSigningKey;

#[test]
fn a_proof_verifies_for_its_own_challenge_and_no_other() {
    let ik = HybridSigningKey::generate();
    let signature = sign_revoke_all_proof(&ik, "challenge-one");

    assert!(verify_revoke_all_proof(
        &ik.verifying_key(),
        "challenge-one",
        &signature
    ));
    assert!(
        !verify_revoke_all_proof(&ik.verifying_key(), "challenge-two", &signature),
        "a proof must not be replayable against a different challenge"
    );
}

#[test]
fn a_proof_does_not_verify_under_another_key() {
    let ik = HybridSigningKey::generate();
    let other = HybridSigningKey::generate();
    let signature = sign_revoke_all_proof(&ik, "challenge");

    assert!(!verify_revoke_all_proof(
        &other.verifying_key(),
        "challenge",
        &signature
    ));
}

#[test]
fn a_challenge_signed_as_another_kind_is_not_a_proof() {
    let ik = HybridSigningKey::generate();
    for kind in SignedKind::ALL {
        let signature = ik.sign(*kind, b"challenge");
        assert_eq!(
            verify_revoke_all_proof(&ik.verifying_key(), "challenge", &signature),
            *kind == SignedKind::RevokeAll,
            "{kind:?}"
        );
    }
}
