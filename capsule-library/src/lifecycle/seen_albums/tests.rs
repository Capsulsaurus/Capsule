use std::collections::BTreeMap;

use capsule_core::crypto::authority::{AlbumAuthority as _, ReferenceAuthority};
use capsule_core::crypto::keys::{
    AlbumStore, AmkVersion, HybridSigningKey, MasterKey, PersistedAlbum, PersistedAuthority,
};
use tempfile::TempDir;

use super::*;
use crate::album_store::AlbumStoreFile as _;
use crate::lifecycle::{FAST_PARAMS, FeedRecords};

/// A library with one album and a photo in it, one epoch on, with the album as it was stored
/// before.
struct Library {
    dir: TempDir,
    ws: Workspace,
    album: Uuid,
    photo: Uuid,
    earlier: PersistedAlbum,
}

fn library() -> Library {
    let dir = TempDir::new().unwrap();
    let mut ws =
        Workspace::create_with_params(&dir.path().join("lib"), b"passphrase", FAST_PARAMS).unwrap();
    let album = ws.create_album("Trip").unwrap();
    let file = dir.path().join("photo.jpg");
    fs::write(&file, b"\xFF\xD8\xFF a photo").unwrap();
    let photo = ws.import_asset(album, &file).unwrap();
    let earlier = ws
        .album_store_snapshot()
        .unwrap()
        .get(&album)
        .unwrap()
        .clone();
    ws.rotate_epoch(album, &FeedRecords::default()).unwrap();
    Library {
        dir,
        ws,
        album,
        photo,
        earlier,
    }
}

impl Library {
    /// Open the library again with `album` in its keystore.
    fn reopen_with(&mut self, album: PersistedAlbum) {
        let mut store = self.ws.album_store_snapshot().unwrap();
        store.upsert(album);
        store.save(&self.ws.root, &self.ws.account).unwrap();
        self.reopen();
    }

    fn reopen(&mut self) {
        let root = self.ws.root.clone();
        // The lock goes with the workspace, so it is closed first.
        let elsewhere = Workspace::create_with_params(
            &self.dir.path().join(Uuid::now_v7().to_string()),
            b"passphrase",
            FAST_PARAMS,
        );
        drop(std::mem::replace(&mut self.ws, elsewhere.unwrap()));
        self.ws = Workspace::open(&root, b"passphrase", FAST_PARAMS).unwrap();
    }

    fn ceiling(&self) -> Option<u32> {
        let authority = self.ws.authority(&self.album).ok()?;
        Some(authority.epoch_ceiling().0)
    }

    fn stored(&self) -> PersistedAlbum {
        let store = AlbumStore::load(&self.ws.root, &self.ws.account).unwrap();
        store.unwrap().get(&self.album).unwrap().clone()
    }

    /// The photo opens, and the album takes neither a change nor a rotation.
    fn is_read_only(&mut self) {
        assert_eq!(self.ceiling(), None);
        assert!(self.ws.read_plaintext(&self.photo).is_ok());
        assert!(self.ws.set_caption(&self.photo, "x").is_err());
        assert!(
            self.ws
                .rotate_epoch(self.album, &FeedRecords::default())
                .is_err()
        );
    }
}

fn admin_of(album: &PersistedAlbum) -> &SignedEpochLedger {
    match &album.authority {
        Some(PersistedAuthority::Reference(ledger)) => ledger,
        _ => panic!("the album has a ledger"),
    }
}

/// An earlier state of the keystore verifies, and is not used. The album stays readable, its ledger
/// is kept as it was read, and the escrow of the newest epoch brings the album back.
#[test]
fn a_rewound_ledger_is_kept_and_not_used_until_the_escrow_brings_the_newest() {
    let mut library = library();
    let album = library.album;
    let escrow = library.ws.album_key_escrow(&album).unwrap();
    library.reopen_with(library.earlier.clone());

    library.is_read_only();
    library.ws.create_album("Another").unwrap();
    assert_eq!(admin_of(&library.stored()).ceiling, 1);

    let taken = library
        .ws
        .take_newer_epochs(&BTreeMap::from([(album, escrow)]));
    assert_eq!(taken.unwrap(), [album]);
    assert_eq!(library.ceiling(), Some(2));
    library.ws.set_caption(&library.photo, "Lake").unwrap();
    library.reopen();
    assert_eq!(library.ceiling(), Some(2));
}

/// A ledger signed again, every epoch of it, under another key verifies under that key, and is not
/// used either. No escrow puts that right.
#[test]
fn a_ledger_signed_under_another_admin_key_is_kept_and_not_used() {
    let mut library = library();
    let mut resigned = library.stored();
    let admin = HybridSigningKey::from_seed_bytes(&[5; 32], &[6; 32]);
    let mut authority = ReferenceAuthority::new(library.album, admin.verifying_key());
    for entry in &admin_of(&resigned).entries {
        authority.attest_epoch(&admin, AmkVersion(entry.epoch), &entry.write_tier_pub, true);
    }
    assert_eq!(authority.epoch_ceiling().0, 2);
    let forged = authority.to_ledger();
    resigned.authority = Some(PersistedAuthority::Reference(Box::new(forged.clone())));
    let escrow = library.ws.album_key_escrow(&library.album).unwrap();
    library.reopen_with(resigned);

    library.is_read_only();
    assert_eq!(admin_of(&library.stored()).admin_pub, forged.admin_pub);
    let escrowed = BTreeMap::from([(library.album, escrow)]);
    assert!(library.ws.take_newer_epochs(&escrowed).unwrap().is_empty());
    library.is_read_only();
}

/// A record that does not read is no first contact: no ledger is used, and the record is left as it
/// is. A library without one, as an earlier build left it, takes its albums as they are.
#[test]
fn a_damaged_record_is_no_first_contact_and_a_missing_one_is() {
    let mut library = library();
    let record = library.ws.seen_albums_path();
    let good = fs::read(&record).unwrap();
    fs::write(&record, b"\xff").unwrap();
    library.reopen();
    library.is_read_only();
    assert_eq!(fs::read(&record).unwrap(), b"\xff");

    fs::remove_file(&record).unwrap();
    library.reopen();
    assert_eq!(library.ceiling(), Some(2));
    assert_eq!(fs::read(&record).unwrap(), good);
}

/// A crash after the keystore was written leaves the record an epoch behind. The next open brings
/// it up.
#[test]
fn a_record_left_behind_by_a_crash_is_brought_up_by_the_next_open() {
    let mut library = library();
    let record = library.ws.seen_albums_path();
    let behind = fs::read(&record).unwrap();
    library
        .ws
        .rotate_epoch(library.album, &FeedRecords::default())
        .unwrap();
    let current = fs::read(&record).unwrap();
    assert_ne!(behind, current);
    fs::write(&record, &behind).unwrap();
    library.reopen();
    assert_eq!(library.ceiling(), Some(3));
    assert_eq!(fs::read(&record).unwrap(), current);
}

/// An escrow is held against the record as the keystore is, and so is a backup's ledger. The keys
/// and the photos of an older backup are taken, and its ledger is not used.
#[test]
fn an_older_escrow_or_backup_gives_its_keys_and_photos_and_not_its_ledger() {
    let mut library = library();
    let album = library.album;
    let older = {
        let mut store = library.ws.album_store_snapshot().unwrap();
        store.upsert(library.earlier.clone());
        let mut old = twin(&library);
        old.apply_album_store(&store);
        old
    };
    let escrow = older.album_key_escrow(&album).unwrap();
    let archive = library.dir.path().join("older.tar");
    let mut exporter = older;
    let file = library.dir.path().join("photo.jpg");
    let photo = exporter.import_asset(album, &file).unwrap();
    exporter
        .export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();

    // A library that remembers the album and lost its keystore entry.
    let remembers = |library: &Library| {
        let mut ws = twin(library);
        ws.extend_account_directory(&exporter.directory).unwrap();
        fs::copy(library.ws.seen_albums_path(), ws.seen_albums_path()).unwrap();
        ws
    };
    let mut ws = remembers(&library);
    let adopted = ws.adopt_album_key_escrows(&[(album, escrow)]).unwrap();
    assert_eq!(adopted.adopted, 1);
    assert!(ws.albums[&album].amks.contains_key(&1));
    assert!(ws.authority(&album).is_err());

    let mut ws = remembers(&library);
    let import = ws.import_backup(&archive, b"pw").unwrap();
    assert_eq!((import.added, import.refused.len()), (1, 0), "{import:?}");
    assert!(ws.read_plaintext(&photo).is_ok());
    assert!(ws.authority(&album).is_err());

    // The library that has the album goes on with its own ledger.
    library
        .ws
        .extend_account_directory(&exporter.directory)
        .unwrap();
    let import = library.ws.import_backup(&archive, b"pw").unwrap();
    assert_eq!(import.refused.len(), 0, "{import:?}");
    assert_eq!(library.ceiling(), Some(2));
}

/// Another device of the library's account, with no album.
fn twin(library: &Library) -> Workspace {
    let ws = &library.ws;
    let mut twin = Workspace::create_from_master(
        &library.dir.path().join(Uuid::now_v7().to_string()),
        b"passphrase",
        FAST_PARAMS,
        MasterKey::from_bytes(*ws.account.master.as_bytes()),
        ws.user_id(),
        &ws.sealed_identity(),
    )
    .unwrap();
    twin.extend_account_directory(&ws.directory).unwrap();
    twin
}
