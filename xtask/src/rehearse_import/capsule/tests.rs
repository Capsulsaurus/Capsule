use super::*;

const A: &str = "01a2c46e-0b50-771c-a540-24f9ca14bdbe";

#[test]
fn only_a_whole_line_that_says_done_acknowledges_an_asset() {
    let log = format!(
        "{{\"asset_id\":\"{A}\",\"at_us\":1,\"stage\":\"signing\"}}\n\
         {{\"asset_id\":\"{A}\",\"at_us\":2,\"stage\":\"done\"}}\n\
         {{\"asset_id\":\"other\",\"at_us\":3,\"stage\":\"signing\"}}\n\
         {{\"asset_id\":\"cut\",\"at_us\":4,\"sta"
    );
    assert_eq!(done_assets(&log), BTreeSet::from([A.to_owned()]));
}

#[test]
fn the_peak_is_read_from_what_the_kernel_tells() {
    let status = "VmPeak:\t  900 kB\nVmHWM:\t  2048 kB\nVmRSS:\t  10 kB\n";
    assert_eq!(parse_peak(status), Some(2 << 20));
    assert_eq!(parse_peak("VmRSS:\t 10 kB\n"), None);
}

/// A stand-in for the binary: a script that logs, prints and then waits to be killed or ends.
#[cfg(unix)]
fn script(folder: &Path, body: &str) -> Capsule {
    use std::os::unix::fs::PermissionsExt as _;
    let path = folder.join("capsule");
    fs::write(&path, format!("#!/bin/sh\nread passphrase\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    Capsule::new(path, folder.join("home")).unwrap()
}

#[cfg(unix)]
const POINT: KillPoint = KillPoint {
    name: "a test is met",
    line: "met",
    each_file: true,
};

#[cfg(unix)]
#[test]
fn a_run_is_killed_at_the_point_and_tells_what_was_done() {
    let folder = tempfile::tempdir().unwrap();
    // The arguments are `import --stage-log FILE --json`.
    let capsule = script(
        folder.path(),
        "echo '{\"asset_id\":\"a\",\"stage\":\"done\"}' > \"$3\"\n\
         echo met >&2; echo other >&2; echo met >&2\nexec sleep 600",
    );
    let stages = folder.path().join("stages");
    let done = capsule
        .kill_at(&["import".into()], &stages, &POINT, 2, None)
        .unwrap();
    assert_eq!(done, BTreeSet::from(["a".to_owned()]));
    assert!(!stages.exists());
}

#[cfg(unix)]
#[test]
fn a_run_that_ends_before_the_point_is_no_kill() {
    let folder = tempfile::tempdir().unwrap();
    let capsule = script(folder.path(), "echo met >&2");
    let error = capsule
        .kill_at(
            &["import".into()],
            &folder.path().join("stages"),
            &POINT,
            2,
            None,
        )
        .unwrap_err();
    assert!(error.to_string().contains("1 of 2 time(s)"), "{error}");
}

#[cfg(unix)]
#[test]
fn a_failed_run_is_an_error_that_has_what_it_said() {
    let folder = tempfile::tempdir().unwrap();
    let capsule = script(folder.path(), "echo 'no room' >&2; exit 3");
    let error = capsule.run(&["import".into()]).err().unwrap().to_string();
    assert!(error.contains("no room"), "{error}");

    let capsule = script(folder.path(), "echo '{\"imported\":1}'");
    let finished = capsule.run(&["import".into()]).unwrap();
    assert_eq!(finished.document["imported"], 1);
}

#[cfg(unix)]
#[test]
fn a_kill_can_wait_for_one_file_and_needs_the_log_of_the_stages() {
    let folder = tempfile::tempdir().unwrap();
    let capsule = script(
        folder.path(),
        "echo '{\"asset_id\":\"a\",\"stage\":\"done\"}' > \"$3\"\n\
         echo met source=/a.jpg.xmp, library=1 >&2; echo met source=/b.jpg, library=1 >&2\n\
         exec sleep 600",
    );
    let stages = folder.path().join("stages");
    let kill =
        |of: &str| capsule.kill_at(&["import".into()], &stages, &POINT, 1, Some(Path::new(of)));
    assert_eq!(kill("/b.jpg").unwrap().len(), 1);

    let silent = tempfile::tempdir().unwrap();
    let capsule = script(silent.path(), "echo met >&2\nexec sleep 600");
    let error = capsule
        .kill_at(
            &["import".into()],
            &silent.path().join("stages"),
            &POINT,
            1,
            None,
        )
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("the log of the stages"),
        "{error:#}"
    );
}
