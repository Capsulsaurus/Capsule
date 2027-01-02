use super::*;
use crate::failure::Kind;

fn report() -> PreviewsReport {
    let run = MissingDerivatives {
        complete: 4,
        made: 2,
        thumbnails: 1,
        previews: 2,
        ..MissingDerivatives::default()
    };
    PreviewsReport::of(run, Vec::new())
}

/// A run with nothing left undone succeeds and says only what there is to say.
#[test]
fn a_finished_run_is_no_failure() {
    assert!(report().shortfall().is_none());
    assert_eq!(
        render(&report()),
        "Done: 1 thumbnail(s) and 2 preview(s) made; 4 photo(s) had theirs.\n"
    );
}

/// A stopped run and a failed photo each make it a partial one that says what to do.
#[test]
fn what_is_left_is_a_partial_failure() {
    let mut stopped = report();
    stopped.remaining = 7;
    let failure = stopped.shortfall().expect("it is not finished");
    assert_eq!(failure.kind, Kind::Partial);
    assert!(failure.message.contains("7 photo(s) to go; run it again"));

    let mut broken = report();
    broken.failed.push(FailedPhoto {
        asset_id: Uuid::nil(),
        reason: "the original does not decode".to_owned(),
    });
    let failure = broken.shortfall().expect("a photo failed");
    assert!(
        failure
            .message
            .contains("1 photo(s) could not be done, or not in full")
    );
    assert!(render(&broken).contains("the original does not decode"));
}

/// A photo that gained only a part of what it lacked is counted as made, and the run is still partial.
#[test]
fn a_photo_made_in_part_is_a_partial_failure() {
    let run = MissingDerivatives {
        made: 1,
        thumbnails: 1,
        failed: vec![(Uuid::nil(), "the encoder refused: preview".to_owned())],
        ..MissingDerivatives::default()
    };
    let run = PreviewsReport::of(run, Vec::new());
    let failure = run.shortfall().expect("the photo has no preview");
    assert_eq!(failure.kind, Kind::Partial);
    assert_eq!(
        failure.message,
        "library previews: 1 photo(s) could not be done, or not in full."
    );
    let text = render(&run);
    assert!(text.contains("1 thumbnail(s) and 0 preview(s) made"));
    assert!(text.contains("the encoder refused: preview"));
}

/// Why a photo still has no preview is said by its reason.
#[test]
fn what_no_run_can_make_is_said() {
    let mut other = report();
    (other.no_codec, other.not_pictures, other.elsewhere) = (3, 2, 1);
    other.maybe_sent = 5;
    let text = render(&other);
    assert!(text.contains("3 without one, because nothing here reads their format."));
    assert!(text.contains("2 that are no pictures."));
    assert!(text.contains("1 whose original is not on this device"));
    assert!(text.contains("5 that may have been sent, and nothing here says which"));
}

/// A run that could not read what was sent ends well, and its last line names what it was.
#[test]
fn what_could_not_be_read_is_named_last() {
    let mut run = report();
    run.sent_unread = vec!["the CLI's database (file is not a database)".to_owned()];
    assert!(run.shortfall().is_none());
    let text = render(&run);
    let last = text.lines().last().expect("a last line");
    assert!(last.starts_with("Warning: what was sent before could not be read"));
    assert!(last.ends_with("Not read: the CLI's database (file is not a database)."));
}
