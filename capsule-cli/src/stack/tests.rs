use super::*;
use crate::left_behind::tests::{held, status};

/// A file that cannot go with its photo is named, and the run is partial. The same command again takes
/// it along once it can be written.
#[test]
fn a_file_that_does_not_go_with_its_photo_makes_the_run_partial() {
    let mut held = held();
    let (photo, ws) = ([held.photo], &mut held.ws);
    let trash = BulkVerb::Trash(None);
    let done = change(ws, &photo, trash, false, false).unwrap();
    assert_eq!((done.assets.len(), done.left_behind.len()), (1, 1));
    assert_eq!(done.left_behind[0].asset_id, held.file);
    assert_eq!(status(&done), 8);

    ws.hold_newer(vec![]);
    let again = change(ws, &photo, trash, false, false).unwrap();
    assert_eq!((again.assets.len(), again.left_behind.len()), (0, 0));
    assert_eq!(status(&again), 0);
    assert!(ws.is_trashed(&held.file));

    ws.hold_newer(vec![held.file]);
    let back = change(ws, &photo, BulkVerb::Restore, false, false).unwrap();
    assert!(back.left_behind[0].in_trash);
    assert_eq!(status(&back), 8);
}
