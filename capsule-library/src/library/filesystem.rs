//! What kind of filesystem a library sits on (design/filesystem/client.md, L11).
//!
//! A library depends on file locks, SQLite's write-ahead log, atomic renames and fsync. A network
//! filesystem keeps some of these only between the processes of one host, or not at all. So a
//! library is not created on one, and opening one that is already there warns.
//!
//! The probe runs outside the callers' logic, which takes its answer as a value. It never fails: a
//! filesystem it cannot identify is [`Filesystem::Unidentified`], which refuses nothing.

use std::path::Path;

/// The filesystem types that reach their storage over a network, as Linux and Apple platforms name
/// them. On Linux a FUSE filesystem is listed by its subtype, without the `fuse.` prefix.
#[cfg(any(unix, test))]
const NETWORK_TYPES: &[&str] = &[
    "9p",
    "afpfs",
    "afs",
    "beegfs",
    "ceph",
    "ceph-fuse",
    "cifs",
    "coda",
    "curlftpfs",
    "davfs",
    "ftp",
    "gcsfuse",
    "glusterfs",
    "gvfsd-fuse",
    "juicefs",
    "kio-fuse",
    "lustre",
    "ncpfs",
    "nfs",
    "nfs4",
    "rclone",
    "s3fs",
    "smb3",
    "smbfs",
    "smbnetfs",
    "sshfs",
    "webdav",
];

/// What the probe learned of the filesystem that holds a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Filesystem {
    /// It is reached over a network. Holds its type, as the operating system names it.
    Network(String),
    /// It is identified, and is not one of the network filesystems this build knows.
    Other(String),
    /// The operating system did not say.
    Unidentified,
}

impl Filesystem {
    /// The filesystem that holds `path`, or that would hold it once it is created.
    pub(crate) fn of(path: &Path) -> Self {
        let existing = path
            .ancestors()
            .map(|ancestor| {
                // The last ancestor of a relative path is empty, and means this directory.
                if ancestor.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    ancestor
                }
            })
            .find(|ancestor| ancestor.exists());
        let found = existing.map_or(Ok(Self::Unidentified), platform::identify);
        let filesystem = found.unwrap_or_else(|error| {
            tracing::debug!(path = %path.display(), %error, "the filesystem type could not be read");
            Self::Unidentified
        });
        tracing::debug!(path = %path.display(), ?filesystem, "library filesystem probe");
        filesystem
    }

    /// Classify a type as Linux or an Apple platform names it.
    #[cfg(any(unix, test))]
    fn from_type(name: &str) -> Self {
        let bare = name.strip_prefix("fuse.").unwrap_or(name);
        if NETWORK_TYPES.contains(&bare) {
            Self::Network(name.to_owned())
        } else {
            Self::Other(name.to_owned())
        }
    }
}

/// The type of the filesystem mounted from device `major:minor`, in the text of
/// `/proc/self/mountinfo` (`proc_pid_mountinfo(5)`).
#[cfg(any(target_os = "linux", target_os = "android", test))]
fn mounted_type(mountinfo: &str, major: u32, minor: u32) -> Option<&str> {
    let device = format!("{major}:{minor}");
    mountinfo.lines().find_map(|line| {
        // A variable number of optional fields ends at a lone hyphen. Spaces in paths are escaped.
        let (mount, source) = line.split_once(" - ")?;
        (mount.split(' ').nth(2)? == device)
            .then(|| source.split(' ').next())
            .flatten()
    })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod platform {
    use std::io;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::Path;

    use super::{Filesystem, mounted_type};

    /// The mount table and not `statfs(2)`, whose number is the same for every FUSE filesystem. A
    /// btrfs subvolume has a device number the table does not list, and stays unidentified.
    pub(super) fn identify(path: &Path) -> io::Result<Filesystem> {
        let device = std::fs::metadata(path)?.dev();
        let table = std::fs::read("/proc/self/mountinfo")?;
        // A mount point need not be UTF-8; the fields read here are ASCII.
        let table = String::from_utf8_lossy(&table);
        let (major, minor) = (rustix::fs::major(device), rustix::fs::minor(device));
        Ok(mounted_type(&table, major, minor)
            .map_or(Filesystem::Unidentified, Filesystem::from_type))
    }
}

#[cfg(target_vendor = "apple")]
mod platform {
    use std::io;
    use std::path::Path;

    use super::Filesystem;

    /// `statfs(2)`, which names the type on Apple platforms.
    pub(super) fn identify(path: &Path) -> io::Result<Filesystem> {
        let stat = rustix::fs::statfs(path)?;
        let name: String = stat
            .f_fstypename
            .iter()
            .map(|&unit| char::from(unit as u8))
            .take_while(|&letter| letter != '\0')
            .collect();
        Ok(Filesystem::from_type(&name))
    }
}

#[cfg(windows)]
mod platform {
    use std::io;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumePathNameW};

    use super::Filesystem;

    /// `GetDriveTypeW`'s answer for a share, mapped to a letter or not. `windows-sys` keeps the
    /// constant under a feature this crate needs for nothing else.
    const DRIVE_REMOTE: u32 = 4;
    /// The answers that name no kind of drive are below this one.
    const DRIVE_REMOVABLE: u32 = 2;

    pub(super) fn identify(path: &Path) -> io::Result<Filesystem> {
        let path = std::path::absolute(path)?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // A volume's path is a prefix of the path, plus at most a backslash and the NUL.
        let mut volume = vec![0u16; wide.len() + 1];
        let capacity = u32::try_from(volume.len()).map_err(io::Error::other)?;
        // SAFETY: `wide` is a NUL-terminated UTF-16 buffer, and `volume` is writable for
        // `capacity` units.
        if unsafe { GetVolumePathNameW(wide.as_ptr(), volume.as_mut_ptr(), capacity) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call above succeeded, so `volume` holds a NUL-terminated string.
        Ok(match unsafe { GetDriveTypeW(volume.as_ptr()) } {
            DRIVE_REMOTE => Filesystem::Network("a network drive".to_owned()),
            kind if kind < DRIVE_REMOVABLE => Filesystem::Unidentified,
            kind => Filesystem::Other(format!("drive type {kind}")),
        })
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    windows
)))]
mod platform {
    use std::io;
    use std::path::Path;

    use super::Filesystem;

    pub(super) fn identify(_path: &Path) -> io::Result<Filesystem> {
        Ok(Filesystem::Unidentified)
    }
}

#[cfg(test)]
mod tests;
