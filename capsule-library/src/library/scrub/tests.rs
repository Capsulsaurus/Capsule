use std::fs;

use tempfile::TempDir;
use uuid::Uuid;

use super::*;

/// 2100-01-01, in Unix seconds: later than every file a test writes.
const FAR_FUTURE: i64 = 4_102_444_800;

#[test]
fn test_scrub_removes_old_tmp() {
    let tmp = TempDir::new().unwrap();
    let media = tmp.path().join("media/2024/2024-07");
    fs::create_dir_all(&media).unwrap();
    fs::write(
        media.join("0190000000007000800000000000000a.jpg.tmp"),
        b"stale",
    )
    .unwrap();
    fs::write(
        media.join("0190000000007000800000000000000a.sidecar.cbor.tmp"),
        b"stale",
    )
    .unwrap();
    // Write a non-.tmp file that must be kept
    fs::write(media.join("0190000000007000800000000000000a.jpg"), b"real").unwrap();

    // A cutoff that makes every file just created look old.
    let future = SystemTime::UNIX_EPOCH + Duration::from_secs(FAR_FUTURE.unsigned_abs());
    scrub_unfinished_before(tmp.path().join("media").as_path(), future).unwrap();

    assert!(
        !media
            .join("0190000000007000800000000000000a.jpg.tmp")
            .exists(),
        "old .tmp should be removed"
    );
    assert!(
        !media
            .join("0190000000007000800000000000000a.sidecar.cbor.tmp")
            .exists(),
        "old .sidecar.cbor.tmp should be removed"
    );
    assert!(
        media.join("0190000000007000800000000000000a.jpg").exists(),
        "non-.tmp file should be kept"
    );
}

#[test]
fn test_scrub_keeps_files_newer_than_cutoff() {
    let tmp = TempDir::new().unwrap();
    let media = tmp.path().join("media");
    fs::create_dir_all(&media).unwrap();
    fs::write(
        media.join("0190000000007000800000000000000a.jpg.tmp"),
        b"fresh",
    )
    .unwrap();

    // Use UNIX_EPOCH as cutoff → nothing is older than epoch → nothing deleted
    scrub_unfinished_before(&media, SystemTime::UNIX_EPOCH).unwrap();

    assert!(
        media
            .join("0190000000007000800000000000000a.jpg.tmp")
            .exists(),
        "file newer than cutoff should be kept"
    );
}

#[test]
fn test_startup_scrub_skipped_if_recent() {
    let tmp = TempDir::new().unwrap();
    let media = tmp.path().join("media");
    fs::create_dir_all(&media).unwrap();
    fs::write(media.join("0190000000007000800000000000000a.jpg.tmp"), b"x").unwrap();

    let now = FAR_FUTURE;
    let mut config = capsule_core::sidecar::LibraryConfigCbor {
        schema_version: 1,
        library_name: "test".to_string(),
        last_opened_at: now,
        last_scrubbed_at: Some(now - 60), // 60 s ago — well under the 7-day threshold
        unknown: Vec::new(),
    };

    startup_scrub(tmp.path(), &mut config, now).unwrap();
    // Scrub was skipped, so the file should still be there
    assert!(
        media
            .join("0190000000007000800000000000000a.jpg.tmp")
            .exists()
    );
}

#[test]
fn test_startup_scrub_runs_if_never_scrubbed() {
    let tmp = TempDir::new().unwrap();
    let media = tmp.path().join("media");
    fs::create_dir_all(&media).unwrap();
    fs::write(media.join("0190000000007000800000000000000a.jpg.tmp"), b"x").unwrap();
    let now = FAR_FUTURE;
    let mut config = capsule_core::sidecar::LibraryConfigCbor {
        schema_version: 1,
        library_name: "test".to_string(),
        last_opened_at: now,
        last_scrubbed_at: None,
        unknown: Vec::new(),
    };

    startup_scrub(tmp.path(), &mut config, now).unwrap();
    assert_eq!(config.last_scrubbed_at, Some(now));
    assert!(
        !media
            .join("0190000000007000800000000000000a.jpg.tmp")
            .exists(),
        "the scrub ran"
    );
}

#[test]
fn test_startup_scrub_updates_timestamp_if_overdue() {
    let tmp = TempDir::new().unwrap();
    let media = tmp.path().join("media");
    fs::create_dir_all(&media).unwrap();

    let now = FAR_FUTURE;
    let mut config = capsule_core::sidecar::LibraryConfigCbor {
        schema_version: 1,
        library_name: "test".to_string(),
        last_opened_at: now,
        last_scrubbed_at: Some(now - 8 * 86400), // 8 days ago → overdue
        unknown: Vec::new(),
    };

    startup_scrub(tmp.path(), &mut config, now).unwrap();
    assert_eq!(config.last_scrubbed_at, Some(now));
}

/// `import_bytes` stages plaintext before it signs; a killed app used to leave it there for good.
#[test]
fn opening_removes_an_interrupted_imports_plaintext_and_no_other_staging() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("lib");
    drop(crate::library::init_library(&root, "T").unwrap());
    let staged = root.join(".library/staging/0190.jpg");
    let camera = root.join(".library/camera-staging/x100/DSCF0001.RAF.partial");
    for path in [&staged, &camera] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"plaintext").unwrap();
    }

    drop(crate::library::open_library(&root).unwrap());

    assert!(!staged.exists());
    assert!(
        camera.exists(),
        "a camera transfer resumes from its own staging"
    );
}

/// An original imported from `x.tmp` is `{id}.tmp`. It is older than any age floor, since a copy or a
/// rename keeps the photo and not the moment of the import.
#[test]
fn an_original_whose_ending_is_tmp_is_no_debris() {
    let tmp = TempDir::new().unwrap();
    let id = Uuid::now_v7().simple().to_string();
    let original = tmp.path().join(format!("{id}.tmp"));
    let left = tmp.path().join(format!("{id}.jpg.tmp"));
    let left_of_it = tmp.path().join(format!("{id}.tmp.tmp"));
    let foreign = tmp.path().join("notes.tmp");
    for path in [&original, &left, &left_of_it, &foreign] {
        fs::write(path, b"bytes").unwrap();
    }
    let future = SystemTime::UNIX_EPOCH + Duration::from_secs(FAR_FUTURE.unsigned_abs());
    scrub_unfinished_before(tmp.path(), future).unwrap();
    assert!(original.exists());
    assert!(foreign.exists(), "Capsule did not write it");
    assert!(!left.exists());
    assert!(!left_of_it.exists());
}

/// An original that somebody renamed to `{id}.png.tmp` has the name of a write that did not finish. It
/// stays while it is the only one, also when its folder has no record of the photo, and such a write
/// goes when the original is there or its bytes are others.
#[test]
fn a_lost_original_with_the_name_of_an_unfinished_write_stays() {
    let photo = b"\xFF\xD8\xFF the only one";
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(FAR_FUTURE.unsigned_abs());
    let lib = TempDir::new().unwrap();
    let mut ws = crate::lifecycle::fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let source = lib.path().join("photo.jpg");
    fs::write(&source, photo).unwrap();
    let id = ws.import_asset(album, &source).unwrap();
    let original = ws.original_path(&id).unwrap();
    drop(ws);
    let media = lib.path().join("media");
    let elsewhere = media.join("other");
    fs::create_dir(&elsewhere).unwrap();
    let name = format!("{}.png.tmp", id.simple());
    let scrub = || scrub_unfinished_before(&media, old).unwrap();

    for renamed in [original.with_file_name(&name), elsewhere.join(&name)] {
        fs::rename(&original, &renamed).unwrap();
        scrub();
        assert_eq!(fs::read(&renamed).unwrap(), photo);
        // Of the same size with other bytes, and cut short.
        for left in [b"\xFF\xD8\xFF the other on".as_slice(), b"\xFF\xD8"] {
            let half = renamed.with_file_name(format!("{}.jpg.tmp", id.simple()));
            fs::write(&half, left).unwrap();
            scrub();
            assert!(!half.exists());
        }
        fs::rename(&renamed, &original).unwrap();
        fs::write(&renamed, photo).unwrap();
        scrub();
        assert!(!renamed.exists() && original.exists());
    }
}
