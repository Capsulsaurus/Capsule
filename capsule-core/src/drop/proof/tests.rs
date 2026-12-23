use super::*;

const VERIFIER: [u8; 32] = [0x11; 32];
const LINK: [u8; OPAQUE_ID_LEN] = [0x22; OPAQUE_ID_LEN];

/// The bytes are a contract between the browser and the server, pinned by one vector that both
/// read and that neither's code computed.
#[test]
fn the_proof_is_the_pinned_vector() {
    let v: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/vectors/drop-proof.json")).unwrap();
    let bytes = |field: &str| hex::decode(v[field].as_str().unwrap()).unwrap();
    let cost = |field: &str| u32::try_from(v[field].as_u64().unwrap()).unwrap();
    let gate = crate::drop::PassphraseVerifier::with_salt(
        v["passphrase"].as_str().unwrap(),
        bytes("salt_hex").try_into().unwrap(),
        crate::crypto::primitives::Argon2Params {
            mem_kib: cost("mem_kib"),
            t_cost: cost("t_cost"),
            p_cost: cost("p_cost"),
        },
    )
    .unwrap();
    assert_eq!(gate.verifier.to_vec(), bytes("verifier_hex"));

    let proof = PassphraseProof::with_nonce(
        &gate.verifier,
        &bytes("opaque_id").try_into().unwrap(),
        v["sent_at"].as_u64().unwrap(),
        bytes("nonce_hex").try_into().unwrap(),
    );
    assert_eq!(proof.mac.to_vec(), bytes("mac_hex"));
}

#[test]
fn a_proof_verifies_for_its_verifier_and_its_link_only() {
    let proof = PassphraseProof::new(&VERIFIER, &LINK, 1_800_000_000);
    assert!(proof.verify(&VERIFIER, &LINK));
    assert!(!proof.verify(&[0x12; 32], &LINK), "another passphrase");
    assert!(
        !proof.verify(&VERIFIER, &[0x23; OPAQUE_ID_LEN]),
        "another link"
    );
    for altered in [
        PassphraseProof {
            sent_at: proof.sent_at + 1,
            ..proof.clone()
        },
        PassphraseProof {
            nonce: [0; 16],
            ..proof.clone()
        },
        PassphraseProof {
            mac: [0; 32],
            ..proof.clone()
        },
    ] {
        assert!(!altered.verify(&VERIFIER, &LINK));
    }
    assert_ne!(
        proof,
        PassphraseProof::new(&VERIFIER, &LINK, 1_800_000_000),
        "a fresh nonce each time"
    );
}
