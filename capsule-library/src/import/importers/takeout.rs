//! Google Takeout source adapter.
//!
//! Walks a Google Photos [Takeout] export — its ZIP parts as they were downloaded, read in place
//! ([`archive`]), or the directory trees they were extracted to — pairs each media file with its JSON sidecar (photo-taken time, GPS,
//! description, favorites) and its album folder, and folds the out-of-band exporter metadata into
//! [`ExtractedMetadata`] under the [precedence rule](super): embedded EXIF wins over the exporter's
//! records, **except** for album membership, favorites, and user-typed descriptions, which the
//! exporter is authoritative for.
//!
//! **Every file is kept.** JSON is the exporter's sidecar and album-manifest channel; every other
//! file of an export is a media file whatever its extension (a GIF, a WebP, a 3GP video, a suffix
//! Capsule has never seen). Only Takeout's own named non-media artefacts (`archive_browser.html`)
//! and the operating system's folder metadata (`.DS_Store`, `._*`, `Thumbs.db`, `desktop.ini`, the
//! same rule as the plain scanner) are left out, each with a log line.
//!
//! Takeout's structural quirks are handled here so the pure planner never special-cases them:
//!
//! - **Truncated filenames.** Takeout truncates long sidecar names; the media file and its JSON can
//!   share only a prefix. The JSON's `title` carries the true original name, and a prefix fallback
//!   pairs the two.
//! - **`(1)` duplicates.** A same-named second file becomes `photo(1).jpg`, but its JSON keeps the
//!   counter *after* the extension: `photo.jpg(1).json`. Both are normalized to a `(base, ext, dup)`
//!   key so they pair without cross-matching the un-suffixed original.
//! - **Edited / original pairs.** `photo.jpg` (original) and `photo-edited.jpg` (Google's edit)
//!   collapse into one stacked candidate — the edited rendition never becomes a separate asset.
//! - **Split archives.** A media file and its JSON sidecar can land in different export parts; all
//!   parts are walked first, and [`layout`] says which places on disk are parts of one export, so
//!   the pair is reunited and every layout gives one plan. A record that fits a photo only by
//!   guessing is reported and not used.
//! - **A part that is there twice.** Each of its files is named as one that may be the other's copy.
//!   The import, which reads both, does not import one with all the bytes of the first.
//!
//! [Takeout]: https://docs/design/import/pipeline/#third-party-importers

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use capsule_core::domain::{DetectionMethod, MemberRole, StackType};
use capsule_core::import::group;
use capsule_core::import::scan::{ImportCandidate, ScanNote, SourceRoot};
use capsule_core::metadata::AssetType;
use jiff::Timestamp;
use serde::Deserialize;

use self::layout::{FolderOf, Held, Holds, Layout, PartName, missing_part, same_content};
use crate::exif::ResolvedCapture;
use crate::import::archive;
use crate::import::exclude::{Excluder, Exclusions};
use crate::import::importers::{
    AdapterError, ExtractedImport, ExtractedMetadata, FoldSource, GeoPoint, ImportProvider,
    SourceAdapter, SourceEntry,
};
use crate::import::json_text::{as_utf8, from_object};
use crate::import::roots::{SourceGone, unless_gone, watch};
use crate::import::scanner::is_os_folder_metadata;
use crate::import::steady::{is_unread, waits_on};
use crate::import::walk::{Met, walk};
use crate::progress::{Phase, Progress};

mod layout;

pub(super) use self::layout::{Marked, export_folder};

/// Minimum shared-prefix length before the truncation fallback will pair a media file with a
/// truncated JSON sidecar — long enough that unrelated files in the same folder never collide.
const TRUNCATION_MIN_PREFIX: usize = 16;

/// The least length of a media file's name that may have been cut short itself. The exporter cuts
/// at 47 characters; one that is clearly shorter is whole, and its title says the same.
const CUT_NAME_BYTES: usize = 40;

/// Google localizes the "-edited" suffix it appends to an edited rendition; a representative set of
/// the common locales. Matched case-insensitively against the file stem.
const EDITED_MARKERS: &[&str] = &[
    "-edited",
    "-bearbeitet",
    "-modifié",
    "-modificato",
    "-bewerkt",
    "-editado",
    "-redigerad",
    "-muokattu",
    "-edytowane",
    "-ha editado",
];

/// The Google Takeout import [`SourceAdapter`].
#[derive(Debug, Default, Clone)]
pub struct TakeoutAdapter {
    exclusions: Exclusions,
    progress: Progress,
}

impl TakeoutAdapter {
    /// Construct the adapter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Leave out the files `exclusions` match, and name each in [`ExtractedImport::notes`]. A
    /// photo that is left out still has its own record, so that no other photo is given it. A
    /// record that is left out is not read.
    #[must_use]
    pub fn excluding(self, exclusions: Exclusions) -> Self {
        Self { exclusions, ..self }
    }

    /// Tell `progress` how far the reading of the export is.
    #[must_use]
    pub fn watched(self, progress: Progress) -> Self {
        Self { progress, ..self }
    }
}

impl SourceAdapter for TakeoutAdapter {
    fn provider(&self) -> ImportProvider {
        ImportProvider::GoogleTakeout
    }

    fn extract(&self, parts: &[PathBuf]) -> Result<ExtractedImport, AdapterError> {
        if parts.is_empty() {
            return Err(AdapterError::NoParts);
        }
        let mut walk = ExportWalk {
            excluder: self.exclusions.within(parts),
            progress: self.progress.clone(),
            ..ExportWalk::default()
        };
        self.progress.begin(Phase::Listing, None);
        for root in parts {
            walk.absorb_root(root)?;
        }
        walk.refuse_missing_parts()?;
        walk.into_extracted()
    }
}

// ── Exporter JSON shapes ─────────────────────────────────────────────────────

/// A Google Photos per-media metadata sidecar (`photo.jpg.json`, `…supplemental-metadata.json`).
#[derive(Debug, Clone, Default, Deserialize)]
struct TakeoutSidecar {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, rename = "photoTakenTime")]
    photo_taken_time: Option<TakeoutTime>,
    #[serde(default, rename = "creationTime")]
    creation_time: Option<TakeoutTime>,
    #[serde(default, rename = "geoData")]
    geo_data: Option<GeoData>,
    #[serde(default, rename = "geoDataExif")]
    geo_data_exif: Option<GeoData>,
    #[serde(default)]
    favorited: bool,
}

/// A Takeout timestamp record — Unix seconds carried as a string.
#[derive(Debug, Clone, Default, Deserialize)]
struct TakeoutTime {
    #[serde(default)]
    timestamp: Option<String>,
}

/// A Takeout `geoData` / `geoDataExif` record. `(0, 0)` is Takeout's "no location" sentinel.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct GeoData {
    #[serde(default)]
    latitude: f64,
    #[serde(default)]
    longitude: f64,
}

/// A Takeout album-folder manifest (`metadata.json`), distinguished from a per-file sidecar by its
/// fixed filename.
#[derive(Debug, Clone, Default, Deserialize)]
struct AlbumMetadata {
    #[serde(default)]
    title: Option<String>,
}

/// All that an older export writes of an album. No other program is known to write the three together, so
/// the file is told by them under any name: the exporter translates `metadata.json` (`Metadaten.json`).
#[derive(Debug, Deserialize)]
struct WholeManifest {
    title: String,
    #[serde(rename = "access")]
    _access: String,
    date: ManifestDate,
}

/// When an album was made.
#[derive(Debug, Deserialize)]
pub(super) struct ManifestDate {
    timestamp: String,
}

impl ManifestDate {
    /// Whether it is written as the exporter does, in seconds.
    pub(super) fn is_exporters(&self) -> bool {
        !self.timestamp.is_empty() && self.timestamp.bytes().all(|b| b.is_ascii_digit())
    }
}

/// The title of the album whose manifest holds `bytes`, whatever its name is. `None` for one that a newer
/// export wrote with a title alone, which only its name tells.
pub(super) fn title_of_whole_manifest(bytes: &[u8]) -> Option<String> {
    let manifest: WholeManifest = from_object(bytes).ok()?;
    manifest.date.is_exporters().then_some(manifest.title)
}

/// Whether the file at `path` can be an album's manifest under a translated name. The record of a photo has
/// the photo's whole name in its own, with a dot.
pub(super) fn can_be_translated_manifest(path: &Path) -> bool {
    let name = file_name_lower(path);
    name.strip_suffix(".json")
        .is_some_and(|stem| !stem.contains('.'))
}

impl TakeoutSidecar {
    /// The exporter's taken-time (`photoTakenTime`, falling back to `creationTime`).
    fn taken_time(&self) -> Option<Timestamp> {
        self.photo_taken_time
            .as_ref()
            .or(self.creation_time.as_ref())
            .and_then(|t| t.timestamp.as_ref())
            .and_then(|s| s.parse::<i64>().ok())
            .and_then(|secs| Timestamp::from_second(secs).ok())
    }

    /// The exporter's GPS fix: the (possibly user-edited) `geoData`, else the `geoDataExif` copy.
    /// The `(0, 0)` sentinel is treated as absent.
    fn gps(&self) -> Option<GeoPoint> {
        let pick = |g: &GeoData| {
            (g.latitude != 0.0 || g.longitude != 0.0).then_some(GeoPoint {
                lat: g.latitude,
                lon: g.longitude,
            })
        };
        self.geo_data
            .as_ref()
            .and_then(pick)
            .or_else(|| self.geo_data_exif.as_ref().and_then(pick))
    }

    /// The user-typed description, trimmed and empty-normalized to `None`.
    fn description(&self) -> Option<String> {
        self.description
            .as_ref()
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
    }
}

// ── The precedence fold ──────────────────────────────────────────────────────

/// Fold a media file's exporter sidecar into [`ExtractedMetadata`]. The file itself is not read
/// here: the import puts the capture time and GPS embedded in it before these, where it reads it
/// anyway ([`ExtractedImport::embedded_unread`]).
fn fold(sidecar: Option<&TakeoutSidecar>, mut albums: Vec<String>) -> ExtractedMetadata {
    let from_exporter = |given: bool| {
        if given {
            FoldSource::Exporter
        } else {
            FoldSource::Absent
        }
    };
    // The exporter's taken-time is an instant.
    let taken_time = sidecar
        .and_then(TakeoutSidecar::taken_time)
        .map(ResolvedCapture::outside);
    let taken_time_source = from_exporter(taken_time.is_some());
    let gps = sidecar.and_then(TakeoutSidecar::gps);
    let gps_source = from_exporter(gps.is_some());

    albums.sort();
    albums.dedup();

    ExtractedMetadata {
        taken_time,
        taken_time_source,
        gps,
        gps_source,
        // Exporter-authoritative constructs (they come before the file's own).
        description: sidecar.and_then(TakeoutSidecar::description),
        favorite: sidecar.is_some_and(|s| s.favorited),
        albums,
        original_filename: sidecar.and_then(|s| s.title.clone()),
        ..ExtractedMetadata::default()
    }
}

// ── Filename normalization ───────────────────────────────────────────────────

/// A normalized media identity: lowercase stem (dup counter removed), lowercase extension, and the
/// `(n)` duplicate index. Both a media file and the JSON that targets it reduce to this key, so
/// `photo(1).jpg` and `photo.jpg(1).json` pair while never matching the un-suffixed original.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MediaKey {
    base: String,
    ext: String,
    dup: u32,
}

/// Split a trailing `(n)` duplicate counter from a stem: `photo(1)` → (`photo`, 1).
fn split_trailing_dup(stem: &str) -> (String, u32) {
    if let Some(open) = stem.rfind('(')
        && stem.ends_with(')')
    {
        let inner = &stem[open + 1..stem.len() - 1];
        if !inner.is_empty()
            && inner.bytes().all(|b| b.is_ascii_digit())
            && let Ok(n) = inner.parse::<u32>()
        {
            return (stem[..open].to_string(), n);
        }
    }
    (stem.to_string(), 0)
}

/// Normalize a media filename (e.g. `Photo(1).JPG`) into its [`MediaKey`].
fn media_key_from_name(name: &str) -> MediaKey {
    let lower = name.to_lowercase();
    let (stem, ext) = match lower.rfind('.') {
        Some(i) => (lower[..i].to_string(), lower[i + 1..].to_string()),
        None => (lower.clone(), String::new()),
    };
    let (base, dup) = split_trailing_dup(&stem);
    MediaKey { base, ext, dup }
}

/// Strip a `.supplemental-metadata` suffix, which is cut short where the whole name would be too
/// long: `photo.jpg.supplemental-me`, `photo.jpg.s`, `photo.jpg.`.
fn strip_supplemental(s: &str) -> &str {
    match s.rsplit_once('.') {
        Some((media, tail))
            if media.contains('.') && "supplemental-metadata".starts_with(&tail.to_lowercase()) =>
        {
            media
        }
        _ => s,
    }
}

/// What the name of a JSON file says of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NameOf {
    /// It is the record of a photo: `photo.jpg.supplemental-metadata.json`.
    Record,
    /// The same with its end cut short, down to `photo.jpg..json`. `x.y.su.json` can be anything else too.
    CutShort,
    /// Nothing for sure. The older `photo.jpg.json` is a name that others use as well.
    Any,
}

pub(super) fn name_of_record(path: &Path) -> NameOf {
    let name = file_name_lower(path);
    let (body, _) = split_trailing_dup(name.strip_suffix(".json").unwrap_or(&name));
    match body.strip_prefix(strip_supplemental(&body)) {
        Some(".supplemental-metadata") => NameOf::Record,
        None | Some("") => NameOf::Any,
        Some(_) => NameOf::CutShort,
    }
}

/// `name`, which is in lower case, without what looks like the ending of a photo's name.
fn without_ending(name: &str) -> &str {
    let is_ending =
        |ext: &str| (1..=5).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric());
    match name.rsplit_once('.') {
        Some((stem, ext)) if is_ending(ext) => stem,
        _ => name,
    }
}

/// The name of the photo that the record at `path` speaks of, in lower case and without its ending and
/// its number. `None` for a file that is no JSON.
pub(super) fn record_stem(path: &Path) -> Option<String> {
    let start = Target::parse(&file_name_lower(path))?.start;
    Some(split_trailing_dup(without_ending(&start)).0)
}

/// What [`record_stem`] can be of a record of the photo at `path`: one of its [`whole_stems`], or the start of
/// one that [`can_be_cut_to`].
pub(super) fn stems(path: &Path) -> BTreeSet<String> {
    let mut stems = whole_stems(path);
    let starts: Vec<String> = stems
        .iter()
        .flat_map(|stem| stem.char_indices().map(|(at, _)| &stem[..at]))
        .filter(|start| can_be_cut_to(start))
        .map(str::to_owned)
        .collect();
    stems.extend(starts);
    stems
}

/// The name of the photo at `path` as [`record_stem`] gives it, and that of the photo it is an edit of.
pub(super) fn whole_stems(path: &Path) -> BTreeSet<String> {
    let name = file_name_lower(path);
    let (stem, _) = split_trailing_dup(without_ending(&name));
    let of_original = strip_edited_marker(&stem);
    of_original.into_iter().chain([stem]).collect()
}

/// Whether the name of a record can be cut short to `start`. A shorter one could be of too many photos.
pub(super) const fn can_be_cut_to(start: &str) -> bool {
    start.len() >= TRUNCATION_MIN_PREFIX
}

/// Whether the file at `path` is one that Takeout writes for itself, beside photos and records.
pub(super) fn is_own_file(path: &Path) -> bool {
    let name = file_name_lower(path);
    is_takeout_artefact(&name) || (record_stem(path).is_some() && is_takeout_non_sidecar(&name))
}

/// Whether the file at `path` has the name of an album's manifest, numbered or not.
pub(super) fn is_album_manifest(path: &Path) -> bool {
    let name = file_name_lower(path);
    let stem = name.strip_suffix(".json");
    stem.is_some_and(|stem| split_trailing_dup(stem).0 == "metadata")
}

/// Whether the file at `path` is an archive with the name Takeout gives a part of an export.
pub(super) fn is_part_archive(path: &Path) -> bool {
    is_zip(path) && PartName::parse(path).is_some()
}

/// Insert the counter `n` of a repeated name where a media file has it: `photo.jpg` and 1 give
/// `photo(1).jpg`.
fn numbered(name: &str, n: u32) -> String {
    if n == 0 {
        return name.to_owned();
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) => format!("{stem}({n}).{ext}"),
        None => format!("{name}({n})"),
    }
}

/// The media file a sidecar's own name speaks of.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    /// What stands before `.json` and the counter, in the case it was written: the media file's
    /// name before it was numbered, or the start of it.
    start: String,
    /// The counter of a repeated name, which a sidecar has at its end: `photo.jpg(1).json`. The
    /// one in `photo(1).jpg.json` is the user's own, and part of the name.
    counter: u32,
}

impl Target {
    /// Read the name of a sidecar. `None` for one that is not `.json`.
    fn parse(json_name: &str) -> Option<Self> {
        let at = json_name.len().checked_sub(".json".len())?;
        let (body, ext) = json_name.split_at_checked(at)?;
        if !ext.eq_ignore_ascii_case(".json") {
            return None;
        }
        let (body, counter) = split_trailing_dup(body);
        Some(Self {
            start: strip_supplemental(&body).to_owned(),
            counter,
        })
    }

    /// The name of the media file, when this one is whole.
    fn media_name(&self) -> String {
        numbered(&self.start, self.counter)
    }
}

/// Whether `file`, a name as the archive has it, can be the start of `title`, the name the user
/// gave: the archive writes `_` for what a file name cannot hold.
fn is_start_of(file: &str, title: &str) -> bool {
    let mut title = title.chars();
    file.chars()
        .all(|c| title.next().is_some_and(|t| c == t || c == '_'))
}

/// Strip Google's localized `-edited` suffix from a stem, returning the original base if present.
fn strip_edited_marker(stem_lower: &str) -> Option<String> {
    EDITED_MARKERS.iter().find_map(|m| {
        stem_lower
            .strip_suffix(m)
            .filter(|base| !base.is_empty())
            .map(str::to_string)
    })
}

/// Takeout's own non-media artefacts, by lowercase file name: the files the exporter writes beside
/// a user's originals that are not originals themselves. These are the only non-JSON files of an
/// export the adapter leaves out (**every file is kept** — thumbnails § Media Is Rawshift's); an
/// extension Capsule does not recognise is never a reason to leave a file out.
const TAKEOUT_ARTEFACTS: &[&str] = &["archive_browser.html"];

/// The JSON files Takeout ships that describe the account or the album rather than one media
/// file, by lowercase stem. They pair with nothing by design, so they are left out rather than
/// reported as a [`ScanNote::SidecarWithoutPair`]. `metadata` is the album manifest: the plain
/// name is read as one, and the numbered copies (`metadata(1).json`) Takeout writes when two
/// folders collapse into one repeat it.
const TAKEOUT_NON_SIDECARS: &[&str] = &[
    "metadata",
    "print-subscriptions",
    "shared_album_comments",
    "user-generated-memory-titles",
];

/// Whether `name_lower` (a lowercase `.json` file name) is one of [`TAKEOUT_NON_SIDECARS`],
/// numbered or not.
fn is_takeout_non_sidecar(name_lower: &str) -> bool {
    let stem = name_lower.strip_suffix(".json").unwrap_or(name_lower);
    TAKEOUT_NON_SIDECARS.contains(&split_trailing_dup(stem).0.as_str())
}

/// Whether `name_lower` (a lowercase file name) is one of [`TAKEOUT_ARTEFACTS`].
fn is_takeout_artefact(name_lower: &str) -> bool {
    TAKEOUT_ARTEFACTS.contains(&name_lower)
}

/// The largest JSON file of an export that is read. A real one is a few kilobytes.
const MAX_JSON_BYTES: u64 = 16 * 1024 * 1024;

fn is_zip(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}

fn unread(path: &Path, error: &std::io::Error) -> AdapterError {
    AdapterError::Io {
        root: path.display().to_string(),
        reason: error.to_string(),
    }
}

fn list_archive(path: &Path, roots: &[SourceRoot]) -> Result<Vec<PathBuf>, AdapterError> {
    unless_gone(roots, path, archive::list(path))?.map_err(|e| AdapterError::Archive {
        archive: path.display().to_string(),
        reason: e.to_string(),
    })
}

fn file_name_lower(path: &Path) -> String {
    path.file_name()
        .map_or_default(|n| n.to_string_lossy().to_lowercase())
}

fn parent_dir_name_lower(path: &Path) -> Option<String> {
    path.parent()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().to_lowercase())
}

// ── The walk ─────────────────────────────────────────────────────────────────

struct MediaFile {
    path: PathBuf,
    /// Its folder in the [`Layout`].
    folder: usize,
    /// Its name as it is written, and in lower case.
    name: String,
    file_name: String,
    ext: String,
    key: MediaKey,
    /// It is not to be imported.
    excluded: bool,
}

struct SidecarFile {
    path: PathBuf,
    folder: usize,
    name: String,
    target: Target,
    title: Option<String>,
    sidecar: TakeoutSidecar,
    /// Why the record could not be read, when it could not.
    unreadable: Option<String>,
    /// Whether that was for a failing read, so that it may say something, and not for what it holds.
    is_unread: bool,
}

/// The `metadata.json` of an album's folder.
struct AlbumManifest {
    path: PathBuf,
    folder: usize,
    title: String,
}

/// Which record each media file has.
#[derive(Debug, Default)]
struct Pairs {
    /// By media file.
    of: Vec<Option<usize>>,
    /// The records that a media file has, or a copy of one it has.
    used: BTreeSet<usize>,
    /// The records that fit more than one media file, or one of an export they may not be of.
    ambiguous: BTreeSet<usize>,
    /// The media files whose record is not known because a read failed, with the reason.
    unread: BTreeMap<usize, String>,
}

/// Accumulated media, per-file sidecars, and album memberships across all export parts.
#[derive(Default)]
struct ExportWalk {
    progress: Progress,
    excluder: Excluder,
    /// The files left out that are not media, the links to folders, and the album manifests that
    /// could not be read.
    noted: Vec<(PathBuf, ScanNote)>,
    roots: Vec<SourceRoot>,
    media: Vec<MediaFile>,
    sidecars: Vec<SidecarFile>,
    albums: Vec<AlbumManifest>,
    /// The folders of the album manifests that a failing read kept from being known, with the reason.
    unread_albums: Vec<(usize, String)>,
    layout: Layout,
    /// Every file met, by where it really is: sources may overlap, and a file is one file.
    met: BTreeSet<PathBuf>,
    /// The archives read, by what their names say they are.
    parts: BTreeSet<PartName>,
    /// The folders that are named for a part, which was extracted into them.
    extracted: BTreeSet<PartName>,
    /// The archives and folders of parts that are left out.
    excluded_parts: BTreeSet<PartName>,
}

impl ExportWalk {
    /// Walk one export part. JSON files are the sidecar and album-manifest channel; every other
    /// file is a media file whatever its extension, except a named [`TAKEOUT_ARTEFACTS`] entry.
    /// Operating-system folder metadata ([`is_os_folder_metadata`]) is left out before either
    /// channel, as the plain scanner does. Every file left out is logged.
    fn absorb_root(&mut self, root: &Path) -> Result<(), AdapterError> {
        // Where it really is, which a relative path or a link does not say.
        let real = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_owned());
        if root.is_file() {
            self.roots.extend(watch(root));
            return self.absorb_named_file(root, &real);
        }
        let mut met = Vec::new();
        self.roots
            .extend(walk(root, |_| true, |found| met.push(found))?);
        for found in met {
            match found {
                Met::Folder(path) => {
                    let part = PartName::parse(&path);
                    if part.is_some() && self.excluder.excludes_folder(&path) {
                        self.excluded_parts.extend(part);
                    } else {
                        self.extracted.extend(part);
                    }
                }
                Met::LinkedFolder(path) | Met::UnreadFolder(path, _)
                    if self.excluder.excludes(&path) =>
                {
                    self.leave_out(path);
                }
                Met::LinkedFolder(path) => {
                    tracing::info!(path = %path.display(), "takeout import: a link to a folder is not followed");
                    self.noted.push((path, ScanNote::LinkedFolder));
                }
                // It may hold the records of photos in the others, as a missing part may.
                Met::UnreadFolder(path, error) => return Err(unread(&path, &error)),
                Met::Unknown(path, error) if path == root => return Err(unread(&path, &error)),
                Met::Unknown(path, error) => {
                    tracing::warn!(path = %path.display(), %error, "takeout import: a path could not be looked at");
                    self.absorb_found(root, &real, path)?;
                }
                Met::File(path) => self.absorb_found(root, &real, path)?,
                Met::PassedFolder(_) | Met::Other(_) => {}
            }
        }
        Ok(())
    }

    /// Absorb the file at `path`, which the walk of `root` met.
    fn absorb_found(
        &mut self,
        root: &Path,
        real: &Path,
        path: PathBuf,
    ) -> Result<(), AdapterError> {
        let at = real.join(path.strip_prefix(root).unwrap_or(&path));
        if is_zip(&path) && self.excluder.excludes(&path) {
            self.leave_out_archive(path);
        } else if !(is_zip(&path) && self.absorb_found_archive(&path, &at)?) {
            self.absorb_file(real, path, &at)?;
        }
        Ok(())
    }

    fn leave_out(&mut self, path: PathBuf) {
        tracing::debug!(path = %path.display(), reason = "excluded", "takeout import: left out as told");
        self.noted.push((path, ScanNote::Excluded));
    }

    fn leave_out_archive(&mut self, path: PathBuf) {
        self.excluded_parts.extend(PartName::parse(&path));
        self.leave_out(path);
    }

    /// Refuse an export with a gap in the numbers of its archives, since a missing part takes the
    /// records of photos in the others with it. A missing last part leaves no gap to see. One the
    /// user left out is known, so any of them is refused, unless a copy of it was read.
    fn refuse_missing_parts(&self) -> Result<(), AdapterError> {
        let mut exports: BTreeMap<&str, BTreeSet<Vec<u32>>> = BTreeMap::new();
        for part in &self.parts {
            let numbers = exports.entry(&part.export).or_default();
            numbers.insert(part.numbers.clone());
        }
        for (export, mut numbers) in exports {
            let extracted = self.extracted.iter().filter(|part| part.export == export);
            numbers.extend(extracted.map(|part| part.numbers.clone()));
            let mut excluded = self.excluded_parts.iter();
            let excluded = excluded
                .find(|part| part.export == export && !numbers.contains(&part.numbers))
                .map(PartName::number);
            let export = format!("takeout-{}", export.to_uppercase());
            if let Some(part) = excluded {
                return Err(AdapterError::ExcludedPart { export, part });
            }
            if let Some(part) = missing_part(&numbers) {
                return Err(AdapterError::MissingPart { export, part });
            }
        }
        Ok(())
    }

    /// A root that is one file. An archive is a part of the export; a `.tgz` is refused rather
    /// than imported as one opaque original, which is what the user would find much later.
    fn absorb_named_file(&mut self, path: &Path, real: &Path) -> Result<(), AdapterError> {
        let name = file_name_lower(path);
        // The name is already lower case.
        let gzipped = Path::new(&name).extension().is_some_and(|ext| ext == "tgz")
            || name.ends_with(".tar.gz");
        if (gzipped || is_zip(path)) && self.excluder.excludes(path) {
            self.leave_out_archive(path.to_path_buf());
            return Ok(());
        }
        if gzipped {
            return Err(AdapterError::Archive {
                archive: path.display().to_string(),
                reason: "it is a .tgz. Request the export as .zip, or extract it first".to_owned(),
            });
        }
        if is_zip(path) {
            let files = list_archive(path, &self.roots)?;
            self.absorb_part(path, real, files)?;
        } else {
            self.absorb_file(real.parent().unwrap_or(real), path.to_path_buf(), real)?;
        }
        Ok(())
    }

    fn absorb_part(
        &mut self,
        archive: &Path,
        real: &Path,
        files: Vec<PathBuf>,
    ) -> Result<(), SourceGone> {
        self.parts.extend(PartName::parse(archive));
        for file in files {
            let at = real.join(file.strip_prefix(archive).unwrap_or(&file));
            self.absorb_file(real, file, &at)?;
        }
        Ok(())
    }

    /// Absorb a `.zip` found while walking a directory, and say whether it was a part of the
    /// export. A part holds everything under one `Takeout` folder. Any other archive is a file
    /// the user kept, and is imported as one.
    fn absorb_found_archive(&mut self, path: &Path, real: &Path) -> Result<bool, AdapterError> {
        let files = match list_archive(path, &self.roots) {
            Ok(files) => files,
            Err(gone @ AdapterError::Gone(_)) => return Err(gone),
            // A part cut short in the download must not pass for a file the user kept.
            Err(error)
                if file_name_lower(path).starts_with("takeout-")
                    || archive::starts_inside(path, "Takeout") =>
            {
                return Err(error);
            }
            Err(_) => return Ok(false),
        };
        let is_part = !files.is_empty()
            && files.iter().all(|file| {
                file.strip_prefix(path)
                    .is_ok_and(|name| name.starts_with("Takeout"))
            });
        if is_part {
            self.absorb_part(path, real, files)?;
        }
        Ok(is_part)
    }

    /// Sort one file of `source`, which really is at `real`, into the media or the metadata
    /// channel, or leave it out.
    fn absorb_file(&mut self, source: &Path, path: PathBuf, real: &Path) -> Result<(), SourceGone> {
        self.progress.at(&path);
        self.progress.done(1, 0);
        if !self.met.insert(real.to_owned()) {
            tracing::debug!(
                path = %path.display(),
                reason = "met_already",
                "takeout import: left out a file that another source holds too"
            );
            return Ok(());
        }
        if is_os_folder_metadata(&path) {
            tracing::debug!(
                path = %path.display(),
                reason = "os_folder_metadata",
                "takeout import: left out OS folder metadata that is not an original"
            );
            return Ok(());
        }
        let name = file_name_lower(&path);
        let ext = path
            .extension()
            .map_or_default(|e| e.to_string_lossy().to_lowercase());
        let excluded = self.excluder.excludes(&path);
        if excluded && ext == "json" {
            self.leave_out(path);
            return Ok(());
        }

        let written = path
            .file_name()
            .map_or_default(|n| n.to_string_lossy().into_owned());
        let folder = real.parent().unwrap_or(real);
        if name == "metadata.json" {
            let folder = self.layout.folder(source, folder);
            return self.absorb_album_manifest(path, folder);
        }
        if ext == "json" {
            if is_takeout_non_sidecar(&name) {
                tracing::debug!(
                    path = %path.display(),
                    reason = "takeout_non_sidecar",
                    "takeout import: left out a Takeout JSON file that describes no media file"
                );
                return Ok(());
            }
            let folder = self.layout.folder(source, folder);
            return self.absorb_sidecar(path, folder, written);
        }
        if is_takeout_artefact(&name) {
            tracing::debug!(
                path = %path.display(),
                reason = "takeout_artefact",
                "takeout import: left out a Takeout artefact that is not an original"
            );
            return Ok(());
        }
        tracing::trace!(path = %path.display(), ext = %ext, excluded, "takeout import: media file");
        let key = media_key_from_name(&name);
        self.media.push(MediaFile {
            folder: self.layout.folder(source, folder),
            path,
            name: written,
            file_name: name,
            ext,
            key,
            excluded,
        });
        Ok(())
    }

    fn absorb_album_manifest(&mut self, path: PathBuf, folder: usize) -> Result<(), SourceGone> {
        let Some(name) = parent_dir_name_lower(&path) else {
            return Ok(());
        };
        // Year buckets ("Photos from 2021") are not user albums.
        if name.starts_with("photos from ") {
            return Ok(());
        }
        let read = archive::read_bounded(&path, MAX_JSON_BYTES);
        let read = unless_gone(&self.roots, &path, read)?;
        if let Err(error) = &read
            && is_unread(error)
        {
            let reason = waits_on(&path, &error.to_string());
            self.unread_albums.push((folder, reason));
            let note = ScanNote::UnreadableSidecar(error.to_string());
            self.noted.push((path, note));
            return Ok(());
        }
        let manifest = read
            .map_err(|e| e.to_string())
            .and_then(|b| from_object::<AlbumMetadata>(&as_utf8(b)).map_err(|e| e.to_string()));
        let title = manifest
            .unwrap_or_else(|reason| {
                // The album gets the name of its folder, which can be cut short.
                self.noted
                    .push((path.clone(), ScanNote::UnreadableSidecar(reason)));
                AlbumMetadata::default()
            })
            .title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| {
                path.parent()
                    .and_then(Path::file_name)
                    .map_or_default(|n| n.to_string_lossy().into_owned())
            });
        self.add_album(path, folder, title);
        Ok(())
    }

    fn add_album(&mut self, path: PathBuf, folder: usize, title: String) {
        if title.to_lowercase().starts_with("photos from ") {
            return;
        }
        self.albums.push(AlbumManifest {
            path,
            folder,
            title,
        });
    }

    fn absorb_sidecar(
        &mut self,
        path: PathBuf,
        folder: usize,
        name: String,
    ) -> Result<(), SourceGone> {
        let Some(target) = Target::parse(&name) else {
            return Ok(());
        };
        // A malformed sidecar degrades to an empty record rather than aborting the import. It
        // still takes part in pairing, so the file it names never borrows another file's record,
        // and it is reported.
        let read = archive::read_bounded(&path, MAX_JSON_BYTES);
        let read = unless_gone(&self.roots, &path, read)?;
        let is_unread = read.as_ref().is_err_and(is_unread);
        let read = read.map(as_utf8);
        if can_be_translated_manifest(&path)
            && let Ok(bytes) = &read
            && let Some(title) = title_of_whole_manifest(bytes)
        {
            tracing::debug!(path = %path.display(), "takeout import: an album's manifest under a translated name");
            self.add_album(path, folder, title);
            return Ok(());
        }
        let (sidecar, unreadable) = match read
            .map_err(|e| e.to_string())
            .and_then(|b| from_object::<TakeoutSidecar>(&b).map_err(|e| e.to_string()))
        {
            Ok(sidecar) => (sidecar, None),
            Err(reason) => (TakeoutSidecar::default(), Some(reason)),
        };
        let title = sidecar.title.as_ref().map(|t| t.to_lowercase());
        self.sidecars.push(SidecarFile {
            path,
            folder,
            name,
            target,
            title,
            sidecar,
            unreadable,
            is_unread,
        });
        Ok(())
    }

    fn into_extracted(mut self) -> Result<ExtractedImport, AdapterError> {
        let mut layout = std::mem::take(&mut self.layout);
        layout.group(&self.held(), &self.roots)?;
        self.layout = layout;
        // One processing order whatever the walk order and the layout of the parts.
        let layout = &self.layout;
        self.media.sort_by(|a, b| {
            let of = |m: &MediaFile| layout.of(m.folder);
            (of(a), &a.file_name, &a.path).cmp(&(of(b), &b.file_name, &b.path))
        });
        self.sidecars.sort_by(|a, b| {
            let of = |s: &SidecarFile| layout.of(s.folder);
            (of(a), &a.name, &a.path).cmp(&(of(b), &b.name, &b.path))
        });
        self.albums
            .sort_by(|a, b| (layout.of(a.folder), &a.path).cmp(&(layout.of(b.folder), &b.path)));

        let copy_of = self.copies();
        let mut pairs = self.pair_sidecars(&copy_of)?;
        self.note_unread(&copy_of, &mut pairs);
        let mut entries = self.build_entries(&copy_of, &mut pairs);
        entries.sort_by(|a, b| a.primary_path().cmp(b.primary_path()));
        let copies = copy_of.iter().zip(&self.media).filter_map(|(first, copy)| {
            let first = &self.media[(*first)?];
            (!copy.excluded).then(|| (copy.path.clone(), first.path.clone()))
        });
        let same_file: BTreeMap<PathBuf, PathBuf> = copies.collect();
        tracing::debug!(
            files = same_file.len(),
            "takeout import: files that lie where another of the export does"
        );
        let unread = pairs.unread.iter();
        let unread = unread.map(|(i, reason)| (self.media[*i].path.clone(), reason.clone()));
        let unread = unread.collect();
        let mut notes = self.sidecar_notes(&pairs);
        notes.extend(std::mem::take(&mut self.noted));
        let excluded = self.media.iter().filter(|m| m.excluded);
        notes.extend(excluded.map(|m| (m.path.clone(), ScanNote::Excluded)));
        notes.sort_by(|a, b| a.0.cmp(&b.0));
        // Overlapping sources meet a link or an archive that is left out more than once.
        notes.dedup();
        Ok(ExtractedImport {
            entries,
            notes,
            staged_copies: false,
            roots: self.roots,
            embedded_unread: true,
            same_file,
            unread,
        })
    }

    /// Every file that says which roots are of one export.
    fn held(&self) -> Vec<Held<'_>> {
        let media = self.media.iter();
        let media = media.map(|m| {
            let holds = if m.excluded {
                Holds::Excluded(&m.path)
            } else {
                Holds::File(&m.path)
            };
            (m.folder, m.name.as_str(), holds)
        });
        let sidecars = self.sidecars.iter();
        let sidecars = sidecars.map(|s| (s.folder, s.name.as_str(), Holds::File(&s.path)));
        let albums = self.albums.iter();
        let albums = albums.map(|a| (a.folder, "metadata.json", Holds::Title(&a.title)));
        media.chain(sidecars).chain(albums).collect()
    }

    /// For each media file that is a copy, the one it is a copy of. A part that was downloaded
    /// twice, or lies beside its extracted folder, brings each of its files again. One that is
    /// left out is a copy of one that is not, never the other way round.
    fn copies(&self) -> Vec<Option<usize>> {
        let key = |i: usize| {
            let m = &self.media[i];
            (self.layout.of(m.folder), m.name.as_str())
        };
        let mut first: BTreeMap<(FolderOf<'_>, &str), usize> = BTreeMap::new();
        for excluded in [false, true] {
            for i in (0..self.media.len()).filter(|i| self.media[*i].excluded == excluded) {
                first.entry(key(i)).or_insert(i);
            }
        }
        (0..self.media.len())
            .map(|i| {
                let of = first[&key(i)];
                // Two of one root whose names only look alike are two photos.
                let root = |i: usize| self.layout.root(self.media[i].folder);
                (root(i) != root(of)).then_some(of)
            })
            .collect()
    }

    /// Every record whose metadata reached no media file, with why. One reason each; an
    /// unreadable sidecar is only ever that.
    fn sidecar_notes(&self, pairs: &Pairs) -> Vec<(PathBuf, ScanNote)> {
        let sidecars = self.sidecars.iter().enumerate().filter_map(|(i, s)| {
            let note = match &s.unreadable {
                Some(reason) => ScanNote::UnreadableSidecar(reason.clone()),
                None if pairs.used.contains(&i) => return None,
                None if pairs.ambiguous.contains(&i) => ScanNote::AmbiguousSidecar,
                None => ScanNote::SidecarWithoutPair,
            };
            Some((s.path.clone(), note))
        });
        let albums = self.stray_albums().into_iter();
        let albums = albums.map(|path| (path.to_owned(), ScanNote::AmbiguousSidecar));
        let notes: Vec<(PathBuf, ScanNote)> = sidecars.chain(albums).collect();
        for (path, note) in &notes {
            tracing::warn!(
                path = %path.display(),
                ?note,
                "takeout import: a sidecar's metadata reaches no imported file"
            );
        }
        notes
    }

    /// The album manifests with no photo beside them, where the same folder of what may be another
    /// export has photos and no manifest.
    fn stray_albums(&self) -> Vec<&Path> {
        let with_media: BTreeSet<_> = self
            .media
            .iter()
            .map(|m| self.layout.of(m.folder))
            .collect();
        let titled: BTreeSet<_> = self
            .albums
            .iter()
            .map(|a| self.layout.of(a.folder))
            .collect();
        let untitled: BTreeSet<&Path> = with_media
            .difference(&titled)
            .map(|folder| folder.path)
            .collect();
        let stray = self.albums.iter().filter(|album| {
            let folder = self.layout.of(album.folder);
            self.layout.is_marked(album.folder)
                && !with_media.contains(&folder)
                && untitled.contains(folder.path)
        });
        stray.map(|album| album.path.as_path()).collect()
    }

    /// Note the media files whose record or album is not known because a read failed: each file that
    /// has no other record and that such a record may be of, and each in the folder of such an album.
    /// A copy shares its record with the first, so it is noted with it.
    fn note_unread(&self, copy_of: &[Option<usize>], pairs: &mut Pairs) {
        for sidecar in self.sidecars.iter().filter(|s| s.is_unread) {
            let folder = self.layout.of(sidecar.folder);
            let named = sidecar.target.media_name().to_lowercase();
            for (i, media) in self.media.iter().enumerate() {
                let is_known = pairs.of[i].is_some_and(|record| !self.sidecars[record].is_unread);
                if !is_known
                    && self.layout.of(media.folder) == folder
                    && (media.file_name == named || starts_alike(sidecar, media))
                {
                    let reason = sidecar.unreadable.as_deref().unwrap_or_default();
                    pairs.unread.insert(i, waits_on(&sidecar.path, reason));
                }
            }
        }
        let titled: BTreeSet<_> = self
            .albums
            .iter()
            .map(|album| self.layout.of(album.folder))
            .collect();
        for (folder, reason) in &self.unread_albums {
            let folder = self.layout.of(*folder);
            if titled.contains(&folder) {
                continue;
            }
            for (i, media) in self.media.iter().enumerate() {
                if self.layout.of(media.folder) == folder {
                    pairs.unread.insert(i, reason.clone());
                }
            }
        }
        for (copy, first) in copy_of.iter().enumerate() {
            if let Some(reason) = first.and_then(|first| pairs.unread.get(&first)).cloned() {
                pairs.unread.insert(copy, reason);
            }
        }
        for (i, reason) in &pairs.unread {
            tracing::warn!(
                path = %self.media[*i].path.display(),
                reason,
                "takeout import: what the export says of a file could not be read; it is not imported in this run"
            );
        }
    }

    /// Give each media file at most one record of its own folder, in ordered passes over all of
    /// them: the name the record's own name gives, in its case and then in any; the name its
    /// `title` gives, where its own is cut short; and the start of a name.
    ///
    /// A record in another folder is never taken: a same-named photo there is another photo, and
    /// its caption, time and place would be signed onto this one. Nor is one that fits two photos.
    fn pair_sidecars(&self, copy_of: &[Option<usize>]) -> Result<Pairs, SourceGone> {
        let mut pairs = Pairs {
            of: vec![None; self.media.len()],
            ..Pairs::default()
        };
        let passes: [(NameOfRecord, NameOfMedia); 3] = [
            (|s| Some(s.target.media_name()), |m| m.name.clone()),
            (
                |s| Some(s.target.media_name().to_lowercase()),
                |m| m.file_name.clone(),
            ),
            (title_name, |m| m.file_name.clone()),
        ];
        for (of_record, of_media) in passes {
            self.pair_by_name(copy_of, &mut pairs, of_record, of_media)?;
        }
        self.pair_by_start(copy_of, &mut pairs);
        for (copy, first) in copy_of.iter().enumerate() {
            if let Some(first) = first {
                pairs.of[copy] = pairs.of[*first];
            }
        }
        // A copy of a record that is used says nothing that is lost.
        let said: BTreeMap<_, &SidecarFile> = pairs
            .used
            .iter()
            .map(|i| &self.sidecars[*i])
            .map(|s| ((self.layout.of(s.folder), s.target.media_name()), s))
            .collect();
        let mut copies: Vec<usize> = Vec::new();
        for (i, s) in self.sidecars.iter().enumerate() {
            if !pairs.used.contains(&i)
                && let Some(used) = said.get(&(self.layout.of(s.folder), s.target.media_name()))
                && same_content(&used.path, &s.path, &self.roots)?.unwrap_or(false)
            {
                copies.push(i);
            }
        }
        pairs.used.extend(copies);
        self.note_other_exports(&mut pairs);
        Ok(pairs)
    }

    /// The records no media file has yet, by folder and `name`.
    fn free_records(
        &self,
        pairs: &Pairs,
        name: NameOfRecord,
    ) -> BTreeMap<(FolderOf<'_>, String), Vec<usize>> {
        let mut found: BTreeMap<_, Vec<usize>> = BTreeMap::new();
        for (i, sidecar) in self.sidecars.iter().enumerate() {
            if let Some(name) = name(sidecar).filter(|_| !pairs.used.contains(&i)) {
                let key = (self.layout.of(sidecar.folder), name);
                found.entry(key).or_default().push(i);
            }
        }
        found
    }

    fn pair_by_name(
        &self,
        copy_of: &[Option<usize>],
        pairs: &mut Pairs,
        of_record: NameOfRecord,
        of_media: NameOfMedia,
    ) -> Result<(), SourceGone> {
        let records = self.free_records(pairs, of_record);
        let mut wanted: BTreeMap<(FolderOf<'_>, String), Vec<usize>> = BTreeMap::new();
        for (i, media) in self.media.iter().enumerate() {
            if pairs.of[i].is_none() && copy_of[i].is_none() {
                let key = (self.layout.of(media.folder), of_media(media));
                wanted.entry(key).or_default().push(i);
            }
        }
        for (key, media) in wanted {
            let Some(records) = records.get(&key) else {
                continue;
            };
            let readable = records
                .iter()
                .find(|i| self.sidecars[**i].unreadable.is_none());
            let first = *readable.unwrap_or(&records[0]);
            // `photo.jpg.json` and `photo.jpg.supplemental-metadata.json` are both of `photo.jpg`,
            // and one is enough. `photo(1).jpg.json` and `photo.jpg(1).json` are of two photos.
            let of = &self.sidecars[first];
            let mut same = true;
            for record in records.iter().map(|i| &self.sidecars[*i]) {
                same = record.target == of.target
                    || match same_content(&record.path, &of.path, &self.roots)? {
                        Ok(same) => same,
                        Err(error) => {
                            let reason = format!(
                                "whether {} and {} are the same could not be read: {error}. Run \
                                 the same command again. If one of them never reads, leave it out \
                                 with --exclude",
                                record.path.display(),
                                of.path.display()
                            );
                            let of_media = media.iter().map(|i| (*i, reason.clone()));
                            pairs.unread.extend(of_media);
                            false
                        }
                    };
                if !same {
                    break;
                }
            }
            if let ([media], true) = (media.as_slice(), same) {
                pairs.of[*media] = Some(first);
                pairs.used.insert(first);
            } else {
                pairs.ambiguous.extend(records);
            }
        }
        Ok(())
    }

    /// Pair the records whose names were cut short, by the start of a media file's name. Only a
    /// record with a title that fits one file, which no other record fits, is taken.
    fn pair_by_start(&self, copy_of: &[Option<usize>], pairs: &mut Pairs) {
        let mut beside: BTreeMap<FolderOf<'_>, Vec<usize>> = BTreeMap::new();
        for (i, media) in self.media.iter().enumerate() {
            if pairs.of[i].is_none() && copy_of[i].is_none() {
                let folder = self.layout.of(media.folder);
                beside.entry(folder).or_default().push(i);
            }
        }
        let mut fits: Vec<(usize, Vec<usize>)> = Vec::new();
        let mut times: BTreeMap<usize, usize> = BTreeMap::new();
        for (i, sidecar) in self.sidecars.iter().enumerate() {
            if pairs.used.contains(&i) || pairs.ambiguous.contains(&i) {
                continue;
            }
            let folder = beside.get(&self.layout.of(sidecar.folder));
            let fitting = folder.into_iter().flatten().copied();
            let fitting: Vec<usize> = fitting
                .filter(|m| starts_alike(sidecar, &self.media[*m]))
                .collect();
            for media in &fitting {
                *times.entry(*media).or_default() += 1;
            }
            fits.push((i, fitting));
        }
        for (record, media) in fits {
            match media.as_slice() {
                [] => {}
                [media] if times[media] == 1 && self.sidecars[record].title.is_some() => {
                    pairs.of[*media] = Some(record);
                    pairs.used.insert(record);
                }
                _ => {
                    pairs.ambiguous.insert(record);
                }
            }
        }
    }

    /// Mark the records left over that name a photo without one in the same folder of what may be
    /// another export.
    fn note_other_exports(&self, pairs: &mut Pairs) {
        let elsewhere: BTreeSet<(&Path, &str)> = self
            .media
            .iter()
            .enumerate()
            .filter(|(i, m)| pairs.of[*i].is_none() && self.layout.is_marked(m.folder))
            .map(|(_, m)| (self.layout.of(m.folder).path, m.name.as_str()))
            .collect();
        for (i, sidecar) in self.sidecars.iter().enumerate() {
            let name = sidecar.target.media_name();
            let path = self.layout.of(sidecar.folder).path;
            if !pairs.used.contains(&i)
                && self.layout.is_marked(sidecar.folder)
                && elsewhere.contains(&(path, name.as_str()))
            {
                pairs.ambiguous.insert(i);
            }
        }
    }

    /// Group media into candidates (collapsing edited/original pairs) and fold each entry.
    /// A file that may be a copy of another is one of its own, for the import to compare.
    fn build_entries(&self, copy_of: &[Option<usize>], pairs: &mut Pairs) -> Vec<SourceEntry> {
        let mut titles: BTreeMap<FolderOf<'_>, &str> = BTreeMap::new();
        for album in &self.albums {
            let folder = self.layout.of(album.folder);
            titles.entry(folder).or_insert(&album.title);
        }
        // Group by (folder, original-stem, ext, dup): an edited rendition shares its original's key.
        type GroupKey<'a> = (FolderOf<'a>, String, String, u32);
        let mut groups: BTreeMap<GroupKey<'_>, Vec<usize>> = BTreeMap::new();
        let mut entries = Vec::new();
        for (mi, m) in self.media.iter().enumerate() {
            if m.excluded {
                continue;
            }
            if copy_of[mi].is_some() {
                entries.push(self.entry_for(mi, &[], pairs, &titles));
                continue;
            }
            let base = strip_edited_marker(&m.key.base).unwrap_or_else(|| m.key.base.clone());
            groups
                .entry((self.layout.of(m.folder), base, m.key.ext.clone(), m.key.dup))
                .or_default()
                .push(mi);
        }

        for indices in groups.values() {
            let originals: Vec<usize> = indices
                .iter()
                .copied()
                .filter(|&i| strip_edited_marker(&self.media[i].key.base).is_none())
                .collect();
            let editeds: Vec<usize> = indices
                .iter()
                .copied()
                .filter(|&i| strip_edited_marker(&self.media[i].key.base).is_some())
                .collect();

            if originals.len() == 1 && !editeds.is_empty() {
                // One stacked candidate: original is primary, each edited rendition an alternate.
                // An entry has one record, so one that the rendition has of its own is reported.
                for record in editeds.iter().filter_map(|&i| pairs.of[i]) {
                    pairs.used.remove(&record);
                    pairs.ambiguous.insert(record);
                }
                entries.push(self.entry_for(originals[0], &editeds, pairs, &titles));
            } else {
                for &i in indices {
                    entries.push(self.entry_for(i, &[], pairs, &titles));
                }
            }
        }
        entries
    }

    /// Build a [`SourceEntry`] for the primary media `pi`, stacking `extras` as alternates and
    /// folding the primary's exporter sidecar + album membership.
    fn entry_for(
        &self,
        pi: usize,
        extras: &[usize],
        pairs: &Pairs,
        titles: &BTreeMap<FolderOf<'_>, &str>,
    ) -> SourceEntry {
        let primary = &self.media[pi];
        let sidecar = pairs.of[pi].map(|si| &self.sidecars[si].sidecar);
        let albums = titles.get(&self.layout.of(primary.folder)).copied();
        let albums: Vec<String> = albums.map(str::to_owned).into_iter().collect();
        let metadata = fold(sidecar, albums);

        let detected_type = if group::is_video(&primary.ext) {
            AssetType::Video
        } else {
            AssetType::Photo
        };

        if extras.is_empty() {
            let members = vec![(primary.path.clone(), MemberRole::Primary)];
            SourceEntry {
                candidate: ImportCandidate {
                    source_paths: vec![primary.path.clone()],
                    detected_type,
                    stack_type: None,
                    detection_method: None,
                    detection_key: None,
                    members,
                },
                metadata,
            }
        } else {
            let mut members = vec![(primary.path.clone(), MemberRole::Primary)];
            let mut source_paths = vec![primary.path.clone()];
            for &ei in extras {
                members.push((self.media[ei].path.clone(), MemberRole::Alternate));
                source_paths.push(self.media[ei].path.clone());
            }
            SourceEntry {
                candidate: ImportCandidate {
                    source_paths,
                    detected_type,
                    stack_type: Some(StackType::Custom),
                    detection_method: Some(DetectionMethod::FilenameStem),
                    detection_key: Some(
                        strip_edited_marker(&primary.key.base)
                            .unwrap_or_else(|| primary.key.base.clone()),
                    ),
                    members,
                },
                metadata,
            }
        }
    }
}

/// The name a pass looks for, read from a record or from a media file.
type NameOfRecord = fn(&SidecarFile) -> Option<String>;
type NameOfMedia = fn(&MediaFile) -> String;

/// The file name a record's `title` gives, where the record's own name is the start of it. One
/// that says something else is the record of another photo, whose title is no file name.
fn title_name(sidecar: &SidecarFile) -> Option<String> {
    let title = sidecar.title.as_ref()?;
    is_start_of(&sidecar.target.start.to_lowercase(), title)
        .then(|| numbered(title, sidecar.target.counter))
}

/// Whether a record whose name was cut short can be the one of `media`: the names share a start
/// that is long enough, the counters agree, and the title says nothing else. One without a title
/// can be, and nothing says that it is.
fn starts_alike(sidecar: &SidecarFile, media: &MediaFile) -> bool {
    let start = sidecar.target.start.to_lowercase();
    // An edited copy has no record. One cut short before `-edited` is of the original.
    if strip_edited_marker(&media.key.base).is_some() {
        return false;
    }
    let (stem, dotted) = if sidecar.target.counter > 0 {
        if media.key.dup != sidecar.target.counter {
            return false;
        }
        let ext = &media.key.ext;
        let dotted = if ext.is_empty() {
            media.key.base.clone()
        } else {
            format!("{}.{ext}", media.key.base)
        };
        (media.key.base.as_str(), dotted)
    } else {
        let stem = media.file_name.rsplit_once('.');
        let stem = stem.map_or(media.file_name.as_str(), |(stem, _)| stem);
        (stem, media.file_name.clone())
    };
    let shared = if dotted.starts_with(&start) {
        start.len()
    } else if start.starts_with(&dotted) {
        dotted.len()
    } else {
        return false;
    };
    if shared < TRUNCATION_MIN_PREFIX {
        return false;
    }
    sidecar.title.as_ref().is_none_or(|title| {
        let (titled, ext) = title.rsplit_once('.').unwrap_or((title, &media.ext));
        let whole = titled.chars().count() == stem.chars().count();
        ext == media.ext
            && is_start_of(stem, titled)
            && (whole || media.file_name.len() >= CUT_NAME_BYTES)
    })
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests;
