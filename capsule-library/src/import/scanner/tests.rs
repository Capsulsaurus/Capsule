use std::fs;

use capsule_core::exif::live_photo::fixtures::{iphone_heic, iphone_jpeg, iphone_mov};
use capsule_core::exif::live_photo::{clip_live_photo_id, still_live_photo_id};
use tempfile::TempDir;

use super::*;
use crate::lifecycle::ahead::Limits;
use crate::progress::Progress;

fn create_file(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, b"placeholder").unwrap();
    p
}

#[test]
fn test_single_jpeg_standalone() {
    let tmp = TempDir::new().unwrap();
    create_file(tmp.path(), "photo.jpg");
    let result = scan(&[tmp.path().to_path_buf()]).unwrap();
    assert_eq!(result.candidates.len(), 1);
    let c = &result.candidates[0];
    assert!(c.stack_type.is_none());
    assert_eq!(c.detected_type, AssetType::Photo);
}

#[test]
fn test_raw_jpeg_pair() {
    let tmp = TempDir::new().unwrap();
    create_file(tmp.path(), "img_0001.jpg");
    create_file(tmp.path(), "img_0001.ARW");
    let result = scan(&[tmp.path().to_path_buf()]).unwrap();
    assert_eq!(result.candidates.len(), 1);
    assert_eq!(result.candidates[0].stack_type, Some(StackType::RawJpeg));
}

#[test]
fn test_raw_only() {
    let tmp = TempDir::new().unwrap();
    create_file(tmp.path(), "img_0002.CR2");
    let result = scan(&[tmp.path().to_path_buf()]).unwrap();
    assert_eq!(result.candidates.len(), 1);
    assert!(result.candidates[0].stack_type.is_none());
}

#[test]
fn test_git_dir_skipped() {
    let tmp = TempDir::new().unwrap();
    let git = tmp.path().join(".git");
    fs::create_dir_all(&git).unwrap();
    create_file(&git, "config");
    create_file(tmp.path(), "photo.jpg");
    let result = scan(&[tmp.path().to_path_buf()]).unwrap();
    assert_eq!(
        result.candidates.len(),
        1,
        "files inside .git should be skipped"
    );
}

#[test]
fn test_xmp_pairs_with_raw() {
    let tmp = TempDir::new().unwrap();
    create_file(tmp.path(), "img.NEF");
    create_file(tmp.path(), "img.xmp");
    let result = scan(&[tmp.path().to_path_buf()]).unwrap();
    assert_eq!(result.candidates.len(), 1);
    let c = &result.candidates[0];
    assert!(c.members.iter().any(|(_, r)| *r == MemberRole::Sidecar));
}

#[test]
fn test_empty_directory() {
    let tmp = TempDir::new().unwrap();
    let result = scan(&[tmp.path().to_path_buf()]).unwrap();
    assert!(result.candidates.is_empty());
}

/// **Every file is kept** (issue #695): an extension Capsule does not recognise, no
/// extension at all, and a zero-byte file are each a standalone candidate, exactly like a
/// recognised video or HEIC. If someone reintroduces an extension gate, this test fails.
#[test]
fn unrecognised_extensionless_and_empty_files_are_candidates() {
    let tmp = TempDir::new().unwrap();
    create_file(tmp.path(), "document.pdf");
    create_file(tmp.path(), "notes.xyz");
    create_file(tmp.path(), "README");
    create_file(tmp.path(), "clip.mkv");
    create_file(tmp.path(), "iphone.heic");
    fs::write(tmp.path().join("empty.dat"), b"").unwrap();

    let result = scan(&[tmp.path().to_path_buf()]).unwrap();

    let mut names: Vec<String> = result
        .candidates
        .iter()
        .flat_map(|c| c.source_paths.iter())
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "README",
            "clip.mkv",
            "document.pdf",
            "empty.dat",
            "iphone.heic",
            "notes.xyz"
        ]
    );
    assert_eq!(result.candidates.len(), 6, "each is its own candidate");
}

#[test]
fn os_folder_metadata_is_left_out() {
    let tmp = TempDir::new().unwrap();
    create_file(tmp.path(), ".DS_Store");
    create_file(tmp.path(), "._photo.jpg");
    create_file(tmp.path(), "Thumbs.db");
    create_file(tmp.path(), "desktop.ini");
    create_file(tmp.path(), "photo.jpg");

    let result = scan(&[tmp.path().to_path_buf()]).unwrap();

    assert_eq!(result.total_files(), 1);
    assert!(result.candidates[0].primary_path().ends_with("photo.jpg"));
}

/// A source the walk cannot read is reported, not skipped: it reaches the plan as a
/// candidate, where hashing it fails and the run counts it as an error.
#[test]
fn an_unreadable_source_is_a_candidate_not_a_silent_skip() {
    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("not-there");

    let result = scan(std::slice::from_ref(&missing)).unwrap();

    assert_eq!(result.candidates.len(), 1);
    assert_eq!(result.candidates[0].primary_path(), &missing);
}

/// Pipeline S1: a file that cannot be looked at reaches the plan, and a folder that cannot be
/// listed is named, each with its path. The rest of the source is scanned.
#[test]
fn every_path_that_cannot_be_read_is_named() {
    use crate::import::steady::faults::{Op, fail};

    let tmp = TempDir::new().unwrap();
    let folder = tmp.path().join("folder");
    fs::create_dir(&folder).unwrap();
    create_file(&folder, "in.jpg");
    let photo = create_file(tmp.path(), "photo.jpg");
    fail(&folder, Op::List, 4);
    let result = scan(&[tmp.path().to_path_buf()]).unwrap();
    assert_eq!(result.candidates.len(), 1);
    assert_eq!(result.candidates[0].primary_path(), &photo);
    assert!(
        matches!(&result.notes[..], [(path, ScanNote::UnreadableFolder(_))] if *path == folder),
        "{:?}",
        result.notes
    );

    #[cfg(unix)]
    {
        let lost = tmp.path().join("lost.jpg");
        std::os::unix::fs::symlink("nowhere", &lost).unwrap();
        let result = scan(&[tmp.path().to_path_buf()]).unwrap();
        assert!(result.candidates.iter().any(|c| c.primary_path() == &lost));
    }
}

const IDENTIFIER: &str = "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0";
const OTHER_IDENTIFIER: &str = "7C1D9A52-03EF-4B6C-9D21-5E8F70A1B2C3";

/// The names of the files of each candidate, below `root`, with `Some` for a Live Photo.
fn found(root: &Path) -> Vec<(Option<StackType>, Vec<String>)> {
    let mut found: Vec<(_, Vec<String>)> = scan(&[root.to_path_buf()])
        .unwrap()
        .candidates
        .into_iter()
        .map(|candidate| {
            let names = candidate.source_paths.iter().map(|path| {
                let path = path.strip_prefix(root).unwrap();
                path.to_string_lossy().into_owned()
            });
            (candidate.stack_type, names.collect())
        })
        .collect();
    found.sort_by(|a, b| a.1.cmp(&b.1));
    found
}

fn write_all(root: &Path, files: &[(&str, Vec<u8>)]) {
    for (name, bytes) in files {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
}

fn live(names: [&str; 2]) -> (Option<StackType>, Vec<String>) {
    (
        Some(StackType::LivePhoto),
        names.map(str::to_owned).to_vec(),
    )
}

fn single(name: &str) -> (Option<StackType>, Vec<String>) {
    (None, vec![name.to_owned()])
}

/// The files of an iPhone pair whatever they are called, and a still of another format pairs too
/// (issue #1906).
#[test]
fn iphone_stills_pair_with_their_clips() {
    for (name, still) in [
        ("IMG_0001.HEIC", iphone_heic(IDENTIFIER)),
        ("IMG_0001.JPG", iphone_jpeg(IDENTIFIER)),
        ("IMG_0001.jpeg", iphone_jpeg(IDENTIFIER)),
    ] {
        let tmp = TempDir::new().unwrap();
        write_all(
            tmp.path(),
            &[
                (name, still),
                ("clip.MOV", iphone_mov(IDENTIFIER)),
                ("another.JPG", iphone_jpeg(OTHER_IDENTIFIER)),
                ("another.MOV", iphone_mov("not the same")),
            ],
        );

        let result = scan(&[tmp.path().to_path_buf()]).unwrap();
        let pair = &result.candidates[0];
        assert_eq!(pair.detection_key.as_deref(), Some(IDENTIFIER));
        assert_eq!(
            pair.detection_method,
            Some(DetectionMethod::ContentIdentifier)
        );
        assert_eq!(
            pair.members,
            [
                (tmp.path().join(name), MemberRole::Primary),
                (tmp.path().join("clip.MOV"), MemberRole::Video),
            ]
        );
        assert_eq!(
            found(tmp.path()),
            [
                live([name, "clip.MOV"]),
                single("another.JPG"),
                single("another.MOV"),
            ]
        );
    }
}

/// Every copy of a pair is a pair, and a file goes with the one beside it.
#[test]
fn every_copy_of_a_live_photo_pairs() {
    let tmp = TempDir::new().unwrap();
    write_all(
        tmp.path(),
        &[
            ("a/IMG_1.HEIC", iphone_heic(IDENTIFIER)),
            ("a/IMG_1.MOV", iphone_mov(IDENTIFIER)),
            ("b/IMG_1.HEIC", iphone_heic(IDENTIFIER)),
            ("b/IMG_1.MOV", iphone_mov(IDENTIFIER)),
            // An edit keeps the identifier.
            ("b/IMG_E1.JPG", iphone_jpeg(IDENTIFIER)),
            ("b/IMG_E1.MOV", iphone_mov(IDENTIFIER)),
        ],
    );

    assert_eq!(
        found(tmp.path()),
        [
            live(["a/IMG_1.HEIC", "a/IMG_1.MOV"]),
            live(["b/IMG_1.HEIC", "b/IMG_1.MOV"]),
            live(["b/IMG_E1.JPG", "b/IMG_E1.MOV"]),
        ]
    );
}

/// With more stills than clips, the clip goes with the still of its own name, then with the HEIC,
/// and the others are kept as photos of their own.
#[test]
fn a_still_without_a_clip_left_for_it_is_kept_alone() {
    let tmp = TempDir::new().unwrap();
    write_all(
        tmp.path(),
        &[
            ("a/IMG_1.HEIC", iphone_heic(IDENTIFIER)),
            ("a/IMG_1.JPG", iphone_jpeg(IDENTIFIER)),
            ("a/IMG_0.HEIC", iphone_heic(IDENTIFIER)),
            ("a/IMG_1.MOV", iphone_mov(IDENTIFIER)),
            ("b/IMG_1.HEIC", iphone_heic(OTHER_IDENTIFIER)),
            ("b/IMG_1.MOV", iphone_mov(OTHER_IDENTIFIER)),
            ("c/copy.MOV", iphone_mov(OTHER_IDENTIFIER)),
        ],
    );

    assert_eq!(
        found(tmp.path()),
        [
            single("a/IMG_0.HEIC"),
            live(["a/IMG_1.HEIC", "a/IMG_1.MOV"]),
            single("a/IMG_1.JPG"),
            live(["b/IMG_1.HEIC", "b/IMG_1.MOV"]),
            single("c/copy.MOV"),
        ]
    );
}

/// A still with no clip in its folder goes with the clip of its own name elsewhere, and then with
/// any that is left.
#[test]
fn a_still_pairs_with_a_clip_in_another_folder() {
    let tmp = TempDir::new().unwrap();
    write_all(
        tmp.path(),
        &[
            ("a/IMG_1.HEIC", iphone_heic(IDENTIFIER)),
            ("b/IMG_2.HEIC", iphone_heic(IDENTIFIER)),
            // First in order, so only the name keeps it from the first still.
            ("c/clip.MOV", iphone_mov(IDENTIFIER)),
            ("d/IMG_1.MOV", iphone_mov(IDENTIFIER)),
        ],
    );

    assert_eq!(
        found(tmp.path()),
        [
            live(["a/IMG_1.HEIC", "d/IMG_1.MOV"]),
            live(["b/IMG_2.HEIC", "c/clip.MOV"]),
        ]
    );
}

/// Where no clip has an identifier, the stills are not read.
#[test]
fn no_still_is_read_without_a_clip_to_pair() {
    let tmp = TempDir::new().unwrap();
    let still = create_file(tmp.path(), "IMG_1.HEIC");
    let clip = create_file(tmp.path(), "IMG_1.MOV");

    let pairs = live_photo::pairs_read_by(
        &[still, clip],
        &[],
        &Progress::default(),
        Limits::default(),
        |_| Ok(None),
        |_| panic!("a still was read"),
    );
    assert!(pairs.unwrap().pairs.is_empty());
}

/// The files are read side by side, and which of several copies go together does not depend on it.
#[test]
fn the_pairs_do_not_depend_on_the_threads() {
    let tmp = TempDir::new().unwrap();
    let mut files = Vec::new();
    for at in 0..40 {
        let id = format!("{IDENTIFIER}-{}", at % 7);
        let (still, clip) = (format!("{at}.HEIC"), format!("{}.MOV", at / 2));
        write_all(
            tmp.path(),
            &[(&still, iphone_heic(&id)), (&clip, iphone_mov(&id))],
        );
        files.extend([still, clip].map(|name| tmp.path().join(name)));
    }
    files.sort();
    files.dedup();
    let pairs = |threads| {
        let limits = Limits {
            threads,
            ..Limits::default()
        };
        let found = live_photo::pairs_read_by(
            &files,
            &[],
            &Progress::default(),
            limits,
            |file| clip_live_photo_id(file),
            |file| still_live_photo_id(file),
        );
        let pairs = found.unwrap().pairs.into_iter();
        pairs
            .map(|pair| (pair.identifier, pair.still, pair.clip))
            .collect::<Vec<_>>()
    };
    let one = pairs(1);
    assert!(!one.is_empty());
    assert_eq!(pairs(8), one);
}

/// Pipeline S11 while the files are read to pair them: the first clip or still that cannot be read
/// ends the scan when the source went away. When it did not, that file is not taken for one without an
/// identifier (S10): it stays with the one of its name, and nothing is imported of it.
#[test]
fn a_scan_ends_when_its_source_goes_away_while_live_photos_are_paired() {
    use crate::import::steady::faults::{Op, fail, lose};

    for lost in ["IMG_1.HEIC", "IMG_1.MOV"] {
        let tmp = TempDir::new().unwrap();
        write_all(
            tmp.path(),
            &[
                ("IMG_1.HEIC", iphone_heic(IDENTIFIER)),
                ("IMG_1.MOV", iphone_mov(IDENTIFIER)),
            ],
        );
        let path = tmp.path().join(lost);
        fail(&path, Op::Open, 4);
        let scanned = scan(&[tmp.path().to_path_buf()]).unwrap();
        // The other may be its half, which only the identifier would say.
        assert_eq!(scanned.unread.len(), 2, "{lost}");
        assert_eq!(scanned.candidates.len(), 2, "{lost}");
        for (other, reason) in &scanned.unread {
            let names = reason.contains(lost) && reason.contains("--exclude");
            assert_eq!(names, *other != path, "{reason}");
        }

        let scanned = scan(&[tmp.path().to_path_buf()]).unwrap();
        assert!(scanned.unread.is_empty(), "{lost}");
        assert_eq!(
            found(tmp.path()),
            [live(["IMG_1.HEIC", "IMG_1.MOV"])],
            "{lost}"
        );

        lose(tmp.path(), &path, Op::Open, 0);
        let error = scan(&[tmp.path().to_path_buf()]).unwrap_err();
        let gone = SourceGone(tmp.path().to_path_buf(), Some(path));
        assert_eq!(error.downcast_ref(), Some(&gone), "{lost}");
    }
}

/// A path that two sources reach is one file, and pairs once.
#[test]
fn a_live_photo_from_overlapping_sources_is_one_pair() {
    let tmp = TempDir::new().unwrap();
    write_all(
        tmp.path(),
        &[
            ("a/IMG_1.HEIC", iphone_heic(IDENTIFIER)),
            ("a/IMG_1.MOV", iphone_mov(IDENTIFIER)),
        ],
    );
    let result = scan(&[tmp.path().to_path_buf(), tmp.path().join("a")]).unwrap();
    assert_eq!(result.candidates.len(), 1);
    assert_eq!(result.candidates[0].source_paths.len(), 2);
}

/// What a pattern matches is named, and is neither a candidate nor a member of one.
#[test]
fn an_excluded_file_is_a_note_and_joins_no_stack() {
    let dir = TempDir::new().unwrap();
    let raw = create_file(dir.path(), "a.ARW");
    let jpeg = create_file(dir.path(), "a.JPG");
    fs::create_dir(dir.path().join("@eaDir")).unwrap();
    let thumbnail = create_file(&dir.path().join("@eaDir"), "a.jpg");
    create_file(&dir.path().join("@eaDir"), ".DS_Store");
    let missing = dir.path().join("gone.jpg");

    let exclusions = Exclusions::new(&["*.jpg", "@eaDir"]).unwrap();
    let sources = [dir.path().to_path_buf(), missing.clone()];
    let result = scan_excluding(&sources, &exclusions).unwrap();

    assert_eq!(result.candidates.len(), 1);
    assert_eq!(result.candidates[0].source_paths, [raw]);
    assert_eq!(result.candidates[0].stack_type, None);
    let mut left_out = [jpeg, thumbnail, missing];
    left_out.sort();
    assert_eq!(
        result.notes,
        left_out.map(|path| (path, ScanNote::Excluded))
    );
}

/// A link to a folder is named and not followed, a link to a file is that file, and a source that
/// is itself a link is followed.
#[cfg(unix)]
#[test]
fn a_link_to_a_folder_is_a_note() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new().unwrap();
    let elsewhere = TempDir::new().unwrap();
    let behind = create_file(elsewhere.path(), "behind.jpg");
    let link = dir.path().join("link");
    symlink(elsewhere.path(), &link).unwrap();
    let file_link = dir.path().join("photo.jpg");
    symlink(&behind, &file_link).unwrap();

    let result = scan(&[dir.path().to_path_buf()]).unwrap();
    assert_eq!(result.candidates.len(), 1);
    assert_eq!(result.candidates[0].source_paths, [file_link]);
    assert_eq!(result.notes, [(link.clone(), ScanNote::LinkedFolder)]);

    let exclusions = Exclusions::new(&["*/behind.jpg", "link"]).unwrap();
    let result = scan_excluding(&[dir.path().to_path_buf()], &exclusions).unwrap();
    assert_eq!(result.notes, [(link.clone(), ScanNote::Excluded)]);

    let result = scan(std::slice::from_ref(&link)).unwrap();
    assert_eq!(result.candidates[0].source_paths, [link.join("behind.jpg")]);
    assert!(result.notes.is_empty());
}

/// A failed read in the middle of a file is one as well, and a file that reads and is damaged is none:
/// it has no identifier and is imported (pipeline S10).
#[test]
fn a_damaged_file_is_not_one_that_could_not_be_read() {
    use crate::import::steady::faults::{Op, fail_from};

    let tmp = TempDir::new().unwrap();
    let still = iphone_heic(IDENTIFIER);
    let clip = iphone_mov(IDENTIFIER);
    write_all(
        tmp.path(),
        &[
            ("a.heic", still[..still.len() / 2].to_vec()),
            ("a.mov", clip.clone()),
            ("b.heic", still),
            ("b.mov", clip[..clip.len() / 2].to_vec()),
        ],
    );
    let scanned = scan(&[tmp.path().to_path_buf()]).unwrap();
    assert!(scanned.unread.is_empty(), "{:?}", scanned.unread);

    let paths = ["b.heic", "a.mov"].map(|name| tmp.path().join(name));
    for path in &paths {
        fail_from(path, Op::Read, 1, 4);
    }
    let scanned = scan(&[tmp.path().to_path_buf()]).unwrap();
    let mut unread: Vec<&PathBuf> = scanned.unread.keys().collect();
    unread.reverse();
    assert_eq!(unread, paths.iter().collect::<Vec<_>>());
}
