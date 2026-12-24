use super::*;

const FROM: Uuid = Uuid::from_u128(1);
const TO: Uuid = Uuid::from_u128(2);

#[test]
fn a_proof_names_its_server_both_ids_and_their_direction() {
    let key = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let proof = AccountIdProof::sign(&key, "photos.example", FROM, TO);
    let read =
        AccountIdProof::from_bytes(&proof.identity_key.to_bytes(), &proof.signature.to_bytes())
            .expect("reads back");
    assert!(read.verify("photos.example", FROM, TO));
    assert!(!read.verify("other.example", FROM, TO));
    assert!(!read.verify("photos.example", TO, FROM));
    assert!(!read.verify("photos.example", FROM, Uuid::from_u128(3)));
    assert!(!read.verify("photos.example", Uuid::from_u128(3), TO));
}
