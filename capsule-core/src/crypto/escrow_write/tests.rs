use std::collections::BTreeMap;

use super::*;
use crate::crypto::keys::{DeviceEntry, DirectoryCore};
use crate::crypto::primitives::Argon2Params;

const USER: Uuid = Uuid::from_u128(0xA1);
const ALBUM: Uuid = Uuid::from_u128(0xB1);
const DEVICE: Uuid = Uuid::from_u128(0xD1);

fn key(n: u8) -> HybridSigningKey {
    HybridSigningKey::from_seed_bytes(&[n; 32], &[n + 1; 32])
}

fn blobs() -> RootBlobs {
    RootBlobs {
        wrapped_master: b"wrapped".to_vec(),
        sealed_identity: b"sealed".to_vec(),
    }
}

fn recovery() -> (HybridSigningKey, RecoveryAnchor) {
    let cheap = Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    RecoveryAnchor::mint(b"secret", cheap, USER).unwrap()
}

fn root() -> (RootEscrow, HybridSigningKey) {
    let (secret_key, anchor) = recovery();
    let ik = key(1);
    let escrow = RootEscrow::sign(
        blobs(),
        USER,
        3,
        anchor,
        &secret_key,
        RootAuthority::Identity,
        &ik,
    );
    (escrow, ik)
}

#[test]
fn a_root_write_verifies_and_survives_its_encoding() {
    let (escrow, ik) = root();
    let back = RootEscrow::from_bytes(&escrow.to_bytes()).unwrap();
    assert_eq!(back, escrow);
    assert_eq!(back.generation(), 3);
    assert!(back.verify(USER, &ik.verifying_key()));
    assert!(back.confirmed(USER));
    assert!(!back.verify(USER, &key(3).verifying_key()));
    assert!(!back.verify(Uuid::from_u128(2), &ik.verifying_key()));
}

#[test]
fn every_field_of_a_root_write_is_signed() {
    let (escrow, ik) = root();
    let broken = |change: &dyn Fn(&mut RootEscrow)| {
        let mut escrow = escrow.clone();
        change(&mut escrow);
        !escrow.verify(USER, &ik.verifying_key()) && !escrow.confirmed(USER)
    };
    fn write(escrow: &mut RootEscrow) -> &mut RootWrite {
        escrow.write.as_mut().unwrap()
    }
    assert!(broken(&|e| e.blobs.wrapped_master.push(0)));
    assert!(broken(&|e| e.blobs.sealed_identity.push(0)));
    // The two blobs are separate fields: bytes cannot move from one to the other.
    assert!(broken(&|e| {
        e.blobs.wrapped_master = b"wrappeds".to_vec();
        e.blobs.sealed_identity = b"ealed".to_vec();
    }));
    assert!(broken(&|e| write(e).generation += 1));
    assert!(broken(&|e| write(e).authority = RootAuthority::Recovery));
    assert!(broken(&|e| write(e).recovery.salt[0] ^= 1));
    assert!(broken(&|e| write(e).recovery.t_cost += 1));
    assert!(broken(&|e| write(e).recovery.key = key(5).verifying_key()));
    assert!(broken(&|e| e.write = None));
}

/// A store must come from somebody who knew the secret the blobs are wrapped under, so an
/// identity key cannot confirm a recovery key it does not have.
#[test]
fn an_identity_key_cannot_confirm_for_the_recovery_key() {
    let (_, anchor) = recovery();
    let ik = key(1);
    let escrow = RootEscrow::sign(blobs(), USER, 1, anchor, &ik, RootAuthority::Identity, &ik);
    assert!(!escrow.confirmed(USER));
    assert!(!escrow.verify(USER, &ik.verifying_key()));
}

fn directory(revoked: bool) -> DeviceDirectory {
    DirectoryCore {
        user_id: USER,
        directory_version: 1,
        updated_at: "2026-01-01T00:00:00Z".into(),
        devices: vec![DeviceEntry {
            device_id: DEVICE,
            dsk_public: key(7).verifying_key(),
            dek_public: None,
            added_at: "2026-01-01T00:00:00Z".into(),
            revoked_at: revoked.then(|| "2026-01-02T00:00:00Z".into()),
            unknown: BTreeMap::new(),
        }],
        recovery: None,
        unknown: BTreeMap::new(),
    }
    .sign(&key(1))
}

fn album() -> AlbumEscrow {
    let author = Author {
        user_id: USER,
        device_id: DEVICE,
    };
    AlbumEscrow::sign(b"keys".to_vec(), ALBUM, 2, &author, &key(7)).unwrap()
}

#[test]
fn an_album_write_verifies_under_a_listed_unrevoked_device() {
    let escrow = AlbumEscrow::from_bytes(&album().to_bytes()).unwrap();
    assert!(escrow.verify(ALBUM, &directory(false)));
    assert!(!escrow.verify(ALBUM, &directory(true)));
    let mut unlisted = escrow.clone();
    unlisted.device_id = Uuid::from_u128(9);
    assert!(!unlisted.verify(ALBUM, &directory(false)));
}

#[test]
fn an_album_write_does_not_carry_to_another_slot_generation_or_blob() {
    let escrow = album();
    assert!(!escrow.verify(Uuid::from_u128(9), &directory(false)));
    let mut next = escrow.clone();
    next.generation += 1;
    assert!(!next.verify(ALBUM, &directory(false)));
    let mut other = escrow;
    other.sealed.push(0);
    assert!(!other.verify(ALBUM, &directory(false)));
}

/// A slot moves on by one. An empty one may have been lost, so it takes what it held, but nothing
/// so high that the owner has no next number.
#[test]
fn a_generation_follows_the_slot_and_never_runs_out() {
    for first in [1, 7, MAX_FIRST_GENERATION] {
        assert!(follows(0, first));
    }
    for never in [0, MAX_FIRST_GENERATION + 1, u64::MAX] {
        assert!(!follows(0, never));
    }
    assert!(follows(5, 6));
    for not_next in [0, 4, 5, 7] {
        assert!(!follows(5, not_next));
    }
    assert!(!follows(u64::MAX, 0));

    assert_eq!(
        next_generation(5, 90),
        6,
        "a held slot counts on from itself"
    );
    assert_eq!(next_generation(0, 0), 1);
    assert_eq!(next_generation(0, 6), 7);
    for seen in [MAX_FIRST_GENERATION, u64::MAX] {
        assert!(follows(0, next_generation(0, seen)));
    }
}
