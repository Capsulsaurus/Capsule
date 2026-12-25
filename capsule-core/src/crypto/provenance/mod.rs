//! Signed manifests and append-only provenance chains (SSoT: [Cryptography — Provenance]).
//!
//! - `action` — the closed lifecycle-action and derivative-role enums.
//! - `checkpoint` — the [`Checkpoint`] that lets a server release earlier records.
//! - `manifest` — [`AssetManifest`] / [`DerivativeManifest`] with their canonical signing
//!   bytes and two hybrid signatures.
//! - [`continuity`] — how a resynced feed entry stands to the chain head a client holds.
//! - `record` — [`ProvenanceRecord`] and the hash-chained [`ProvenanceChain`].
//!
//! Verification of all of this flows through the single [`verify_asset`] chokepoint.
//!
//! [`verify_asset`]: crate::crypto::verify_asset::verify_asset
//! [Cryptography — Provenance]: https://docs/design/cryptography/provenance/

mod action;
mod checkpoint;
pub mod continuity;
mod manifest;
mod newer;
mod record;

pub use action::{Action, DerivativeRole};
pub use checkpoint::{CHECKPOINT_AFTER, Checkpoint, trashed_by};
pub use manifest::{
    ASSET_MANIFEST_SCHEMA, ASSET_MANIFEST_VERSION, AssetManifest, DERIVATIVE_MANIFEST_SCHEMA,
    DERIVATIVE_MANIFEST_VERSION, DerivativeCore, DerivativeManifest, Generator, GeneratorFamily,
    KeyMode, ManifestCore, ManifestSchema, WrappedFileKey, retention_window,
};
pub use newer::NewerVersion;
pub use record::{
    ChainError, PROVENANCE_RECORD_VERSION, ProvenanceChain, ProvenanceRecord, RecordDecodeError,
    sealing_manifest,
};
