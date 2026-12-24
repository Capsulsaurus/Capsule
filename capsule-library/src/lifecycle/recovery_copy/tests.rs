use capsule_core::crypto::escrow_write::RootEscrow;
use tempfile::TempDir;

use super::super::{FAST_PARAMS, FeedCreates, fast_workspace};
use super::*;

const SECRET: &[u8] = b"the recovery secret";

/// A library whose directory names the recovery key of the escrow returned with it.
fn set_up(dir: &TempDir) -> (Workspace, RootEscrow) {
    let mut ws = fast_workspace(dir.path());
    let escrow = ws.sign_root_escrow(SECRET, FAST_PARAMS, 1, None).unwrap();
    ws.adopt_recovery_key(&escrow, None).unwrap();
    (ws, escrow)
}

/// The keys of `album_id` as `ws` escrows them now, served as `generation`.
fn album(ws: &Workspace, album_id: Uuid, generation: u64) -> KitAlbum {
    KitAlbum {
        album_id,
        generation,
        sealed: ws.album_key_escrow(&album_id).unwrap(),
    }
}

/// What the server lost, or serves older, stays.
#[test]
fn a_copy_only_grows() {
    let dir = TempDir::new().unwrap();
    let (mut ws, escrow) = set_up(&dir);
    let mut ids: Vec<_> = ["a", "b", "c"]
        .iter()
        .map(|name| ws.create_album(name).unwrap())
        .collect();
    ids.sort();
    assert_eq!(ws.recovery_copy().unwrap(), None);
    let (first, second) = (album(&ws, ids[0], 5), album(&ws, ids[1], 1));
    ws.keep_recovery_copy(&escrow, vec![first.clone(), second.clone()])
        .unwrap();
    let third = album(&ws, ids[2], 1);
    ws.keep_recovery_copy(&escrow, vec![album(&ws, ids[0], 4), third.clone()])
        .unwrap();
    let copy = ws.recovery_copy().unwrap().unwrap();
    assert_eq!(copy.albums, [first, second, third]);
    assert_eq!(copy.root, escrow);
}

/// A server that wants the copies gone serves garbage, another album's keys or an old escrow, each
/// under a high number. None takes the place of what is kept.
#[test]
fn an_album_escrow_the_server_spoiled_is_not_kept() {
    let dir = TempDir::new().unwrap();
    let (mut ws, escrow) = set_up(&dir);
    let trip = ws.create_album("Trip").unwrap();
    let other = ws.create_album("Other").unwrap();
    let old = album(&ws, trip, 9);
    ws.rotate_epoch(trip, &FeedCreates::default()).unwrap();
    let kept = album(&ws, trip, 2);
    ws.keep_recovery_copy(&escrow, vec![kept.clone()]).unwrap();
    let garbage = KitAlbum {
        sealed: vec![7; 96],
        ..old.clone()
    };
    let swapped = KitAlbum {
        album_id: trip,
        ..album(&ws, other, 9)
    };
    for spoiled in [garbage, swapped, old] {
        ws.keep_recovery_copy(&escrow, vec![spoiled]).unwrap();
        let copy = ws.recovery_copy().unwrap().unwrap();
        assert_eq!(copy.albums, std::slice::from_ref(&kept));
    }
}

/// The server cannot put an escrow of its own in the place of the account's.
#[test]
fn an_escrow_the_directory_does_not_name_is_not_kept() {
    let (dir, foreign_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, escrow) = set_up(&dir);
    let trip = ws.create_album("Trip").unwrap();
    let foreign = fast_workspace(foreign_dir.path())
        .sign_root_escrow(b"theirs", FAST_PARAMS, 9, None)
        .unwrap();
    ws.keep_recovery_copy(&foreign, Vec::new()).unwrap();
    assert_eq!(ws.recovery_copy().unwrap(), None);
    ws.keep_recovery_copy(&escrow, Vec::new()).unwrap();
    ws.keep_recovery_copy(&foreign, vec![album(&ws, trip, 1)])
        .unwrap();
    let copy = ws.recovery_copy().unwrap().unwrap();
    assert_eq!(copy.root, escrow);
    assert_eq!(copy.albums.len(), 1);
}

#[test]
fn a_secret_is_checked_without_a_server() {
    let dir = TempDir::new().unwrap();
    let (ws, escrow) = set_up(&dir);
    assert_eq!(ws.check_recovery_secret(SECRET).unwrap(), None);
    ws.keep_recovery_copy(&escrow, Vec::new()).unwrap();
    assert_eq!(
        ws.check_recovery_secret(SECRET).unwrap(),
        Some(VerifyOutcome::Verified)
    );
    assert_eq!(
        ws.check_recovery_secret(b"another").unwrap(),
        Some(VerifyOutcome::NotVerified)
    );
}

/// The kit alone, with the secret, brings the account and its albums back.
#[test]
fn a_kit_and_the_secret_restore_the_account_without_a_server() {
    let (dir, new_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, escrow) = set_up(&dir);
    let trip = ws.create_album("Trip").unwrap();
    let sealed = ws.album_key_escrow(&trip).unwrap();
    ws.keep_recovery_copy(
        &escrow,
        vec![KitAlbum {
            album_id: trip,
            generation: 1,
            sealed,
        }],
    )
    .unwrap();
    let kit = ws.recovery_copy().unwrap().unwrap();
    for (name, bytes) in [
        ("file", kit.to_bytes()),
        ("paper", kit.printed().into_bytes()),
    ] {
        let contents = capsule_core::backup::kit::KitContents::read(&bytes).unwrap();
        let wrapped: WrappedSecret = cbor::from_slice(&contents.blobs.wrapped_master).unwrap();
        let master = capsule_core::backup::recover_master_key(&wrapped, SECRET).unwrap();
        let mut restored = Workspace::create_from_master(
            &new_dir.path().join(name),
            b"new",
            FAST_PARAMS,
            capsule_core::crypto::keys::MasterKey::from_bytes(*master),
            contents.user_id,
            &contents.blobs.sealed_identity,
        )
        .unwrap();
        assert_eq!(restored.user_ik_public(), ws.user_ik_public());
        let albums: Vec<_> = contents
            .albums
            .unwrap_or_default()
            .into_iter()
            .map(|album| (album.album_id, album.sealed))
            .collect();
        let adopted = restored.adopt_album_key_escrows(&albums).unwrap();
        assert_eq!(adopted.adopted, albums.len());
    }
}

/// The server's number for an album is nobody's word. A restored album starts again under a lower
/// one, and a hostile server gives a genuine escrow a huge one: the later epoch is kept in both.
#[test]
fn a_later_epoch_is_kept_whatever_number_the_server_gives() {
    let dir = TempDir::new().unwrap();
    let (mut ws, escrow) = set_up(&dir);
    let trip = ws.create_album("Trip").unwrap();
    ws.keep_recovery_copy(&escrow, vec![album(&ws, trip, u64::MAX)])
        .unwrap();
    ws.rotate_epoch(trip, &FeedCreates::default()).unwrap();
    let later = album(&ws, trip, 1);
    ws.keep_recovery_copy(&escrow, vec![later.clone()]).unwrap();
    assert_eq!(ws.recovery_copy().unwrap().unwrap().albums, [later]);
}

/// What the server lost or went back on is signed above the number it had, so nothing signed before
/// is next, and what it still has is left alone.
#[test]
fn only_the_albums_the_server_lost_are_signed_again() {
    let dir = TempDir::new().unwrap();
    let (mut ws, escrow) = set_up(&dir);
    let mut ids: Vec<_> = ["lost", "behind", "level", "foreign"]
        .iter()
        .map(|name| ws.create_album(name).unwrap())
        .collect();
    let behind = album(&ws, ids[1], 2);
    ws.rotate_epoch(ids[1], &FeedCreates::default()).unwrap();
    let copied: Vec<_> = ids.iter().map(|id| album(&ws, *id, 7)).collect();
    ws.keep_recovery_copy(&escrow, copied.clone()).unwrap();
    let foreign = KitAlbum {
        sealed: vec![7; 96],
        ..copied[3].clone()
    };
    let held = [behind, copied[2].clone(), foreign];
    let mut signed: Vec<_> = ws
        .restored_album_escrows(&held)
        .unwrap()
        .into_iter()
        .map(|(id, bytes)| {
            let escrow =
                capsule_core::crypto::escrow_write::AlbumEscrow::from_bytes(&bytes).unwrap();
            assert!(escrow.verify(id, ws.device_directory()));
            (id, escrow.generation)
        })
        .collect();
    signed.sort();
    let mut expected = vec![(ids[0], 8), (ids[1], 3)];
    expected.sort();
    assert_eq!(signed, expected);

    let lost = ids.remove(0);
    assert_eq!(ws.next_album_generation(&lost, 0).unwrap(), 8);
    assert_eq!(ws.next_album_generation(&lost, 3).unwrap(), 4);
    assert_eq!(ws.next_album_generation(&Uuid::now_v7(), 0).unwrap(), 1);
}
