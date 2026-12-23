use capsule_core::crypto::keys::HybridSigningKey;
use tempfile::TempDir;

use super::super::{FAST_PARAMS, fast_workspace};
use super::*;

/// `ws`'s directory at `version`, signed again under its own identity key.
fn at_version(ws: &Workspace, version: u64) -> DeviceDirectory {
    let mut core = ws.device_directory().core.clone();
    core.directory_version = version;
    core.sign(&ws.account.user_ik)
}

fn refused(result: Result<()>) -> AuthorRefusal {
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
