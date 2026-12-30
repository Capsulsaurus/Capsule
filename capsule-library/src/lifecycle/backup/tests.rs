use std::collections::BTreeSet;

use capsule_core::backup::RestoreMode;
use capsule_core::crypto::attestation_keys::{
    AttestationKeyEntry, AttestationKeyHistory, sign_succession,
};
use capsule_core::crypto::authority::{OpenMlsAuthority, ReferenceAuthority};
use capsule_core::crypto::keys::albumstore::{AlbumStoreError, PersistedAlbum};
use capsule_core::crypto::keys::{AmkVersion, HybridSigningKey, MasterKey, Signer};
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::signed_kind::SignedKind;
use capsule_core::crypto::verify_asset::VerifyOutcome;
use tempfile::TempDir;

use super::*;
use crate::lifecycle::{
    FAST_PARAMS, FeedRecords, ResolvedCapture, SidecarEnrichment, SignedImportOptions,
    fast_workspace,
};

/// The device key a ledger authority ignores.
fn any_dsk() -> Arc<dyn Signer> {
    Arc::new(HybridSigningKey::from_seed_bytes(&[1; 32], &[1; 32]))
}

/// #468: a backup restored on a new device of the same account carries the album's public
/// authority, so the restored asset **verifies** — and still cannot be written, and the
/// authority survives a reopen (it is persisted and re-verified on load, not session state).
///
/// The new device adopts the account's directory first (#550): a restore verifies each asset
/// against it.
#[test]
fn a_restored_asset_verifies_under_the_authority_the_artifact_carried() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let mut a = fast_workspace(lib_a.path());
    let album = a.create_album("Trip").unwrap();
    let photo = src.path().join("photo.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF a photo worth verifying").unwrap();
    let asset = a.import_asset(album, &photo).unwrap();
    let archive = src.path().join("backup.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();

    let mut b = Workspace::create_from_master(
        lib_b.path(),
        b"device b",
        FAST_PARAMS,
        MasterKey::from_bytes(*a.account.master.as_bytes()),
        a.user_id(),
        &a.sealed_identity(),
    )
    .unwrap();
    b.extend_account_directory(&a.directory).unwrap();
    b.import_backup(&archive, b"pw").unwrap();

    assert_eq!(b.verify(&asset).unwrap(), VerifyOutcome::Accept);
    assert!(matches!(
        b.album(&album).unwrap().write_tier_signer(),
        Err(LifecycleError::AlbumReadOnly(id)) if id == album
    ));

    // Persisted, the adopted directory with the rest: a reopened B still verifies.
    drop(b);
    let b = Workspace::open(lib_b.path(), b"device b", FAST_PARAMS).unwrap();
    assert_eq!(b.verify(&asset).unwrap(), VerifyOutcome::Accept);
}

/// #667: a restored device recovers the album's name, labels and its stacks' labels from
/// the label records the artifact carries — not `Recovered album` — and keeps them across a
/// reopen.
#[test]
fn a_restored_device_recovers_album_names_and_labels() {
    use capsule_core::domain::StackType;
    use capsule_core::sidecar::sidecar_v1::{StackMembership, StackRole};

    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let mut a = fast_workspace(lib_a.path());
    let album = a.create_album("Trip").unwrap();
    a.rename_album(album, "Lisbon 2026").unwrap();
    a.add_album_label(album, "family").unwrap();
    let photo = src.path().join("photo.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF a named album's photo").unwrap();
    let asset = a.import_asset(album, &photo).unwrap();
    let stack = Uuid::now_v7();
    a.set_stack_membership(
        &asset,
        Some(StackMembership {
            stack_id: stack,
            stack_type: StackType::Burst,
            role: StackRole::Primary,
            member_index: Some(0),
            unknown: Default::default(),
        }),
    )
    .unwrap();
    a.add_stack_label(stack, "keeper").unwrap();
    let archive = src.path().join("backup.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();

    let mut b = Workspace::create_from_master(
        lib_b.path(),
        b"device b",
        FAST_PARAMS,
        MasterKey::from_bytes(*a.account.master.as_bytes()),
        a.user_id(),
        &a.sealed_identity(),
    )
    .unwrap();
    b.extend_account_directory(&a.directory).unwrap();
    b.import_backup(&archive, b"pw").unwrap();

    assert_eq!(b.albums(), vec![(album, "Lisbon 2026".to_string())]);
    assert_eq!(
        b.album_labels(&album).unwrap(),
        BTreeSet::from(["family".to_string()])
    );
    assert_eq!(
        b.stack_labels(stack).unwrap(),
        BTreeSet::from(["keeper".to_string()])
    );

    drop(b);
    let b = Workspace::open(lib_b.path(), b"device b", FAST_PARAMS).unwrap();
    assert_eq!(b.albums(), vec![(album, "Lisbon 2026".to_string())]);
    assert_eq!(
        b.album_doc(&album).unwrap().current_name(),
        Some("Lisbon 2026")
    );
}

/// #747: the evidence logs a library keeps beside an asset — custody receipts and signed
/// storage attestations — ride the backup and come back byte for byte on a restored device,
/// where a reopen still finds the asset's original rather than mistaking a log for it.
#[test]
fn evidence_logs_ride_the_backup_and_restore_byte_for_byte() {
    use capsule_core::crypto::keys::HybridSigningKey;
    use capsule_core::crypto::storage_attestation::{
        AttestedAsset, STORAGE_ATTESTATION_VERSION, StorageAttestation, StorageAttestationCore,
    };

    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let mut a = fast_workspace(lib_a.path());
    let album = a.create_album("Trip").unwrap();
    let photo = src.path().join("photo.jpg");
    let original = b"\xFF\xD8\xFF a photo with evidence".to_vec();
    fs::write(&photo, &original).unwrap();
    let asset = a.import_asset(album, &photo).unwrap();
    let capture = Some(a.asset(&asset).unwrap().capture_utc);

    let server = HybridSigningKey::from_seed64(&[3; 64]);
    let core = StorageAttestationCore {
        version: STORAGE_ATTESTATION_VERSION.to_owned(),
        server_id: "capsule.example".to_owned(),
        server_key_id: Hash32([0x11; 32]),
        account: a.user_id().to_string(),
        nonce: [4; 32],
        checked_at: "2026-10-21T00:00:00Z".to_owned(),
        verdicts: vec![AttestedAsset {
            asset_id: asset.to_string(),
            durable: true,
            blobs: Vec::new(),
            unknown: Default::default(),
        }],
        unknown: Default::default(),
    };
    let attestation = StorageAttestation {
        server_sig: server.sign(SignedKind::StorageAttestation, &core.signing_bytes()),
        core,
    }
    .to_canonical_cbor();
    crate::library::append_attestation(lib_a.path(), &asset, capture, &attestation).unwrap();
    // The receipt log is carried verbatim, so any bytes stand in for it here.
    fs::write(
        crate::library::receipts_path(lib_a.path(), &asset, capture),
        b"receipt log",
    )
    .unwrap();
    let attestation_log = fs::read(crate::library::attestations_path(
        lib_a.path(),
        &asset,
        capture,
    ))
    .unwrap();

    let archive = src.path().join("backup.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    let mut b = same_account_device(&a, lib_b.path());
    b.import_backup(&archive, b"pw").unwrap();

    let restored_capture = Some(b.asset(&asset).unwrap().capture_utc);
    assert_eq!(
        fs::read(crate::library::attestations_path(
            lib_b.path(),
            &asset,
            restored_capture
        ))
        .unwrap(),
        attestation_log,
        "the attestation log restores byte for byte"
    );
    assert_eq!(
        fs::read(crate::library::receipts_path(
            lib_b.path(),
            &asset,
            restored_capture
        ))
        .unwrap(),
        b"receipt log",
        "the receipt log restores byte for byte"
    );
    let decoded =
        crate::library::load_attestations(lib_b.path(), &asset, restored_capture).unwrap();
    assert_eq!(decoded.len(), 1);
    assert!(decoded[0].verify_under(&server.verifying_key()));

    // A reopen walks the media directory: the logs are neither sidecars nor the original.
    drop(b);
    let b = Workspace::open(lib_b.path(), b"device b", FAST_PARAMS).unwrap();
    assert_eq!(b.read_plaintext(&asset).unwrap(), original);
    assert!(b.unanchored_sidecars().is_empty());
}

/// A library with one photo in one album, exported to `archive`, with `pins` pinned first.
fn exported_with_pins(
    lib: &Path,
    src: &Path,
    pins: &[(&str, &[u8])],
) -> (Workspace, Uuid, std::path::PathBuf) {
    let mut a = fast_workspace(lib);
    let album = a.create_album("Trip").unwrap();
    let photo = src.join("photo.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF a photo pushed somewhere").unwrap();
    let asset = a.import_asset(album, &photo).unwrap();
    for (origin, keys) in pins {
        crate::library::pin_attestation_keys(lib, origin, &server_history(keys)).unwrap();
    }
    let archive = src.join("backup.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    (a, asset, archive)
}

fn server_key(seed: u8) -> HybridVerifyingKey {
    HybridSigningKey::from_seed64(&[seed; 64]).verifying_key()
}

/// The history of a server whose keys signed each other in, in this order.
fn server_history(seeds: &[u8]) -> AttestationKeyHistory {
    const FROM: &str = "2026-12-01T00:00:00Z";
    AttestationKeyHistory {
        server_id: "capsule.example".to_owned(),
        keys: seeds
            .iter()
            .enumerate()
            .map(|(index, seed)| AttestationKeyEntry {
                key: server_key(*seed),
                active_from: FROM.to_owned(),
                succession: index.checked_sub(1).map(|before| {
                    let signer = HybridSigningKey::from_seed64(&[seeds[before]; 64]);
                    sign_succession(&signer, "capsule.example", &server_key(*seed), FROM).unwrap()
                }),
            })
            .collect(),
    }
}

const SERVER: &str = "https://capsule.example";

/// #805: the pin rides the backup byte for byte, and a run after the restore still refuses
/// a server that dropped a key pinned before the backup.
#[test]
fn the_attestation_key_pin_rides_the_backup_byte_for_byte() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (a, asset, archive) = exported_with_pins(lib_a.path(), src.path(), &[(SERVER, &[1, 2])]);
    let pin = fs::read(crate::library::attestation_key_pins_path(lib_a.path())).unwrap();

    let mut b = same_account_device(&a, lib_b.path());
    assert_eq!(b.import_backup(&archive, b"pw").unwrap().added, 1);

    assert_eq!(
        fs::read(crate::library::attestation_key_pins_path(lib_b.path())).unwrap(),
        pin,
        "the pin restores byte for byte"
    );
    assert!(b.asset(&asset).is_some());
    let error = crate::library::pin_attestation_keys(lib_b.path(), SERVER, &server_history(&[2]))
        .unwrap_err();
    assert!(
        matches!(
            error,
            crate::library::KeyPinError::HistoryRewritten { missing: 1, .. }
        ),
        "{error:?}"
    );
}

/// #805: a restore into a library whose pin diverges from the artifact's is refused before
/// it writes anything — neither pin, nor any asset or key.
#[test]
fn a_diverging_pin_refuses_the_restore_and_writes_nothing() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (a, asset, archive) = exported_with_pins(lib_a.path(), src.path(), &[(SERVER, &[1, 2])]);
    let mut b = same_account_device(&a, lib_b.path());
    crate::library::pin_attestation_keys(lib_b.path(), SERVER, &server_history(&[1, 9])).unwrap();
    let pin_before = fs::read(crate::library::attestation_key_pins_path(lib_b.path())).unwrap();

    // The check says so too, rather than promise a photo.
    for error in [
        b.check_backup(&archive, b"pw").unwrap_err(),
        b.import_backup(&archive, b"pw").unwrap_err(),
    ] {
        assert!(
            matches!(
                &error,
                LifecycleError::Backup(backup::BackupError::AttestationKeyPinsDiverge {
                    origin,
                    only_carried: 1,
                    only_local: 1,
                }) if origin == SERVER
            ),
            "{error:?}"
        );
    }
    assert_eq!(
        fs::read(crate::library::attestation_key_pins_path(lib_b.path())).unwrap(),
        pin_before,
        "the library's pin is untouched"
    );
    assert!(b.asset(&asset).is_none(), "no asset was restored");
    let album = a.asset(&asset).unwrap().album_id;
    assert!(b.album(&album).is_err(), "no album key was absorbed");
}

/// An artifact whose pin has a schema newer than this build reads still restores its assets:
/// the pin is skipped with a warning, never a reason to refuse the backup.
#[test]
fn a_pin_of_a_newer_schema_does_not_block_the_restore() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (a, asset, _) = exported_with_pins(lib_a.path(), src.path(), &[]);
    #[derive(serde::Serialize)]
    struct FuturePinFile {
        version: u8,
        servers: String,
    }
    let mut input = a.backup_input().unwrap();
    // A pin file as a later build might write it: a newer version, a shape this one lacks.
    input.attestation_key_pins = capsule_core::cbor::to_canonical_vec(&FuturePinFile {
        version: u8::MAX,
        servers: "from the future".to_owned(),
    })
    .unwrap();
    let archive = src.path().join("newer-pin.tar");
    let bytes =
        backup::export_with_params(&input, b"pw", FAST_PARAMS, a.device_signer.as_ref()).unwrap();
    fs::write(&archive, bytes).unwrap();
    let mut b = same_account_device(&a, lib_b.path());

    assert_eq!(b.import_backup(&archive, b"pw").unwrap().added, 1);

    assert!(b.asset(&asset).is_some());
    assert!(!crate::library::attestation_key_pins_path(lib_b.path()).exists());
}

/// An artifact from a library that pinned nothing — or from before the pin rode the
/// artifact — restores as before and leaves no pin behind.
#[test]
fn an_artifact_without_a_pin_restores_as_before() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (a, asset, archive) = exported_with_pins(lib_a.path(), src.path(), &[]);
    let mut b = same_account_device(&a, lib_b.path());

    assert_eq!(b.import_backup(&archive, b"pw").unwrap().added, 1);

    assert!(b.asset(&asset).is_some());
    assert!(!crate::library::attestation_key_pins_path(lib_b.path()).exists());
}

/// A restore never overwrites an evidence log already on disk, and writes none when the
/// artifact carried none.
#[test]
fn restoring_an_evidence_log_keeps_one_already_on_disk() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("media").join("x.attestations.cbor");

    restore_evidence_log(&path, &[]).unwrap();
    assert!(!path.exists(), "nothing carried, nothing written");

    restore_evidence_log(&path, b"from the artifact").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"from the artifact");
    assert!(
        !crate::library::tmp_path(&path).exists(),
        "the staged temporary was renamed into place"
    );

    restore_evidence_log(&path, b"a different copy").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"from the artifact");
}

/// An evidence log that is absent reads as empty; one that cannot be read fails the export
/// rather than leaving the artifact silently without it.
#[test]
fn an_unreadable_evidence_log_fails_rather_than_vanishing() {
    let dir = TempDir::new().unwrap();
    assert!(
        read_evidence_log(&dir.path().join("absent.cbor"))
            .unwrap()
            .is_empty()
    );
    // A directory where the log should be is a read error that is not "not found".
    assert!(matches!(
        read_evidence_log(dir.path()),
        Err(LifecycleError::Io(_))
    ));
}

/// A second device of `a`'s account in `dir`, holding none of its albums.
fn same_account_device(a: &Workspace, dir: &Path) -> Workspace {
    let mut b = Workspace::create_from_master(
        dir,
        b"device b",
        FAST_PARAMS,
        MasterKey::from_bytes(*a.account.master.as_bytes()),
        a.user_id(),
        &a.sealed_identity(),
    )
    .unwrap();
    // As a joining device does before it restores: an asset is verified against this.
    b.extend_account_directory(&a.directory).unwrap();
    b
}

/// A persisted label record that does not decode is left out of the export with a warning
/// rather than failing it: the assets, keys and every other record still travel, and the
/// album it named restores as `Recovered album`.
#[test]
fn an_unreadable_label_record_is_left_out_of_the_export() {
    use capsule_core::domain::StackType;
    use capsule_core::sidecar::sidecar_v1::{StackMembership, StackRole};

    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let mut a = fast_workspace(lib_a.path());
    let album = a.create_album("Trip").unwrap();
    let photo = src.path().join("photo.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF a photo whose album record broke").unwrap();
    let asset = a.import_asset(album, &photo).unwrap();
    let stack = Uuid::now_v7();
    a.set_stack_membership(
        &asset,
        Some(StackMembership {
            stack_id: stack,
            stack_type: StackType::Burst,
            role: StackRole::Primary,
            member_index: Some(0),
            unknown: Default::default(),
        }),
    )
    .unwrap();
    a.add_stack_label(stack, "keeper").unwrap();
    fs::write(
        super::super::album::album_doc_path(lib_a.path(), &album),
        b"not a record",
    )
    .unwrap();
    assert!(a.album_doc(&album).is_err());

    let archive = src.path().join("backup.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();

    let mut b = same_account_device(&a, lib_b.path());
    assert_eq!(b.import_backup(&archive, b"pw").unwrap().added, 1);
    assert_eq!(b.albums(), vec![(album, RECOVERED_ALBUM_NAME.to_string())]);
    assert_eq!(
        b.stack_labels(stack).unwrap(),
        BTreeSet::from(["keeper".to_string()])
    );
}

/// A record the artifact carries that does not open under its escrowed AMK is skipped on
/// restore: the assets, keys and every other record are restored around it.
#[test]
fn a_label_record_that_will_not_open_is_skipped_on_restore() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let mut a = fast_workspace(lib_a.path());
    let album = a.create_album("Trip").unwrap();
    let photo = src.path().join("photo.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF a photo beside a broken record").unwrap();
    a.import_asset(album, &photo).unwrap();

    let mut input = a.backup_input().unwrap();
    let broken_stack = Uuid::now_v7();
    input.docs.push(BackupDoc {
        kind: BackupDocKind::Stack,
        doc_id: broken_stack,
        album_id: album,
        amk_version: 1,
        sealed: vec![0; 64],
    });
    let bytes =
        backup::export_with_params(&input, b"pw", FAST_PARAMS, a.device_signer.as_ref()).unwrap();
    let archive = src.path().join("backup.tar");
    fs::write(&archive, bytes).unwrap();

    let mut b = same_account_device(&a, lib_b.path());
    assert_eq!(b.import_backup(&archive, b"pw").unwrap().added, 1);
    assert_eq!(b.albums(), vec![(album, "Trip".to_string())]);
    assert!(matches!(
        b.stack_labels(broken_stack),
        Err(LifecycleError::NotFound(_))
    ));
}

/// #551: an adopted web-upload drop (`key_mode = wrapped`) survives a backup round trip —
/// export ships the guest's ciphertext, and restore unwraps its key rather than deriving
/// one, so a fresh library of the same account reads the guest's plaintext back.
#[test]
fn an_adopted_drop_round_trips_through_backup() {
    use capsule_core::drop::{DropAdopter, LinkCaps, UploadLinkIssuer, seal_drop};

    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let mut a = fast_workspace(lib_a.path());
    let album = a.create_album("Guests").unwrap();
    let link = UploadLinkIssuer::create_link(&mut a, LinkCaps::default(), None).unwrap();
    let plaintext = b"\xFF\xD8\xFF a guest photo worth backing up";
    let sealed = seal_drop(
        plaintext,
        &link.drop_pubkey,
        link.link_id,
        "image/jpeg",
        None,
    )
    .unwrap();
    let drop_id = a.receive_drop(link.link_id, sealed).unwrap();
    let asset = DropAdopter::adopt(&mut a, drop_id, album)
        .unwrap()
        .asset_id();
    let archive = src.path().join("backup.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();

    let mut b = Workspace::create_from_master(
        lib_b.path(),
        b"device b",
        FAST_PARAMS,
        MasterKey::from_bytes(*a.account.master.as_bytes()),
        a.user_id(),
        &a.sealed_identity(),
    )
    .unwrap();
    b.extend_account_directory(&a.directory).unwrap();
    assert_eq!(b.import_backup(&archive, b"pw").unwrap().added, 1);
    assert_eq!(b.read_plaintext(&asset).unwrap(), plaintext);
    b.directory = a.directory.clone();
    assert_eq!(b.verify(&asset).unwrap(), VerifyOutcome::Accept);
}

/// An album holding a held authority that no longer re-verifies (here a ledger whose admin
/// key was swapped) still gains the artifact's content keys: the held authority is neither
/// replaced nor re-checked, so it cannot fail the import. An adopted authority that does not
/// verify is still refused.
#[test]
fn a_held_tampered_authority_does_not_block_key_recovery() {
    let album = Uuid::from_u128(0xA1);
    let admin = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let dsk = any_dsk();
    let write_tier = HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32]);
    let mut tampered = ReferenceAuthority::new(album, admin.verifying_key())
        .with_epoch(&admin, AmkVersion(1), &write_tier.verifying_key(), true)
        .to_ledger();
    tampered.admin_pub = HybridSigningKey::from_seed_bytes(&[5; 32], &[6; 32]).verifying_key();
    let tampered = PersistedAuthority::Reference(Box::new(tampered));
    let valid = PersistedAuthority::Reference(Box::new(
        ReferenceAuthority::new(album, admin.verifying_key())
            .with_epoch(&admin, AmkVersion(1), &write_tier.verifying_key(), true)
            .to_ledger(),
    ));
    assert!(tampered.restore(album, &BTreeSet::from([1]), &dsk).is_err());

    // Held and tampered: the import proceeds and adds the missing epoch.
    let mut store = AlbumStore::new();
    store.upsert(PersistedAlbum::recovered(
        album,
        "Trip",
        vec![(album, 1, [1; 32])],
        Some(tampered.clone()),
    ));
    let (added, adopted) = merge_album(
        &mut store,
        album,
        "Trip",
        vec![(album, 1, [1; 32]), (album, 2, [2; 32])],
        Some(valid),
        &dsk,
    )
    .unwrap();
    assert_eq!((added, adopted), (1, false));
    assert_eq!(
        store.get(&album).unwrap().held_epochs(),
        BTreeSet::from([1, 2])
    );
    assert!(matches!(
        store.get(&album).unwrap().authority,
        Some(PersistedAuthority::Reference(ref l)) if l.admin_pub != admin.verifying_key()
    ));

    // Adopted and tampered: refused.
    let mut store = AlbumStore::new();
    assert!(matches!(
        merge_album(&mut store, album, "Trip", vec![(album, 1, [1; 32])], Some(tampered), &dsk),
        Err(LifecycleError::AlbumStore(AlbumStoreError::LedgerRejected(id))) if id == album
    ));
}

/// Decision 2 of #468: an album whose authority is an MLS group exports its content keys but
/// no `authority/` entry, since the group's exported state holds private secrets.
#[test]
fn an_mls_authority_album_exports_without_an_authority_entry() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Group").unwrap();
    let photo = src.path().join("photo.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF an mls album photo").unwrap();
    ws.import_asset(album, &photo).unwrap();
    ws.authorities.insert(
        album,
        Authority::OpenMls(Box::new(
            OpenMlsAuthority::create_self_group(crate::ambient::system_ids(), album).unwrap(),
        )),
    );

    let archive = src.path().join("backup.tar");
    ws.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    let bytes = fs::read(&archive).unwrap();
    let artifact = BackupArtifact::open(&bytes, b"pw", &ws.exporter_verifying_key()).unwrap();
    assert!(artifact.authority_ledgers().is_empty());
    assert!(artifact.amk_rows().iter().any(|row| row.0 == album));
}

/// The escrow verbs are a pair: what `escrow_master_key` mints is exactly what
/// `verify_escrow` opens back to *this* device's master key, and a wrong secret does not
/// verify. The master key itself never appears in either signature — that is the point of
/// putting these on `Workspace` rather than exposing the raw bytes.
#[test]
fn escrow_round_trips_under_its_recovery_secret() {
    let lib = TempDir::new().unwrap();
    let ws = fast_workspace(lib.path());
    // The FFI/CLI callers use a `DeviceTier`; a test uses the fast cost directly through
    // the same `pwkdf::wrap` the tier resolves to, so the suite does not pay 256 MiB.
    let blob = capsule_core::crypto::pwkdf::wrap_with(
        capsule_core::crypto::pwkdf::WrapPurpose::RecoveryEscrow,
        ws.account.master.as_bytes(),
        b"correct horse battery staple",
        Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();

    assert_eq!(
        ws.verify_escrow(&blob, b"correct horse battery staple"),
        RecoveryVerdict::Verified
    );
    assert_eq!(
        ws.verify_escrow(&blob, b"the wrong secret"),
        RecoveryVerdict::NotVerified
    );
}

/// `count` distinct originals of `len` bytes each, imported into one album of `a`.
fn import_originals(a: &mut Workspace, src: &Path, count: u8, len: usize) -> Vec<Uuid> {
    let album = a.create_album("Large").unwrap();
    (0..count)
        .map(|n| {
            let mut bytes = b"\xFF\xD8\xFF a large original ".to_vec();
            bytes.extend((0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(n)));
            let photo = src.join(format!("large-{n}.jpg"));
            fs::write(&photo, &bytes).unwrap();
            a.import_asset(album, &photo).unwrap()
        })
        .collect()
}

/// #759: exporting holds one STREAM chunk of an original at a time, not the library. The
/// originals here sum to several times the ceiling and each alone exceeds it, so an export
/// that buffered even one of them whole would fail — and the artifact still restores every
/// original byte for byte.
#[test]
fn exporting_a_backup_holds_a_chunk_not_the_library() {
    const CEILING: usize = 2 << 20;
    const ORIGINAL: usize = 3 << 20;
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let mut a = fast_workspace(lib_a.path());
    let assets = import_originals(&mut a, src.path(), 4, ORIGINAL);
    let archive = src.path().join("backup.tar");

    let (exported, peak) =
        crate::test_heap::peak_during(|| a.export_backup_with_params(&archive, b"pw", FAST_PARAMS));
    exported.unwrap();
    assert!(
        peak < CEILING,
        "peak heap {peak} B exceeds the {CEILING} B ceiling over {} B of originals",
        assets.len() * ORIGINAL
    );

    let mut b = same_account_device(&a, lib_b.path());
    assert_eq!(
        b.import_backup(&archive, b"pw").unwrap().added,
        assets.len()
    );
    for id in &assets {
        assert_eq!(
            fs::read(b.media_path(&b.assets[id])).unwrap(),
            fs::read(a.media_path(&a.assets[id])).unwrap(),
            "asset {id} restores byte for byte"
        );
    }
}

/// A streamed export that fails part-way — here an original rewritten on disk after its
/// manifest was signed, so its bytes no longer hash to the address the MANIFEST already
/// committed to — leaves no partial artifact and does not clobber the backup already at
/// the destination.
#[test]
fn a_failed_export_leaves_the_previous_backup_untouched() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut a = fast_workspace(lib.path());
    let id = import_originals(&mut a, src.path(), 1, 4096)[0];
    let archive = src.path().join("backup.tar");
    fs::write(&archive, b"the previous backup").unwrap();

    let input = a.backup_input().unwrap();
    let media = a.media_path(&a.assets[&id]);
    let mut changed = fs::read(&media).unwrap();
    *changed.last_mut().unwrap() ^= 0xFF;
    fs::write(&media, &changed).unwrap();

    let err = write_artifact(&archive, |w| {
        backup::export_with_params_to(&input, b"pw", FAST_PARAMS, a.device_signer.as_ref(), w)
    })
    .unwrap_err();
    assert!(
        matches!(err, LifecycleError::Backup(backup::BackupError::Corrupt(_))),
        "{err:?}"
    );
    assert_eq!(fs::read(&archive).unwrap(), b"the previous backup");
    assert!(!crate::library::tmp_path(&archive).exists());
}

// ── Peer ingest ──────────────────────────────────────────────────────────────

/// Two devices of one account: `a` with `count` photos in one album, and `b` restored from
/// `a`'s backup, so it holds the album, its keys and those photos.
fn paired(lib_a: &Path, lib_b: &Path, src: &Path, count: u8) -> (Workspace, Workspace, Uuid) {
    let mut a = fast_workspace(lib_a);
    let album = a.create_album("Trip").unwrap();
    for n in 0..count {
        let photo = src.join(format!("held-{n}.jpg"));
        fs::write(
            &photo,
            [b"\xFF\xD8\xFF a held photo ".as_slice(), &[n]].concat(),
        )
        .unwrap();
        a.import_asset(album, &photo).unwrap();
    }
    let archive = src.join("pairing.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    let mut b = Workspace::create_from_master(
        lib_b,
        b"device b",
        FAST_PARAMS,
        MasterKey::from_bytes(*a.account.master.as_bytes()),
        a.user_id(),
        &a.sealed_identity(),
    )
    .unwrap();
    b.extend_account_directory(&a.directory).unwrap();
    b.import_backup(&archive, b"pw").unwrap();
    (a, b, album)
}

/// An artifact held in memory.
type Held = BackupArtifact<std::io::Cursor<Vec<u8>>>;

/// What a restore of `a`'s whole library returns, the assets a peer ingest would hand over, and
/// the artifact their originals are read from.
fn restored_from(a: &Workspace, src: &Path) -> (BTreeMap<Uuid, backup::RestoredAsset>, Held) {
    let archive = src.join("peer.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    let bytes = std::io::Cursor::new(fs::read(&archive).unwrap());
    let mut artifact =
        BackupArtifact::open_from(bytes, b"pw", &a.exporter_verifying_key()).unwrap();
    let assets = artifact
        .restore(RestoreMode::Commit, &BTreeMap::new())
        .unwrap()
        .applied
        .into_iter()
        .map(|asset| (asset.asset_id, asset))
        .collect();
    (assets, artifact)
}

/// The peer export is every managed asset, each with the album key it is sealed under.
#[test]
fn the_peer_export_carries_every_asset_and_its_album_key() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut a = fast_workspace(lib.path());
    let ids = import_originals(&mut a, src.path(), 2, 64);
    let export = a.peer_export().unwrap();
    let exported: BTreeSet<Uuid> = export.assets.iter().map(|asset| asset.asset_id).collect();
    assert_eq!(exported, ids.iter().copied().collect());
    for asset in &export.assets {
        let epoch = asset.provenance.last().unwrap().manifest.core.amk_version.0;
        assert_eq!(
            export.amks.get(&(asset.album_id, epoch)),
            a.album(&asset.album_id).unwrap().amks.get(&epoch),
            "asset {} is exported with its own album key",
            asset.asset_id
        );
    }
}

/// An asset a peer delivers that this device lacks is written whole: held at the peer's head,
/// its original on disk byte for byte, and still there after a reopen.
#[test]
fn a_new_peer_asset_is_written_and_survives_a_reopen() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (mut a, mut b, album) = paired(lib_a.path(), lib_b.path(), src.path(), 1);
    let photo = src.path().join("new.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF taken after the pairing").unwrap();
    let new = a.import_asset(album, &photo).unwrap();
    assert!(b.asset(&new).is_none());

    let (restored, mut artifact) = restored_from(&a, src.path());
    b.apply_peer_restored(&restored[&new], &mut artifact, &a.directory)
        .unwrap();

    assert_eq!(b.local_heads().get(&new), a.local_heads().get(&new));
    assert_eq!(
        fs::read(b.media_path(&b.assets[&new])).unwrap(),
        b"\xFF\xD8\xFF taken after the pairing"
    );
    drop(b);
    let b = Workspace::open(lib_b.path(), b"device b", FAST_PARAMS).unwrap();
    assert_eq!(b.local_heads().get(&new), a.local_heads().get(&new));
}

/// A forward update of an asset this device holds adopts the peer's head and rewrites the
/// original where it already is: the held media path and date bucket are kept.
#[test]
fn a_forward_peer_update_keeps_the_held_media_path() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (mut a, mut b, _) = paired(lib_a.path(), lib_b.path(), src.path(), 1);
    let held = *b.assets.keys().next().unwrap();
    let path_before = b.media_path(&b.assets[&held]);
    let capture_before = b.assets[&held].capture_utc;
    a.tag_add(&held, "keeper").unwrap();
    assert_ne!(b.local_heads().get(&held), a.local_heads().get(&held));

    let (restored, mut artifact) = restored_from(&a, src.path());
    b.apply_peer_restored(&restored[&held], &mut artifact, &a.directory)
        .unwrap();

    assert_eq!(b.local_heads().get(&held), a.local_heads().get(&held));
    assert_eq!(b.media_path(&b.assets[&held]), path_before);
    assert_eq!(b.assets[&held].capture_utc, capture_before);
    assert_eq!(b.assets.len(), 1);
    drop(b);
    let b = Workspace::open(lib_b.path(), b"device b", FAST_PARAMS).unwrap();
    assert_eq!(b.local_heads().get(&held), a.local_heads().get(&held));
    assert_eq!(b.media_path(&b.assets[&held]), path_before);
}

/// A device that hears of a delete from a peer holds the asset in the trash, with the window the
/// delete signs, whether it held the asset before or gets the create in the same exchange.
#[test]
fn a_delete_heard_from_a_peer_holds_the_asset_in_the_trash() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (mut a, mut b, album) = paired(lib_a.path(), lib_b.path(), src.path(), 1);
    let held = *b.assets.keys().next().unwrap();
    let photo = src.path().join("new.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF a new photo").unwrap();
    let new = a.import_asset(album, &photo).unwrap();
    for asset in [held, new] {
        a.soft_delete(&asset, 30).unwrap();
    }

    let (restored, mut artifact) = restored_from(&a, src.path());
    for asset in [held, new] {
        b.apply_peer_restored(&restored[&asset], &mut artifact, &a.directory)
            .unwrap();
        assert!(b.is_trashed(&asset));
        assert_eq!(b.trash_entry(&asset), a.trash_entry(&asset));
    }
}

/// An asset of an album this device does not hold is refused, and nothing of it is written.
#[test]
fn a_peer_asset_of_an_album_not_held_is_refused_unwritten() {
    let (lib_a, lib_c, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let mut a = fast_workspace(lib_a.path());
    let id = import_originals(&mut a, src.path(), 1, 64)[0];
    let (restored, mut artifact) = restored_from(&a, src.path());
    let mut c = fast_workspace(lib_c.path());

    let refused = c
        .apply_peer_restored(&restored[&id], &mut artifact, &a.directory)
        .unwrap_err();
    assert!(
        matches!(refused, LifecycleError::NotFound(_)),
        "{refused:?}"
    );
    assert!(c.asset(&id).is_none());
    assert!(c.local_heads().is_empty());
}

/// A forward update carries the peer's metadata, opened from its sealed blob: the tag the peer
/// added arrives, the caption both devices held before survives, and both are what a reopen
/// reads back, so a later edit is sealed over them rather than over an empty stand-in.
#[test]
fn a_forward_peer_update_carries_the_peers_metadata_and_keeps_the_held() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (mut a, mut b, _) = paired(lib_a.path(), lib_b.path(), src.path(), 1);
    let held = *b.assets.keys().next().unwrap();
    a.set_caption(&held, "the harbour").unwrap();
    let (restored, mut artifact) = restored_from(&a, src.path());
    b.apply_peer_restored(&restored[&held], &mut artifact, &a.directory)
        .unwrap();
    assert_eq!(
        b.assets[&held].sidecar.caption.get().map(String::as_str),
        Some("the harbour")
    );
    let content_type = b.assets[&held].sidecar.content_type.clone();
    assert_eq!(content_type, a.assets[&held].sidecar.content_type);
    assert_ne!(content_type, "application/octet-stream");

    a.tag_add(&held, "keeper").unwrap();
    let (restored, mut artifact) = restored_from(&a, src.path());
    b.apply_peer_restored(&restored[&held], &mut artifact, &a.directory)
        .unwrap();

    let sidecar = &b.assets[&held].sidecar;
    assert!(sidecar.tags_user.value().contains("keeper"));
    assert_eq!(sidecar.caption.get(), a.assets[&held].sidecar.caption.get());
    assert_eq!(sidecar.content_type, content_type);
    assert_eq!(
        b.sealed_metadata(&held).unwrap(),
        a.sealed_metadata(&held).unwrap()
    );

    drop(b);
    let b = Workspace::open(lib_b.path(), b"device b", FAST_PARAMS).unwrap();
    let sidecar = &b.assets[&held].sidecar;
    assert!(sidecar.tags_user.value().contains("keeper"));
    assert_eq!(sidecar.caption.get(), a.assets[&held].sidecar.caption.get());
    assert_eq!(sidecar.content_type, content_type);
    assert_eq!(
        b.sealed_metadata(&held).unwrap(),
        a.sealed_metadata(&held).unwrap()
    );
}

/// A peer whose library predates sealed metadata sends no blob, so the held sidecar stays. The
/// chain it arrives under seals another write, and the sidecar is linked to that one and signed
/// again, or the next open would refuse the asset.
#[test]
fn a_peer_update_with_no_metadata_blob_links_the_held_sidecar_to_its_chain() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (mut a, mut b, _) = paired(lib_a.path(), lib_b.path(), src.path(), 1);
    let held = *b.assets.keys().next().unwrap();
    a.set_caption(&held, "the harbour").unwrap();
    let (restored, mut artifact) = restored_from(&a, src.path());
    b.apply_peer_restored(&restored[&held], &mut artifact, &a.directory)
        .unwrap();
    // The held sidecar names the create, and the next head seals a write on the caption's record.
    a.tag_add(&held, "keeper").unwrap();
    let (mut carried, mut artifact) = restored_from(&a, src.path());
    let mut restored = carried.remove(&held).unwrap();
    restored.metadata_blob.clear();
    let sealing = sealing_manifest(&restored.provenance).unwrap();
    assert!(!b.assets[&held].sidecar.is_sealed_by(sealing));

    b.apply_peer_restored(&restored, &mut artifact, &a.directory)
        .unwrap();
    drop(b);

    let b = Workspace::open(lib_b.path(), b"device b", FAST_PARAMS).unwrap();
    let asset = b.asset(&held).expect("the next open admits the asset");
    assert_eq!(b.local_heads().get(&held), a.local_heads().get(&held));
    assert!(asset.sidecar.is_sealed_by(sealing));
    assert_eq!(
        asset.sidecar.caption.get().map(String::as_str),
        Some("the harbour")
    );
    assert!(asset.sidecar.verify(&b.directory));
    assert_eq!(b.verify(&held).unwrap(), VerifyOutcome::Accept);
}

/// A restore over an asset whose sealed metadata is not the one this library knows is refused with
/// nothing of the asset written, and goes through once the file is back.
#[test]
fn a_restore_over_changed_sealed_metadata_is_refused_unwritten() {
    for removed in [false, true] {
        let (lib_a, lib_b, src) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        let (mut a, mut b, _) = paired(lib_a.path(), lib_b.path(), src.path(), 1);
        let held = *b.assets.keys().next().unwrap();
        a.tag_add(&held, "keeper").unwrap();
        let (carried, mut artifact) = restored_from(&a, src.path());
        let blob = b.metadata_blob_path(&b.assets[&held]);
        let sound = fs::read(&blob).unwrap();
        if removed {
            fs::remove_file(&blob).unwrap();
        } else {
            fs::write(&blob, b"another").unwrap();
        }
        let files = || -> Vec<(std::path::PathBuf, Vec<u8>)> {
            let mut files = files_under(&lib_b.path().join("media"));
            files.sort();
            let read = |path: std::path::PathBuf| (path.clone(), fs::read(path).unwrap());
            files.into_iter().map(read).collect()
        };
        let before = (files(), b.assets[&held].chain.head());

        let refused = b
            .apply_peer_restored(&carried[&held], &mut artifact, &a.directory)
            .unwrap_err();
        assert!(
            matches!(refused, LifecycleError::MetadataChanged { .. }),
            "{refused:?}"
        );
        assert_eq!((files(), b.assets[&held].chain.head()), before);

        fs::write(&blob, sound).unwrap();
        b.apply_peer_restored(&carried[&held], &mut artifact, &a.directory)
            .unwrap();
        assert_eq!(b.assets[&held].chain.head(), a.assets[&held].chain.head());
        assert_eq!(b.check(true).findings, []);
    }
}

/// A peer asset whose sealed metadata blob is not the one its chain commits to is refused, and
/// the held asset is left exactly as it was.
#[test]
fn a_peer_update_whose_metadata_blob_does_not_bind_is_refused_unwritten() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (mut a, mut b, _) = paired(lib_a.path(), lib_b.path(), src.path(), 1);
    let held = *b.assets.keys().next().unwrap();
    let head_before = b.local_heads().get(&held).copied();
    let blob_before = b.sealed_metadata(&held).unwrap();
    a.tag_add(&held, "keeper").unwrap();
    let (mut carried, mut artifact) = restored_from(&a, src.path());
    let mut restored = carried.remove(&held).unwrap();
    let last = restored.metadata_blob.len() - 1;
    restored.metadata_blob[last] ^= 0x01;

    let refused = b
        .apply_peer_restored(&restored, &mut artifact, &a.directory)
        .unwrap_err();
    assert!(
        matches!(refused, LifecycleError::RestoredMetadata(_)),
        "{refused:?}"
    );
    assert_eq!(b.local_heads().get(&held).copied(), head_before);
    assert_eq!(b.sealed_metadata(&held).unwrap(), blob_before);
    assert!(!b.assets[&held].sidecar.tags_user.value().contains("keeper"));
}

/// A peer update whose sealed sidecar holds a write deeper than its record is refused, for an
/// asset held here and for a new one, and the held one is left as it was. The same write at its
/// record's depth is written.
#[test]
fn a_peer_update_holding_a_write_deeper_than_its_record_is_refused_unwritten() {
    use capsule_core::crypto::provenance::Action;
    use capsule_core::metadata::crdt::Stamp;

    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (mut a, mut b, album) = paired(lib_a.path(), lib_b.path(), src.path(), 2);
    let held: Vec<Uuid> = b.asset_ids();
    let (forged, sound) = (held[0], held[1]);
    let photo = src.path().join("new.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF taken after the pairing").unwrap();
    let new = a.import_asset(album, &photo).unwrap();
    let device = a.account.device.device_id;
    for (asset, depth) in [(forged, 3), (new, 3), (sound, 2)] {
        a.append_lifecycle(&asset, Action::MetadataUpdate, None, |s, _| {
            s.caption.set(
                "forever".into(),
                Stamp::new(depth, "2026-01-01T00:00:00Z", device),
            );
        })
        .unwrap();
    }
    let before = b.local_heads();
    let (restored, mut artifact) = restored_from(&a, src.path());

    for asset in [forged, new] {
        let refused = b
            .apply_peer_restored(&restored[&asset], &mut artifact, &a.directory)
            .unwrap_err();
        assert!(
            matches!(&refused, LifecycleError::RestoredMetadata(why) if why.contains("deeper")),
            "{refused:?}"
        );
    }
    assert_eq!(b.local_heads(), before);
    assert!(b.asset(&new).is_none());

    b.apply_peer_restored(&restored[&sound], &mut artifact, &a.directory)
        .unwrap();
    assert_eq!(b.local_heads().get(&sound), a.local_heads().get(&sound));
}

// ── The create's superseded metadata blob ─────────────────────────────────────

/// The content address `asset_id`'s `create` binds for its metadata blob.
fn create_binding(ws: &Workspace, asset_id: &Uuid) -> Hash32 {
    ws.asset(asset_id).unwrap().chain.records()[0]
        .manifest
        .core
        .metadata_blob_hash
        .expect("a create binds a metadata blob")
}

/// An asset imported into `a` and tagged before any upload, so its first edit kept the blob
/// its create binds.
fn edited_before_upload(a: &mut Workspace, src: &Path) -> Uuid {
    let album = a.create_album("Trip").unwrap();
    let photo = src.join("edited.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF tagged before its first upload").unwrap();
    let asset = a.import_asset(album, &photo).unwrap();
    a.tag_add(&asset, "beach").unwrap();
    assert!(a.create_metadata_blob_path(&asset).unwrap().exists());
    asset
}

/// #1120: an asset edited and never uploaded, restored from a backup into a fresh library,
/// still uploads its create: the artifact carried the blob the create binds beside the head's,
/// and the restore kept it, across a reopen.
#[test]
fn a_restored_edited_asset_uploads_its_creates_own_metadata_blob() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let mut a = fast_workspace(lib_a.path());
    let asset = edited_before_upload(&mut a, src.path());
    let expected = a.upload_bundle(&asset).unwrap().metadata_blob;

    let export = a.peer_export().unwrap();
    let carried = &export.assets[0];
    assert_eq!(
        carried.metadata_blob,
        a.sealed_metadata(&asset).unwrap(),
        "the head's blob"
    );
    assert_eq!(
        carried.create_metadata_blob, expected,
        "beside the create's"
    );

    let archive = src.path().join("backup.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    let mut b = same_account_device(&a, lib_b.path());
    b.import_backup(&archive, b"pw").unwrap();

    let bundle = b.upload_bundle(&asset).expect("the create uploads");
    assert_eq!(bundle.metadata_blob, expected);
    assert_eq!(
        Some(blob_ciphertext_hash(&bundle.metadata_blob)),
        Some(create_binding(&b, &asset))
    );
    drop(b);
    let b = Workspace::open(lib_b.path(), b"device b", FAST_PARAMS).unwrap();
    assert_eq!(b.upload_bundle(&asset).unwrap().metadata_blob, expected);
}

/// An asset never edited, or a create that binds its current blob, carries no create entry.
#[test]
fn an_unedited_asset_carries_no_create_metadata_blob() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut a = fast_workspace(lib.path());
    import_originals(&mut a, src.path(), 1, 64);
    let export = a.peer_export().unwrap();
    assert!(export.assets[0].create_metadata_blob.is_empty());
}

/// #1120 over peering: a new asset a peer delivers, edited there before any upload, is written
/// with the create's kept blob, so this device can upload its create too.
#[test]
fn a_peer_asset_edited_before_upload_arrives_with_its_creates_blob() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (mut a, mut b, album) = paired(lib_a.path(), lib_b.path(), src.path(), 1);
    let photo = src.path().join("new.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF taken and tagged after the pairing").unwrap();
    let new = a.import_asset(album, &photo).unwrap();
    a.tag_add(&new, "keeper").unwrap();
    let expected = a.upload_bundle(&new).unwrap().metadata_blob;

    let (restored, mut artifact) = restored_from(&a, src.path());
    assert_eq!(restored[&new].create_metadata_blob, expected);
    b.apply_peer_restored(&restored[&new], &mut artifact, &a.directory)
        .unwrap();

    assert_eq!(b.upload_bundle(&new).unwrap().metadata_blob, expected);
}

/// A library edited before it kept the create's blob exports the asset without one, and the
/// restore still writes the asset: its create stays unuploadable, as it was on the exporter,
/// and nothing else is lost.
#[test]
fn an_asset_with_no_kept_create_blob_still_round_trips() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let mut a = fast_workspace(lib_a.path());
    let asset = edited_before_upload(&mut a, src.path());
    fs::remove_file(a.create_metadata_blob_path(&asset).unwrap()).unwrap();
    assert!(
        a.peer_export().unwrap().assets[0]
            .create_metadata_blob
            .is_empty()
    );

    let archive = src.path().join("backup.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    let mut b = same_account_device(&a, lib_b.path());
    assert_eq!(b.import_backup(&archive, b"pw").unwrap().added, 1);
    assert_eq!(b.local_heads().get(&asset), a.local_heads().get(&asset));
    assert!(!b.create_metadata_blob_path(&asset).unwrap().exists());
    assert!(matches!(
        b.upload_bundle(&asset),
        Err(LifecycleError::CreateMetadataSuperseded(id)) if id == asset
    ));
}

/// A kept create blob that exists and cannot be read fails the export rather than leaving the
/// artifact silently without the only bytes that upload the create.
#[test]
fn an_unreadable_kept_create_blob_fails_the_export() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut a = fast_workspace(lib.path());
    let asset = edited_before_upload(&mut a, src.path());
    let kept = a.create_metadata_blob_path(&asset).unwrap();
    fs::remove_file(&kept).unwrap();
    fs::create_dir(&kept).unwrap();
    assert!(matches!(a.peer_export(), Err(LifecycleError::Io(_))));
}

/// A restore keeps a create blob already on disk that answers the create, and replaces one
/// that does not.
#[test]
fn restoring_a_create_blob_keeps_an_answering_copy_and_replaces_a_bad_one() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut a = fast_workspace(lib.path());
    let asset = edited_before_upload(&mut a, src.path());
    let kept = a.create_metadata_blob_path(&asset).unwrap();
    let good = fs::read(&kept).unwrap();
    let state = &a.assets[&asset];

    a.restore_create_metadata_blob(state, &[], None).unwrap();
    assert_eq!(
        fs::read(&kept).unwrap(),
        good,
        "nothing carried, nothing written"
    );

    fs::write(&kept, b"stray").unwrap();
    a.restore_create_metadata_blob(state, &good, None).unwrap();
    assert_eq!(fs::read(&kept).unwrap(), good, "a bad copy is replaced");

    a.restore_create_metadata_blob(state, &good, None).unwrap();
    assert_eq!(fs::read(&kept).unwrap(), good);
}

/// A forward peer update of a held, never-edited asset that carries no create blob (the peer
/// edited it without keeping one: an older build, or an edit made before the blob was kept)
/// keeps the held current blob, the last copy that answers the create, before the peer's head
/// overwrites it, so this device still uploads the create, across a reopen.
#[test]
fn a_forward_peer_update_without_a_create_blob_keeps_the_held_one() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (mut a, mut b, _) = paired(lib_a.path(), lib_b.path(), src.path(), 1);
    let held = *b.assets.keys().next().unwrap();
    let expected = b.sealed_metadata(&held).unwrap();
    assert_eq!(blob_ciphertext_hash(&expected), create_binding(&b, &held));
    assert!(!b.create_metadata_blob_path(&held).unwrap().exists());

    a.tag_add(&held, "keeper").unwrap();
    fs::remove_file(a.create_metadata_blob_path(&held).unwrap()).unwrap();
    let (restored, mut artifact) = restored_from(&a, src.path());
    assert!(restored[&held].create_metadata_blob.is_empty());
    b.apply_peer_restored(&restored[&held], &mut artifact, &a.directory)
        .unwrap();

    assert_eq!(
        b.sealed_metadata(&held).unwrap(),
        a.sealed_metadata(&held).unwrap()
    );
    assert_eq!(b.upload_bundle(&held).unwrap().metadata_blob, expected);
    drop(b);
    let b = Workspace::open(lib_b.path(), b"device b", FAST_PARAMS).unwrap();
    assert_eq!(b.upload_bundle(&held).unwrap().metadata_blob, expected);
}

/// With nothing carried, a held current blob is kept only when it answers the create and the
/// restored head replaces it.
#[test]
fn restoring_keeps_a_held_blob_only_when_it_answers_the_create_and_is_replaced() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut a = fast_workspace(lib.path());
    let asset = import_originals(&mut a, src.path(), 1, 64)[0];
    let kept = a.create_metadata_blob_path(&asset).unwrap();
    let current = a.sealed_metadata(&asset).unwrap();

    a.restore_create_metadata_blob(&a.assets[&asset], &[], Some(&current))
        .unwrap();
    assert!(!kept.exists(), "the head still is the create's blob");

    // The restored head: the same create, a peer's blob in place of the held one.
    a.assets.get_mut(&asset).unwrap().metadata_blob =
        SealedMetadata::new(b"the peer's head".to_vec());
    let replaced = &a.assets[&asset];
    a.restore_create_metadata_blob(replaced, &[], Some(b"not the create's"))
        .unwrap();
    assert!(
        !kept.exists(),
        "a held blob that does not answer is not kept"
    );

    a.restore_create_metadata_blob(replaced, &[], Some(&current))
        .unwrap();
    assert_eq!(fs::read(&kept).unwrap(), current);
}

/// Two assets in `a`'s library, the second's create re-signed by a key nobody published, and the
/// artifact carrying both, whose own HMAC and signature are sound.
fn artifact_with_an_unpublished_signer(
    lib_a: &Path,
    src: &Path,
) -> (Workspace, Uuid, Uuid, std::path::PathBuf) {
    let mut a = fast_workspace(lib_a);
    let album = a.create_album("Trip").unwrap();
    let mut import = |name: &str| {
        let photo = src.join(name);
        fs::write(&photo, [b"\xFF\xD8\xFF ", name.as_bytes()].concat()).unwrap();
        a.import_asset(album, &photo).unwrap()
    };
    let (sound, forged) = (import("sound.jpg"), import("forged.jpg"));
    let unpublished = HybridSigningKey::from_seed64(&[0x66; 64]);
    let state = a.assets.get_mut(&forged).unwrap();
    let core = state.chain.records()[0].manifest.core.clone();
    let record = capsule_core::crypto::provenance::ProvenanceRecord::new(
        forged,
        core.sign(&unpublished, &unpublished).unwrap(),
        None,
    );
    let mut chain = ProvenanceChain::new();
    chain.append(record).unwrap();
    state.chain = chain;
    let archive = src.join("backup.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    (a, sound, forged, archive)
}

/// The artifact's own HMAC and signature vouch for the artifact, not for what is in it: an asset
/// its own provenance refuses is refused and reported, nothing of it is written, and the rest
/// restore.
#[test]
fn an_asset_its_own_provenance_refuses_is_not_restored() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (a, sound, forged, archive) = artifact_with_an_unpublished_signer(lib_a.path(), src.path());
    let mut b = same_account_device(&a, lib_b.path());
    let check = b.check_backup(&archive, b"pw").unwrap();
    let import = b.import_backup(&archive, b"pw").unwrap();
    assert_eq!(check, import, "the check judges the history too");
    assert_eq!(import.added, 1);
    assert_eq!(import.refused.len(), 1);
    assert_eq!(import.refused[0].asset_id, forged);
    assert!(
        import.refused[0].reason.contains("BadDeviceSig"),
        "{import:?}"
    );
    assert_eq!(b.asset_ids(), vec![sound]);
    assert_eq!(b.verify(&sound).unwrap(), VerifyOutcome::Accept);
    // Nothing of it on disk either: a reopened library does not hold it.
    drop(b);
    let b = Workspace::open(lib_b.path(), b"device b", FAST_PARAMS).unwrap();
    assert_eq!(b.asset_ids(), vec![sound]);
}

/// An asset that does not decrypt is one asset's failure, not the restore's.
#[test]
fn an_asset_that_does_not_decrypt_is_refused_and_the_rest_restore() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let mut a = fast_workspace(lib_a.path());
    let album = a.create_album("Trip").unwrap();
    let mut import = |name: &str| {
        let photo = src.path().join(name);
        fs::write(&photo, [b"\xFF\xD8\xFF ", name.as_bytes()].concat()).unwrap();
        a.import_asset(album, &photo).unwrap()
    };
    let (sound, broken) = (import("sound.jpg"), import("broken.jpg"));
    // The head names a nonce prefix the bytes were not sealed under.
    let mut input = a.backup_input().unwrap();
    let index = input
        .assets
        .iter()
        .position(|asset| asset.asset_id == broken)
        .unwrap();
    let mut core = input.assets[index].provenance[0].manifest.core.clone();
    core.nonce_prefix = [0xAB; 7];
    let record = capsule_core::crypto::provenance::ProvenanceRecord::new(
        broken,
        core.sign(a.device_signer.as_ref(), a.device_signer.as_ref())
            .unwrap(),
        None,
    );
    input.assets[index].provenance = vec![record];
    let bytes =
        backup::export_with_params(&input, b"pw", FAST_PARAMS, a.device_signer.as_ref()).unwrap();
    let archive = src.path().join("backup.tar");
    fs::write(&archive, bytes).unwrap();

    let mut b = same_account_device(&a, lib_b.path());
    let import = b.import_backup(&archive, b"pw").unwrap();
    assert_eq!(import.added, 1);
    assert_eq!(import.refused.len(), 1);
    assert_eq!(import.refused[0].asset_id, broken);
    assert_eq!(b.asset_ids(), vec![sound]);
}

/// A peer's artifact is held to the same check before anything is written: the transfer verifies
/// the artifact and reconciles heads, and no signature of a chain.
#[test]
fn a_peers_asset_its_own_provenance_refuses_is_not_written() {
    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (mut a, mut b, album) = paired(lib_a.path(), lib_b.path(), src.path(), 1);
    let photo = src.path().join("late.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF after the backup").unwrap();
    let asset = a.import_asset(album, &photo).unwrap();
    let (mut carried, mut artifact) = restored_from(&a, src.path());
    let mut restored = carried.remove(&asset).unwrap();
    let unpublished = HybridSigningKey::from_seed64(&[0x66; 64]);
    let core = restored.provenance[0].manifest.core.clone();
    let sound = restored.clone();
    restored.provenance = vec![capsule_core::crypto::provenance::ProvenanceRecord::new(
        asset,
        core.sign(&unpublished, &unpublished).unwrap(),
        None,
    )];
    let refused = b
        .apply_peer_restored(&restored, &mut artifact, &a.directory)
        .unwrap_err();
    assert!(
        matches!(refused, LifecycleError::RestoredChain { .. }),
        "{refused:?}"
    );
    assert!(b.asset(&asset).is_none());
    b.apply_peer_restored(&sound, &mut artifact, &a.directory)
        .unwrap();
    assert_eq!(b.verify(&asset).unwrap(), VerifyOutcome::Accept);
}

/// `a`, and one asset of it as a restore hands it over: a create and an edit on top of it.
fn edited_restored(lib: &Path, src: &Path) -> (Workspace, backup::RestoredAsset) {
    let mut a = fast_workspace(lib);
    let album = a.create_album("Trip").unwrap();
    let photo = src.join("photo.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF edited once").unwrap();
    let asset = a.import_asset(album, &photo).unwrap();
    a.tag_add(&asset, "dusk").unwrap();
    let restored = restored_from(&a, src).0.remove(&asset).unwrap();
    assert_eq!(restored.provenance.len(), 2);
    a.restored_stands(&restored, &a.directory).unwrap();
    (a, restored)
}

/// `restored` with its create's core `changed` and signed by `device`, and its edit re-signed
/// onto the result, so the chain links and only the create is in question.
fn with_create(
    a: &Workspace,
    restored: &backup::RestoredAsset,
    device: &dyn Signer,
    change: impl FnOnce(&mut capsule_core::crypto::provenance::ManifestCore),
) -> backup::RestoredAsset {
    use capsule_core::crypto::provenance::ProvenanceRecord;

    let write_tier = a
        .album(&restored.album_id)
        .unwrap()
        .write_tier_signer()
        .unwrap();
    let mut create = restored.provenance[0].manifest.core.clone();
    change(&mut create);
    let create = ProvenanceRecord::new(
        restored.asset_id,
        create.sign(device, write_tier).unwrap(),
        None,
    );
    let mut edit = restored.provenance[1].manifest.core.clone();
    edit.prior_provenance_hash = Some(create.record_hash());
    let edit = ProvenanceRecord::new(
        restored.asset_id,
        edit.sign(a.device_signer.as_ref(), write_tier).unwrap(),
        Some(create.record_hash()),
    );
    backup::RestoredAsset {
        provenance: vec![create, edit],
        ..restored.clone()
    }
}

/// Leave `ws` holding `album`'s content keys for `epochs` only, its authority as it was.
pub(in crate::lifecycle) fn hold_only(ws: &mut Workspace, album: Uuid, epochs: &[u32]) {
    let store = ws.album_store_snapshot().unwrap();
    let persisted = store.get(&album).unwrap().authority.as_ref().unwrap();
    let authority = persisted
        .restore(album, &epochs.iter().copied().collect(), &any_dsk())
        .unwrap();
    ws.authorities.insert(album, authority);
}

/// An earlier record of a later schema is verified no further by this build, so it is not a
/// record that stands: the asset is refused, whoever signed it.
#[test]
fn an_earlier_record_of_a_newer_schema_refuses_the_asset() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (a, restored) = edited_restored(lib.path(), src.path());
    let unpublished = HybridSigningKey::from_seed64(&[0x66; 64]);
    for signer in [a.device_signer.as_ref(), &unpublished as &dyn Signer] {
        let newer = with_create(&a, &restored, signer, |core| {
            core.version = "asset-manifest/v2".to_owned();
        });
        let refused = a.restored_stands(&newer, &a.directory).unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("record 0 is pending: NewerManifestVersion"),
            "{refused}"
        );
    }
    // The same rebuild with nothing changed stands, so the schema is what refused it.
    let same = with_create(&a, &restored, a.device_signer.as_ref(), |_| {});
    a.restored_stands(&same, &a.directory).unwrap();
}

/// An earlier record's device signature is checked like the head's, and no epoch excuses it.
#[test]
fn an_earlier_record_with_a_bad_device_signature_refuses_the_asset() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut a, restored) = edited_restored(lib.path(), src.path());
    let unpublished = HybridSigningKey::from_seed64(&[0x66; 64]);
    let forged = with_create(&a, &restored, &unpublished, |_| {});
    let refused = |a: &Workspace| {
        a.restored_stands(&forged, &a.directory)
            .unwrap_err()
            .to_string()
    };
    assert!(refused(&a).contains("record 0 is refused: BadDeviceSig"));
    // Without the epoch's key either.
    hold_only(&mut a, restored.album_id, &[]);
    assert!(refused(&a).contains("record 0 is refused: BadDeviceSig"));
}

/// An earlier record of an epoch whose key is not held stands; one of the head's own epoch does
/// not excuse the head's missing key.
#[test]
fn an_earlier_epochs_missing_key_does_not_refuse_the_asset() {
    use capsule_core::crypto::provenance::ProvenanceRecord;

    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut a, restored) = edited_restored(lib.path(), src.path());
    let album = restored.album_id;
    assert_eq!(a.rotate_epoch(album, &FeedRecords::default()).unwrap(), 2);
    let mut head = restored.provenance[1].manifest.core.clone();
    head.amk_version = AmkVersion(2);
    head.key_epoch = Some(AmkVersion(1));
    let prior = head.prior_provenance_hash;
    let write_tier = a.album(&album).unwrap().write_tier_signer().unwrap();
    let head = head.sign(a.device_signer.as_ref(), write_tier).unwrap();
    let mut rotated = restored.clone();
    rotated.provenance[1] = ProvenanceRecord::new(restored.asset_id, head, prior);
    a.restored_stands(&rotated, &a.directory).unwrap();

    hold_only(&mut a, album, &[2]);
    a.restored_stands(&rotated, &a.directory).unwrap();
    // The head's own epoch is the one that must be held, for its record and for one before it.
    let refused = a.restored_stands(&restored, &a.directory).unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("record 0 is pending: AmkNotYetLocal"),
        "{refused}"
    );
    hold_only(&mut a, album, &[]);
    let refused = a.restored_stands(&rotated, &a.directory).unwrap_err();
    assert!(refused.to_string().contains("AmkNotYetLocal"), "{refused}");
}

/// `a` holding one `len`-byte original, its backup, and an empty workspace of the same account
/// that the backup restores into.
fn one_large_backup(
    lib_a: &Path,
    lib_b: &Path,
    src: &Path,
    len: usize,
) -> (Workspace, Workspace, Uuid, std::path::PathBuf) {
    let mut a = fast_workspace(lib_a);
    let album = a.create_album("Trip").unwrap();
    let clip = src.join("clip.mp4");
    fs::write(&clip, vec![0x5A; len]).unwrap();
    let asset = a.import_asset(album, &clip).unwrap();
    let archive = src.join("large.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    let mut b = Workspace::create_from_master(
        lib_b,
        b"device b",
        FAST_PARAMS,
        MasterKey::from_bytes(*a.account.master.as_bytes()),
        a.user_id(),
        &a.sealed_identity(),
    )
    .unwrap();
    b.extend_account_directory(&a.directory).unwrap();
    (a, b, asset, archive)
}

/// Every file under `dir`, at any depth.
fn files_under(dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .flat_map(|path| {
            if path.is_dir() {
                files_under(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

/// C4: a restore's memory is a few STREAM chunks, whatever the original's size.
#[test]
fn import_backup_holds_a_chunk_not_the_original() {
    const LEN: usize = 12 << 20;
    const CEILING: usize = 4 << 20;
    let dirs = [(); 3].map(|()| TempDir::new().unwrap());
    let (_, mut b, asset, archive) =
        one_large_backup(dirs[0].path(), dirs[1].path(), dirs[2].path(), LEN);
    let (import, peak) = crate::test_heap::peak_during(|| b.import_backup(&archive, b"pw"));
    assert_eq!(import.unwrap().added, 1);
    assert!(peak < CEILING, "the restore held {peak} bytes");
    let restored = b.original_path(&asset).unwrap();
    assert_eq!(fs::metadata(&restored).unwrap().len(), LEN as u64);
    assert_eq!(b.verify(&asset).unwrap(), VerifyOutcome::Accept);
}

/// C4: an archive altered after it verified stops the import, and leaves no plaintext, chain or
/// row of the asset it was altered in.
#[test]
fn an_archive_altered_between_the_passes_writes_nothing() {
    use std::io::{Seek as _, SeekFrom, Write as _};

    let dirs = [(); 3].map(|()| TempDir::new().unwrap());
    let (a, mut b, asset, archive) =
        one_large_backup(dirs[0].path(), dirs[1].path(), dirs[2].path(), 4 << 20);
    let exporter = a.exporter_verifying_key();
    let mut artifact =
        BackupArtifact::open_from(fs::File::open(&archive).unwrap(), b"pw", &exporter).unwrap();
    // The original is nearly all of the archive, so its middle is inside it.
    let mut file = fs::File::options().write(true).open(&archive).unwrap();
    file.seek(SeekFrom::Start(2 << 20)).unwrap();
    file.write_all(b"altered").unwrap();

    let refused = b.import_verified(&mut artifact).unwrap_err();
    assert!(
        matches!(
            refused,
            LifecycleError::Backup(backup::BackupError::Changed(_))
        ),
        "{refused:?}"
    );
    assert!(b.asset(&asset).is_none());
    assert_eq!(
        files_under(&dirs[1].path().join("media")),
        Vec::<std::path::PathBuf>::new()
    );
}

/// A restore decides whether to rewrite an original from the bytes on disk: the right ones are
/// left alone, their mtime intact, and a damaged copy of the same length is replaced.
#[test]
fn a_restore_replaces_a_damaged_original_and_leaves_a_sound_one() {
    use std::time::{Duration, SystemTime};

    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (a, mut b, _) = paired(lib_a.path(), lib_b.path(), src.path(), 1);
    let (restored, mut artifact) = restored_from(&a, src.path());
    let id = *restored.keys().next().unwrap();
    let media = b.media_path(b.asset(&id).unwrap());
    let sound = fs::read(&media).unwrap();

    let long_ago = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    fs::File::options()
        .write(true)
        .open(&media)
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
    b.apply_peer_restored(&restored[&id], &mut artifact, &a.directory)
        .unwrap();
    assert_eq!(fs::metadata(&media).unwrap().modified().unwrap(), long_ago);

    let mut damaged = sound.clone();
    damaged[3] ^= 1;
    fs::write(&media, &damaged).unwrap();
    b.apply_peer_restored(&restored[&id], &mut artifact, &a.directory)
        .unwrap();
    assert_eq!(fs::read(&media).unwrap(), sound);
}

/// A restore that fails takes back what it wrote and nothing else: an original that was there
/// before it, with no chain that names it, may be the only copy.
#[test]
fn a_failed_restore_leaves_an_original_that_was_in_place() {
    use crate::lifecycle::import::{WriteFault, with_write_fault};

    let (lib_a, lib_b, src) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let (a, mut b, _) = paired(lib_a.path(), lib_b.path(), src.path(), 1);
    let (restored, mut artifact) = restored_from(&a, src.path());
    let id = *restored.keys().next().unwrap();
    let held = b.assets.remove(&id).unwrap();
    let media = b.media_path(&held);
    let sound = fs::read(&media).unwrap();
    let (sidecar, blob) = (b.sidecar_path(&held), b.metadata_blob_path(&held));
    for signed in [&b.provenance_path(&held), &sidecar, &blob] {
        fs::remove_file(signed).unwrap();
    }

    let mut fail = |b: &mut Workspace| {
        with_write_fault(WriteFault::ChainRename, 0, || {
            b.apply_peer_restored(&restored[&id], &mut artifact, &a.directory)
        })
        .expect_err("the chain does not land");
        assert!(!sidecar.exists() && !blob.exists());
    };
    fail(&mut b);
    assert_eq!(fs::read(&media).unwrap(), sound);

    // One that the restore brought itself goes again.
    fs::remove_file(&media).unwrap();
    fail(&mut b);
    assert!(!media.exists());
}

/// A damaged original whose chain is lost does not stop a restore: it goes to quarantine, with or
/// without a sidecar beside it, and every photo comes back. A sound one is kept under its own name.
#[test]
fn a_restore_sets_a_damaged_original_without_a_chain_aside_and_goes_on() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let archive = src.path().join("backup.tar");
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let originals: BTreeMap<Uuid, Vec<u8>> = (0..5_u8)
        .map(|n| {
            // A restore names a JPEG `.jpeg`, so the first is in the way of its own and the others
            // are beside it.
            let ending = if n == 0 { "jpeg" } else { "jpg" };
            let photo = src.path().join(format!("{n}.{ending}"));
            let bytes = [b"\xFF\xD8\xFF photo ".as_slice(), &[n]].concat();
            fs::write(&photo, &bytes).unwrap();
            (ws.import_asset(album, &photo).unwrap(), bytes)
        })
        .collect();
    ws.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    let ids: Vec<Uuid> = originals.keys().copied().collect();
    let path = |id: &Uuid| ws.media_path(ws.asset(id).unwrap());
    let (with_sidecar, alone, sound) = (path(&ids[0]), path(&ids[1]), path(&ids[2]));
    for id in &ids[..4] {
        fs::remove_file(ws.provenance_path(ws.asset(id).unwrap())).unwrap();
    }
    fs::remove_file(ws.sidecar_path(ws.asset(&ids[1]).unwrap())).unwrap();
    fs::remove_file(path(&ids[3])).unwrap();
    fs::write(&with_sidecar, b"damaged 0").unwrap();
    fs::write(&alone, b"damaged 1").unwrap();
    drop(ws);

    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.asset_ids(), [ids[4]]);
    let import = ws.import_backup(&archive, b"pw").unwrap();
    assert_eq!((import.added, import.refused.len()), (4, 0));
    let check = |ws: &Workspace| {
        for (id, bytes) in &originals {
            assert_eq!(&ws.read_plaintext(id).unwrap(), bytes);
        }
        let mut aside: Vec<_> = ws.quarantined();
        aside.sort_by_key(|held| held.asset_id);
        let held: Vec<_> = aside
            .iter()
            .map(|held| (held.asset_id, fs::read(&held.file).unwrap()))
            .collect();
        let damaged = [
            (ids[0], b"damaged 0".to_vec()),
            (ids[1], b"damaged 1".to_vec()),
        ];
        assert_eq!(held, damaged);
        assert_eq!(ws.original_path(&ids[2]).unwrap(), sound);
    };
    check(&ws);
    drop(ws);
    check(&Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap());
}

/// The exporter's key comes from the restoring account's directory and from nowhere else.
#[test]
fn an_exporter_outside_the_directory_is_refused_and_a_revoked_one_reported() {
    let dirs = [(); 4].map(|()| TempDir::new().unwrap());
    let mut a = fast_workspace(dirs[0].path());
    let album = a.create_album("Trip").unwrap();
    let photo = dirs[3].path().join("photo.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF exported").unwrap();
    let asset = a.import_asset(album, &photo).unwrap();
    let archive = dirs[3].path().join("backup.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();

    // The right secret, and an artifact its exporter really signed.
    let mut stranger = fast_workspace(dirs[1].path());
    let refused = stranger.import_backup(&archive, b"pw").unwrap_err();
    assert!(
        matches!(
            refused,
            LifecycleError::Backup(backup::BackupError::UnknownExporter(device))
                if device == a.device_id()
        ),
        "{refused:?}"
    );
    assert!(!stranger.has_album(&album));

    let mut b = same_account_device(&a, dirs[2].path());
    let mut core = b.directory.core.clone();
    for device in &mut core.devices {
        if device.device_id == a.device_id() {
            device.revoked_at = Some(now_rfc3339());
        }
    }
    core.directory_version += 1;
    b.directory = core.sign(&a.account.user_ik);
    let import = b.import_backup(&archive, b"pw").unwrap();
    assert_eq!(import.revoked_exporter, Some(a.device_id()));
    assert_eq!((import.added, import.refused), (1, vec![]));
    assert!(b.asset(&asset).is_some());
}

/// The album keys in a backup are only as safe as the secret over them, so no other one is taken.
#[test]
fn an_export_takes_only_the_recovery_secret_in_force() {
    let (lib, out) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = fast_workspace(lib.path());
    let archive = out.path().join("backup.tar");
    assert!(matches!(
        ws.export_backup(&archive, b"a"),
        Err(LifecycleError::NoRecoveryCopy)
    ));

    let secret = [9; 32];
    let escrow = ws.sign_root_escrow(&secret, FAST_PARAMS, 1, None).unwrap();
    ws.adopt_recovery_key(&escrow, None).unwrap();
    ws.keep_recovery_copy(&escrow, Vec::new()).unwrap();
    assert!(matches!(
        ws.export_backup(&archive, b"a"),
        Err(LifecycleError::WrongRecoverySecret)
    ));
    assert_eq!(
        fs::read_dir(out.path()).unwrap().count(),
        0,
        "nothing written"
    );

    ws.export_backup(&archive, &secret).unwrap();
    assert!(ws.check_backup(&archive, &secret).is_ok());
}

/// A check says what the import would do, and does none of it.
#[test]
fn a_check_counts_what_a_restore_would_add_and_adds_nothing() {
    let dirs = [(); 3].map(|()| TempDir::new().unwrap());
    let mut a = fast_workspace(dirs[0].path());
    let album = a.create_album("Trip").unwrap();
    let mut import = |name: &str| {
        let photo = dirs[2].path().join(name);
        fs::write(&photo, [b"\xFF\xD8\xFF ", name.as_bytes()].concat()).unwrap();
        a.import_asset(album, &photo).unwrap()
    };
    import("one.jpg");
    let second = import("two.jpg");
    let archive = dirs[2].path().join("backup.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    a.tag_add(&second, "coast").unwrap();
    let here = a.check_backup(&archive, b"pw").unwrap();
    assert_eq!((here.carried, here.added), (2, 0));
    assert_eq!((here.held, here.differing), (1, 1));

    let mut b = same_account_device(&a, dirs[1].path());
    let check = b.check_backup(&archive, b"pw").unwrap();
    assert_eq!((check.carried, check.added, check.held), (2, 2, 0));
    assert_eq!(check.refused, []);
    assert!(b.asset(&second).is_none() && !b.has_album(&album));
    assert_eq!(b.import_backup(&archive, b"pw").unwrap(), check);
}

/// A photo of `a` taken in 2019, with a caption, a label and a rating.
fn described_photo(a: &mut Workspace, album: Uuid, src: &Path) -> Uuid {
    let photo = src.join("old.jpg");
    fs::write(&photo, b"\xFF\xD8\xFF taken long ago").unwrap();
    let taken: Timestamp = "2019-03-04T05:06:07Z".parse().unwrap();
    let options = SignedImportOptions {
        enrichment: Some(SidecarEnrichment {
            capture_time: Some(ResolvedCapture::outside(taken)),
            ..Default::default()
        }),
        ..Default::default()
    };
    let asset = a
        .import_asset_with(album, &photo, &options)
        .unwrap()
        .asset_id;
    a.set_caption(&asset, "Low tide").unwrap();
    a.tag_add(&asset, "coast").unwrap();
    a.set_rating(&asset, 4).unwrap();
    asset
}

/// B11: a restored photo has the caption, the label, the rating and the capture date it was backed
/// up with, is filed under that date, and still is after a reopen.
#[test]
fn a_restored_photo_keeps_its_metadata_and_its_folder() {
    let dirs = [(); 3].map(|()| TempDir::new().unwrap());
    let mut a = fast_workspace(dirs[0].path());
    let album = a.create_album("Trip").unwrap();
    let asset = described_photo(&mut a, album, dirs[2].path());
    let archive = dirs[2].path().join("backup.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();

    let mut b = same_account_device(&a, dirs[1].path());
    let check = b.check_backup(&archive, b"pw").unwrap();
    let import = b.import_backup(&archive, b"pw").unwrap();
    assert_eq!(check, import);
    assert_eq!(import.verdicts, [(asset, RestoreVerdict::Added)]);
    assert_eq!((import.added, import.stand_ins), (1, 0));

    drop(b);
    let b = Workspace::open(dirs[1].path(), b"device b", FAST_PARAMS).unwrap();
    let restored = b.asset(&asset).unwrap();
    let sidecar = &restored.sidecar;
    assert_eq!(*sidecar, a.asset(&asset).unwrap().sidecar);
    assert!(sidecar.source_times.is_some());
    assert_eq!(sidecar.caption.get().map(String::as_str), Some("Low tide"));
    assert!(sidecar.tags_user.value().contains("coast"));
    assert_eq!(sidecar.rating.get(), Some(&4));
    assert!(sidecar.capture_timestamp.starts_with("2019-03-04"));
    let original = b.original_path(&asset).unwrap();
    let folder = dirs[1].path().join("media/2019/2019-03");
    assert_eq!(original.parent(), Some(folder.as_path()));
    assert_eq!(original.extension().unwrap(), "jpeg");
    assert_eq!(b.verify(&asset).unwrap(), VerifyOutcome::Accept);
}

/// B11: metadata that does not stand costs the photo its metadata and nothing else, and the report
/// names it. The check says so beforehand.
#[test]
fn a_photo_whose_metadata_does_not_stand_is_restored_and_named() {
    let dirs = [(); 3].map(|()| TempDir::new().unwrap());
    let mut a = fast_workspace(dirs[0].path());
    let album = a.create_album("Trip").unwrap();
    let asset = described_photo(&mut a, album, dirs[2].path());
    let plain = dirs[2].path().join("plain.jpg");
    fs::write(&plain, b"\xFF\xD8\xFF plain").unwrap();
    let sound = a.import_asset(album, &plain).unwrap();
    for (case, change, why) in [
        (
            "altered",
            (|blob: &mut Vec<u8>| *blob.last_mut().unwrap() ^= 1) as fn(&mut Vec<u8>),
            "not the one its chain commits to",
        ),
        ("missing", Vec::clear, "no sealed metadata"),
    ] {
        let mut input = a.backup_input().unwrap();
        let carried = input.assets.iter_mut().find(|c| c.asset_id == asset);
        change(&mut carried.unwrap().metadata_blob);
        let bytes =
            backup::export_with_params(&input, b"pw", FAST_PARAMS, a.device_signer.as_ref())
                .unwrap();
        let archive = dirs[2].path().join("backup.tar");
        fs::write(&archive, bytes).unwrap();

        let root = dirs[1].path().join(case);
        let mut b = same_account_device(&a, &root);
        let before = files_under(&root);
        let check = b.check_backup(&archive, b"pw").unwrap();
        assert_eq!(files_under(&root), before, "a check writes nothing");
        let import = b.import_backup(&archive, b"pw").unwrap();
        assert_eq!(check, import);
        assert_eq!((import.added, import.stand_ins), (2, 1));
        for (id, verdict) in &import.verdicts {
            match verdict {
                RestoreVerdict::Added => assert_eq!(*id, sound),
                RestoreVerdict::AddedBare { reason } => {
                    assert_eq!(*id, asset);
                    assert!(reason.contains(why), "{reason}");
                }
                other => panic!("{other:?}"),
            }
        }
        drop(b);
        let b = Workspace::open(&root, b"device b", FAST_PARAMS).unwrap();
        assert!(b.asset(&asset).unwrap().sidecar.caption.get().is_none());
        assert_eq!(
            b.read_plaintext(&asset).unwrap(),
            a.read_plaintext(&asset).unwrap()
        );
    }
}

/// B11: metadata a newer version wrote is not replaced by a stand-in, which would be signed over
/// what this version cannot read. The photo stays in the file until the app is updated.
#[test]
fn a_photo_whose_metadata_a_newer_version_wrote_is_refused() {
    use capsule_core::crypto::provenance::Action;

    let dirs = [(); 3].map(|()| TempDir::new().unwrap());
    let mut a = fast_workspace(dirs[0].path());
    let album = a.create_album("Trip").unwrap();
    let asset = described_photo(&mut a, album, dirs[2].path());
    a.append_lifecycle(&asset, Action::MetadataUpdate, None, |sidecar, _| {
        sidecar.sidecar_schema = SIDECAR_SCHEMA_V1 + 1;
    })
    .unwrap();
    let archive = dirs[2].path().join("backup.tar");
    a.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();

    let mut b = same_account_device(&a, dirs[1].path());
    let check = b.check_backup(&archive, b"pw").unwrap();
    let import = b.import_backup(&archive, b"pw").unwrap();
    assert_eq!(check, import);
    assert_eq!((import.added, import.refused.len()), (0, 1));
    assert!(import.refused[0].reason.contains("newer version"));
    assert!(b.asset(&asset).is_none());
}

/// B9: each photo left as it is is named, with how the two histories differ.
#[test]
fn a_photo_set_aside_is_named_with_how_its_history_differs() {
    let dirs = [(); 3].map(|()| TempDir::new().unwrap());
    let [here, there] = ["here", "there"].map(|name| dirs[0].path().join(name));
    let mut ws = fast_workspace(&here);
    let ids = import_originals(&mut ws, dirs[1].path(), 5, 64);
    let [same, older, newer, both, purged] = ids[..] else {
        unreachable!()
    };
    drop(ws);
    // The same library, taken further in two places.
    for file in files_under(&here) {
        let copy = there.join(file.strip_prefix(&here).unwrap());
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::copy(&file, copy).unwrap();
    }
    let open = |root: &Path| Workspace::open(root, b"passphrase", FAST_PARAMS).unwrap();
    let mut other = open(&there);
    other.tag_add(&newer, "there").unwrap();
    other.tag_add(&both, "there").unwrap();
    let archive = dirs[2].path().join("backup.tar");
    other
        .export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    let mut ws = open(&here);
    ws.tag_add(&older, "here").unwrap();
    ws.tag_add(&both, "here").unwrap();
    ws.soft_delete(&purged, 30).unwrap();
    ws.purge(&purged).unwrap();

    let heads = ws.local_heads();
    let check = ws.check_backup(&archive, b"pw").unwrap();
    let import = ws.import_backup(&archive, b"pw").unwrap();
    assert_eq!(check, import);
    assert_eq!((import.held, import.differing), (1, 4));
    assert_eq!(
        import.verdicts.into_iter().collect::<BTreeMap<_, _>>(),
        BTreeMap::from([
            (same, RestoreVerdict::Held),
            (older, RestoreVerdict::SetAside(SetAside::Older)),
            (newer, RestoreVerdict::SetAside(SetAside::Newer)),
            (both, RestoreVerdict::SetAside(SetAside::Divergent)),
            (purged, RestoreVerdict::SetAside(SetAside::Purged)),
        ])
    );
    assert_eq!(ws.local_heads(), heads, "each stays as it was");
}

/// A photo restored on the device that labelled it brings back ids this device issued. A new label
/// gets one of its own.
#[test]
fn a_label_added_after_a_restore_takes_no_id_of_a_restored_one() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let asset = described_photo(&mut ws, album, src.path());
    let archive = src.path().join("backup.tar");
    ws.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    drop(ws);
    fs::remove_dir_all(lib.path().join("media")).unwrap();

    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.import_backup(&archive, b"pw").unwrap().added, 1);
    let device = ws.device_id();
    let highest = |ws: &Workspace| {
        let sidecar = &ws.asset(&asset).unwrap().sidecar;
        sidecar.max_add_counter_for(&device).unwrap()
    };
    let restored = highest(&ws);
    ws.tag_add(&asset, "dusk").unwrap();
    assert!(highest(&ws) > restored);
}

/// B9: a history that lost the records a checkpoint stands for still goes on from them. Neither
/// side of the two reads as a conflict.
#[test]
fn a_checkpoint_past_the_other_head_is_later_and_no_conflict() {
    let dirs = [(); 3].map(|()| TempDir::new().unwrap());
    let mut a = fast_workspace(dirs[0].path());
    let asset = import_originals(&mut a, dirs[2].path(), 1, 64)[0];
    // Two edits, so the earlier head is inside the run and is not what the checkpoint follows.
    a.set_caption(&asset, "first").unwrap();
    a.set_caption(&asset, "second").unwrap();
    let early = dirs[2].path().join("early.tar");
    a.export_backup_with_params(&early, b"pw", FAST_PARAMS)
        .unwrap();
    let last = |ws: &Workspace| {
        let records = ws.asset(&asset).unwrap().chain.records();
        records.last().unwrap().clone()
    };
    let early_head = last(&a).record_hash();
    while last(&a).manifest.core.checkpoint.is_none() {
        let written = a.asset(&asset).unwrap().chain.records().len();
        assert!(written < 70, "no checkpoint after {written} records");
        a.set_caption(&asset, &format!("caption {written}"))
            .unwrap();
    }

    // The file of a library that never saw the replaced records.
    let mut input = a.backup_input().unwrap();
    let provenance = &mut input.assets[0].provenance;
    provenance.retain(|record| !record.is_replaceable());
    assert_eq!(provenance.len(), 2, "the create and the checkpoint");
    assert!(provenance.iter().all(|r| r.record_hash() != early_head));
    let late = dirs[2].path().join("late.tar");
    let bytes =
        backup::export_with_params(&input, b"pw", FAST_PARAMS, a.device_signer.as_ref()).unwrap();
    fs::write(&late, bytes).unwrap();

    for (name, held, carried, differs) in [
        ("behind", &early, &late, SetAside::Newer),
        ("ahead", &late, &early, SetAside::Older),
    ] {
        let mut b = same_account_device(&a, &dirs[1].path().join(name));
        assert_eq!(b.import_backup(held, b"pw").unwrap().added, 1, "{name}");
        let check = b.check_backup(carried, b"pw").unwrap();
        assert_eq!(
            check.verdicts,
            [(asset, RestoreVerdict::SetAside(differs))],
            "{name}"
        );
        assert_eq!(b.import_backup(carried, b"pw").unwrap(), check, "{name}");
    }
}

/// A library holds a photo with a record that came late, of a device revoked since. Its backup
/// restores the photo: a live device of the account held it and exported it. The record stays late
/// until the user admits it. The export of a device that is itself revoked is given no such trust.
#[test]
fn a_backup_with_a_late_record_restores_and_the_record_still_waits() {
    use super::super::admission::tests::revoke;
    use super::super::sync_apply::tests::{adopted_pair, entry, head_wire};

    let (mut pair, _) = adopted_pair();
    let (album, asset) = (pair.album, pair.asset);
    pair.b.rotate_epoch(album, &FeedRecords::default()).unwrap();
    let head = pair.b.asset(&asset).unwrap().chain.head();
    pair.a.set_caption(&asset, "Lake").unwrap();
    let wire = head_wire(&pair.a, asset);
    // Without the write key the record is held and not admitted.
    let key = pair.b.albums.get_mut(&album).unwrap().write_tier.take();
    pair.b
        .adopt_remote_head(entry(album, &wire, head).head())
        .unwrap();
    pair.b.albums.get_mut(&album).unwrap().write_tier = key;
    let maker = pair.a.device_id();
    revoke(&mut pair.b, maker);
    let archive = pair.staging.path().join("late.tar");
    pair.b
        .export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();

    for exporter_revoked in [false, true] {
        let lib = TempDir::new().unwrap();
        let mut c = same_account_device(&pair.b, lib.path());
        c.extend_account_directory(&pair.b.directory).unwrap();
        if exporter_revoked {
            revoke(&mut c, pair.b.device_id());
        }
        let import = c.import_backup(&archive, b"pw").unwrap();
        assert_eq!(import.added, usize::from(!exporter_revoked), "{import:?}");
        if exporter_revoked {
            assert_eq!(import.refused.len(), 1);
        } else {
            let held = c.asset(&asset).unwrap();
            assert_eq!(held.sidecar.caption.get().unwrap(), "Lake");
            assert!(!c.chain_is_admitted(held));
        }
    }
}
