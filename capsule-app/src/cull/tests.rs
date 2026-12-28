//! What a cull says it did when the library fails part way.

use capsule_library::lifecycle::CULL_BATCH;
use capsule_library::places::Languages;

use super::*;
use crate::testing::{Scratch, break_index, mend_index};

fn run(ws: &mut Workspace, request: &CullRequest) -> Result<CullSummary, CullError> {
    let languages = Languages::new(["en"]).expect("a language");
    let places = Places {
        finder: &(),
        languages: &languages,
    };
    apply(ws, request, places)
}

/// The counts of the error `request` stops with: flags written, flags to write, photos swept.
fn cut(ws: &mut Workspace, request: &CullRequest) -> (usize, usize, usize) {
    match run(ws, request) {
        Err(CullError::Cut {
            flagged,
            flags,
            swept,
            error: LifecycleError::Db(_),
        }) => (flagged, flags, swept),
        other => panic!("the index was written: {other:?}"),
    }
}

/// It stops in the first of its two batches, at the index. The flags of that batch are on disk all
/// the same, so they are counted, and the same request again writes only the rest.
#[test]
fn flags_that_failed_at_the_index_are_counted() {
    let scratch = Scratch::new();
    let (mut ws, mut ids) = scratch.with_photos(CULL_BATCH + 1);
    // Batches are filled in the order of the ids.
    ids.sort();
    let request = CullRequest {
        pick: ids.clone(),
        ..CullRequest::default()
    };
    break_index(&scratch, Some(ids[0]));
    assert_eq!(cut(&mut ws, &request), (CULL_BATCH, CULL_BATCH + 1, 0));

    mend_index(&scratch);
    drop(ws);
    let mut ws = scratch.open();
    assert_eq!(ws.assets_by_cull(CullFlag::Pick).len(), CULL_BATCH);
    let rest = run(&mut ws, &request).unwrap();
    assert_eq!((rest.flagged, rest.already), (1, CULL_BATCH));
}

/// As above, for the photos a sweep moved to the trash.
#[test]
fn photos_swept_before_the_index_failed_are_counted() {
    let scratch = Scratch::new();
    let (mut ws, mut ids) = scratch.with_photos(CULL_BATCH + 1);
    ids.sort();
    let flags = ids.iter().map(|id| (*id, CullFlag::Reject)).collect();
    ws.write_cull(&flags, |_| {}).unwrap();
    let request = CullRequest {
        sweep: true,
        ..CullRequest::default()
    };
    break_index(&scratch, Some(ids[0]));
    assert_eq!(cut(&mut ws, &request), (0, 0, CULL_BATCH));

    mend_index(&scratch);
    drop(ws);
    let mut ws = scratch.open();
    let trashed = ids.iter().filter(|id| ws.is_trashed(id)).count();
    assert_eq!(trashed, CULL_BATCH);
    let rest = run(&mut ws, &request).unwrap();
    assert_eq!(rest.swept, ids[CULL_BATCH..]);
}
