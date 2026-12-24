use std::collections::BTreeMap;

use super::*;
use crate::crypto::keys::DirectoryCore;

const USER: Uuid = Uuid::from_u128(0xA1);

fn key(n: u8) -> HybridSigningKey {
    HybridSigningKey::from_seed_bytes(&[n; 32], &[n + 1; 32])
}

fn fast() -> Argon2Params {
    Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    }
}

fn anchor(of: &HybridSigningKey) -> RecoveryAnchor {
    RecoveryAnchor {
        key: of.verifying_key(),
        salt: [7; 32],
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    }
}

fn directory(
    version: u64,
    recovery: Option<(&HybridSigningKey, Vec<KeyChange>)>,
    signer: &HybridSigningKey,
) -> DeviceDirectory {
    DirectoryCore {
        user_id: USER,
        directory_version: version,
        updated_at: "2026-01-01T00:00:00Z".into(),
        devices: Vec::new(),
        recovery: recovery.map(|(key, changes)| DirectoryRecovery {
            anchor: anchor(key),
            changes,
        }),
        unknown: BTreeMap::new(),
    }
    .sign(signer)
}

fn change(
    by: &HybridSigningKey,
    changed: ChangedKey,
    from: &HybridSigningKey,
    to: &HybridSigningKey,
    version: u64,
) -> KeyChange {
    KeyChange::sign(
        by,
        USER,
        changed,
        from.verifying_key(),
        to.verifying_key(),
        version,
    )
}

#[test]
fn only_the_secret_opens_an_anchor() {
    let (key, anchor) = RecoveryAnchor::mint(b"the secret", fast(), USER).unwrap();
    let opened = anchor.open(b"the secret", USER).unwrap();
    assert_eq!(opened.verifying_key(), key.verifying_key());
    assert!(matches!(
        anchor.open(b"another", USER),
        Err(CryptoError::Auth(_))
    ));
    assert!(matches!(
        anchor.open(b"the secret", Uuid::from_u128(2)),
        Err(CryptoError::Auth(_))
    ));
}

#[test]
fn two_anchors_of_one_secret_share_no_key() {
    let (_, first) = RecoveryAnchor::mint(b"the secret", fast(), USER).unwrap();
    let (_, second) = RecoveryAnchor::mint(b"the secret", fast(), USER).unwrap();
    assert_ne!(first.key, second.key);
}

#[test]
fn an_anchor_naming_a_huge_cost_is_refused_before_it_is_paid() {
    let (_, mut anchor) = RecoveryAnchor::mint(b"s", fast(), USER).unwrap();
    anchor.mem_kib = u32::MAX;
    assert!(matches!(
        anchor.open(b"s", USER),
        Err(CryptoError::PasswordCost { .. })
    ));
}

#[test]
fn a_reader_follows_an_identity_the_recovery_key_replaced() {
    let (old, new, recovery) = (key(1), key(3), key(5));
    let next = directory(
        2,
        Some((
            &recovery,
            vec![change(&recovery, ChangedKey::Identity, &old, &new, 2)],
        )),
        &new,
    );
    let followed = follow(&old.verifying_key(), Some(&recovery.verifying_key()), &next).unwrap();
    assert_eq!(followed.identity, new.verifying_key());
    assert!(followed.rotated);
    assert_eq!(followed.recovery, RecoveryStanding::Unchanged);
}

/// The thief's case: it holds the identity key and wants the account to go to a key of its own.
#[test]
fn a_new_identity_nobody_with_the_secret_signed_is_not_followed() {
    let (old, thief, recovery) = (key(1), key(3), key(5));
    for by in [&old, &thief] {
        let next = directory(
            2,
            Some((
                &recovery,
                vec![change(by, ChangedKey::Identity, &old, &thief, 2)],
            )),
            &thief,
        );
        assert_eq!(
            follow(&old.verifying_key(), Some(&recovery.verifying_key()), &next),
            None
        );
    }
    // Nor does a reader that never pinned a recovery key follow one that is signed.
    let next = directory(
        2,
        Some((
            &recovery,
            vec![change(&recovery, ChangedKey::Identity, &old, &thief, 2)],
        )),
        &thief,
    );
    assert_eq!(follow(&old.verifying_key(), None, &next), None);
}

#[test]
fn a_reader_that_missed_versions_follows_the_whole_chain() {
    let [first, second, third] = [key(1), key(3), key(5)];
    let (r, s) = (key(7), key(9));
    let next = directory(
        9,
        Some((
            &s,
            vec![
                change(&r, ChangedKey::Identity, &first, &second, 4),
                change(&r, ChangedKey::Recovery, &r, &s, 6),
                change(&s, ChangedKey::Identity, &second, &third, 9),
            ],
        )),
        &third,
    );
    let followed = follow(&first.verifying_key(), Some(&r.verifying_key()), &next).unwrap();
    assert_eq!(followed.identity, third.verifying_key());
    assert_eq!(followed.recovery, RecoveryStanding::Endorsed);
    // One that joined midway starts from where it is.
    let followed = follow(&second.verifying_key(), Some(&s.verifying_key()), &next).unwrap();
    assert_eq!(followed.identity, third.verifying_key());
    assert_eq!(followed.recovery, RecoveryStanding::Unchanged);
}

#[test]
fn a_recovery_key_changed_by_the_identity_alone_is_reported() {
    let (ik, r, s) = (key(1), key(3), key(5));
    let pinned = r.verifying_key();
    let standing = |directory: &DeviceDirectory, held: Option<&HybridVerifyingKey>| {
        follow(&ik.verifying_key(), held, directory)
            .unwrap()
            .recovery
    };
    let silent = directory(2, Some((&s, vec![])), &ik);
    assert_eq!(
        standing(&silent, Some(&pinned)),
        RecoveryStanding::Unendorsed
    );
    assert_eq!(standing(&silent, None), RecoveryStanding::First);
    let dropped = directory(2, None, &ik);
    assert_eq!(
        standing(&dropped, Some(&pinned)),
        RecoveryStanding::Unendorsed
    );
    assert_eq!(standing(&dropped, None), RecoveryStanding::Unchanged);
    let self_signed = directory(
        2,
        Some((&s, vec![change(&s, ChangedKey::Recovery, &r, &s, 2)])),
        &ik,
    );
    assert_eq!(
        standing(&self_signed, Some(&pinned)),
        RecoveryStanding::Unendorsed
    );
    // An endorsed change does not cover a key put after it.
    let past = directory(
        2,
        Some((&key(11), vec![change(&r, ChangedKey::Recovery, &r, &s, 2)])),
        &ik,
    );
    assert_eq!(standing(&past, Some(&pinned)), RecoveryStanding::Unendorsed);
}

#[test]
fn a_change_does_not_carry_to_another_account_kind_or_version() {
    let (old, new, r) = (key(1), key(3), key(5));
    let signed = change(&r, ChangedKey::Identity, &old, &new, 2);
    assert!(signed.verify(&r.verifying_key(), USER));
    assert!(!signed.verify(&r.verifying_key(), Uuid::from_u128(2)));
    let mut other = signed.clone();
    other.changed = ChangedKey::Recovery;
    assert!(!other.verify(&r.verifying_key(), USER));
    let mut other = signed.clone();
    other.directory_version = 3;
    assert!(!other.verify(&r.verifying_key(), USER));
    // A directory cannot carry a change from its own future.
    let early = directory(1, Some((&r, vec![signed])), &new);
    assert_eq!(
        follow(&old.verifying_key(), Some(&r.verifying_key()), &early),
        None
    );
}

#[test]
fn a_directory_without_a_recovery_key_keeps_its_encoding() {
    let encoded = cbor::to_canonical_vec(&directory(1, None, &key(1)).core).unwrap();
    let value = cbor::read_value(&encoded).unwrap();
    let ciborium::value::Value::Map(entries) = value else {
        panic!("a directory is a map")
    };
    assert_eq!(entries.len(), 4);
}
