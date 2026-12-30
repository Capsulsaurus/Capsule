use std::fs;

use capsule_core::crypto::verify_asset::VerifyOutcome;
use tempfile::TempDir;

use super::super::{FAST_PARAMS, fast_workspace};
use super::*;

/// A second device of the same account, holding `album`'s keys as the first does.
fn second_device(a: &Workspace, dir: &Path) -> Workspace {
    let mut b = Workspace::create_from_master(
        dir,
        b"device b",
        FAST_PARAMS,
        capsule_core::crypto::keys::MasterKey::from_bytes(*a.account.master.as_bytes()),
        a.user_id(),
        &a.sealed_identity(),
    )
    .unwrap();
    b.apply_album_store(&a.album_store_snapshot().unwrap());
    b.persist_albums().unwrap();
    b
}

/// #667: the album's name lives in its signed record from creation, survives a reopen, and
/// a rename is a stamped write.
#[test]
fn album_name_and_labels_live_in_the_signed_record() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    assert_eq!(ws.album_doc(&album).unwrap().current_name(), Some("Trip"));

    ws.rename_album(album, "  Lisbon 2026 ").unwrap();
    ws.add_album_label(album, "family").unwrap();
    ws.add_album_label(album, "summer").unwrap();
    assert_eq!(ws.remove_album_label(album, "summer").unwrap(), 1);
    assert_eq!(ws.remove_album_label(album, "absent").unwrap(), 0);
    assert!(matches!(
        ws.add_album_label(album, "   "),
        Err(LifecycleError::InvalidLabel(_))
    ));

    drop(ws);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.albums(), vec![(album, "Lisbon 2026".to_string())]);
    let doc = ws.album_doc(&album).unwrap();
    assert!(doc.verify(ws.device_directory()));
    assert_eq!(doc.labels.value(), BTreeSet::from(["family".to_string()]));
}

/// Creation applies the same label rule to the name as a rename does: a name a rename
/// would refuse is refused before any key is minted, and an accepted one is stored
/// normalized in both the keystore and the record.
#[test]
fn creation_and_rename_apply_the_same_name_rule() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let too_long = "x".repeat(257);
    for bad in ["", "   ", too_long.as_str()] {
        assert!(matches!(
            ws.create_album(bad),
            Err(LifecycleError::InvalidLabel(_))
        ));
    }
    assert!(ws.albums().is_empty(), "a refused name mints no album");

    let album = ws.create_album("  Spaced  ").unwrap();
    assert_eq!(ws.albums(), vec![(album, "Spaced".to_string())]);
    assert_eq!(ws.album_doc(&album).unwrap().current_name(), Some("Spaced"));
    for bad in ["", "   ", too_long.as_str()] {
        assert!(matches!(
            ws.rename_album(album, bad),
            Err(LifecycleError::InvalidLabel(_))
        ));
    }
}

/// An album that predates its record reads its keystore name under the legacy stamp, so
/// any real rename wins over it.
#[test]
fn an_album_without_a_record_reads_its_keystore_name() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Old").unwrap();
    fs::remove_file(album_doc_path(lib.path(), &album)).unwrap();
    let doc = ws.album_doc(&album).unwrap();
    assert_eq!(doc.current_name(), Some("Old"));
    assert_eq!(
        doc.name.current.as_ref().unwrap().ts,
        LEGACY_NAME_TS,
        "a legacy name is stamped at the epoch"
    );
    ws.rename_album(album, "New").unwrap();
    assert_eq!(ws.albums(), vec![(album, "New".to_string())]);
}

/// The document written for an album that has none loses to one that another device holds, whatever
/// the clocks say, and never replaces one that is there.
#[test]
fn a_missing_album_document_is_written_and_overrides_no_name() {
    let (lib_a, lib_b) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut a = fast_workspace(lib_a.path());
    let album = a.create_album("Trip").unwrap();
    let mut b = second_device(&a, lib_b.path());
    let listing_both = b
        .extend_account_directory(a.device_directory())
        .unwrap()
        .expect("b is new to the directory");
    a.adopt_directory(listing_both).unwrap();
    b.rename_album(album, "Its real name").unwrap();
    b.add_album_label(album, "family").unwrap();
    let from_b = b.seal_album_doc(&album).unwrap();

    // As a kill leaves it: the write that did not finish is there, and nothing else.
    let path = album_doc_path(lib_a.path(), &album);
    let unfinished = path.with_extension("cbor.tmp");
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
    fs::create_dir(path.parent().unwrap()).unwrap();
    fs::write(&unfinished, b"half").unwrap();
    a.write_missing_album_doc(&album).unwrap();
    assert_eq!(a.album_doc(&album).unwrap().current_name(), Some("Trip"));
    assert!(!unfinished.exists(), "the write took its place");
    let written = fs::read(&path).unwrap();
    a.write_missing_album_doc(&album).unwrap();
    assert_eq!(fs::read(&path).unwrap(), written);

    a.apply_remote_album_doc(album, &from_b).unwrap();
    assert_eq!(a.albums(), vec![(album, "Its real name".to_string())]);
    assert_eq!(
        a.album_labels(&album).unwrap(),
        BTreeSet::from(["family".to_string()])
    );
}

/// Two devices rename and label the same album concurrently; exchanging the sealed records
/// in either order converges both on the later name and the union of the labels.
#[test]
fn concurrent_album_edits_converge_through_sealed_records() {
    let (lib_a, lib_b) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut a = fast_workspace(lib_a.path());
    let album = a.create_album("Trip").unwrap();
    let mut b = second_device(&a, lib_b.path());
    let listing_both = b
        .extend_account_directory(a.device_directory())
        .unwrap()
        .expect("b is new to the directory");
    // Until a has the directory that lists b, it cannot say whose record this is.
    let too_early = b.seal_album_doc(&album).unwrap();
    assert!(matches!(
        a.apply_remote_album_doc(album, &too_early),
        Err(LifecycleError::UnverifiedDocument(id)) if id == album
    ));
    a.adopt_directory(listing_both).unwrap();

    a.add_album_label(album, "beach").unwrap();
    b.add_album_label(album, "family").unwrap();
    a.rename_album(album, "From A").unwrap();
    b.rename_album(album, "From B").unwrap();

    let from_a = a.seal_album_doc(&album).unwrap();
    let from_b = b.seal_album_doc(&album).unwrap();
    a.apply_remote_album_doc(album, &from_b).unwrap();
    b.apply_remote_album_doc(album, &from_a).unwrap();

    // Both renamed their second version, so the device id decides.
    let device = |ws: &Workspace| ws.account.device.device_id;
    let name = if device(&a) > device(&b) {
        "From A"
    } else {
        "From B"
    };
    for ws in [&a, &b] {
        assert_eq!(ws.albums(), vec![(album, name.to_string())]);
        assert_eq!(
            ws.album_labels(&album).unwrap(),
            BTreeSet::from(["beach".to_string(), "family".to_string()])
        );
    }
    // Replaying a stale record changes nothing.
    let version = a.album_doc(&album).unwrap().version;
    assert_eq!(
        a.apply_remote_album_doc(album, &from_a).unwrap(),
        Merged::Stale
    );
    assert_eq!(a.albums(), vec![(album, name.to_string())]);
    assert_eq!(a.album_doc(&album).unwrap().version, version);
}

/// A device remembers across a reopen which versions it verified, so an old one is refused
/// however long ago it was taken. A record that was lost is restored from any version.
#[test]
fn an_old_album_record_is_refused_after_a_reopen() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let oldest = ws.seal_album_doc(&album).unwrap();
    for name in ["Lisbon", "Porto", "Faro"] {
        ws.rename_album(album, name).unwrap();
    }
    drop(ws);
    let mut ws = Workspace::open(lib.path(), b"passphrase", crate::lifecycle::FAST_PARAMS).unwrap();
    let newest = ws.album_doc(&album).unwrap();
    assert_eq!(newest.version, 4);
    let newest_sealed = ws.seal_album_doc(&album).unwrap();
    assert_eq!(
        ws.apply_remote_album_doc(album, &oldest).unwrap(),
        Merged::Stale
    );
    assert_eq!(ws.album_doc(&album).unwrap(), newest);

    fs::remove_file(album_doc_path(lib.path(), &album)).unwrap();
    assert_ne!(
        ws.apply_remote_album_doc(album, &oldest).unwrap(),
        Merged::Stale
    );
    assert_ne!(
        ws.apply_remote_album_doc(album, &newest_sealed).unwrap(),
        Merged::Stale,
        "a version verified before the loss is taken again"
    );
    assert_eq!(ws.album_doc(&album).unwrap().current_name(), Some("Faro"));
}

/// A record signed by another account is refused, and a record sealed for another album
/// does not open.
#[test]
fn a_foreign_album_record_is_refused() {
    let (lib_a, lib_c) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut a = fast_workspace(lib_a.path());
    let album = a.create_album("Trip").unwrap();
    let other = a.create_album("Other").unwrap();

    // Another account that somehow holds the same album keys.
    let mut c = fast_workspace(lib_c.path());
    c.apply_album_store(&a.album_store_snapshot().unwrap());
    c.persist_albums().unwrap();
    c.rename_album(album, "Hijacked").unwrap();
    let forged = c.seal_album_doc(&album).unwrap();
    assert!(matches!(
        a.apply_remote_album_doc(album, &forged),
        Err(LifecycleError::UnverifiedDocument(id)) if id == album
    ));
    assert!(a.apply_remote_album_doc(other, &forged).is_err());
    assert_eq!(a.album_doc(&album).unwrap().current_name(), Some("Trip"));
}

/// A persisted album record that was altered after signing, or filed under another album's
/// id, is refused when read rather than trusted; one that does not decode is a document
/// error.
#[test]
fn a_tampered_persisted_album_record_is_refused() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let other = ws.create_album("Other").unwrap();
    let path = album_doc_path(lib.path(), &album);

    let mut doc = ws.album_doc(&album).unwrap();
    doc.name.set("Hijacked".into(), ws.document_stamp(1));
    fs::write(&path, doc.to_canonical_vec()).unwrap();
    assert!(matches!(
        ws.album_doc(&album),
        Err(LifecycleError::UnverifiedDocument(id)) if id == album
    ));

    fs::copy(album_doc_path(lib.path(), &other), &path).unwrap();
    assert!(matches!(
        ws.album_doc(&album),
        Err(LifecycleError::UnverifiedDocument(id)) if id == album
    ));

    fs::write(&path, b"not a record").unwrap();
    assert!(matches!(
        ws.album_doc(&album),
        Err(LifecycleError::Document(_))
    ));
}

/// #998: `albums()` lists the album with the most recent visible asset first, an album with
/// none by its creation time, and follows capture-date edits and hiding with no extra write.
#[test]
fn albums_are_listed_by_their_most_recent_visible_asset() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let img = src.path().join("p.jpg");
    fs::write(&img, b"\xFF\xD8\xFF album order bytes").unwrap();

    let mut ws = fast_workspace(lib.path());
    let minted_at = |secs| Uuid::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, secs, 0));
    let older = ws
        .create_album_with_id(minted_at(1_500_000_000), "Older")
        .unwrap();
    let newer = ws
        .create_album_with_id(minted_at(2_000_000_000), "Newer")
        .unwrap();
    let names =
        |ws: &Workspace| -> Vec<Uuid> { ws.albums().into_iter().map(|(id, _)| id).collect() };
    assert_eq!(
        names(&ws),
        vec![newer, older],
        "empty albums rank by creation time"
    );

    let asset = ws.import_asset(older, &img).unwrap();
    ws.set_capture_timestamp(&asset, jiff::Timestamp::from_second(4_000_000_000).unwrap())
        .unwrap();
    assert_eq!(
        names(&ws),
        vec![older, newer],
        "the latest capture ranks first"
    );

    ws.set_capture_timestamp(&asset, jiff::Timestamp::from_second(1_000_000_000).unwrap())
        .unwrap();
    assert_eq!(
        names(&ws),
        vec![newer, older],
        "an old capture ranks below a new album"
    );

    ws.set_capture_timestamp(&asset, jiff::Timestamp::from_second(4_000_000_000).unwrap())
        .unwrap();
    ws.set_hidden(&asset, true).unwrap();
    assert_eq!(
        names(&ws),
        vec![newer, older],
        "a hidden asset does not rank its album"
    );
}

#[test]
fn epoch_rotation_keeps_old_assets_verifiable_and_backs_up() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let a = src.path().join("a.jpg");
    let b = src.path().join("b.jpg");
    fs::write(&a, b"\xFF\xD8\xFF first photo, written at epoch 1").unwrap();
    fs::write(&b, b"\xFF\xD8\xFF second photo, written at epoch 2").unwrap();

    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();

    // Import at epoch 1, rotate the album, import at epoch 2.
    let id_a = ws.import_asset(album, &a).unwrap();
    assert_eq!(ws.rotate_epoch(album, &FeedRecords::default()).unwrap(), 2);
    let id_b = ws.import_asset(album, &b).unwrap();

    // Each asset recorded the epoch it was written under...
    let epoch_of = |ws: &Workspace, id| {
        ws.asset(id).unwrap().chain.records()[0]
            .manifest
            .core
            .amk_version
    };
    assert_eq!(epoch_of(&ws, &id_a), AmkVersion(1));
    assert_eq!(epoch_of(&ws, &id_b), AmkVersion(2));
    // ...and BOTH still verify — the pre-rotation asset under its original epoch key (the
    // regression guard for the `current_epoch` file-key bug).
    assert_eq!(ws.verify(&id_a).unwrap(), VerifyOutcome::Accept);
    assert_eq!(ws.verify(&id_b).unwrap(), VerifyOutcome::Accept);

    // A cross-epoch backup escrows each asset's own-epoch AMK; restore into a fresh library
    // is byte-equal for both (guards the export file-key / blob-key / escrow-value epochs).
    let backup_path = src.path().join("backup.tar");
    ws.export_backup_with_params(&backup_path, b"recovery-pass", FAST_PARAMS)
        .unwrap();

    let fresh = TempDir::new().unwrap();
    let mut ws2 = fast_workspace(fresh.path());
    // Verified against the directory that lists the device that signed them.
    ws2.directory = ws.directory.clone();
    let added = ws2
        .import_backup(&backup_path, b"recovery-pass")
        .unwrap()
        .added;
    assert_eq!(added, 2);
    assert_eq!(
        ws2.read_plaintext(&id_a).unwrap(),
        ws.read_plaintext(&id_a).unwrap()
    );
    assert_eq!(
        ws2.read_plaintext(&id_b).unwrap(),
        ws.read_plaintext(&id_b).unwrap()
    );
}

/// Every album's escrow, keyed as the server lists them.
fn escrows_of(ws: &Workspace) -> BTreeMap<Uuid, Vec<u8>> {
    ws.albums()
        .into_iter()
        .map(|(id, _)| (id, ws.album_key_escrow(&id).unwrap()))
        .collect()
}

/// #741: an album is stored while the server lacks its escrow, current once it holds it, and
/// stored again once an epoch is rotated in — the escrow only ever grows. Bytes that do not
/// open as the album are left alone and the album reported uncovered, never overwritten.
#[test]
fn an_album_key_escrow_is_stored_until_it_holds_the_current_state() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let default = ws.default_album_id();
    ws.ensure_album(default, "Imports").unwrap();
    let trip = ws.create_album("Trip").unwrap();
    let mut both = vec![default, trip];
    both.sort();

    let plan = ws.plan_album_key_escrows(&BTreeMap::new()).unwrap();
    assert_eq!(plan.to_store, both);
    let mut escrowed = escrows_of(&ws);
    let plan = ws.plan_album_key_escrows(&escrowed).unwrap();
    assert!(plan.to_store.is_empty());
    assert_eq!(plan.current, 2);

    ws.rotate_epoch(trip, &FeedRecords::default()).unwrap();
    assert_eq!(
        ws.plan_album_key_escrows(&escrowed).unwrap().to_store,
        vec![trip],
        "a rotated-in epoch strictly extends the escrow"
    );

    escrowed.insert(trip, ws.album_key_escrow(&trip).unwrap());
    escrowed.insert(default, b"not an escrow".to_vec());
    let plan = ws.plan_album_key_escrows(&escrowed).unwrap();
    assert!(
        plan.to_store.is_empty(),
        "an unreadable escrow is never overwritten"
    );
    assert_eq!(plan.uncovered, vec![default]);
    assert!(matches!(
        ws.album_key_escrow(&Uuid::now_v7()),
        Err(LifecycleError::NotFound(_))
    ));
}

/// #741 D1: a device **behind** the escrow — it holds fewer epochs of an album than another
/// device escrowed — never replaces it, so a later recovery keeps every epoch; and two
/// devices that each rotated independently leave the escrow alone and report the album
/// uncovered rather than one dropping the other's epoch.
#[test]
fn a_device_behind_or_diverged_from_the_escrow_never_shrinks_it() {
    let src = TempDir::new().unwrap();
    let mut a = fast_workspace(src.path());
    let trip = a.create_album("Trip").unwrap();
    let at_epoch_1: Vec<(Uuid, Vec<u8>)> = escrows_of(&a).into_iter().collect();

    // B is recovered while the album is at epoch 1; A then rotates and escrows epoch 2.
    let dst = TempDir::new().unwrap();
    let mut b = recovered_from(&a, dst.path());
    b.adopt_album_key_escrows(&at_epoch_1).unwrap();
    a.rotate_epoch(trip, &FeedRecords::default()).unwrap();
    let ahead = escrows_of(&a);

    let plan = b.plan_album_key_escrows(&ahead).unwrap();
    assert!(
        plan.to_store.is_empty(),
        "B's epoch-1 state would shrink A's"
    );
    assert!(
        plan.uncovered.is_empty(),
        "every epoch B holds is in A's escrow"
    );
    assert_eq!(plan.current, 1);

    // B rotates on its own: epoch 2 under another key. Neither may replace the other.
    b.rotate_epoch(trip, &FeedRecords::default()).unwrap();
    let plan = b.plan_album_key_escrows(&ahead).unwrap();
    assert!(plan.to_store.is_empty());
    assert_eq!(plan.uncovered, vec![trip]);

    // A recovery from what the server holds still opens both of A's epochs.
    let again = TempDir::new().unwrap();
    let mut c = recovered_from(&a, again.path());
    c.adopt_album_key_escrows(&ahead.into_iter().collect::<Vec<_>>())
        .unwrap();
    assert_eq!(c.albums[&trip].amks, a.albums[&trip].amks);
}

/// #741: a library created from the master key alone adopts every escrowed album whole —
/// every epoch, its signing keys and its authority — so `ensure_album` resolves the default
/// album rather than minting over it, the recovered device can still author into it, and its
/// own escrows match the ones it adopted.
#[test]
fn a_recovered_library_adopts_every_escrowed_album_before_ensure_album() {
    let src = TempDir::new().unwrap();
    let mut a = fast_workspace(src.path());
    let default = a.default_album_id();
    a.ensure_album(default, "Imports").unwrap();
    let trip = a.create_album("Trip").unwrap();
    a.rotate_epoch(trip, &FeedRecords::default()).unwrap();
    let escrowed: Vec<(Uuid, Vec<u8>)> = escrows_of(&a).into_iter().collect();

    let dst = TempDir::new().unwrap();
    let mut b = Workspace::create_from_master(
        dst.path(),
        b"device b",
        FAST_PARAMS,
        capsule_core::crypto::keys::MasterKey::from_bytes(*a.account.master.as_bytes()),
        a.user_id(),
        &a.sealed_identity(),
    )
    .unwrap();
    assert!(b.albums().is_empty());
    let adopted = b.adopt_album_key_escrows(&escrowed).unwrap();
    assert_eq!(
        adopted,
        AdoptedAlbumKeys {
            adopted: 2,
            epochs: 3,
            already_held: 0,
            unopenable: 0,
        }
    );
    assert_eq!(b.albums(), a.albums());
    assert_eq!(b.albums[&trip].amks, a.albums[&trip].amks);
    assert_eq!(b.albums[&trip].current_epoch, 2);

    b.ensure_album(default, "Imports").unwrap();
    assert_eq!(
        b.albums[&default].amks, a.albums[&default].amks,
        "ensure_album resolved the escrowed default album and minted nothing"
    );
    let plan = b.plan_album_key_escrows(&escrows_of(&a)).unwrap();
    assert!(
        plan.to_store.is_empty() && plan.uncovered.is_empty(),
        "the recovered library escrows exactly what it adopted"
    );

    // It writes into the adopted album under the escrowed epoch, and the asset verifies.
    let file = dst.path().join("photo.bin");
    fs::write(&file, b"recovered device bytes").unwrap();
    let asset = b.import_asset(trip, &file).unwrap();
    assert_eq!(b.verify(&asset).unwrap(), VerifyOutcome::Accept);

    // Adopting again holds what it has, and the adoption survives a reopen.
    let again = b.adopt_album_key_escrows(&escrowed).unwrap();
    assert_eq!(again.adopted, 0);
    assert_eq!(again.already_held, 2);
    drop(b);
    let b = Workspace::open(dst.path(), b"device b", FAST_PARAMS).unwrap();
    assert_eq!(b.albums(), a.albums());
}

/// A library created from `a`'s master key and identity, holding no album yet.
fn recovered_from(a: &Workspace, dir: &Path) -> Workspace {
    Workspace::create_from_master(
        dir,
        b"device b",
        FAST_PARAMS,
        capsule_core::crypto::keys::MasterKey::from_bytes(*a.account.master.as_bytes()),
        a.user_id(),
        &a.sealed_identity(),
    )
    .unwrap()
}

/// #741: an escrow that opens but is inconsistent — served under another album's id —
/// refuses the whole adoption, and nothing is persisted: a library missing one album would
/// mint over it at the next `ensure_album`.
#[test]
fn an_inconsistent_escrow_refuses_the_whole_adoption() {
    let src = TempDir::new().unwrap();
    let mut a = fast_workspace(src.path());
    let default = a.default_album_id();
    a.ensure_album(default, "Imports").unwrap();
    let trip = a.create_album("Trip").unwrap();

    let dst = TempDir::new().unwrap();
    let mut b = recovered_from(&a, dst.path());
    let escrowed = vec![
        (default, a.album_key_escrow(&default).unwrap()),
        (Uuid::now_v7(), a.album_key_escrow(&trip).unwrap()),
    ];
    assert!(matches!(
        b.adopt_album_key_escrows(&escrowed),
        Err(LifecycleError::AlbumStore(
            AlbumStoreError::EscrowAlbumMismatch { .. }
        ))
    ));
    assert!(b.albums().is_empty());
    drop(b);
    let b = Workspace::open(dst.path(), b"device b", FAST_PARAMS).unwrap();
    assert!(b.albums().is_empty(), "nothing was persisted");
}

/// #741: an escrow sealed under another master key — left by another library of the account
/// whose escrow was replaced — is skipped and counted, and the rest are adopted: refusing it
/// would lock the account out of recovery, since nothing removes it.
#[test]
fn an_escrow_under_another_master_key_is_skipped_not_fatal() {
    let src = TempDir::new().unwrap();
    let mut a = fast_workspace(src.path());
    let trip = a.create_album("Trip").unwrap();
    let other = TempDir::new().unwrap();
    let mut stranger = fast_workspace(other.path());
    let theirs = stranger.create_album("Theirs").unwrap();

    let dst = TempDir::new().unwrap();
    let mut b = recovered_from(&a, dst.path());
    let escrowed = vec![
        (trip, a.album_key_escrow(&trip).unwrap()),
        (theirs, stranger.album_key_escrow(&theirs).unwrap()),
    ];
    let report = b.adopt_album_key_escrows(&escrowed).unwrap();
    assert_eq!(report.adopted, 1);
    assert_eq!(report.unopenable, 1);
    assert_eq!(b.albums(), a.albums());
    assert!(!b.has_album(&theirs));
}

/// Leave `album`'s ledger in the keystore of `ws` as a build that signed other bytes left it,
/// and return the album as persisted.
fn sign_as_an_earlier_build(ws: &Workspace, album: Uuid) -> PersistedAlbum {
    use capsule_core::crypto::signed_kind::SignedKind;

    let mut store = ws.album_store_snapshot().unwrap();
    let mut persisted = store.get(&album).unwrap().clone();
    let admin = persisted.admin_key().unwrap().unwrap();
    let Some(PersistedAuthority::Reference(ledger)) = &mut persisted.authority else {
        panic!("a new album has a reference ledger");
    };
    for entry in &mut ledger.entries {
        entry.admin_sig = admin.sign(SignedKind::AlbumDoc, b"other bytes");
    }
    assert!(matches!(
        ledger_of(&persisted).restore(album, &persisted.held_epochs(), &ws.device_signer),
        Err(AlbumStoreError::LedgerRejected(_))
    ));
    store.upsert(persisted.clone());
    store.save(&ws.root, &ws.account).unwrap();
    persisted
}

fn ledger_of(album: &PersistedAlbum) -> &PersistedAuthority {
    album.authority.as_ref().expect("an authority")
}

fn encoded(album: &PersistedAlbum) -> Vec<u8> {
    capsule_core::cbor::to_canonical_vec(album).unwrap()
}

/// An authority this build refuses is a healthy signed ledger to the build that wrote it. The
/// keystore is rewritten whole, so each write must carry it, byte for byte, with the album's keys.
#[test]
fn a_refused_authority_survives_every_write_of_the_keystore() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let older = encoded(&sign_as_an_earlier_build(&ws, album));
    drop(ws);

    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert!(ws.authority(&album).is_err());
    let on_disk = |ws: &Workspace| {
        let store = AlbumStore::load(&ws.root, &ws.account).unwrap().unwrap();
        store.get(&album).unwrap().clone()
    };

    // A rotation is refused before it mints keys, which the next write would otherwise persist
    // over the album's own.
    assert!(matches!(
        ws.rotate_epoch(album, &FeedRecords::default()),
        Err(LifecycleError::NotFound(_))
    ));
    let other = ws.create_album("Another").unwrap();
    assert_eq!(encoded(&on_disk(&ws)), older, "after a create");
    ws.rotate_epoch(other, &FeedRecords::default()).unwrap();
    assert_eq!(encoded(&on_disk(&ws)), older, "after a rotation");

    ws.rename_album(album, "Lisbon").unwrap();
    let renamed = on_disk(&ws);
    assert_eq!(renamed.name, "Lisbon");
    let authority =
        |album: &PersistedAlbum| capsule_core::cbor::to_canonical_vec(ledger_of(album)).unwrap();
    let before: PersistedAlbum = capsule_core::cbor::from_slice(&older).unwrap();
    assert_eq!(authority(&renamed), authority(&before), "after a rename");

    // And over another open.
    drop(ws);
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    ws.create_album("A third").unwrap();
    assert_eq!(authority(&on_disk(&ws)), authority(&before));
}

/// #1763: one album whose authority this build refuses costs a recovery nothing but that album's
/// writes. Its content keys, every other album and the refused bytes arrive.
#[test]
fn a_recovery_keeps_a_refused_authority_beside_the_healthy_albums() {
    let src = TempDir::new().unwrap();
    let mut a = fast_workspace(src.path());
    let refused = a.create_album("Refused").unwrap();
    let healthy = a.create_album("Healthy").unwrap();
    let healthy_escrows = escrows_of(&a);
    let mut older = sign_as_an_earlier_build(&a, refused);
    // Its MLS group is the first device's own and stays there.
    older.group = None;
    older.epoch_opened_at = None;
    drop(a);
    let a = Workspace::open(src.path(), b"passphrase", FAST_PARAMS).unwrap();

    // The refused copy never takes the place of an escrow that works, and is stored where the
    // server holds none: the content keys are in it.
    let plan = a.plan_album_key_escrows(&healthy_escrows).unwrap();
    assert_eq!((plan.to_store, plan.uncovered), (vec![], vec![]));
    assert_eq!(plan.current, 2);
    let mut both = vec![refused, healthy];
    both.sort();
    assert_eq!(
        a.plan_album_key_escrows(&BTreeMap::new()).unwrap().to_store,
        both
    );

    let dst = TempDir::new().unwrap();
    let mut b = recovered_from(&a, dst.path());
    let escrowed: Vec<_> = escrows_of(&a).into_iter().collect();
    assert_eq!(b.adopt_album_key_escrows(&escrowed).unwrap().adopted, 2);
    assert!(b.authority(&healthy).is_ok());
    assert!(b.authority(&refused).is_err());
    assert_eq!(b.albums[&refused].amks, a.albums[&refused].amks);
    drop(b);
    let mut b = Workspace::open(dst.path(), b"device b", FAST_PARAMS).unwrap();
    b.create_album("Another").unwrap();
    let store = AlbumStore::load(&b.root, &b.account).unwrap().unwrap();
    assert_eq!(encoded(store.get(&refused).unwrap()), encoded(&older));
}

/// #1764: a signing seed this build cannot decode is kept through every write of the keystore,
/// and takes neither the healthy seed beside it nor the server's escrow with it.
#[test]
fn an_undecodable_seed_survives_every_write_of_the_keystore() {
    type Seed = fn(&mut PersistedAlbum) -> &mut Option<ByteBuf>;
    let seeds: [Seed; 2] = [
        |album| &mut album.write_tier_seed64,
        |album| &mut album.admin_seed64,
    ];
    for bad in seeds {
        let lib = TempDir::new().unwrap();
        let mut ws = fast_workspace(lib.path());
        let album = ws.create_album("Trip").unwrap();
        let healthy_escrows = escrows_of(&ws);
        let mut store = ws.album_store_snapshot().unwrap();
        let mut persisted = store.get(&album).unwrap().clone();
        *bad(&mut persisted) = Some(ByteBuf::from(vec![7; 96]));
        let older = encoded(&persisted);
        store.upsert(persisted.clone());
        store.save(&ws.root, &ws.account).unwrap();
        drop(ws);

        let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
        let keys = &ws.albums[&album];
        assert_eq!(
            (keys.write_tier.is_some(), keys.admin.is_some()),
            (
                persisted.write_tier_key().is_ok(),
                persisted.admin_key().is_ok()
            ),
            "the healthy seed stays in use"
        );
        assert!(ws.rotate_epoch(album, &FeedRecords::default()).is_err());
        ws.create_album("Another").unwrap();
        let store = AlbumStore::load(&ws.root, &ws.account).unwrap().unwrap();
        assert_eq!(encoded(store.get(&album).unwrap()), older);
        let plan = ws.plan_album_key_escrows(&healthy_escrows).unwrap();
        assert!(!plan.to_store.contains(&album));
    }
}

/// Records written before the server's account id was bound name the library's own first id. This
/// device still reads and edits them, and what it sends names the bound account.
#[test]
fn a_record_signed_before_the_account_id_was_bound_is_signed_again() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    ws.create_album_group(album, "Group", "a.tld").unwrap();
    let before = ws.author();
    assert_eq!(ws.album_doc(&album).unwrap().signed_by, Some(before));

    ws.bind_account_id(Uuid::now_v7()).unwrap();
    assert_ne!(ws.author(), before);
    let doc = ws.album_doc(&album).unwrap();
    assert_eq!(doc.signed_by, Some(ws.author()));
    assert!(doc.verify(ws.device_directory()));
    ws.rename_album(album, "Lisbon").unwrap();
    assert_eq!(ws.album_doc(&album).unwrap().current_name(), Some("Lisbon"));

    let wire = ws.seal_album_group_op(&album).unwrap();
    let opened = ws
        .open_album_group_op(&album, &wire, &ws.user_id())
        .unwrap();
    assert_eq!(opened.author(), Some(ws.author()));

    // The exception is this device's own key, not any key under any account.
    let mut forged = doc;
    forged
        .sign(
            before,
            &capsule_core::crypto::keys::HybridSigningKey::generate(),
        )
        .unwrap();
    fs::write(
        album_doc_path(lib.path(), &album),
        forged.to_canonical_vec(),
    )
    .unwrap();
    assert!(matches!(
        ws.album_doc(&album),
        Err(LifecycleError::UnverifiedDocument(id)) if id == album
    ));
}
