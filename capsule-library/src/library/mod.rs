pub(crate) mod attestations;
pub(crate) mod auth_gate;
pub(crate) mod cache;
pub(crate) mod cut_off;
pub(crate) mod derivative_root;
pub(crate) mod error;
pub(crate) mod filesystem;
pub use filesystem::network_filesystem;
pub(crate) mod init;
pub(crate) mod key_pins;
#[allow(clippy::module_inception)]
pub(crate) mod library;
pub(crate) mod lock;
pub(crate) mod media_name;
pub(crate) mod moderation_evidence;
pub(crate) mod open;
pub(crate) mod paths;
pub(crate) mod rebuild;
pub(crate) mod receipts;
pub(crate) mod scrub;
pub(crate) mod space;
pub(crate) mod storage_verify;
pub(crate) mod volume;

pub use attestations::{
    AttestationStoreError, StorageAttestation, append_attestation, load_attestation_log,
    load_attestations,
};
pub use auth_gate::{
    DEFAULT_GRACE, GateError, GateKeeper, GatedQueryError, GatedView, GraceClock, LocalAuthError,
    LocalAuthGate, SystemGraceClock, ViewGuard,
};
pub use cache::{EvictionReport, cache_sweep};
pub use error::LibraryError;
pub use init::init_library;
pub use key_pins::{
    KeyPinError, KeyPinOutcome, KeyPinRestoreOutcome, PinnedKeys, attestation_key_pins_path,
    check_attestation_key_pins, load_pinned_attestation_keys, pin_attestation_keys,
    read_attestation_key_pins, restore_attestation_key_pins, trust_attestation_key,
};
pub use library::Library;
pub use moderation_evidence::{
    ModerationEvidenceError, keep_moderation_record, load_moderation_evidence,
    moderation_evidence_path,
};
pub use open::{holds_no_library, open_library, open_library_to_rebuild, repair_config};
pub use paths::{
    ThumbnailSize, attestations_path, media_dir, media_path, meta_cache_path,
    provisional_thumbnail_path, receipts_path, sidecar_path, thumbnail_path, tmp_path,
    transcode_h264_path, transcode_live_path, uuid_shard,
};
pub use rebuild::{rebuild_index, rebuild_index_watched};
pub use receipts::{
    CustodyReceipt, CustodyReceiptCore, ReceiptExpectations, ReceiptRejection, ReceiptStoreError,
    append_receipt, authenticate_receipt, load_receipts, verify_receipt,
};
pub use space::{available_bytes, largest_asset_fits, streaming_recommended};
pub use storage_verify::{
    BlobRole, BlobVerdict, DeepResult, ReleaseDecision, ReleaseGate, RetainReason, StorageVerdict,
    StorageVerifier, VerifierError, release_blobs, release_move_source, release_owned_original,
};
pub use volume::{LibraryGone, readable, volume_failure};
