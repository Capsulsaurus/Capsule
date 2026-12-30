use super::*;
use crate::left_behind::tests::{held, status};

/// The kept photo has the same file, so that of the copy goes to the trash with it. When it cannot, it
/// is named and the run is partial.
#[test]
fn a_file_that_does_not_go_with_a_removed_copy_makes_the_run_partial() {
    let mut held = held();
    let album = held.ws.default_album_id();
    let source = |name: &str| held.scratch.path().join(name);
    let keep = held.ws.import_asset(album, &source("a.arw")).unwrap();
    let options = capsule_library::lifecycle::SignedImportOptions {
        attached_to: Some(keep),
        ..Default::default()
    };
    let same = source("a.dop");
    held.ws.import_asset_with(album, &same, &options).unwrap();

    let merged = merge(&mut held.ws, keep, &[held.photo], None).unwrap();
    assert_eq!(merged.removed, [held.photo]);
    let left: Vec<Uuid> = merged
        .left_behind
        .iter()
        .map(|left| left.asset_id)
        .collect();
    assert_eq!(left, [held.file]);
    assert_eq!(status(&merged), 8);
}
