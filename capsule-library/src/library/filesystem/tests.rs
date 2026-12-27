use tempfile::TempDir;

use super::*;

const MOUNTS: &str = "\
22 1 0:20 / /proc rw,nosuid shared:12 - proc proc rw
30 1 259:2 / / rw,relatime shared:1 master:2 - ext4 /dev/nvme0n1p2 rw
41 30 0:52 / /mnt/my\\040photos rw,relatime - cifs //server/photos rw,nobrl
42 30 0:53 / /mnt/ssh rw - fuse.sshfs me@server:/photos rw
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
            Filesystem::from_type(name),
            Filesystem::Network(name.to_owned())
        );
    }
    // A FUSE filesystem can be a local disk, and a bare `fuse` does not say.
    for name in [
        "ext4",
        "btrfs",
        "xfs",
        "apfs",
        "tmpfs",
        "fuseblk",
        "fuse",
        "fuse.gocryptfs",
    ] {
        assert_eq!(
            Filesystem::from_type(name),
            Filesystem::Other(name.to_owned())
        );
    }
}

#[test]
fn the_mount_table_gives_the_type_of_a_device() {
    assert_eq!(mounted_type(MOUNTS, 259, 2), Some("ext4"));
    assert_eq!(mounted_type(MOUNTS, 0, 52), Some("cifs"));
    assert_eq!(mounted_type(MOUNTS, 0, 53), Some("fuse.sshfs"));
    assert_eq!(mounted_type(MOUNTS, 0, 5), None);
    assert_eq!(mounted_type("not a mount table\n", 0, 52), None);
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
