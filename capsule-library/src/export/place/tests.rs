use tempfile::TempDir;

use super::*;

#[test]
fn no_way_replaces_what_is_there() {
    for way in WAYS {
        let tmp = TempDir::new().unwrap();
        let (from, to) = (tmp.path().join("from"), tmp.path().join("to"));
        fs::write(&from, b"ours").unwrap();
        fs::write(&to, b"mine").unwrap();
        let refused = way(&from, &to).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&to).unwrap(), b"mine");
        assert_eq!(fs::read(&from).unwrap(), b"ours");

        fs::remove_file(&to).unwrap();
        way(&from, &to).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"ours");
        assert!(!from.exists());
    }
}

/// A link at the final path is something too, even one that leads nowhere.
#[cfg(unix)]
#[test]
fn a_broken_link_is_in_the_way() {
    for way in WAYS {
        let tmp = TempDir::new().unwrap();
        let (from, to) = (tmp.path().join("from"), tmp.path().join("to"));
        fs::write(&from, b"ours").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("nowhere"), &to).unwrap();
        assert!(way(&from, &to).is_err());
        assert!(to.is_symlink());
    }
}

#[test]
fn a_new_temporary_shares_nothing_with_the_file_the_old_one_was() {
    let tmp = TempDir::new().unwrap();
    let (temporary, finished) = (tmp.path().join("temporary"), tmp.path().join("finished"));
    fs::write(&finished, b"a photo").unwrap();
    fs::hard_link(&finished, &temporary).unwrap();
    drop(begin(&temporary).unwrap());
    assert_eq!(fs::read(&finished).unwrap(), b"a photo");
    assert_eq!(fs::read(&temporary).unwrap(), b"");
}
