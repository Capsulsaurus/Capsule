use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use capsule_core::domain::{DetectionMethod, MemberRole, StackType};
use capsule_core::import::group::{attach_sidecars, group_by_stem, may_be_sidecar};
use capsule_core::import::scan::{ImportCandidate, ScanNote, ScanResult, SourceRoot};
use capsule_core::import::special::SpecialDirectoryStatus;
use capsule_core::metadata::AssetType;

use crate::import::enrichment::SourceMetadataIndex;
use crate::import::exclude::{Excluder, Exclusions};
use crate::import::importers::capsule_export;
use crate::import::importers::signs::{self, ForeignExports};
use crate::import::roots::SourceGone;
use crate::import::steady::waits_on;
use crate::import::walk::{Met, walk as walk_source};
use crate::progress::{Phase, Progress};

mod live_photo;

/// Phase 1 — scan source directories and build a list of `ImportCandidate`s.
///
/// **Every regular file is a candidate, whatever its extension** (SSoT: thumbnails § Media Is
/// Rawshift's — "every file is kept"). Codec coverage and extension recognition decide grouping
/// and derivatives, never admission: a video, a HEIC, a zero-byte file or a file with an
/// unrecognised or missing extension is backed up byte for byte like a JPEG. The only files
/// left out are the operating system's own folder metadata (`is_os_folder_metadata`) and the
/// contents of special directories (`.git`, DaVinci Resolve), none of which is a user original.
/// They are in [`ScanResult::passed_over`].
///
/// What the walk cannot read is never dropped silently. A path it cannot look at (a vanished file,
/// a link that leads nowhere, a missing source) becomes a candidate, which the planner then reports
/// as a `SkipError`. A folder it cannot list to its end is a [`ScanNote::UnreadableFolder`]. A
/// source that goes away during the scan ends it with [`SourceGone`].
///
/// A path that overlapping sources reach more than once is one file of the result.
///
/// Responsibilities:
/// - Recursive traversal, skipping special directories (`.git`, DaVinci).
/// - Live Photo pairing: a still and a clip that carry one identifier (`live_photo`).
/// - Filename-stem grouping for RAW/JPEG pairs (delegated to `group_by_stem`).
/// - Standalone files for everything else.
///
/// A symbolic link to a folder is not followed, and is named in [`ScanResult::notes`].
pub fn scan(
    source_paths: &[PathBuf],
) -> Result<ScanResult, Box<dyn std::error::Error + Send + Sync>> {
    scan_excluding(source_paths, &Exclusions::default())
}

/// [`scan`], but for the files `exclusions` match. Each of those is named in
/// [`ScanResult::notes`], and is neither read nor grouped with another file. A folder that is left
/// out is still walked, to name what it holds.
///
/// It returns no metadata, so the sidecars of Capsule's own export are files like any other to it.
/// [`scan_with_records`] reads them.
pub fn scan_excluding(
    source_paths: &[PathBuf],
    exclusions: &Exclusions,
) -> Result<ScanResult, Box<dyn std::error::Error + Send + Sync>> {
    let progress = Progress::default();
    Ok(walk(source_paths, exclusions, &progress)?.group(&progress)?)
}

/// [`scan_excluding`], and the metadata that the sidecars of Capsule's own export hold for the files
/// beside them (`importers::capsule_export`). Those sidecars and the export's own files are no candidates.
///
/// # Errors
///
/// [`ExportFound`](signs::ExportFound), when the sources hold the export of another service and
/// `foreign` does not say that it is ordinary files. [`SourceGone`].
pub fn scan_with_records(
    source_paths: &[PathBuf],
    exclusions: &Exclusions,
    foreign: ForeignExports,
) -> Result<(ScanResult, SourceMetadataIndex), Box<dyn std::error::Error + Send + Sync>> {
    scan_watched(source_paths, exclusions, foreign, &Progress::default())
}

/// [`scan_with_records`], for someone who waits for it: `progress` is told how far it is.
///
/// # Errors
///
/// As it.
pub fn scan_watched(
    source_paths: &[PathBuf],
    exclusions: &Exclusions,
    foreign: ForeignExports,
    progress: &Progress,
) -> Result<(ScanResult, SourceMetadataIndex), Box<dyn std::error::Error + Send + Sync>> {
    let mut walked = walk(source_paths, exclusions, progress)?;
    let unread = match foreign {
        ForeignExports::Refuse => {
            signs::refuse(&walked.files, &walked.notes, source_paths, &walked.roots)??
        }
        ForeignExports::AsFiles => {
            tracing::info!("import scan: exports of other services are read as ordinary files");
            signs::Unread::default()
        }
    };
    let (files, notes) = (&mut walked.files, &mut walked.notes);
    let export = capsule_export::take(files, notes, &walked.roots, &unread.json)?;
    let mut scanned = walked.group(progress)?;
    export.restack(&mut scanned.candidates);
    for (photo, json) in unread.beside {
        // The scan can know the file after all, or its photo as the file of an export of Capsule's.
        if let Some(reason) = export.unread.get(&json) {
            let reason = waits_on(&json, reason);
            scanned.unread.entry(photo).or_insert(reason);
        }
    }
    scanned.unread.extend(export.unread);
    Ok((scanned, SourceMetadataIndex::from_records(export.records)))
}

/// The files of `source_paths` with the sidecars of each photo, for who asks only what they are: no
/// file is opened, so no Live Photo is paired and no export is read.
pub(crate) fn list(
    source_paths: &[PathBuf],
    exclusions: &Exclusions,
    progress: &Progress,
) -> Result<ScanResult, SourceGone> {
    let walked = walk(source_paths, exclusions, progress)?;
    Ok(walked.group_with(live_photo::Found::default()))
}

/// What the walk of the sources found.
struct Walked {
    files: Vec<PathBuf>,
    notes: BTreeMap<PathBuf, ScanNote>,
    passed_over: BTreeSet<PathBuf>,
    roots: Vec<SourceRoot>,
}

fn walk(
    source_paths: &[PathBuf],
    exclusions: &Exclusions,
    progress: &Progress,
) -> Result<Walked, SourceGone> {
    progress.begin(Phase::Listing, None);
    let excluder = exclusions.within(source_paths);
    let mut notes: BTreeMap<PathBuf, ScanNote> = BTreeMap::new();
    let mut all_files: Vec<PathBuf> = Vec::new();
    let mut passed_over = BTreeSet::new();

    let mut roots = Vec::new();

    for source in source_paths {
        roots.extend(collect_files(
            source,
            &excluder,
            &mut all_files,
            &mut notes,
            &mut passed_over,
            progress,
        )?);
    }

    // Overlapping sources list a path more than once, but it is one file.
    let mut seen = HashSet::new();
    all_files.retain(|path| seen.insert(path.clone()));

    tracing::debug!(
        files = all_files.len(),
        notes = notes.len(),
        passed_over = passed_over.len(),
        "import scan: sources walked"
    );
    Ok(Walked {
        files: all_files,
        notes,
        passed_over,
        roots,
    })
}

impl Walked {
    /// Group the files into candidates.
    fn group(self, progress: &Progress) -> Result<ScanResult, SourceGone> {
        let found = live_photo::pairs(&self.files, &self.roots, progress)?;
        Ok(self.group_with(found))
    }

    /// Group the files into candidates, with the Live Photos that were `found` among them.
    fn group_with(self, found: live_photo::Found) -> ScanResult {
        let Self {
            files: all_files,
            notes,
            passed_over,
            roots,
        } = self;
        let live_photo::Found { pairs, unread } = found;
        let live_photo_pairs: Vec<ImportCandidate> = pairs
            .into_iter()
            .map(|pair| ImportCandidate {
                source_paths: vec![pair.still.clone(), pair.clip.clone()],
                detected_type: AssetType::Photo,
                stack_type: Some(StackType::LivePhoto),
                detection_method: Some(DetectionMethod::ContentIdentifier),
                detection_key: Some(pair.identifier),
                members: vec![
                    (pair.still, MemberRole::Primary),
                    (pair.clip, MemberRole::Video),
                ],
            })
            .collect();

        // Remove paired files from the flat list before stem grouping
        let paired: HashSet<&PathBuf> = live_photo_pairs
            .iter()
            .flat_map(|pair| &pair.source_paths)
            .collect();
        let remaining: Vec<PathBuf> = all_files
            .into_iter()
            .filter(|p| !paired.contains(p))
            .collect();

        // Group the remaining photos and videos by stem (RAW+JPEG detection, etc.), and then give
        // every photo its sidecars, those in a Live Photo pair too.
        let (sidecars, media): (Vec<PathBuf>, Vec<PathBuf>) =
            remaining.into_iter().partition(|path| may_be_sidecar(path));
        let mut candidates = live_photo_pairs;
        candidates.append(&mut group_by_stem(&media));
        attach_sidecars(&mut candidates, sidecars);

        ScanResult {
            candidates,
            notes: notes.into_iter().collect(),
            roots,
            passed_over: passed_over.into_iter().collect(),
            unread,
        }
    }
}

fn collect_files(
    root: &Path,
    excluder: &Excluder,
    files: &mut Vec<PathBuf>,
    notes: &mut BTreeMap<PathBuf, ScanNote>,
    passed_over: &mut BTreeSet<PathBuf>,
    progress: &Progress,
) -> Result<Vec<SourceRoot>, SourceGone> {
    let enter = |folder: &Path| match SpecialDirectoryStatus::from_path(folder) {
        Some(SpecialDirectoryStatus::Git | SpecialDirectoryStatus::DavinciResolve) => false,
        None => true,
    };
    walk_source(root, enter, |met| {
        let (path, note) = match met {
            Met::Folder(path) => {
                progress.at(&path);
                return;
            }
            Met::File(path) => {
                progress.done(1, 0);
                (path, None)
            }
            Met::PassedFolder(path) | Met::Other(path) => {
                passed_over.insert(path);
                return;
            }
            Met::LinkedFolder(path) => (path, Some(ScanNote::LinkedFolder)),
            Met::Unknown(path, error) => {
                // A candidate, so that the planner tries it again and reports it.
                tracing::warn!(path = %path.display(), %error, "import scan: a path could not be looked at");
                (path, None)
            }
            Met::UnreadFolder(path, error) => {
                tracing::warn!(path = %path.display(), %error, "import scan: a folder could not be read to its end");
                (path, Some(ScanNote::UnreadableFolder(error.to_string())))
            }
        };
        if is_os_folder_metadata(&path) && !matches!(note, Some(ScanNote::UnreadableFolder(_))) {
            tracing::trace!(path = %path.display(), "import scan: OS folder metadata left out");
            passed_over.insert(path);
        } else if excluder.excludes(&path)
            || (matches!(note, Some(ScanNote::UnreadableFolder(_)))
                && excluder.excludes_folder(&path))
        {
            tracing::trace!(path = %path.display(), "import scan: left out as told");
            notes.insert(path, ScanNote::Excluded);
        } else if let Some(note) = note {
            tracing::info!(path = %path.display(), ?note, "import scan: a folder is reported");
            notes.insert(path, note);
        } else {
            files.push(path);
        }
    })
}

/// Every file of [`ScanResult::passed_over`], those in its folders each by itself, for a run whose user
/// has to know of all that is still in the source.
pub(crate) fn passed_over_files(scanned: &ScanResult) -> BTreeMap<PathBuf, ScanNote> {
    let mut notes = BTreeMap::new();
    for path in &scanned.passed_over {
        let is_folder = fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
        if !is_folder {
            notes.insert(path.clone(), ScanNote::NeverImported);
            continue;
        }
        let walked = walk_source(
            path,
            |_| true,
            |met| {
                let (path, note) = match met {
                    Met::Folder(_) => return,
                    Met::File(path) | Met::Other(path) | Met::PassedFolder(path) => {
                        (path, ScanNote::NeverImported)
                    }
                    Met::Unknown(path, _) => (path, ScanNote::NeverImported),
                    Met::LinkedFolder(path) => (path, ScanNote::LinkedFolder),
                    Met::UnreadFolder(path, error) => {
                        (path, ScanNote::UnreadableFolder(error.to_string()))
                    }
                };
                notes.insert(path, note);
            },
        );
        if let Err(gone) = walked {
            notes.insert(path.clone(), ScanNote::UnreadableFolder(gone.to_string()));
        }
    }
    notes
}

/// Whether `path` is folder metadata an operating system writes beside a user's files, rather
/// than a file the user put there: macOS Finder's `.DS_Store` and its AppleDouble `._*`
/// companions, and Windows Explorer's `Thumbs.db` and `desktop.ini`. They are regenerated by
/// the OS on demand, so leaving them out of a backup loses nothing.
pub(crate) fn is_os_folder_metadata(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == ".DS_Store"
        || name.starts_with("._")
        || name.eq_ignore_ascii_case("thumbs.db")
        || name.eq_ignore_ascii_case("desktop.ini")
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests;
