//! Third-party **source adapters** (the shared seam every importer implements).
//!
//! Migration from another photo service is an import, not a new pipeline: a [`SourceAdapter`]
//! yields `(bytes-source, extracted-metadata)` entries into the same [Scan & Extract] stage the
//! filesystem [`scanner`](crate::import::scanner) feeds, and the pure
//! [`planner`](crate::import::planner) and [`executor`](crate::import::executor) are **unchanged**.
//!
//! What an adapter owns is *structure awareness*: metadata the exporting service carries
//! out-of-band (an accompanying JSON/CSV, an album manifest) is folded into
//! [`ExtractedMetadata`] **before** planning, under a fixed precedence — embedded EXIF wins over
//! exporter-side records, **except** for constructs the exporter is authoritative for (album
//! membership, favorites/rating, and the descriptions the user typed there). The
//! fold happens at extraction, so the planner's determinism contract holds: a given export yields
//! the same [`ScanResult`] on every run.
//!
//! The folded record is not planner input only. The
//! [executor](crate::import::execute_with_source_metadata) writes it into the **signed
//! sidecar** at import through [`enrichment`](crate::import::enrichment) — capture time
//! and GPS as fallbacks behind the file's own EXIF, and the exporter-authoritative constructs
//! (description, favorites, album membership) unconditionally — so a migrated library keeps what
//! the exporting service carried instead of discarding it once the plan is built.
//!
//! Capsule's own export needs no adapter and no `--provider`: the plain scan recognises its files
//! ([`capsule_export`]) and folds them into the same [`ExtractedMetadata`]. An export that does need
//! one is found by that scan too ([`signs`]), which then ends before anything is imported.
//!
//! The committed adapters are [`takeout::TakeoutAdapter`] (Google Takeout) and the
//! [camera adapter](crate::import::camera::CameraAdapter) (PTP/IP); the iCloud and Immich
//! adapters are post-v1 and land on this same seam.
//!
//! [Scan & Extract]: https://docs/design/import/pipeline/#scan--extract

pub(crate) mod capsule_export;
pub(crate) mod signs;
pub(crate) mod takeout;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use capsule_core::domain::CaptureTime;
use capsule_core::import::scan::{ImportCandidate, ScanNote, ScanResult, SourceRoot};
use capsule_core::sidecar::{CaptureSource, RegionShape};
use thiserror::Error;

use crate::exif::ResolvedCapture;
use crate::import::roots::SourceGone;

/// The exporting service an adapter migrates from (for logs / telemetry / user-facing labels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportProvider {
    /// Google Photos via Google Takeout.
    GoogleTakeout,
    /// iCloud Photos export (post-v1).
    ICloud,
    /// Immich export/API (post-v1).
    Immich,
    /// A camera over PTP/IP ([`CameraAdapter`](crate::import::camera::CameraAdapter)).
    Camera,
}

/// Errors surfaced while walking an export. Malformed *per-file* exporter metadata is tolerated
/// (the entry degrades to no exporter record, and [`ExtractedImport::notes`] names the file); these errors are reserved for failures that abort
/// the whole extraction (no parts supplied, an unreadable root).
#[derive(Debug, Error)]
pub enum AdapterError {
    /// No export parts were supplied.
    #[error("no import parts supplied")]
    NoParts,
    /// A supplied export root could not be walked.
    #[error("io reading export root {root}: {reason}")]
    Io {
        /// The offending root path.
        root: String,
        /// The underlying error text.
        reason: String,
    },
    /// A part went away while it was read.
    #[error(transparent)]
    Gone(#[from] SourceGone),
    /// An archive of the export could not be read. The export is refused whole, because a
    /// missing part takes the metadata of files in the others with it.
    #[error("{archive} cannot be read as a ZIP archive: {reason}")]
    Archive {
        /// The archive.
        archive: String,
        /// What is wrong with it.
        reason: String,
    },
    /// Two places have a file of one name and folder, and whether it is the same one, so that they are
    /// parts of one export, could not be read.
    #[error(
        "whether {one} and {other} are the same file could not be read, and with it whether the \
         records beside one belong to the photos beside the other: {reason}. Run the same command \
         again. If one of them never reads, leave it out with --exclude"
    )]
    NotCompared {
        /// The first file.
        one: String,
        /// The other one.
        other: String,
        /// Why it could not be read.
        reason: String,
    },
    /// The numbers of the export's archives leave one out.
    #[error(
        "part {part} of {export} is missing. Put it beside the others, because it may hold the \
         captions, times and places of their photos; if it is lost, extract the parts you have \
         and import that folder"
    )]
    MissingPart {
        /// The export, as its archives name it.
        export: String,
        /// The number of the missing one.
        part: String,
    },
    /// The user left out one part of an export and not the others.
    #[error(
        "part {part} of {export} was left out by an exclusion, and it may hold the captions, times \
         and places of the photos in the others. Exclude the files you do not want and not the \
         part, or extract the parts you want and import that folder"
    )]
    ExcludedPart {
        /// The export, as its archives name it.
        export: String,
        /// The number of the part that was left out.
        part: String,
    },
}

/// Which side a folded field was ultimately taken from, per the precedence rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldSource {
    /// From the file's own embedded metadata (EXIF) — the authoritative source for capture time
    /// and GPS when present.
    Embedded,
    /// From the exporting service's out-of-band record (JSON sidecar, CSV, album manifest).
    Exporter,
    /// Neither side carried the field.
    Absent,
}

/// A WGS-84 point folded from either embedded EXIF or the exporter's record.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GeoPoint {
    /// Latitude (WGS-84).
    pub lat: f64,
    /// Longitude (WGS-84).
    pub lon: f64,
}

/// The out-of-band metadata an adapter folds for one media entry, with the precedence already
/// resolved. This is the artifact the [Takeout mapping table] validates, one field per rule, and
/// what [`sidecar_enrichment`](crate::import::sidecar_enrichment) maps onto the
/// signed sidecar's fields at import.
///
/// [Takeout mapping table]: https://docs/design/import/pipeline/#third-party-importers
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedMetadata {
    /// Capture time: embedded EXIF `DateTimeOriginal` if present, else the exporter's taken-time.
    pub taken_time: Option<ResolvedCapture>,
    /// Which side [`taken_time`](Self::taken_time) came from.
    pub taken_time_source: FoldSource,
    /// Where [`taken_time`](Self::taken_time) is from when the exporter's record says that it only
    /// stands in for a capture time nobody knows, or when it is that of the container of the video
    /// this file is stacked with.
    pub taken_time_stand_in: Option<CaptureSource>,
    /// GPS fix: embedded EXIF GPS if present, else the exporter's coordinates.
    pub gps: Option<GeoPoint>,
    /// Which side [`gps`](Self::gps) came from.
    pub gps_source: FoldSource,
    /// User-typed description — **exporter-authoritative** (it comes before one in the file).
    pub description: Option<String>,
    /// The time the user corrected [`taken_time`](Self::taken_time) to, where the exporter records
    /// both — **exporter-authoritative**, and written as the user's correction.
    pub taken_time_correction: Option<CaptureTime>,
    /// Where the user has the photo, to full precision, and not only as a fallback: this record's
    /// place, then those of the records of identical files. A record does not say whether the user
    /// or the file put the photo there, so the write site compares them with the fix in the file.
    pub gps_users: Vec<GeoPoint>,
    /// Favorite/starred flag — **exporter-authoritative**.
    pub favorite: bool,
    /// Stars, 0 to 5, from an exporter that has them — **exporter-authoritative**, and before
    /// [`favorite`](Self::favorite).
    pub rating: Option<u8>,
    /// Labels, from an exporter that has them — **exporter-authoritative**.
    pub labels: Vec<String>,
    /// Labelled regions of the image — **exporter-authoritative**.
    pub regions: Vec<ExtractedRegion>,
    /// Album memberships this entry belongs to — **exporter-authoritative**. Deterministically
    /// ordered (sorted, de-duplicated).
    pub albums: Vec<String>,
    /// The name the exporter's record gives the entry's primary media file, which the archive may
    /// have shortened or numbered.
    pub original_filename: Option<String>,
}

impl Default for ExtractedMetadata {
    fn default() -> Self {
        Self {
            taken_time: None,
            taken_time_source: FoldSource::Absent,
            taken_time_stand_in: None,
            gps: None,
            gps_source: FoldSource::Absent,
            description: None,
            taken_time_correction: None,
            gps_users: Vec::new(),
            favorite: false,
            rating: None,
            labels: Vec::new(),
            regions: Vec::new(),
            albums: Vec::new(),
            original_filename: None,
        }
    }
}

impl ExtractedMetadata {
    /// Fill in from `copy`, the record of an identical file: every album and label of either, a
    /// favourite if either is one, and of the rest what this record does not have. That includes
    /// a correction of the time or the place this record has uncorrected.
    pub(crate) fn fill_from(&mut self, copy: &Self) {
        for (own, more) in [
            (&mut self.albums, &copy.albums),
            (&mut self.labels, &copy.labels),
        ] {
            own.extend(more.iter().cloned());
            own.sort();
            own.dedup();
        }
        self.favorite |= copy.favorite;
        self.rating = self.rating.or(copy.rating);
        let better = self.taken_time_stand_in.is_some() && copy.taken_time_stand_in.is_none();
        if self.taken_time.is_none() || (better && copy.taken_time.is_some()) {
            self.taken_time_stand_in = copy.taken_time_stand_in;
            self.taken_time.clone_from(&copy.taken_time);
            self.taken_time_source = copy.taken_time_source;
        }
        self.taken_time_correction = self.taken_time_correction.or(copy.taken_time_correction);
        if self.gps.is_none() {
            self.gps = copy.gps;
            self.gps_source = copy.gps_source;
        }
        for place in &copy.gps_users {
            if !self.gps_users.contains(place) {
                self.gps_users.push(*place);
            }
        }
        if self.description.is_none() {
            self.description.clone_from(&copy.description);
        }
        if self.regions.is_empty() {
            self.regions.clone_from(&copy.regions);
        }
        if self.original_filename.is_none() {
            self.original_filename.clone_from(&copy.original_filename);
        }
    }
}

/// One labelled region of an image, as an exporter records it.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedRegion {
    /// The outline.
    pub shape: RegionShape,
    /// Its labels.
    pub labels: Vec<String>,
}

/// One normalized import entry: the [`ImportCandidate`] the pure planner consumes plus the folded
/// exporter [`ExtractedMetadata`] for its primary media file.
#[derive(Debug, Clone)]
pub struct SourceEntry {
    /// The candidate fed verbatim to [`plan`](crate::import::plan).
    pub candidate: ImportCandidate,
    /// The folded out-of-band metadata for this entry's primary media file.
    pub metadata: ExtractedMetadata,
}

impl SourceEntry {
    /// The primary media path of this entry (the key callers look metadata up by).
    pub fn primary_path(&self) -> &PathBuf {
        self.candidate.primary_path()
    }
}

/// The result of walking an export: normalized entries in a deterministic order.
#[derive(Debug, Default, Clone)]
pub struct ExtractedImport {
    /// Entries, ordered deterministically (sorted by primary path) so a given export yields the
    /// same [`ScanResult`] on every run.
    pub entries: Vec<SourceEntry>,
    /// The exporter's files that no entry carries: a sidecar that pairs with nothing or that could
    /// not be parsed. Sorted by path.
    pub notes: Vec<(PathBuf, ScanNote)>,
    /// Whether the files are copies the adapter made, whose file system dates say nothing of the
    /// originals.
    pub staged_copies: bool,
    /// The parts that were there when they were read. Empty for copies the adapter made.
    pub roots: Vec<SourceRoot>,
    /// Whether what the media files say of themselves is still to be folded in, because the adapter
    /// does not read them. The import then puts the time and place in an entry's primary file before
    /// those of [`ExtractedMetadata`], for every file of the entry.
    pub embedded_unread: bool,
    /// The files that are, by where they lie, one file of the export with another, and that one. The
    /// parts of an export can overlap. Only their bytes say whether they are.
    pub same_file: BTreeMap<PathBuf, PathBuf>,
    /// The files whose records a failing disk or connection kept from being read
    /// ([`ScanResult::unread`]).
    pub unread: BTreeMap<PathBuf, String>,
}

impl ExtractedImport {
    /// Build the [`ScanResult`] the pure [planner](crate::import::plan) consumes. This is the
    /// only handoff into the pipeline — the adapter **feeds** the planner and never modifies it.
    pub fn to_scan_result(&self) -> ScanResult {
        ScanResult {
            candidates: self.entries.iter().map(|e| e.candidate.clone()).collect(),
            notes: self.notes.clone(),
            roots: self.roots.clone(),
            passed_over: Vec::new(),
            unread: self.unread.clone(),
        }
    }

    /// The folded exporter metadata for a media file, looked up by its primary path.
    pub fn metadata_for(&self, primary: &Path) -> Option<&ExtractedMetadata> {
        self.entries
            .iter()
            .find(|e| e.primary_path().as_path() == primary)
            .map(|e| &e.metadata)
    }
}

/// A third-party import source adapter — the seam every provider importer implements.
///
/// An implementation normalizes an exporting service's on-disk layout into `(bytes-source,
/// extracted-metadata)` [entries](SourceEntry), folding out-of-band metadata under the precedence
/// rule **before** the planner sees it. Implementations MUST be deterministic: the same `parts`
/// (in any order) yield the same [`ExtractedImport`] every run.
pub trait SourceAdapter {
    /// The service this adapter migrates from.
    fn provider(&self) -> ImportProvider;

    /// Walk the export `parts` (one or more roots — a single export directory, or the several
    /// extracted parts of a split archive) and produce the normalized entries. Split-archive
    /// parts are merged: a media file in one part pairs with its exporter sidecar in another.
    fn extract(&self, parts: &[PathBuf]) -> Result<ExtractedImport, AdapterError>;
}
