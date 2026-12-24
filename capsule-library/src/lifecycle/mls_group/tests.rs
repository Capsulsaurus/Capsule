use std::collections::BTreeSet;

use capsule_core::crypto::keys::albumstore::PersistedAlbum;
use tempfile::TempDir;

use super::super::{FAST_PARAMS, fast_workspace};
use super::*;
use crate::lifecycle::FeedCreates;

/// The album's group as its keystore entry holds it.
fn group_of(ws: &Workspace, album: Uuid) -> OpenMlsAuthority {
    let state = ws.album(&album).unwrap().group.as_ref().unwrap();
    OpenMlsAuthority::import_state(state, ws.device_signer.clone()).unwrap()
}

/// The group and the ledger state the same epoch with the same keys.
fn assert_agreed(ws: &Workspace, album: Uuid) {
    let group = group_of(ws, album);
    let keys = ws.album(&album).unwrap();
    let ledger = ws.authority(&album).unwrap();
    let ceiling = group.epoch_ceiling();
    assert_eq!(ceiling.0, keys.current_epoch);
    assert_eq!(ceiling, ledger.epoch_ceiling());
    for epoch in 1..=ceiling.0 {
        let epoch = AmkVersion(epoch);
        assert_eq!(group.amk(epoch).unwrap(), keys.amks[&epoch.0]);
        assert_eq!(
            group.write_tier_pubkey(epoch),
            ledger.write_tier_pubkey(epoch)
        );
    }
    assert_eq!(
        keys.write_tier_signer().unwrap().verifying_key(),
        ledger.write_tier_pubkey(ceiling).unwrap()
    );
}

#[test]
fn an_album_takes_the_keys_of_every_epoch_from_its_group() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    assert_agreed(&ws, album);
    ws.rotate_epoch(album, &FeedCreates::default()).unwrap();
    assert_agreed(&ws, album);

    drop(ws);
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.rotate_epoch(album, &FeedCreates::default()).unwrap(), 3);
    assert_agreed(&ws, album);
}

/// The first album of a library is there before the account is registered.
#[test]
fn the_group_follows_the_account_to_the_id_the_server_gave() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let named = Uuid::now_v7();
    ws.bind_account_id(named).unwrap();
    ws.rotate_epoch(album, &FeedCreates::default()).unwrap();
    assert_agreed(&ws, album);
    assert_eq!(group_of(&ws, album).owner(), named);
}

#[test]
fn an_escrow_carries_the_keys_and_the_ledger_and_no_group() {
    let (lib, recovered) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    ws.rotate_epoch(album, &FeedCreates::default()).unwrap();
    let escrow = ws.album_key_escrow(&album).unwrap();
    let opened = PersistedAlbum::open_escrow(&escrow, &ws.account.master, album).unwrap();
    assert!(opened.group.is_none());

    let mut other = Workspace::create_from_master(
        recovered.path(),
        b"device b",
        FAST_PARAMS,
        capsule_core::crypto::keys::MasterKey::from_bytes(*ws.account.master.as_bytes()),
        ws.user_id(),
        &ws.sealed_identity(),
    )
    .unwrap();
    other.adopt_album_key_escrows(&[(album, escrow)]).unwrap();
    // It goes on alone, with random keys its ledger attests.
    assert_eq!(
        other.rotate_epoch(album, &FeedCreates::default()).unwrap(),
        3
    );
    let keys = other.album(&album).unwrap();
    assert!(keys.group.is_none());
    assert_eq!(keys.amks.values().collect::<BTreeSet<_>>().len(), 3);
    assert_eq!(
        other.authority(&album).unwrap().epoch_ceiling(),
        AmkVersion(3)
    );
}

/// A group counts its own commits, so it cannot follow an epoch it did not open.
#[test]
fn a_group_left_behind_is_let_go() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let old = ws.album(&album).unwrap().group.clone();
    ws.rotate_epoch(album, &FeedCreates::default()).unwrap();
    ws.albums.get_mut(&album).unwrap().group = old;
    assert_eq!(ws.rotate_epoch(album, &FeedCreates::default()).unwrap(), 3);
    assert!(ws.album(&album).unwrap().group.is_none());
}

/// Another build may read it, so its bytes stay and the album stays at its epoch.
#[test]
fn a_group_this_build_cannot_open_is_kept_and_not_rotated_past() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let foreign = Some(Zeroizing::new(vec![0xA0]));
    ws.albums.get_mut(&album).unwrap().group = foreign.clone();
    ws.persist_albums().unwrap();
    drop(ws);
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert!(matches!(
        ws.rotate_epoch(album, &FeedCreates::default()),
        Err(LifecycleError::Group(_))
    ));
    let keys = ws.album(&album).unwrap();
    assert_eq!(keys.current_epoch, 1);
    assert_eq!(keys.group, foreign);
}
