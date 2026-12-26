use capsule_core::exif::LeftOut;
use capsule_core::import::scan::ScanNote;
use capsule_library::import::{PlanCounts, StreamedOutcome};

use super::*;

/// What a streamed file carries and the library did not take is named and counted as without
/// `--stream`, and a second copy in the source names the file that stands for both.
#[test]
fn the_report_names_what_was_not_taken_and_a_second_copy() {
    let plan = ImportActionPlan {
        actions: vec![],
        counts: PlanCounts::default(),
        notes: vec![(
            "/src/b/1.jpg".into(),
            ScanNote::CopyOf("/src/a/1.jpg".into()),
        )],
        streaming_recommended: None,
        album: None,
    };
    let released = |path: &str, left_out| StreamedOutcome {
        asset_id: Some(Uuid::from_u128(1)),
        source_path: path.into(),
        state: StreamedState::Released,
        left_out,
    };
    let run = StreamingReport {
        outcomes: vec![
            released("/src/a/1.jpg", vec![LeftOut::Rating, LeftOut::Keyword]),
            released("/src/a/2.png", vec![LeftOut::Xmp]),
            released("/src/a/3.jpg", vec![]),
        ],
        halted: None,
    };
    let report = StreamImportReport::new(&plan, &run);
    let json = serde_json::to_value(&report).expect("the report serializes");
    let not_taken = |at: usize| json["outcomes"][at]["not_taken"].clone();
    assert_eq!(not_taken(0), serde_json::json!(["rating", "keyword"]));
    assert_eq!(not_taken(1), serde_json::json!(["xmp"]));
    assert_eq!(not_taken(2), serde_json::json!([]));
    assert_eq!(
        (&json["text_not_taken"], &json["xmp_not_read"]),
        (&1.into(), &1.into())
    );
    assert_eq!(
        json["outcomes"][3],
        serde_json::json!({
            "path": "/src/b/1.jpg",
            "status": "duplicate",
            "asset_id": null,
            "reason": "the same bytes as /src/a/1.jpg",
            "not_taken": [],
        })
    );
    assert_eq!(
        summary_line(&report),
        "Done: 3 imported and released, 0 kept on this device, 1 duplicate(s), 0 error(s). \
         1 with a caption, keyword or rating that was not all taken; their originals keep it. \
         1 with XMP metadata that was not read and may hold a caption, keywords or a rating; \
         their originals keep it."
    );
}

/// The files a run finished are in its report whatever happens to the sources it then looks at,
/// and the command still fails, naming why.
#[test]
fn a_failure_after_the_window_keeps_the_report() {
    let mut report = StreamImportReport {
        released: 3,
        ..StreamImportReport::default()
    };
    report.note_held_sources(Err(RemoteError::NotAuthenticated));
    assert_eq!(report.released, 3);
    assert!(report.moved_duplicates.is_none());
    let reason = report.failed_run_reason().expect("the command fails");
    assert!(reason.contains("were kept"), "{reason}");

    let mut clean = StreamImportReport::default();
    clean.note_held_sources(Ok(MoveReleaseSummary::default()));
    assert!(clean.moved_duplicates.is_some());
    assert_eq!(clean.failed_run_reason(), None);
}

/// What a run was to release and kept is work not done, whichever part of the run kept it.
#[test]
fn a_run_that_kept_what_it_was_to_release_is_not_a_success() {
    let moved = StreamImportReport {
        moved_duplicates: Some(MoveReleaseSummary {
            released: 2,
            kept: 1,
            ..MoveReleaseSummary::default()
        }),
        ..StreamImportReport::default()
    };
    let retained = StreamImportReport {
        released: 2,
        retained: 1,
        ..StreamImportReport::default()
    };
    let earlier = StreamImportReport {
        kept_earlier: 1,
        ..StreamImportReport::default()
    };
    for report in [moved, retained, earlier] {
        let reason = report.failed_run_reason().expect("the run fell short");
        assert!(reason.starts_with("1 "), "{reason}");
        assert!(reason.contains("again"), "{reason}");
    }
}
