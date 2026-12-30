use std::fs;

use tempfile::TempDir;
use walkdir::WalkDir;

use super::*;
use crate::exif::ResolvedCapture;
use crate::lifecycle::import::{WriteFault, with_write_fault};
use crate::lifecycle::{Damage, FAST_PARAMS, IntegrityReport, fast_workspace};

fn bytes(n: usize) -> Vec<u8> {
    [b"\xFF\xD8\xFF".as_slice(), format!("photo {n}").as_bytes()].concat()
}

/// A library of two photos of one month, closed, with that month's folder.
fn library(lib: &TempDir) -> (Workspace, [Uuid; 2], PathBuf) {
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let ids = [0, 1].map(|n| {
        let file = src.path().join(format!("photo-{n}.jpg"));
        fs::write(&file, bytes(n)).unwrap();
        ws.import_asset(album, &file).unwrap()
    });
    let month = ws.dir_of(ws.asset(&ids[0]).unwrap());
    (ws, ids, month)
}

fn reopen(lib: &TempDir) -> Workspace {
    Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap()
}

/// Every file below `media/` with its bytes.
fn media(lib: &TempDir) -> BTreeMap<PathBuf, Vec<u8>> {
    WalkDir::new(lib.path().join("media"))
        .into_iter()
        .map(std::result::Result::unwrap)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| (entry.path().to_path_buf(), fs::read(entry.path()).unwrap()))
        .collect()
}

/// Copy the files of `id` in `from` to `to`.
fn copy_set(from: &Path, to: &Path, id: &Uuid) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().map(std::result::Result::unwrap) {
        let name = entry.file_name().into_string().unwrap();
        if name.starts_with(&id.simple().to_string()) {
            fs::copy(entry.path(), to.join(name)).unwrap();
        }
    }
}

/// Every way to change or delete `id` is refused with a message that names `folders`.
fn assert_refused(ws: &mut Workspace, id: &Uuid, folders: &[&Path]) {
    let ids = [*id];
    let refusals = [
        ws.tag_add(id, "coast"),
        ws.set_capture_timestamp(id, "2021-05-01T10:00:00Z".parse().unwrap()),
        ws.soft_delete(id, 30),
        ws.write_cull(
            &BTreeMap::from([(*id, crate::lifecycle::CullFlag::Pick)]),
            |_| {},
        ),
        ws.upload_bundle(id).map(drop),
        ws.reseal_create(id).map(drop),
    ];
    for refused in refusals {
        let said = refused.unwrap_err().to_string();
        for folder in folders {
            assert!(said.contains(&*folder.to_string_lossy()), "{said}");
        }
    }
    assert!(ws.split_editable(ids).0.is_empty());
    assert!(ws.purge_sizes(&ids).each[0].is_err());
}

/// A photo whose folder was moved, out of the months or to another month, is read and exported from
/// where it is. Nothing of it is changed until the folder is back, and then nothing was lost. A photo
/// in its place is not affected.
#[test]
fn a_photo_in_a_moved_folder_is_read_and_not_changed() {
    for to in ["2020/holiday", "1999/1999-12", "a/b/2020-12"] {
        let lib = TempDir::new().unwrap();
        let (mut ws, [one, two], month) = library(&lib);
        ws.soft_delete(&two, 30).unwrap();
        drop(ws);
        let moved = lib.path().join("media").join(to);
        fs::create_dir_all(moved.parent().unwrap()).unwrap();
        fs::rename(&month, &moved).unwrap();
        let src = TempDir::new().unwrap();
        let fresh = src.path().join("fresh.jpg");
        fs::write(&fresh, bytes(3)).unwrap();

        let before = media(&lib);
        let mut ws = reopen(&lib);
        assert_eq!(ws.read_plaintext(&one).unwrap(), bytes(0), "{to}");
        assert!(ws.original_path(&one).unwrap().starts_with(&moved));
        assert_refused(&mut ws, &one, &[&moved, &month]);
        let refused = ws.purge(&two).unwrap_err();
        assert!(matches!(refused, LifecycleError::FilesElsewhere { .. }));
        assert!(ws.is_trashed(&two));
        assert_eq!(media(&lib), before, "{to}");
        let artifact = src.path().join("backup");
        ws.export_backup_with_params(&artifact, b"passphrase", FAST_PARAMS)
            .unwrap();
        assert_eq!(media(&lib), before, "{to}");

        let album = ws.asset(&one).unwrap().album_id;
        let third = ws.import_asset(album, &fresh).unwrap();
        ws.tag_add(&third, "coast").unwrap();
        drop(ws);
        // The import made the month again: the folder goes back into it.
        copy_set(&moved, &month, &one);
        copy_set(&moved, &month, &two);
        fs::remove_dir_all(&moved).unwrap();
        let mut ws = reopen(&lib);
        ws.tag_add(&one, "coast").unwrap();
        ws.purge(&two).unwrap();
        drop(ws);
        let report = reopen(&lib).check(true);
        assert_eq!(report.findings, [], "{to}");
    }
}

/// A corrected capture date moves no file, so its photo stays where it was imported and can be edited
/// there, also when the index, or the metadata of its import, is all that says so. Moved, it belongs
/// where it was imported and not in the month of the new date.
#[test]
fn a_corrected_date_is_no_moved_folder() {
    for lost in ["nothing", "the row", "the import's metadata", "both"] {
        let lib = TempDir::new().unwrap();
        let (mut ws, [one, _], month) = library(&lib);
        let corrected = ResolvedCapture::outside("2011-07-03T10:00:00Z".parse().unwrap());
        ws.correct_imported_capture_timestamp(&one, corrected)
            .unwrap();
        let kept = ws.create_metadata_blob_path(&one).unwrap();
        assert!(kept.exists());
        if matches!(lost, "the row" | "both") {
            ws.db().remove_representations(&one.to_string()).unwrap();
        }
        if matches!(lost, "the import's metadata" | "both") {
            fs::remove_file(kept).unwrap();
        }
        drop(ws);
        let mut ws = reopen(&lib);
        ws.tag_add(&one, "coast").unwrap();
        assert_eq!(ws.dir_of(ws.asset(&one).unwrap()), month, "{lost}");
        assert_eq!(ws.check(true).findings, [], "{lost}");
        drop(ws);
        if lost == "both" {
            continue; // Nothing is left that names the month of the import.
        }
        let moved = lib.path().join("media/1999/1999-12");
        fs::create_dir_all(moved.parent().unwrap()).unwrap();
        fs::rename(&month, &moved).unwrap();
        let mut ws = reopen(&lib);
        assert_refused(&mut ws, &one, &[&moved, &month]);
    }
}

fn twice(report: &IntegrityReport) -> Vec<(Uuid, Damage, PathBuf, Option<PathBuf>)> {
    let found = report.findings.iter();
    found
        .map(|found| {
            let at = found.found_at.clone().unwrap();
            (
                found.asset_id,
                found.damage,
                at,
                found.longer_history.clone(),
            )
        })
        .collect()
}

/// Of two sets of a photo the one in the folder of its import is its own, whichever is read last and
/// whichever has the longer history. The check says which that is, and nothing may be written to
/// either.
#[test]
fn of_two_sets_the_one_in_the_folder_of_the_import_is_held() {
    for other in ["0000", "zzzz"] {
        for home_is_newer in [true, false] {
            let lib = TempDir::new().unwrap();
            let (mut ws, [one, two], month) = library(&lib);
            let other = lib.path().join("media").join(other);
            copy_set(&month, &other, &one);
            ws.tag_add(&one, "coast").unwrap();
            drop(ws);
            if !home_is_newer {
                let aside = lib.path().join("aside");
                copy_set(&month, &aside, &one);
                copy_set(&other, &month, &one);
                copy_set(&aside, &other, &one);
                fs::remove_dir_all(&aside).unwrap();
            }
            let before = media(&lib);
            let mut ws = reopen(&lib);
            assert_eq!(ws.dir_of(ws.asset(&one).unwrap()), month);
            assert_refused(&mut ws, &one, &[&month, &other]);
            let report = ws.check(true);
            let longer = if home_is_newer { &month } else { &other };
            assert_eq!(
                twice(&report),
                [(one, Damage::FilesTwice, other.clone(), Some(longer.clone()))]
            );
            assert_eq!(report.findings[0].path, month);
            for finding in &report.findings {
                assert!(!ws.repair(finding).unwrap());
            }
            assert_eq!(media(&lib), before);
            ws.tag_add(&two, "coast").unwrap();
            drop(ws);
            // With the older set out of the way the photo is as it was last.
            fs::remove_dir_all(&other).unwrap();
            let mut ws = reopen(&lib);
            assert_eq!(ws.check(true).findings, []);
            ws.tag_add(&one, "sea").unwrap();
        }
    }
}

/// Two sets of which neither is in its folder: both are named, and neither is said to belong there
/// alone.
#[test]
fn two_sets_that_are_both_elsewhere_are_not_sent_to_one_folder() {
    let lib = TempDir::new().unwrap();
    let (ws, [one, two], month) = library(&lib);
    drop(ws);
    let [a, b] = ["a", "b"].map(|name| lib.path().join("media").join(name));
    copy_set(&month, &a, &one);
    fs::rename(&month, &b).unwrap();
    let ws = reopen(&lib);
    let report = ws.check(true);
    assert_eq!(
        twice(&report),
        [
            (one, Damage::FilesTwice, a, None),
            (one, Damage::FilesTwice, b.clone(), None),
            (two, Damage::Misplaced, b, None)
        ]
    );
}

/// A purge that was cut goes on only in the folder the photo belongs in. Elsewhere it waits, because
/// the original may have been left somewhere else.
#[test]
fn a_purge_that_was_begun_waits_for_the_folder() {
    let lib = TempDir::new().unwrap();
    let (mut ws, [one, _], month) = library(&lib);
    ws.soft_delete(&one, 30).unwrap();
    let original = ws.original_path(&one).unwrap();
    with_write_fault(WriteFault::PurgeSidecar, 0, || ws.purge(&one)).unwrap_err();
    drop(ws);
    // Killed before anything was removed.
    fs::write(&original, bytes(0)).unwrap();
    let moved = lib.path().join("media/2020/holiday");
    fs::create_dir_all(moved.parent().unwrap()).unwrap();
    fs::rename(&month, &moved).unwrap();
    let before = media(&lib);
    let ws = reopen(&lib);
    assert!(ws.is_trashed(&one) && ws.purge_record(&one).is_none());
    assert_eq!(media(&lib), before);
    drop(ws);
    fs::create_dir_all(month.parent().unwrap()).unwrap();
    fs::rename(&moved, &month).unwrap();
    let ws = reopen(&lib);
    assert!(ws.purge_record(&one).is_some() && !original.exists());
}
