use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use capsule_core::domain::{DetectionMethod, MemberRole, StackType};
use capsule_core::import::group::{attach_sidecars, group_by_stem, is_video, may_be_sidecar};
use capsule_core::import::scan::{ImportCandidate, ScanNote, ScanResult};
use capsule_core::import::special::SpecialDirectoryStatus;
use capsule_core::metadata::AssetType;
use walkdir::WalkDir;

use self::content_identifier::extract_content_identifier;
use crate::import::enrichment::SourceMetadataIndex;
use crate::import::exclude::{Excluder, Exclusions};
use crate::import::importers::capsule_export;

mod content_identifier;

/// Phase 1 — scan source directories and build a list of `ImportCandidate`s.
///
/// **Every regular file is a candidate, whatever its extension** (SSoT: thumbnails § Media Is
/// Rawshift's — "every file is kept"). Codec coverage and extension recognition decide grouping
/// and derivatives, never admission: a video, a HEIC, a zero-byte file or a file with an
/// unrecognised or missing extension is backed up byte for byte like a JPEG. The only files
/// left out are the operating system's own folder metadata (`is_os_folder_metadata`) and the
/// contents of special directories (`.git`, DaVinci Resolve), none of which is a user original.
///
/// An entry the walk cannot read (a permission-denied directory, a vanished file, a missing
/// source root) is never dropped silently: it becomes a standalone candidate the planner then
/// reports as a `SkipError` naming the path, so a run that could not see part of its source
/// says so.
///
/// A path that overlapping sources reach more than once is one file of the result.
///
/// Responsibilities:
/// - Recursive walkdir traversal, skipping special directories (`.git`, DaVinci).
/// - Live Photo pairing: a HEIC and a `.mov` whose container metadata holds one content
///   identifier (`content_identifier`, which bounds the read).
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
    Ok(walk(source_paths, exclusions).group())
}

/// [`scan_excluding`], and the metadata that the sidecars of Capsule's own export hold for the files
/// beside them (`importers::capsule_export`). Those sidecars and the export's own files are no candidates.
pub fn scan_with_records(
    source_paths: &[PathBuf],
    exclusions: &Exclusions,
) -> Result<(ScanResult, SourceMetadataIndex), Box<dyn std::error::Error + Send + Sync>> {
    let mut walked = walk(source_paths, exclusions);
    let export = capsule_export::take(&mut walked.files, &mut walked.notes);
    let mut scanned = walked.group();
    export.restack(&mut scanned.candidates);
    Ok((scanned, SourceMetadataIndex::from_records(export.records)))
}

/// What the walk of the sources found.
struct Walked {
    files: Vec<PathBuf>,
    notes: BTreeMap<PathBuf, ScanNote>,
    /// Content identifier to HEIC path, for Live Photo detection.
    stills: HashMap<String, PathBuf>,
    /// Content identifier to MOV path.
    clips: HashMap<String, PathBuf>,
}

fn walk(source_paths: &[PathBuf], exclusions: &Exclusions) -> Walked {
    let excluder = exclusions.within(source_paths);
    let mut notes: BTreeMap<PathBuf, ScanNote> = BTreeMap::new();
    let mut all_files: Vec<PathBuf> = Vec::new();
    // content_identifier → heic_path (for Live Photo detection)
    let mut content_id_map: HashMap<String, PathBuf> = HashMap::new();
    // content_identifier → mov_path
    let mut mov_ci_map: HashMap<String, PathBuf> = HashMap::new();

    for source in source_paths {
        collect_files(
            source,
            &excluder,
            &mut all_files,
            &mut notes,
            &mut content_id_map,
            &mut mov_ci_map,
        );
    }

    // Overlapping sources list a path more than once, but it is one file.
    let mut seen = HashSet::new();
    all_files.retain(|path| seen.insert(path.clone()));

    tracing::debug!(
        files = all_files.len(),
        notes = notes.len(),
        "import scan: sources walked"
    );
    Walked {
        files: all_files,
        notes,
        stills: content_id_map,
        clips: mov_ci_map,
    }
}

impl Walked {
    /// Group the files into candidates.
    fn group(self) -> ScanResult {
        let Self {
            files: all_files,
            notes,
            stills: content_id_map,
            clips: mov_ci_map,
        } = self;
        // Match Live Photo pairs: HEIC (with CI) + MOV (with same CI)
        let mut live_photo_pairs: Vec<ImportCandidate> = Vec::new();

        for (ci, heic) in &content_id_map {
            if let Some(mov) = mov_ci_map.get(ci) {
                live_photo_pairs.push(ImportCandidate {
                    source_paths: vec![heic.clone(), mov.clone()],
                    detected_type: AssetType::Photo,
                    stack_type: Some(StackType::LivePhoto),
                    detection_method: Some(DetectionMethod::ContentIdentifier),
                    detection_key: Some(ci.clone()),
                    members: vec![
                        (heic.clone(), MemberRole::Primary),
                        (mov.clone(), MemberRole::Video),
                    ],
                });
            }
        }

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
        }
    }
}

fn collect_files(
    root: &Path,
    excluder: &Excluder,
    files: &mut Vec<PathBuf>,
    notes: &mut BTreeMap<PathBuf, ScanNote>,
    content_id_map: &mut HashMap<String, PathBuf>,
    mov_ci_map: &mut HashMap<String, PathBuf>,
) {
    for entry in WalkDir::new(root).into_iter().filter_entry(|e| {
        // Skip special directories
        if e.file_type().is_dir()
            && let Some(status) = SpecialDirectoryStatus::from_path(e.path())
        {
            match status {
                SpecialDirectoryStatus::Git | SpecialDirectoryStatus::DavinciResolve => {
                    return false;
                }
            }
        }
        true
    }) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                if let Some(path) = error.path().filter(|path| excluder.excludes(path)) {
                    tracing::debug!(path = %path.display(), %error, "import scan: left out, unread");
                    notes.insert(path.to_path_buf(), ScanNote::Excluded);
                    continue;
                }
                // Kept as a candidate so the planner reports it: a subtree the walk could not
                // read is part of the source the user asked for, not something to skip.
                tracing::warn!(
                    path = ?error.path(),
                    %error,
                    "import scan: an entry could not be read; reporting it as an error"
                );
                if let Some(path) = error.path() {
                    files.push(path.to_path_buf());
                }
                continue;
            }
        };
        let path = entry.path().to_path_buf();
        // The source itself may be a link, and is followed.
        let linked_folder = entry.depth() > 0 && entry.path_is_symlink() && path.is_dir();
        if !linked_folder && !path.is_file() {
            continue;
        }
        if is_os_folder_metadata(&path) {
            tracing::trace!(path = %path.display(), "import scan: OS folder metadata left out");
            continue;
        }
        if excluder.excludes(&path) {
            tracing::trace!(path = %path.display(), "import scan: left out as told");
            notes.insert(path, ScanNote::Excluded);
            continue;
        }
        if linked_folder {
            tracing::info!(path = %path.display(), "import scan: a link to a folder is not followed");
            notes.insert(path, ScanNote::LinkedFolder);
            continue;
        }

        let ext = path
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();

        // For HEIC files: try to extract Apple content_identifier for Live Photo pairing
        if (ext == "heic" || ext == "heif")
            && let Some(ci) = extract_content_identifier(&path)
        {
            content_id_map.insert(ci, path.clone());
            // Don't add to regular files yet — handle in Live Photo logic
            files.push(path);
            continue;
        }

        // For MOV files: try to extract content_identifier for Live Photo pairing
        if is_video(&ext)
            && (ext == "mov" || ext == "mp4")
            && let Some(ci) = extract_content_identifier(&path)
        {
            mov_ci_map.insert(ci, path.clone());
            files.push(path);
            continue;
        }

        files.push(path);
    }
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
