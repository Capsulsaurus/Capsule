use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};

use tempfile::TempDir;

use super::*;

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

/// A `moov` whose metadata holds `identifier` right after its key.
fn moov_with_identifier(identifier: &str) -> Vec<u8> {
    fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(payload.len() + 8).unwrap();
        [&size.to_be_bytes()[..], kind, payload].concat()
    }
    let metadata = format!("com.apple.quicktime.content.identifier\0{identifier}\0");
    boxed(b"moov", &boxed(b"meta", metadata.as_bytes()))
}

/// A video larger than memory pairs by metadata that stands after its media data (issue #1874).
/// The media data is a hole in a sparse file, so the file takes no space.
#[test]
fn a_huge_video_with_its_metadata_at_the_end_pairs_as_a_live_photo() {
    const MEDIA_LEN: u64 = 64 << 30;
    let identifier = "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0";
    let tmp = TempDir::new().unwrap();
    let still = tmp.path().join("IMG_0001.HEIC");
    fs::write(&still, moov_with_identifier(identifier)).unwrap();
    let video = tmp.path().join("clip.MOV");
    let mut file = File::create(&video).unwrap();
    // A length of 1 says that the real one follows in 64 bits.
    file.write_all(&[&1_u32.to_be_bytes()[..], b"mdat", &MEDIA_LEN.to_be_bytes()].concat())
        .unwrap();
    file.seek(SeekFrom::Start(MEDIA_LEN)).unwrap();
    file.write_all(&moov_with_identifier(identifier)).unwrap();
    drop(file);
    let other = create_file(tmp.path(), "other.jpg");

    let result = scan(&[tmp.path().to_path_buf()]).unwrap();

    assert_eq!(result.candidates.len(), 2, "the pair, and the other file");
    let pair = &result.candidates[0];
    assert_eq!(pair.stack_type, Some(StackType::LivePhoto));
    assert_eq!(pair.detection_key.as_deref(), Some(identifier));
    assert_eq!(pair.source_paths, [still, video]);
    assert_eq!(result.candidates[1].source_paths, [other]);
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
