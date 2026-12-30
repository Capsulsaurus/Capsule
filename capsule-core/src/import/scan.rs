use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::domain::{DetectionMethod, MemberRole, StackType};
use crate::import::group::photo_of_sidecar;
use crate::metadata::AssetType;

/// One logical "unit" of import — either a standalone file or a set of
/// related files (RAW+JPEG pair, Live Photo HEIC+MOV, etc.).
#[derive(Debug, Clone)]
pub struct ImportCandidate {
    /// All source file paths belonging to this candidate.
    pub source_paths: Vec<PathBuf>,
    /// Detected media type (of the primary member).
    pub detected_type: AssetType,
    /// Stack type, present when the candidate forms a multi-file stack.
    pub stack_type: Option<StackType>,
    /// How the stack relationship was detected.
    pub detection_method: Option<DetectionMethod>,
    /// Unique key for this stack group within its source directory.
    pub detection_key: Option<String>,
    /// Ordered list of (path, member role) for every file in the candidate.
    pub members: Vec<(PathBuf, MemberRole)>,
}

impl ImportCandidate {
    /// Returns the primary path (first `Primary` role member, or `source_paths[0]`).
    pub fn primary_path(&self) -> &PathBuf {
        self.members
            .iter()
            .find(|(_, r)| *r == MemberRole::Primary)
            .map_or(&self.source_paths[0], |(p, _)| p)
    }

    /// The photo of this candidate that `path`, one of its files, is attached to: the one its name
    /// names, else the primary. `None` for a file that is not a sidecar, and in a candidate that
    /// has no photo.
    pub fn photo_of(&self, path: &Path) -> Option<&PathBuf> {
        let is_sidecar = |role: &MemberRole| *role == MemberRole::Sidecar;
        let role = self.members.iter().find(|(p, _)| p == path)?.1;
        if !is_sidecar(&role) || self.members.iter().all(|(_, role)| is_sidecar(role)) {
            return None;
        }
        let photos = self.members.iter().filter(|(_, role)| !is_sidecar(role));
        photo_of_sidecar(path, photos.map(|(p, _)| p)).or_else(|| Some(self.primary_path()))
    }
}

/// Why a file the source read did not become a candidate is reported instead (pipeline S1:
/// every file is either imported or reported).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanNote {
    /// An exporter's metadata sidecar that describes no file of the export.
    SidecarWithoutPair,
    /// An exporter's metadata sidecar that fits more than one file, or one of what may be another
    /// export. It is given to none of them, because its caption, time and place would be signed.
    AmbiguousSidecar,
    /// An exporter's metadata sidecar that could not be read or parsed; carries the reason. The
    /// file it stands beside imports without the sidecar's metadata where that is damaged, and not at
    /// all where it could not be read ([`ScanResult::unread`]).
    UnreadableSidecar(String),
    /// The manifest of a Capsule export that a failing read kept from being known; carries the
    /// reason. What it lists is not known, so names alone decided which XMP files are the export's
    /// own, and one that the user attached may have been left out.
    UnreadableManifest(String),
    /// A file the import was told to leave out.
    Excluded,
    /// A symbolic link to a folder. What it leads to is not read.
    LinkedFolder,
    /// A folder that could not be read to its end; carries the reason. What it holds beyond the
    /// files that were found is not known.
    UnreadableFolder(String),
    /// A file that is never imported, in a run that names it all the same: one that relocates, whose
    /// user may delete the source after it.
    NeverImported,
}

/// A place the files of a scan came from, for telling later whether it is still there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRoot {
    pub path: PathBuf,
    /// The file system it was on, where the platform says so. The folder a share was mounted on is
    /// still there when the share is not, but on another file system.
    pub device: Option<u64>,
}

/// Output of Phase 1 (scan).
#[derive(Debug, Default)]
pub struct ScanResult {
    pub candidates: Vec<ImportCandidate>,
    /// Files that are not candidates and are reported all the same, sorted by path.
    pub notes: Vec<(PathBuf, ScanNote)>,
    /// The sources that were there when the scan began. Empty for files that an adapter staged.
    pub roots: Vec<SourceRoot>,
    /// What was passed over because it is never imported, sorted: folder metadata of an operating
    /// system, special folders such as `.git`, which were not looked into, and what is neither a
    /// file nor a folder.
    pub passed_over: Vec<PathBuf>,
    /// The candidates' files that are not to be imported in this run, with the reason: a failing disk
    /// or connection kept the scan from reading what would be signed of them. To import them as files
    /// that say nothing would keep it so for good. The same command takes them once they read.
    pub unread: BTreeMap<PathBuf, String>,
}

impl ScanResult {
    pub fn total_files(&self) -> usize {
        self.candidates.iter().map(|c| c.source_paths.len()).sum()
    }
}
