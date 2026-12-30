use jiff::civil::date;
use serde_json::json;

use super::*;

fn parse(args: &[&str]) -> Result<Options> {
    Options::parse(args.iter().map(|arg| (*arg).to_owned()))
}

#[test]
fn the_short_run_in_both_modes_is_the_default() {
    let options = parse(&["--capsule", "c"]).unwrap();
    assert_eq!(options.files, 3_000);
    assert_eq!(options.modes, [Mode::Copy, Mode::Relocate]);
    assert!(!options.full && !options.keep);
}

#[test]
fn the_full_run_has_300_000_files_and_its_sizes_can_be_changed_on_either_side() {
    let full = parse(&["--full", "--capsule", "c"]).unwrap();
    assert_eq!((full.files, full.stills), (300_000, 300));
    for args in [
        ["--files", "7", "--full", "--capsule", "c"],
        ["--full", "--files", "7", "--capsule", "c"],
    ] {
        let options = parse(&args).unwrap();
        assert_eq!((options.files, options.stills), (7, 300));
    }
    assert!(full.space() > parse(&["--capsule", "c"]).unwrap().space());
}

#[test]
fn the_mode_of_the_import_is_chosen() {
    let modes = |mode| parse(&["--capsule", "c", "--mode", mode]).map(|options| options.modes);
    assert_eq!(modes("copy").unwrap(), [Mode::Copy]);
    assert_eq!(modes("relocate").unwrap(), [Mode::Relocate]);
    assert!(modes("move").is_err());

    let mut case = Case {
        mode: Mode::Copy,
        source: "s".into(),
        library: "l".into(),
        files: Vec::new(),
        inodes: BTreeSet::new(),
        strays: Strays::new(),
    };
    assert!(!case.mode.kill_points().contains(&RELOCATING));
    assert!(!case.import().contains(&"--relocate".to_owned()));
    case.mode = Mode::Relocate;
    assert!(case.mode.kill_points().contains(&RELOCATING));
    assert!(case.import().contains(&"--relocate".to_owned()));
}

#[test]
fn a_mistyped_command_is_refused() {
    for args in [
        &[][..],
        &["--capsule"],
        &["--capsule", "c", "--files", "0"],
        &["--capsule", "c", "--files", "many"],
        &["--capsule", "c", "--short"],
    ] {
        assert!(parse(args).is_err(), "{args:?}");
    }
}

#[test]
fn a_capture_time_is_compared_as_the_clock_showed_it() {
    let at = date(2012, 2, 13).at(15, 11, 10, 0);
    assert_eq!(clock("2012-02-13T15:11:10"), Some(at));
    assert_eq!(clock("2012-02-13T15:11:10Z"), Some(at));
    assert_eq!(clock("soon"), None);
}

#[test]
fn a_document_is_held_to_what_is_expected_of_it() {
    let document = json!({"imported": 3, "findings": [], "failed": ["x"]});
    expect(&document, "imported", 3).unwrap();
    assert!(expect(&document, "imported", 2).is_err());
    assert!(
        expect(&document, "errors", 0).is_err(),
        "a field that is not there"
    );
    expect_none(&document, "findings").unwrap();
    assert!(expect_none(&document, "failed").is_err());
    assert!(expect_none(&document, "refused").is_err());
}

#[test]
fn the_free_space_is_the_fourth_column_of_df() {
    let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/a 100 40 60 40% /\n";
    assert_eq!(parse_free(df), Some(60 * 1024));
    assert_eq!(parse_free("df: no such file"), None);
}

#[test]
fn the_estimate_counts_every_file_and_every_byte() {
    // 300,000 files at 1 s, and 10,000 GB at 2 s.
    assert_eq!(
        estimate(Duration::from_secs(1), Duration::from_secs(2)),
        Duration::from_secs(320_000)
    );
}

#[test]
fn a_missed_target_is_kept_and_a_met_one_is_not() {
    let folder = tempfile::tempdir().unwrap();
    let binary = folder.path().join("capsule");
    fs::write(&binary, "").unwrap();
    let mut rehearsal = Rehearsal {
        capsule: Capsule::new(binary, folder.path().join("home")).unwrap(),
        work: folder.path().into(),
        peak: None,
        opened: Duration::ZERO,
        misses: Vec::new(),
    };
    rehearsal.target("open", true, "1 s");
    rehearsal.target("peak memory", false, "9 GiB");
    assert_eq!(rehearsal.misses, ["target of peak memory: 9 GiB"]);
}

#[test]
fn a_cut_is_made_at_each_sort_of_file_that_is_still_at_the_source() {
    let folder = tempfile::tempdir().unwrap();
    let mut files = source::generate(folder.path(), 100).unwrap();
    files.extend(source::odd(folder.path(), 100).unwrap());
    let at_source = check::hashes(folder.path()).unwrap();
    let mut cut = BTreeSet::new();
    for (what, kind, beside) in CUT {
        // A file that was cut is at the source again, and no other kill is at it.
        let next = to_cut(&files, &at_source, &cut, kind, beside).expect(what);
        assert_eq!(next.kind, kind, "{what}");
        assert!(cut.insert(next.path.as_str()), "{what}");
        // A second of the same bytes would hide that the first is gone.
        let same = files.iter().filter(|file| file.sha256 == next.sha256);
        assert_eq!(same.count(), 1, "{what}");
    }
    let odd: Vec<&str> = cut
        .into_iter()
        .filter(|path| path.starts_with("Odd"))
        .collect();
    assert_eq!(
        odd,
        [
            "Odd names/README",
            "Odd names/notes.tmp",
            "Odd names/readings.cbor"
        ]
    );
    assert!(
        to_cut(
            &files,
            &BTreeMap::new(),
            &BTreeSet::new(),
            Kind::Video,
            None
        )
        .is_none()
    );
}
