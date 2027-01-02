use std::path::PathBuf;

use capsule_core::exif::LeftOut;
use capsule_library::import::{
    EmptyFile, ImportExecutionSummary, ImportOutcome, ImportStop, JoinKind, NotJoined, PlanCounts,
    SourceGone,
};
use capsule_library::library::LibraryGone;
use capsule_library::lifecycle::{DerivativeStatus, StrandedOriginal};
use uuid::Uuid;

use super::*;
use crate::failure::Kind;
use crate::output::Report as _;

fn imported(
    name: &str,
    derivatives: DerivativeStatus,
    deferred_formats: u32,
) -> (PathBuf, ImportOutcome) {
    (
        PathBuf::from(name),
        ImportOutcome::Imported {
            asset_id: Uuid::from_u128(name.len() as u128),
            derivatives,
            deferred_formats,
            preview_to_make: false,
            pictures_not_written: None,
            not_decoded: None,
            left_out: Vec::new(),
            capture_source: Some(CaptureSource::Embedded),
            attributes: Vec::new(),
        },
    )
}

/// The summary of a run that came to its end.
fn ran(outcomes: Vec<(PathBuf, ImportOutcome)>) -> ImportExecutionSummary {
    ImportExecutionSummary {
        outcomes,
        decided: PlanCounts {
            to_import: 5,
            duplicates: 1,
            errors: 0,
            total_size: 1234,
            lost_before: 0,
        },
        ..ImportExecutionSummary::default()
    }
}

fn summary_line(report: &ImportReport) -> String {
    summary_lines(report).join("\n")
}

/// What lets a stranded original go back is said of what is there now: its place is taken, or the
/// folder it was in is gone. The run is no success until it is back.
#[test]
fn the_report_names_an_original_that_an_earlier_run_stranded() {
    let dir = tempfile::tempdir().expect("a folder");
    let stranded = |source: PathBuf| StrandedOriginal {
        source,
        library: PathBuf::from("/library/media/a.jpg"),
        why: "no".to_owned(),
    };
    let taken = stranded(dir.path().join("a.jpg"));
    let gone = stranded(dir.path().join("trip/b.jpg"));
    let report = ImportReport::new(0, 0, &ran(Vec::new())).with_stranded(&[taken, gone]);
    let [taken, gone] = &report.stranded[..] else {
        panic!("{:?}", report.stranded);
    };
    assert!(taken.error.contains("Free its old place"), "{taken:?}");
    assert!(gone.error.contains("Create the folder"), "{gone:?}");
    assert!(!gone.error.contains("Free its old place"), "{gone:?}");
    let undone = report.left_undone().expect("it is not done");
    assert!(undone.contains("2 original(s)"), "{undone}");
    assert!(summary_line(&report).contains("2 original(s)"));
}

/// A preview that was left for later is counted, named by file, and said with the command for it.
#[test]
fn the_report_names_the_photos_without_a_preview_yet() {
    let (path, mut outcome) = imported("/src/photo.jpg", DerivativeStatus::Decoded, 0);
    if let ImportOutcome::Imported {
        preview_to_make, ..
    } = &mut outcome
    {
        *preview_to_make = true;
    }
    let small = imported("/src/small.jpg", DerivativeStatus::Decoded, 0);
    let summary = ran(vec![(path, outcome), small]);
    let report = ImportReport::new(2, 2, &summary);
    assert_eq!(report.previews_to_make, 1);
    let named: Vec<bool> = report.outcomes.iter().map(|o| o.preview_to_make).collect();
    assert_eq!(named, [true, false]);
    assert!(
        summary_line(&report)
            .contains("1 has a thumbnail and no preview yet; 'capsule library previews' makes it")
    );
}

/// Pictures that could not be written are counted once, named by file with the reason, and said with
/// the command that makes them. The photo is imported all the same.
#[test]
fn the_report_names_the_photos_whose_pictures_could_not_be_written() {
    let (path, mut outcome) = imported("/src/photo.jpg", DerivativeStatus::Decoded, 0);
    if let ImportOutcome::Imported {
        preview_to_make,
        pictures_not_written,
        ..
    } = &mut outcome
    {
        *preview_to_make = true;
        *pictures_not_written = Some("write a: No space left on device".to_owned());
    }
    let report = ImportReport::new(1, 1, &ran(vec![(path, outcome)]));
    assert_eq!((report.imported, report.errors), (1, 0));
    assert_eq!(
        (report.previews_to_make, report.pictures_not_written),
        (1, 1)
    );
    let file = serde_json::to_value(&report.outcomes[0]).unwrap();
    assert_eq!(file["derivatives"], "not_written");
    assert_eq!(
        file["pictures_not_written"],
        "write a: No space left on device"
    );
    let line = summary_line(&report);
    assert!(
        line.contains("1 was imported whole, but its thumbnail or preview could not be written")
    );
    assert!(line.contains("'capsule library previews' makes it"));
    assert!(!line.contains("no preview yet"), "{line}");
}

/// What a file says of itself and the library did not take is counted, named by file, and said.
#[test]
fn the_report_names_the_embedded_text_that_was_not_taken() {
    let (path, mut outcome) = imported("/src/photo.jpg", DerivativeStatus::Decoded, 0);
    if let ImportOutcome::Imported { left_out, .. } = &mut outcome {
        *left_out = vec![LeftOut::Rating, LeftOut::Keyword, LeftOut::Keyword];
    }
    let plain = imported("/src/plain.jpg", DerivativeStatus::Decoded, 0);
    let outcomes = vec![(path, outcome), plain];
    let report = ImportReport::new(2, 2, &ran(outcomes));

    let json = serde_json::to_value(&report).expect("the report serializes");
    assert_eq!(json["text_not_taken"], 1);
    assert_eq!(json["xmp_not_read"], 0);
    assert_eq!(
        json["outcomes"][0]["not_taken"],
        serde_json::json!(["rating", "keyword", "keyword"])
    );
    assert_eq!(json["outcomes"][1]["not_taken"], serde_json::json!([]));
    assert_eq!(
        summary_line(&report),
        "Done:\n  2 files were imported\nNeeds attention:\n  1 has a caption, keyword, rating \
         or place that was not all taken; its original or its export keeps it"
    );
}

/// What a file system keeps beside a file and the library's copy lacks is counted, named by file,
/// and said.
#[test]
fn the_report_names_the_attributes_that_were_not_taken() {
    let (path, mut outcome) = imported("/src/photo.jpg", DerivativeStatus::Decoded, 0);
    if let ImportOutcome::Imported { attributes, .. } = &mut outcome {
        *attributes = vec!["user.baloo.rating".to_owned(), "user.xdg.tags".to_owned()];
    }
    let plain = imported("/src/plain.jpg", DerivativeStatus::Decoded, 0);
    let report = ImportReport::new(2, 2, &ran(vec![(path, outcome), plain]));

    let json = serde_json::to_value(&report).expect("the report serializes");
    assert_eq!(json["attributes_not_taken"], 1);
    assert_eq!(
        json["outcomes"][0]["attributes_not_taken"],
        serde_json::json!(["user.baloo.rating", "user.xdg.tags"])
    );
    assert_eq!(
        json["outcomes"][1]["attributes_not_taken"],
        serde_json::json!([])
    );
    assert_eq!(
        summary_line(&report),
        "Done:\n  2 files were imported\nNeeds attention:\n  1 has extended attributes, such as a \
         file manager's tags, that the library does not have; '--json' names them"
    );
}

/// A date that only stands in for a capture time is counted, named by file, and said with the
/// command that lists them later. Files attached to a photo are not.
#[test]
fn the_report_names_the_files_that_do_not_say_when_they_were_taken() {
    let from = |name: &str, source: Option<CaptureSource>| {
        let (path, mut outcome) = imported(name, DerivativeStatus::Decoded, 0);
        if let ImportOutcome::Imported { capture_source, .. } = &mut outcome {
            *capture_source = source;
        }
        (path, outcome)
    };
    let report = ImportReport::new(
        6,
        6,
        &ran(vec![
            from("/src/1.jpg", Some(CaptureSource::Embedded)),
            from("/src/2.jpg", Some(CaptureSource::Exporter)),
            from("/src/3.jpg", Some(CaptureSource::Filesystem)),
            from("/src/4.jpg", Some(CaptureSource::Filesystem)),
            from("/src/5.jpg", Some(CaptureSource::ImportClock)),
            from("/src/6.xmp", None),
        ]),
    );
    let json = serde_json::to_value(&report).expect("the report serializes");
    assert_eq!(
        (&json["dated_by_filesystem"], &json["undated"]),
        (&2.into(), &1.into())
    );
    let sources = json["outcomes"].as_array().expect("outcomes").iter();
    let sources: Vec<_> = sources
        .map(|line| line["capture_source"].as_str())
        .collect();
    assert_eq!(
        sources,
        [
            Some("embedded"),
            Some("exporter"),
            Some("filesystem"),
            Some("filesystem"),
            Some("import_clock"),
            None
        ]
    );
    assert_eq!(
        summary_line(&report),
        "Done:\n  6 files were imported\nNeeds attention:\n  \
         2 do not say when they were taken and are dated by their file; 'capsule repair capture-time' lists them\n  \
         1 has no usable date and got the time of the import; 'capsule repair capture-time' lists it"
    );
}

/// Nobody knows what is in a packet that was not read, so it is not said to hold a caption.
#[test]
fn a_packet_that_was_not_read_is_counted_apart() {
    let (path, mut outcome) = imported("/src/screenshot.png", DerivativeStatus::Decoded, 0);
    if let ImportOutcome::Imported { left_out, .. } = &mut outcome {
        *left_out = vec![LeftOut::Xmp];
    }
    let outcomes = vec![(path, outcome)];
    let report = ImportReport::new(1, 1, &ran(outcomes));
    assert_eq!((report.text_not_taken, report.xmp_not_read), (0, 1));
    assert_eq!(report.outcomes[0].not_taken, ["xmp"]);
    assert_eq!(
        summary_line(&report),
        "Done:\n  1 file was imported\nNeeds attention:\n  1 has XMP metadata that was not read and \
         may hold a caption, keywords or a rating; its original keeps it"
    );
}

/// A second copy in the source has no asset of its own, and names the file it is a copy of.
#[test]
fn a_second_copy_is_a_duplicate_that_names_the_first() {
    let copy = ImportOutcome::CopySkipped {
        of: PathBuf::from("/src/part1/a.jpg"),
    };
    let outcomes = vec![(PathBuf::from("/src/part2/a.jpg"), copy)];
    let report = ImportReport::new(1, 2, &ran(outcomes));
    assert_eq!((report.duplicates, report.errors), (1, 0));
    let json = serde_json::to_value(&report.outcomes[0]).expect("the line serializes");
    assert_eq!(json["path"], "/src/part2/a.jpg");
    assert_eq!(json["status"], "duplicate");
    assert_eq!(json["asset_id"], serde_json::Value::Null);
    assert_eq!(json["error"], "the same bytes as /src/part1/a.jpg");
}

fn summary() -> ImportExecutionSummary {
    ran(vec![
        imported("/src/photo.jpg", DerivativeStatus::Decoded, 2),
        imported("/src/iphone.heic", DerivativeStatus::DeferredNoCodec, 0),
        imported("/src/clip.mp4", DerivativeStatus::DeferredNoCodec, 0),
        imported("/src/broken.jpg", DerivativeStatus::DecodeFailed, 0),
        imported("/src/scan.pdf", DerivativeStatus::NotAKnownStill, 0),
        (
            PathBuf::from("/src/again.jpg"),
            ImportOutcome::DuplicateSkipped {
                existing_uuid: Uuid::from_u128(7).to_string(),
            },
        ),
        (
            PathBuf::from("/src/locked"),
            ImportOutcome::PermissionDenied("permission denied".to_owned()),
        ),
    ])
}

#[test]
fn the_report_counts_every_reason_an_original_has_no_derivatives() {
    let report = ImportReport::new(7, 7, &summary());

    assert_eq!(report.imported, 5);
    assert_eq!(report.duplicates, 1);
    assert_eq!(report.errors, 1);
    assert_eq!(report.derivatives_deferred, 2, "the HEIC and the video");
    assert_eq!(report.derivatives_decode_failed, 1);
    assert_eq!(report.formats_deferred, 2);
    assert_eq!(report.planned, 5);
    assert_eq!(report.planned_bytes, 1234);
    assert_eq!(report.outcomes.len(), 7);

    // Sorted by path, whatever order the run produced them in.
    let lines: Vec<(&str, FileImportStatus, Option<DerivativeReport>)> = report
        .outcomes
        .iter()
        .map(|o| (o.path.as_str(), o.status, o.derivatives))
        .collect();
    assert_eq!(
        lines,
        [
            ("/src/again.jpg", FileImportStatus::Duplicate, None),
            (
                "/src/broken.jpg",
                FileImportStatus::Imported,
                Some(DerivativeReport::DecodeFailed)
            ),
            (
                "/src/clip.mp4",
                FileImportStatus::Imported,
                Some(DerivativeReport::Deferred)
            ),
            (
                "/src/iphone.heic",
                FileImportStatus::Imported,
                Some(DerivativeReport::Deferred)
            ),
            ("/src/locked", FileImportStatus::Failed, None),
            (
                "/src/photo.jpg",
                FileImportStatus::Imported,
                Some(DerivativeReport::Generated)
            ),
            (
                "/src/scan.pdf",
                FileImportStatus::Imported,
                Some(DerivativeReport::NotApplicable)
            ),
        ]
    );
    assert_eq!(
        report.outcomes[0].asset_id.as_deref(),
        Some(Uuid::from_u128(7).to_string().as_str()),
        "a duplicate names the asset that already holds it"
    );
    assert_eq!(
        report.outcomes[4].error.as_deref(),
        Some("permission denied")
    );
    assert_eq!(report.outcomes[5].deferred_formats, 2);
}

/// A picture that was not read is named with the reason, which may be its size and no damage.
#[test]
fn the_report_says_why_a_picture_was_not_read() {
    let why = "the picture has 257 megapixels, and Capsule reads at most 256 here";
    let (path, mut outcome) = imported("/src/wall.jpg", DerivativeStatus::DecodeFailed, 0);
    if let ImportOutcome::Imported { not_decoded, .. } = &mut outcome {
        *not_decoded = Some(why.to_owned());
    }
    let report = ImportReport::new(1, 1, &ran(vec![(path, outcome)]));
    let file = serde_json::to_value(&report.outcomes[0]).unwrap();
    assert_eq!(file["not_decoded"], why);
    let line = summary_line(&report);
    assert!(line.contains(&format!("/src/wall.jpg ({why})")), "{line}");
}

#[test]
fn the_json_shape_names_each_status_in_snake_case() {
    let report = ImportReport::new(7, 7, &summary());
    let json = serde_json::to_value(&report).expect("the report serializes");

    assert_eq!(json["derivatives_deferred"], 2);
    assert_eq!(json["outcomes"][0]["status"], "duplicate");
    assert_eq!(json["outcomes"][1]["derivatives"], "decode_failed");
    assert_eq!(json["outcomes"][2]["status"], "imported");
    assert_eq!(json["outcomes"][2]["derivatives"], "deferred");
    assert_eq!(json["outcomes"][4]["status"], "failed");
    assert_eq!(json["outcomes"][5]["derivatives"], "generated");
    assert_eq!(json["outcomes"][6]["derivatives"], "not_applicable");
}

#[test]
fn the_summary_line_names_deferred_and_failed_derivatives() {
    let report = ImportReport::new(7, 7, &summary());
    assert_eq!(
        summary_line(&report),
        "Done:\n  5 files were imported\n  1 is a byte-for-byte copy of a file in the library or earlier in \
         this import, and stays where it is\n  2 have no previews, because nothing here reads their format\n  \
         1 is in no format that Capsule recognises, so it is kept as it is and has no preview\n\
         Needs attention:\n  1 could not be read or imported\n      /src/locked\n  1 in a supported format did not decode; its original is kept\n      /src/broken.jpg"
    );

    let clean = ImportReport::new(
        1,
        1,
        &ran(vec![imported(
            "/src/photo.jpg",
            DerivativeStatus::Decoded,
            2,
        )]),
    );
    assert_eq!(
        summary_line(&clean),
        "Done:\n  1 file was imported\nNothing needs attention."
    );
    assert_eq!(clean.left_undone(), None);
}

/// A phone puts a `.nomedia` in many folders. It is listed, and a run is not partial for it.
#[test]
fn an_empty_file_that_is_no_photo_is_nothing_to_look_at() {
    let nomedia = ImportOutcome::Empty(EmptyFile::OtherNoBytes);
    let summary = ran(vec![
        imported("/src/photo.jpg", DerivativeStatus::Decoded, 0),
        ("/src/.nomedia".into(), nomedia),
    ]);
    let report = ImportReport::new(2, 2, &summary);
    assert_eq!((report.empty, report.other_empty), (0, 1));
    assert_eq!(report.left_undone(), None);
    let said = summary_line(&report);
    assert!(
        said.contains("  1 is empty (0 bytes) and by its name no photo"),
        "{said}"
    );
    assert!(said.ends_with("Nothing needs attention."), "{said}");
    let line = &serde_json::to_value(&report).unwrap()["outcomes"][0];
    assert_eq!(line["status"], "other_empty");
}

/// Issue #2106: a file that a failed copy left is no duplicate and no success, and has a status of its
/// own.
#[test]
fn an_empty_file_is_counted_and_listed_as_that() {
    let empty = |name: &str, why| (PathBuf::from(name), ImportOutcome::Empty(why));
    let summary = ran(vec![
        imported("/src/photo.jpg", DerivativeStatus::Decoded, 0),
        empty("/src/a.heic", EmptyFile::NoBytes),
        empty("/src/a.xmp", EmptyFile::Beside("/src/a.heic".into())),
        empty("/src/b.mp4", EmptyFile::OnlyZeros(9)),
    ]);
    let report = ImportReport::new(3, 4, &summary);
    assert_eq!(
        (report.empty, report.beside_empty, report.other_empty),
        (2, 1, 0)
    );
    assert_eq!((report.duplicates, report.errors), (0, 0));
    let json = serde_json::to_value(&report).expect("the report serializes");
    let line = |at: usize| {
        let line = &json["outcomes"][at];
        (
            line["status"].as_str().unwrap(),
            line["error"].as_str().unwrap(),
        )
    };
    assert_eq!(
        line(0),
        ("empty", "empty (0 bytes), probably a failed copy")
    );
    assert_eq!(
        line(1),
        (
            "beside_empty",
            "it belongs to /src/a.heic, which is empty, and stays beside it"
        )
    );
    assert_eq!(
        line(2),
        (
            "empty",
            "all of its 9 bytes are zero, probably a failed copy"
        )
    );
    let said = summary_line(&report);
    let (_, attention) = said
        .split_once("Needs attention:")
        .expect("it needs a look");
    assert!(
        attention.contains("2 are empty (0 bytes, or only zero bytes)"),
        "{said}"
    );
    assert!(attention.contains("1 belongs to an empty file"), "{said}");
    let failure = report.shortfall().expect("it is partial");
    assert_eq!(failure.kind, Kind::Partial);
    assert!(
        failure.message.contains("2 file(s) are empty"),
        "{}",
        failure.message
    );
}

/// A dead disk that nothing was read of cannot be known as one. The run says what it may be.
#[test]
fn a_run_that_could_read_nothing_says_so() {
    let mut run = summary();
    for (nothing_read, said) in [(false, false), (true, true)] {
        run.nothing_read = nothing_read;
        let report = ImportReport::new(7, 7, &run);
        let undone = report.left_undone().expect("a file failed");
        assert_eq!(undone.contains("Nothing could be read"), said, "{undone}");
    }
}

/// A run that did not come to its last file says why, how much is left and what to do, and is not a
/// success even when no file failed.
#[test]
fn a_run_that_stopped_says_why_and_how_to_go_on() {
    let stopped = |stopped| ImportExecutionSummary {
        outcomes: vec![imported("/mnt/photo.jpg", DerivativeStatus::Decoded, 0)],
        stopped: Some(stopped),
        not_reached: 4,
        ..ImportExecutionSummary::default()
    };
    let gone = ImportStop::SourceGone(SourceGone(
        PathBuf::from("/mnt"),
        Some(PathBuf::from("/mnt/bad.jpg")),
    ));
    let library = ImportStop::LibraryGone(LibraryGone(PathBuf::from("/usb")));
    let full = ImportStop::NoSpace(NotEnoughSpace {
        needed: 3 << 20,
        available: 1 << 20,
        no_more_files: false,
    });
    let refused = ImportStop::NoSpace(NotEnoughSpace {
        needed: 6 << 30,
        available: 5 << 30,
        no_more_files: true,
    });
    for (stop, kind, said) in [
        (
            refused,
            "no_space",
            "takes no more files, although it shows 5 GiB",
        ),
        (full, "no_space", "needs 3 MiB and the library's volume has"),
        (ImportStop::Cancelled, "cancelled", "4 file(s) to go"),
        (gone, "source_gone", "/mnt is no longer there"),
        (library, "library_gone", "/usb can no longer be read"),
    ] {
        let report = ImportReport::new(5, 5, &stopped(stop));
        let json = serde_json::to_value(&report).expect("the report serializes");
        assert_eq!(json["stopped"]["kind"], kind);
        assert_eq!(json["not_reached"], 4);
        let undone = report.left_undone().expect("it is not done");
        assert!(undone.contains(said), "{undone}");
        assert!(undone.contains("run the same command again"), "{undone}");
        if kind == "source_gone" {
            assert_eq!(json["stopped"]["file"], "/mnt/bad.jpg");
            assert!(undone.contains("at or near /mnt/bad.jpg") && undone.contains("--exclude"));
        }
        let line = summary_line(&report);
        assert!(line.contains("Stopped with 4 file(s) to go"), "{line}");
    }
}

/// A file that is in the library, but not with the photo beside it, makes the run partial and is named
/// with what to do, in each form of the report.
#[test]
fn a_file_that_is_not_with_its_photo_makes_the_run_partial() {
    let mut summary = summary();
    summary.outcomes.pop();
    let whole = ImportReport::new(6, 6, &summary);
    assert!(whole.shortfall().is_none(), "{:?}", whole.left_undone());
    summary.not_joined.push(NotJoined {
        path: "/src/a.dop".into(),
        asset_id: Uuid::from_u128(9),
        kind: JoinKind::Photo,
        reason: "the disk said no".to_owned(),
    });
    let report = ImportReport::new(6, 6, &summary);
    let failure = report.shortfall().expect("it is partial");
    assert_eq!(failure.kind, Kind::Partial);
    let told = report.left_undone().unwrap();
    assert!(
        told.starts_with("1 file(s) are in the library but"),
        "{told}"
    );
    assert!(summary_line(&report).contains("run the same command again"));
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(
        json["not_joined"],
        serde_json::json!([{
            "path": "/src/a.dop",
            "asset_id": Uuid::from_u128(9).to_string(),
            "kind": "photo",
            "error": "the disk said no",
        }])
    );
    let lines = crate::tui::import::report_lines(&report);
    let lines: String = lines.iter().map(ToString::to_string).collect();
    assert!(
        lines.contains("✗ /src/a.dop: it is in the library as"),
        "{lines}"
    );
}

/// A file that is in another album than the one beside it is told of apart, because running the same
/// import again changes nothing.
#[test]
fn a_file_in_another_album_than_the_one_beside_it_makes_the_run_partial() {
    let mut summary = summary();
    summary.outcomes.pop();
    summary.not_joined.push(NotJoined {
        path: "/src/a.arw".into(),
        asset_id: Uuid::from_u128(9),
        kind: JoinKind::Album,
        reason: "it is elsewhere".to_owned(),
    });
    let report = ImportReport::new(6, 6, &summary);
    assert_eq!(report.shortfall().unwrap().kind, Kind::Partial);
    let told = report.left_undone().unwrap();
    assert!(told.starts_with("1 file(s) are in another album"), "{told}");
    assert!(!told.contains("run the same command again"), "{told}");
    assert_eq!(report.not_joined[0].kind, "album");
}

#[test]
fn a_lost_original_is_named_where_it_is_counted() {
    let lost = ImportOutcome::OriginalLost {
        asset_id: Uuid::from_u128(7),
        why: "it is another file".to_owned(),
        needs_repair: false,
    };
    let report = ImportReport::new(1, 1, &ran(vec![(PathBuf::from("/src/last.jpg"), lost)]));
    let said = summary_lines(&report).join("\n");
    let named = "1 could not be read or imported\n      /src/last.jpg";
    assert!(said.contains(named), "{said}");
}
