use capsule_core::domain::StackType;
use capsule_core::sidecar::{StackMembership, StackRole};
use tempfile::TempDir;

use super::*;
use crate::import::ImportRecords;
use crate::lifecycle::album::stack_doc_path;
use crate::lifecycle::{FAST_PARAMS, fast_workspace};

/// A library with an album of one photo, which was edited, and a stack with a label.
fn library(lib: &TempDir) -> (Workspace, Uuid, Uuid, Uuid) {
    let src = TempDir::new().unwrap();
    let file = src.path().join("photo.jpg");
    fs::write(&file, b"\xFF\xD8\xFF the original").unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let photo = ws.import_asset(album, &file).unwrap();
    ws.tag_add(&photo, "coast").unwrap();
    let stack = Uuid::now_v7();
    ws.set_stack_membership(
        &photo,
        Some(StackMembership {
            stack_id: stack,
            stack_type: StackType::Burst,
            role: StackRole::Primary,
            member_index: None,
            unknown: capsule_core::cbor::Unknown::default(),
        }),
    )
    .unwrap();
    ws.add_stack_label(stack, "burst").unwrap();
    (ws, album, photo, stack)
}

fn records_dir(lib: &TempDir) -> std::path::PathBuf {
    lib.path().join(".library").join("imports")
}

/// `import_asset` leaves no record, as an import by a phone's own code does, so only that is told.
#[test]
fn a_whole_library_has_lost_nothing_for_certain() {
    let lib = TempDir::new().unwrap();
    let (ws, _, photo, _) = library(&lib);
    let lost = ws.lost_records(&ImportRecords::of(ws.root()).read());
    assert_eq!(lost.certain(), 0);
    assert_eq!(
        lost,
        LostRecords {
            not_in_an_import_record: vec![photo],
            ..LostRecords::default()
        }
    );
}

#[test]
fn the_metadata_of_a_creation_that_is_gone_is_named_until_a_server_has_the_photo() {
    let lib = TempDir::new().unwrap();
    let (ws, _, photo, _) = library(&lib);
    fs::remove_file(ws.create_metadata_blob_path(&photo).unwrap()).unwrap();
    let ws = {
        drop(ws);
        Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap()
    };
    let lost = ws.lost_records(&ImportRecords::of(ws.root()).read());
    assert_eq!(lost.create_metadata, [photo]);
    assert_eq!(lost.certain(), 1);
}

#[test]
fn a_document_that_is_gone_is_told_by_the_versions_it_left() {
    let lib = TempDir::new().unwrap();
    let (ws, album, _, stack) = library(&lib);
    let document = album_doc_path(lib.path(), &album);
    fs::remove_file(&document).unwrap();
    fs::remove_file(stack_doc_path(lib.path(), &stack)).unwrap();
    let lost = ws.lost_records(&ImportRecords::of(ws.root()).read());
    assert_eq!(lost.album_documents, [album]);
    assert_eq!(lost.stack_documents, [stack]);
    assert_eq!(lost.albums_without_document, Vec::<Uuid>::new());

    // With the whole folder gone, only the photo in the album tells of it.
    fs::remove_dir_all(lib.path().join(".library/docs")).unwrap();
    let lost = ws.lost_records(&ImportRecords::of(ws.root()).read());
    assert_eq!(lost.albums_without_document, [album]);
    assert_eq!(lost.certain(), 0);
}

/// A record that cannot be read may name the photos, so none is said to be in no record.
#[test]
fn a_record_that_cannot_be_read_is_told_and_nothing_is_concluded() {
    let lib = TempDir::new().unwrap();
    let (ws, ..) = library(&lib);
    fs::create_dir_all(records_dir(&lib)).unwrap();
    let record = records_dir(&lib).join(format!("{}.jsonl", Uuid::now_v7()));
    fs::write(record, b"not a record\n").unwrap();
    let lost = ws.lost_records(&ImportRecords::of(ws.root()).read());
    assert_eq!(lost.not_in_an_import_record, Vec::<Uuid>::new());
    assert_eq!(lost.unread.len(), 1, "{lost:?}");
}

/// Metadata of a photo that never came in is told apart from files that may be the user's. That of a
/// photo the library knows of is not taken for a leftover, also when the photo's own files are gone.
#[test]
fn metadata_of_a_photo_that_never_came_in_is_no_stray() {
    let lib = TempDir::new().unwrap();
    let (ws, _, photo, _) = library(&lib);
    let kept = ws.create_metadata_blob_path(&photo).unwrap();
    let dir = kept.parent().unwrap();
    let leftover = Record::CreateMetadata.path_in(dir, &Uuid::now_v7());
    fs::write(&leftover, b"sealed").unwrap();
    let unknown = dir.join("notes.txt");
    fs::write(&unknown, b"mine").unwrap();
    let mut report = ws.check(false);
    assert_eq!(report.take_harmless_leftovers(), [leftover]);
    let strays: Vec<_> = report.strays.iter().map(|stray| &stray.path).collect();
    assert_eq!(strays, [&unknown]);

    drop(ws);
    for file in fs::read_dir(dir.parent().unwrap()).unwrap() {
        let path = file.unwrap().path();
        if path.is_file() {
            fs::remove_file(path).unwrap();
        }
    }
    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    let mut report = ws.check(false);
    assert!(!report.take_harmless_leftovers().contains(&kept));
    assert!(report.strays.iter().any(|stray| stray.path == kept));
}
