use super::*;

fn scratch() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn a_directory_goes_only_when_it_is_agreed() {
    let dir = scratch();
    let path = dir.path().join("config");
    std::fs::create_dir_all(path.join("inside")).unwrap();
    assert_eq!(remove(&path, false).unwrap(), Outcome::Kept);
    assert!(path.exists());
    assert_eq!(remove(&path, true).unwrap(), Outcome::Removed);
    assert!(!path.exists());
    assert_eq!(remove(&path, true).unwrap(), Outcome::Absent);
}

#[cfg(unix)]
#[test]
fn a_link_is_removed_and_what_it_points_to_stays() {
    let dir = scratch();
    let real = dir.path().join("real");
    let link = dir.path().join("link");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(remove(&link, true).unwrap(), Outcome::Removed);
    assert!(real.exists() && link.symlink_metadata().is_err());
}

/// Every directory is asked about before any is deleted, one that is not there is not, and an
/// answer that cannot be read ends the run with nothing done.
#[test]
fn an_answer_that_cannot_be_read_leaves_everything() {
    let dir = scratch();
    let there = |name: &'static str| {
        let path = dir.path().join(name);
        std::fs::create_dir(&path).unwrap();
        (name, path)
    };
    let asked = [
        there("config"),
        ("data", dir.path().join("data")),
        there("cache"),
    ];
    let agreed = agreements(&asked, |name, _| Ok(name == "cache")).unwrap();
    assert_eq!(agreed, [false, false, true]);

    let error = agreements(&asked, |name, _| match name {
        "config" => Ok(true),
        "cache" => Err(usage("no answer")),
        other => panic!("{other} is not there"),
    })
    .unwrap_err();
    assert_eq!(Failure::of(&error).kind.exit_status(), 2);
}
