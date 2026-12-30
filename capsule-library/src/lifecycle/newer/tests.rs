use std::path::PathBuf;

use capsule_core::backup::{BackupArtifact, RestoreMode};
use capsule_core::crypto::provenance::ProvenanceChain;
use tempfile::TempDir;

use super::*;
use crate::lifecycle::import::{WriteFault, with_write_fault};
use crate::lifecycle::integrity::{Damage, Finding};
use crate::lifecycle::sync_apply::Adoption;
use crate::lifecycle::sync_apply::tests::{adopted_pair, entry, head_wire};
use crate::lifecycle::{FAST_PARAMS, fast_workspace};

/// What of an asset's signed files a newer version wrote.
#[derive(Debug, Clone, Copy)]
enum Newer {
    /// Its sidecar, under a later schema.
    Sidecar,
    /// Its records, under a later schema.
    Record,
    /// Its newest record, of a later protocol date, which still decodes.
    Protocol,
}

impl Newer {
    fn write(self, chain: &Path, sidecar: &Path) {
        let set = |bytes: &[u8], key: ciborium::Value| {
            let mut value: ciborium::Value = cbor::from_slice(bytes).unwrap();
            let map = value.as_map_mut().unwrap();
            map.iter_mut().find(|(k, _)| *k == key).unwrap().1 = 99.into();
            value
        };
        let mut records: Vec<ProvenanceRecord> =
            cbor::from_slice(&fs::read(chain).unwrap()).unwrap();
        let (path, bytes) = match self {
            Self::Sidecar => {
                let newer = set(&fs::read(sidecar).unwrap(), 0.into());
                (sidecar, cbor::to_canonical_vec(&newer))
            }
            Self::Record => {
                let newer: Vec<_> = records
                    .iter()
                    .map(|record| {
                        let bytes = cbor::to_canonical_vec(record).unwrap();
                        set(&bytes, ciborium::Value::from("version"))
                    })
                    .collect();
                (chain, cbor::to_canonical_vec(&newer))
            }
            Self::Protocol => {
                let head = records.last_mut().unwrap();
                head.manifest.core.protocol_version = "2999-01-01".into();
                (chain, cbor::to_canonical_vec(&records))
            }
        };
        fs::write(path, bytes.unwrap()).unwrap();
    }
}

/// Every file below `dir` whose name leads with `id`, with its bytes.
fn files_of(dir: &Path, id: Uuid) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(std::result::Result::ok)
        .filter(|found| found.file_type().is_file())
        .filter(|found| {
            let name = found.file_name().to_string_lossy();
            name.starts_with(&id.simple().to_string())
        })
        .map(|found| (found.path().to_path_buf(), fs::read(found.path()).unwrap()))
        .collect()
}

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
    Newer::Protocol.write(&chain, &sidecar);

    let mut ws = reopen(&lib);
    assert!(ws.asset(&id).is_some(), "shown");
    assert_eq!(ws.newer_assets(), &BTreeSet::from([id]));
    assert!(ws.check(true).findings.is_empty(), "not damage");
    refuses_every_edit(&mut ws, id, [&chain, &sidecar]);
}

/// A sidecar or a record this build cannot decode: the asset is named, and is not damage.
#[test]
fn an_unreadable_asset_of_a_newer_version_is_named_and_not_damage() {
    for in_sidecar in [true, false] {
        let lib = TempDir::new().unwrap();
        let (id, chain, sidecar) = library(&lib);
        let wrote = if in_sidecar {
            Newer::Sidecar
        } else {
            Newer::Record
        };
        wrote.write(&chain, &sidecar);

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

/// An older backup, or a peer's older copy, of an asset a newer version has since written: it is
/// refused and named, and the newer files stay, also where this build does not even list the asset.
#[test]
fn an_older_backup_or_peer_copy_never_replaces_what_a_newer_version_wrote() {
    for wrote in [Newer::Sidecar, Newer::Record, Newer::Protocol] {
        let (lib, out) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let (id, chain, sidecar) = library(&lib);
        let archive = out.path().join("older.tar");
        reopen(&lib)
            .export_backup_with_params(&archive, b"pw", FAST_PARAMS)
            .unwrap();
        wrote.write(&chain, &sidecar);
        let mut ws = reopen(&lib);
        let before = files_of(lib.path(), id);

        let import = ws.import_backup(&archive, b"pw").unwrap();
        assert_eq!(import.added, 0, "{wrote:?}");
        if ws.asset(&id).is_none() {
            assert_eq!(import.refused.len(), 1, "{wrote:?}");
            assert_eq!(import.refused[0].asset_id, id);
        }

        let bytes = std::io::Cursor::new(fs::read(&archive).unwrap());
        let mut artifact =
            BackupArtifact::open_from(bytes, b"pw", &ws.exporter_verifying_key()).unwrap();
        let older = artifact
            .restore(RestoreMode::Commit, &std::collections::BTreeMap::new())
            .unwrap()
            .applied;
        let refused = ws
            .apply_peer_restored(&older[0], &mut artifact, &ws.directory.clone())
            .unwrap_err();
        assert!(
            matches!(refused, LifecycleError::NewerVersion(asset) if asset == id),
            "{wrote:?}: {refused}"
        );

        assert_eq!(files_of(lib.path(), id), before, "{wrote:?}");
        drop(ws);
        assert_eq!(reopen(&lib).newer_assets(), &BTreeSet::from([id]));
    }
}

/// A sidecar of a newer schema whose chain never landed is a newer version's too.
#[test]
fn a_newer_sidecar_with_no_chain_is_not_replaced_by_a_restore() {
    let (lib, out) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (id, chain, sidecar) = library(&lib);
    let archive = out.path().join("older.tar");
    reopen(&lib)
        .export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    Newer::Sidecar.write(&chain, &sidecar);
    fs::remove_file(&chain).unwrap();

    let mut ws = reopen(&lib);
    let before = files_of(lib.path(), id);
    let import = ws.import_backup(&archive, b"pw").unwrap();
    assert_eq!((import.added, import.refused.len()), (0, 1));
    assert_eq!(files_of(lib.path(), id), before);
}

/// The window of a delete this device can read has closed, and a newer version wrote the asset
/// since, here or in the feed. That version's record may undo the delete, so neither the sweep nor
/// the user's own purge removes anything until the app can read it.
#[test]
fn an_expired_delete_of_an_asset_a_newer_version_wrote_purges_nothing() {
    for in_feed in [false, true] {
        let lib = TempDir::new().unwrap();
        let (id, chain, sidecar) = library(&lib);
        let mut ws = reopen(&lib);
        ws.soft_delete(&id, 0).unwrap();
        let until = ws.trash_entry(&id).unwrap().retention_until.unwrap();
        let later = until + jiff::SignedDuration::from_hours(1);
        assert_eq!(ws.expired_trash(later).len(), 1);
        drop(ws);
        if !in_feed {
            Newer::Protocol.write(&chain, &sidecar);
        }
        let mut ws = reopen(&lib);
        if in_feed {
            ws.hold_newer([id]);
        }
        let before = files_of(lib.path(), id);

        assert_eq!(ws.trash().len(), 1, "still listed in the trash");
        assert!(ws.expired_trash(later).is_empty(), "not the sweep's");
        for now in [until - jiff::SignedDuration::from_hours(1), later] {
            let refused = ws.purge_at(&id, now).unwrap_err();
            assert!(
                matches!(refused, LifecycleError::NewerVersion(asset) if asset == id),
                "{refused}"
            );
        }
        assert_eq!(files_of(lib.path(), id), before);
    }
}

/// A purge that was cut off is not finished over what a newer version wrote since.
#[test]
fn a_purge_begun_is_not_finished_on_an_asset_a_newer_version_wrote() {
    let lib = TempDir::new().unwrap();
    let (id, chain, sidecar) = library(&lib);
    let mut ws = reopen(&lib);
    ws.soft_delete(&id, 30).unwrap();
    with_write_fault(WriteFault::PurgeSidecar, 0, || ws.purge(&id)).unwrap_err();
    drop(ws);
    Newer::Sidecar.write(&chain, &sidecar);
    let before = files_of(lib.path(), id);

    let ws = reopen(&lib);
    assert_eq!(files_of(lib.path(), id), before);
    assert!(ws.tombstones().is_empty());
    assert_eq!(ws.newer_assets(), &BTreeSet::from([id]));
}

/// A verified feed record is not adopted over files a newer version wrote, and is adopted where
/// only the feed held the newer state.
#[test]
fn a_feed_record_is_not_adopted_over_what_a_newer_version_wrote() {
    for wrote in [Some(Newer::Protocol), Some(Newer::Sidecar), None] {
        let (mut pair, create) = adopted_pair();
        let held = pair.b.asset(&pair.asset).unwrap();
        let (chain, sidecar) = (pair.b.provenance_path(held), pair.b.sidecar_path(held));
        let head = held.chain.head();
        let root = pair.b.root().to_path_buf();
        pair.a.tag_add(&pair.asset, "later").unwrap();
        let edit = head_wire(&pair.a, pair.asset);
        if let Some(wrote) = wrote {
            wrote.write(&chain, &sidecar);
            pair.b.keep_newer(pair.asset);
        } else {
            pair.b.hold_newer([pair.asset]);
        }
        if matches!(wrote, Some(Newer::Sidecar)) {
            // As `open` leaves an asset it cannot read.
            pair.b.assets.remove(&pair.asset);
        }
        let before = files_of(&root, pair.asset);

        let (outcome, adoption) = pair
            .b
            .adopt_remote_head(entry(pair.album, &edit, head).head())
            .unwrap();
        assert!(outcome.facts().is_some(), "{outcome:?}");
        let Some(wrote) = wrote else {
            assert_eq!(adoption, Some(Adoption::Advanced));
            continue;
        };
        assert_eq!(adoption, Some(Adoption::Diverged), "{wrote:?}");
        let plaintext = pair.staging.path().join("original");
        fs::write(&plaintext, &pair.original).unwrap();
        let (_, adoption) = pair
            .b
            .adopt_remote_history(
                entry(pair.album, &edit, head).head(),
                std::slice::from_ref(&create.manifest_cbor),
                &plaintext,
            )
            .unwrap();
        assert_eq!(adoption, Some(Adoption::Diverged), "{wrote:?}");
        assert_eq!(files_of(&root, pair.asset), before, "{wrote:?}");
    }
}

/// The lowest writers refuse by themselves, so a caller that forgets to ask replaces nothing, and
/// a repair leaves the files alone.
#[test]
fn no_writer_of_an_assets_files_replaces_what_a_newer_version_wrote() {
    let lib = TempDir::new().unwrap();
    let (id, chain, sidecar) = library(&lib);
    Newer::Protocol.write(&chain, &sidecar);
    let mut ws = reopen(&lib);
    let before = files_of(lib.path(), id);
    let asset = ws.asset(&id).unwrap().clone();

    let refused = [
        ws.commit_signed_artifacts(&[&asset]),
        ws.stage_original(asset.capture_utc, id, "jpg").map(drop),
        ws.write_create_metadata_blob(&asset, b"older"),
    ];
    for write in refused {
        assert!(matches!(write, Err(LifecycleError::NewerVersion(asset)) if asset == id));
    }
    let finding = Finding {
        asset_id: id,
        path: sidecar,
        damage: Damage::SidecarRefused,
        server_copy: false,
        file_name: None,
        found_at: None,
        records: Vec::new(),
        longer_history: None,
        shares_folder: false,
    };
    assert!(!ws.repair(&finding).unwrap());
    assert_eq!(files_of(lib.path(), id), before);
}

/// A photo this build cannot read has a create it cannot count. Its album stays at its epoch until
/// the feed gives the create or says that the server purged it, and no other album waits for it.
#[test]
fn an_epoch_stays_open_over_a_create_only_a_newer_version_reads() {
    for wrote in [Newer::Sidecar, Newer::Record] {
        for purged in [false, true] {
            let lib = TempDir::new().unwrap();
            let (id, chain, sidecar) = library(&lib);
            let mut ws = reopen(&lib);
            let other = ws.create_album("Home").unwrap();
            let asset = ws.asset(&id).unwrap();
            let album = asset.album_id;
            let create = cbor::to_canonical_vec(&asset.chain.records()[0]).unwrap();
            drop(ws);
            wrote.write(&chain, &sidecar);

            let mut ws = reopen(&lib);
            let mut feed = FeedRecords::default();
            let refused = ws.rotate_epoch(album, &feed);
            assert!(
                matches!(
                    refused,
                    Err(LifecycleError::CreatesUnread { creates: 1, .. })
                ),
                "{wrote:?}: {refused:?}"
            );
            assert_eq!(ws.rotate_epoch(other, &feed).unwrap(), 2);
            if purged {
                feed.purged(&id);
            } else {
                ws.note_feed_chain(&mut feed, album, id, std::slice::from_ref(&create))
                    .unwrap();
            }
            assert_eq!(ws.rotate_epoch(album, &feed).unwrap(), 2, "{wrote:?}");
        }
    }
}
