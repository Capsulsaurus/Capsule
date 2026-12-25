use super::*;

#[test]
fn stale_free_counts_are_no_damage_and_everything_else_is() {
    let report = "data: recovering journal\nPass 1: Checking inodes, blocks, and sizes\n\
        Inode 12, i_blocks is 8, should be 16.  Fix? yes\n\
        Pass 5: Checking group summary information\n\
        Free blocks count wrong (1933052, counted=1909410).\nFix? yes\n\n\
        Free inodes count wrong (524277, counted=524100).\nFix? yes\n\n\
        Block bitmap differences:  +34\nFix? yes\n";
    assert_eq!(
        repairs(report),
        [
            "Inode 12, i_blocks is 8, should be 16.  Fix? yes",
            "Block bitmap differences:  +34"
        ]
    );
}

#[test]
fn a_copy_has_no_link_that_a_guest_made_and_the_key_is_all_that_is_read_of_its_settings() {
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = (dir.path().join("server"), dir.path().join("copy"));
    fs::create_dir_all(from.join("pg/pg_notify")).unwrap();
    fs::write(from.join("pg/PG_VERSION"), "18").unwrap();
    std::os::unix::fs::symlink("/etc", from.join("pg/pg_tblspc")).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", from.join("pg/pg_hba.conf")).unwrap();
    fs::create_dir(&to).unwrap();
    copy_plain(&from, "pg", &to.join("pg"), &mut { COPY_ROOM }).unwrap();
    assert!(to.join("pg/PG_VERSION").is_file() && to.join("pg/pg_notify").is_dir());
    for link in ["pg/pg_tblspc", "pg/pg_hba.conf"] {
        assert!(fs::symlink_metadata(to.join(link)).is_err(), "{link}");
    }

    let seed = STANDARD.encode([7; 64]);
    let settings = format!("LD_PRELOAD=/tmp/x.so\nATTESTATION_KEY_SEED={seed}\n");
    fs::write(from.join("server.env"), settings).unwrap();
    assert_eq!(attestation_seed(&from).unwrap(), [7; 64]);
    fs::write(from.join("server.env"), "ATTESTATION_KEY_SEED=short\n").unwrap();
    assert_eq!(
        attestation_seed(&from).unwrap_err().reason,
        Reason::Unchecked
    );
}

/// The attack: a server's operator makes a directory a link to what the oracle's container has.
#[test]
fn a_link_where_a_copy_starts_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (state, server) = (dir.path().join("state"), dir.path().join("server"));
    fs::create_dir_all(state.join("blobs/keys")).unwrap();
    fs::write(state.join("blobs/keys/control"), "a run's key").unwrap();
    fs::create_dir(&server).unwrap();
    let copied = |root: &Path, part: &str| {
        let to = dir.path().join("copy");
        let failure = copy_plain(root, part, &to, &mut { COPY_ROOM }).unwrap_err();
        assert_eq!(failure.reason, Reason::Unchecked);
        assert!(!to.exists(), "nothing was copied");
    };
    for part in ["pg", "blobs"] {
        std::os::unix::fs::symlink(&state, server.join(part)).unwrap();
        copied(&server, part);
    }
    let linked = dir.path().join("linked");
    std::os::unix::fs::symlink(&state, &linked).unwrap();
    copied(&linked, "blobs");
}

#[test]
fn a_copy_ends_where_its_room_does() {
    let dir = tempfile::tempdir().unwrap();
    let inner = dir.path().join("blobs/a/b");
    fs::create_dir_all(&inner).unwrap();
    // Ten bytes on the disk or none: a hole is copied as zeroes, so it counts.
    let sparse = File::create(inner.join("sparse")).unwrap();
    sparse.set_len(1000).unwrap();
    let whole = Room {
        bytes: 1000,
        entries: 3,
        depth: 3,
    };
    let copy = |name: &str, mut room: Room| {
        copy_plain(dir.path(), "blobs", &dir.path().join(name), &mut room)
    };
    copy("whole", whole).unwrap();
    for (name, room) in [
        (
            "bytes",
            Room {
                bytes: 999,
                ..whole
            },
        ),
        (
            "entries",
            Room {
                entries: 2,
                ..whole
            },
        ),
        ("depth", Room { depth: 2, ..whole }),
    ] {
        assert_eq!(
            copy(name, room).unwrap_err().reason,
            Reason::Unchecked,
            "{name}"
        );
    }
}

#[test]
fn what_a_disk_held_has_no_link_and_no_closed_door_left() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    fs::write(&outside, "precious").unwrap();
    let root = dir.path().join("disk");
    fs::create_dir_all(root.join("server/closed")).unwrap();
    fs::write(root.join("server/closed/file"), "x").unwrap();
    fs::set_permissions(root.join("server/closed"), fs::Permissions::from_mode(0o0)).unwrap();
    for link in ["blobs", "server/pg", "server/server.env"] {
        std::os::unix::fs::symlink(&outside, root.join(link)).unwrap();
    }
    tame(&root).unwrap();
    assert_eq!(
        files_under(&root).unwrap(),
        [root.join("server/closed/file")]
    );
    assert!(fs::symlink_metadata(root.join("blobs")).is_err());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "precious");
    // And a disk that says it holds more than any disk does is not read.
    let sparse = File::create(root.join("sparse")).unwrap();
    sparse.set_len(DISK_ROOM.bytes).unwrap();
    assert_eq!(tame(&root).unwrap_err().reason, Reason::Unchecked);
}

#[test]
fn files_are_never_listed_through_a_link() {
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("/etc", dir.path().join("link")).unwrap();
    assert!(files_under(&dir.path().join("link")).is_err());
}
