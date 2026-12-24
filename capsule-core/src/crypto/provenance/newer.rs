//! What a structure from a newer writer is called on every path that meets one.
//!
//! A structure above this build's version is kept byte for byte and never applied ([Versioning —
//! invariant 3]). Each reader needs the same two facts to say so: which part declares the version,
//! and what it declares.
//!
//! [Versioning — invariant 3]: https://docs/design/versioning/#system-invariants

use jiff::civil::Date;
use thiserror::Error;

use super::manifest::{ASSET_MANIFEST_SCHEMA, DERIVATIVE_MANIFEST_SCHEMA};
use super::record::PROVENANCE_RECORD_VERSION;
use crate::crypto::primitives::PROTOCOL_VERSION;

/// The part of an asset's records that is of a later version than this build reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum NewerVersion {
    /// The provenance record's own `version`.
    #[error("record version {0} is newer than this build reads ({PROVENANCE_RECORD_VERSION})")]
    Record(u64),
    /// The signed schema of the asset manifest.
    #[error("manifest schema {0} is newer than this build reads ({ASSET_MANIFEST_SCHEMA})")]
    Manifest(u64),
    /// The signed schema of a derivative manifest.
    #[error(
        "derivative manifest schema {0} is newer than this build reads ({DERIVATIVE_MANIFEST_SCHEMA})"
    )]
    Derivative(u64),
    /// The signed protocol date of the asset manifest.
    #[error("protocol date {0} is newer than this build implements ({PROTOCOL_VERSION})")]
    Protocol(Date),
    /// The `sidecar_schema` of the sealed sidecar.
    #[error("sidecar schema {0} is newer than this build reads")]
    Sidecar(u16),
}
