#![cfg(unix)]

use std::os::unix::fs::FileExt as _;

use tempfile::TempDir;

use super::clock::{a_minute_later, in_no_time};
use super::*;
use crate::library::media_name::Record;
use crate::lifecycle::integrity::Damage;
use crate::lifecycle::original_names::tests::{copy_tree, damaged_library, library, reopen, told};
use crate::lifecycle::record_files::counting::reads;
use crate::lifecycle::{FAST_PARAMS, OpenProgress, Workspace};

fn copy_of(root: &Path) -> PathBuf {
    root.join("index").join(COPY_FILE)
}

/// What an open of the library at `root` tells, and how many record files it read for it.
fn opened(root: &Path) -> (Vec<String>, usize) {
    let (ws, read) = reads(|| a_minute_later(|| reopen(root)));
    (told(&ws, root), read.len())
}

/// What an open tells that has only the files to read. Leaves the copy as it was.
fn opened_by_files(root: &Path) -> Vec<String> {
    let (copy, aside) = (copy_of(root), root.join("aside"));
    fs::rename(&copy, &aside).unwrap();
    let told = opened(root).0;
    fs::rename(&aside, &copy).unwrap();
    told
}

/// A closed library of `count` photos with a whole copy.
fn copied(count: usize) -> (TempDir, Vec<Uuid>, PathBuf) {
    let lib = TempDir::new().unwrap();
    let (ws, ids, month) = library(lib.path(), count);
    drop(ws);
    opened(lib.path());
    assert_eq!(opened(lib.path()).1, 0, "the copy has every record");
    (lib, ids, month)
}

#[test]
fn an_open_tells_the_same_by_the_copy_as_by_the_files() {
    let lib = TempDir::new().unwrap();
    damaged_library(lib.path());
    let (first, _) = opened(lib.path());
    let (second, read) = opened(lib.path());
    assert_eq!(second, first);
    assert_eq!(second, opened_by_files(lib.path()));
    // Of the sidecar without a chain, of the metadata without a sidecar, and of what a newer version
    // or nobody wrote.
    assert!(read < 8, "{read} were read again");
}

/// The index has no say in what the copy gives: a photo it has no row for is there, and gets one.
#[test]
fn a_photo_without_an_index_row_is_taken_from_the_copy() {
    let (lib, ids, _) = copied(3);
    let ws = a_minute_later(|| reopen(lib.path()));
    let gone = ids[0].to_string();
    ws.library.db.purge_asset(&gone).unwrap();
    assert_eq!(ws.library.db.asset_ids().unwrap().len(), 2);
    drop(ws);

    let (ws, read) = reads(|| a_minute_later(|| reopen(lib.path())));
    assert!(read.is_empty(), "{read:?}");
    assert_eq!(ws.asset_ids().len(), 3);
    assert!(ws.library.db.asset_ids().unwrap().contains(&gone));
}

#[test]
fn an_import_and_an_edit_copy_what_they_wrote() {
    let lib = TempDir::new().unwrap();
    let ws = in_no_time(|| {
        let (mut ws, ids, _) = library(lib.path(), 3);
        ws.set_caption(&ids[1], "dusk").unwrap();
        ws
    });
    assert_eq!(ws.record_copy().waiting.len(), 4);
    a_minute_later(|| drop(ws));
    let (told, read) = opened(lib.path());
    assert_eq!(read, 0);
    assert_eq!(told, opened_by_files(lib.path()));
}

/// Every way a record can change without its name changing.
#[test]
fn an_entry_whose_file_changed_is_not_taken() {
    let (lib, ids, month) = copied(7);
    let path = |n: usize, record: Record| record.path_in(&month, &ids[n]);
    let modified = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
    // Another byte in place, and then the date it had.
    let sidecar = path(0, Record::Sidecar);
    let before = modified(&sidecar);
    let file = OpenOptions::new().write(true).open(&sidecar).unwrap();
    file.write_all_at(b"\xff", 40).unwrap();
    file.set_modified(before).unwrap();
    // The file of another asset, with the size and the date of the one it replaces.
    let chain = path(1, Record::Chain);
    let before = modified(&chain);
    let mut bytes = fs::read(&chain).unwrap();
    bytes[60] ^= 1;
    fs::write(month.join("new"), bytes).unwrap();
    fs::rename(month.join("new"), &chain).unwrap();
    let file = File::options().write(true).open(&chain).unwrap();
    file.set_modified(before).unwrap();
    // One is gone, one came back shorter, and one has another folder.
    fs::remove_file(path(2, Record::Sidecar)).unwrap();
    fs::remove_file(path(3, Record::SealedMetadata)).unwrap();
    fs::write(path(4, Record::Chain), "short").unwrap();
    let elsewhere = lib.path().join("media/1999/1999-12");
    fs::create_dir_all(&elsewhere).unwrap();
    for record in [Record::Chain, Record::Sidecar, Record::SealedMetadata] {
        fs::rename(path(5, record), record.path_in(&elsewhere, &ids[5])).unwrap();
    }

    let by_files = opened_by_files(lib.path());
    let (by_copy, read) = opened(lib.path());
    assert_eq!(by_copy, by_files);
    assert!(read > 0);
    assert_eq!(
        opened(lib.path()).0,
        by_files,
        "and by what was copied then"
    );
}

/// Two changes within one step of the file system's clock leave the same state.
#[test]
fn a_file_changed_just_now_is_not_copied() {
    let lib = TempDir::new().unwrap();
    let (_, read) = in_no_time(|| {
        drop(library(lib.path(), 2));
        drop(reopen(lib.path()));
        reads(|| reopen(lib.path()))
    });
    assert_eq!(read.len(), 6);

    let ago = |millis: i64| {
        let (records, states) = Records::read_known(read[0].parent().unwrap(), &asset(&read[0]));
        let newest = [
            states.as_ref().unwrap().chain,
            states.as_ref().unwrap().sidecar,
            states.as_ref().unwrap().sealed,
        ]
        .into_iter()
        .flatten()
        .map(|state| state.newest())
        .max();
        let now = newest.unwrap() + millis * 1_000_000;
        Entry::of("", asset(&read[0]), states.unwrap(), &records, now).is_some()
    };
    assert_eq!(
        [-60_000, 0, 1_999, 2_000].map(ago),
        [false, false, false, true]
    );
}

fn asset(path: &Path) -> Uuid {
    crate::library::media_name::asset_named(path).unwrap()
}

#[test]
fn a_torn_or_damaged_copy_is_made_again() {
    let (lib, ..) = copied(4);
    let copy = copy_of(lib.path());
    let whole = fs::read(&copy).unwrap();
    let (by_files, all) = (opened_by_files(lib.path()), 12);
    let one = (whole.len() - HEADER_LEN) / 4;
    let cuts = [
        0,
        7,
        HEADER_LEN - 1,
        HEADER_LEN,
        HEADER_LEN + 3,
        one,
        3 * one,
        whole.len() - 1,
    ];
    for cut in cuts {
        fs::write(&copy, &whole[..cut]).unwrap();
        let (told, read) = opened(lib.path());
        assert_eq!(told, by_files, "cut at {cut}");
        assert!((1..=all).contains(&read), "cut at {cut}: {read}");
        assert_eq!(opened(lib.path()).1, 0, "cut at {cut}");
        // As a power cut leaves it: the length is there and the bytes are not.
        let mut hollow = whole.clone();
        hollow[cut..].fill(0);
        fs::write(&copy, &hollow).unwrap();
        assert_eq!(opened(lib.path()).0, by_files, "zeros from {cut}");
        assert_eq!(opened(lib.path()).1, 0, "zeros from {cut}");
    }
    for at in (0..whole.len()).step_by(whole.len() / 61) {
        let mut flipped = whole.clone();
        flipped[at] ^= 0x10;
        fs::write(&copy, &flipped).unwrap();
        assert_eq!(opened(lib.path()).0, by_files, "flipped at {at}");
        assert_eq!(opened(lib.path()).1, 0, "flipped at {at}");
    }
    // One damaged entry costs its own files and no others.
    let mut flipped = whole;
    flipped[HEADER_LEN + HEAD_LEN + 200] ^= 1;
    fs::write(&copy, flipped).unwrap();
    assert_eq!(opened(lib.path()).1, 3);
}

#[test]
fn the_copy_of_another_library_or_version_is_made_anew() {
    let (lib, ..) = copied(2);
    let copy = copy_of(lib.path());
    let whole = fs::read(&copy).unwrap();
    for at in [MAGIC.len(), MAGIC.len() + 4, HEADER_LEN - 1] {
        let mut other = whole.clone();
        other[at] ^= 1;
        fs::write(&copy, other).unwrap();
        assert_eq!(opened(lib.path()).1, 6);
        assert_eq!(opened(lib.path()).1, 0);
    }
    // The entry itself is of one library too.
    let (_, other) = whole.split_at(HEADER_LEN);
    let lying = read_entry(&mut &*other, other.len() as u64).unwrap();
    assert!(lying.decode(&whole[..HEADER_LEN]).is_some());
    assert!(lying.decode(&header(&Uuid::from_u128(7))).is_none());
}

/// By `rsync`, by hand, or from a backup of it as it was before: the names are the same.
#[test]
fn a_library_copied_or_put_back_is_read_from_its_files() {
    let (lib, ids, _) = copied(3);
    let before = TempDir::new().unwrap();
    copy_tree(lib.path(), before.path());
    let mut ws = reopen(lib.path());
    ws.set_caption(&ids[0], "later").unwrap();
    a_minute_later(|| drop(ws));

    assert_eq!(
        opened(before.path()).1,
        9,
        "no file is the one that was copied"
    );
    // The files of before, under the copy of now.
    fs::remove_dir_all(lib.path().join("media")).unwrap();
    copy_tree(&before.path().join("media"), &lib.path().join("media"));
    let (told, read) = opened(lib.path());
    assert_eq!(read, 9);
    assert_eq!(told, opened_by_files(lib.path()));
    assert!(!told.iter().any(|line| line.contains("later")));
}

/// A build that knows of no copy writes the library in between.
#[test]
fn what_an_older_build_wrote_is_read_from_its_files() {
    let (lib, ids, _) = copied(4);
    let mut ws = reopen(lib.path());
    *ws.record_copy() = RecordCopy::default();
    ws.set_caption(&ids[0], "by the older one").unwrap();
    ws.soft_delete(&ids[1], 30).unwrap();
    ws.purge(&ids[1]).unwrap();
    let album = ws.asset(&ids[0]).unwrap().album_id;
    ws.import_bytes(album, "new.jpg", b"\xFF\xD8\xFFnew")
        .unwrap();
    drop(ws);
    let by_files = opened_by_files(lib.path());
    let (told, read) = opened(lib.path());
    assert_eq!(told, by_files);
    assert_eq!(read, 3 + 1 + 3);
    assert_eq!(opened(lib.path()), (by_files, 0));
}

#[test]
fn nothing_of_a_purged_photo_stays_in_the_copy() {
    let (lib, ids, month) = copied(2);
    let has = |sidecar: &[u8]| {
        let bytes = fs::read(copy_of(lib.path())).unwrap();
        bytes.windows(sidecar.len()).any(|part| part == sidecar)
    };
    let sidecar = || fs::read(Record::Sidecar.path_in(&month, &ids[0])).unwrap();
    let first = sidecar();
    let mut ws = reopen(lib.path());
    ws.set_caption(&ids[0], "dusk").unwrap();
    a_minute_later(|| drop(ws));
    let second = sidecar();
    assert!(has(&first) && has(&second));
    let mut ws = reopen(lib.path());
    assert!(
        !has(&first) && has(&second),
        "an open wipes a state that is gone"
    );
    ws.soft_delete(&ids[0], 30).unwrap();
    ws.purge(&ids[0]).unwrap();
    assert!(!has(&second));
    a_minute_later(|| drop(ws));
    let (told, read) = opened(lib.path());
    assert_eq!(read, 0, "the tombstone is copied");
    assert_eq!(told, opened_by_files(lib.path()));
}

#[test]
fn a_copy_that_cannot_be_kept_refuses_nothing() {
    let (lib, ..) = copied(2);
    let copy = copy_of(lib.path());
    let by_files = opened_by_files(lib.path());
    fs::remove_file(&copy).unwrap();
    fs::create_dir(&copy).unwrap();
    assert_eq!(opened(lib.path()), (by_files, 6));

    let mut told = Vec::new();
    let watch = &mut |progress| told.push(progress);
    Workspace::open_watched(lib.path(), b"passphrase", FAST_PARAMS, watch).unwrap();
    let last = OpenProgress::Reading {
        done: 2,
        of: 2,
        is_kept: false,
    };
    assert_eq!(told.last(), Some(&last));
}

/// Rot that changes no state of the file is not seen by an open that reads the copy. The check reads
/// the files.
#[test]
fn a_check_reads_the_files_and_not_the_copy() {
    for (record, damage) in [
        (Record::Chain, Damage::ChainUnreadable),
        (Record::Sidecar, Damage::SidecarUnreadable),
        (Record::SealedMetadata, Damage::MetadataLost),
    ] {
        let (lib, ids, month) = copied(1);
        let (sound, _) = Records::read_known(&month, &ids[0]);
        let path = record.path_in(&month, &ids[0]);
        fs::write(&path, vec![0xff; fs::read(&path).unwrap().len()]).unwrap();
        let (_, rotten) = Records::read_known(&month, &ids[0]);
        fs::remove_file(copy_of(lib.path())).unwrap();
        let device = reopen(lib.path()).account.device.device_id;
        let mut copy = RecordCopy::open(lib.path(), &device);
        a_minute_later(|| copy.add(&month, ids[0], rotten, &sound));
        drop(copy);

        let ws = reopen(lib.path());
        assert!(ws.asset(&ids[0]).is_some());
        let found: Vec<Damage> = (ws.check(false).findings.iter())
            .map(|finding| finding.damage)
            .collect();
        assert_eq!(found, [damage]);
    }
}

#[test]
fn a_copy_that_is_mostly_wiped_is_written_anew() {
    let (lib, ids, _) = copied(3);
    let mut sizes = Vec::new();
    for round in 0..6 {
        let mut ws: Workspace = reopen(lib.path());
        for id in &ids {
            ws.set_rating(id, round % 5).unwrap();
        }
        a_minute_later(|| drop(ws));
        sizes.push(fs::metadata(copy_of(lib.path())).unwrap().len());
        let (told, read) = opened(lib.path());
        assert_eq!(read, 0);
        assert_eq!(told, opened_by_files(lib.path()));
    }
    // Each round adds a record of 7 kB to each chain, so that without it the size grows by all of them.
    let after = fs::metadata(copy_of(lib.path())).unwrap().len();
    assert!(
        after < sizes.iter().max().copied().unwrap(),
        "{after} of {sizes:?}"
    );
    assert!(!tmp_path(&copy_of(lib.path())).exists());
}

#[test]
fn only_a_file_system_that_tells_states_has_a_copy() {
    let of = |name: &str| tells_states(&Filesystem::Other(name.to_owned()));
    assert_eq!(
        ["zfs", "ext4", "apfs", "vfat", "exfat"].map(of),
        [true, true, true, false, false]
    );
    assert!(!tells_states(&Filesystem::Network("nfs4".to_owned())));
    // As a btrfs subvolume is.
    assert!(tells_states(&Filesystem::Unidentified));
}

/// The copy as it is when the process is stopped in the middle of the first open.
#[test]
fn an_open_that_was_stopped_is_gone_on_with() {
    let (lib, ids, _) = copied(300);
    let (copy, stopped) = (copy_of(lib.path()), lib.path().join("stopped"));
    fs::remove_file(&copy).unwrap();
    let done = |done| OpenProgress::Reading {
        done,
        of: 300,
        is_kept: true,
    };
    let mut told = Vec::new();
    let ws = a_minute_later(|| {
        Workspace::open_watched(lib.path(), b"passphrase", FAST_PARAMS, &mut |progress| {
            told.push(progress);
            if progress == done(256) {
                fs::copy(&copy, &stopped).unwrap();
            }
        })
        .unwrap()
    });
    assert_eq!(ws.asset_ids().len(), ids.len());
    drop(ws);
    assert_eq!(told[told.len() - 3..], [done(0), done(256), done(300)]);
    let listed = OpenProgress::Listing { done: 900, of: 900 };
    assert!(told.contains(&listed), "{told:?}");

    fs::rename(&stopped, &copy).unwrap();
    assert_eq!(opened(lib.path()).1, 44 * 3);
    assert_eq!(opened(lib.path()).1, 0);
}
