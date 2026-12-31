use capsule_library::export::edit::{Brought, FailedFile, Unmatched, UnmatchedReason};

use super::*;

fn collected() -> Collected {
    Collected {
        folder: "edit".into(),
        finished: true,
        ..Collected::default()
    }
}

fn name(_: &Uuid) -> String {
    "\"a.nef\" (0)".to_owned()
}

#[test]
fn a_collect_that_took_everything_is_a_success_and_says_what_it_took() {
    let brought = |path: &str, kind, stacked| Brought {
        path: path.to_owned(),
        kind,
        photo: Uuid::nil(),
        asset: Some(Uuid::nil()),
        stacked,
    };
    let report = Collected {
        collected: vec![
            brought("a_DxO.jpg", Kind::Picture, true),
            brought("b.jpg", Kind::ChangedPhoto, true),
            brought("a.nef.dop", Kind::Attached, true),
            brought("c.jpg", Kind::Picture, false),
        ],
        unchanged: 2,
        deleted: vec!["d.jpg".to_owned()],
        ..collected()
    };
    assert!(report.shortfall().is_none());
    let lines = render_collected(&report, &name);
    for line in [
        "Took: \"a_DxO.jpg\", a picture of \"a.nef\" (0).",
        "Took: \"b.jpg\", a changed copy, beside the original, of \"a.nef\" (0).",
        "Took: \"a.nef.dop\", a file attached to \"a.nef\" (0).",
        "Took: \"c.jpg\", a picture, not stacked because it is in another stack, of \"a.nef\" (0).",
        "Deleted here, not collected again: \"d.jpg\".",
        "Took 4 files. 2 unchanged, 0 in the library before.",
    ] {
        assert!(lines.contains(line), "{line}\n{lines}");
    }
}

#[test]
fn a_file_that_stays_behind_is_named_and_is_no_success() {
    let report = Collected {
        dry_run: true,
        unfinished: vec!["a.tif".to_owned()],
        unmatched: vec![Unmatched {
            path: "x.jpg".to_owned(),
            reason: UnmatchedReason::NoPhoto,
        }],
        failed: vec![FailedFile {
            path: "b.jpg".to_owned(),
            asset: None,
            reason: "it cannot be read".to_owned(),
        }],
        ..collected()
    };
    let shortfall = report.shortfall().expect("three files are left");
    assert_eq!(shortfall.message, "3 files were not collected.");
    let lines = render_collected(&report, &name);
    for line in [
        "Still written: \"a.tif\". The next collect takes it.",
        "Left there: \"x.jpg\": no photo of this folder has such a name.",
        "Failed: \"b.jpg\": it cannot be read.",
        "Would take 0 files.",
    ] {
        assert!(lines.contains(line), "{line}\n{lines}");
    }
}

#[test]
fn a_send_lists_its_files_only_when_it_wrote_none() {
    let mut sent = Sent {
        folder: "edit".into(),
        dry_run: true,
        finished: true,
        written: vec!["a.jpg".to_owned()],
        bytes: 1_000,
        already_there: 1,
        differing: vec!["b.nef.dop".to_owned()],
        renamed: Vec::new(),
        xmp_aside: 2,
        search_remarks: Vec::new(),
        refused: Vec::new(),
        failed: Vec::new(),
    };
    let lines = render_sent(&sent, &name);
    assert!(
        lines.contains("Left as it is: \"b.nef.dop\" is not what the library has now.")
            && lines.contains("\n  a.jpg\nWould write 1 file, about "),
        "{lines}"
    );
    assert!(
        lines.ends_with("to edit. 1 photo there before.\n"),
        "{lines}"
    );
    assert!(
        lines.contains("Beside 2 photos the XMP that Capsule writes ends in .capsule.xmp"),
        "{lines}"
    );
    sent.xmp_aside = 1;
    assert!(render_sent(&sent, &name).contains("Beside 1 photo the XMP"));
    sent.dry_run = false;
    sent.xmp_aside = 0;
    sent.differing.clear();
    assert!(render_sent(&sent, &name).starts_with("Wrote 1 file"));
    assert!(sent.shortfall().is_none());
}

#[test]
fn an_edit_that_could_not_be_stacked_is_not_called_uncollected() {
    let apart = FailedFile {
        path: "a_DxO.jpg".to_owned(),
        asset: Some(Uuid::nil()),
        reason: "the disk is full".to_owned(),
    };
    let mut report = Collected {
        failed: vec![apart],
        ..collected()
    };
    let said = |report: &Collected| report.shortfall().expect("it is partial").message;
    assert_eq!(
        said(&report),
        "1 file was collected and not put with the photo."
    );
    let lines = render_collected(&report, &name);
    assert!(
        lines.contains("Failed: \"a_DxO.jpg\": the disk is full."),
        "{lines}"
    );
    report.unfinished.push("b.tif".to_owned());
    assert_eq!(
        said(&report),
        "1 file was not collected. 1 file was collected and not put with the photo."
    );
}
