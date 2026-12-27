use capsule_core::crypto::escrow_write::{MAX_FIRST_GENERATION, RootBlobs};
use capsule_core::crypto::keys::HybridSigningKey;
use capsule_core::crypto::primitives::Argon2Params;

use super::*;
use crate::escrow::PendingRoot;
use crate::store::UserId;

const USER: Uuid = Uuid::from_u128(0xA1);
const NOW: Timestamp = Timestamp::UNIX_EPOCH;

/// A recovery secret's key and anchor.
struct Secret(HybridSigningKey, RecoveryAnchor);

fn secret(text: &[u8]) -> Secret {
    let cheap = Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let (key, anchor) = RecoveryAnchor::mint(text, cheap, USER).expect("derives");
    Secret(key, anchor)
}

fn write(
    generation: u64,
    new: &Secret,
    authority: RootAuthority,
    by: &HybridSigningKey,
) -> RootEscrow {
    let blobs = RootBlobs {
        wrapped_master: vec![1],
        sealed_identity: vec![2],
    };
    RootEscrow::sign(
        blobs,
        USER,
        generation,
        new.1.clone(),
        &new.0,
        authority,
        by,
    )
}

fn slot(escrow: &RootEscrow) -> RootSlot {
    RootSlot {
        current: RootRecord {
            user_id: UserId::new(USER.to_string()),
            escrow: escrow.to_bytes(),
            generation: escrow.generation(),
            stored_at: NOW,
        },
        pending: None,
    }
}

fn judge(
    escrow: &RootEscrow,
    slot: Option<&RootSlot>,
    identity: &HybridSigningKey,
) -> Result<Option<Timestamp>, RootReject> {
    judge_root(
        escrow,
        USER,
        slot,
        Some(&identity.verifying_key()),
        None,
        NOW,
    )
}

use RootAuthority::{Identity, Recovery};

#[test]
fn a_first_escrow_needs_the_identity_key_and_waits_for_nothing() {
    let (ik, new) = (HybridSigningKey::generate(), secret(b"one"));
    let first = write(1, &new, Identity, &ik);
    assert_eq!(judge(&first, None, &ik), Ok(None));
    // A recovery key nobody pinned authorizes nothing, and neither does a stranger's identity.
    let itself = write(1, &new, Recovery, &new.0);
    assert_eq!(judge(&itself, None, &ik), Err(RootReject::Unproven));
    let stranger = HybridSigningKey::generate();
    let other = write(1, &new, Identity, &stranger);
    assert_eq!(judge(&other, None, &ik), Err(RootReject::Unproven));
    assert_eq!(
        judge_root(&first, USER, None, None, None, NOW),
        Err(RootReject::Unproven),
        "an account with no directory has no key to sign with"
    );
}

#[test]
fn an_unsigned_or_foreign_escrow_is_refused() {
    let (ik, new) = (HybridSigningKey::generate(), secret(b"one"));
    let mut bare = write(1, &new, Identity, &ik);
    bare.write = None;
    assert_eq!(judge(&bare, None, &ik), Err(RootReject::Unproven));
    let mine = write(1, &new, Identity, &ik);
    assert_eq!(
        judge_root(
            &mine,
            Uuid::from_u128(9),
            None,
            Some(&ik.verifying_key()),
            None,
            NOW
        ),
        Err(RootReject::Unproven)
    );
}

#[test]
fn the_old_secret_replaces_at_once_and_a_device_alone_waits() {
    let ik = HybridSigningKey::generate();
    let (old, new) = (secret(b"old"), secret(b"new"));
    let held = slot(&write(4, &old, Identity, &ik));
    let owner = write(5, &new, Recovery, &old.0);
    assert_eq!(judge(&owner, Some(&held), &ik), Ok(None));
    // The thief's case, and the owner's who lost the secret: the server cannot tell them apart.
    let device = write(5, &new, Identity, &ik);
    assert_eq!(
        judge(&device, Some(&held), &ik),
        Ok(Some(NOW + ESCROW_LOCK))
    );
    // Saying "recovery" while signing with the identity key does not skip the wait.
    let posing = write(5, &new, Recovery, &ik);
    assert_eq!(judge(&posing, Some(&held), &ik), Err(RootReject::Unproven));
}

#[test]
fn a_change_that_waits_does_not_lend_its_key_before_its_time() {
    let ik = HybridSigningKey::generate();
    let (owner, thief) = (secret(b"owner"), secret(b"thief"));
    let mut held = slot(&write(1, &owner, Identity, &ik));
    held.pending = Some(PendingRoot {
        record: slot(&write(2, &thief, Identity, &ik)).current,
        effective_at: NOW + ESCROW_LOCK,
    });
    let hurry = write(2, &thief, Recovery, &thief.0);
    assert_eq!(judge(&hurry, Some(&held), &ik), Err(RootReject::Unproven));
    let cancel = write(2, &owner, Recovery, &owner.0);
    assert_eq!(judge(&cancel, Some(&held), &ik), Ok(None));
    // Once the wait is over the new key is the one in force, and the old one is not.
    let settled = held.settle(NOW + ESCROW_LOCK);
    let late = write(3, &owner, Recovery, &owner.0);
    assert_eq!(judge(&late, Some(&settled), &ik), Err(RootReject::Unproven));
}

#[test]
fn a_generation_that_is_not_the_next_is_a_conflict_before_anything_else() {
    let (ik, new) = (HybridSigningKey::generate(), secret(b"one"));
    let held = slot(&write(3, &new, Identity, &ik));
    for generation in [0, 1, 3, 5] {
        let stale = write(generation, &new, Recovery, &new.0);
        assert_eq!(
            judge(&stale, Some(&held), &ik),
            Err(RootReject::Conflict { at: 3 })
        );
    }
}

#[test]
fn an_escrow_from_before_signing_is_replaced_at_once_by_the_identity_key() {
    let (ik, new) = (HybridSigningKey::generate(), secret(b"one"));
    let mut bare = write(0, &new, Identity, &ik);
    bare.write = None;
    let held = slot(&bare);
    assert_eq!(
        judge(&write(1, &new, Identity, &ik), Some(&held), &ik),
        Ok(None)
    );
}

/// The server lost the slot. A copy fills it at any generation, a newer copy moves an older one
/// that came back first forward, and nothing moves it back. Only the recovery key the directory
/// names can do any of it, and never over another key.
#[test]
fn a_lost_escrow_is_taken_back_from_a_copy_and_only_moves_forward() {
    let ik = HybridSigningKey::generate();
    let (old, new) = (secret(b"old"), secret(b"new"));
    let copy = |generation| write(generation, &new, Recovery, &old.0);
    let judged = |escrow: &RootEscrow, slot: Option<&RootSlot>, named: Option<&Secret>| {
        judge_root(
            escrow,
            USER,
            slot,
            Some(&ik.verifying_key()),
            named.map(|named| &named.1),
            NOW,
        )
    };
    assert_eq!(judged(&copy(7), None, Some(&new)), Ok(None));
    for named in [None, Some(&old)] {
        assert_eq!(judged(&copy(7), None, named), Err(RootReject::Unproven));
    }
    let mut forged = copy(7);
    forged.blobs.sealed_identity = vec![9];
    let refused = judged(&forged, None, Some(&new));
    assert_eq!(refused, Err(RootReject::Unproven));

    let held = slot(&copy(5));
    assert_eq!(judged(&copy(7), Some(&held), Some(&new)), Ok(None));
    for generation in [0, 4, 5] {
        assert_eq!(
            judged(&copy(generation), Some(&held), Some(&new)),
            Err(RootReject::Conflict { at: 5 })
        );
    }
    // The secret was replaced since, and the directory does not say so yet.
    let replaced = slot(&write(2, &old, Identity, &ik));
    assert_eq!(
        judged(&copy(7), Some(&replaced), Some(&new)),
        Err(RootReject::Conflict { at: 2 })
    );
}

/// The slot is empty, or holds an escrow from before stores were signed, and the directory names a
/// recovery key. An old escrow is genuine and still refused, as is any new secret the identity key
/// alone signs, and the owner's copy is then taken.
#[test]
fn a_lost_slot_takes_no_escrow_under_a_key_the_directory_does_not_name() {
    let ik = HybridSigningKey::generate();
    let (old, now) = (secret(b"old"), secret(b"now"));
    let mut bare = write(0, &old, Identity, &ik);
    bare.write = None;
    let bare = slot(&bare);
    let judged = |escrow: &RootEscrow, held: Option<&RootSlot>, named: Option<&Secret>| {
        judge_root(
            escrow,
            USER,
            held,
            Some(&ik.verifying_key()),
            named.map(|named| &named.1),
            NOW,
        )
    };
    for held in [None, Some(&bare)] {
        for generation in [1, 9] {
            let replayed = write(generation, &old, Identity, &ik);
            assert_eq!(
                judged(&replayed, held, Some(&now)),
                Err(RootReject::NotNamed)
            );
            assert_eq!(judged(&replayed, held, None), Ok(None), "a first setup");
        }
        let copy = write(2, &now, Recovery, &old.0);
        assert_eq!(judged(&copy, held, Some(&now)), Ok(None));
    }
}

/// The writer who knows what the slot held goes on from there, and cannot leave the owner without
/// a next generation.
#[test]
fn a_first_escrow_after_a_loss_may_start_above_one() {
    let (ik, new) = (HybridSigningKey::generate(), secret(b"one"));
    let at = |generation| judge(&write(generation, &new, Identity, &ik), None, &ik);
    assert_eq!(at(9), Ok(None));
    assert_eq!(at(MAX_FIRST_GENERATION), Ok(None));
    for generation in [0, MAX_FIRST_GENERATION + 1, u64::MAX] {
        assert_eq!(at(generation), Err(RootReject::Conflict { at: 0 }));
    }
    let last = slot(&write(u64::MAX, &new, Identity, &ik));
    assert!(judge(&write(0, &new, Identity, &ik), Some(&last), &ik).is_err());
}
