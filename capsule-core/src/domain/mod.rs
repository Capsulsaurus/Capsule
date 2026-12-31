pub(crate) mod capture_time;
pub(crate) mod capture_tz_source;
pub(crate) mod detection_method;
pub(crate) mod gps_datum;
pub(crate) mod import_mode;
pub(crate) mod location;
pub(crate) mod member_role;
pub mod model_identity;
pub(crate) mod stack_type;

pub use capture_time::{CaptureTime, InvalidCaptureTime};
pub use capture_tz_source::CaptureTzSource;
pub use detection_method::DetectionMethod;
// `exif`, which reads positions from files, is its only user and is `native`-gated.
#[cfg(feature = "native")]
pub(crate) use gps_datum::storable;
pub use gps_datum::{BD09_FOLD_BOUND_METRES, DatumFoldError, EntryDatum, GpsDatum, StorableFix};
pub use import_mode::ImportMode;
pub use location::{GeoBox, GeoDisc, GridCell, LocationCell, LocationError, Wgs84Location};
pub use member_role::MemberRole;
pub use model_identity::{
    DistanceMetric, EmbeddingDim, ModelId, ModelVersion, RegistryError, TaskKind,
};
pub use stack_type::StackType;
