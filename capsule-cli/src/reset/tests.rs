use super::*;

fn scratch() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn a_directory_goes_only_when_it_is_agreed() {
    let dir = scratch();
    let path = dir.path().join("config");
    std::fs::create_dir_all(path.join("inside")).unwrap();
    assert_eq!(remove(&path, || false).unwrap(), Outcome::Kept);
    assert!(path.exists());
    assert_eq!(remove(&path, || true).unwrap(), Outcome::Removed);
    assert!(!path.exists());
    assert_eq!(
        remove(&path, || panic!("nothing to ask about")).unwrap(),
        Outcome::Absent
    );
}

#[cfg(unix)]
#[test]
fn a_link_is_removed_and_what_it_points_to_stays() {
    let dir = scratch();
    let real = dir.path().join("real");
    let link = dir.path().join("link");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(remove(&link, || true).unwrap(), Outcome::Removed);
    assert!(real.exists() && link.symlink_metadata().is_err());
}
