use tempfile::TempDir;

use super::*;

#[test]
fn sweep_deletes_cache_files_and_rows_but_not_canonical_media() {
    let dir = TempDir::new().unwrap();
    let db = DatabaseDriver::open_in_memory().unwrap();

    // A reclaimable thumbnail file and a canonical media file that must survive.
    let thumb = dir.path().join("index").join("thumb.jpg");
    let canonical = dir.path().join("original.jpg");
    fs::create_dir(dir.path().join("index")).unwrap();
    fs::write(&thumb, vec![0u8; 500]).unwrap();
    fs::write(&canonical, b"canonical bytes").unwrap();

    db.upsert_representation(&CachedRepresentationRow {
        uuid: "a".to_string(),
        tier: "thumbnail".to_string(),
        format: Some("jpg".to_string()),
        bytes: 500,
        path: thumb.to_string_lossy().into_owned(),
        last_accessed_at: 1,
        pinned: false,
        is_owned_original: false,
    })
    .unwrap();

    // Budget 0 → reclaim everything reclaimable.
    let report = cache_sweep(&db, dir.path(), 0).unwrap();
    assert_eq!(report.evicted.len(), 1);
    assert_eq!(report.bytes_reclaimed, 500);
    assert!(!thumb.exists(), "evicted cache file is deleted");
    assert!(canonical.exists(), "canonical media is untouched");
    assert!(
        db.eviction_candidates(0).unwrap().is_empty(),
        "the index row is removed"
    );
}

#[test]
fn sweep_missing_file_is_not_an_error() {
    let dir = TempDir::new().unwrap();
    let db = DatabaseDriver::open_in_memory().unwrap();
    db.upsert_representation(&CachedRepresentationRow {
        uuid: "gone".to_string(),
        tier: "preview".to_string(),
        format: None,
        bytes: 10,
        path: "/nonexistent/index/preview.bin".to_string(),
        last_accessed_at: 1,
        pinned: false,
        is_owned_original: false,
    })
    .unwrap();
    let report = cache_sweep(&db, dir.path(), 0).unwrap();
    assert_eq!(report.evicted.len(), 1);
    assert!(db.eviction_candidates(0).unwrap().is_empty());
}

/// A representation that cannot be deleted still takes its space, so it is neither counted nor
/// forgotten.
#[test]
fn a_representation_that_cannot_be_deleted_keeps_its_row() {
    let dir = TempDir::new().unwrap();
    // A directory: `remove_file` refuses it.
    let stuck = dir.path().join("index").join("stuck");
    fs::create_dir_all(&stuck).unwrap();
    let db = DatabaseDriver::open_in_memory().unwrap();
    db.upsert_representation(&CachedRepresentationRow {
        uuid: "stuck".to_string(),
        tier: "preview".to_string(),
        format: None,
        bytes: 10,
        path: stuck.to_string_lossy().into_owned(),
        last_accessed_at: 1,
        pinned: false,
        is_owned_original: false,
    })
    .unwrap();
    let report = cache_sweep(&db, dir.path(), 0).unwrap();
    assert_eq!(report, EvictionReport::default());
    assert_eq!(db.eviction_candidates(0).unwrap().len(), 1);
}

/// Rows name the place a library had when they were written. A copy sweeps its own files and
/// never the first library's, and a row that names nothing in a library is left alone.
#[test]
fn a_copied_library_sweeps_its_own_files_and_no_other() {
    let (first, copy) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let outside = first.path().join("photo.jpg");
    fs::write(&outside, b"not in a library tree").unwrap();
    let within = Path::new("media").join("2026").join("2026-01");
    for root in [&first, &copy] {
        fs::create_dir_all(root.path().join(&within)).unwrap();
        fs::write(root.path().join(&within).join("a.jpg"), b"photo").unwrap();
    }
    let db = DatabaseDriver::open_in_memory().unwrap();
    let climbing = first.path().join("index").join("..").join("photo.jpg");
    for (uuid, path) in [
        ("a", first.path().join(&within).join("a.jpg")),
        ("outside", outside.clone()),
        ("climbing", climbing),
    ] {
        db.upsert_representation(&CachedRepresentationRow {
            uuid: uuid.to_string(),
            tier: "original".to_string(),
            format: None,
            bytes: 5,
            path: path.to_string_lossy().into_owned(),
            last_accessed_at: 1,
            pinned: false,
            is_owned_original: false,
        })
        .unwrap();
    }

    let report = cache_sweep(&db, copy.path(), 0).unwrap();
    assert_eq!(report.bytes_reclaimed, 5);
    assert_eq!(report.evicted.len(), 1);
    assert!(!copy.path().join(&within).join("a.jpg").exists());
    assert!(first.path().join(&within).join("a.jpg").exists());
    assert!(outside.exists());
    assert_eq!(db.eviction_candidates(0).unwrap().len(), 2, "left alone");
}
