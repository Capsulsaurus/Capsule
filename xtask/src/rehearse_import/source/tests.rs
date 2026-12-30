use std::collections::{BTreeMap, BTreeSet};

use super::*;

#[test]
fn a_round_has_every_kind_and_the_files_it_says() {
    let folder = tempfile::tempdir().unwrap();
    let files = generate(folder.path(), 1).unwrap();
    assert_eq!(files.len(), FILES_PER_CYCLE);
    let mut kinds = BTreeMap::new();
    for file in &files {
        *kinds.entry(file.kind).or_insert(0) += 1;
    }
    assert_eq!(
        kinds,
        BTreeMap::from([
            (Kind::Photo, 13),
            (Kind::Raw, 2),
            (Kind::Sidecar, 2),
            (Kind::Undated, 2),
            (Kind::Damaged, 1),
            (Kind::Heic, 1),
            (Kind::Video, 2),
            (Kind::Copy, 2),
        ])
    );
}

#[test]
fn the_files_are_the_same_each_time_and_only_a_copy_repeats_one() {
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let files = generate(one.path(), 200).unwrap();
    assert_eq!(files, generate(two.path(), 200).unwrap());
    assert!(files.len() >= 200);
    let distinct: BTreeSet<&str> = files.iter().map(|file| file.sha256.as_str()).collect();
    let copies = files.iter().filter(|file| file.kind == Kind::Copy).count();
    assert!(copies > 0);
    assert_eq!(distinct.len(), files.len() - copies);
}

#[test]
fn what_is_said_of_a_file_is_what_is_on_disk() {
    let folder = tempfile::tempdir().unwrap();
    for file in generate(folder.path(), 100).unwrap() {
        let path = folder.path().join(&file.path);
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.len() as u64, file.bytes, "{}", file.path);
        assert_eq!(hex::encode(Sha256::digest(&bytes)), file.sha256);
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            system_time(file.modified)
        );
        if file.kind == Kind::Photo {
            let exif = exif::Reader::new()
                .read_from_container(&mut std::io::Cursor::new(&bytes))
                .unwrap();
            let taken = exif
                .get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY)
                .unwrap()
                .display_value()
                .to_string();
            assert_eq!(taken.parse::<DateTime>().ok(), file.taken, "{}", file.path);
        }
    }
}

#[test]
fn a_photo_shares_its_group_with_what_stands_beside_it_and_not_across_folders() {
    let file = |path: &str| SourceFile {
        path: path.into(),
        kind: Kind::Photo,
        sha256: String::new(),
        bytes: 0,
        taken: None,
        modified: date(2024, 1, 1).at(0, 0, 0, 0),
    };
    let photo = file("Kyōto. été/IMG_1.jpg");
    assert_eq!(photo.folder(), Some("Kyōto. été"));
    assert_eq!(photo.group(), file("Kyōto. été/IMG_1.jpg.dop").group());
    assert_ne!(photo.group(), file("Other/IMG_1.jpg").group());
    assert_ne!(photo.group(), file("Kyōto. été/IMG_10.jpg").group());
    assert_eq!(file("IMG_1.jpg").folder(), None);
}

#[test]
fn a_large_video_is_whole_boxes_of_the_size_asked_for() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("a.mov");
    let written = write_large_video(&path, 1, 3).unwrap();
    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.len() as u64, written);
    let mut at = 0;
    let mut kinds = Vec::new();
    while at < bytes.len() {
        let size = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        kinds.push(bytes[at + 4..at + 8].to_vec());
        at += size as usize;
    }
    assert_eq!(at, bytes.len());
    assert_eq!(kinds, [&b"ftyp"[..], b"mdat", b"mdat", b"mdat"]);
}

#[test]
fn a_copy_is_in_another_top_folder_and_older_than_the_file_it_repeats() {
    let folder = tempfile::tempdir().unwrap();
    let files = generate(folder.path(), 200).unwrap();
    let copies: Vec<&SourceFile> = files.iter().filter(|f| f.kind == Kind::Copy).collect();
    // One that has a date of its own, and one that has none.
    assert!(copies.iter().any(|copy| copy.taken.is_some()));
    assert!(copies.iter().any(|copy| copy.taken.is_none()));
    for copy in copies {
        let of = files
            .iter()
            .find(|file| file.kind != Kind::Copy && file.sha256 == copy.sha256)
            .unwrap();
        assert_ne!(of.folder(), copy.folder());
        assert!(copy.modified < of.modified);
    }
}

#[test]
fn a_video_says_when_it_was_made_in_one_of_two_ways_or_not_at_all() {
    let folder = tempfile::tempdir().unwrap();
    let files = generate(folder.path(), 2 * FILES_PER_CYCLE).unwrap();
    let videos: Vec<&SourceFile> = files.iter().filter(|f| f.kind == Kind::Video).collect();
    assert_eq!(videos.len(), 4);
    for video in videos {
        let bytes = fs::read(folder.path().join(&video.path)).unwrap();
        let has = |text: &[u8]| bytes.windows(text.len()).any(|at| at == text);
        let taken = video.taken;
        assert_eq!(has(b"mvhd"), taken.is_some(), "{}", video.path);
        if video
            .path
            .split_once('.')
            .is_some_and(|(_, ending)| ending == "MOV")
        {
            let clock = taken.unwrap() + 2.hours();
            assert!(has(clock
                .strftime("%Y-%m-%dT%H:%M:%S+0200")
                .to_string()
                .as_bytes()));
        }
    }
}

#[test]
fn the_odd_files_have_other_groups_and_come_late_in_an_import() {
    let folder = tempfile::tempdir().unwrap();
    let files = generate(folder.path(), 100).unwrap();
    let odd = odd(folder.path(), 100).unwrap();
    let groups: BTreeSet<&str> = odd.iter().map(SourceFile::group).collect();
    assert_eq!(groups.len(), ODD.len());
    let newer = files.iter().filter(|file| file.modified > odd[0].modified);
    assert!(newer.count() > files.len() / 2);
    assert!(odd.is_sorted_by(|a, b| a.modified > b.modified));
}
