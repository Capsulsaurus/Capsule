use std::collections::BTreeMap;

use capsule_core::crypto::keys::{DirectoryCore, HybridSigningKey};
use capsule_core::crypto::recovery_key::{ChangedKey, DirectoryRecovery, KeyChange};
use jiff::Timestamp;
use uuid::Uuid;

use super::*;
use crate::store::UserId;

const USER: Uuid = Uuid::from_u128(0xA1);

fn anchor(key: &HybridSigningKey) -> RecoveryAnchor {
    RecoveryAnchor {
        key: key.verifying_key(),
        salt: [7; 32],
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    }
}

fn directory(
    version: u64,
    recovery: Option<&HybridSigningKey>,
    changes: Vec<KeyChange>,
    signer: &HybridSigningKey,
) -> DeviceDirectory {
    DirectoryCore {
        user_id: USER,
        directory_version: version,
        updated_at: "2026-01-01T00:00:00Z".into(),
        devices: Vec::new(),
        recovery: recovery.map(|key| DirectoryRecovery {
            anchor: anchor(key),
            changes,
        }),
        unknown: BTreeMap::new(),
    }
    .sign(signer)
}

fn published(directory: &DeviceDirectory, key: &HybridSigningKey) -> PublishedDirectory {
    PublishedDirectory {
        revoked: None,
        user_id: UserId::new(USER.to_string()),
        directory_version: directory.core.directory_version,
        document: capsule_core::cbor::to_canonical_vec(directory).expect("encodes"),
        identity_key: key.verifying_key().to_bytes(),
        published_at: Timestamp::UNIX_EPOCH,
    }
}

fn rotation(by: &HybridSigningKey, from: &HybridSigningKey, to: &HybridSigningKey) -> KeyChange {
    KeyChange::sign(
        by,
        USER,
        ChangedKey::Identity,
        from.verifying_key(),
        to.verifying_key(),
        2,
    )
}

fn judged(
    stored: Option<&PublishedDirectory>,
    in_force: Option<&HybridSigningKey>,
    next: &DeviceDirectory,
    key: &HybridSigningKey,
) -> Result<Option<Succession>, NotASuccessor> {
    judge(
        stored,
        in_force.map(anchor).as_ref(),
        next,
        &key.verifying_key().to_bytes(),
    )
}

#[test]
fn the_recovery_key_enters_the_directory_only_as_the_one_in_force() {
    let (ik, r, other) = (
        HybridSigningKey::generate(),
        HybridSigningKey::generate(),
        HybridSigningKey::generate(),
    );
    assert_eq!(
        judged(None, None, &directory(1, None, vec![], &ik), &ik),
        Ok(None)
    );
    let named = directory(2, Some(&r), vec![], &ik);
    assert_eq!(
        judged(None, Some(&other), &named, &ik),
        Err(NotASuccessor::Recovery)
    );
    let before = published(&directory(1, None, vec![], &ik), &ik);
    assert!(judged(Some(&before), Some(&r), &named, &ik).is_ok());
    assert_eq!(
        judged(Some(&before), Some(&other), &named, &ik),
        Err(NotASuccessor::Recovery)
    );
}

/// A server that lost the account has neither its directory nor its escrow. The directory comes
/// first and names the key the escrow is then proven under. Over a directory that names none it is
/// no first one, and waits for the escrow.
#[test]
fn a_first_directory_over_no_escrow_brings_its_recovery_key() {
    let (ik, r) = (HybridSigningKey::generate(), HybridSigningKey::generate());
    let named = directory(9, Some(&r), vec![], &ik);
    assert_eq!(judged(None, None, &named, &ik), Ok(None));
    let before = published(&directory(1, None, vec![], &ik), &ik);
    assert_eq!(
        judged(Some(&before), None, &named, &ik),
        Err(NotASuccessor::Recovery)
    );
}

/// What a thief with the identity key would do first: publish a directory that no longer names
/// the key that can take the account back.
#[test]
fn a_directory_does_not_drop_its_recovery_key() {
    let (ik, r) = (HybridSigningKey::generate(), HybridSigningKey::generate());
    let before = published(&directory(1, Some(&r), vec![], &ik), &ik);
    let dropped = directory(2, None, vec![], &ik);
    assert_eq!(
        judged(Some(&before), Some(&r), &dropped, &ik),
        Err(NotASuccessor::Recovery)
    );
}

#[test]
fn a_device_may_keep_the_recovery_key_it_knows_until_it_hears_of_the_next() {
    let (ik, old, new) = (
        HybridSigningKey::generate(),
        HybridSigningKey::generate(),
        HybridSigningKey::generate(),
    );
    let before = published(&directory(1, Some(&old), vec![], &ik), &ik);
    for named in [&old, &new] {
        let next = directory(2, Some(named), vec![], &ik);
        assert!(judged(Some(&before), Some(&new), &next, &ik).is_ok());
    }
}

#[test]
fn another_identity_key_needs_the_recovery_key_in_force() {
    let (old, new, r) = (
        HybridSigningKey::generate(),
        HybridSigningKey::generate(),
        HybridSigningKey::generate(),
    );
    let before = published(&directory(1, Some(&r), vec![], &old), &old);
    let good = directory(2, Some(&r), vec![rotation(&r, &old, &new)], &new);
    assert_eq!(
        judged(Some(&before), Some(&r), &good, &new),
        Ok(Some(Succession {
            version: 1,
            rotated_from: Some(old.verifying_key().to_bytes()),
        }))
    );
    for changes in [
        vec![],
        vec![rotation(&old, &old, &new)],
        vec![rotation(&new, &old, &new)],
    ] {
        let bad = directory(2, Some(&r), changes, &new);
        assert_eq!(
            judged(Some(&before), Some(&r), &bad, &new),
            Err(NotASuccessor::Identity)
        );
    }
    // A key that is no longer in force rotates nothing.
    let later = HybridSigningKey::generate();
    assert_eq!(
        judged(Some(&before), Some(&later), &good, &new),
        Err(NotASuccessor::Identity)
    );
    // Nor does one the directory in force never named: no reader could follow it.
    let silent = published(&directory(1, None, vec![], &old), &old);
    assert_eq!(
        judged(Some(&silent), Some(&r), &good, &new),
        Err(NotASuccessor::Identity)
    );
}

/// A version at the end of the numbers would leave the owner no next one to revoke a device with. A
/// first directory may be higher, because the account may have had any version where it was lost.
#[test]
fn a_version_does_not_jump_out_of_the_owners_reach() {
    let ik = HybridSigningKey::generate();
    let before = published(&directory(7, None, vec![], &ik), &ik);
    for (stored, held, jump) in [
        (None, 0, MAX_FIRST_VERSION),
        (Some(&before), 7, MAX_VERSION_JUMP),
    ] {
        let at = |version| judged(stored, None, &directory(version, None, vec![], &ik), &ik);
        assert!(at(held + jump).is_ok());
        for far in [held + jump + 1, u64::MAX] {
            assert_eq!(at(far), Err(NotASuccessor::TooFarAhead { stored: held }));
        }
    }
}
