//! Every way a folder can be, and what the app says to it.

use std::fs;

use capsule_app::recent::Recent;
use tempfile::TempDir;

use super::*;

const PASSPHRASE: &str = "correct horse";

/// A scratch folder with an open library in it, let go again.
fn made() -> (TempDir, PathBuf) {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Photos");
    drop(enter(&path, Step::Create, PASSPHRASE).unwrap());
    (scratch, path)
}

#[test]
fn a_library_is_made_let_go_and_unlocked() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Photos");
    assert_eq!(next_step(&path, Intent::Create), Ok(Step::Create));

    let opened = enter(&path, Step::Create, PASSPHRASE).unwrap();
    assert_eq!(
        (opened.path.as_path(), opened.shelves.len()),
        (path.as_path(), 0)
    );
    opened.session.close();

    // Also for someone who came to make one: it is never made over.
    for intent in [Intent::Open, Intent::Create] {
        assert_eq!(next_step(&path, intent), Ok(Step::Unlock));
    }
    enter(&path, Step::Unlock, PASSPHRASE).unwrap();
}

#[test]
fn an_empty_folder_is_for_a_new_library_alone() {
    let scratch = TempDir::new().unwrap();
    assert_eq!(next_step(scratch.path(), Intent::Create), Ok(Step::Create));
    let refused = next_step(scratch.path(), Intent::Open);
    assert_eq!(refused, Err(Refusal::NoLibrary));
}

#[test]
fn a_folder_with_something_in_it_is_refused_and_left_alone() {
    let scratch = TempDir::new().unwrap();
    let photo = scratch.path().join("photo.jpg");
    fs::write(&photo, "a photo").unwrap();
    for path in [scratch.path(), &photo] {
        assert_eq!(next_step(path, Intent::Create), Err(Refusal::NotEmpty));
        assert_eq!(next_step(path, Intent::Open), Err(Refusal::NoLibrary));
    }
    let refused = enter(scratch.path(), Step::Create, PASSPHRASE).unwrap_err();
    assert_eq!(refused, Refusal::NotEmpty);
    assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 1);
}

#[test]
fn a_library_whose_making_was_cut_off_is_refused_and_left_alone() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("lib");
    init_library(&path, "Photos").unwrap().close().unwrap();
    fs::remove_file(path.join(".library/version.cbor")).unwrap();
    assert_eq!(next_step(&path, Intent::Open), Err(Refusal::NoLibrary));
    assert_eq!(next_step(&path, Intent::Create), Err(Refusal::NotEmpty));
}

#[test]
fn a_library_without_a_passphrase_is_given_one() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Photos");
    init_library(&path, "Photos").unwrap().close().unwrap();
    assert_eq!(next_step(&path, Intent::Open), Ok(Step::Protect));
    drop(enter(&path, Step::Protect, PASSPHRASE).unwrap());
    assert_eq!(next_step(&path, Intent::Open), Ok(Step::Unlock));
    let refused = enter(&path, Step::Unlock, "another").unwrap_err();
    assert_eq!(refused, Refusal::WrongPassphrase);
}

#[test]
fn a_wrong_passphrase_is_told_and_the_library_can_be_tried_again() {
    let (_scratch, path) = made();
    let refused = enter(&path, Step::Unlock, "wrong").unwrap_err();
    assert_eq!(refused, Refusal::WrongPassphrase);
    enter(&path, Step::Unlock, PASSPHRASE).unwrap();
}

#[test]
fn a_library_that_is_open_names_who_has_it() {
    let (_scratch, path) = made();
    let held = enter(&path, Step::Unlock, PASSPHRASE).unwrap();
    let refused = enter(&path, Step::Unlock, PASSPHRASE).unwrap_err();
    assert_eq!(refused, Refusal::InUseHere, "this process is no other one");
    drop(held);
    enter(&path, Step::Unlock, PASSPHRASE).unwrap();

    let other = LibraryError::Locked {
        pid: std::process::id() + 1,
        hostname: "workstation".to_owned(),
        locked_at: 0,
    };
    let named = Refusal::InUse {
        pid: std::process::id() + 1,
        host: "workstation".to_owned(),
    };
    assert_eq!(Refusal::from(other), named);
}

#[test]
fn a_library_that_lost_its_account_file_is_not_given_a_new_one() {
    let (_scratch, path) = made();
    let state = path.join(".library");
    fs::remove_file(state.join("account.cbor")).unwrap();
    let albums = fs::read(state.join("albums.cbor")).unwrap();
    assert_eq!(
        next_step(&path, Intent::Open),
        Err(Refusal::KeysMissing { file: ACCOUNT_FILE })
    );
    for asked in [Step::Unlock, Step::Protect, Step::Create] {
        let refused = enter(&path, asked, PASSPHRASE).unwrap_err();
        assert_eq!(refused, Refusal::KeysMissing { file: ACCOUNT_FILE });
    }
    assert_eq!(fs::read(state.join("albums.cbor")).unwrap(), albums);

    // Any one thing an account made is enough to tell, and with none the library is unused.
    fs::rename(state.join("albums.cbor"), state.join("directory.cbor")).unwrap();
    assert_eq!(
        next_step(&path, Intent::Open),
        Err(Refusal::KeysMissing { file: ACCOUNT_FILE })
    );
    fs::remove_file(state.join("directory.cbor")).unwrap();
    assert_eq!(
        next_step(&path, Intent::Open),
        Err(Refusal::KeysMissing { file: ACCOUNT_FILE })
    );
    fs::remove_file(state.join("albums.seen.cbor")).unwrap();
    fs::remove_dir_all(state.join("docs")).unwrap();
    assert_eq!(next_step(&path, Intent::Open), Ok(Step::Protect));
}

#[test]
fn a_library_that_lost_its_album_keys_is_not_given_new_ones() {
    let (_scratch, path) = made();
    let state = path.join(".library");
    let keys = fs::read(state.join("albums.cbor")).unwrap();
    fs::remove_file(state.join("albums.cbor")).unwrap();
    let missing = Refusal::KeysMissing { file: ALBUMS_FILE };
    assert_eq!(next_step(&path, Intent::Open), Err(missing.clone()));
    assert_eq!(enter(&path, Step::Unlock, PASSPHRASE).unwrap_err(), missing);
    assert!(!state.join("albums.cbor").exists());

    fs::write(state.join("albums.cbor"), keys).unwrap();
    enter(&path, Step::Unlock, PASSPHRASE).unwrap();
}

#[test]
fn a_passphrase_typed_to_open_a_library_never_makes_one() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Photos");
    for asked in [Step::Unlock, Step::Protect] {
        let refused = enter(&path, asked, PASSPHRASE).unwrap_err();
        assert_eq!(refused, Refusal::NoLibrary);
    }
    assert!(!path.exists());

    init_library(&path, "Photos").unwrap().close().unwrap();
    let refused = enter(&path, Step::Unlock, PASSPHRASE).unwrap_err();
    assert_eq!(refused, Refusal::KeysMissing { file: ACCOUNT_FILE });
    assert_eq!(next_step(&path, Intent::Open), Ok(Step::Protect));

    // An attempt to make one that stopped after the first of its two steps is taken up.
    enter(&path, Step::Create, PASSPHRASE).unwrap();
}

#[test]
fn every_error_of_the_library_that_a_user_can_act_on_has_its_own_refusal() {
    let network = LibraryError::NetworkFilesystem {
        root: PathBuf::from("/mnt/nas"),
        kind: "cifs".to_owned(),
    };
    let kind = "cifs".to_owned();
    assert_eq!(Refusal::from(network), Refusal::NetworkFilesystem { kind });

    let newer = [
        LibraryError::CatalogTooNew {
            found: 9,
            supported: 8,
        },
        LibraryError::VersionMismatch {
            found: 2,
            expected: 1,
        },
    ];
    for error in newer {
        let error = OpenError::Library(LifecycleError::Library(error));
        assert_eq!(Refusal::from(error), Refusal::Newer);
    }

    let albums = LifecycleError::AlbumKeysMissing(PathBuf::from("albums.cbor"));
    let albums = Refusal::from(OpenError::Library(albums));
    assert_eq!(albums, Refusal::KeysMissing { file: ALBUMS_FILE });

    let missing = LifecycleError::AccountFileMissing(PathBuf::from("account.cbor"));
    let missing = Refusal::from(OpenError::Library(missing));
    assert_eq!(missing, Refusal::KeysMissing { file: ACCOUNT_FILE });

    // An older layout is not a newer one, and a failure after the unlock is not the passphrase.
    let older = LibraryError::VersionMismatch {
        found: 0,
        expected: 1,
    };
    let album = LifecycleError::Crypto(CryptoError::Auth("album"));
    for refusal in [
        Refusal::from(older),
        Refusal::from(OpenError::DefaultAlbum(album)),
    ] {
        assert!(matches!(refusal, Refusal::Other(_)), "{refusal:?}");
    }
}

#[test]
fn a_library_is_called_after_its_folder() {
    assert_eq!(name_of(Path::new("/home/me/Photos")), "Photos");
    assert_eq!(name_of(Path::new("/")), "/");
}

#[test]
fn a_library_that_was_opened_before_is_opened_again_and_no_other_in_its_place() {
    let (scratch, path) = made();
    let recent = Recent::new(scratch.path().join("recent.json"));
    recent.note(Workspace::library_id(&path).unwrap().unwrap(), &path);
    let entry = recent.read().unwrap().libraries.remove(0);
    let name = || "Photos".to_owned();
    assert_eq!(step_again(&entry), Ok(Step::Unlock));

    fs::rename(&path, scratch.path().join("moved")).unwrap();
    assert_eq!(step_again(&entry), Err(Refusal::Away { name: name() }));
    assert!(!path.exists());
    drop(enter(&path, Step::Create, PASSPHRASE).unwrap());
    assert_eq!(step_again(&entry), Err(Refusal::Another { name: name() }));
    // Nor one that nobody chose a passphrase for yet.
    fs::remove_dir_all(&path).unwrap();
    init_library(&path, "Photos").unwrap().close().unwrap();
    assert_eq!(step_again(&entry), Err(Refusal::Another { name: name() }));
}
