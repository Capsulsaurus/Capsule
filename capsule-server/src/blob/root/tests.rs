use super::*;

#[test]
fn a_second_owner_is_refused_until_the_first_lets_go() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let first = RootLock::acquire(root.path()).expect("the root is free");
    match RootLock::acquire(root.path()) {
        Err(RootError::Owned { .. }) => {}
        other => panic!("a held root is refused, not {other:?}"),
    }
    drop(first);
    let _again = RootLock::acquire(root.path()).expect("the root is free again");
}

#[test]
fn an_ordinary_filesystem_passes_and_the_probe_leaves_nothing_behind() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let lock = RootLock::acquire(root.path()).expect("the root is free");
    // What a crash between two steps of an earlier probe leaves.
    std::fs::create_dir_all(blobs_dir(root.path())).expect("create");
    std::fs::write(blobs_dir(root.path()).join(PROBE_FILE), b"left").expect("write");

    lock.probe().expect("a local filesystem keeps the contract");
    for dir in [
        incoming_dir(root.path()),
        blobs_dir(root.path()),
        quarantine_dir(root.path()),
    ] {
        assert_eq!(
            std::fs::read_dir(&dir).expect("the directory").count(),
            0,
            "{} is empty",
            dir.display()
        );
    }
}

/// `blobs/` on another filesystem, or a target that cannot be replaced, fails the probe: here
/// `blobs/` is a file's name taken by a directory with something in it.
#[test]
fn a_rename_that_cannot_replace_its_target_is_refused() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let lock = RootLock::acquire(root.path()).expect("the root is free");
    let in_the_way = blobs_dir(root.path()).join(PROBE_FILE);
    std::fs::create_dir_all(in_the_way.join("child")).expect("create");
    assert!(lock.probe().is_err());
}

/// Two descriptors holding one lock is a filesystem without locks: here, one whose holder's lock
/// is on another file.
#[test]
fn a_lock_that_can_be_taken_twice_is_refused() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let mut lock = RootLock::acquire(root.path()).expect("the root is free");
    lock.path = root.path().join(SERVER_DIR).join("unlocked");
    assert!(matches!(lock.probe_lock(), Err(RootError::Locks { .. })));
}

#[test]
fn the_filesystems_the_guide_rules_out_are_refused_and_the_supported_ones_are_not() {
    for refused in [0xff53_4d42, 0xfe53_4d42, 0x6573_5546, 0x0102_1997, 0x4d44] {
        assert!(unsupported_kind(refused).is_some(), "{refused:#x}");
    }
    // ext4, XFS, btrfs, ZFS and NFS.
    for supported in [0xef53, 0x5846_5342, 0x9123_683e, 0x2fc1_2fc1, 0x6969] {
        assert_eq!(unsupported_kind(supported), None, "{supported:#x}");
    }
}
