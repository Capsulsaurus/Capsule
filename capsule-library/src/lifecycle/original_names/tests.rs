use tempfile::TempDir;
use walkdir::WalkDir;

use super::counting::{fail_after, listings, listings_unkept};
use super::*;
use crate::exif::ResolvedCapture;
use crate::library::media_name::{Record, original_name};
use crate::lifecycle::import::{WriteFault, with_write_fault};
use crate::lifecycle::{FAST_PARAMS, Workspace, fast_workspace};

fn bytes(n: usize) -> Vec<u8> {
    [b"\xFF\xD8\xFF".as_slice(), format!("photo {n}").as_bytes()].concat()
}

/// A library of `count` photos in one month's folder, with that folder.
pub(in crate::lifecycle) fn library(root: &Path, count: usize) -> (Workspace, Vec<Uuid>, PathBuf) {
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(root);
    let album = ws.create_album("Trip").unwrap();
    let ids: Vec<Uuid> = (0..count)
        .map(|n| {
            let file = src.path().join(format!("photo-{n}.jpg"));
            fs::write(&file, bytes(n)).unwrap();
            ws.import_asset(album, &file).unwrap()
        })
        .collect();
    let month = ws.dir_of(ws.asset(&ids[0]).unwrap());
    (ws, ids, month)
}

pub(in crate::lifecycle) fn reopen(root: &Path) -> Workspace {
    Workspace::open(root, b"passphrase", FAST_PARAMS).unwrap()
}

/// All that an open of the library at `root` holds and a check of it finds, and every file below
/// `media/`, with the place of the library left out.
pub(in crate::lifecycle) fn told(ws: &Workspace, root: &Path) -> Vec<String> {
    let mut told: Vec<String> = ws
        .assets
        .values()
        .map(|asset| {
            format!(
                "{} {} {} {} {:?} {:?} {:?} {:?}",
                asset.asset_id,
                asset.album_id,
                asset.ext,
                asset.capture_utc,
                asset.chain.records(),
                asset.sidecar.to_canonical_vec(),
                asset.metadata_blob,
                asset
                    .stack
                    .as_ref()
                    .map(|stack| (&stack.stack_id, stack.hidden)),
            )
        })
        .collect();
    told.sort();
    told.push(format!("displaced {:?}", ws.displaced));
    told.push(format!("purged {:?}", ws.purged.keys()));
    told.push(format!("newer {:?} {:?}", ws.newer, ws.newer_unread));
    told.push(format!("unanchored {:?}", ws.unanchored));
    told.push(format!("check {:#?}", ws.check(true)));
    let mut files: Vec<String> = WalkDir::new(root.join("media"))
        .into_iter()
        .map(|entry| format!("{:?}", entry.unwrap().path()))
        .collect();
    files.sort();
    told.extend(files);
    let root = root.to_str().unwrap();
    told.into_iter()
        .map(|line| line.replace(root, "ROOT"))
        .collect()
}

pub(in crate::lifecycle) fn copy_tree(from: &Path, to: &Path) {
    for entry in WalkDir::new(from).into_iter().map(Result::unwrap) {
        let at = to.join(entry.path().strip_prefix(from).unwrap());
        if entry.file_type().is_dir() {
            fs::create_dir_all(at).unwrap();
        } else {
            fs::copy(entry.path(), at).unwrap();
        }
    }
}

/// Move or copy the files of `id` in `from` whose names `are` wanted to `to`.
fn carry(from: &Path, to: &Path, id: &Uuid, moves: bool, are: impl Fn(&str) -> bool) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().map(Result::unwrap) {
        let name = entry.file_name().into_string().unwrap();
        if name.starts_with(&id.simple().to_string()) && are(&name) {
            fs::copy(entry.path(), to.join(name)).unwrap();
            if moves {
                fs::remove_file(entry.path()).unwrap();
            }
        }
    }
}

/// A closed library with a photo for each thing that can be wrong with the files of one.
pub(in crate::lifecycle) fn damaged_library(root: &Path) {
    let (mut ws, ids, month) = library(root, 19);
    let other = ws.create_album("Other").unwrap();
    let corrected = || ResolvedCapture::outside("2011-07-03T10:00:00Z".parse().unwrap());
    for id in &ids[1..4] {
        ws.correct_imported_capture_timestamp(id, corrected())
            .unwrap();
    }
    ws.add_to_album(&ids[2], other).unwrap();
    let bare = ws.add_to_album(&ids[3], other).unwrap().asset_id;
    ws.soft_delete(&ids[4], 30).unwrap();
    ws.purge(&ids[4]).unwrap();
    let begun = [0, 18].map(|n| ids[n]);
    for id in &begun {
        ws.soft_delete(id, 30).unwrap();
        with_write_fault(WriteFault::PurgeSidecar, 0, || ws.purge(id)).unwrap_err();
    }
    drop(ws);

    let original = |n: usize| month.join(original_name(&ids[n], "jpg"));
    let beside =
        |n: usize, name: &str| month.join(name.replace("ID", &ids[n].simple().to_string()));
    let elsewhere = root.join("media/1999/1999-12");
    // Killed before anything was removed. The originals have an ending that one which is not here does
    // not get, so that a listing from before the purge shows.
    for id in &begun {
        fs::write(month.join(original_name(id, "jpeg")), "purged").unwrap();
    }
    fs::remove_file(month.join(original_name(&bare, "jpg"))).unwrap();
    fs::remove_file(original(7)).unwrap();
    fs::write(beside(8, "ID.xmp"), "<x/>").unwrap();
    fs::write(original(9), "damaged").unwrap();
    fs::write(beside(9, "ID.dng"), bytes(9)).unwrap();
    fs::remove_file(Record::Sidecar.path_in(&month, &ids[10])).unwrap();
    fs::remove_file(Record::Chain.path_in(&month, &ids[11])).unwrap();
    fs::write(Record::Chain.path_in(&month, &ids[12]), "torn").unwrap();
    fs::write(beside(13, "ID.JPG"), "another").unwrap();
    let upper = ids[13].simple().to_string().to_uppercase();
    fs::write(month.join(format!("{upper}.jpg")), "another").unwrap();
    for record in [Record::Sidecar, Record::Chain, Record::SealedMetadata] {
        fs::remove_file(record.path_in(&month, &ids[14])).unwrap();
    }
    carry(&month, &elsewhere, &ids[15], false, |_| true);
    carry(&month, &elsewhere, &ids[16], true, |name| {
        !name.contains("jpg")
    });
    fs::rename(original(17), beside(17, "ID.xmp")).unwrap();
}

/// An open that lists each folder once holds, reports and repairs what one does that lists it for each
/// photo, with the index and without it, also where the purge that it goes on with is cut again.
#[test]
fn a_damaged_library_opens_the_same_as_with_a_listing_for_each_photo() {
    let made = TempDir::new().unwrap();
    damaged_library(made.path());
    for (has_index, is_cut) in [(true, false), (true, true), (false, false)] {
        let (kept, fresh) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        for copy in [&kept, &fresh] {
            copy_tree(made.path(), copy.path());
            if !has_index {
                fs::remove_dir_all(copy.path().join("index")).unwrap();
                fs::create_dir(copy.path().join("index")).unwrap();
            }
        }
        // The second open finds what the first one left.
        for is_cut in [is_cut, false] {
            let look = |root: &Path| {
                let open = || reopen(root);
                let ws = if is_cut {
                    // The second of the two, by when the folder was listed for the photos before it.
                    with_write_fault(WriteFault::PurgeSidecar, 1, open)
                } else {
                    open()
                };
                told(&ws, root)
            };
            let (as_kept, few) = listings(|| look(kept.path()));
            let (as_fresh, many) = listings_unkept(|| look(fresh.path()));
            assert_eq!(as_kept, as_fresh, "index {has_index}, cut {is_cut}");
            assert!(few < many, "{few} and {many} listings");
        }
    }
}

/// However many photos a month has, an open lists its folder once, also where their dates were
/// corrected and the folder has to be told from their files. So does a check of originals that lost
/// their records.
#[test]
fn a_folder_is_listed_once_for_all_its_photos() {
    for count in [2, 12] {
        let dir = TempDir::new().unwrap();
        let (mut ws, ids, month) = library(dir.path(), count);
        drop(ws);
        let (opened, listed) = listings(|| reopen(dir.path()));
        assert_eq!((opened.assets.len(), listed), (count, 1));
        ws = opened;

        for id in &ids {
            let corrected = ResolvedCapture::outside("2011-07-03T10:00:00Z".parse().unwrap());
            ws.correct_imported_capture_timestamp(id, corrected)
                .unwrap();
            ws.db().remove_representations(&id.to_string()).unwrap();
        }
        drop(ws);
        let (ws, listed) = listings(|| reopen(dir.path()));
        assert_eq!((ws.assets.len(), listed), (count, 1));
        drop(ws);

        for id in &ids {
            for record in [Record::Sidecar, Record::Chain, Record::SealedMetadata] {
                fs::remove_file(record.path_in(&month, id)).unwrap();
            }
        }
        let ws = reopen(dir.path());
        let (report, listed) = listings(|| ws.check(false));
        assert!(report.findings.len() >= count);
        assert_eq!(listed, 1);
    }
}

/// Files that are made while the names are held are seen once they are forgotten, and a folder that
/// could not be listed is not taken for an empty one.
#[test]
fn only_a_folder_that_was_listed_is_remembered() {
    let dir = TempDir::new().unwrap();
    let month = dir.path().join("2020-12");
    let id = Uuid::now_v7();
    let names = OriginalNames::default();
    assert_eq!(names.ending(&month, &id), None);
    fs::create_dir(&month).unwrap();
    for ending in ["xmp", "png", "jpg"] {
        fs::write(month.join(original_name(&id, ending)), "").unwrap();
    }
    assert_eq!(names.endings(&month, &id), ["jpg", "png", "xmp"]);
    fs::remove_file(month.join(original_name(&id, "jpg"))).unwrap();
    assert_eq!(names.ending(&month, &id).as_deref(), Some("jpg"));
    names.forget();
    assert_eq!(names.ending(&month, &id).as_deref(), Some("png"));
}

/// A listing that breaks off gives what it has, and the folder is listed again for the next question. It
/// is not kept, because the originals it did not get to would count as absent.
#[test]
fn a_listing_that_breaks_off_is_not_remembered() {
    let dir = TempDir::new().unwrap();
    let ids: Vec<Uuid> = (0..6).map(|_| Uuid::now_v7()).collect();
    for id in &ids {
        fs::write(dir.path().join(original_name(id, "jpg")), "").unwrap();
    }
    let names = OriginalNames::default();
    let found = || {
        let is_there = |id: &&Uuid| names.ending(dir.path(), id).is_some();
        ids.iter().filter(is_there).count()
    };
    let found_of = |passes| {
        let there = ids.iter().filter(|id| {
            fail_after(Some(passes));
            names.ending(dir.path(), id).is_some()
        });
        let there = there.count();
        fail_after(None);
        there
    };
    assert_eq!(found_of(4), 4);
    assert_eq!(
        listings(found),
        (6, 1),
        "all are there once it is listed whole"
    );
    assert_eq!(found_of(0), 6, "and it is not listed again");
}
