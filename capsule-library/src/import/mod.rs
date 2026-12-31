//! Import: scanning a source, planning against the library index, and executing the plan
//! (staged or streaming). The pure half — grouping, scope, default-album resolution and the
//! upload policy — is `capsule_core::import`, re-exported here so callers name one path.

pub(crate) mod archive;
pub(crate) mod attributes;
pub(crate) mod camera;
pub(crate) mod dry_run;
pub(crate) mod empty;
pub(crate) mod enrichment;
pub(crate) mod exclude;
pub(crate) mod executor;
pub(crate) mod executor_cancellation;
pub(crate) mod folders;
mod held;
pub(crate) mod importers;
pub(crate) mod inspect;
pub(crate) mod json_text;
pub(crate) mod planner;
pub(crate) mod progress;
pub(crate) mod record;
pub(crate) mod rejoin;
pub(crate) mod relocate;
pub(crate) mod roots;
pub(crate) mod scanner;
pub(crate) mod sources;
pub(crate) mod stages;
pub(crate) mod staging;
pub(crate) mod steady;
pub(crate) mod streaming;
pub(crate) mod suspects;
mod walk;

pub use camera::{
    CameraAdapter, CameraDevice, CameraError, CameraObject, CameraReceipt, ObjectFailure,
    PtpCamera, ReceivedObject, StorageFailure, safe_file_name,
};
pub use capsule_core::import::*;
pub use dry_run::{FileForecast, ForesightError, foresee, foresee_relocation};
pub use empty::{DamagedFile, EmptyFile};
pub use enrichment::{FAVORITE_RATING, SourceMetadataIndex, sidecar_enrichment};
pub use exclude::{BadPattern, Exclusions, literally, pattern_of_folder};
pub use executor::{
    Interlude, NotEnoughSpace, execute, execute_beside, execute_with_source_metadata,
};
pub use executor_cancellation::CancellationToken;
pub use folders::{FolderAlbum, FolderAlbumError, FolderAlbums};
pub use importers::signs::{ExportFound, ForeignExports, FoundExport};
pub use importers::takeout::TakeoutAdapter;
pub use importers::{
    AdapterError, ExtractedImport, ExtractedMetadata, ExtractedRegion, FoldSource, GeoPoint,
    ImportProvider, SourceAdapter, SourceEntry,
};
pub use inspect::{Decoded, Found, Inspected, Inspection, Recognised, Support, Tried, inspect};
pub use planner::{
    HeldMember, Holder, ImportActionPlan, ImportConfig, ImportDecision, MoveFromArchive,
    PlanCounts, ReadSoFar, ReadingStopped, plan, plan_by_reading, plan_by_reading_while,
    plan_relocation,
};
pub use progress::{
    ImportExecutionSummary, ImportOutcome, ImportProgressEvent, ImportStop, JoinKind, NotJoined,
};
pub use record::{
    ImportRecords, KnownSources, ReadRecords, RecordError, RecordedFile, RecordedOutcome,
    RecordedRun, RunState, SeenSource,
};
pub use rejoin::{ApartGroup, ApartMember};
pub use relocate::{CannotRelocate, LeftInPlace, check_relocation};
pub use roots::{SourceGone, way_past};
pub use scanner::{
    scan as scan_paths, scan_excluding as scan_paths_excluding, scan_watched as scan_paths_watched,
    scan_with_records as scan_paths_with_records,
};
pub use stages::{ImportStage, StageEvent, StageObserver};
pub(crate) use steady::may_pass;
pub use streaming::{
    AssetUploader, StreamHalt, StreamedOutcome, StreamedState, StreamingError, StreamingEvent,
    StreamingOptions, StreamingReport, UploadHalt, execute_streaming,
};
pub use suspects::{CopyOf, Looked, Suspect};
