use super::*;
use crate::crypto::keys::{DeviceEntry, DirectoryCore, HybridSigningKey};

fn key(seed: u8) -> HybridSigningKey {
    HybridSigningKey::from_seed_bytes(&[seed; 32], &[seed + 100; 32])
}

fn entry(id: u128, seed: u8, revoked: bool) -> DeviceEntry {
    DeviceEntry {
        device_id: Uuid::from_u128(id),
        dsk_public: key(seed).verifying_key(),
        dek_public: None,
        added_at: "2026-05-30T00:00:00Z".into(),
        revoked_at: revoked.then(|| "2026-05-31T00:00:00Z".into()),
        unknown: Default::default(),
    }
}

/// Device 1 signs with key 1, device 2 with key 2, and device 3 is revoked.
fn directory() -> DeviceDirectory {
    DirectoryCore {
        user_id: Uuid::from_u128(9),
        directory_version: 1,
        updated_at: "2026-05-31T00:00:00Z".into(),
        devices: vec![entry(1, 1, false), entry(2, 2, false), entry(3, 3, true)],
        recovery: None,
        unknown: Default::default(),
    }
    .sign(&key(50))
}

fn registration() -> Registration {
    Registration {
        hand_off_id: Uuid::from_u128(0xF),
        asset_id: Uuid::from_u128(0xA),
        origin_device: Uuid::from_u128(1),
        courier_device: Uuid::from_u128(2),
        address: Hash32([7; 32]),
        members: vec![Hash32([1; 32]), Hash32([2; 32])],
        start_within_secs: 60,
        liveness_secs: 60,
    }
}

#[test]
fn a_statement_reads_back_and_verifies_under_its_signers_key() {
    let signed = Signed::new(registration(), &key(1)).unwrap();
    let read = Signed::<Registration>::decode(&signed.encode()).unwrap();
    assert_eq!(read, signed);
    assert_eq!(read.verify(&directory()), Ok(()));
}

#[test]
fn only_the_live_device_a_statement_names_can_sign_it() {
    let forged = Signed::new(registration(), &key(2)).unwrap();
    assert_eq!(
        forged.verify(&directory()),
        Err(StatementError::BadSignature)
    );

    for device in [3, 4] {
        let mut statement = registration();
        statement.origin_device = Uuid::from_u128(device);
        let signed = Signed::new(statement, &key(3)).unwrap();
        assert_eq!(
            signed.verify(&directory()),
            Err(StatementError::SignerNotLive)
        );
    }

    let mut altered = Signed::new(registration(), &key(1)).unwrap();
    altered.statement.courier_device = Uuid::from_u128(3);
    assert_eq!(
        altered.verify(&directory()),
        Err(StatementError::BadSignature)
    );
}

#[test]
fn a_registration_out_of_range_is_not_read() {
    let alter: [fn(&mut Registration); 7] = [
        |r| r.members.clear(),
        |r| r.members.push(r.members[0]),
        |r| r.members = (0..=MAX_MEMBERS).map(|n| hash(n as u64)).collect(),
        |r| r.courier_device = r.origin_device,
        |r| r.start_within_secs = 0,
        |r| r.liveness_secs = 0,
        |r| r.liveness_secs = MAX_WINDOW_SECS + 1,
    ];
    for (case, alter) in alter.iter().enumerate() {
        let mut statement = registration();
        alter(&mut statement);
        let bytes = Signed::new(statement, &key(1)).unwrap().encode();
        assert_eq!(
            Signed::<Registration>::decode(&bytes),
            Err(StatementError::Malformed),
            "case {case}"
        );
    }
}

#[test]
fn the_largest_registration_fits() {
    let mut statement = registration();
    statement.members = (0..MAX_MEMBERS).map(|n| hash(n as u64)).collect();
    let bytes = Signed::new(statement, &key(1)).unwrap().encode();
    assert!(
        Signed::<Registration>::decode(&bytes).is_ok(),
        "{}",
        bytes.len()
    );
}

#[test]
fn trailing_bytes_and_another_statement_are_not_read() {
    let mut bytes = Signed::new(registration(), &key(1)).unwrap().encode();
    assert_eq!(
        Signed::<Withdrawal>::decode(&bytes),
        Err(StatementError::Malformed)
    );
    bytes.push(0);
    assert_eq!(
        Signed::<Registration>::decode(&bytes),
        Err(StatementError::Malformed)
    );
}

fn hash(n: u64) -> Hash32 {
    crate::crypto::hash::hash_bytes(&n.to_be_bytes())
}
