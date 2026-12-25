use super::*;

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
