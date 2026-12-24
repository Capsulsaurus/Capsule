use std::sync::Arc;

use uuid::Uuid;

use super::*;
use crate::ambient::testing::TestIds;
use crate::crypto::keys::{DekKeypair, MockP256KeyAgreement, P256HybridDek};
use crate::enrollment::{ENROLLMENT_NONCE_LEN, EnrollmentPayload};

/// Account A, a new device's encryption key, and what each side advertised.
fn ceremony(dek: DeviceDek) -> (Account, DeviceDek, InitiatorKeys, EnrolleeKeys) {
    let account = Account::create(TestIds::new(301).ids());
    let initiator = InitiatorKeys {
        user_id: account.user_id,
        user_ik_public: account.user_ik.verifying_key(),
        device_id: account.device.device_id,
        dsk_public: account.device.dsk.verifying_key(),
        nonce: [1; ENROLLMENT_NONCE_LEN],
    };
    let other = Account::create(TestIds::new(302).ids());
    let enrollee = EnrolleeKeys {
        device_id: other.device.device_id,
        dsk_public: other.device.dsk.verifying_key(),
        dek_public: DekPublic(dek.public_bytes()),
        nonce: [2; ENROLLMENT_NONCE_LEN],
    };
    (account, dek, initiator, enrollee)
}

fn software() -> DeviceDek {
    DeviceDek::Software(DekKeypair::generate())
}

/// Carry `sealed` as the relay does.
fn relay(sealed: &SealedKeys) -> SealedKeys {
    let sent = EnrollmentPayload::Keys(sealed.clone()).encode().unwrap();
    match EnrollmentPayload::decode(&sent).unwrap() {
        EnrollmentPayload::Keys(keys) => keys,
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_new_device_opens_the_accounts_keys_with_either_kind_of_device_key() {
    let element = Arc::new(MockP256KeyAgreement::new([7; 32], false));
    let hardware = P256HybridDek::enroll(element, "dek".into(), &[9; 32]).unwrap();
    for (dek, kem) in [
        (software(), TransferKem::XWing),
        (DeviceDek::Hardware(hardware), TransferKem::Mlkem768P256),
    ] {
        let (account, dek, initiator, enrollee) = ceremony(dek);
        let sealed = SealedKeys::seal(&account.keys(), &initiator, &enrollee).unwrap();
        assert_eq!(sealed.kem, kem);
        let opened = relay(&sealed).open(&dek, &initiator, &enrollee).unwrap();
        assert_eq!(opened.master.as_bytes(), account.master.as_bytes());
        assert_eq!(opened.identity.default_album, account.default_album);
        assert_eq!(
            opened.identity.key.verifying_key(),
            account.user_ik.verifying_key()
        );
    }
}

/// Everything the two devices compared is part of the seal.
#[test]
fn keys_sealed_in_one_ceremony_open_in_no_other() {
    let (account, dek, initiator, enrollee) = ceremony(software());
    let sealed = SealedKeys::seal(&account.keys(), &initiator, &enrollee).unwrap();
    let mut others = Vec::new();
    let mut a = initiator.clone();
    a.nonce = [3; ENROLLMENT_NONCE_LEN];
    others.push((a, enrollee.clone()));
    let mut a = initiator.clone();
    a.device_id = Uuid::from_u128(9);
    others.push((a, enrollee.clone()));
    let mut b = enrollee.clone();
    b.nonce = [3; ENROLLMENT_NONCE_LEN];
    others.push((initiator.clone(), b));
    let mut b = enrollee.clone();
    b.device_id = Uuid::from_u128(9);
    others.push((initiator.clone(), b));
    for (a, b) in &others {
        assert!(matches!(sealed.open(&dek, a, b), Err(CryptoError::Auth(_))));
    }
    assert!(matches!(
        sealed.open(&software(), &initiator, &enrollee),
        Err(CryptoError::Auth(_))
    ));
    let mut altered = sealed;
    let last = altered.sealed.len() - 1;
    altered.sealed[last] ^= 1;
    assert!(altered.open(&dek, &initiator, &enrollee).is_err());
}

/// A relay cannot talk either side into something older or unknown.
#[test]
fn an_unknown_suite_or_kem_is_refused_and_never_taken_for_another() {
    let (account, dek, initiator, enrollee) = ceremony(software());
    let sealed = SealedKeys::seal(&account.keys(), &initiator, &enrollee).unwrap();

    let mut suite = sealed.clone();
    suite.suite = 2;
    assert!(matches!(
        suite.open(&dek, &initiator, &enrollee),
        Err(CryptoError::UnknownSuite(2))
    ));
    let mut kem = sealed.clone();
    kem.kem = TransferKem::Mlkem768P256;
    assert!(matches!(
        kem.open(&dek, &initiator, &enrollee),
        Err(CryptoError::Malformed(_))
    ));
    let bytes = cbor::to_canonical_vec(&sealed).unwrap();
    let mut value: ciborium::Value = cbor::from_slice(&bytes).unwrap();
    for (key, value) in value.as_map_mut().unwrap() {
        if key.as_text() == Some("kem") {
            *value = "x25519".into();
        }
    }
    let unknown = cbor::to_canonical_vec(&value).unwrap();
    assert!(cbor::from_slice::<SealedKeys>(&unknown).is_err());
}

/// The seal does not say who made it. The identity key the safety code covered does.
#[test]
fn keys_of_another_account_are_refused_on_both_sides() {
    let (_, dek, initiator, enrollee) = ceremony(software());
    let mallory = Account::create(TestIds::new(303).ids());
    assert!(matches!(
        SealedKeys::seal(&mallory.keys(), &initiator, &enrollee),
        Err(CryptoError::Key(_))
    ));

    // Somebody who knows all that was said, and seals keys of their own.
    let (kem_ct, shared) = enrollee.dek_public.encapsulate().unwrap();
    let bundle = KeyBundle {
        master_key: mallory.master.as_bytes().to_vec(),
        sealed_identity: mallory.keys().sealed_identity(initiator.user_id),
    };
    let kem = TransferKem::XWing;
    let key = transfer_key(&shared, kem, &kem_ct, &initiator, &enrollee);
    let forged = SealedKeys {
        suite: CRYPTO_SUITE_ID,
        kem,
        sealed: seal_key_envelope(&key, &cbor::to_canonical_vec(&bundle).unwrap()),
        kem_ct,
    };
    assert!(matches!(
        forged.open(&dek, &initiator, &enrollee),
        Err(CryptoError::Auth(_))
    ));
}
