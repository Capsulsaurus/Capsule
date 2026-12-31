use std::fs;
use std::path::Path;
use std::sync::Arc;

use capsule_core::crypto::keys::directory::DeviceEntry;
use capsule_core::drop::{LinkCaps, UploadLinkIssuer};
use tempfile::TempDir;

use super::super::{FAST_PARAMS, fast_workspace};
use super::*;
use crate::account::HardwareSignerBinding;
use crate::account::tests::MockP256Signer;

const SECRET: &[u8] = b"the recovery secret";
const PASS: &[u8] = b"passphrase";

/// A library whose directory names the recovery key of the backup returned with it.
fn set_up(ws: &mut Workspace) -> (RootEscrow, HybridSigningKey) {
    let escrow = ws.sign_root_escrow(SECRET, FAST_PARAMS, 1, None).unwrap();
    ws.adopt_recovery_key(&escrow, None).unwrap().unwrap();
    let key = ws.open_recovery_key(&escrow, SECRET).unwrap().unwrap();
    (escrow, key)
}

/// Give `ws` new keys. Returns the backup that holds them.
fn replace(ws: &mut Workspace) -> RootEscrow {
    let (escrow, key) = set_up(ws);
    let next = ws.new_root_keys();
    let held = ws
        .escrow_root_keys(&next, &escrow, SECRET, &key, FAST_PARAMS)
        .unwrap();
    let rotated = ws
        .rotated_directory(&ws.device_directory().clone(), &next, &key)
        .unwrap();
    ws.take_root_keys(PASS, next, &rotated).unwrap();
    held
}

fn reopen(dir: &Path) -> Workspace {
    Workspace::open(dir, PASS, FAST_PARAMS).unwrap()
}

/// The library opens after each write, and the old master key is of use only until the end.
#[test]
fn a_library_opens_at_every_point_of_the_change() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let album = ws.create_album("Trip").unwrap();
    let old = ws.root_keys();
    let old_escrow = ws.album_key_escrow(&album).unwrap();
    // The album file as it is when the run stops right after the account file is written.
    let albums = AlbumStore::path(dir.path());
    let under_old = fs::read(&albums).unwrap();

    replace(&mut ws);
    fs::write(&albums, &under_old).unwrap();
    drop(ws);
    let mut ws = reopen(dir.path());
    assert!(ws.key_replacement_unfinished());
    assert_ne!(ws.user_ik_public(), old.identity());
    assert_eq!(ws.root_keys().replaces(), Some(&old.identity()));
    assert!(ws.has_album(&album));
    let sealed = ws.reseal_album_escrow(album, &old_escrow, 2).unwrap();
    assert!(sealed.is_some());

    ws.finish_key_replacement().unwrap();
    drop(ws);
    let mut ws = reopen(dir.path());
    assert!(!ws.key_replacement_unfinished());
    assert!(ws.has_album(&album));
    assert_eq!(
        ws.reseal_album_escrow(album, &old_escrow, 2).unwrap(),
        None,
        "the old master key opens nothing any more"
    );
    let due = ws
        .albums_due(
            jiff::Timestamp::UNIX_EPOCH + super::super::ROTATION_INTERVAL,
            &std::collections::HashSet::new(),
        )
        .unwrap();
    assert_eq!(due, [album], "whoever had the old keys had this album's");
}

/// Another device's album is sealed again though this library never held it.
#[test]
fn an_escrow_of_an_album_this_library_lacks_is_sealed_again_whole() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let album = ws.create_album("Trip").unwrap();
    let mut elsewhere = ws
        .album_store_snapshot()
        .unwrap()
        .get(&album)
        .unwrap()
        .clone();
    elsewhere.album_id = Uuid::now_v7();
    let id = elsewhere.album_id;
    let blob = elsewhere.seal_escrow(&ws.account.master).unwrap();
    assert_eq!(ws.reseal_album_escrow(id, &blob, 2).unwrap(), None);

    replace(&mut ws);
    let sent = ws.reseal_album_escrow(id, &blob, 2).unwrap().unwrap();
    let sent = capsule_core::crypto::escrow_write::AlbumEscrow::from_bytes(&sent).unwrap();
    let opened = PersistedAlbum::open_escrow(&sent.sealed, &ws.account.master, id).unwrap();
    assert_eq!(opened.amks, elsewhere.amks);
    assert_eq!(opened.admin_seed64, elsewhere.admin_seed64);
}

/// The backup carries what a library that did not make the keys needs to go on.
#[test]
fn the_backup_hands_the_new_keys_to_the_library_they_follow_and_no_other() {
    let (dir, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = fast_workspace(dir.path());
    let (escrow, key) = set_up(&mut ws);
    let own = ws.escrowed_root_keys(&escrow, SECRET).unwrap();
    assert!(own.is_none(), "these are the ones in force");
    let next = ws.new_root_keys();
    let held = ws
        .escrow_root_keys(&next, &escrow, SECRET, &key, FAST_PARAMS)
        .unwrap();
    assert_eq!(held.generation(), 2);
    assert!(held.verify(ws.user_id(), &key.verifying_key()));
    let found = ws.escrowed_root_keys(&held, SECRET).unwrap().unwrap();
    assert_eq!(found.identity(), next.identity());
    assert!(ws.escrowed_root_keys(&held, b"another secret").is_err());

    let mut stranger = fast_workspace(other.path());
    stranger.account.user_id = ws.user_id();
    assert!(matches!(
        stranger.escrowed_root_keys(&held, SECRET),
        Err(LifecycleError::UntrustedEscrow(_))
    ));
}

#[test]
fn the_rotated_directory_keeps_only_this_device_and_needs_the_recovery_key() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let other = HybridSigningKey::generate();
    let entry = DeviceEntry {
        device_id: Uuid::now_v7(),
        dsk_public: other.verifying_key(),
        dek_public: None,
        added_at: now_rfc3339(),
        revoked_at: None,
        unknown: Default::default(),
    };
    ws.cross_sign_device(entry.clone()).unwrap();
    let unnamed = ws.device_directory().clone();
    let (_, key) = set_up(&mut ws);
    let published = ws.device_directory().clone();
    let next = ws.new_root_keys();
    assert!(matches!(
        ws.rotated_directory(&unnamed, &next, &key),
        Err(LifecycleError::UntrustedDirectory(_))
    ));
    assert!(matches!(
        ws.rotated_directory(&published, &next, &other),
        Err(LifecycleError::UntrustedDirectory(_))
    ));

    let rotated = ws.rotated_directory(&published, &next, &key).unwrap();
    assert!(rotated.verify(&next.identity()));
    let revoked = |id: &Uuid| rotated.device(id).unwrap().revoked_at.is_some();
    assert!(revoked(&entry.device_id));
    assert!(!revoked(&ws.device_id()));
    let followed = capsule_core::crypto::recovery_key::follow(
        &ws.user_ik_public(),
        Some(&key.verifying_key()),
        &rotated,
    );
    assert_eq!(followed.unwrap().identity, next.identity());
}

#[test]
fn a_wrong_passphrase_or_directory_changes_nothing() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let (_, key) = set_up(&mut ws);
    let own = ws.user_ik_public();
    let next = ws.new_root_keys();
    let published = ws.device_directory().clone();
    let rotated = ws.rotated_directory(&published, &next, &key).unwrap();
    assert!(matches!(
        ws.take_root_keys(b"wrong", next.clone(), &rotated),
        Err(LifecycleError::Crypto(_))
    ));
    assert!(matches!(
        ws.take_root_keys(PASS, next, &published),
        Err(LifecycleError::UntrustedDirectory(_))
    ));
    assert_eq!(ws.user_ik_public(), own);
    drop(ws);
    assert_eq!(reopen(dir.path()).user_ik_public(), own);
}

/// The server never lets a link's sealed key change, so a guest's file must still open.
#[test]
fn an_upload_link_from_before_still_opens_what_arrives() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let link = UploadLinkIssuer::create_link(&mut ws, LinkCaps::default(), None).unwrap();
    replace(&mut ws);
    ws.finish_key_replacement().unwrap();
    drop(ws);
    let mut ws = reopen(dir.path());
    ws.restore_upload_link(
        link.link_id,
        link.sealed_drop_key,
        link.caps,
        now_rfc3339(),
        None,
    )
    .unwrap();
}

/// The seed of a hardware-held key is sealed under the master key in a file of its own.
#[test]
fn a_hardware_signed_library_keeps_its_device_key() {
    let dir = TempDir::new().unwrap();
    let element = Arc::new(MockP256Signer::new(0x31));
    let binding = || HardwareSignerBinding {
        element: element.clone(),
        key_alias: "device".into(),
    };
    let mut ws = Workspace::create_with_p256_hardware_signer(
        dir.path(),
        PASS,
        FAST_PARAMS,
        binding(),
        &[0x42; 32],
    )
    .unwrap();
    let device = ws.exporter_verifying_key();
    let record = DeviceSignerRecord::path(dir.path());
    let under_old = fs::read(&record).unwrap();
    replace(&mut ws);
    fs::write(&record, under_old).unwrap();
    drop(ws);
    let open =
        || Workspace::open_with_hardware_signer(dir.path(), PASS, FAST_PARAMS, binding()).unwrap();
    let mut ws = open();
    assert_eq!(ws.exporter_verifying_key(), device);
    ws.finish_key_replacement().unwrap();
    drop(ws);
    assert_eq!(open().exporter_verifying_key(), device);
}

/// A run that goes on after it stopped reads the directory under the old key again. An older one
/// there would drop the devices added since from what is signed, and their signatures with them.
#[test]
fn a_directory_that_went_back_is_not_rotated_nor_taken() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let (_, key) = set_up(&mut ws);
    let older = ws.device_directory().clone();
    let mut core = older.core.clone();
    core.directory_version += 1;
    let newer = core.sign(&ws.account.user_ik);
    ws.note_published_directory(&newer).unwrap();
    let next = ws.new_root_keys();
    let back = |result: Result<()>| {
        assert!(matches!(
            result,
            Err(LifecycleError::DirectoryRolledBack { .. })
        ));
    };
    back(ws.rotated_directory(&older, &next, &key).map(drop));
    let rotated = ws.rotated_directory(&newer, &next, &key).unwrap();
    let mut stale = rotated.core.clone();
    stale.directory_version = older.core.directory_version;
    let stale = stale.sign(&next.0.identity.key);
    let before = ws.user_ik_public();
    back(ws.take_root_keys(PASS, next.clone(), &stale));
    assert_eq!(ws.user_ik_public(), before, "the library keeps its keys");
    ws.take_root_keys(PASS, next, &rotated).unwrap();
}

/// A copy of an album's keys from before the change opens to a master key nobody has any more. It
/// is no use to a server that lost its own.
#[test]
fn a_copy_under_the_old_keys_is_not_given_back() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let album = ws.create_album("Trip").unwrap();
    let (escrow, _) = set_up(&mut ws);
    let kept = capsule_core::backup::kit::KitAlbum {
        album_id: album,
        generation: 1,
        sealed: ws.album_key_escrow(&album).unwrap(),
    };
    ws.keep_recovery_copy(&escrow, vec![kept]).unwrap();
    assert_eq!(ws.restored_album_escrows(&[]).unwrap().len(), 1);
    let key = ws.open_recovery_key(&escrow, SECRET).unwrap().unwrap();
    let next = ws.new_root_keys();
    let rotated = ws
        .rotated_directory(&ws.device_directory().clone(), &next, &key)
        .unwrap();
    ws.take_root_keys(PASS, next, &rotated).unwrap();
    ws.finish_key_replacement().unwrap();
    assert!(ws.restored_album_escrows(&[]).unwrap().is_empty());
}

/// Whoever kept the key of a remembered library from before cannot open it any more, and the
/// computer still knows which library it is.
#[test]
fn new_keys_end_what_an_unlock_key_opens() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let id = Workspace::library_id(dir.path()).unwrap();
    let old = Workspace::unlock_key(dir.path(), PASS).unwrap();
    replace(&mut ws);
    drop(ws);
    assert_eq!(Workspace::library_id(dir.path()).unwrap(), id);
    let open = |key| Workspace::open_with_key(dir.path(), key, FAST_PARAMS, &mut |_| ()).map(drop);
    assert!(matches!(
        open(&old),
        Err(LifecycleError::Crypto(CryptoError::Auth(_)))
    ));
    open(&Workspace::unlock_key(dir.path(), PASS).unwrap()).unwrap();
}
