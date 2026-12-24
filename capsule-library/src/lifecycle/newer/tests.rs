use std::path::PathBuf;

use capsule_core::crypto::provenance::ProvenanceChain;
use tempfile::TempDir;

use super::*;
use crate::lifecycle::{FAST_PARAMS, fast_workspace};

fn library(lib: &TempDir) -> (Uuid, PathBuf, PathBuf) {
    let src = TempDir::new().unwrap();
    let img = src.path().join("photo.jpg");
    fs::write(&img, b"\xFF\xD8\xFF the original").unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let id = ws.import_asset(album, &img).unwrap();
    ws.tag_add(&id, "coast").unwrap();
    let asset = ws.asset(&id).unwrap();
    let (chain, sidecar) = (ws.provenance_path(asset), ws.sidecar_path(asset));
    (id, chain, sidecar)
}

fn reopen(lib: &TempDir) -> Workspace {
    Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap()
}

/// Refused every way an edit is made, with both signed files as they were.
fn refuses_every_edit(ws: &mut Workspace, id: Uuid, files: [&PathBuf; 2]) {
    let before = files.map(|file| fs::read(file).unwrap());
    let edits: [fn(&mut Workspace, &Uuid) -> Result<()>; 3] = [
        |ws, id| ws.tag_add(id, "lost"),
        |ws, id| ws.set_caption(id, "lost"),
        |ws, id| ws.soft_delete(id, 30),
    ];
    let shown = ws.asset(&id).is_some();
    for edit in edits {
        let error = edit(ws, &id).expect_err("refused");
        // An asset this build cannot read is not held at all, so an edit may look it up first.
        assert!(
            matches!(error, LifecycleError::NewerVersion(refused) if refused == id)
                || (!shown && matches!(error, LifecycleError::NotFound(_))),
            "{error}"
        );
    }
    assert_eq!(files.map(|file| fs::read(file).unwrap()), before);
}

/// The newest record is of a later protocol date and still decodes: the asset is listed.
#[test]
fn a_readable_asset_of_a_later_protocol_is_shown_and_not_edited() {
    let lib = TempDir::new().unwrap();
    let (id, chain, sidecar) = library(&lib);
    let mut records: Vec<ProvenanceRecord> = cbor::from_slice(&fs::read(&chain).unwrap()).unwrap();
    let head = records.last_mut().unwrap();
    head.manifest.core.protocol_version = "2999-01-01".into();
    fs::write(&chain, cbor::to_canonical_vec(&records).unwrap()).unwrap();

    let mut ws = reopen(&lib);
    assert!(ws.asset(&id).is_some(), "shown");
    assert_eq!(ws.newer_assets(), &BTreeSet::from([id]));
    assert!(ws.check(true).findings.is_empty(), "not damage");
    refuses_every_edit(&mut ws, id, [&chain, &sidecar]);
}

/// A sidecar or a record this build cannot decode: the asset is named, and is not damage.
#[test]
fn an_unreadable_asset_of_a_newer_version_is_named_and_not_damage() {
    let text = |value: &str| ciborium::Value::from(value);
    let set = |bytes: &[u8], key: ciborium::Value, to: ciborium::Value| {
        let mut value: ciborium::Value = cbor::from_slice(bytes).unwrap();
        let map = value.as_map_mut().unwrap();
        map.iter_mut().find(|(k, _)| *k == key).unwrap().1 = to;
        value
    };
    for in_sidecar in [true, false] {
        let lib = TempDir::new().unwrap();
        let (id, chain, sidecar) = library(&lib);
        if in_sidecar {
            let newer = set(&fs::read(&sidecar).unwrap(), 0.into(), 99.into());
            fs::write(&sidecar, cbor::to_canonical_vec(&newer).unwrap()).unwrap();
        } else {
            let records: Vec<ProvenanceRecord> =
                cbor::from_slice(&fs::read(&chain).unwrap()).unwrap();
            let newer: Vec<_> = records
                .iter()
                .map(|record| {
                    let bytes = cbor::to_canonical_vec(record).unwrap();
                    set(&bytes, text("version"), 99.into())
                })
                .collect();
            fs::write(&chain, cbor::to_canonical_vec(&newer).unwrap()).unwrap();
        }

        let mut ws = reopen(&lib);
        assert_eq!(ws.newer_assets(), &BTreeSet::from([id]), "{in_sidecar}");
        assert!(
            ws.check(true).findings.is_empty(),
            "{in_sidecar}: not damage"
        );
        refuses_every_edit(&mut ws, id, [&chain, &sidecar]);
        drop(ws);

        fs::write(&chain, b"not cbor").unwrap();
        if !in_sidecar {
            let ws = reopen(&lib);
            assert!(ws.newer_assets().is_empty(), "damage is still damage");
            assert_eq!(ws.check(false).findings.len(), 1);
        }
    }
}

/// What the feed holds from a newer version is refused the same way.
#[test]
fn an_asset_the_feed_holds_from_a_newer_version_is_not_edited() {
    let lib = TempDir::new().unwrap();
    let (id, chain, sidecar) = library(&lib);
    let mut ws = reopen(&lib);
    assert!(ws.newer_assets().is_empty());
    ws.hold_newer([id]);
    refuses_every_edit(&mut ws, id, [&chain, &sidecar]);
    assert_eq!(
        ProvenanceChain::verify_walk(ws.asset(&id).unwrap().chain.records()),
        Ok(())
    );
}
