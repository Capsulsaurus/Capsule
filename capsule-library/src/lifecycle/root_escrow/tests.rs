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

/// A hostile server names a later generation and serves the first escrow, which the identity key
/// signed. Its key was replaced since, and no device puts it back into the directory.
#[test]
fn an_old_escrow_does_not_bring_its_recovery_key_back() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let first = ws.sign_root_escrow(OLD, FAST_PARAMS, 1, None).unwrap();
    ws.adopt_recovery_key(&first, None).unwrap();
    let old = anchor(&first).open(OLD, ws.user_id()).unwrap();
    let second = ws
        .sign_root_escrow(NEW, FAST_PARAMS, 2, Some(&old))
        .unwrap();
    ws.adopt_recovery_key(&second, Some(&old)).unwrap();
    let refused = |ws: &mut Workspace| {
        let before = ws.device_directory().clone();
        assert!(matches!(
            ws.adopt_recovery_key(&first, None),
            Err(LifecycleError::UntrustedEscrow(_))
        ));
        assert_eq!(ws.device_directory(), &before);
    };
    // A device that just joined has the directory and has seen no escrow.
    refused(&mut ws);
    ws.remember_own_escrow(&second).unwrap();
    refused(&mut ws);

    // One that saw what came before takes the key of an owner who lost the secret and waited.
    let third = ws.sign_root_escrow(OLD, FAST_PARAMS, 3, None).unwrap();
    assert!(ws.adopt_recovery_key(&third, None).unwrap().is_some());
}

fn refuses(ws: &mut Workspace, escrow: &RootEscrow) {
    let before = ws.device_directory().clone();
    assert!(matches!(
        ws.adopt_recovery_key(escrow, None),
        Err(LifecycleError::UntrustedEscrow(_))
    ));
    assert_eq!(ws.device_directory(), &before);
}

/// The directory as another device leaves it once the recovery key is that of `escrow`.
fn name_elsewhere(ws: &mut Workspace, escrow: &RootEscrow) {
    let mut core = ws.device_directory().core.clone();
    core.directory_version += 1;
    core.recovery.as_mut().unwrap().anchor = anchor(escrow).clone();
    let published = core.sign(&ws.account.user_ik);
    ws.adopt_directory(published).unwrap();
}

/// The device last saw the first escrow, and took a directory that names the key of the third. The
/// second is the account's own and later than what the device saw, but the third replaced it.
#[test]
fn an_escrow_between_the_one_seen_and_the_key_named_is_refused() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let first = ws.sign_root_escrow(OLD, FAST_PARAMS, 1, None).unwrap();
    ws.adopt_recovery_key(&first, None).unwrap();
    ws.keep_recovery_copy(&first, Vec::new()).unwrap();
    ws.remember_escrow(&SeenEscrow::of(&first)).unwrap();
    let second = ws.sign_root_escrow(NEW, FAST_PARAMS, 2, None).unwrap();
    let third = ws.sign_root_escrow(OLD, FAST_PARAMS, 3, None).unwrap();
    name_elsewhere(&mut ws, &third);
    refuses(&mut ws, &second);
    // The one it saw is no newer for having been seen.
    refuses(&mut ws, &first);

    ws.keep_recovery_copy(&third, Vec::new()).unwrap();
    ws.remember_escrow(&SeenEscrow::of(&third)).unwrap();
    let fourth = ws.sign_root_escrow(NEW, FAST_PARAMS, 4, None).unwrap();
    assert!(ws.adopt_recovery_key(&fourth, None).unwrap().is_some());
}

/// The server lost the backup, and this device set recovery up again without the old secret: it
/// remembers the new escrow first and names its key second, and may stop between the two.
#[test]
fn a_device_names_the_key_of_the_escrow_it_stored_after_a_loss() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let first = ws.sign_root_escrow(OLD, FAST_PARAMS, 1, None).unwrap();
    ws.adopt_recovery_key(&first, None).unwrap();
    let again = ws.sign_root_escrow(NEW, FAST_PARAMS, 2, None).unwrap();
    ws.remember_own_escrow(&again).unwrap();
    drop(ws);
    let mut ws = Workspace::open(dir.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert!(ws.adopt_recovery_key(&again, None).unwrap().is_some());

    // Once another device named a later key, the same escrow is an old one.
    let later = ws.sign_root_escrow(OLD, FAST_PARAMS, 3, None).unwrap();
    name_elsewhere(&mut ws, &later);
    refuses(&mut ws, &again);
}

/// A status, and a file from before the key was kept, do not say which key was seen.
#[test]
fn a_record_without_a_recovery_key_vouches_for_none() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let first = ws.sign_root_escrow(OLD, FAST_PARAMS, 1, None).unwrap();
    ws.adopt_recovery_key(&first, None).unwrap();
    let second = ws.sign_root_escrow(NEW, FAST_PARAMS, 2, None).unwrap();
    let seen = SeenEscrow::of(&first);
    fs::write(
        ws.seen_escrow_path(),
        cbor::to_canonical_vec(&seen).unwrap(),
    )
    .unwrap();
    assert_eq!(ws.seen_escrow().unwrap(), Some(seen.clone()));
    refuses(&mut ws, &second);
    ws.remember_escrow(&seen).unwrap();
    refuses(&mut ws, &second);

    // With the escrow itself at hand, the next look adds the key.
    ws.keep_recovery_copy(&first, Vec::new()).unwrap();
    ws.remember_escrow(&seen).unwrap();
    assert!(ws.adopt_recovery_key(&second, None).unwrap().is_some());
}

/// The device saw the first escrow in a status, has a copy of it, and took a directory that names
/// the key of the third. Whatever then writes the record again, the first is still the replaced one.
#[test]
fn a_record_written_after_the_directory_moved_does_not_vouch_for_an_old_escrow() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let first = ws.sign_root_escrow(OLD, FAST_PARAMS, 1, None).unwrap();
    ws.adopt_recovery_key(&first, None).unwrap();
    let seen = SeenEscrow::of(&first);
    ws.remember_escrow(&seen).unwrap();
    ws.keep_recovery_copy(&first, Vec::new()).unwrap();
    let third = ws.sign_root_escrow(NEW, FAST_PARAMS, 3, None).unwrap();
    name_elsewhere(&mut ws, &third);
    refuses(&mut ws, &first);

    // A look at the status adds the key that the record lacks.
    ws.remember_escrow(&seen).unwrap();
    assert_eq!(
        ws.seen_record().unwrap().unwrap().recovery.as_ref(),
        Some(anchor(&first))
    );
    refuses(&mut ws, &first);

    // A server that says it lost the backup is given the copy again.
    ws.remember_own_escrow(&first).unwrap();
    refuses(&mut ws, &first);
}

/// The person who types the secret of the backup says which one is in force.
#[test]
fn a_typed_secret_vouches_for_its_own_escrow() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let first = ws.sign_root_escrow(OLD, FAST_PARAMS, 1, None).unwrap();
    ws.adopt_recovery_key(&first, None).unwrap();
    let next = ws.sign_root_escrow(NEW, FAST_PARAMS, 2, None).unwrap();
    assert!(ws.adopt_recovery_key(&next, None).is_err());
    let typed = anchor(&next).open(NEW, ws.user_id()).unwrap();
    assert!(
        ws.adopt_recovery_key(&next, Some(&typed))
            .unwrap()
            .is_some()
    );
}

/// The server lost the escrow and recovery was set up again here: it is this device's own, whatever
/// its number, and the number goes on above what the slot held.
#[test]
fn a_device_remembers_what_it_stored_after_a_loss() {
    let dir = TempDir::new().unwrap();
    let ws = fast_workspace(dir.path());
    assert_eq!(ws.next_escrow_generation(None).unwrap(), 1);
    let seen = ws.sign_root_escrow(OLD, FAST_PARAMS, 6, None).unwrap();
    ws.remember_own_escrow(&seen).unwrap();
    assert_eq!(ws.next_escrow_generation(None).unwrap(), 7);
    assert_eq!(ws.next_escrow_generation(Some(2)).unwrap(), 3);
    let again = ws.sign_root_escrow(NEW, FAST_PARAMS, 1, None).unwrap();
    ws.remember_own_escrow(&again).unwrap();
    assert_eq!(
        ws.compare_escrow(&SeenEscrow::of(&again)).unwrap(),
        EscrowChange::Unchanged
    );
}

/// Another device set recovery up again after a loss. The directory it published says so, and only
/// an escrow under the key named there, over a copy under another, is a new beginning.
#[test]
fn a_backup_that_began_again_is_told_from_one_that_went_back() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let first = ws.sign_root_escrow(OLD, FAST_PARAMS, 5, None).unwrap();
    ws.adopt_recovery_key(&first, None).unwrap();
    ws.remember_own_escrow(&first).unwrap();
    ws.keep_recovery_copy(&first, Vec::new()).unwrap();
    let older = ws.sign_root_escrow(OLD, FAST_PARAMS, 4, None).unwrap();
    let again = ws.sign_root_escrow(NEW, FAST_PARAMS, 1, None).unwrap();
    for escrow in [&older, &again] {
        assert!(!ws.take_restarted_escrow(escrow).unwrap());
    }

    let mut core = ws.device_directory().core.clone();
    core.directory_version += 1;
    core.recovery.as_mut().unwrap().anchor = anchor(&again).clone();
    let published = core.sign(&ws.account.user_ik);
    ws.extend_account_directory(&published).unwrap();
    assert!(!ws.take_restarted_escrow(&older).unwrap());
    assert!(ws.take_restarted_escrow(&again).unwrap());
    assert_eq!(ws.seen_escrow().unwrap(), Some(SeenEscrow::of(&again)));
    ws.keep_recovery_copy(&again, Vec::new()).unwrap();
    assert_eq!(ws.recovery_copy().unwrap().unwrap().root, again);
}
