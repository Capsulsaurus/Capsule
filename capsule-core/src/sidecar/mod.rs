pub(crate) mod album_doc;
pub(crate) mod capture_facts;
pub(crate) mod entry;
pub(crate) mod export;
pub mod gps_capture;
pub mod info;
pub(crate) mod label;
pub(crate) mod library_config;
pub mod library_version;
#[cfg(feature = "schema")]
pub mod planned;
pub(crate) mod rebase;
pub(crate) mod region;
#[cfg(feature = "schema")]
pub mod schema;
pub mod shape;
pub mod sidecar_v1;
pub(crate) mod signed_doc;
pub(crate) mod smart_album;
pub(crate) mod stack_doc;

pub use album_doc::{
    ALBUM_DOC_SCHEMA_V1, AlbumDocV1, MAX_ALBUM_RETENTION_SECS, MIN_ALBUM_RETENTION_SECS,
    album_retention_secs,
};
pub use capture_facts::{
    CaptureSettings, CaptureSource, CaptureTz, MAX_CAPTION_BYTES, MAX_CODEC_BYTES,
    MAX_EXIF_TEXT_BYTES, MAX_FILE_NAME_BYTES, MediaSubtype, SourceTimes, VideoInfo,
    clean_exif_text, clean_file_name,
};
pub use entry::{CopiedFrom, link};
pub use export::{ExportPrivacy, sidecar_for_export};
pub use gps_capture::GpsCapture;
pub use label::{LabelError, MAX_LABEL_BYTES, normalize_label};
pub use library_config::{LIBRARY_CONFIG_VERSION, LibraryConfigCbor, LibraryConfigError};
pub use library_version::LibraryVersionCbor;
pub use rebase::Fork;
pub use region::{
    Region, RegionError, RegionShape, Regions, live_region, merge_region_register, merge_regions,
    write_region,
};
pub use sidecar_v1::{
    AiTag, Attachment, CameraId, CullFlag, Dimensions, Gps, GpsSource, Lqip, SIDECAR_SCHEMA_V1,
    SidecarV1, StackMembership, StackRole,
};
pub use signed_doc::{DocError, Merged, SeenVersions};
pub use smart_album::{GpsTerm, LabelContext, LabelLevel, Predicate, predicate};
pub use stack_doc::{STACK_DOC_SCHEMA_V1, StackDocV1};
