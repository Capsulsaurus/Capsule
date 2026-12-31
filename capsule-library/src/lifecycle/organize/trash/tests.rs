use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use capsule_core::cbor;
use jiff::SignedDuration;
use tempfile::TempDir;

use super::*;
use crate::db::rows::CachedRepresentationRow;
use crate::library::{open_library, rebuild_index};
use crate::lifecycle::derivatives::tests::{pictures_of, record_of};
use crate::lifecycle::import::{WriteFault, with_write_fault};
use crate::lifecycle::{FAST_PARAMS, fast_workspace, media_dir};

/// A workspace with `n` plain (non-decodable) assets imported into one album.
fn library(lib: &TempDir, src: &TempDir, n: usize) -> (Workspace, Vec<Uuid>) {
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let ids = (0..n)
        .map(|i| {
            let path = src.path().join(format!("photo-{i}.jpg"));
            let mut bytes = b"\xFF\xD8\xFF".to_vec();
            bytes.extend_from_slice(format!("trash fixture {i}").as_bytes());
            fs::write(&path, bytes).unwrap();
            ws.import_asset(album, &path).unwrap()
        })
        .collect();
    (ws, ids)
}

fn chain_len(ws: &Workspace, asset: &Uuid) -> usize {
    ws.asset(asset).unwrap().chain.records().len()
}

fn until_of(ws: &Workspace, asset: &Uuid) -> Timestamp {
    ws.trash_entry(asset)
        .and_then(|entry| entry.retention_until)
        .expect("a trashed asset with a signed window")
}

/// The provenance records on disk for `asset`, read the way `Workspace::open` reads them.
fn chain_on_disk(ws: &Workspace, capture_utc: i64, asset: &Uuid) -> Vec<ProvenanceRecord> {
    let path =
        media_dir(ws.root(), capture_utc).join(format!("{}.provenance.cbor", asset.simple()));
    cbor::from_slice(&fs::read(path).expect("the provenance chain is kept")).unwrap()
}

#[test]
fn a_delete_lists_the_asset_with_its_signed_retention_until() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 2);
    assert!(ws.trash().is_empty());
    assert!(ws.trash_entry(&ids[0]).is_none());

    ws.soft_delete(&ids[0], 30).unwrap();

    let head = ws.asset(&ids[0]).unwrap().chain.records().last().unwrap();
    let signed: Timestamp = head
        .manifest
        .core
        .retention_until
        .as_deref()
        .unwrap()
        .parse()
        .unwrap();
    let entry = ws.trash_entry(&ids[0]).unwrap();
    assert_eq!(entry.retention_until, Some(signed));
    assert_eq!(ws.trash(), vec![entry]);
    assert!(ws.trash_entry(&ids[1]).is_none(), "the other asset is live");
}

#[test]
fn a_restore_before_retention_until_recovers_the_asset() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 1);
    ws.soft_delete(&ids[0], 30).unwrap();
    let until = until_of(&ws, &ids[0]);

    ws.restore_at(&ids[0], until - SignedDuration::from_secs(1))
        .unwrap();

    assert!(ws.trash_entry(&ids[0]).is_none());
    let head = ws.asset(&ids[0]).unwrap().chain.records().last().unwrap();
    assert_eq!(head.manifest.core.action, Action::TrashRestore);
    let row = ws.db().find_by_uuid(&ids[0].to_string()).unwrap().unwrap();
    assert!(!row.is_deleted, "the index follows the chain");
}

#[test]
fn a_restore_at_or_after_retention_until_is_refused_and_writes_nothing() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 1);
    ws.soft_delete(&ids[0], 30).unwrap();
    let until = until_of(&ws, &ids[0]);
    let before = chain_len(&ws, &ids[0]);

    for now in [until, until + SignedDuration::from_hours(1)] {
        match ws.restore_at(&ids[0], now) {
            Err(LifecycleError::RetentionElapsed {
                asset_id,
                retention_until,
            }) => {
                assert_eq!(asset_id, ids[0]);
                assert_eq!(retention_until, until.to_string());
            }
            other => panic!("expected RetentionElapsed, got {other:?}"),
        }
    }

    assert_eq!(chain_len(&ws, &ids[0]), before, "nothing was signed");
    assert!(
        ws.trash_entry(&ids[0]).is_some(),
        "the asset stays in the trash"
    );
}

#[test]
fn a_restore_or_purge_of_an_asset_outside_the_trash_is_refused() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 1);
    let before = chain_len(&ws, &ids[0]);

    assert!(matches!(ws.restore(&ids[0]), Err(LifecycleError::NotInTrash(id)) if id == ids[0]));
    assert!(matches!(ws.purge(&ids[0]), Err(LifecycleError::NotInTrash(id)) if id == ids[0]));
    assert!(matches!(
        ws.purge(&Uuid::now_v7()),
        Err(LifecycleError::NotFound(_))
    ));

    assert_eq!(chain_len(&ws, &ids[0]), before);
    assert!(ws.read_plaintext(&ids[0]).is_ok(), "nothing was removed");
}

#[test]
fn expiry_is_judged_by_retention_until_not_by_the_age_of_the_delete() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 2);
    // Deleted first with a long window, then second with none: the older delete is the one
    // still protected.
    ws.soft_delete(&ids[0], 30).unwrap();
    ws.soft_delete(&ids[1], 0).unwrap();
    let short = until_of(&ws, &ids[1]);
    let long = until_of(&ws, &ids[0]);

    let expired: Vec<Uuid> = ws
        .expired_trash(short)
        .into_iter()
        .map(|entry| entry.asset_id)
        .collect();
    assert_eq!(expired, vec![ids[1]]);
    assert!(
        ws.expired_trash(short - SignedDuration::from_secs(1))
            .is_empty()
    );
    assert_eq!(ws.expired_trash(long).len(), 2);
}

#[test]
fn an_early_purge_appends_the_signed_shorter_retention_reissue_first() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 1);
    ws.soft_delete(&ids[0], 30).unwrap();
    let until = until_of(&ws, &ids[0]);
    let capture_utc = ws.asset(&ids[0]).unwrap().capture_utc;
    let before = chain_len(&ws, &ids[0]);
    let now = until - SignedDuration::from_hours(24);

    let outcome = ws.purge_at(&ids[0], now).unwrap();

    let reissue = outcome
        .reissue
        .expect("an early purge re-issues the window");
    assert_eq!(reissue.manifest.core.action, Action::Delete);
    assert_eq!(
        reissue.manifest.core.retention_until.as_deref(),
        Some(now.to_string().as_str())
    );
    let on_disk = chain_on_disk(&ws, capture_utc, &ids[0]);
    assert_eq!(on_disk.len(), before + 1);
    assert_eq!(
        on_disk.last(),
        Some(&reissue),
        "the re-issue is the kept chain's head"
    );
}

#[test]
fn a_purge_after_retention_until_signs_nothing() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 1);
    ws.soft_delete(&ids[0], 30).unwrap();
    let until = until_of(&ws, &ids[0]);
    let capture_utc = ws.asset(&ids[0]).unwrap().capture_utc;
    let before = chain_len(&ws, &ids[0]);

    let outcome = ws.purge_at(&ids[0], until).unwrap();

    assert!(outcome.reissue.is_none());
    assert_eq!(chain_on_disk(&ws, capture_utc, &ids[0]).len(), before);
}

/// An edit in the trash comes after the delete, and a chain is a tombstone by the delete at its head.
#[test]
fn a_purge_after_an_edit_in_the_trash_ends_with_a_delete() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 2);
    ws.soft_delete(&ids[0], 30).unwrap();
    ws.set_hidden(&ids[0], true).unwrap();
    let until = until_of(&ws, &ids[0]);

    let reissue = ws.purge_at(&ids[0], until).unwrap().reissue.unwrap();
    assert_eq!(reissue.manifest.core.action, Action::Delete);
    drop(ws);

    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    let kept = ws.purged_chain(&ids[0]).expect("a tombstone, not damage");
    assert_eq!(kept.last(), Some(&reissue));
    assert_eq!(ws.asset_ids(), [ids[1]]);
}

#[test]
fn a_purge_leaves_no_original_derivative_or_cache_file_and_keeps_provenance() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let outside = TempDir::new().unwrap();
    let (mut ws, ids) = library(&lib, &src, 2);
    let (gone, kept) = (ids[0], ids[1]);
    // An edit keeps the blob the create binds beside the chain; a purge takes it too.
    ws.tag_add(&gone, "beach").unwrap();
    let create_blob = ws.create_metadata_blob_path(&gone).unwrap();
    assert!(create_blob.exists());
    let asset = ws.asset(&gone).unwrap();
    let original = ws.media_path(asset);
    let sidecar = ws.sidecar_path(asset);
    let blob = ws.metadata_blob_path(asset);
    let provenance = ws.provenance_path(asset);

    // Derivatives and cache entries for both assets, so the purge must tell them apart.
    let derivatives = pictures_of(&ws, &gone);
    fs::create_dir_all(&derivatives).unwrap();
    let mut doomed = vec![
        original.clone(),
        sidecar.clone(),
        blob.clone(),
        create_blob.clone(),
    ];
    let mut survivors = Vec::new();
    for (id, list) in [(gone, &mut doomed), (kept, &mut survivors)] {
        // The last is of a tier that a later version may have.
        let pictures = ["thumbnail.jxl", "preview.avif", "poster.webm"];
        let pictures = pictures.map(|name| derivatives.join(format!("{}.{name}", id.simple())));
        for path in pictures.into_iter().chain([record_of(&ws, &id)]) {
            fs::write(&path, b"derivative").unwrap();
            list.push(path);
        }
        let thumb = thumbnail_path(ws.root(), &id, ThumbnailSize::M).with_extension("webp");
        let cached = ws
            .root()
            .join("index")
            .join("cache")
            .join(id.simple().to_string());
        for path in [&thumb, &cached] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"cache").unwrap();
            list.push(path.clone());
        }
        ws.db()
            .upsert_representation(&CachedRepresentationRow {
                uuid: id.to_string(),
                tier: "preview".into(),
                format: Some("avif".into()),
                bytes: 5,
                path: cached.to_string_lossy().into_owned(),
                last_accessed_at: 0,
                pinned: false,
                is_owned_original: false,
            })
            .unwrap();
    }
    // A corrupt row naming a file outside the library is never followed.
    let foreign = outside.path().join("not-ours.jpg");
    fs::write(&foreign, b"someone else's").unwrap();
    ws.db()
        .upsert_representation(&CachedRepresentationRow {
            uuid: gone.to_string(),
            tier: "thumbnail".into(),
            format: None,
            bytes: 1,
            path: foreign.to_string_lossy().into_owned(),
            last_accessed_at: 0,
            pinned: false,
            is_owned_original: false,
        })
        .unwrap();

    let kept_rows = ws
        .db()
        .representations_for(&kept.to_string())
        .unwrap()
        .len();
    ws.soft_delete(&gone, 30).unwrap();
    let outcome = ws.purge(&gone).unwrap();

    for path in &doomed {
        assert!(!path.exists(), "{} survived the purge", path.display());
    }
    for path in &survivors {
        assert!(path.exists(), "{} belongs to another asset", path.display());
    }
    assert!(foreign.exists(), "a path outside the library is left alone");
    assert!(provenance.exists(), "the provenance chain is kept");
    assert_eq!(outcome.removed_files, doomed.len());
    assert!(ws.asset(&gone).is_none());
    assert!(ws.trash().is_empty());
    assert!(ws.db().find_by_uuid(&gone.to_string()).unwrap().is_none());
    assert!(
        ws.db()
            .representations_for(&gone.to_string())
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        ws.db()
            .representations_for(&kept.to_string())
            .unwrap()
            .len(),
        kept_rows
    );
}

#[test]
fn a_purged_asset_stays_gone_after_a_reopen_and_a_rebuild() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (gone, kept) = {
        let (mut ws, ids) = library(&lib, &src, 2);
        ws.soft_delete(&ids[0], 30).unwrap();
        ws.purge(&ids[0]).unwrap();
        (ids[0], ids[1])
    };

    {
        let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
        assert!(
            ws.asset(&gone).is_none(),
            "the kept chain alone is no asset"
        );
        assert!(ws.asset(&kept).is_some());
    }

    fs::remove_file(lib.path().join("index/library.sqlite")).unwrap();
    let library = open_library(lib.path()).unwrap();
    rebuild_index(&library).unwrap();
    assert!(
        library
            .db
            .find_by_uuid(&gone.to_string())
            .unwrap()
            .is_none()
    );
    assert!(
        library
            .db
            .find_by_uuid(&kept.to_string())
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_delete_survives_a_rebuild_still_trashed_with_its_window() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (asset, until) = {
        let (mut ws, ids) = library(&lib, &src, 1);
        ws.soft_delete(&ids[0], 30).unwrap();
        (ids[0], until_of(&ws, &ids[0]))
    };

    fs::remove_file(lib.path().join("index/library.sqlite")).unwrap();
    {
        let library = open_library(lib.path()).unwrap();
        rebuild_index(&library).unwrap();
        let row = library
            .db
            .find_by_uuid(&asset.to_string())
            .unwrap()
            .unwrap();
        assert!(row.is_deleted);
    }
    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(until_of(&ws, &asset), until);
}

#[test]
fn a_purge_records_a_tombstone_and_keeps_the_reissue_retrievable_across_a_reopen() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (gone, kept, reissue) = {
        let (mut ws, ids) = library(&lib, &src, 2);
        ws.soft_delete(&ids[0], 30).unwrap();
        let now = until_of(&ws, &ids[0]) - SignedDuration::from_hours(24);
        let reissue = ws.purge_at(&ids[0], now).unwrap().reissue.unwrap();
        assert_eq!(ws.tombstones(), BTreeSet::from([ids[0]]));
        assert_eq!(ws.purge_record(&ids[0]), Some(&reissue));
        assert_eq!(
            ws.local_heads().get(&ids[0]),
            Some(&reissue.record_hash()),
            "a purged asset is held at its kept chain's head"
        );
        (ids[0], ids[1], reissue)
    };

    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.tombstones(), BTreeSet::from([gone]));
    assert_eq!(ws.purge_record(&gone), Some(&reissue));
    assert_eq!(ws.purge_record(&kept), None);
    assert_eq!(ws.local_heads().get(&gone), Some(&reissue.record_hash()));
}

/// A process killed after the original went and before the sidecar did left an asset in neither
/// the trash nor the tombstones, which could not be purged again and which a backup could bring
/// back.
#[test]
fn an_interrupted_purge_is_finished_on_the_next_open() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (gone, kept, dir) = {
        let (mut ws, ids) = library(&lib, &src, 2);
        ws.soft_delete(&ids[0], 30).unwrap();
        let asset = ws.asset(&ids[0]).unwrap();
        let (original, sidecar) = (ws.media_path(asset), ws.sidecar_path(asset));
        let failed = with_write_fault(WriteFault::PurgeSidecar, 0, || ws.purge(&ids[0]));
        assert!(matches!(failed, Err(LifecycleError::Io(_))), "{failed:?}");
        assert!(!original.exists() && sidecar.exists());
        (ids[0], ids[1], original.parent().unwrap().to_path_buf())
    };

    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.tombstones(), BTreeSet::from([gone]));
    assert!(ws.asset(&gone).is_none() && ws.asset(&kept).is_some());
    assert!(
        ws.library
            .db
            .find_by_uuid(&gone.to_string())
            .unwrap()
            .is_none()
    );
    let left: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(&gone.simple().to_string()))
        .collect();
    assert_eq!(left, [format!("{}.provenance.cbor", gone.simple())]);
    assert!(!purge_marker(lib.path(), &gone).exists());
}

/// A fetch that was cut off keeps the plaintext it opened, so that it can go on; and a process
/// killed before the original reached its place leaves the whole of it.
#[test]
fn a_purge_removes_what_a_fetch_of_the_asset_left_even_when_it_is_interrupted() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 3);
    let staging = ws.fetch_dir().join(FETCH_STAGING_DIR);
    fs::create_dir_all(&staging).unwrap();
    let left = |id: &Uuid| {
        // Of an original this library has no record of: another device replaced it.
        let arriving = staging.join(fetch_staging_name(id, &"ab".repeat(32)));
        [arriving, ws.fetch_dir().join(format!("{id}.jpg"))]
    };
    let files: Vec<[PathBuf; 2]> = ids.iter().map(left).collect();
    for path in files.iter().flatten() {
        fs::write(path, b"plaintext").unwrap();
    }
    let exist = |at: usize| files[at].iter().filter(|path| path.exists()).count();

    ws.soft_delete(&ids[0], 30).unwrap();
    ws.purge(&ids[0]).unwrap();
    assert_eq!((exist(0), exist(1), exist(2)), (0, 2, 2));

    // Interrupted before anything went: the marker is all there is.
    ws.soft_delete(&ids[1], 30).unwrap();
    ws.mark_purging(&ids[1]).unwrap();
    drop(ws);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert!(ws.asset(&ids[1]).is_none());
    assert_eq!((exist(1), exist(2)), (0, 2));
}

/// An earlier build named a file still arriving by its ciphertext alone, so neither a fetch nor a
/// purge can tell whose it is. The next open removes it, and nothing else that is there.
#[test]
fn an_open_removes_a_cut_off_fetch_that_names_no_asset() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (staging, resumable) = {
        let (ws, ids) = library(&lib, &src, 1);
        let staging = ws.fetch_dir().join(FETCH_STAGING_DIR);
        let resumable = staging.join(fetch_staging_name(&ids[0], &"ab".repeat(32)));
        (staging, resumable)
    };
    let unnamed = staging.join(format!("{}.opening", "cd".repeat(32)));
    let foreign = staging.join("notes.txt");
    fs::create_dir_all(&staging).unwrap();
    for path in [&resumable, &unnamed, &foreign] {
        fs::write(path, b"plaintext").unwrap();
    }

    Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert!(!unnamed.exists());
    assert!(resumable.exists() && foreign.exists());
}

/// The marker names the chain head it purges, so it can never purge an asset whose chain moved
/// on: one restored, or deleted again with a new window.
#[test]
fn a_marker_for_another_chain_head_purges_nothing() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let ids = {
        let (mut ws, ids) = library(&lib, &src, 2);
        for id in &ids {
            ws.soft_delete(id, 30).unwrap();
            ws.mark_purging(id).unwrap();
            ws.restore(id).unwrap();
        }
        ws.soft_delete(&ids[1], 30).unwrap();
        ids
    };

    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert!(ws.tombstones().is_empty());
    assert!(ws.trash_entry(&ids[0]).is_none() && ws.trash_entry(&ids[1]).is_some());
    for id in &ids {
        assert!(ws.media_path(ws.asset(id).unwrap()).exists());
        assert!(!purge_marker(lib.path(), id).exists());
    }
}

#[test]
fn a_lost_sidecar_of_an_asset_that_was_not_purged_is_no_tombstone() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (live, trashed) = {
        let (mut ws, ids) = library(&lib, &src, 2);
        ws.soft_delete(&ids[1], 30).unwrap();
        for id in &ids {
            fs::remove_file(ws.sidecar_path(ws.asset(id).unwrap())).unwrap();
        }
        (ids[0], ids[1])
    };

    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert!(ws.asset(&live).is_none(), "the damaged asset is skipped");
    assert!(ws.asset(&trashed).is_none());
    assert!(
        ws.tombstones().is_empty(),
        "a chain whose head is not a delete, or whose original is still there, is damage"
    );
    assert!(!ws.local_heads().contains_key(&live));
    assert!(!ws.local_heads().contains_key(&trashed));
}

/// **Missing bytes are never evidence of a purge.** A device that keeps no originals holds a trashed
/// asset by its sidecar and chain alone, and still lists it, with its window, after a reopen.
#[test]
fn a_trashed_asset_whose_original_is_not_here_is_no_tombstone() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (asset, until) = {
        let (mut ws, ids) = library(&lib, &src, 1);
        ws.soft_delete(&ids[0], 30).unwrap();
        fs::remove_file(ws.media_path(ws.asset(&ids[0]).unwrap())).unwrap();
        (ids[0], until_of(&ws, &ids[0]))
    };

    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert!(ws.tombstones().is_empty());
    assert_eq!(until_of(&ws, &asset), until);
    ws.restore(&asset).unwrap();
    assert!(ws.trash_entry(&asset).is_none());
}

/// **The trash keeps the original.** A delete, one that asks for no time included, and a restore of
/// it leave the bytes where they are, whatever becomes of the records. Only the purge takes them.
#[test]
fn a_delete_keeps_the_original_until_the_purge() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 1);
    let bytes = ws.read_plaintext(&ids[0]).unwrap();
    for days in [30, 0] {
        ws.soft_delete(&ids[0], days).unwrap();
        assert_eq!(ws.read_plaintext(&ids[0]).unwrap(), bytes, "{days}");
        ws.restore_judged(&ids[0]).unwrap();
        assert_eq!(ws.read_plaintext(&ids[0]).unwrap(), bytes, "{days}");
    }
    let original = ws.media_path(ws.asset(&ids[0]).unwrap());
    ws.soft_delete(&ids[0], 30).unwrap();
    ws.purge(&ids[0]).unwrap();
    assert!(!original.exists());
}

#[test]
fn an_older_backup_or_peer_copy_never_resurrects_a_purged_asset() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 1);
    let archive = src.path().join("before-purge.tar");
    ws.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    ws.soft_delete(&ids[0], 30).unwrap();
    ws.purge(&ids[0]).unwrap();

    let added = ws.import_backup(&archive, b"pw").unwrap().added;
    assert_eq!(added, 0);
    assert!(ws.asset(&ids[0]).is_none());

    let bytes = fs::read(&archive).unwrap();
    let mut artifact =
        capsule_core::backup::BackupArtifact::open(&bytes, b"pw", &ws.exporter_verifying_key())
            .unwrap();
    let restored = artifact
        .restore(capsule_core::backup::RestoreMode::Commit, &BTreeMap::new())
        .unwrap()
        .applied;
    let refused = ws
        .apply_peer_restored(&restored[0], &mut artifact, &ws.directory.clone())
        .unwrap_err();
    assert!(matches!(refused, LifecycleError::Purged(id) if id == ids[0]));
    assert!(ws.asset(&ids[0]).is_none());
}

/// A drain whose feed lists every asset in `heads` at the record at that index of its chain,
/// with the latest server `changed_at` it saw.
fn drain_at(ws: &Workspace, changed_at: Timestamp, heads: &[(Uuid, usize)]) -> FeedDrain {
    FeedDrain {
        latest_changed_at: Some(changed_at),
        server_heads: heads
            .iter()
            .map(|(asset, at)| {
                let head = ws.asset(asset).unwrap().chain.records()[*at].record_hash();
                (*asset, Some(head))
            })
            .collect(),
        // The server received each delete as it was signed.
        deadlines: heads
            .iter()
            .filter_map(|(asset, _)| Some((*asset, ws.trash_entry(asset)?.retention_until?)))
            .collect(),
    }
}

fn ids_of(entries: &[TrashEntry]) -> Vec<Uuid> {
    entries.iter().map(|e| e.asset_id).collect()
}

/// **Expiry is judged by the server's clock as the drain saw it, never the device's.** The
/// sweep has no clock parameter at all: with no drain, or a drain that saw no entry, nothing
/// has expired; with one, the latest `changed_at` alone decides, however far the device's own
/// clock has run past the window.
#[test]
fn a_retention_sweep_judges_by_the_latest_changed_at_alone() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 1);
    ws.soft_delete(&ids[0], 30).unwrap();
    let until = until_of(&ws, &ids[0]);
    let indexed = [(ids[0], chain_len(&ws, &ids[0]) - 1)];

    assert!(ws.expired_trash_after_drain(None).is_empty());
    let no_reading = FeedDrain {
        latest_changed_at: None,
        ..drain_at(&ws, until, &indexed)
    };
    assert_eq!(no_reading.judged_at(), None);
    assert!(
        ws.expired_trash_after_drain(Some(&no_reading)).is_empty(),
        "no server clock reading, so nothing is judged expired"
    );
    // The device's clock is past the window (the trash itself says so), the server's is not.
    assert_eq!(
        ids_of(&ws.expired_trash(until + SignedDuration::from_hours(1))),
        vec![ids[0]]
    );
    let behind = drain_at(&ws, until - SignedDuration::from_secs(1), &indexed);
    assert!(
        ws.expired_trash_after_drain(Some(&behind)).is_empty(),
        "a device clock running ahead never purges early"
    );
    let at_until = drain_at(&ws, until, &indexed);
    assert_eq!(at_until.judged_at(), Some(until));
    assert_eq!(
        ids_of(&ws.expired_trash_after_drain(Some(&at_until))),
        vec![ids[0]]
    );
}

/// **The server's deadline decides, not the date the record signs.** It counted the window from its
/// receipt of a delete that was held for days, or lengthened a member's, and an asset it gave no
/// deadline for never expires.
#[test]
fn a_retention_sweep_waits_for_the_servers_deadline() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 1);
    ws.soft_delete(&ids[0], 1).unwrap();
    let signed = until_of(&ws, &ids[0]);
    let received_late = signed + SignedDuration::from_hours(24 * 5);
    let at = |now, deadline: Option<Timestamp>| {
        let mut drain = drain_at(&ws, now, &[(ids[0], chain_len(&ws, &ids[0]) - 1)]);
        drain.deadlines = deadline.map(|at| (ids[0], at)).into_iter().collect();
        ids_of(&ws.expired_trash_after_drain(Some(&drain)))
    };
    let past_signed = signed + SignedDuration::from_hours(1);
    assert!(at(past_signed, Some(received_late)).is_empty());
    assert!(at(received_late, None).is_empty());
    assert_eq!(at(received_late, Some(received_late)), vec![ids[0]]);
}

/// **A held delete never expires.** The server has no window running for a `delete` it has not
/// indexed, so the sweep keeps the asset however late the server's clock is: not listed, listed
/// at its create, or listed by an entry that carries no record. Only once the feed's head is
/// the delete (or a record after it) does the window run; the user's own purge still removes a
/// held one.
#[test]
fn a_retention_sweep_never_expires_a_held_delete() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 2);
    for id in &ids {
        ws.soft_delete(id, 1).unwrap();
    }
    let late = until_of(&ws, &ids[0]).max(until_of(&ws, &ids[1])) + SignedDuration::from_hours(1);
    let delete_at = chain_len(&ws, &ids[0]) - 1;

    let unlisted = drain_at(&ws, late, &[(ids[1], delete_at)]);
    assert_eq!(
        ids_of(&ws.expired_trash_after_drain(Some(&unlisted))),
        vec![ids[1]],
        "the unlisted asset's delete is held"
    );
    let at_create = drain_at(&ws, late, &[(ids[0], 0), (ids[1], 0)]);
    assert!(
        ws.expired_trash_after_drain(Some(&at_create)).is_empty(),
        "the server's head precedes both deletes"
    );
    let mut no_record = drain_at(&ws, late, &[(ids[1], delete_at)]);
    no_record.server_heads.insert(ids[0], None);
    assert_eq!(
        ids_of(&ws.expired_trash_after_drain(Some(&no_record))),
        vec![ids[1]],
        "an entry with no record is no evidence the server indexed the delete"
    );
    let mut foreign = drain_at(&ws, late, &[]);
    foreign
        .server_heads
        .insert(ids[0], Some(capsule_core::crypto::hash::hash_bytes(b"x")));
    assert!(
        ws.expired_trash_after_drain(Some(&foreign)).is_empty(),
        "a head this chain does not hold"
    );

    ws.purge(&ids[0]).unwrap();
    assert_eq!(ws.tombstones(), BTreeSet::from([ids[0]]));
}

/// **A purged asset's held records are delivered from its kept chain.** The whole chain stays
/// readable after a purge and after a reopen: the create, the delete the server never saw, and
/// the shorter-retention re-issue at its head, so a delivery can send the stretch after the
/// server's head from the tombstone.
#[test]
fn a_purged_asset_keeps_its_whole_chain_across_a_reopen() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (gone, chain) = {
        let (mut ws, ids) = library(&lib, &src, 2);
        ws.soft_delete(&ids[0], 30).unwrap();
        let now = until_of(&ws, &ids[0]) - SignedDuration::from_hours(24);
        let reissue = ws.purge_at(&ids[0], now).unwrap().reissue.unwrap();
        let chain = ws.purged_chain(&ids[0]).expect("a kept chain").to_vec();
        assert_eq!(chain.last(), Some(&reissue));
        assert_eq!(
            chain.first().map(|r| r.manifest.core.action),
            Some(Action::Create)
        );
        let actions: Vec<_> = chain
            .iter()
            .rev()
            .take(2)
            .map(|r| r.manifest.core.action)
            .collect();
        assert_eq!(
            actions,
            vec![Action::Delete, Action::Delete],
            "the re-issue over the held delete"
        );
        assert_eq!(ws.purged_chain(&ids[1]), None);
        (ids[0], chain)
    };

    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.purged_chain(&gone), Some(chain.as_slice()));
    assert_eq!(ws.purge_record(&gone), chain.last());
}

/// A delete that names no window keeps the photo for as long as its album was made to, and one
/// that names a window has that. No album keeps deleted photos for under 30 days.
#[test]
fn a_delete_without_a_window_has_the_albums() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, mut ids) = library(&lib, &src, 2);
    let refused = ws.create_album_keeping("Short", 29);
    assert!(matches!(refused, Err(LifecycleError::AlbumRetention(29))));
    let album = ws.create_album_keeping("Archive", 90).unwrap();
    assert_eq!(ws.album_retention_secs(&album), 90 * 24 * 60 * 60);
    for n in 0..2 {
        let file = src.path().join(format!("photo-{n}.jpg"));
        ids.push(ws.import_asset(album, &file).unwrap());
    }
    ws.rename_album(album, "Kept").unwrap();
    // An app asks for 30 days every time.
    assert_eq!(ws.at_least_the_albums(&ids[0], 7), 7);
    assert_eq!(ws.at_least_the_albums(&ids[2], 30), 90);
    assert_eq!(ws.at_least_the_albums(&ids[2], 120), 120);
    drop(ws);
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();

    for (asset, asked, days) in [
        (ids[0], None, 30),
        (ids[1], Some(7), 7),
        (ids[2], None, 90),
        (ids[3], Some(7), 7),
    ] {
        ws.soft_delete(&asset, asked).unwrap();
        let entry = ws.trash_entry(&asset).unwrap();
        let window = entry
            .retention_until
            .unwrap()
            .duration_since(entry.deleted_at);
        let off = (window - SignedDuration::from_hours(24 * days)).abs();
        assert!(off < SignedDuration::from_secs(5), "{asked:?}: {window}");
    }
}

/// The bytes of every file in the library that a purge may remove, each file once.
#[cfg(unix)]
fn bytes_held(ws: &Workspace) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    let mut inodes = BTreeMap::new();
    let mut dirs = vec![ws.root().to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                dirs.push(path);
            } else if !name.ends_with(".provenance.cbor") && !name.contains("sqlite") {
                let meta = fs::metadata(&path).unwrap();
                inodes.insert(meta.ino(), meta.len());
            }
        }
    }
    inodes.values().sum()
}

/// The size of each asset, all of which could be read.
#[cfg(unix)]
fn read_sizes(sizes: &PurgeSizes) -> Vec<u64> {
    sizes
        .each
        .iter()
        .map(|size| *size.as_ref().unwrap())
        .collect()
}

/// The size told before a purge is what the purge then frees: the original, its derivatives, what a
/// fetch left and the original an edit displaced, and nothing of the other asset's.
#[cfg(unix)]
#[test]
fn a_purge_frees_the_bytes_it_was_sized_at() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 2);
    let pictures = pictures_of(&ws, &ids[0]);
    let staging = ws.fetch_dir().join(FETCH_STAGING_DIR);
    fs::create_dir_all(&pictures).unwrap();
    fs::create_dir_all(&staging).unwrap();
    for id in &ids {
        let preview = format!("{}.preview.avif", id.simple());
        fs::write(pictures.join(preview), vec![1; 700]).unwrap();
        fs::write(staging.join(fetch_staging_name(id, "00")), vec![2; 900]).unwrap();
        ws.soft_delete(id, 30).unwrap();
    }
    let asset = ws.asset(&ids[0]).unwrap().clone();
    ws.hold_superseded(&asset).unwrap().expect("held");

    let sizes = ws.purge_sizes(&ids);
    let each = read_sizes(&sizes);
    assert!(each.iter().all(|bytes| *bytes > 1600));
    let before = bytes_held(&ws);
    let again = ws.purge_sizes(&ids);
    assert_eq!(
        (read_sizes(&again), again.total),
        (each.clone(), sizes.total),
        "sizing changes nothing"
    );
    ws.purge(&ids[0]).unwrap();
    // The displaced original is a second name of the original, so together they are one file, whose
    // names go in the one purge.
    assert_eq!(before - bytes_held(&ws), each[0]);
    ws.purge(&ids[1]).unwrap();
    assert_eq!(before - bytes_held(&ws), sizes.total);
}

/// An original that an entry in another album names too is freed only with the last of them.
#[cfg(unix)]
#[test]
fn an_original_two_albums_share_is_freed_with_the_second_entry() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 1);
    let original = fs::metadata(ws.original_path(&ids[0]).unwrap())
        .unwrap()
        .len();
    let family = ws.create_album("Family").unwrap();
    let entry = ws.add_to_album(&ids[0], family).unwrap().asset_id;
    let both = [ids[0], entry];

    for id in &both {
        ws.soft_delete(id, 30).unwrap();
    }
    let sizes = ws.purge_sizes(&both);
    let each = read_sizes(&sizes);
    assert_eq!(sizes.total, each.iter().sum::<u64>() + original);
    let held = bytes_held(&ws);
    ws.purge(&ids[0]).unwrap();
    assert_eq!(held - bytes_held(&ws), each[0]);
    ws.purge(&entry).unwrap();
    assert_eq!(held - bytes_held(&ws), sizes.total);
}

/// An asset that cannot be sized says so in its own place, and the total is that of the others.
#[test]
fn an_asset_that_cannot_be_sized_leaves_the_others_sized() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (ws, ids) = library(&lib, &src, 1);
    let sizes = ws.purge_sizes(&[Uuid::nil(), ids[0]]);
    assert!(matches!(sizes.each[0], Err(LifecycleError::NotFound(_))));
    assert_eq!(sizes.each[1].as_ref().ok(), Some(&sizes.total));
    assert!(sizes.total > 0);

    let derivatives = pictures_of(&ws, &ids[0]);
    let _ = fs::remove_dir_all(&derivatives);
    fs::create_dir_all(derivatives.parent().unwrap()).unwrap();
    fs::write(&derivatives, "not a directory").unwrap();
    let sizes = ws.purge_sizes(&ids);
    assert!(matches!(sizes.each[0], Err(LifecycleError::Io(_))));
    assert_eq!(sizes.total, 0);
}

/// Emptying takes what a move left behind once the photo is nowhere but in the trash, and leaves it
/// while the photo is live in another album.
#[test]
fn emptying_takes_what_a_move_left_only_with_the_photo_itself() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, ids) = library(&lib, &src, 1);
    let family = ws.create_album("Family").unwrap();
    let entry = ws.move_to_album(&ids[0], family).unwrap().asset_id;
    assert!(ws.trash_to_empty().is_empty(), "the photo is live");

    ws.soft_delete(&entry, 30).unwrap();
    assert_eq!(ids_of(&ws.trash_listing()), [entry]);
    let doomed: BTreeSet<Uuid> = ids_of(&ws.trash_to_empty()).into_iter().collect();
    assert_eq!(doomed, BTreeSet::from([ids[0], entry]));

    ws.hold_newer([entry]);
    assert!(
        ws.trash_to_empty().is_empty(),
        "what a newer version wrote may be the photo's restore"
    );
    ws.hold_newer([]);
    for id in &doomed {
        ws.purge(id).unwrap();
    }
    assert!(ws.trash().is_empty());
}
