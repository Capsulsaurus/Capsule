use super::*;

fn core(user_id: Uuid) -> RevocationCore {
    RevocationCore {
        user_id,
        revoked_at: "2026-01-01T00:00:00Z".to_owned(),
    }
}

#[test]
fn a_certificate_ends_the_account_it_names_under_its_own_key_only() {
    let (alice, bob) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let (key, other) = (HybridSigningKey::generate(), HybridSigningKey::generate());
    let signed = core(alice).sign(&key);
    assert!(signed.verify(alice, &key.verifying_key()));
    assert!(!signed.verify(bob, &key.verifying_key()));
    assert!(!signed.verify(alice, &other.verifying_key()));

    let mut altered = signed;
    altered.core.revoked_at = "2027-01-01T00:00:00Z".to_owned();
    assert!(!altered.verify(alice, &key.verifying_key()));
}

#[test]
fn a_certificate_survives_its_encoding() {
    let key = HybridSigningKey::generate();
    let signed = core(Uuid::from_u128(1)).sign(&key);
    let bytes = cbor::to_canonical_vec(&signed).unwrap();
    assert_eq!(
        cbor::from_slice::<AccountRevocation>(&bytes).unwrap(),
        signed
    );
}
