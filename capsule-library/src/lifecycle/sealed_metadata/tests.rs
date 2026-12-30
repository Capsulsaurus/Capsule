use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use capsule_core::cbor;
use tempfile::TempDir;
use walkdir::WalkDir;

use super::*;
use crate::lifecycle::{CullFlag, FAST_PARAMS, FeedRecords, fast_workspace};

/// A library with `count` photos in one album.
fn library(root: &Path, count: usize) -> (Workspace, Vec<Uuid>) {
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(root);
    let album = ws.create_album("Trip").unwrap();
    let ids = (0..count).map(|n| {
        let photo = src.path().join(format!("photo-{n}.jpg"));
        let bytes = [b"\xFF\xD8\xFF".as_slice(), format!("photo {n}").as_bytes()].concat();
        fs::write(&photo, bytes).unwrap();
        ws.import_asset(album, &photo).unwrap()
    });
    let ids = ids.collect();
    (ws, ids)
}

fn reopen(root: &Path) -> Workspace {
    Workspace::open(root, b"passphrase", FAST_PARAMS).unwrap()
}

fn blob_of(ws: &Workspace, id: &Uuid) -> PathBuf {
    ws.metadata_blob_path(&ws.assets[id])
}

/// Every file below `media/` with its bytes.
fn media(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    WalkDir::new(root.join("media"))
        .into_iter()
        .map(|entry| entry.unwrap().into_path())
        .filter(|path| path.is_file())
        .map(|path| (path.clone(), fs::read(path).unwrap()))
        .collect()
}

/// The chain and the sidecar that are held of `id`.
fn held(ws: &Workspace, id: &Uuid) -> (Vec<u8>, Vec<u8>) {
    let asset = &ws.assets[id];
    let chain = cbor::to_canonical_vec(&asset.chain.records().to_vec()).unwrap();
    (chain, asset.sidecar.to_canonical_vec())
}

/// Make the file at `path` another one, or remove it.
fn harm(path: &Path, removed: bool) {
    if removed {
        fs::remove_file(path).unwrap();
    } else {
        let mut bytes = fs::read(path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(path, bytes).unwrap();
    }
}

fn is_refused<T>(result: Result<T>, id: &Uuid) -> bool {
    matches!(result, Err(LifecycleError::MetadataChanged { asset_id, .. }) if asset_id == *id)
}

/// Whatever wrote it, an open library has the hash and the length of the sealed metadata, and the
/// bytes come from the file.
#[test]
fn the_bytes_are_left_in_the_file() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = library(lib.path(), 1);
    let id = ids[0];
    let check = |ws: &Workspace, after: &str| {
        let file = fs::read(blob_of(ws, &id)).unwrap();
        let blob = &ws.assets[&id].metadata_blob;
        assert_eq!(blob.unwritten(), None, "after {after}");
        assert_eq!(blob.hash(), Some(blob_ciphertext_hash(&file)), "{after}");
        assert_eq!(blob.size(), file.len() as u64, "{after}");
        assert_eq!(ws.sealed_metadata(&id).unwrap(), file, "{after}");
        file
    };
    let imported = check(&ws, "the import");
    ws.tag_add(&id, "coast").unwrap();
    let edited = check(&ws, "an edit");
    assert_ne!(edited, imported);
    ws.soft_delete(&id, 30).unwrap();
    assert_eq!(check(&ws, "a delete"), edited);
    drop(ws);
    assert_eq!(check(&reopen(lib.path()), "an open"), edited);
}

/// An import that fails after the files are written, because the index refuses the rows, holds none of
/// the bytes either.
#[test]
fn a_photo_without_an_index_row_holds_no_bytes_of_its_metadata() {
    use crate::import::record::tests::refuse_rows;

    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = library(lib.path(), 1).0;
    let album = ws.create_album("Refused").unwrap();
    refuse_rows(&ws);
    for n in 0..3 {
        let file = src.path().join(format!("refused-{n}.jpg"));
        fs::write(&file, format!("refused {n}")).unwrap();
        ws.import_asset(album, &file)
            .expect_err("the row is refused");
    }
    assert_eq!(ws.assets.len(), 4, "the files are in the library");
    let held = ws
        .assets
        .values()
        .filter_map(|a| a.metadata_blob.unwritten());
    assert_eq!(held.map(<[u8]>::len).sum::<usize>(), 0, "bytes held");
    for id in ws.asset_ids() {
        let file = fs::read(blob_of(&ws, &id)).unwrap();
        assert_eq!(ws.sealed_metadata(&id).unwrap(), file);
    }
}

/// Sealed metadata that is another one than at the open, or gone, stops everything that would replace
/// it, leave it behind or send it. Nothing is written over what is there, and once the file is back
/// all of it works.
#[test]
fn a_changed_or_missing_file_is_refused_and_not_written_over() {
    for (removed, edited) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("removed: {removed}, edited before: {edited}");
        let (lib, out) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let (mut ws, ids) = library(lib.path(), 2);
        let (id, other) = (ids[0], ids[1]);
        let archive = out.path().join("before.tar");
        if edited {
            ws.tag_add(&id, "coast").unwrap();
        }
        ws.export_backup_with_params(&archive, b"pw", FAST_PARAMS)
            .unwrap();
        let blob = blob_of(&ws, &id);
        let sound = fs::read(&blob).unwrap();
        harm(&blob, removed);
        let (files, records) = (media(lib.path()), held(&ws, &id));

        let error = ws.sealed_metadata(&id).unwrap_err().to_string();
        assert!(error.contains(blob.to_str().unwrap()), "{error}");
        assert!(is_refused(ws.tag_add(&id, "beach"), &id), "{case}");
        assert!(is_refused(ws.set_rating(&id, 3), &id), "{case}");
        assert!(is_refused(ws.soft_delete(&id, 30), &id), "{case}");
        if !edited {
            assert!(is_refused(ws.upload_bundle(&id), &id), "{case}");
            let album = ws.assets[&id].album_id;
            ws.rotate_epoch(album, &FeedRecords::default()).unwrap();
            assert!(is_refused(ws.reseal_create(&id), &id), "{case}");
        }
        let partial = out.path().join("partial.tar");
        let exported = ws.export_backup_with_params(&partial, b"pw", FAST_PARAMS);
        assert!(is_refused(exported, &id), "{case}");
        assert!(!partial.exists(), "{case}");
        let flags = [(id, CullFlag::Pick), (other, CullFlag::Pick)].into();
        assert!(is_refused(ws.write_cull(&flags, |_| {}), &id), "{case}");
        let swept = ws.sweep(&[other, id], Some(30), |_| {});
        assert!(is_refused(swept, &id), "{case}");

        assert_eq!(media(lib.path()), files, "{case}");
        assert_eq!(held(&ws, &id), records, "{case}");
        assert!(!ws.is_trashed(&other), "{case}");

        fs::write(&blob, &sound).unwrap();
        ws.tag_add(&id, "beach").unwrap();
        ws.soft_delete(&id, 30).unwrap();
        ws.restore(&id).unwrap();
        ws.upload_bundle(&id).unwrap();
        drop(ws);
        let ws = reopen(lib.path());
        assert!(ws.assets[&id].sidecar.tags_user.value().contains("beach"));
        assert_eq!(ws.check(true).findings, [], "{case}");
    }
}

/// Flagging and sweeping many names the photo whose sealed metadata went missing, and leaves it out.
/// A file that is attached to a photo and cannot follow it into the trash stays.
#[test]
fn one_photo_that_cannot_be_written_holds_up_no_other() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = library(lib.path(), 3);
    let (lost, photo, file) = (ids[0], ids[1], ids[2]);
    ws.set_attachment(&file, Some(photo)).unwrap();
    for id in [&lost, &file] {
        fs::remove_file(blob_of(&ws, id)).unwrap();
    }

    let (editable, left) = ws.split_editable([lost, photo]);
    assert_eq!(editable, [photo]);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].asset_id, lost);
    assert!(left[0].reason.contains("sealed metadata"), "{left:?}");
    let plan = ws
        .plan_cull(&[lost, photo], &BTreeSet::new(), CullFlag::Pick, true)
        .unwrap();
    assert_eq!(plan.uneditable, left);
    let changes: Vec<Uuid> = plan.changes.iter().map(|change| change.asset_id).collect();
    assert_eq!(changes, [photo]);

    ws.soft_delete(&photo, 30).unwrap();
    assert!(ws.is_trashed(&photo));
    assert!(!ws.is_trashed(&file));
}

/// A photo whose sealed metadata was already another one or gone at the open is edited, deleted and
/// brought back as before: its file is then the one that the library knows.
#[test]
fn what_an_open_found_is_not_refused_later() {
    for removed in [false, true] {
        let lib = TempDir::new().unwrap();
        let (ws, ids) = library(lib.path(), 1);
        let id = ids[0];
        let blob = blob_of(&ws, &id);
        drop(ws);
        harm(&blob, removed);

        let mut ws = reopen(lib.path());
        let found = if removed {
            Vec::new()
        } else {
            fs::read(&blob).unwrap()
        };
        assert_eq!(ws.sealed_metadata(&id).unwrap(), found);
        ws.soft_delete(&id, 30).unwrap();
        ws.restore(&id).unwrap();
        assert_eq!(fs::read(&blob).unwrap_or_default(), found);
        ws.tag_add(&id, "coast").unwrap();
        assert_eq!(ws.sealed_metadata(&id).unwrap(), fs::read(&blob).unwrap());
        drop(ws);
        let ws = reopen(lib.path());
        assert!(ws.assets[&id].sidecar.tags_user.value().contains("coast"));
    }
}
