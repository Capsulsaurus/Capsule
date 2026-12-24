use super::*;
use crate::crypto::keys::HybridSigningKey;

fn key(seed: u8) -> HybridVerifyingKey {
    HybridSigningKey::from_seed_bytes(&[seed; 32], &[seed ^ 0xFF; 32]).verifying_key()
}

const A: Uuid = Uuid::from_u128(1);
const B: Uuid = Uuid::from_u128(2);

#[test]
fn both_people_see_the_same_number_in_one_shape() {
    let (a, b) = (key(1), key(2));
    let number = safety_number((A, &a), (B, &b));
    assert_eq!(number, safety_number((B, &b), (A, &a)));
    let groups: Vec<_> = number.split(' ').collect();
    assert_eq!(groups.len(), 12);
    for group in groups {
        assert_eq!(group.len(), SAFETY_NUMBER_GROUP);
        assert!(group.bytes().all(|digit| digit.is_ascii_digit()));
    }
}

#[test]
fn another_key_or_account_on_either_side_changes_every_time() {
    let (a, b, m) = (key(1), key(2), key(3));
    let number = safety_number((A, &a), (B, &b));
    for other in [
        safety_number((A, &m), (B, &b)),
        safety_number((A, &a), (B, &m)),
        // The same two keys, each under the other's name.
        safety_number((A, &b), (B, &a)),
        safety_number((A, &a), (Uuid::from_u128(3), &b)),
    ] {
        assert_ne!(number, other);
    }
}

/// People compare across versions of Capsule, so the derivation cannot change quietly.
#[test]
fn the_number_is_pinned() {
    assert_eq!(
        safety_number((A, &key(1)), (B, &key(2))),
        "67205 99786 98020 58069 14878 63881 33672 21744 41117 71025 28595 49035"
    );
}
