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
        // A restore files a photo by its latest date, and the index can be older than the files, so a
        // month that has all of its files is as good as any.
        ws.tag_add(&one, "sea").unwrap();
        assert_eq!(ws.dir_of(ws.asset(&one).unwrap()), moved, "{lost}");
        drop(ws);
        // Any other folder is not.
        let holiday = lib.path().join("media/2020/holiday");
        fs::create_dir_all(holiday.parent().unwrap()).unwrap();
        fs::rename(&moved, &holiday).unwrap();
        let mut ws = reopen(&lib);
        assert!(ws.tag_add(&one, "dusk").is_err(), "{lost}");
    }
}

/// An entry in another album is filed with the photo it was made from, whose date may have been
/// corrected since its import. It is sound there and can be edited, with the index or without it.
#[test]
fn an_entry_made_from_a_corrected_photo_is_in_its_place() {
    for by_move in [false, true] {
        for is_indexed in [true, false] {
            let lib = TempDir::new().unwrap();
            let (mut ws, [one, two], month) = library(&lib);
            let corrected = ResolvedCapture::outside("2011-07-03T10:00:00Z".parse().unwrap());
            ws.correct_imported_capture_timestamp(&one, corrected)
                .unwrap();
            let album = ws.create_album("Other").unwrap();
            let entry = if by_move {
                ws.move_to_album(&one, album).unwrap().asset_id
            } else {
                ws.add_to_album(&one, album).unwrap().asset_id
            };
            let forget = |ws: &Workspace| {
                for id in [one, two, entry] {
                    ws.db().remove_representations(&id.to_string()).unwrap();
                }
            };
            for edit in ["coast", "sea"] {
                if !is_indexed {
                    forget(&ws);
                }
                drop(ws);
                ws = reopen(&lib);
                assert_eq!(ws.check(true).findings, []);
                ws.tag_add(&entry, edit).unwrap();
                assert_eq!(ws.dir_of(ws.asset(&entry).unwrap()), month);
            }
            if !is_indexed {
                forget(&ws);
            }
            drop(ws);

            // Moved with its folder out of the months, it goes back with it.
            let moved = lib.path().join("media/2020/holiday");
            fs::create_dir_all(moved.parent().unwrap()).unwrap();
            fs::rename(&month, &moved).unwrap();
            let mut ws = reopen(&lib);
            assert_refused(&mut ws, &two, &[&moved, &month]);
            let refused = ws.tag_add(&entry, "dusk").unwrap_err();
            assert!(matches!(refused, LifecycleError::FilesElsewhere { .. }));
            let report = ws.check(true);
            assert_eq!(report.findings.len(), 3);
            for finding in report.findings {
                assert_eq!(finding.path, month, "{finding:?}");
                assert!(!finding.shares_folder, "{finding:?}");
            }
        }
    }
}

/// Delete the index of a library that is closed.
fn lose_index(lib: &TempDir) {
    for entry in fs::read_dir(lib.path().join("index")).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            fs::remove_file(path).unwrap();
        }
    }
}

/// An index that was lost has the original of an entry again, by the folder of the photo it was made
/// from, so its loss is reported although the server has it. An entry made from that entry is no other.
/// In a renamed month nothing tells the folder of the photo, and so none of theirs.
#[test]
fn a_lost_index_learns_the_folder_of_an_entry_from_its_photo() {
    let lib = TempDir::new().unwrap();
    let (mut ws, [one, _], month) = library(&lib);
    let corrected = ResolvedCapture::outside("2011-07-03T10:00:00Z".parse().unwrap());
    ws.correct_imported_capture_timestamp(&one, corrected)
        .unwrap();
    let [other, third] = ["Other", "Third"].map(|name| ws.create_album(name).unwrap());
    let entry = ws.add_to_album(&one, other).unwrap().asset_id;
    let again = ws.add_to_album(&entry, third).unwrap().asset_id;
    crate::lifecycle::reseal::tests::record_receipt(&ws, entry);
    drop(ws);

    let renamed = lib.path().join("media/1999/1999-12");
    fs::create_dir_all(renamed.parent().unwrap()).unwrap();
    fs::rename(&month, &renamed).unwrap();
    lose_index(&lib);
    for _ in 0..2 {
        let ws = reopen(&lib);
        for id in [entry, again] {
            assert_eq!(ws.filed_in(&id), None);
        }
    }

    fs::rename(&renamed, &month).unwrap();
    let ws = reopen(&lib);
    for id in [one, entry, again] {
        assert_eq!(ws.filed_in(&id), Some(month.clone()));
    }
    assert_eq!(ws.check(true).findings, []);
    fs::remove_file(ws.original_path(&entry).unwrap()).unwrap();
    drop(ws);
    let found = reopen(&lib).check(false).findings;
    assert_eq!(found.len(), 1);
    assert_eq!(
        (found[0].asset_id, found[0].damage),
        (entry, Damage::OriginalMissing)
    );
}

/// Once its photo is purged, nothing but the index names the folder of an entry with a corrected date.
/// Without the index it can be edited where it is, and a loss of its original that the server has is
/// not told.
#[test]
fn a_lost_index_forgets_the_folder_of_an_entry_whose_photo_was_purged() {
    let lib = TempDir::new().unwrap();
    let (mut ws, [one, _], month) = library(&lib);
    let corrected = ResolvedCapture::outside("2011-07-03T10:00:00Z".parse().unwrap());
    ws.correct_imported_capture_timestamp(&one, corrected)
        .unwrap();
    let album = ws.create_album("Other").unwrap();
    let entry = ws.add_to_album(&one, album).unwrap().asset_id;
    crate::lifecycle::reseal::tests::record_receipt(&ws, entry);
    ws.soft_delete(&one, 30).unwrap();
    ws.purge(&one).unwrap();
    assert_eq!(ws.filed_in(&entry), Some(month.clone()));
    drop(ws);
    lose_index(&lib);

    let mut ws = reopen(&lib);
    assert_eq!(ws.filed_in(&entry), None);
    assert_eq!(ws.dir_of(ws.asset(&entry).unwrap()), month);
    ws.tag_add(&entry, "coast").unwrap();
    assert_eq!(ws.check(true).findings, []);
    fs::remove_file(ws.original_path(&entry).unwrap()).unwrap();
    assert_eq!(ws.check(true).findings, []);
}

/// An entry made while the month of its photo has another name does not record that folder for its own,
/// and has a row once the month is back.
#[test]
fn an_entry_made_in_a_renamed_month_records_no_folder() {
    let lib = TempDir::new().unwrap();
    let (mut ws, [one, _], month) = library(&lib);
    let corrected = ResolvedCapture::outside("2011-07-03T10:00:00Z".parse().unwrap());
    ws.correct_imported_capture_timestamp(&one, corrected)
        .unwrap();
    let album = ws.create_album("Other").unwrap();
    drop(ws);
    let renamed = lib.path().join("media/1999/1999-12");
    fs::create_dir_all(renamed.parent().unwrap()).unwrap();
    fs::rename(&month, &renamed).unwrap();

    let mut ws = reopen(&lib);
    let entry = ws.add_to_album(&one, album).unwrap().asset_id;
    assert_eq!(ws.dir_of(ws.asset(&entry).unwrap()), renamed);
    assert_eq!(ws.filed_in(&entry), None);
    drop(ws);
    let ws = reopen(&lib);
    assert_eq!(ws.filed_in(&entry), None);
    assert_eq!(ws.db().query_timeline(0, 9).unwrap().len(), 3);
    drop(ws);

    fs::rename(&renamed, &month).unwrap();
    let ws = reopen(&lib);
    assert_eq!(ws.filed_in(&entry), Some(month));
    assert_eq!(ws.check(true).findings, []);
}

/// A photo restored after its date was corrected is filed by the later date, and one more correction
/// leaves it there, also when the index is lost.
#[test]
fn a_restored_photo_stays_where_the_restore_filed_it() {
    let (lib, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, [one, _], _) = library(&lib);
    let date = |text: &str| ResolvedCapture::outside(text.parse().unwrap());
    ws.correct_imported_capture_timestamp(&one, date("2011-07-03T10:00:00Z"))
        .unwrap();
    let artifact = other.path().join("backup");
    ws.export_backup_with_params(&artifact, b"passphrase", FAST_PARAMS)
        .unwrap();
    ws.db().remove_representations(&one.to_string()).unwrap();
    drop(ws);
    fs::remove_dir_all(lib.path().join("media")).unwrap();
    let mut ws = reopen(&lib);
    ws.import_backup(&artifact, b"passphrase").unwrap();
    let month = lib.path().join("media/2011/2011-07");
    assert_eq!(ws.dir_of(ws.asset(&one).unwrap()), month);
    ws.correct_imported_capture_timestamp(&one, date("2013-02-03T10:00:00Z"))
        .unwrap();
    ws.db().remove_representations(&one.to_string()).unwrap();
    drop(ws);
    let mut ws = reopen(&lib);
    ws.tag_add(&one, "coast").unwrap();
    assert_eq!(ws.dir_of(ws.asset(&one).unwrap()), month);
    assert_eq!(ws.check(true).findings, []);
}

/// Take the records of `id` out of `from` to `to`, and leave its original.
fn move_records(from: &Path, to: &Path, id: &Uuid, original: &Path) {
    copy_set(from, to, id);
    fs::remove_file(to.join(original.file_name().unwrap())).unwrap();
    for entry in fs::read_dir(from).unwrap().map(std::result::Result::unwrap) {
        let name = entry.file_name().into_string().unwrap();
        if name.starts_with(&id.simple().to_string()) && entry.path() != original {
            fs::remove_file(entry.path()).unwrap();
        }
    }
}

/// Without the index, records that were moved to another month and left their original behind are not
/// taken for a whole set, so that a purge does not leave the original and call it deleted. The original
/// of an entry in another album is looked for with the photo the entry was made from, and everywhere
/// when that photo is gone or was moved.
#[test]
fn records_apart_from_their_original_are_not_in_their_place() {
    for what in [
        "a photo",
        "an entry",
        "an entry without its photo",
        "an entry whose photo moved",
    ] {
        for is_begun in [false, true] {
            let lib = TempDir::new().unwrap();
            let (mut ws, [one, _], month) = library(&lib);
            let mut id = one;
            if what == "a photo" {
                ws.tag_add(&id, "coast").unwrap();
            } else {
                let corrected = ResolvedCapture::outside("2011-07-03T10:00:00Z".parse().unwrap());
                ws.correct_imported_capture_timestamp(&one, corrected)
                    .unwrap();
                let album = ws.create_album("Other").unwrap();
                id = ws.add_to_album(&one, album).unwrap().asset_id;
            }
            if what == "an entry without its photo" {
                ws.soft_delete(&one, 30).unwrap();
                ws.purge(&one).unwrap();
            }
            ws.soft_delete(&id, 30).unwrap();
            let original = ws.original_path(&id).unwrap();
            let bytes = fs::read(&original).unwrap();
            if is_begun {
                with_write_fault(WriteFault::PurgeSidecar, 0, || ws.purge(&id)).unwrap_err();
                fs::write(&original, &bytes).unwrap();
            }
            for id in [one, id] {
                ws.db().remove_representations(&id.to_string()).unwrap();
            }
            let photo = ws.original_path(&one);
            drop(ws);
            let moved = lib.path().join("media/1999/1999-12");
            move_records(&month, &moved, &id, &original);
            if what == "an entry whose photo moved" {
                move_records(
                    &month,
                    &lib.path().join("media/1998/1998-01"),
                    &one,
                    &photo.unwrap(),
                );
            }
            let mut ws = reopen(&lib);
            assert!(ws.purge_record(&id).is_none(), "{what}");
            let refused = ws.purge(&id).unwrap_err();
            assert!(
                matches!(&refused, LifecycleError::FilesElsewhere { belongs, .. } if *belongs == month),
                "{what}: {refused}"
            );
            assert_eq!(fs::read(&original).unwrap(), bytes, "{what}");
        }
    }
}

/// An entry whose original is not on this device is in its place all the same.
#[test]
fn an_entry_without_an_original_here_can_be_edited() {
    let lib = TempDir::new().unwrap();
    let (mut ws, [one, _], month) = library(&lib);
    let corrected = ResolvedCapture::outside("2011-07-03T10:00:00Z".parse().unwrap());
    ws.correct_imported_capture_timestamp(&one, corrected)
        .unwrap();
    let album = ws.create_album("Other").unwrap();
    let entry = ws.add_to_album(&one, album).unwrap().asset_id;
    fs::remove_file(ws.original_path(&entry).unwrap()).unwrap();
    ws.db().remove_representations(&entry.to_string()).unwrap();
    drop(ws);
    let mut ws = reopen(&lib);
    ws.tag_add(&entry, "coast").unwrap();
    assert_eq!(ws.dir_of(ws.asset(&entry).unwrap()), month);
}

/// The index can name a folder that no longer has the original. The month that has all of the files is
/// the photo's own then, and that of the index when the original is there still.
#[test]
fn files_that_are_whole_go_before_a_stale_index() {
    for is_second_original in [false, true] {
        let lib = TempDir::new().unwrap();
        let (mut ws, [one, _], month) = library(&lib);
        let corrected = ResolvedCapture::outside("2011-07-03T10:00:00Z".parse().unwrap());
        ws.correct_imported_capture_timestamp(&one, corrected)
            .unwrap();
        let original = ws.original_path(&one).unwrap();
        drop(ws);
        let moved = lib.path().join("media/1999/1999-12");
        copy_set(&month, &moved, &one);
        for path in media(&lib).into_keys() {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let stays = is_second_original && path == original;
            if path.starts_with(&month) && name.starts_with(&one.simple().to_string()) && !stays {
                fs::remove_file(path).unwrap();
            }
        }
        let mut ws = reopen(&lib);
        if is_second_original {
            assert_refused(&mut ws, &one, &[&moved, &month]);
        } else {
            ws.tag_add(&one, "coast").unwrap();
            assert_eq!(ws.dir_of(ws.asset(&one).unwrap()), moved);
        }
    }
}

/// A label, a star or a flag corrects no date. A month of a culled library that was renamed to another
/// month is refused photo by photo, and the one advice is to move the folder back, after which all is
/// well. A corrected photo and an entry made from it among them do not spoil that advice, with the
/// index or without it.
#[test]
fn a_renamed_month_of_flagged_photos_goes_back_whole() {
    use crate::lifecycle::CullFlag;

    for has_corrected in [false, true] {
        for is_indexed in [true, false] {
            let lib = TempDir::new().unwrap();
            let src = TempDir::new().unwrap();
            let mut ws = fast_workspace(lib.path());
            let album = ws.create_album("Trip").unwrap();
            let ids: Vec<Uuid> = (0..4)
                .map(|n| {
                    let file = src.path().join(format!("photo-{n}.jpg"));
                    fs::write(&file, bytes(n)).unwrap();
                    ws.import_asset(album, &file).unwrap()
                })
                .collect();
            ws.write_cull(
                &ids.iter().map(|id| (*id, CullFlag::Pick)).collect(),
                |_| {},
            )
            .unwrap();
            ws.set_rating(&ids[1], 4).unwrap();
            ws.tag_add(&ids[2], "coast").unwrap();
            let mut all = ids.clone();
            let mut flagged = ids.clone();
            if has_corrected {
                let date = ResolvedCapture::outside("2011-07-03T10:00:00Z".parse().unwrap());
                ws.correct_imported_capture_timestamp(&ids[3], date)
                    .unwrap();
                let other = ws.create_album("Other").unwrap();
                all.push(ws.add_to_album(&ids[3], other).unwrap().asset_id);
                flagged.pop();
            }
            if !is_indexed {
                for id in &all {
                    ws.db().remove_representations(&id.to_string()).unwrap();
                }
            }
            let month = ws.dir_of(ws.asset(&ids[0]).unwrap());
            drop(ws);
            let renamed = lib.path().join("media/1999/1999-12");
            fs::create_dir_all(renamed.parent().unwrap()).unwrap();
            fs::rename(&month, &renamed).unwrap();

            let before = media(&lib);
            let mut ws = reopen(&lib);
            for id in &flagged {
                assert_refused(&mut ws, id, &[&renamed, &month]);
            }
            assert_eq!(media(&lib), before);
            let findings = ws.check(true).findings;
            let mut named: Vec<Uuid> = findings.iter().map(|f| f.asset_id).collect();
            named.sort_unstable();
            flagged.sort_unstable();
            assert_eq!(named, flagged);
            for finding in &findings {
                assert_eq!(finding.damage, Damage::Misplaced);
                assert_eq!(finding.path, month);
                assert_eq!(finding.found_at.as_ref(), Some(&renamed));
                assert!(!finding.shares_folder, "{has_corrected} {is_indexed}");
            }
            drop(ws);

            fs::rename(&renamed, &month).unwrap();
            let mut ws = reopen(&lib);
            assert_eq!(ws.check(true).findings, []);
            for id in &all {
                ws.tag_add(id, "back").unwrap();
                assert_eq!(ws.dir_of(ws.asset(id).unwrap()), month);
            }
            assert_eq!(ws.check(true).findings, []);
        }
    }
}

/// A month that holds photos in their place is never the folder to move: the check says so of each
/// photo that does not belong there.
#[test]
fn a_folder_that_others_belong_in_is_said_to_be_shared() {
    let lib = TempDir::new().unwrap();
    let (mut ws, [one, _], month) = library(&lib);
    let src = TempDir::new().unwrap();
    let old = src.path().join("old.jpg");
    fs::write(&old, bytes(7)).unwrap();
    let album = ws.asset(&one).unwrap().album_id;
    let third = ws.import_asset(album, &old).unwrap();
    drop(ws);
    let wrong = lib.path().join("media/1999/1999-12");
    copy_set(&month, &wrong, &third);
    for path in media(&lib).into_keys() {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.starts_with(&month) && name.starts_with(&third.simple().to_string()) {
            fs::remove_file(path).unwrap();
        }
    }
    let shared = |ws: &Workspace| {
        let found = ws.check(false).findings;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            (found[0].asset_id, found[0].damage),
            (third, Damage::Misplaced)
        );
        found[0].shares_folder
    };
    assert!(!shared(&reopen(&lib)));
    // A photo of that month.
    let mut ws = reopen(&lib);
    let neighbour = src.path().join("neighbour.jpg");
    fs::write(&neighbour, bytes(8)).unwrap();
    let neighbour = ws.import_asset(album, &neighbour).unwrap();
    let date = ResolvedCapture::outside("1999-12-05T10:00:00Z".parse().unwrap());
    ws.correct_imported_capture_timestamp(&neighbour, date)
        .unwrap();
    drop(ws);
    copy_set(&month, &wrong, &neighbour);
    for path in media(&lib).into_keys() {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.starts_with(&month) && name.starts_with(&neighbour.simple().to_string()) {
            fs::remove_file(path).unwrap();
        }
    }
    assert!(shared(&reopen(&lib)));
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

/// The index is lost while a month has the name of another. However often the library is opened, the
/// photos in it are refused and reported, because no open writes down the folder they were found in.
/// Once the folder is back, the index has every original again.
#[test]
fn a_lost_index_does_not_learn_the_folder_of_a_renamed_month() {
    let lib = TempDir::new().unwrap();
    let (mut ws, [one, two], month) = library(&lib);
    ws.write_cull(
        &BTreeMap::from([(two, crate::lifecycle::CullFlag::Pick)]),
        |_| {},
    )
    .unwrap();
    let album = ws.asset(&one).unwrap().album_id;
    let src = TempDir::new().unwrap();
    let third = src.path().join("third.jpg");
    fs::write(&third, bytes(3)).unwrap();
    let corrected = ws.import_asset(album, &third).unwrap();
    let date = ResolvedCapture::outside("2011-07-03T10:00:00Z".parse().unwrap());
    ws.correct_imported_capture_timestamp(&corrected, date)
        .unwrap();
    drop(ws);
    let renamed = lib.path().join("media/1999/1999-12");
    fs::create_dir_all(renamed.parent().unwrap()).unwrap();
    fs::rename(&month, &renamed).unwrap();
    lose_index(&lib);

    let recorded = |ws: &Workspace| {
        let mut ids: Vec<String> = ws
            .db()
            .assets_with_original()
            .unwrap()
            .into_iter()
            .collect();
        ids.sort_unstable();
        ids
    };
    let mut reports = Vec::new();
    for _ in 0..3 {
        let mut ws = reopen(&lib);
        assert_refused(&mut ws, &one, &[&renamed, &month]);
        assert_refused(&mut ws, &two, &[&renamed, &month]);
        assert_eq!(
            ws.db().query_timeline(0, 9).unwrap().len(),
            3,
            "all are shown"
        );
        assert_eq!(recorded(&ws), Vec::<String>::new());
        reports.push(ws.check(true).findings);
    }
    assert_eq!(reports[0].len(), 2);
    assert!(
        reports[0]
            .iter()
            .all(|found| found.path == month && !found.shares_folder)
    );
    assert_eq!(reports[0], reports[1]);
    assert_eq!(reports[1], reports[2]);

    fs::rename(&renamed, &month).unwrap();
    let mut ws = reopen(&lib);
    assert_eq!(ws.check(true).findings, []);
    let mut all = [one, two, corrected].map(|id| id.to_string());
    all.sort_unstable();
    assert_eq!(recorded(&ws), all);
    for id in [one, two, corrected] {
        assert_eq!(ws.filed_in(&id), Some(month.clone()));
        ws.tag_add(&id, "back").unwrap();
    }
}

/// A photo that a restore filed by a corrected date, and whose date was then corrected back, looks like
/// one that was moved when the index is lost. It is refused, and is well in the folder that is named.
#[test]
fn a_date_that_was_corrected_back_names_the_month_of_the_import() {
    let (lib, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, [one, _], month) = library(&lib);
    let imported = ws.asset(&one).unwrap().sidecar.capture_timestamp.clone();
    let date = |text: &str| ResolvedCapture::outside(text.parse().unwrap());
    ws.correct_imported_capture_timestamp(&one, date("2011-07-03T10:00:00Z"))
        .unwrap();
    let artifact = other.path().join("backup");
    ws.export_backup_with_params(&artifact, b"passphrase", FAST_PARAMS)
        .unwrap();
    ws.db().remove_representations(&one.to_string()).unwrap();
    drop(ws);
    fs::remove_dir_all(lib.path().join("media")).unwrap();
    let mut ws = reopen(&lib);
    ws.import_backup(&artifact, b"passphrase").unwrap();
    let restored = ws.dir_of(ws.asset(&one).unwrap());
    assert_ne!(restored, month);
    ws.correct_imported_capture_timestamp(&one, date(&imported))
        .unwrap();
    drop(ws);
    // The index says that the restore filed it there.
    let mut ws = reopen(&lib);
    ws.tag_add(&one, "coast").unwrap();
    let original = ws.original_path(&one).unwrap();
    ws.db().remove_representations(&one.to_string()).unwrap();
    drop(ws);
    let mut ws = reopen(&lib);
    assert_refused(&mut ws, &one, &[&restored, &month]);
    drop(ws);
    fs::create_dir_all(&month).unwrap();
    for entry in fs::read_dir(&restored)
        .unwrap()
        .map(std::result::Result::unwrap)
    {
        let to = month.join(entry.file_name());
        if entry.path().is_dir() {
            fs::create_dir_all(&to).unwrap();
            for inner in fs::read_dir(entry.path())
                .unwrap()
                .map(std::result::Result::unwrap)
            {
                fs::rename(inner.path(), to.join(inner.file_name())).unwrap();
            }
        } else {
            fs::rename(entry.path(), to).unwrap();
        }
    }
    assert!(!original.exists());
    let mut ws = reopen(&lib);
    ws.tag_add(&one, "sea").unwrap();
    assert_eq!(ws.dir_of(ws.asset(&one).unwrap()), month);
}
