use tempfile::TempDir;

use super::*;

const MOUNTS: &str = "\
22 1 0:20 / /proc rw,nosuid shared:12 - proc proc rw
30 1 259:2 / / rw,relatime shared:1 master:2 - ext4 /dev/nvme0n1p2 rw
41 30 0:52 / /mnt/my\\040photos rw,relatime - cifs //server/photos rw,nobrl
42 30 0:53 / /mnt/ssh rw - fuse.sshfs me@server:/photos rw
43 30 0:54 / /mnt/dav rw - fuse https://cloud.example/dav/ rw
";

#[test]
fn network_filesystems_are_told_from_the_others() {
    for name in [
        "cifs",
        "smb3",
        "smbfs",
        "nfs",
        "nfs4",
        "9p",
        "fuse.sshfs",
        "fuse.rclone",
        "fuse.gvfsd-fuse",
    ] {
        assert_eq!(
            Filesystem::from_mount(name, "/dev/sda1"),
            Filesystem::Network(name.to_owned())
        );
    }
    // A FUSE filesystem can be a local disk.
    for name in [
        "ext4",
        "btrfs",
        "xfs",
        "apfs",
        "tmpfs",
        "fuseblk",
        "fuse.gocryptfs",
    ] {
        assert_eq!(
            Filesystem::from_mount(name, "/dev/sda1"),
            Filesystem::Other(name.to_owned())
        );
    }
}

#[test]
fn a_fuse_filesystem_without_a_name_is_told_by_its_source() {
    for name in ["fuse", "macfuse", "osxfuse"] {
        for source in [
            "https://cloud.example/dav/",
            "me@server:/photos",
            "server:",
            "remote:photos",
        ] {
            assert_eq!(
                Filesystem::from_mount(name, source),
                Filesystem::Network(name.to_owned()),
                "{name} from {source}"
            );
        }
        for source in ["", "fuse", "/dev/disk2s1", "/home/me/a:b"] {
            assert_eq!(
                Filesystem::from_mount(name, source),
                Filesystem::Unidentified,
                "{name} from {source}"
            );
        }
    }
    // A type that says which filesystem it is settles it, whatever the source looks like.
    assert_eq!(
        Filesystem::from_mount("fuse.mergerfs", "a:b"),
        Filesystem::Other("fuse.mergerfs".to_owned())
    );
}

#[test]
fn the_mount_table_gives_the_type_and_source_of_a_device() {
    assert_eq!(mount_of(MOUNTS, 259, 2), Some(("ext4", "/dev/nvme0n1p2")));
    assert_eq!(mount_of(MOUNTS, 0, 52), Some(("cifs", "//server/photos")));
    assert_eq!(
        mount_of(MOUNTS, 0, 53),
        Some(("fuse.sshfs", "me@server:/photos"))
    );
    assert_eq!(
        mount_of(MOUNTS, 0, 54),
        Some(("fuse", "https://cloud.example/dav/"))
    );
    assert_eq!(mount_of(MOUNTS, 0, 5), None);
    assert_eq!(mount_of("not a mount table\n", 0, 52), None);
}

/// `/proc` is one filesystem every Linux host names, whatever the tests' own disk is.
#[cfg(target_os = "linux")]
#[test]
fn the_probe_reads_the_type_of_a_real_mount() {
    assert_eq!(
        Filesystem::of(Path::new("/proc/self")),
        Filesystem::Other("proc".to_owned())
    );
}

#[test]
fn a_path_that_does_not_exist_yet_has_the_filesystem_of_its_nearest_ancestor() {
    let tmp = TempDir::new().unwrap();
    assert_eq!(
        Filesystem::of(&tmp.path().join("a/b/c")),
        Filesystem::of(tmp.path())
    );
    assert_eq!(
        Filesystem::of(Path::new("no-such-directory/library")),
        Filesystem::of(Path::new("."))
    );
}
