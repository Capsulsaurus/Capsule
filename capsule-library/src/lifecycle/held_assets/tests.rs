use std::fs;
use std::path::Path;

use tempfile::TempDir;

use crate::lifecycle::{FAST_PARAMS, Workspace, fast_workspace};
use crate::test_heap::held_after;

/// What a photo with one record may take in an open library, in bytes. Its two signatures, that of
/// its record and that of its sidecar, are 3.4 kB each, and the first is there twice.
const MOST: usize = 16_000;

/// How much a library of `count` photos holds once they are imported, and once it is opened again.
fn held(count: usize) -> (usize, usize) {
    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let file = |n: usize| src.path().join(format!("photo-{n}.jpg"));
    for n in 0..count {
        let bytes = [b"\xFF\xD8\xFF".as_slice(), format!("photo {n}").as_bytes()].concat();
        fs::write(file(n), bytes).unwrap();
    }
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let ((), imported) = held_after(|| {
        for n in 0..count {
            ws.import_asset(album, &file(n)).unwrap();
        }
        // What is gathered for the copy of the records does not grow with the library.
        ws.record_copy().write_out();
    });
    drop(ws);
    let open = |root: &Path| Workspace::open(root, b"passphrase", FAST_PARAMS).unwrap();
    let (ws, opened) = held_after(|| open(lib.path()));
    assert_eq!(ws.assets.len(), count);
    (imported, opened)
}

/// Memory grows with each photo by a bounded amount, whether an import adds it or an open finds it.
#[test]
fn a_photo_takes_little_memory() {
    let (few, many) = (held(8), held(48));
    let each = |few: usize, many: usize| (many - few) / 40;
    let (imported, opened) = (each(few.0, many.0), each(few.1, many.1));
    println!("bytes for a photo: {imported} imported, {opened} opened");
    assert!(imported < MOST, "{imported} bytes for each photo imported");
    assert!(opened < MOST, "{opened} bytes for each photo opened");
}
