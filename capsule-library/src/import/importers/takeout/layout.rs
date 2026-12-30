//! Where the files of an export are, and which places are parts of one export (pipeline A3).
//!
//! A user has an export in many shapes: ZIP parts as they were downloaded, the same parts
//! extracted side by side, one merged tree, or a few of its folders. Four words tell them apart:
//!
//! - a **source** is a path the user named;
//! - a **root** is one place on disk that holds an export or a part of one: a ZIP, or the
//!   directory around `Google Photos`. A source can hold several, and several can be in one;
//! - a **folder** is a path below a root, such as `Google Photos/Trip`;
//! - a **group** is the roots that are taken for parts of one export. The same folder in two
//!   roots of a group is one folder, and in two groups it is two.
//!
//! Roots are grouped only on evidence: the names a download or an unpacker gives parts, or that
//! they are laid out as parts and hold nothing that contradicts it. One export never has two
//! files of one name in one folder, so two that differ keep their roots apart.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};

use capsule_core::import::scan::SourceRoot;

use super::{file_name_lower, split_trailing_dup};
use crate::import::archive::SourceFile;
use crate::import::importers::AdapterError;
use crate::import::roots::{SourceGone, unless_gone};
use crate::import::steady::is_unread;

/// How much of two files of one name and one length is compared. Two photos differ in it.
const COMPARED_BYTES: u64 = 1024 * 1024;

/// Which part of which export a name says it is: `takeout-20260101T000000Z-002.zip` is part 2 of
/// the export of that instant, and `…-1-002.zip` is numbered twice. A browser's `(1)` is dropped. A
/// name without the instant is somebody's own, and says nothing.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct PartName {
    pub(super) export: String,
    pub(super) numbers: Vec<u32>,
}

impl PartName {
    pub(super) fn parse(path: &Path) -> Option<Self> {
        let name = file_name_lower(path);
        let stem = name.strip_suffix(".zip").unwrap_or(&name);
        let stem = split_trailing_dup(stem).0;
        let mut fields = stem.trim_end().strip_prefix("takeout-")?.split('-');
        let export = fields.next()?;
        jiff::civil::DateTime::strptime("%Y%m%dt%H%M%Sz", export).ok()?;
        let numbers: Vec<u32> = fields.map(str::parse).collect::<Result<_, _>>().ok()?;
        (!numbers.is_empty()).then(|| Self {
            export: export.to_owned(),
            numbers,
        })
    }

    /// Its number, as [`missing_part`] writes one.
    pub(super) fn number(&self) -> String {
        let numbers: Vec<String> = self.numbers.iter().map(u32::to_string).collect();
        numbers.join("-")
    }
}

/// The first number that no part of an export has and a later one shows there must be, as the
/// name spells it. Which of two numbers counts the parts is not documented, so each may.
pub(super) fn missing_part(parts: &BTreeSet<Vec<u32>>) -> Option<String> {
    let mut following: BTreeMap<u32, BTreeSet<Vec<u32>>> = BTreeMap::new();
    for part in parts {
        if let Some((first, rest)) = part.split_first() {
            following.entry(*first).or_default().insert(rest.to_vec());
        }
    }
    let gap = (1..)
        .zip(following.keys())
        .find(|(due, found)| *found > due);
    if let Some((due, _)) = gap {
        return Some(due.to_string());
    }
    following
        .iter()
        .find_map(|(first, rest)| missing_part(rest).map(|part| format!("{first}-{part}")))
}

/// Whether `name` is the folder every part holds, as an unpacker names it: `Takeout`, and
/// `Takeout 2` or `Takeout (1)` when there is one already.
fn is_takeout_folder(name: &OsStr) -> bool {
    let name = name.to_string_lossy().to_lowercase();
    name.strip_prefix("takeout").is_some_and(|rest| {
        let number = rest.trim_start_matches([' ', '-', '_', '(']);
        let number = number.strip_suffix(')').unwrap_or(number);
        rest.is_empty() || (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Whether `name` is the folder of the photos in an export, which keeps its first word in every
/// language (`Google Photos`, `Google Fotos`). `Google Drive` is where a user keeps an export.
fn is_google_folder(name: &OsStr) -> bool {
    let name = name.to_string_lossy().to_lowercase();
    name.starts_with("google ") && !name.starts_with("google drive")
}

/// What shows where a root is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    /// A `Takeout` folder, which is the root.
    Takeout,
    /// A `Google Photos` folder, which is in the root.
    Google,
    /// Only the name of the part around it.
    Part,
    /// Nothing. The folder is known by where it is, and is no part of anything.
    Nothing,
}

/// The place in `parts[from..]` that shows the root, and what it is.
///
/// The user may keep an export below folders with names like the exporter's, so the last folder that
/// can be the one of the photos is, and a `Takeout` folder right above it is the exporter's own. One
/// further above is the user's: taken for the root, it would leave each part's own name in the
/// folders below it, and no folder would be the same in two parts. One with no folder of photos
/// below it counts, since the user may have named a few folders of an export only.
///
/// An album can have either name too. It is right in the folder of the photos and holds no folder.
fn mark(parts: &[Component<'_>], from: usize) -> Option<(usize, Mark)> {
    let is_takeout = |at: usize| is_takeout_folder(parts[at].as_os_str());
    let is_google = |at: usize| is_google_folder(parts[at].as_os_str());
    let is_album = |at: usize| at + 1 == parts.len() && at > 0 && is_google(at - 1);
    let mut below = (from..parts.len()).filter(|at| !is_album(*at));
    let google = below.clone().rfind(|at| is_google(*at));
    let takeout = match google {
        Some(google) if google > 0 && is_takeout(google - 1) => Some(google - 1),
        _ => below.find(|at| google.is_none_or(|google| *at > google) && is_takeout(*at)),
    };
    takeout
        .map(|at| (at, Mark::Takeout))
        .or_else(|| google.map(|at| (at, Mark::Google)))
}

/// The exporter's own folder around a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::import::importers) enum Marked<'a> {
    /// `Takeout`.
    Takeout(&'a Path),
    /// `Google Photos`, without a `Takeout` around it. Others have folders of such names.
    Google(&'a Path),
}

/// The exporter's own folder that `folder` is or is in. Only `source` and what is in it are looked at.
/// Without one, the whole path is.
pub(in crate::import::importers) fn export_folder<'a>(
    folder: &'a Path,
    source: Option<&Path>,
) -> Option<Marked<'a>> {
    let parts: Vec<Component<'_>> = folder.components().collect();
    let from = source.map_or(0, |source| source.components().count().saturating_sub(1));
    let (at, mark) = mark(&parts, from)?;
    let marked = folder.ancestors().nth(parts.len() - 1 - at)?;
    match mark {
        Mark::Takeout => Some(Marked::Takeout(marked)),
        Mark::Google => Some(Marked::Google(marked)),
        Mark::Part | Mark::Nothing => None,
    }
}

#[derive(Debug)]
struct Root {
    path: PathBuf,
    mark: Mark,
    /// The export the nearest part's name gives.
    export: Option<String>,
}

#[derive(Debug)]
struct Folder {
    root: usize,
    /// The folder below the root, from `Google Photos` on where that is in it.
    path: PathBuf,
}

/// What a file says about whether its root is of the same export as another.
#[derive(Debug, Clone, Copy)]
pub(super) enum Holds<'a> {
    /// A file that an export has once.
    File(&'a Path),
    /// One that is not to be imported. It says nothing if it cannot be read, so that a file which never
    /// reads can be left out.
    Excluded(&'a Path),
    /// The title of an album.
    Title(&'a str),
}

impl Holds<'_> {
    /// Whether the two may be one file of one export.
    ///
    /// # Errors
    ///
    /// One of them could not be read. Whether the roots share their records is not known then, and
    /// either answer would give photos the record of another, or none.
    fn agrees(self, other: Self, sources: &[SourceRoot]) -> Result<bool, AdapterError> {
        match (self, other) {
            (Self::File(a), Self::File(b)) => {
                same_content(a, b, sources)?.map_err(|error| AdapterError::NotCompared {
                    one: a.display().to_string(),
                    other: b.display().to_string(),
                    reason: error.to_string(),
                })
            }
            (Self::File(a) | Self::Excluded(a), Self::File(b) | Self::Excluded(b)) => {
                Ok(same_content(a, b, sources)?.unwrap_or(true))
            }
            (Self::Title(a), Self::Title(b)) => Ok(a == b),
            _ => Ok(false),
        }
    }
}

/// Whether two files are copies: of one length, and alike in their first [`COMPARED_BYTES`]. A
/// damaged archive entry is no copy. The inner error is of a file that could not be read.
///
/// # Errors
///
/// [`SourceGone`], when one cannot be read and the one of `sources` it is in is no longer there.
pub(super) fn same_content(
    a: &Path,
    b: &Path,
    sources: &[SourceRoot],
) -> Result<io::Result<bool>, SourceGone> {
    let read = |path: &Path| {
        let file = SourceFile::open(path)?;
        let length = file.len()?;
        let mut bytes = Vec::new();
        file.take(COMPARED_BYTES).read_to_end(&mut bytes)?;
        io::Result::Ok((length, bytes))
    };
    let start = |path: &Path| unless_gone(sources, path, read(path));
    Ok(match (start(a)?, start(b)?) {
        (Err(error), _) | (_, Err(error)) if is_unread(&error) => Err(error),
        (Ok(a), Ok(b)) => Ok(a == b),
        _ => Ok(false),
    })
}

/// One named file of a folder, as [`Layout::group`] is told of it.
pub(super) type Held<'a> = (usize, &'a str, Holds<'a>);

/// A folder of an export, whichever of its parts it is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct FolderOf<'a> {
    pub(super) path: &'a Path,
    group: usize,
}

/// Every folder of a run, its root and that root's group.
#[derive(Debug, Default)]
pub(super) struct Layout {
    roots: Vec<Root>,
    /// `group[root]` is the first root of the group it is in.
    group: Vec<usize>,
    folders: Vec<Folder>,
    known: BTreeMap<PathBuf, usize>,
}

impl Layout {
    /// The folder at `path`, which was found in `source`. Both are where they really are, so one
    /// folder reached twice is one.
    pub(super) fn folder(&mut self, source: &Path, path: &Path) -> usize {
        if let Some(known) = self.known.get(path) {
            return *known;
        }
        let parts: Vec<Component<'_>> = path.components().collect();
        let upto = |end: usize| parts[..end].iter().collect::<PathBuf>();
        let below = |start: usize| parts[start..].iter().collect::<PathBuf>();
        let named = |end: usize| {
            let mut above = parts[..end].iter().enumerate().rev();
            above.find_map(|(at, part)| Some((at, PartName::parse(Path::new(part))?)))
        };
        // What is inside the source says more than what the user keeps it in.
        let found = mark(&parts, source.components().count()).or_else(|| mark(&parts, 0));
        let (root, mark, inside, export) = match (found, named(parts.len())) {
            (Some((at, Mark::Takeout)), _) => {
                (upto(at + 1), Mark::Takeout, below(at + 1), named(at))
            }
            (Some((at, mark)), _) => (upto(at), mark, below(at), named(at)),
            (None, Some((at, part))) => (upto(at + 1), Mark::Part, below(at + 1), Some((at, part))),
            (None, None) => (path.to_owned(), Mark::Nothing, PathBuf::new(), None),
        };
        let export = export.map(|(_, part)| part.export);
        let of = self.roots.iter().position(|known| known.path == root);
        let root = of.unwrap_or_else(|| {
            self.roots.push(Root {
                path: root,
                mark,
                export,
            });
            self.group.push(self.roots.len() - 1);
            self.roots.len() - 1
        });
        self.folders.push(Folder { root, path: inside });
        self.known.insert(path.to_owned(), self.folders.len() - 1);
        self.folders.len() - 1
    }

    /// The folder of the export that `folder` is.
    pub(super) fn of(&self, folder: usize) -> FolderOf<'_> {
        let Folder { root, path } = &self.folders[folder];
        FolderOf {
            path,
            group: self.group[*root],
        }
    }

    /// The root `folder` is in.
    pub(super) fn root(&self, folder: usize) -> usize {
        self.folders[folder].root
    }

    /// Whether something shows which root `folder` is in, so that its path means the same in
    /// another root.
    pub(super) fn is_marked(&self, folder: usize) -> bool {
        self.roots[self.root(folder)].mark != Mark::Nothing
    }

    /// Find the roots that are parts of one export, given every file and the `sources` they are in.
    pub(super) fn group(
        &mut self,
        files: &[Held<'_>],
        sources: &[SourceRoot],
    ) -> Result<(), AdapterError> {
        // Unpacked beside each other: `Takeout`, `Takeout 2`.
        let mut beside: BTreeMap<&Path, Vec<usize>> = BTreeMap::new();
        // Named for one export.
        let mut named: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (at, root) in self.roots.iter().enumerate() {
            if let (Mark::Takeout, Some(parent)) = (root.mark, root.path.parent()) {
                beside.entry(parent).or_default().push(at);
            }
            if let Some(export) = &root.export {
                named.entry(export).or_default().push(at);
            }
        }
        let only_export = (named.len() == 1).then(|| named.values().flatten().copied().collect());
        let steps: Vec<Vec<usize>> = beside.into_values().chain(named.into_values()).collect();
        for roots in steps {
            self.join(&roots, files, sources)?;
        }
        // Renamed parts say nothing of themselves. With one export among the names they can only
        // be of that one, and between several only a name tells.
        let unnamed: Vec<usize> = (0..self.roots.len())
            .filter(|at| {
                let root = &self.roots[*at];
                root.export.is_none() && root.mark != Mark::Nothing
            })
            .collect();
        let with_export: Vec<usize> = only_export.unwrap_or_default();
        let all: Vec<usize> = unnamed.iter().chain(&with_export).copied().collect();
        if !self.join(&all, files, sources)? {
            self.join(&unnamed, files, sources)?;
        }
        Ok(())
    }

    /// Make one group of the groups `roots` are in, unless two of their files show that they are
    /// of different exports. Says whether they are one now.
    fn join(
        &mut self,
        roots: &[usize],
        files: &[Held<'_>],
        sources: &[SourceRoot],
    ) -> Result<bool, AdapterError> {
        let groups: BTreeSet<usize> = roots.iter().map(|root| self.group[*root]).collect();
        if groups.len() < 2 {
            return Ok(true);
        }
        let mut seen: BTreeMap<(&Path, &str), (usize, Holds<'_>)> = BTreeMap::new();
        for (folder, name, holds) in files {
            let of = self.of(*folder);
            if !groups.contains(&of.group) {
                continue;
            }
            let (group, first) = *seen.entry((of.path, name)).or_insert((of.group, *holds));
            if group != of.group && !first.agrees(*holds, sources)? {
                tracing::info!(
                    folder = %of.path.display(),
                    roots = ?groups.iter().map(|at| &self.roots[*at].path).collect::<Vec<_>>(),
                    "takeout import: these are different exports, and share no records"
                );
                return Ok(false);
            }
        }
        let first = *groups.first().expect("there are two");
        for group in &mut self.group {
            if groups.contains(group) {
                *group = first;
            }
        }
        tracing::info!(
            roots = ?groups.iter().map(|at| &self.roots[*at].path).collect::<Vec<_>>(),
            "takeout import: these are parts of one export"
        );
        Ok(true)
    }
}
