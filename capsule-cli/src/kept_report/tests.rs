use super::*;

#[test]
fn the_report_is_kept_without_colour_and_names_every_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".library/imports")).unwrap();
    let run_id = Uuid::now_v7();
    colored::control::set_override(true);
    let lines = ["Done:".green(), "  1 file was imported".normal()];
    let kept = Kept {
        run_id: Some(run_id),
        about: "capsule import /src into /lib, --relocate".to_owned(),
        lines: &lines,
        not_checked: &[PathBuf::from("/src/a.mkv")],
        files: vec!["✓   /src/a.mkv".to_owned()],
    };
    let path = kept.keep(dir.path());
    colored::control::unset_override();
    let path = path.unwrap().unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains('\u{1b}'), "{text}");
    let (head, rest) = text.split_once("\n\n").unwrap();
    assert!(
        head.starts_with(&format!(
            "capsule import /src into /lib, --relocate\nRun {run_id}, ended "
        )),
        "{head}"
    );
    assert_eq!(
        rest,
        "Done:\n  1 file was imported\n\nNot checked for damage:\n  /src/a.mkv\n\nEvery \
         file:\n✓   /src/a.mkv\n"
    );
    let records = ImportRecords::of(dir.path());
    assert_eq!(records.report(run_id).unwrap(), Some(text));
    // It is not taken for the record of a run.
    assert!(records.run_ids().unwrap().is_empty());
}

#[test]
fn a_report_that_cannot_be_kept_stops_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let kept = |run_id| Kept {
        run_id,
        about: String::new(),
        lines: &[],
        not_checked: &[],
        files: Vec::new(),
    };
    let failed = kept(Some(Uuid::now_v7())).keep(dir.path());
    assert!(matches!(failed, Some(Err(_))));
    assert_eq!(file_of(failed.as_ref()), None);
    assert!(kept(None).keep(dir.path()).is_none());
}
