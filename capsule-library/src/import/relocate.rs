//! Which files a relocating import may rename into the library, and the renames themselves (SSoT:
//! import/pipeline § Relocating).
//!
//! The file that is imported is the user's own, and may be the only one there is. So nothing here
//! can delete it: an [`InPlace`] is a path and what the file system said of the file, and dropping
//! it does nothing. A file is only ever renamed, to a name that is free, on one file system.

use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use thiserror::Error;
use uuid::Uuid;

use crate::import::archive::archive_of;
use crate::import::enrichment::SourceMetadataIndex;
use crate::import::planner::ImportActionPlan;
use crate::import::staging::ReadError;
use crate::lifecycle::source_extension;

/// Why a relocating import leaves a file where it is. Nothing of the file was changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LeftInPlace {
    /// It is a symbolic link, or the file is reached through one that names it.
    #[error("it is a symbolic link, and the file it leads to was not moved")]
    Link,
    /// Another name leads to the same file, and a change through that one would change the library.
    #[error("it has more than one hard link, so another name leads to the same file")]
    HardLinked,
    /// It is a device, a pipe or a socket.
    #[error("it is not a plain file")]
    NotAFile,
    /// Its owner is not that of the library.
    #[error("it belongs to another user than the library does")]
    OtherOwner,
    /// A file cannot be renamed out of a folder that cannot be written.
    #[error("its folder cannot be written to, so the file cannot be moved out of it")]
    FolderNotWritable,
    /// A rename does not cross file systems, and nothing is copied in its place.
    #[error("it is on another file system or mount than the library, and only a rename moves it")]
    OtherFilesystem,
    /// The library, or an older version of it, takes a file with this ending for one of its own.
    #[error("the library takes files with this ending for its own, and could delete it")]
    ReservedName,
    /// With the library's own name for it before it, its ending is longer than a file name can be.
    #[error("its ending is too long for the name it would have in the library")]
    NameTooLong,
    /// It is in another Capsule library, which needs it.
    #[error("it is in another Capsule library, which would be damaged without it")]
    OtherLibrary,
    /// Its name or its folder says that it is never imported.
    #[error(
        "it is of a kind that is never imported, such as .DS_Store, a name that begins with ._, or \
         what a .git or .dra folder holds"
    )]
    NeverImported,
    /// The main file of its group stays, and the group stays with it.
    #[error("the main file of its group stays where it is")]
    WithPrimary,
}

impl LeftInPlace {
    /// Its name in `--json`.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Link => "symbolic_link",
            Self::HardLinked => "hard_linked",
            Self::NotAFile => "not_a_file",
            Self::OtherOwner => "other_owner",
            Self::FolderNotWritable => "folder_not_writable",
            Self::OtherFilesystem => "other_filesystem",
            Self::ReservedName => "reserved_name",
            Self::NameTooLong => "name_too_long",
            Self::OtherLibrary => "other_library",
            Self::NeverImported => "never_imported",
            Self::WithPrimary => "with_primary",
        }
    }
}

/// Why nothing of a source can be relocated. The run is refused before its first file.
#[derive(Debug, Error)]
pub enum CannotRelocate {
    /// This system has no rename that is known to be safe for it.
    #[error("moving files in place is not supported on this system")]
    Unsupported,
    /// The library's file system cannot give a file its old name back without the danger of
    /// replacing another one.
    #[error(
        "the file system of the library can neither rename without replacing nor make hard links, so \
         a file could not be put back safely; import without --relocate"
    )]
    NoSafeRename,
    /// A file inside an archive has no place of its own.
    #[error("a file inside {} cannot be moved in place, only copied; run the import without --relocate", .0.display())]
    Archive(PathBuf),
    /// The files come with records that only their importer reads, or are copies it made.
    #[error(
        "an export or a camera cannot be moved in place, only copied, because its files belong \
         together with its records; run the import without --relocate"
    )]
    Exporter,
    /// The library is in the source, or the source in the library.
    #[error(
        "{} is the library, contains it or lies in it; choose a source and a library that are apart",
        .0.display()
    )]
    Library(PathBuf),
    /// The source is on another file system or another mount than the library.
    #[error(
        "{} is on another file system or mount than the library {}, and a file can only be moved in \
         place within one; put the library on that one, or import without --relocate",
        .source_path.display(), .library.display()
    )]
    OtherFilesystem {
        /// The source.
        source_path: PathBuf,
        /// The library.
        library: PathBuf,
    },
    /// A streaming import gives up local originals, which here are the only ones.
    #[error("a streaming import cannot move files in place")]
    Streaming,
    /// The source or the library could not be looked at.
    #[error("{}: {error}", .path.display())]
    Io {
        /// What was looked at.
        path: PathBuf,
        /// Why it failed.
        error: io::Error,
    },
}

/// What tells one state of one file from another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Identity {
    dev: u64,
    ino: u64,
    links: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Identity {
    #[cfg(unix)]
    pub(crate) fn of(meta: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            links: meta.nlink(),
            len: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }

    /// Only a Unix system tells files apart, and [`Volume::of`] refuses the others.
    #[cfg(not(unix))]
    pub(crate) fn of(meta: &Metadata) -> Self {
        Self {
            dev: 0,
            ino: 0,
            links: 0,
            len: meta.len(),
            modified: (0, 0),
            changed: (0, 0),
        }
    }

    pub(crate) fn is_same_file(&self, other: &Self) -> bool {
        (self.dev, self.ino) == (other.dev, other.ino)
    }

    /// Whether this is one of several names of the file `other`, so that one can go.
    pub(crate) fn is_second_name_of(&self, other: &Self) -> bool {
        self.is_same_file(other) && self.links > 1
    }

    /// Whether `other` is this file with nothing written to it since. A rename itself changes the
    /// time of the last change of status, so that is left out.
    pub(crate) fn is_unwritten(&self, other: &Self) -> bool {
        self.is_same_file(other) && self.len == other.len && self.modified == other.modified
    }
}

/// A source file that is imported from where it is, as it was when it was first looked at.
///
/// Dropping it does nothing, and it has no way to delete the file.
#[derive(Debug)]
pub(crate) struct InPlace {
    path: PathBuf,
    identity: Identity,
}

impl InPlace {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the file at the path is still the one that was looked at, unchanged.
    pub(crate) fn is_unchanged(&self) -> io::Result<bool> {
        Ok(Identity::of(&fs::symlink_metadata(&self.path)?) == self.identity)
    }

    /// Open it for reading, to be held until it is in the library. `None` when it is another file,
    /// or was changed.
    pub(crate) fn open(self) -> io::Result<Option<HeldOpen>> {
        let file = File::open(&self.path)?;
        let is_it = Identity::of(&file.metadata()?) == self.identity && self.is_unchanged()?;
        Ok(is_it.then_some(HeldOpen { place: self, file }))
    }
}

/// An [`InPlace`] that is held open. Dropping it closes it and does nothing else.
#[derive(Debug)]
pub(crate) struct HeldOpen {
    place: InPlace,
    pub(crate) file: File,
}

impl HeldOpen {
    pub(crate) fn path(&self) -> &Path {
        &self.place.path
    }

    /// Whether the open file and what is at the path are both still the file that was looked at,
    /// unchanged.
    pub(crate) fn is_unchanged(&self) -> io::Result<bool> {
        let open = Identity::of(&self.file.metadata()?);
        Ok(open == self.place.identity && self.place.is_unchanged()?)
    }

    /// Whether `there` is this file, whatever was written to it.
    pub(crate) fn is(&self, there: &Identity) -> bool {
        self.place.identity.is_same_file(there)
    }

    /// Whether the file that is now at `to` is this one, and nobody wrote to it.
    pub(crate) fn is_now_at(&self, to: &Path) -> io::Result<bool> {
        let there = Identity::of(&fs::symlink_metadata(to)?);
        let open = Identity::of(&self.file.metadata()?);
        Ok(self.place.identity.is_unwritten(&there) && self.place.identity.is_unwritten(&open))
    }
}

/// The file that makes a folder a Capsule library.
const LIBRARY_MARK: &str = ".library/version.cbor";

/// Where the library is, for telling which files a rename can reach.
#[derive(Debug)]
pub(crate) struct Volume {
    root: PathBuf,
    /// The folders of the library itself: its root, and those in it that can be links to elsewhere.
    own: Vec<OwnFolder>,
    media: Mounted,
    /// What is known of each folder of the source.
    within: Mutex<HashMap<PathBuf, Within>>,
}

/// A folder that the library keeps its files in.
#[derive(Debug)]
struct OwnFolder {
    path: PathBuf,
    id: (u64, u64),
}

/// What library a folder lies in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Within {
    None,
    /// The one that is imported into.
    This,
    Another,
}

/// The file system a file is on, and the mount it is reached through where the system tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mounted {
    dev: u64,
    mount: Option<u64>,
}

/// What of a file decides whether it can be relocated.
#[derive(Debug, Clone, Copy)]
struct Facts {
    is_link: bool,
    is_file: bool,
    links: u64,
    owner: u32,
    on: Mounted,
    folder_writable: bool,
}

/// Why a file with these `facts` stays, in a library whose files belong to `owner` and are on
/// `media`.
fn left_for(facts: Facts, owner: u32, media: Mounted) -> Option<LeftInPlace> {
    if facts.is_link {
        Some(LeftInPlace::Link)
    } else if !facts.is_file {
        Some(LeftInPlace::NotAFile)
    } else if facts.on != media {
        Some(LeftInPlace::OtherFilesystem)
    } else if facts.links > 1 {
        Some(LeftInPlace::HardLinked)
    } else if facts.owner != owner {
        Some(LeftInPlace::OtherOwner)
    } else if !facts.folder_writable {
        Some(LeftInPlace::FolderNotWritable)
    } else {
        None
    }
}

/// The longest file name of every file system that a library is likely to be on, in bytes.
const LONGEST_NAME: usize = 255;

/// Why the name of `path` keeps it from being an original of the library, which is called
/// `{asset id}.{ext}`: it is one the library uses for its records, one that
/// a version before this mode deletes from `media/` as a leftover once it is old, or longer than a name
/// can be.
fn left_for_its_name(path: &Path) -> Option<LeftInPlace> {
    let ext = source_extension(path);
    let id = uuid::fmt::Simple::LENGTH;
    if matches!(ext.as_str(), "cbor" | "tmp") {
        Some(LeftInPlace::ReservedName)
    } else if id + 1 + ext.len() > LONGEST_NAME {
        Some(LeftInPlace::NameTooLong)
    } else {
        None
    }
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> CannotRelocate + '_ {
    move |error| CannotRelocate::Io {
        path: path.to_path_buf(),
        error,
    }
}

/// The folder a file is in, which is empty for a bare file name.
fn folder_of(path: &Path) -> &Path {
    match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    }
}

impl Volume {
    /// The volume of the library at `root`.
    ///
    /// # Errors
    ///
    /// This system cannot relocate, or the library could not be looked at.
    pub(crate) fn of(root: &Path) -> Result<Self, CannotRelocate> {
        if cfg!(not(unix)) {
            return Err(CannotRelocate::Unsupported);
        }
        let media = root.join("media");
        // A library that was never written to has no folder for media yet.
        let media = if media.is_dir() {
            media
        } else {
            root.to_path_buf()
        };
        let mut own = Vec::new();
        for path in [
            root.to_path_buf(),
            root.join("media"),
            root.join(".library"),
        ] {
            match fs::metadata(&path) {
                Ok(meta) => own.push(OwnFolder {
                    id: system::id(&meta),
                    path,
                }),
                Err(error) if error.kind() == ErrorKind::NotFound && path != root => {}
                Err(error) => return Err(at(&path)(error)),
            }
        }
        Ok(Self {
            root: root.to_path_buf(),
            own,
            media: mounted_folder(&media).map_err(at(&media))?,
            within: Mutex::default(),
        })
    }

    /// The library that `folder` is or lies in, whatever links or mounts it is named through.
    fn within(&self, folder: &Path) -> io::Result<Within> {
        let known = |within: &Mutex<HashMap<PathBuf, Within>>| {
            let within = within.lock().unwrap_or_else(PoisonError::into_inner);
            within.get(folder).copied()
        };
        if let Some(known) = known(&self.within) {
            return Ok(known);
        }
        let mut found = Within::None;
        for above in fs::canonicalize(folder)?.ancestors() {
            let id = system::id(&fs::metadata(above)?);
            if self.own.iter().any(|own| own.id == id) {
                found = Within::This;
                break;
            }
            if found == Within::None && above.join(LIBRARY_MARK).try_exists()? {
                found = Within::Another;
            }
        }
        let mut within = self.within.lock().unwrap_or_else(PoisonError::into_inner);
        within.insert(folder.to_path_buf(), found);
        Ok(found)
    }

    /// Whether `folder` is the library or lies in it.
    fn holds(&self, folder: &Path) -> io::Result<bool> {
        Ok(self.within(folder)? == Within::This)
    }

    /// Whether a folder of the library is the folder with the id `folder` or lies in it.
    fn lies_in(&self, folder: (u64, u64)) -> io::Result<bool> {
        for own in &self.own {
            if lies_in(&own.path, folder)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Refuse `source` as a whole if nothing in it can be relocated.
    fn check(&self, source: &Path) -> Result<(), CannotRelocate> {
        if archive_of(source).is_some() {
            return Err(CannotRelocate::Archive(source.to_path_buf()));
        }
        let meta = fs::metadata(source).map_err(at(source))?;
        let contains = meta.is_dir() && self.lies_in(system::id(&meta)).map_err(at(source))?;
        let folder = if meta.is_dir() {
            source
        } else {
            folder_of(source)
        };
        if contains || self.holds(folder).map_err(at(source))? {
            return Err(CannotRelocate::Library(source.to_path_buf()));
        }
        // Of a link to a file, the file that is named: the link itself is that file's outcome.
        self.check_mount(folder)
    }

    fn check_mount(&self, folder: &Path) -> Result<(), CannotRelocate> {
        if mounted_folder(folder).map_err(at(folder))? != self.media {
            return Err(CannotRelocate::OtherFilesystem {
                source_path: folder.to_path_buf(),
                library: self.root.clone(),
            });
        }
        Ok(())
    }

    /// Why the file at `path` cannot be relocated, if so. One that cannot be looked at fails when it
    /// is read.
    pub(crate) fn leaves(&self, path: &Path) -> Option<LeftInPlace> {
        match self.inspect(path) {
            Err(ReadError::Left(reason)) => Some(reason),
            _ => None,
        }
    }

    /// Look at the file at `path`: what it is now, or why it stays.
    ///
    /// # Errors
    ///
    /// It could not be looked at, or it stays ([`ReadError::Left`]).
    pub(crate) fn inspect(&self, path: &Path) -> Result<InPlace, ReadError> {
        let meta = fs::symlink_metadata(path)?;
        let left = if self.within(folder_of(path))? == Within::Another {
            Some(LeftInPlace::OtherLibrary)
        } else if let Some(named) = left_for_its_name(path) {
            Some(named)
        } else {
            let root = fs::metadata(&self.root)?;
            let facts = Facts {
                is_link: meta.is_symlink(),
                is_file: meta.is_file(),
                links: system::links(&meta),
                owner: system::owner(&meta),
                on: system::mounted(path)?,
                folder_writable: system::is_writable(folder_of(path)),
            };
            left_for(facts, system::owner(&root), self.media)
        };
        if let Some(reason) = left {
            tracing::info!(path = %path.display(), reason = reason.code(), "import: the file is left where it is");
            return Err(ReadError::Left(reason));
        }
        Ok(InPlace {
            path: path.to_path_buf(),
            identity: Identity::of(&meta),
        })
    }

    /// Whether a file of this library can be given its old name back without replacing another: try
    /// it on a file of its own.
    fn try_put_back(&self) -> Result<(), CannotRelocate> {
        let staging = self.root.join(".library").join("staging");
        fs::create_dir_all(&staging).map_err(at(&staging))?;
        let from = staging.join(Uuid::now_v7().simple().to_string());
        let to = staging.join(Uuid::now_v7().simple().to_string());
        fs::write(&from, b"").map_err(at(&from))?;
        let tried = rename_back(&from, &to);
        // What stays of the two is scratch, and the next open removes it.
        let _ = fs::remove_file(&from);
        let _ = fs::remove_file(&to);
        tried.map_err(|error| {
            tracing::error!(%error, "import: this file system has no rename that replaces nothing");
            CannotRelocate::NoSafeRename
        })
    }
}

/// Where the folder at `path` is, through any link that names it.
fn mounted_folder(path: &Path) -> io::Result<Mounted> {
    system::mounted(&fs::canonicalize(path)?)
}

/// Whether `path` is the folder with the id `folder` or lies in it, by the folders themselves.
fn lies_in(path: &Path, folder: (u64, u64)) -> io::Result<bool> {
    for above in fs::canonicalize(path)?.ancestors() {
        if system::id(&fs::metadata(above)?) == folder {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Refuse to relocate `sources` into the library at `root` where nothing in them could be: before
/// they are scanned, which for a large source takes long.
///
/// # Errors
///
/// [`CannotRelocate`].
#[tracing::instrument(skip_all, fields(root = %root.display(), sources = sources.len()))]
pub fn check_relocation(sources: &[PathBuf], root: &Path) -> Result<(), CannotRelocate> {
    let volume = Volume::of(root)?;
    sources.iter().try_for_each(|source| volume.check(source))
}

/// The volume to relocate the files of `plan` on, where they may be relocated at all. `source` is
/// what the adapter that read them says of them.
///
/// # Errors
///
/// [`CannotRelocate`]. Nothing of the plan was touched, and nothing of it may be.
pub(crate) fn volume_for(
    plan: &ImportActionPlan,
    source: &SourceMetadataIndex,
    root: &Path,
) -> Result<Volume, CannotRelocate> {
    let volume = Volume::of(root)?;
    if !source.is_empty() || source.staged_copies() {
        return Err(CannotRelocate::Exporter);
    }
    for source in &plan.roots {
        // The folder of a file that is a source is a root too, so what it contains does not count.
        let is_dir = fs::metadata(&source.path).is_ok_and(|meta| meta.is_dir());
        if is_dir {
            volume.check_mount(&source.path)?;
        }
    }
    for path in plan.actions.iter().flat_map(|(c, _)| &c.source_paths) {
        if let Some(archive) = archive_of(path) {
            return Err(CannotRelocate::Archive(archive.to_path_buf()));
        }
        // A folder that is gone is told of as the file's own failure.
        if volume.holds(folder_of(path)).unwrap_or(false) {
            return Err(CannotRelocate::Library(path.clone()));
        }
    }
    volume.try_put_back()?;
    Ok(volume)
}

// ── Renames ─────────────────────────────────────────────────────────────────

/// Give the source file `from` the name `to` in the library, which the caller made up and nobody
/// else knows. Fails with [`ErrorKind::AlreadyExists`] where there is something at `to`, and with
/// [`ErrorKind::CrossesDevices`] where the two are on different file systems.
pub(crate) fn rename_in(from: &Path, to: &Path) -> io::Result<()> {
    match system::rename_to_free(from, to) {
        Err(error) if has_no_such_rename(&error) => {
            // The library is locked and the name is a new id, so nothing appears there meanwhile.
            match fs::symlink_metadata(to) {
                Ok(_) => Err(ErrorKind::AlreadyExists.into()),
                Err(error) if error.kind() == ErrorKind::NotFound => fs::rename(from, to),
                Err(error) => Err(error),
            }
        }
        renamed => renamed,
    }
}

/// Give the library file `from` the name `to` outside the library, where others write too, in a way
/// that never replaces what is there. A process that is killed in between can leave both names on
/// the one file, and never neither.
pub(crate) fn rename_back(from: &Path, to: &Path) -> io::Result<()> {
    match system::rename_to_free(from, to) {
        Err(error) if has_no_such_rename(&error) => {
            fs::hard_link(from, to)?;
            steps::reach(steps::Step::Linked)?;
            fs::remove_file(from)
        }
        renamed => renamed,
    }
}

/// Whether `error` says that the file system or the kernel has no rename that refuses to replace, as
/// ZFS before 2.2 and several FUSE file systems.
fn has_no_such_rename(error: &io::Error) -> bool {
    error.kind() == ErrorKind::Unsupported
}

#[cfg(unix)]
mod system {
    use std::fs::{self, Metadata};
    use std::io;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::Path;

    use rustix::fs::{Access, AtFlags, CWD, accessat};

    use super::Mounted;

    pub(super) fn id(meta: &Metadata) -> (u64, u64) {
        (meta.dev(), meta.ino())
    }

    pub(super) fn links(meta: &Metadata) -> u64 {
        meta.nlink()
    }

    pub(super) fn owner(meta: &Metadata) -> u32 {
        meta.uid()
    }

    pub(super) fn is_writable(folder: &Path) -> bool {
        accessat(
            CWD,
            folder,
            Access::WRITE_OK | Access::EXEC_OK,
            AtFlags::empty(),
        )
        .is_ok()
    }

    /// Where the file at `path` is. A link is looked at itself: the caller resolves a folder first.
    pub(super) fn mounted(path: &Path) -> io::Result<Mounted> {
        Ok(Mounted {
            dev: fs::symlink_metadata(path)?.dev(),
            mount: mount_id(path),
        })
    }

    /// The mount `path` is reached through. `None` where the kernel does not say, before Linux 5.8:
    /// the rename then finds out.
    #[cfg(target_os = "linux")]
    fn mount_id(path: &Path) -> Option<u64> {
        use rustix::fs::{StatxFlags, statx};
        let found = statx(CWD, path, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::MNT_ID).ok()?;
        let told = StatxFlags::from_bits_retain(found.stx_mask).contains(StatxFlags::MNT_ID);
        told.then_some(found.stx_mnt_id)
    }

    #[cfg(not(target_os = "linux"))]
    fn mount_id(_: &Path) -> Option<u64> {
        None
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    pub(super) fn rename_to_free(from: &Path, to: &Path) -> io::Result<()> {
        use rustix::fs::{RenameFlags, renameat_with};
        use rustix::io::Errno;
        #[cfg(test)]
        if super::steps::has_no_rename_to_free() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
            Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
                Err(io::ErrorKind::Unsupported.into())
            }
            renamed => Ok(renamed?),
        }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )))]
    pub(super) fn rename_to_free(_: &Path, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Nothing is relocated here ([`Volume::of`] refuses), so none of this is reached.
#[cfg(not(unix))]
mod system {
    use std::fs::Metadata;
    use std::io;
    use std::path::Path;

    use super::Mounted;

    pub(super) fn id(_: &Metadata) -> (u64, u64) {
        (0, 0)
    }

    pub(super) fn links(_: &Metadata) -> u64 {
        1
    }

    pub(super) fn owner(_: &Metadata) -> u32 {
        0
    }

    pub(super) fn is_writable(_: &Path) -> bool {
        false
    }

    pub(super) fn mounted(_: &Path) -> io::Result<Mounted> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn rename_to_free(_: &Path, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

// ── Steps ───────────────────────────────────────────────────────────────────

/// The points between which a relocation can be cut, for the tests to cut it at. Nothing of it is in
/// a build that is not a test.
#[cfg(not(test))]
pub(crate) mod steps {
    use std::io;

    #[derive(Clone, Copy)]
    pub(crate) enum Step {
        Record,
        Flush,
        Stage,
        Records,
        FlushRecords,
        Original,
        FlushLibrary,
        FlushSource,
        Chain,
        FlushChain,
        Index,
        Settle,
        PutBack,
        Linked,
        FlushBack,
        RemoveRecords,
    }

    #[derive(Clone, Copy)]
    pub(crate) enum Fault {
        Listing,
        RenameReports,
        Look,
    }

    #[inline]
    #[expect(clippy::unnecessary_wraps, reason = "a test makes it fail")]
    pub(crate) fn reach(_: Step) -> io::Result<()> {
        Ok(())
    }

    #[inline]
    #[expect(clippy::unnecessary_wraps, reason = "a test makes it fail")]
    pub(crate) fn fails(_: Fault) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod steps;

#[cfg(test)]
mod tests;
