use super::*;
use crate::crypto::keys::HybridSigningKey;

const SERVER: &str = "capsule.example";
const FROM: &str = "2026-12-01T00:00:00Z";

fn key(seed: u8) -> HybridSigningKey {
    HybridSigningKey::from_seed64(&[seed; 64])
}

fn first(seed: u8) -> AttestationKeyEntry {
    AttestationKeyEntry {
        key: key(seed).verifying_key(),
        active_from: "1970-01-01T00:00:00Z".to_owned(),
        succession: None,
    }
}

fn successor(signer: u8, seed: u8) -> AttestationKeyEntry {
    let public = key(seed).verifying_key();
    AttestationKeyEntry {
        succession: Some(sign_succession(&key(signer), SERVER, &public, FROM).unwrap()),
        key: public,
        active_from: FROM.to_owned(),
    }
}

fn history(keys: Vec<AttestationKeyEntry>) -> AttestationKeyHistory {
    AttestationKeyHistory {
        server_id: SERVER.to_owned(),
        keys,
    }
}

#[test]
fn a_key_follows_only_under_its_own_predecessor() {
    let good = history(vec![first(1), successor(1, 2), successor(2, 3)]);
    assert!(!good.follows(0), "the first key has no predecessor");
    assert!(good.follows(1));
    assert!(good.follows(2));
    assert!(!good.follows(3), "past the end");

    // Signed by a key that is not the one before it, by itself, or by nobody.
    assert!(!history(vec![first(1), successor(1, 2), successor(1, 3)]).follows(2));
    assert!(!history(vec![first(1), successor(9, 9)]).follows(1));
    assert!(!history(vec![first(1), first(2)]).follows(1));
}

/// Each field the contract names is under the signature.
#[test]
fn a_succession_binds_the_server_the_key_and_the_start_time() {
    let signed = successor(1, 2);

    let mut elsewhere = history(vec![first(1), signed.clone()]);
    elsewhere.server_id = "other.example".to_owned();
    assert!(!elsewhere.follows(1));

    let mut other_key = signed.clone();
    other_key.key = key(3).verifying_key();
    assert!(!history(vec![first(1), other_key]).follows(1));

    let mut other_time = signed;
    other_time.active_from = "2026-12-02T00:00:00Z".to_owned();
    assert!(!history(vec![first(1), other_time]).follows(1));
}
