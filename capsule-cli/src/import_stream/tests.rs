use capsule_core::exif::LeftOut;
use capsule_core::import::scan::ScanNote;
use capsule_library::import::{JoinKind, NotJoined, PlanCounts, StreamedOutcome};

use super::*;

/// What a streamed file carries and the library did not take is named and counted as without
/// `--stream`.
#[test]
fn the_report_names_what_was_not_taken() {
    let plan = ImportActionPlan {
        actions: vec![],
        counts: PlanCounts::default(),
        notes: vec![],
        unfit: vec![],
        suspects: std::collections::BTreeMap::new(),
        lost: Default::default(),
        looked: std::collections::HashMap::new(),
        seen: std::collections::HashMap::new(),
        streaming_recommended: None,
        album: None,
        roots: vec![],
        unread: std::collections::BTreeMap::new(),
    };
    let released = |path: &str, left_out, source| StreamedOutcome {
        asset_id: Some(Uuid::from_u128(1)),
        source_path: path.into(),
        state: StreamedState::Released,
        left_out,
        capture_source: Some(source),
        attributes: Vec::new(),
    };
    let mut run = StreamingReport {
        damaged: std::collections::BTreeMap::new(),
        not_checked: std::collections::BTreeMap::new(),
        outcomes: vec![
            released(
                "/src/a/1.jpg",
                vec![LeftOut::Rating, LeftOut::Keyword],
                CaptureSource::Embedded,
            ),
            released(
                "/src/a/2.png",
                vec![LeftOut::Xmp],
                CaptureSource::Filesystem,
            ),
            released("/src/a/3.jpg", vec![], CaptureSource::ImportClock),
        ],
        halted: None,
        not_joined: Vec::new(),
        nothing_read: false,
        lost_before: 0,
        ..StreamingReport::default()
    };
    run.outcomes[0].attributes = vec!["user.xdg.tags".to_owned()];
    let report = StreamImportReport::new(&plan, &run);
    let json = serde_json::to_value(&report).expect("the report serializes");
    assert_eq!(json["attributes_not_taken"], 1);
    assert_eq!(
        json["outcomes"][0]["attributes_not_taken"],
        serde_json::json!(["user.xdg.tags"])
    );
    assert!(
        summary_lines(&report)
            .join("\n")
            .contains("1 has extended attributes")
    );
    let not_taken = |at: usize| json["outcomes"][at]["not_taken"].clone();
    assert_eq!(not_taken(0), serde_json::json!(["rating", "keyword"]));
    assert_eq!(not_taken(1), serde_json::json!(["xmp"]));
    assert_eq!(not_taken(2), serde_json::json!([]));
    assert_eq!(
        (&json["text_not_taken"], &json["xmp_not_read"]),
        (&1.into(), &1.into())
    );
    assert_eq!(
        summary_lines(&report).join("\n"),
        "Done:\n  3 files were imported, uploaded and released from this device\nNeeds attention:\n  \
         1 has a caption, keyword, rating or place that was not all taken; its original or its export keeps it\n  \
         1 has XMP metadata that was not read and may hold a caption, keywords or a rating; its original \
         keeps it\n  \
         1 has extended attributes, such as a file manager's tags, that the library does not have; \
         '--json' names them\n  \
         1 does not say when it was taken and is dated by its file; 'capsule repair capture-time' lists it\n  \
         1 has no usable date and got the time of the import; 'capsule repair capture-time' lists it"
    );
    assert_eq!(json["outcomes"][1]["capture_source"], "filesystem");
    assert_eq!(
        (&json["dated_by_filesystem"], &json["undated"]),
        (&1.into(), &1.into())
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

/// A copy of a file the window imported is a duplicate that names the asset, and with `--move`
/// its source goes to the release gate like those the library held before.
#[test]
fn a_copy_of_a_streamed_file_names_its_asset() {
    let plan = ImportActionPlan {
        actions: vec![],
        counts: PlanCounts::default(),
        notes: vec![],
        unfit: vec![],
        suspects: std::collections::BTreeMap::new(),
        lost: Default::default(),
        looked: std::collections::HashMap::new(),
        seen: std::collections::HashMap::new(),
        streaming_recommended: None,
        album: None,
        roots: vec![],
        unread: std::collections::BTreeMap::new(),
    };
    let asset = Uuid::from_u128(1);
    let outcome = |path: &str, state| StreamedOutcome {
        asset_id: Some(asset),
        source_path: path.into(),
        state,
        left_out: vec![],
        capture_source: None,
        attributes: Vec::new(),
    };
    let run = StreamingReport {
        damaged: std::collections::BTreeMap::new(),
        not_checked: std::collections::BTreeMap::new(),
        outcomes: vec![
            outcome("/src/a.jpg", StreamedState::Released),
            outcome("/src/b.jpg", StreamedState::Duplicate),
            outcome("/src/c.jpg", StreamedState::DuplicateInTrash),
        ],
        halted: None,
        not_joined: Vec::new(),
        nothing_read: false,
        lost_before: 0,
        ..StreamingReport::default()
    };
    let report = StreamImportReport::new(&plan, &run);
    assert_eq!((report.released, report.duplicates), (1, 1));
    assert_eq!(report.duplicates_in_trash, 1);
    assert_eq!(report.outcomes[2].reason.as_deref(), Some(IN_TRASH));
    let said = summary_lines(&report).join("\n");
    assert!(
        said.contains("1 has its copy in the library's trash") && said.contains("/src/c.jpg"),
        "{said}"
    );
    let copy = &report.outcomes[1];
    assert_eq!(copy.path, "/src/b.jpg");
    assert_eq!(copy.status, StreamFileStatus::Duplicate);
    assert_eq!(copy.asset_id, Some(asset.to_string()));

    let held = held_move_sources(&run);
    let held: Vec<_> = held
        .iter()
        .map(|h| (h.source.clone(), h.asset_id))
        .collect();
    assert_eq!(held, [("/src/b.jpg".into(), asset)], "none in the trash");
}

/// What is set aside on purpose is named and counted, and is no failure.
#[test]
fn an_excluded_file_and_a_link_are_reported_and_are_no_failure() {
    let plan = ImportActionPlan {
        actions: vec![],
        counts: PlanCounts::default(),
        notes: vec![
            ("/src/a.mov".into(), ScanNote::Excluded),
            ("/src/link".into(), ScanNote::LinkedFolder),
        ],
        unfit: vec![],
        suspects: std::collections::BTreeMap::new(),
        lost: Default::default(),
        looked: std::collections::HashMap::new(),
        seen: std::collections::HashMap::new(),
        streaming_recommended: None,
        album: None,
        roots: vec![],
        unread: std::collections::BTreeMap::new(),
    };
    let report = StreamImportReport::new(&plan, &StreamingReport::default());
    let statuses: Vec<_> = report.outcomes.iter().map(|o| o.status).collect();
    assert_eq!(
        statuses,
        [
            StreamFileStatus::Excluded,
            StreamFileStatus::LinkNotFollowed
        ]
    );
    assert_eq!((report.excluded, report.links_not_followed), (1, 1));
    assert_eq!((report.errors, report.failed_run_reason()), (0, None));
    assert!(
        summary_lines(&report)
            .join("\n")
            .contains("1 was left out by --exclude\nNeeds attention:\n  1 link to a folder")
    );
}

/// Issue #2106, with `--stream`.
#[test]
fn an_empty_file_is_not_streamed_and_makes_the_run_partial() {
    let empty = |path: &str, why| StreamedOutcome {
        asset_id: None,
        source_path: path.into(),
        state: StreamedState::Empty(why),
        left_out: vec![],
        capture_source: None,
        attributes: Vec::new(),
    };
    let run = StreamingReport {
        damaged: std::collections::BTreeMap::new(),
        outcomes: vec![
            empty("/src/a.jpg", EmptyFile::NoBytes),
            empty("/src/a.xmp", EmptyFile::Beside("/src/a.jpg".into())),
        ],
        ..StreamingReport::default()
    };
    let plan = ImportActionPlan {
        actions: vec![],
        counts: PlanCounts::default(),
        notes: vec![],
        unfit: vec![],
        suspects: std::collections::BTreeMap::new(),
        lost: Default::default(),
        looked: std::collections::HashMap::new(),
        seen: std::collections::HashMap::new(),
        streaming_recommended: None,
        album: None,
        roots: vec![],
        unread: std::collections::BTreeMap::new(),
    };
    let report = StreamImportReport::new(&plan, &run);
    assert_eq!(
        (report.empty, report.beside_empty, report.errors),
        (1, 1, 0)
    );
    assert_eq!(report.outcomes[0].status, StreamFileStatus::Empty);
    assert_eq!(report.outcomes[1].status, StreamFileStatus::BesideEmpty);
    let told = report.failed_run_reason().expect("it is partial");
    assert!(told.contains("1 file(s) are empty"), "{told}");
}

/// As without `--stream`, a file that is not with the photo beside it makes the run partial.
#[test]
fn a_streamed_file_that_is_not_with_its_photo_makes_the_run_partial() {
    let run = StreamingReport {
        damaged: std::collections::BTreeMap::new(),
        not_joined: vec![NotJoined {
            path: "/src/a.arw".into(),
            asset_id: Uuid::from_u128(9),
            kind: JoinKind::Stack,
            reason: "the disk said no".to_owned(),
        }],
        ..StreamingReport::default()
    };
    let plan = ImportActionPlan {
        actions: vec![],
        counts: PlanCounts::default(),
        notes: vec![],
        unfit: vec![],
        suspects: std::collections::BTreeMap::new(),
        lost: Default::default(),
        looked: std::collections::HashMap::new(),
        seen: std::collections::HashMap::new(),
        streaming_recommended: None,
        album: None,
        roots: vec![],
        unread: std::collections::BTreeMap::new(),
    };
    let report = StreamImportReport::new(&plan, &run);
    let told = report.failed_run_reason().expect("it is partial");
    assert!(told.contains("shown by themselves"), "{told}");
    assert!(
        summary_lines(&report)
            .join("\n")
            .contains(told.trim_end_matches('.'))
    );
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["not_joined"][0]["kind"], "stack");
    assert_eq!(json["not_joined"][0]["path"], "/src/a.arw");
}
