use capsule_core::crypto::keys::Account;
use capsule_core::crypto::recovery_key::RecoveryAnchor;
use tempfile::TempDir;

use super::super::{FAST_PARAMS, fast_workspace};
use super::*;

const OLD: &[u8] = b"the old recovery secret";
const NEW: &[u8] = b"the new recovery secret";

fn anchor(escrow: &RootEscrow) -> &RecoveryAnchor {
    &escrow.write.as_ref().unwrap().recovery
}

/// What a new device needs is in one record, and the secret opens all of it.
#[test]
fn a_signed_escrow_opens_with_its_secret_to_this_account() {
    let dir = TempDir::new().unwrap();
    let ws = fast_workspace(dir.path());
    let escrow = ws.sign_root_escrow(OLD, FAST_PARAMS, 1, None).unwrap();
    assert!(escrow.verify(ws.user_id(), &ws.user_ik_public()));
    let wrapped = cbor::from_slice(&escrow.blobs.wrapped_master).unwrap();
    let master = capsule_core::backup::recover_master_key(&wrapped, OLD).unwrap();
    let identity = Account::open_sealed_identity(
        &capsule_core::crypto::keys::MasterKey::from_bytes(*master),
        ws.user_id(),
        &escrow.blobs.sealed_identity,
    )
    .unwrap();
    assert_eq!(identity.key.verifying_key(), ws.user_ik_public());
    assert!(anchor(&escrow).open(OLD, ws.user_id()).is_ok());
    assert!(anchor(&escrow).open(NEW, ws.user_id()).is_err());
}

#[test]
fn the_directory_takes_a_recovery_key_the_identity_key_signed_once() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let before = ws.device_directory().core.directory_version;
    let escrow = ws.sign_root_escrow(OLD, FAST_PARAMS, 1, None).unwrap();
    let published = ws.adopt_recovery_key(&escrow, None).unwrap().unwrap();
    assert_eq!(published.core.directory_version, before + 1);
    assert!(published.verify(&ws.user_ik_public()));
    assert_eq!(
        &published.core.recovery.as_ref().unwrap().anchor,
        anchor(&escrow)
    );
    assert_eq!(ws.adopt_recovery_key(&escrow, None).unwrap(), None);
    drop(ws);
    let ws = Workspace::open(dir.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.device_directory(), &published);
}

/// A server that made up an escrow would otherwise have an honest device name the server's own
/// recovery key, and could then replace the account's identity.
#[test]
fn a_recovery_key_no_account_key_signed_is_refused() {
    let (dir, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = fast_workspace(dir.path());
    let server = fast_workspace(other.path());
    let user_id = ws.user_id();
    let (key, forged) = RecoveryAnchor::mint(NEW, FAST_PARAMS, user_id).unwrap();
    let blobs = ws
        .sign_root_escrow(OLD, FAST_PARAMS, 1, None)
        .unwrap()
        .blobs;
    let made_up = [
        server.sign_root_escrow(NEW, FAST_PARAMS, 1, None).unwrap(),
        RootEscrow::sign(
            blobs.clone(),
            user_id,
            1,
            forged,
            &key,
            RootAuthority::Recovery,
            &key,
        ),
        RootEscrow { blobs, write: None },
    ];
    let before = ws.device_directory().clone();
    for escrow in made_up {
        assert!(matches!(
            ws.adopt_recovery_key(&escrow, None),
            Err(LifecycleError::UntrustedEscrow(_))
        ));
    }
    assert_eq!(ws.device_directory(), &before);
}

/// With the old secret at hand the change is signed, and other accounts follow it. Another device
/// that hears of it later takes the same key without that signature.
#[test]
fn a_replaced_recovery_key_is_endorsed_by_whoever_has_the_old_one() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let first = ws.sign_root_escrow(OLD, FAST_PARAMS, 1, None).unwrap();
    ws.adopt_recovery_key(&first, None).unwrap();
    let old = anchor(&first).open(OLD, ws.user_id()).unwrap();
    let second = ws
        .sign_root_escrow(NEW, FAST_PARAMS, 2, Some(&old))
        .unwrap();
    let before = ws.device_directory().clone();

    let heard = ws.adopt_recovery_key(&second, None).unwrap().unwrap();
    assert!(heard.core.recovery.unwrap().changes.is_empty());
    ws.adopt_directory(before).unwrap();
    let signed = ws.adopt_recovery_key(&second, Some(&old)).unwrap().unwrap();
    let recovery = signed.core.recovery.unwrap();
    assert_eq!(&recovery.anchor, anchor(&second));
    let [change] = recovery.changes.as_slice() else {
        panic!("one change");
    };
    assert_eq!(change.changed, ChangedKey::Recovery);
    assert!(change.verify(&old.verifying_key(), ws.user_id()));
}

#[test]
fn an_album_escrow_is_signed_by_this_device_for_its_slot() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let album = ws.create_album("Trip").unwrap();
    let bytes = ws.sign_album_key_escrow(&album, 3).unwrap();
    let escrow = AlbumEscrow::from_bytes(&bytes).unwrap();
    assert_eq!(escrow.generation, 3);
    assert!(escrow.verify(album, ws.device_directory()));
    assert!(!escrow.verify(Uuid::now_v7(), ws.device_directory()));
}

#[test]
fn an_escrow_that_goes_back_keeps_being_reported() {
    let dir = TempDir::new().unwrap();
    let ws = fast_workspace(dir.path());
    let seen = |generation, digest: &str| SeenEscrow {
        generation,
        digest: digest.to_owned(),
    };
    assert_eq!(
        ws.compare_escrow(&seen(3, "c")).unwrap(),
        EscrowChange::First
    );
    ws.remember_escrow(&seen(3, "c")).unwrap();
    assert_eq!(
        ws.compare_escrow(&seen(3, "c")).unwrap(),
        EscrowChange::Unchanged
    );
    assert_eq!(
        ws.compare_escrow(&seen(4, "d")).unwrap(),
        EscrowChange::Replaced
    );
    for old in [seen(2, "b"), seen(3, "x")] {
        ws.remember_escrow(&old).unwrap();
        assert_eq!(ws.compare_escrow(&old).unwrap(), EscrowChange::RolledBack);
    }
    fs::write(ws.seen_escrow_path(), b"torn").unwrap();
    assert!(ws.compare_escrow(&seen(4, "d")).is_err());
}
