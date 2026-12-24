use capsule_core::crypto::keys::HybridSigningKey;
use capsule_core::crypto::recovery_key::{
    ChangedKey, DirectoryRecovery, KeyChange, RecoveryAnchor,
};
use tempfile::TempDir;

use super::super::{FAST_PARAMS, fast_workspace};
use super::*;

/// `ws`'s directory at `version`, signed again under its own identity key.
fn at_version(ws: &Workspace, version: u64) -> DeviceDirectory {
    let mut core = ws.device_directory().core.clone();
    core.directory_version = version;
    core.sign(&ws.account.user_ik)
}

fn refused<T: std::fmt::Debug>(result: Result<T>) -> AuthorRefusal {
    match result {
        Err(LifecycleError::UntrustedAuthor { reason, .. }) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// The first identity key pins, and what the next one signs is refused after a restart too.
#[test]
fn a_changed_identity_key_is_refused_across_a_restart() {
    let (alice_lib, bob_lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut alice = fast_workspace(alice_lib.path());
    let bob = fast_workspace(bob_lib.path());
    let id = bob.user_id();
    assert!(matches!(
        alice.author_directory(&id),
        Err(LifecycleError::UnknownAuthor(unknown)) if unknown == id
    ));
    alice
        .trust_author(id, &bob.user_ik_public(), bob.device_directory())
        .unwrap();
    assert_eq!(
        alice.author_directory(&id).unwrap(),
        *bob.device_directory()
    );
    drop(alice);

    let mut alice = Workspace::open(alice_lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    let impostor = HybridSigningKey::generate();
    let mut core = bob.device_directory().core.clone();
    core.directory_version += 1;
    let forged = core.sign(&impostor);
    assert_eq!(
        refused(alice.trust_author(id, &impostor.verifying_key(), &forged)),
        AuthorRefusal::IdentityChanged
    );
    assert_eq!(
        refused(alice.trust_author(id, &bob.user_ik_public(), &forged)),
        AuthorRefusal::Unsigned
    );
    assert_eq!(
        alice.author_directory(&id).unwrap(),
        *bob.device_directory()
    );
}

/// A server cannot take back a revocation by serving the directory from before it.
#[test]
fn an_older_directory_is_refused() {
    let (alice_lib, bob_lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut alice = fast_workspace(alice_lib.path());
    let bob = fast_workspace(bob_lib.path());
    let (id, ik) = (bob.user_id(), bob.user_ik_public());
    let newest = at_version(&bob, 5);
    alice.trust_author(id, &ik, &newest).unwrap();

    assert_eq!(
        refused(alice.trust_author(id, &ik, &at_version(&bob, 4))),
        AuthorRefusal::RolledBack {
            seen: 5,
            offered: 4
        }
    );
    let mut other = newest.core.clone();
    other.updated_at = "2030-01-01T00:00:00Z".into();
    assert_eq!(
        refused(alice.trust_author(id, &ik, &other.sign(&bob.account.user_ik))),
        AuthorRefusal::RolledBack {
            seen: 5,
            offered: 5
        }
    );
    alice.trust_author(id, &ik, &newest).unwrap();
    alice.trust_author(id, &ik, &at_version(&bob, 6)).unwrap();
    assert_eq!(
        alice.author_directory(&id).unwrap().core.directory_version,
        6
    );
}

/// A server cannot answer for one account with another's directory, nor name a second identity
/// for the reader's own.
#[test]
fn a_directory_of_another_account_is_refused() {
    let (alice_lib, bob_lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut alice = fast_workspace(alice_lib.path());
    let bob = fast_workspace(bob_lib.path());
    let (ik, directory) = (bob.user_ik_public(), bob.device_directory());
    assert_eq!(
        refused(alice.trust_author(Uuid::now_v7(), &ik, directory)),
        AuthorRefusal::AnotherAccount
    );
    assert_eq!(
        refused(alice.trust_author(alice.user_id(), &ik, directory)),
        AuthorRefusal::IdentityChanged
    );
    let own = alice.user_id();
    assert_eq!(
        alice.author_directory(&own).unwrap(),
        *alice.device_directory()
    );
}

/// A pin that does not read is not a first contact: taking the next key would replace it.
#[test]
fn an_unreadable_pin_is_never_replaced() {
    let (alice_lib, bob_lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut alice = fast_workspace(alice_lib.path());
    let bob = fast_workspace(bob_lib.path());
    let (id, ik) = (bob.user_id(), bob.user_ik_public());
    alice.trust_author(id, &ik, bob.device_directory()).unwrap();
    let path = alice.author_path(&id);
    fs::write(&path, b"torn").unwrap();
    assert!(alice.trust_author(id, &ik, bob.device_directory()).is_err());
    assert!(alice.author_directory(&id).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"torn");
}

/// `ws`'s directory at `version`, naming `recovery` after `changes`, signed by `ik`.
fn naming(
    ws: &Workspace,
    version: u64,
    recovery: &HybridSigningKey,
    changes: Vec<KeyChange>,
    ik: &HybridSigningKey,
) -> DeviceDirectory {
    let mut core = ws.device_directory().core.clone();
    core.directory_version = version;
    core.recovery = Some(DirectoryRecovery {
        anchor: RecoveryAnchor {
            key: recovery.verifying_key(),
            salt: [1; 32],
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
        changes,
    });
    core.sign(ik)
}

/// The pinned recovery key carries a reader over a replaced identity key, across a restart. The
/// key it replaced is refused from then on.
#[test]
fn the_pinned_recovery_key_carries_a_reader_to_the_next_identity_key() {
    let (alice_lib, bob_lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut alice = fast_workspace(alice_lib.path());
    let bob = fast_workspace(bob_lib.path());
    let (id, old) = (bob.user_id(), bob.user_ik_public());
    let (recovery, next) = (HybridSigningKey::generate(), HybridSigningKey::generate());
    let first = naming(&bob, 2, &recovery, vec![], &bob.account.user_ik);
    let change = alice.trust_author(id, &old, &first).unwrap();
    assert!(change.first_contact);
    assert_eq!(change.recovery, RecoveryStanding::First);
    drop(alice);

    let mut alice = Workspace::open(alice_lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    let step = |by: &HybridSigningKey| {
        KeyChange::sign(
            by,
            id,
            ChangedKey::Identity,
            old.clone(),
            next.verifying_key(),
            3,
        )
    };
    let thief = naming(&bob, 3, &recovery, vec![step(&next)], &next);
    assert_eq!(
        refused(alice.trust_author(id, &next.verifying_key(), &thief)),
        AuthorRefusal::IdentityChanged
    );
    let rotated = naming(&bob, 3, &recovery, vec![step(&recovery)], &next);
    let change = alice
        .trust_author(id, &next.verifying_key(), &rotated)
        .unwrap();
    assert!(change.rotated && !change.first_contact);
    assert_eq!(change.recovery, RecoveryStanding::Unchanged);
    let back = naming(&bob, 4, &recovery, vec![], &bob.account.user_ik);
    assert_eq!(
        refused(alice.trust_author(id, &old, &back)),
        AuthorRefusal::IdentityChanged
    );
}

/// A thief with the identity key can name a recovery key of its own. The reader is told every
/// time, and that key moves nothing, because the pin stays.
#[test]
fn a_recovery_key_the_pinned_one_did_not_sign_is_reported_and_not_pinned() {
    let (alice_lib, bob_lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut alice = fast_workspace(alice_lib.path());
    let bob = fast_workspace(bob_lib.path());
    let (id, ik) = (bob.user_id(), bob.user_ik_public());
    let (mine, thiefs) = (HybridSigningKey::generate(), HybridSigningKey::generate());
    let signer = &bob.account.user_ik;
    alice
        .trust_author(id, &ik, &naming(&bob, 2, &mine, vec![], signer))
        .unwrap();
    for version in [3, 4] {
        let taken = naming(&bob, version, &thiefs, vec![], signer);
        let change = alice.trust_author(id, &ik, &taken).unwrap();
        assert_eq!(change.recovery, RecoveryStanding::Unendorsed);
    }

    let next = HybridSigningKey::generate();
    let step = |by: &HybridSigningKey| {
        KeyChange::sign(
            by,
            id,
            ChangedKey::Identity,
            ik.clone(),
            next.verifying_key(),
            5,
        )
    };
    let stolen = naming(&bob, 5, &thiefs, vec![step(&thiefs)], &next);
    assert!(
        alice
            .trust_author(id, &next.verifying_key(), &stolen)
            .is_err()
    );
    let saved = naming(&bob, 5, &mine, vec![step(&mine)], &next);
    let change = alice
        .trust_author(id, &next.verifying_key(), &saved)
        .unwrap();
    assert!(change.rotated);
}

/// A recovery key replaced under the earlier one's signature is pinned in its place.
#[test]
fn an_endorsed_recovery_key_replaces_the_pin() {
    let (alice_lib, bob_lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut alice = fast_workspace(alice_lib.path());
    let bob = fast_workspace(bob_lib.path());
    let (id, ik) = (bob.user_id(), bob.user_ik_public());
    let (old, new) = (HybridSigningKey::generate(), HybridSigningKey::generate());
    let signer = &bob.account.user_ik;
    alice
        .trust_author(id, &ik, &naming(&bob, 2, &old, vec![], signer))
        .unwrap();
    let step = KeyChange::sign(
        &old,
        id,
        ChangedKey::Recovery,
        old.verifying_key(),
        new.verifying_key(),
        3,
    );
    let named = naming(&bob, 3, &new, vec![step.clone()], signer);
    let change = alice.trust_author(id, &ik, &named).unwrap();
    assert_eq!(change.recovery, RecoveryStanding::Endorsed);
    let again = naming(&bob, 4, &new, vec![step], signer);
    let change = alice.trust_author(id, &ik, &again).unwrap();
    assert_eq!(change.recovery, RecoveryStanding::Unchanged);
}

/// Bob gives himself a new identity key, which his recovery key signs.
fn bob_replaces_his_key(
    bob: &Workspace,
    named: &DeviceDirectory,
    recovery: &HybridSigningKey,
) -> (HybridSigningKey, DeviceDirectory) {
    let next = HybridSigningKey::generate();
    let mut core = named.core.clone();
    core.directory_version += 1;
    let version = core.directory_version;
    core.recovery
        .as_mut()
        .unwrap()
        .changes
        .push(KeyChange::sign(
            recovery,
            bob.user_id(),
            ChangedKey::Identity,
            bob.user_ik_public(),
            next.verifying_key(),
            version,
        ));
    let directory = core.sign(&next);
    (next, directory)
}

/// A key the person compared is held to more than one the server gave: every other one is refused
/// until they compare it, the change the recovery key signed included, and across a restart.
#[test]
fn a_verified_persons_changed_key_is_refused_until_it_is_compared_again() {
    let (alice_lib, bob_lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut alice = fast_workspace(alice_lib.path());
    let bob = fast_workspace(bob_lib.path());
    let (id, first) = (bob.user_id(), bob.user_ik_public());
    let (recovery, anchor) = RecoveryAnchor::mint(b"secret", FAST_PARAMS, id).unwrap();
    let mut core = bob.device_directory().core.clone();
    core.recovery = Some(DirectoryRecovery {
        anchor,
        changes: Vec::new(),
    });
    let named = core.sign(&bob.account.user_ik);
    let standing =
        |alice: &Workspace, key: &HybridVerifyingKey| alice.contact_standing(&id, key).unwrap();
    assert_eq!(standing(&alice, &first), ContactStanding::Unknown);
    alice.trust_author(id, &first, &named).unwrap();
    assert_eq!(standing(&alice, &first), ContactStanding::Unverified);

    let number = bob.safety_number(alice.user_id(), &alice.user_ik_public());
    assert_eq!(number, alice.safety_number(id, &first));
    assert!(matches!(
        alice.verify_contact(id, &first, &named, "12345"),
        Err(LifecycleError::SafetyNumberDiffers)
    ));
    assert_eq!(standing(&alice, &first), ContactStanding::Unverified);
    alice.verify_contact(id, &first, &named, &number).unwrap();
    assert_eq!(standing(&alice, &first), ContactStanding::Verified);

    let (next, rotated) = bob_replaces_his_key(&bob, &named, &recovery);
    let next = next.verifying_key();
    drop(alice);
    let mut alice = Workspace::open(alice_lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(
        refused(alice.trust_author(id, &next, &rotated)),
        AuthorRefusal::VerifiedKeyChanged
    );
    assert_eq!(standing(&alice, &next), ContactStanding::Changed);
    assert_eq!(alice.author_directory(&id).unwrap(), named);

    let number = alice.safety_number(id, &next);
    alice.verify_contact(id, &next, &rotated, &number).unwrap();
    assert_eq!(standing(&alice, &next), ContactStanding::Verified);
    alice.trust_author(id, &next, &rotated).unwrap();
    assert_eq!(
        refused(alice.trust_author(id, &first, &named)),
        AuthorRefusal::VerifiedKeyChanged
    );
}

/// Comparing says whose key it is. It does not excuse an older list of devices under that key.
#[test]
fn comparing_a_number_does_not_bring_back_an_older_directory() {
    let (alice_lib, bob_lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut alice = fast_workspace(alice_lib.path());
    let bob = fast_workspace(bob_lib.path());
    let (id, key) = (bob.user_id(), bob.user_ik_public());
    alice.trust_author(id, &key, &at_version(&bob, 5)).unwrap();
    let number = alice.safety_number(id, &key);
    let old = at_version(&bob, 4);
    assert!(matches!(
        refused(alice.verify_contact(id, &key, &old, &number)),
        AuthorRefusal::RolledBack { .. }
    ));
}

/// An ended account keeps what it signed, and gives nothing new, whoever asks and after a restart.
#[test]
fn an_ended_account_is_refused_for_good_and_its_history_stays() {
    let (alice_lib, bob_lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut alice = fast_workspace(alice_lib.path());
    let bob = fast_workspace(bob_lib.path());
    let (id, key) = (bob.user_id(), bob.user_ik_public());
    let certificate = bob.revoke_own_account();
    assert!(matches!(
        alice.note_revocation(id, &certificate),
        Err(LifecycleError::NotFound(_))
    ));
    let before = at_version(&bob, 2);
    alice.trust_author(id, &key, &before).unwrap();

    // Anybody can make a certificate. Only the pinned key's counts.
    let forged = RevocationCore {
        user_id: id,
        revoked_at: "2026-01-01T00:00:00Z".into(),
    }
    .sign(&HybridSigningKey::generate());
    assert!(alice.note_revocation(id, &forged).is_err());
    alice.trust_author(id, &key, &before).unwrap();

    assert!(alice.note_revocation(id, &certificate).unwrap());
    assert!(!alice.note_revocation(id, &certificate).unwrap());
    drop(alice);
    let mut alice = Workspace::open(alice_lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    let next = at_version(&bob, 3);
    assert_eq!(
        refused(alice.trust_author(id, &key, &next)),
        AuthorRefusal::Ended
    );
    let number = alice.safety_number(id, &key);
    assert_eq!(
        refused(alice.verify_contact(id, &key, &next, &number)),
        AuthorRefusal::Ended
    );
    assert_eq!(
        alice.contact_standing(&id, &key).unwrap(),
        ContactStanding::Ended
    );
    assert_eq!(alice.author_directory(&id).unwrap(), before);
}
