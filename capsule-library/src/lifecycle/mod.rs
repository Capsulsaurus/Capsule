//! The offline asset lifecycle — the integration layer that ties the cryptographic data
//! plane to the on-disk client library, and the substrate the CLI showcase drives.
//!
//! A [`Workspace`] holds an unlocked [`Account`], the per-album key material + its
//! [`ReferenceAuthority`], and the signed device directory. Each operation produces the
//! design's real artifacts and self-checks them through [`verify_asset`]:
//!
//! - [`import_asset`](Workspace::import_asset) — derive the file key, STREAM-encrypt to get
//!   the content hash, build + sign the create manifest, append the provenance chain, write
//!   the signed [`SidecarV1`], and gate on `verify_asset == Accept`.
//! - [`tag_add`](Workspace::tag_add) / [`set_caption`](Workspace::set_caption) — CRDT edits
//!   emitting a `metadata-update` provenance record.
//! - [`soft_delete`](Workspace::soft_delete) / [`restore`](Workspace::restore) /
//!   [`purge`](Workspace::purge) — `delete` (with a signed retention window) and
//!   `trash-restore` lifecycle records, and the hard delete, each judged by the signed
//!   `retention_until`.
//! - [`export_backup`](Workspace::export_backup) / [`import_backup`](Workspace::import_backup)
//!   — the portable artifact round-trip; the client stores plaintext, so ciphertext is
//!   regenerated deterministically from the manifest's recorded nonce prefix.
//! - [`adopt_remote_head`](Workspace::adopt_remote_head) /
//!   [`adopt_remote_original`](Workspace::adopt_remote_original) /
//!   [`adopt_remote_history`](Workspace::adopt_remote_history) — hold an asset another
//!   device wrote, from a verified sync entry (and, for an asset first seen past its create,
//!   its fetched earlier records): its chain, sidecar, sealed metadata blob and original under
//!   `media/`, indexed, so the verbs above work on it as on an import.
//!
//! Clients store **plaintext** locally (original + signed sidecar + provenance chain);
//! encryption produces the artifacts that cross a boundary. An album is founded as an MLS
//! group with one member, and [`rotate_epoch`](Workspace::rotate_epoch) opens its next epoch. Adding
//! a second member is #1787.
//!
//! [`verify_asset`]: capsule_core::crypto::verify_asset::verify_asset
//! [`ReferenceAuthority`]: capsule_core::crypto::authority::ReferenceAuthority

mod admission;
mod album;
mod attachments;
mod authors;
mod backup;
mod commit;
mod default_album;
mod derivatives;
#[cfg(test)]
pub(crate) use derivatives::tests::jpeg;
mod drops;
mod duplicates;
mod enrollment;
mod entries;
mod groups;
mod held_assets;
mod import;
mod info;
mod integrity;
mod key_rotation;
mod late;
mod locate;
mod lost_records;
mod metadata;
mod mls_group;
mod newer;
mod newer_epochs;
mod open;
mod organize;
mod original_names;
mod own_directory;
mod placement;
mod places;
mod provenance;
mod rebase;
mod record_copy;
mod record_files;
mod recovery_copy;
mod relocate;
mod reseal;
#[cfg(test)]
pub(crate) use self::reseal::tests::record_receipt;
mod root_escrow;
mod rotation;
mod sealed_metadata;
mod search;
mod seen_albums;
mod sharing;
mod streamed;
mod superseded;
mod sync_apply;
pub mod time_batch;
mod unanchored;
mod upload;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use capsule_core::backup::BackupError;
use capsule_core::crypto::CryptoError;
use capsule_core::crypto::account_id::AccountIdProof;
use capsule_core::crypto::authority::Authority;
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::albumstore::AlbumStoreError;
use capsule_core::crypto::keys::{
    Account, Author, DeviceDirectory, DirectoryError, HybridSigningKey, HybridVerifyingKey, Signer,
};
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::provenance::{DerivativeRole, ProvenanceChain, trashed_by};
use capsule_core::crypto::registration::RegistrationProof;
use capsule_core::crypto::verify_asset::{MetadataBinding, VerifyOutcome};
pub use capsule_core::derivative_format::DerivativeStatus;
use capsule_core::domain::CaptureTime;
use capsule_core::drop::{DropId, UploadLinkId};
use capsule_core::exif::LeftOut;
use capsule_core::federation::AlbumGroupAssertion;
use capsule_core::metadata::crdt::Counter;
use capsule_core::sharing::{ShareLinkId, ShareLinkRecord};
use capsule_core::sidecar::sidecar_v1::{CullFlag, Gps, SidecarV1, StackMembership, StackRole};
use capsule_core::sidecar::{
    CaptureSource, DocError, LabelError, MAX_CAPTION_BYTES, RegionError, SeenVersions,
};
use jiff::Timestamp;
use thiserror::Error;
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

pub use self::admission::{FeedRecords, LateAdmission};
pub use self::album::{AdoptedAlbumKeys, AlbumKeyEscrowPlan};
pub use self::attachments::{AttachedFile, LeftBehind};
pub use self::authors::{AuthorChange, AuthorRefusal, ContactStanding};
pub use self::backup::{BackupImport, PeerExport, RefusedAsset, RestoreVerdict, SetAside};
pub(crate) use self::derivatives::ahead;
#[cfg(test)]
pub(crate) use self::derivatives::tests as derivative_fixtures;
pub use self::derivatives::{MissingDerivatives, MissingEvent, StoredDerivative};
use self::drops::{InboxEntry, IssuedLink};
pub use self::duplicates::{DuplicateGroup, MergedDuplicates, NotTaken, TextField};
pub use self::enrollment::{
    ENROLLMENT_NONCE_LEN, ENROLLMENT_PAYLOAD_VERSION, EnrolleeKeys, EnrollmentPayload,
    EnrollmentPayloadError, InitiatorKeys, MAX_ENROLLMENT_PAYLOAD_CHARS, NewDevice, SealedKeys,
    enrollment_safety_code,
};
pub use self::entries::{AddedEntry, MovedEntry, PhotoEntry};
use self::held_assets::HeldAssets;
pub use self::import::ReadBackSource;
pub(crate) use self::import::{
    FileOutlook, MAX_HELD_STILL_BYTES, ReadSource, Watched, allow_decode, folded_source,
    is_held_for_outlook, outlook, outlook_of, read_failed, read_head, scan_embedded, video_type_of,
    watched_from_now,
};
pub use self::integrity::{
    CopiedOriginals, Damage, Finding, IntegrityReport, Located, Quarantined, Stray,
    overlaps_library,
};
pub(crate) use self::integrity::{HeldOriginal, Unopened};
pub use self::key_rotation::RootKeys;
pub use self::late::{ClosedEpoch, LateAsset, LateRecord, Rebuilt};
pub use self::locate::LocationQuery;
pub use self::lost_records::{DerivativesToMake, LostRecords};
pub use self::metadata::MAX_RATING;
pub(crate) use self::open::is_lost_original;
pub use self::open::{HardwareDekBinding, OpenProgress};
pub use self::organize::{
    BULK_CAP, BulkChange, BulkVerb, CULL_BATCH, CullChange, CullPlan, CullSelection,
    DEFAULT_RETENTION_DAYS, FETCH_STAGING_DIR, FeedDrain, PurgeOutcome, PurgeSizes, TrashEntry,
    Uneditable, fetch_staging_name,
};
pub use self::places::NamingProgress;
use self::record_copy::RecordCopy;
pub use self::relocate::StrandedOriginal;
pub use self::reseal::{ResealOutcome, ResealRefusal};
pub use self::root_escrow::{EscrowChange, SeenEscrow};
pub use self::rotation::{ROTATION_INTERVAL, Rotations};
pub use self::sealed_metadata::SealedMetadata;
pub use self::search::{
    MatchClass, NameHit, Places, SearchHit, SearchResults, SearchScope, Suggestions,
};
pub use self::sync_apply::{
    Adoption, OriginalOpening, QuarantineReason, RemoteAssetFacts, RemoteEntry, RemoteHead,
    RemoteOriginal, SyncApplyOutcome, VerifiedHead, hash_ciphertext_from,
};
pub use self::unanchored::{UnanchoredShape, UnanchoredSidecar, unanchored_sidecars};
pub use self::upload::{
    DerivativeBlob, OPAQUE_CONTENT_TYPE, OriginalChanged, OriginalCiphertext, UploadBundle,
    WIRE_ORIGINAL_CONTENT_TYPES, guess_content_type, wire_content_type,
};
pub use crate::account::HardwareSignerBinding;
use crate::db::DatabaseDriver;
pub use crate::db::StoredPlace;
use crate::exif::ResolvedCapture;
use crate::import::{ExtractedRegion, StageObserver};
use crate::library::derivative_root::DerivativeRoot;
use crate::library::media_name::{Record, original_name};
use crate::library::paths::month_in;
use crate::library::{Library, LibraryError};

/// Errors from lifecycle operations.
#[derive(Debug, Error)]
pub enum LifecycleError {
    /// Filesystem error.
    #[error("io: {0}")]
    Io(String),
    /// The library's disk is full, gone or broken, as this says in plain words.
    #[error("{0}")]
    Volume(String),
    /// The source of an import was written to while it was read. It was not imported.
    #[error(
        "{} changed while it was read, so it was not imported; run the import again once nothing \
         writes to it", .0.display()
    )]
    SourceChanged(PathBuf),
    /// A relocating import could not take this file. It is untouched.
    #[error("{} stays where it is: {reason}", .source_path.display())]
    LeftInPlace {
        /// The file.
        source_path: PathBuf,
        /// Why it stays.
        reason: crate::import::LeftInPlace,
    },
    /// The import of a file failed after it was renamed into the library, and it could not be
    /// renamed back. It is whole in the library, and the next open tries again.
    #[error(
        "{} was not imported and could not be put back; it is whole at {}, and the next open of the \
         library tries again: {}", .0.source.display(), .0.library.display(), .0.why
    )]
    NotPutBack(Box<StrandedOriginal>),
    /// The import of a file failed, and whether the file is at its old place or in the library could
    /// not be looked at. The next open looks again.
    #[error(
        "{} was not imported, and where it is now could not be looked at: it is there or at {}, and \
         the next open of the library looks again: {why}", .source_path.display(), .library.display()
    )]
    OriginalNotSeen {
        /// Where it was.
        source_path: PathBuf,
        /// Where it may be.
        library: PathBuf,
        /// What failed.
        why: String,
    },
    /// The import of a file failed and the file is where it was, but this was not all flushed or
    /// tidied up. The next open does the rest.
    #[error(
        "{} was not imported and is where it was; the next open of the library tidies up: {why}",
        .source_path.display()
    )]
    PutBackUnfinished {
        /// The file.
        source_path: PathBuf,
        /// What failed.
        why: String,
    },
    /// Unknown album / asset id.
    #[error("not found: {0}")]
    NotFound(String),
    /// The album did not take this device's admission of a late record.
    #[error(transparent)]
    Admission(#[from] capsule_core::crypto::authority::AdmissionRefused),
    /// The album's MLS group could not be founded, read or moved on.
    #[error(transparent)]
    Group(#[from] capsule_core::crypto::authority::OpenMlsAuthorityError),
    /// The account's feed holds records that this device could not verify yet, so closing the
    /// album's epoch could leave out honest ones. Nothing changed.
    #[error(
        "album {album_id} stays at its epoch: {creates} photo(s) on the server could not be verified yet"
    )]
    CreatesUnsettled {
        /// The album.
        album_id: Uuid,
        /// How many there are.
        creates: usize,
    },
    /// A newer version wrote photos of this library that this build cannot read, and the feed does
    /// not hold their records, so closing the album's epoch could leave them out. Nothing changed.
    #[error(
        "album {album_id} stays at its epoch: {creates} photo(s) in this library were made by a newer version of Capsule"
    )]
    CreatesUnread {
        /// The album.
        album_id: Uuid,
        /// How many there are.
        creates: usize,
    },
    /// A change to several photos at once touches more than it may without the number being
    /// confirmed. Nothing was written.
    #[error("{changes} photos would change, more than {cap}")]
    BulkOverCap {
        /// How many would change.
        changes: usize,
        /// How many may, unconfirmed.
        cap: usize,
    },
    /// The asset is held, and its original is not on this device: the server holds it, or it was
    /// lost. What needs the bytes is refused; the asset is listed, edited and trashed as any
    /// other.
    #[error("the original of asset {0} is not on this device")]
    OriginalNotHere(Uuid),
    /// An export needs every original, and these are not on this device. Nothing was written.
    #[error("nothing was exported: {} original(s) are not on this device: {}", .0.len(), id_list(.0))]
    OriginalsNotHere(Vec<Uuid>),
    /// The secret does not open this account's recovery backup. Nothing was written.
    #[error("that recovery secret does not open this account's recovery backup")]
    WrongRecoverySecret,
    /// This device keeps no copy of the account's recovery backup to prove a secret against.
    #[error("this device holds no recovery backup to check the secret against")]
    NoRecoveryCopy,
    /// A place could not be named.
    #[error(transparent)]
    Place(crate::places::PlaceError),
    /// A restore or purge named an asset that is not in the trash. Nothing was written.
    #[error("asset {0} is not in the trash")]
    NotInTrash(Uuid),
    /// An album was to keep deleted photos for a time no album may. No album was made.
    #[error("an album keeps deleted photos for 30 to 36500 days, not {0}")]
    AlbumRetention(u32),
    /// What was to be removed as a duplicate is none of the photo to keep: another file, or an
    /// entry over the same stored original. Nothing was written.
    #[error("asset {asset_id} is not a duplicate of {of}")]
    NotADuplicate {
        /// The asset that was to be removed.
        asset_id: Uuid,
        /// The asset that was to be kept.
        of: Uuid,
    },
    /// The asset is in the trash, and what was asked for takes one that is not. Nothing was
    /// written.
    #[error("asset {0} is in the trash")]
    InTrash(Uuid),
    /// A peer copy named an asset this workspace purged: its tombstone refuses every copy, so
    /// a purged asset is never resurrected. Nothing was written.
    #[error("asset {0} was purged; its tombstone refuses any copy")]
    Purged(Uuid),
    /// A newer version of Capsule wrote this asset, so this one shows it and does not change it.
    /// Nothing was written.
    #[error(
        "a newer version of Capsule wrote asset {0}: this version shows it and cannot change it"
    )]
    NewerVersion(Uuid),
    /// The files of this asset are not in the folder they belong in, so it is shown and not changed.
    /// Nothing was written.
    #[error(
        "the files of photo {asset_id} are in {} and belong in {}. Nothing was changed. \
         `capsule library check` says what to move back. Until then the photo can be seen and \
         exported, but not changed or deleted",
        .at.display(),
        .belongs.display()
    )]
    FilesElsewhere {
        /// The asset.
        asset_id: Uuid,
        /// The folder its files are in.
        at: PathBuf,
        /// The folder they belong in.
        belongs: PathBuf,
    },
    /// Files of this asset are in several folders, so it is shown and not changed. Nothing was
    /// written.
    #[error(
        "photo {asset_id} is in this library more than once, in {folders}. Nothing was changed. \
         `capsule library check` compares them and says what to do. Until then the \
         photo can be seen and exported, but not changed or deleted"
    )]
    FilesTwice {
        /// The asset.
        asset_id: Uuid,
        /// The folders, for people.
        folders: String,
    },
    /// The file with an asset's sealed metadata is not what it was when the library was opened, or
    /// cannot be read. What needs it was not done, and nothing was written.
    #[error(
        "the sealed metadata of photo {asset_id} cannot be used: {}: {why}. Nothing was changed. \
         `capsule library check` looks at the files of the photo again",
        .path.display()
    )]
    MetadataChanged {
        /// The asset.
        asset_id: Uuid,
        /// The file.
        path: PathBuf,
        /// English detail.
        why: String,
    },
    /// A restored asset's provenance chain does not verify against the account's directory and
    /// the album's authority. Nothing of it was written.
    #[error("asset {asset_id}'s provenance does not verify: {why}")]
    RestoredChain {
        /// The asset.
        asset_id: Uuid,
        /// English detail: the record and why it was refused.
        why: String,
    },
    /// A `trash-restore` at or after the signed `retention_until` of the asset's `delete`
    /// record. Nothing was written; the asset stays in the trash until it is purged.
    #[error("asset {asset_id}'s retention window closed at {retention_until}")]
    RetentionElapsed {
        /// The asset the restore was asked for.
        asset_id: Uuid,
        /// The signed retention floor the restore came too late for (RFC 3339).
        retention_until: String,
    },
    /// An asset failed its own `verify_asset` self-check (a bug — should never happen).
    #[error("verify_asset self-check failed: {0:?}")]
    SelfVerify(VerifyOutcome),
    /// A sealed metadata blob failed its own metadata↔manifest binding self-check (a bug —
    /// the sidecar the workspace just wrote does not round-trip to the committed hash).
    #[error("metadata binding self-check failed: {0:?}")]
    MetadataUnbound(MetadataBinding),
    /// A restored asset's sealed metadata blob (a backup's, or a peer delta's) is not the one
    /// its chain commits to, or does not open, decode or verify under the account's user IK.
    /// Nothing of the asset is written.
    #[error("restored metadata refused: {0}")]
    RestoredMetadata(String),
    /// Cryptographic error.
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    /// Backup error.
    #[error(transparent)]
    Backup(#[from] BackupError),
    /// CBOR (de)serialization error.
    #[error("cbor: {0}")]
    Cbor(String),
    /// Library index (SQLite) error.
    #[error("db: {0}")]
    Db(String),
    /// The on-disk library could not be opened. Typed rather than stringified so a caller
    /// can act on the one open failure with its own recovery — a catalog stamped by a newer
    /// build ([`LibraryError::CatalogTooNew`]) — instead of matching on text.
    #[error("open library: {0}")]
    Library(#[from] LibraryError),
    /// The library has no account file, and holds something that an account made: its albums'
    /// keys, its device directory or a file of an asset. A new account could open none of it, and
    /// would write over the keys. Nothing was written; the file has to be put back.
    #[error("the library was used, and its account file is missing: {}", .0.display())]
    AccountFileMissing(PathBuf),
    /// The library has no album keystore, and holds something of an album. New keys would open none
    /// of it, and what was sealed under them would be lost once the keystore came back. Nothing was
    /// written; the file has to be put back.
    #[error("the library had an album, and the file with its albums' keys is missing: {}", .0.display())]
    AlbumKeysMissing(PathBuf),
    /// The durable album-key store could not be read or written. Never
    /// swallowed: losing album keys silently is exactly the failure this store exists to fix.
    #[error(transparent)]
    AlbumStore(#[from] AlbumStoreError),
    /// The album holds AMKs but no write capability: it came without its write-tier or admin
    /// signing key, or its epoch ledger was refused. Its assets decrypt and re-export; authoring a *new* write
    /// into it needs its authority re-established first.
    #[error(
        "album {0} is read-only: this library has no write keys or no usable epoch ledger of it"
    )]
    AlbumReadOnly(Uuid),
    /// The ciphertext re-derived from a manifest's recorded `nonce_prefix` does not
    /// content-address to that manifest's `ciphertext_hash` — the library's bytes and its own
    /// signed manifest disagree. Never papered over: it is the one signal that what would go
    /// on the wire is not what the asset's provenance vouches for.
    #[error("asset {0}: re-derived ciphertext does not match the manifest's ciphertext_hash")]
    CiphertextMismatch(Uuid),
    /// The plaintext original handed to [`adopt_remote_original`](Workspace::adopt_remote_original)
    /// does not hash to the digest the entry's signed sidecar commits to: it is not the original
    /// the chokepoint vouched for. Nothing of the asset was written.
    #[error("asset {0}: the original handed over does not hash to its signed sidecar's digest")]
    OriginalMismatch(Uuid),
    /// [`upload_bundle`](Workspace::upload_bundle) was asked for an asset whose `create` binds a
    /// metadata blob the library no longer holds: an edit replaced it before the library kept
    /// the create's blob beside the chain, so neither copy answers the create's
    /// `metadata_blob_hash`. An upload carries the create, so it cannot be built; nothing was
    /// sent.
    #[error(
        "asset {0}: the metadata blob its create record binds was replaced by a later edit, so \
         the create cannot be uploaded"
    )]
    CreateMetadataSuperseded(Uuid),
    /// [`create_album_with_id`](Workspace::create_album_with_id) was called for an album that
    /// already holds key material. Minting over it would discard the AMKs every existing asset in
    /// that album was encrypted under, so it is refused; use
    /// [`ensure_album`](Workspace::ensure_album) for resolve-or-create.
    #[error("album {0} already exists")]
    AlbumExists(Uuid),
    /// [`bind_account_id`](Workspace::bind_account_id) was refused: the library already holds
    /// assets whose signed manifests name its current account id, so adopting another would
    /// contradict its own history.
    #[error("account id cannot be rebound: {0}")]
    AccountRebind(String),
    /// The server offered an older directory of this account than one this library already took, or
    /// another one of the same version.
    #[error(
        "the server's list of the account's devices is version {offered}, and this library has \
         seen version {seen}"
    )]
    DirectoryRolledBack {
        /// The newest version this library took from the server.
        seen: u64,
        /// The version refused.
        offered: u64,
    },
    /// The safety number the person compared is not the one of the key at hand.
    #[error("the safety number is another one")]
    SafetyNumberDiffers,
    /// This library's own device cannot be removed from the account here.
    #[error("a device cannot remove itself")]
    OwnDevice,
    /// The account's keys are being replaced, and that is not finished.
    #[error("the replacement of the account's keys is not finished")]
    KeysUnfinished,
    /// [`cross_sign_device`](Workspace::cross_sign_device) was refused: the device or its
    /// signing key is already in the directory, the entry arrived revoked, or the directory
    /// version cannot advance. The directory is left unchanged.
    #[error("device directory: {0}")]
    Directory(#[from] DirectoryError),
    /// [`extend_account_directory`](Workspace::extend_account_directory) was handed a directory
    /// this workspace must not build on: its signature does not verify under this account's
    /// user IK, or it names another account. Nothing is adopted.
    #[error("untrusted account directory: {0}")]
    UntrustedDirectory(String),
    /// A label (or album name) was refused by the label rule: NFC, trimmed, 1–256 bytes.
    #[error(transparent)]
    InvalidLabel(#[from] LabelError),
    /// A caption is longer than a sidecar stores. Nothing is appended.
    #[error("the caption is {0} bytes; the limit is {max}", max = MAX_CAPTION_BYTES)]
    CaptionTooLong(usize),
    /// A rating is above the star scale. Nothing is appended.
    #[error("a rating of {0} stars is above {MAX_RATING}")]
    InvalidRating(u8),
    /// A region shape broke the normalized-coordinate contract.
    #[error(transparent)]
    InvalidRegion(#[from] RegionError),
    /// A location edit named a coordinate outside latitude `[-90, 90]` / longitude
    /// `[-180, 180]`, or one that is not finite. Nothing is appended.
    #[error("invalid location: lat {lat}, lon {lon}")]
    InvalidLocation {
        /// The refused latitude.
        lat: f64,
        /// The refused longitude.
        lon: f64,
    },
    /// A batch of time corrections met a capture time that is not one, or would move one past the
    /// calendar's ends. Nothing is appended.
    #[error("the capture time of asset {asset_id} cannot be corrected that way")]
    CaptureTimeOutOfRange {
        /// The asset.
        asset_id: Uuid,
    },
    /// An asset of a planned batch of time corrections is no longer dated as planned, or is in it
    /// twice. Nothing is appended.
    #[error("the capture time of asset {0} changed since the batch was planned")]
    StaleTimeBatch(Uuid),
    /// A stack or album label document could not be decoded, sealed or opened.
    #[error(transparent)]
    Document(#[from] DocError),
    /// A signed document does not verify under the device it names, in the directory of the
    /// account it was expected from. Nothing is merged.
    #[error("document {0} does not verify under a device of the account it is expected from")]
    UnverifiedDocument(Uuid),
    /// [`trust_author`](Workspace::trust_author) refused another account's identity key or
    /// device directory. What this device held of that account is unchanged.
    #[error("account {user_id} is not trusted: {reason}")]
    UntrustedAuthor {
        /// The account.
        user_id: Uuid,
        /// Why it was refused.
        reason: AuthorRefusal,
    },
    /// The recovery backup the server has in force is not signed by a key this device knows as
    /// the account's. Its recovery key is not taken into the directory.
    #[error("the recovery backup on the server is not this account's: {0}")]
    UntrustedEscrow(String),
    /// Something is expected from an account whose devices this device has never seen
    /// ([`trust_author`](Workspace::trust_author)).
    #[error("this device does not know the devices of account {0}")]
    UnknownAuthor(Uuid),
    /// A rename of an aggregated album that another account created.
    #[error("group {0} was created by another account, which names it")]
    NotGroupCreator(Uuid),
    /// Joining the asset to the stack would split the stack across container albums: every
    /// member of a stack belongs to the same album.
    #[error("stack {stack_id} lives in album {stack_album}; asset is in album {asset_album}")]
    StackAlbumMismatch {
        /// The stack being joined.
        stack_id: Uuid,
        /// The album the stack's members (or its label document) live in.
        stack_album: Uuid,
        /// The album of the asset that tried to join.
        asset_album: Uuid,
    },
    /// The file cannot be attached to the photo: they are in different albums, or one of them is part
    /// of another attachment already.
    #[error("{asset_id} cannot be attached to {photo}")]
    NotAttachable {
        /// The file.
        asset_id: Uuid,
        /// What it was to be attached to.
        photo: Uuid,
    },
    /// [`reseal_create`](Workspace::reseal_create) was refused: the asset is not a create this
    /// device can safely re-seal at the album's current epoch. Nothing was written.
    #[error("asset {asset_id} cannot be re-sealed: {reason}")]
    ResealRefused {
        /// The asset the re-seal was asked for.
        asset_id: Uuid,
        /// Why it was refused.
        reason: ResealRefusal,
    },
}

impl LifecycleError {
    /// This error, of work on the library at `root`, or what is wrong with the disk of the library if
    /// that is why.
    #[must_use]
    pub fn or_of_the_volume(self, root: &Path) -> Self {
        match crate::library::volume_failure(root, &self.to_string()) {
            Some(told) => {
                tracing::error!(root = %root.display(), error = %self, "lifecycle: the library's disk is at fault");
                Self::Volume(told)
            }
            None => self,
        }
    }
}

type Result<T> = std::result::Result<T, LifecycleError>;

/// One album's key material across one or more epochs.
///
/// Capsule separates **secrecy** from **authorization**: the per-epoch `amks` are the content
/// keys (read access), while `write_tier` / `admin` are signing *capabilities*. A backup artifact
/// escrows only the former, so an album restored into a library that never held it arrives with
/// its content keys and no capabilities — see [`AlbumStore`](capsule_core::crypto::keys::AlbumStore).
/// That state is modelled honestly here rather than papered over by minting fresh signing keys
/// that attest nothing and no peer trusts.
#[derive(Clone)]
pub struct AlbumKeys {
    /// Album id.
    pub album_id: Uuid,
    /// Display name.
    pub name: String,
    /// AMKs by epoch.
    pub amks: BTreeMap<u32, [u8; 32]>,
    /// Per-album write-tier signing key; `None` for a read-only recovered album.
    pub write_tier: Option<HybridSigningKey>,
    /// Per-album admin signing key (the epoch-ledger root); `None` for a read-only recovered
    /// album.
    pub admin: Option<HybridSigningKey>,
    /// The current (highest) epoch — the one new imports are written under.
    pub current_epoch: u32,
    /// The album's MLS group as this device last left it, or `None` where the album runs on the
    /// admin-signed ledger alone. Opened only to move it on.
    pub(super) group: Option<Zeroizing<Vec<u8>>>,
    /// When this device opened the current epoch, in unix seconds, or began to count.
    pub(super) epoch_opened_at: Option<i64>,
}

/// The AMKs are zeroed here; the signing keys zero themselves.
impl Drop for AlbumKeys {
    fn drop(&mut self) {
        for amk in self.amks.values_mut() {
            amk.zeroize();
        }
    }
}

impl zeroize::ZeroizeOnDrop for AlbumKeys {}

impl AlbumKeys {
    /// The write-tier signing key every asset manifest in this album is signed under, or
    /// [`LifecycleError::AlbumReadOnly`] if this album carries no write capability.
    pub fn write_tier_signer(&self) -> Result<&HybridSigningKey> {
        self.write_tier
            .as_ref()
            .ok_or(LifecycleError::AlbumReadOnly(self.album_id))
    }

    /// The admin signing key that roots the epoch ledger, or [`LifecycleError::AlbumReadOnly`].
    pub fn admin_signer(&self) -> Result<&HybridSigningKey> {
        self.admin
            .as_ref()
            .ok_or(LifecycleError::AlbumReadOnly(self.album_id))
    }
}

/// In-memory state for one managed asset.
#[derive(Clone)]
pub struct AssetState {
    /// Asset id (== file_id).
    pub asset_id: Uuid,
    /// Owning album.
    pub album_id: Uuid,
    /// Original file extension (lowercase).
    pub ext: String,
    /// UTC seconds used for date bucketing on disk.
    pub capture_utc: i64,
    /// The provenance chain.
    pub chain: ProvenanceChain,
    /// The signed sidecar.
    pub sidecar: SidecarV1,
    /// The **exact** sealed metadata-blob wire bytes the current metadata-bearing manifest
    /// commits to via `metadata_blob_hash`. Because [`seal_metadata_blob`] draws a fresh nonce
    /// per call (folded into the blob key), the blob cannot be regenerated deterministically
    /// from the plaintext sidecar (unlike the asset ciphertext, which is re-derived from the
    /// recorded `nonce_prefix`), so the bytes are kept in the asset's file, and read from there
    /// where they are needed ([`Workspace::sealed_metadata`]). Re-sealed on every
    /// metadata-bearing write ([`Action::binds_metadata_blob`](capsule_core::crypto::provenance::Action::binds_metadata_blob)); untouched by `delete` /
    /// `trash-restore`, which mint no new blob.
    ///
    /// [`seal_metadata_blob`]: capsule_core::crypto::encryption::seal_metadata_blob
    pub metadata_blob: SealedMetadata,
    /// Placement within a multi-file stack (RAW+JPEG, Live Photo, …) when this asset was
    /// imported as a stack member; `None` for a standalone asset. Drives the queryable index
    /// row's `stack_id` / `is_stack_hidden` so a hidden secondary member stays out of the
    /// timeline exactly as the legacy importer arranged.
    pub stack: Option<StackPlacement>,
}

/// The **index projection** of an asset's stack membership: the two `assets` columns
/// (`stack_id`, `is_stack_hidden`) that keep a non-primary member out of the timeline.
///
/// This is a *derived* value, not a source of truth: the durable record is the
/// sidecar's signed `stack_membership` register, which both the importer and
/// [`Workspace::set_stack_membership`] write. It survives here for the one case the register
/// cannot serve — an asset imported **before** the importer wrote that register, whose
/// placement was written only to the index and therefore exists nowhere else (see [`Workspace::open`] step (6) and
/// [`library::rebuild_index`](crate::library::rebuild_index)).
#[derive(Debug, Clone)]
pub struct StackPlacement {
    /// The shared stack id (the `asset_stacks` row id the members belong to).
    pub stack_id: String,
    /// Whether this member is hidden from the timeline (true for every non-primary member).
    pub hidden: bool,
}

impl StackPlacement {
    /// The index projection of a signed [`StackMembership`] — the one mapping the write path and
    /// [`library::rebuild`](crate::library::rebuild) must agree on: a member is suppressed from
    /// the timeline exactly when it is not the stack's primary.
    pub(crate) fn from_membership(m: &StackMembership) -> Self {
        Self {
            stack_id: m.stack_id.to_string(),
            hidden: m.role != StackRole::Primary,
        }
    }
}

/// Out-of-band metadata a third-party [source adapter](crate::import::SourceAdapter) folded for
/// one media file, in the shape the signed sidecar stores it.
///
/// The [precedence rule] is resolved in two places, and this type is what keeps the two halves
/// apart:
///
/// - [`capture_time`](Self::capture_time) and [`gps`](Self::gps) are **fallbacks**. The file's
///   own embedded EXIF wins wherever it yields a value; these are consulted only where it does
///   not. The adapter already folded EXIF-over-exporter at extraction, so what an edited file
///   without EXIF gets here is the capture time of the photo it is an edit of, floating where
///   that is, before the exporter's record.
/// - [`caption`](Self::caption), [`rating`](Self::rating) and [`tags`](Self::tags) are
///   **exporter-authoritative** — the user typed them there last — so they are written
///   unconditionally, stamped `(now, device_id)` like any other register write. A caption or
///   rating [embedded in the file](capsule_core::exif::EmbeddedText) is taken only where the
///   exporter has none, and embedded keywords are added to the tags.
///
/// Every field left empty writes nothing, so an import carrying no exporter record produces a
/// sidecar byte-identical to a plain filesystem import's. The provider-specific mapping that
/// fills this in lives in [`import::sidecar_enrichment`](crate::import::sidecar_enrichment).
///
/// [precedence rule]: https://docs/design/import/pipeline/#third-party-importers
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SidecarEnrichment {
    /// The adapter's folded capture time — used only when the file's own EXIF resolves none.
    pub capture_time: Option<ResolvedCapture>,
    /// What that time was taken from when its record says that it only stands in for one, or when it
    /// is the container's of the video this file is stacked with.
    pub capture_time_stand_in: Option<CaptureSource>,
    /// The adapter's folded GPS fix — used only when the file's own EXIF carries none.
    pub gps: Option<Gps>,
    /// The time the user corrected the capture time to. It is written as the user's correction,
    /// unless the time imported is the same.
    pub capture_time_user: Option<CaptureTime>,
    /// Where the user has the photo, by the record of each identical file. The first that the
    /// file's own fix does not say is written as the user's correction. Where the file has no fix,
    /// only the first counts.
    pub gps_users: Vec<Gps>,
    /// The exporter's user-typed description. What is over the schema's caption limit is left out.
    pub caption: Option<String>,
    /// The exporter's favorite/star flag, already mapped onto the sidecar's star scale.
    pub rating: Option<u8>,
    /// Exporter-authoritative user tags (Takeout's album membership); each becomes one
    /// `tags_user` OR-set add with its own `add_id`, after the label rule
    /// ([`normalize_label`](capsule_core::sidecar::normalize_label)); a tag the rule refuses is
    /// dropped and the import proceeds.
    pub tags: Vec<String>,
    /// The exporter's labelled regions. A label the label rule refuses is dropped.
    pub regions: Vec<ExtractedRegion>,
    /// The name the original had, where the source path does not carry it: a buffer staged under
    /// a name of the library's own, or a file an exporter renamed. `None` records the source
    /// path's own name.
    pub original_filename: Option<String>,
}

/// Options for a signed import driven by the import executor. Defaults (`Copy` mode, no stack,
/// no exporter metadata) reproduce the standalone [`Workspace::import_asset`] behaviour.
#[derive(Debug, Clone, Default)]
pub struct SignedImportOptions {
    /// Delete the source file after a durable commit (Move mode).
    pub move_source: bool,
    /// Defer Move-mode source deletion to the caller's verify-before-destroy gate
    /// ([`release_move_source`](crate::library::release_move_source)) instead of
    /// releasing on the local durable commit. Set by every import of a user's file — the
    /// executor and streaming import — because the source is the only other copy until
    /// the *server* durably holds it (invariant 7); the caller releases it through
    /// [`Workspace::release_move_source`]. Left `false` only where the source is scratch the
    /// library made itself ([`Workspace::import_bytes`]).
    pub defer_source_release: bool,
    /// Signed stack membership for a multi-file candidate member. Written into the
    /// sidecar's `stack_membership` LWW register — the same durable write
    /// [`Workspace::set_stack_membership`] performs — and projected from there onto the index
    /// row. `None` imports a standalone asset and leaves the register wire-absent.
    pub stack: Option<StackMembership>,
    /// The photo the file is a sidecar of, in the album of the import. `None` leaves the register
    /// wire-absent.
    pub attached_to: Option<Uuid>,
    /// Folded third-party exporter metadata for this file, attached by the
    /// [executor](crate::import::execute_with_source_metadata) when the import came
    /// from a [source adapter](crate::import::SourceAdapter). `None` — a plain filesystem
    /// import — leaves every enriched field exactly as it was before this change.
    pub enrichment: Option<SidecarEnrichment>,
    /// Whether the source is a copy made for this import, as from a camera or from bytes in memory.
    /// Its dates are those of the copy, so none are recorded.
    pub staged_copy: bool,
    /// The culling flag the asset starts with, in the signed sidecar of its create.
    /// [`CullFlag::Neutral`] leaves the register wire-absent.
    pub cull: CullFlag,
    /// Whether the asset is hidden from its create on, so that there is no moment in which it is
    /// shown. `false` leaves the register wire-absent.
    pub hidden: bool,
    /// The name to make the album of the import under, where the library has no album of that id
    /// yet. It is made once the file has been read whole, so a file that cannot be read makes none.
    /// `None` refuses an album the library does not have.
    pub new_album: Option<String>,
    /// Whether the preview is made with the thumbnail or left for later.
    pub previews: Previews,
}

/// When the preview of an imported still is made. Its thumbnail is always made at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Previews {
    /// At import, so that no original is read again for it.
    #[default]
    Now,
    /// By [`Workspace::make_missing_derivatives`], or before the asset's first upload at the latest,
    /// for a user who is short of time or room. A still that is its own preview is marked so at import
    /// all the same.
    Later,
}

/// What one signed import produced: the asset's id plus whether derivatives could be generated
/// for it.
///
/// Returned by [`Workspace::import_asset_with`] so the executor can report the derivative gap
/// without re-deriving it from the file extension.
/// [`import_asset`](Workspace::import_asset) keeps returning the bare [`Uuid`] for the many
/// callers that only need the id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedImport {
    /// The imported asset's id.
    pub asset_id: Uuid,
    /// Whether thumbnail/preview derivatives were generated, and if not, why.
    pub derivatives: DerivativeStatus,
    /// How many `(tier, format)` pairs the tier table commits to and this build cannot encode
    /// — the per-format half of the no-codec gap, which is orthogonal to
    /// [`derivatives`](Self::derivatives): a `Decoded` asset can still carry deferred formats.
    /// Zero when the still did not decode at all, because nothing was attempted.
    pub deferred_formats: u32,
    /// Whether there is no preview yet: it was left for later, as [`SignedImportOptions::previews`]
    /// asked, or it could not be written.
    pub preview_to_make: bool,
    /// Why its thumbnail or preview is not on disk although it was made.
    pub pictures_not_written: Option<String>,
    /// Why the picture was not read, for [`DerivativeStatus::DecodeFailed`].
    pub not_decoded: Option<String>,
    /// What the file's embedded caption, keywords and rating have and the sidecar does not. The
    /// original keeps it.
    pub left_out: Vec<LeftOut>,
    /// Whether everything is known to be on disk. `false` only for a relocated original whose last
    /// flush failed: the record of the run must then stay open for the next open to settle.
    pub(crate) flushed: bool,
    /// What its capture time was taken from.
    pub capture_source: CaptureSource,
}

/// A streamed import: everything the [streaming window](crate::import::execute_streaming) needs
/// about one just-imported asset to drive its upload → verify → release step, without exposing
/// workspace internals. Produced by [`Workspace::import_asset_streaming`], which commits on the
/// signed path with source release **deferred** to the server-side verify-before-destroy gate,
/// since in streaming mode the local bytes are the only copy until the *server* durably
/// holds them.
#[derive(Debug, Clone)]
pub struct StreamedImport {
    /// The imported asset's id.
    pub asset_id: Uuid,
    /// The external Move-mode source path, if any — deleted only on a `durable` verdict.
    pub move_source: Option<PathBuf>,
    /// What the file's embedded text has and the sidecar does not.
    pub left_out: Vec<LeftOut>,
    /// What its capture time was taken from.
    pub capture_source: CaptureSource,
}

/// An offline Capsule workspace over a client library directory.
pub struct Workspace {
    root: PathBuf,
    account: Account,
    /// Signs the device directory and every asset manifest with the device DSK. A software key
    /// by default; a [hardware-backed signer](capsule_core::crypto::keys::HardwareBackedSigner) when
    /// the device key lives in a secure element. The account's own software DSK is retained
    /// (sealed) but unused for signing when a hardware signer is supplied.
    device_signer: Arc<dyn Signer>,
    directory: DeviceDirectory,
    /// The `client_version` / `generated_by_client` this workspace stamps on every manifest and
    /// derivative it authors. Defaults to the bare-core
    /// [`capsule-core/{semver}+{commit}`](capsule_core::client_build::core_client_version) identity; an
    /// app injects its own product id via [`with_client_id`](Self::with_client_id) (CLI) or the
    /// FFI constructor (native apps) so each client reports itself rather than `capsule-core`.
    client_version: String,
    counter: Counter,
    albums: HashMap<Uuid, AlbumKeys>,
    /// Per-album write authority behind the [`AlbumAuthority`](capsule_core::crypto::authority::AlbumAuthority)
    /// seam (`&Authority` coerces to `&dyn AlbumAuthority` at every `verify_asset` call site). The
    /// [`ReferenceAuthority`](capsule_core::crypto::authority::ReferenceAuthority), the album's
    /// signed ledger, is what this library founds. The enum lets an album that is judged by its MLS
    /// group drop in without the lifecycle naming a concrete backend. **Persisted** alongside the
    /// album keys in [`AlbumStore`](capsule_core::crypto::keys::AlbumStore) and restored on open — without
    /// it a reopened library could hold an AMK and still not verify a single manifest.
    authorities: HashMap<Uuid, Authority>,
    /// What this build could not use of an album's persisted authority and signing seeds, by
    /// album, kept so that the next write of the keystore carries it.
    refused_capabilities: HashMap<Uuid, album::RefusedCapabilities>,
    assets: HeldAssets,
    /// The copy of the records in `media/` that the next open reads.
    records: Mutex<RecordCopy>,
    /// The reconciled [aggregated-album](capsule_core::federation) group assertion for each album the
    /// workspace can see, keyed by album id. An own album's entry is self-authored via
    /// [`create_album_group`](Self::create_album_group) / [`join_album_group`](Self::join_album_group);
    /// a peer constituent's entry is folded in from the feed via
    /// [`merge_album_group_assertion`](Self::merge_album_group_assertion). Removing an entry is a
    /// group *leave* — it drops the constituent from every viewer's aggregate on their next sync.
    ///
    /// **Deliberately session-scoped**: every entry is a self-verifying signed
    /// assertion that the federation feed re-delivers, so it is a cache of reconcilable state,
    /// not key material. Losing it on close costs one reconcile, not access.
    group_assertions: HashMap<Uuid, AlbumGroupAssertion>,
    /// Every version of each album's group assertion this device signed or verified, kept past a
    /// [`leave_album_group`](Self::leave_album_group), so an old one handed over again is refused.
    group_versions: HashMap<Uuid, SeenVersions>,
    /// The open, locked library — its `library.sqlite` is the queryable index the crypto
    /// lifecycle writes through to. Held for the workspace's lifetime so the lock is retained.
    library: Library,
    /// Argon2id cost the account was created under; reused for the optional passphrase wrap
    /// on share links so a share's cost matches the device tier.
    argon2_params: Argon2Params,
    /// Issued share links keyed by their revocation handle — the authoritative link records
    /// the serving endpoint consults for scope, expiry, and revocation state.
    ///
    /// **Deliberately session-scoped**: the durable registry these mirror lives on the
    /// serving side, and a link's *secret* travels in the URL rather than here, so persisting the
    /// local copy is a link-management concern (revoke-after-restart) rather than a data-plane
    /// key-loss one. Tracked with the share-link slices, not with album keys.
    share_links: HashMap<ShareLinkId, ShareLinkRecord>,
    /// Issued upload (guest-drop) links keyed by their revocation handle. Each holds the
    /// escrow-wrapped Drop Key private half so any of this owner's adopting devices can
    /// later decapsulate a drop sealed to it (SSoT: [Web Upload]).
    ///
    /// **Session-scoped, and the one deferral here that is real key material**: closing
    /// a workspace with an outstanding upload link drops the escrowed Drop Key private half, so a
    /// drop sealed to that link can no longer be adopted. It is deferred rather than folded into
    /// [`AlbumStore`](capsule_core::crypto::keys::AlbumStore) because the link registry is
    /// server-authoritative and its durable shape belongs with the guest-drop slices — an album
    /// keystore is the wrong home for a per-link escrow table. Until then a guest-drop flow must
    /// complete within one workspace session.
    ///
    /// [Web Upload]: https://docs/design/web-upload/
    upload_links: HashMap<UploadLinkId, IssuedLink>,
    /// Pending guest drops in this user's inbox, keyed by drop id. Models the server's
    /// staging store (the server's drop module) so the offline core can drive the
    /// full seal → stage → adopt path; a real client fills it from server responses.
    ///
    /// **Deliberately session-scoped**: the server's staging store is the authority and
    /// a client refills this from it, so there is nothing here to lose.
    inbox: HashMap<DropId, InboxEntry>,
    /// The `{uuid}.sidecar.cbor` files under `media/` that no provenance chain anchors, found at
    /// [`open`](Self::open): the debris of an interrupted write, a torn or foreign file, or a
    /// retired unsigned record. Empty for a library with no debris.
    unanchored: Vec<UnanchoredSidecar>,
    /// The purged assets, each with the whole provenance chain a purge keeps on disk, headed
    /// by the `delete` that ended it. This is the peering tombstone the workspace owns, and the
    /// chain a held delete (and an early purge's re-issue) is delivered from once the server
    /// indexes the create. It is filled by [`purge_at`](Self::purge_at) and, on
    /// [`open`](Self::open), from every kept chain whose head is a `delete` with no sidecar
    /// beside it, so a reopen or rebuild reproduces it from the provenance file alone.
    purged: BTreeMap<Uuid, ProvenanceChain>,
    /// The assets a newer version wrote ([`newer_assets`](Self::newer_assets)).
    newer: BTreeSet<Uuid>,
    /// Those of [`newer`](Self::newer) whose files in this library a newer version wrote.
    newer_files: BTreeSet<Uuid>,
    /// Those of [`newer_files`](Self::newer_files) whose chain this build could not take in, each
    /// with the album it states. Their creates are missing where this library's are counted.
    newer_unread: BTreeMap<Uuid, Option<Uuid>>,
    /// The originals a cut import left in the library that could not be put back.
    stranded: Vec<StrandedOriginal>,
    /// Where the pictures of the derivatives are.
    derivatives: DerivativeRoot,
    /// The assets whose files are not in their folder, or not only there. None of them is written.
    displaced: BTreeMap<Uuid, placement::Displaced>,
    /// Who is told what each import is doing ([`observe_import`](Self::observe_import)).
    stages: Option<Arc<dyn StageObserver>>,
    /// The last asset whose import failed once its signed files were on disk, so that the next open
    /// has it all the same.
    kept_though_failed: Option<Uuid>,
    /// Whether the index lacks rows it refused or lost since the open
    /// ([`settle_index`](Self::settle_index)).
    rows_missing: AtomicBool,
    /// The assets whose rows the index refused after an edit, until it takes them.
    rows_refused: Mutex<BTreeSet<Uuid>>,
    /// The assets known from outside the library to have left it ([`note_sent`](Self::note_sent)),
    /// with the tiers the feed lists of each, where that is known.
    ///
    /// **Session-scoped**: whoever opens the workspace reads them again from the feed and the
    /// hand-off ledger. The library's own receipts and upload guards say the same of most.
    sent: Mutex<HashMap<Uuid, Option<HashSet<DerivativeRole>>>>,
}

fn now_rfc3339() -> String {
    Timestamp::now().to_string()
}

/// The shard subdirectory holding the metadata blob each superseded `create` binds
/// ([`Workspace::create_metadata_blob_path`]).
const CREATE_METADATA_DIR: &str = "create-metadata";

fn media_dir(root: &Path, capture_utc: i64) -> PathBuf {
    month_in(&root.join("media"), capture_utc)
}

/// `media/{YYYY}/{YYYY-MM}/{uuid}.{ext}` — an asset's original, nameable before its
/// [`AssetState`] exists (an import stages the original there while it encrypts it).
fn media_file_path(root: &Path, capture_utc: i64, asset_id: Uuid, ext: &str) -> PathBuf {
    media_dir(root, capture_utc).join(original_name(&asset_id, ext))
}

/// Whether an asset is currently in trash — derived from its provenance chain's lifecycle actions
/// (a `delete` moves it to trash; a later `trash-restore` brings it back). The chain is the single
/// source of truth, so a swept (reject-swept) asset is exactly one whose head lifecycle state is
/// deleted.
fn asset_is_deleted(asset: &AssetState) -> bool {
    trashed_by(asset.chain.records()).is_some()
}

/// `ids`, comma separated.
fn id_list(ids: &[Uuid]) -> String {
    ids.iter()
        .map(Uuid::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Why `asset_id`'s original could not be read: it is not here, or the read failed.
fn original_error(asset_id: Uuid, error: &std::io::Error) -> LifecycleError {
    if error.kind() == std::io::ErrorKind::NotFound {
        LifecycleError::OriginalNotHere(asset_id)
    } else {
        LifecycleError::Io(format!("original of asset {asset_id}: {error}"))
    }
}

impl Workspace {
    /// The account's user id.
    pub fn user_id(&self) -> Uuid {
        self.account.user_id
    }

    /// This account's user identity **public** key — what its device directory verifies under.
    pub fn user_ik_public(&self) -> HybridVerifyingKey {
        self.account.user_ik.verifying_key()
    }

    /// The proof that registers `address` at the server that publishes itself as `server_id` and
    /// anchors the account to this library's identity key.
    ///
    /// The key is on disk by now, since a library writes its account file before it opens. So a
    /// registration whose answer is lost leaves an account this library can still finish setting
    /// up.
    pub fn registration_proof(&self, server_id: &str, address: &str) -> RegistrationProof {
        tracing::info!(server_id, "signing a registration with the identity key");
        RegistrationProof::sign(&self.account.user_ik, server_id, address)
    }

    /// The proof that asks the server that publishes itself as `server_id` to give account
    /// `from` this library's own id.
    pub fn account_id_proof(&self, server_id: &str, from: Uuid) -> AccountIdProof {
        let to = self.account.user_id;
        tracing::info!(server_id, %from, %to, "signing a change of account id with the identity key");
        AccountIdProof::sign(&self.account.user_ik, server_id, from, to)
    }

    /// This device's stable id — the `created_by_device` every manifest this workspace
    /// authors carries, and the [`DeviceEntry`](capsule_core::crypto::keys::DeviceEntry)
    /// key under which its signing key is published in the device directory.
    pub fn device_id(&self) -> Uuid {
        self.account.device.device_id
    }

    /// This device's hybrid **device signer** — the key published for
    /// [`device_id`](Self::device_id) in the device directory: the account's software device key,
    /// or the hardware-backed signer the workspace was created with. A peering handshake signs its
    /// channel binding with it to prove this device's identity to a peer. The private key never
    /// leaves the signer; this lends the signing capability, not the key.
    pub fn device_signer(&self) -> &dyn Signer {
        self.device_signer.as_ref()
    }

    /// Who this workspace signs an everyday write as: this device, of this account.
    pub(super) fn author(&self) -> Author {
        Author {
            user_id: self.account.user_id,
            device_id: self.account.device.device_id,
        }
    }

    /// Whether `author` is this device under another account id: what it signed before
    /// [`bind_account_id`](Self::bind_account_id) gave the library the server's.
    pub(super) fn is_former_self(&self, author: Option<&Author>) -> bool {
        author.is_some_and(|author| {
            author.device_id == self.account.device.device_id
                && author.user_id != self.account.user_id
        })
    }

    /// This device's directory entry under `author`'s account id, to verify what
    /// [`is_former_self`](Self::is_former_self) says it signed.
    pub(super) fn former_directory(&self, author: Option<&Author>) -> DeviceDirectory {
        let mut directory = self.directory.clone();
        let own = self.account.device.device_id;
        directory
            .core
            .devices
            .retain(|entry| entry.device_id == own);
        if let Some(author) = author {
            directory.core.user_id = author.user_id;
        }
        directory
    }

    /// This workspace's **signed device directory** — the user-IK-signed list of enrolled
    /// device signing keys `verify_asset` resolves a manifest's `created_by_device` against.
    ///
    /// Exposed so a client can publish it (the device-directory surface, driven from
    /// the SDK by `capsule_sdk::directory`). The directory is a signed, self-verifying
    /// document: it carries no private key material, and a reader checks it under
    /// [`user_ik_public`](Self::user_ik_public) before trusting a single entry.
    pub fn device_directory(&self) -> &DeviceDirectory {
        &self.directory
    }

    /// The account's default album id, derived once from its first master key and kept with its
    /// identity.
    pub fn default_album_id(&self) -> Uuid {
        self.account.default_album
    }

    /// The library root directory this workspace writes through. The streaming executor probes
    /// its volume's free space ([`available_bytes`](crate::library::available_bytes)) for the
    /// minimum-headroom check.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// What the person called the library.
    #[must_use]
    pub fn library_name(&self) -> &str {
        &self.library.config().library_name
    }

    fn provenance_path(&self, asset: &AssetState) -> PathBuf {
        Record::Chain.path_in(&self.dir_of(asset), &asset.asset_id)
    }

    /// The copy of the records, to say which of them were written or removed.
    fn record_copy(&self) -> std::sync::MutexGuard<'_, RecordCopy> {
        (self.records.lock()).unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The folder of the pictures of the thumbnails and previews of the assets that belong in
    /// `month`, a folder of `media/`.
    fn pictures_dir(&self, month: &Path) -> PathBuf {
        self.derivatives.month(open::month_dir_timestamp(month))
    }

    fn sidecar_path(&self, asset: &AssetState) -> PathBuf {
        Record::Sidecar.path_in(&self.dir_of(asset), &asset.asset_id)
    }
    fn media_path(&self, asset: &AssetState) -> PathBuf {
        self.dir_of(asset)
            .join(original_name(&asset.asset_id, &asset.ext))
    }
    /// `media/{YYYY}/{YYYY-MM}/{uuid}.metadata.bin` — the **exact** sealed metadata-blob wire
    /// bytes the asset's metadata-bearing manifest commits to via `metadata_blob_hash`
    /// ([`AssetState::metadata_blob`]).
    ///
    /// Persisted to disk. The blob is AMK ciphertext, so it is safe at rest beside the
    /// plaintext original, and it cannot be regenerated: [`seal_metadata_blob`] draws a fresh
    /// nonce per call which is folded into the blob key, so re-sealing the same sidecar produces
    /// different bytes and a different content address. Without these bytes on disk a reopened
    /// library can neither `export_backup` nor upload the asset.
    ///
    /// [`seal_metadata_blob`]: capsule_core::crypto::encryption::seal_metadata_blob
    fn metadata_blob_path(&self, asset: &AssetState) -> PathBuf {
        Record::SealedMetadata.path_in(&self.dir_of(asset), &asset.asset_id)
    }
    /// `media/{YYYY}/{YYYY-MM}/create-metadata/{uuid}.create-metadata.bin` — the
    /// **exact** sealed metadata blob
    /// the asset's `create` record binds, kept once a later edit has replaced
    /// [`AssetState::metadata_blob`] (written by `append_lifecycle`, read by
    /// [`upload_bundle`](Self::upload_bundle)).
    ///
    /// An upload carries the create, and the server takes the create only with the bytes its
    /// `metadata_blob_hash` names, which cannot be re-sealed. So the first edit copies them here
    /// before it replaces them, and they stay for the asset's life, whichever servers have since
    /// taken the create: only a purge removes them. (A re-seal never meets one: it replaces only
    /// a chain that is its create alone, and the file appears with the first record after it.)
    ///
    /// In a subdirectory of the shard. A library without the file reads the same.
    fn create_metadata_blob_path_of(&self, asset: &AssetState) -> PathBuf {
        let dir = self.dir_of(asset).join(CREATE_METADATA_DIR);
        Record::CreateMetadata.path_in(&dir, &asset.asset_id)
    }

    /// The on-disk path of the metadata blob kept for a managed asset's `create` record, or
    /// `None` for an unknown id. The file exists only once an edit superseded that blob. Exposed
    /// so a client test can stand in for a library written before the blob was kept.
    pub fn create_metadata_blob_path(&self, asset_id: &Uuid) -> Option<PathBuf> {
        self.assets
            .get(asset_id)
            .map(|asset| self.create_metadata_blob_path_of(asset))
    }

    /// The plaintext bytes of a managed asset (reads from disk).
    pub fn read_plaintext(&self, asset_id: &Uuid) -> Result<Vec<u8>> {
        let asset = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        let bytes = fs::read(self.media_path(asset)).map_err(|e| original_error(*asset_id, &e))?;
        self.touch_original(asset_id);
        Ok(bytes)
    }

    /// Record that `asset_id`'s original was looked at, so the sweep takes it last. Recency is a
    /// hint: failing to record it costs a log line.
    pub fn touch_original(&self, asset_id: &Uuid) {
        if let Err(error) = self.library.db.record_access(
            &asset_id.to_string(),
            "original",
            Timestamp::now().as_second(),
        ) {
            tracing::warn!(%asset_id, %error, "the original's last view was not recorded");
        }
    }

    /// Whether a managed asset's original is on this device. `false` for an unknown id.
    ///
    /// Asked of the file, never of the index, which may lag it.
    pub fn has_original(&self, asset_id: &Uuid) -> bool {
        self.assets
            .get(asset_id)
            .is_some_and(|asset| self.media_path(asset).is_file())
    }

    /// The managed assets whose original is not on this device, in id order.
    pub fn assets_without_original(&self) -> Vec<Uuid> {
        let mut missing: Vec<Uuid> = self
            .assets
            .keys()
            .filter(|asset_id| !self.has_original(asset_id))
            .copied()
            .collect();
        missing.sort_unstable();
        missing
    }

    /// The hash and the size of every asset's original, whether or not this device has it.
    pub(crate) fn originals(&self) -> impl Iterator<Item = (Hash32, u64)> {
        self.assets.values().map(|asset| {
            let head = asset.chain.records().last();
            let size = head.map_or(0, |head| head.manifest.core.plaintext_size);
            (asset.sidecar.hash, size)
        })
    }

    /// All managed asset ids, sorted. An id is a UUIDv7 minted at import, so this is the order
    /// the assets were imported in, which is the order the import plan chose (pipeline O2), and
    /// a push over it uploads them in that order.
    pub fn asset_ids(&self) -> Vec<Uuid> {
        let mut ids: Vec<Uuid> = self.assets.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// The on-disk path of a managed asset's plaintext original, or `None` for an unknown id.
    ///
    /// The path is derived from the asset's **shard** (`AssetState::capture_utc`), which is
    /// fixed at import — so it keeps resolving after a capture-time correction
    /// ([`set_capture_timestamp`](Self::set_capture_timestamp)) even though the sidecar's
    /// timestamp no longer names the month directory. Exposed for the repair pass, which has
    /// to re-read each original's EXIF without loading every file through
    /// [`read_plaintext`](Self::read_plaintext).
    pub fn original_path(&self, asset_id: &Uuid) -> Option<PathBuf> {
        self.assets
            .get(asset_id)
            .map(|asset| self.media_path(asset))
    }

    /// Whether a managed asset is currently in trash — a replay of its provenance chain's
    /// lifecycle actions (a `delete` moves it to trash, a later `trash-restore` brings it
    /// back), which is the single source of truth the workspace itself applies. `false` for an
    /// unknown id. Exposed so a client can report or skip trashed assets without re-deriving
    /// the rule from the chain.
    pub fn is_trashed(&self, asset_id: &Uuid) -> bool {
        self.assets.get(asset_id).is_some_and(asset_is_deleted)
    }

    /// How many assets were gone through one by one so far, for a test that something does not go
    /// through the library again and again.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn asset_visits(&self) -> usize {
        self.assets.visits()
    }

    /// A managed asset's current state.
    pub fn asset(&self, asset_id: &Uuid) -> Option<&AssetState> {
        self.assets.get(asset_id)
    }

    /// A second connection to the library's index, for work that reads it on another thread while
    /// this workspace is in use, such as planning an import. What this workspace commits later is
    /// visible to it. Not for writes: only the workspace writes the index. Rows that the index
    /// refused earlier are written first.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Db`] when the index cannot be opened.
    pub fn index_reader(&self) -> Result<DatabaseDriver> {
        self.settle_index();
        DatabaseDriver::open(&self.root.join("index/library.sqlite"))
            .map_err(|error| LifecycleError::Db(error.to_string()))
    }

    /// The library's queryable SQLite index — the timeline, user tags, and cached representations
    /// the crypto lifecycle writes through to.
    pub fn db(&self) -> &DatabaseDriver {
        &self.library.db
    }

    /// This device's published **DEK** public encapsulation key — the bytes a peer (or this
    /// account's own escrow path) wraps a key to so only this device can open it.
    ///
    /// Length-tagged by composition: 1216 bytes for the software X-Wing DEK, 1249 for
    /// the hardware-bound P-256 hybrid, so a recipient never has to be told which it is holding
    /// and the two can never be confused for one another.
    pub fn device_dek_public(&self) -> Vec<u8> {
        self.account.device.dek.public_bytes()
    }

    /// Recover the 32-byte shared secret from a ciphertext sealed to
    /// [`device_dek_public`](Self::device_dek_public).
    ///
    /// When the DEK is hardware-bound this performs the classical ECDH **inside the secure
    /// element** — the device's P-256 scalar is never in this process's memory — so it can fail on
    /// a cancelled biometric or an evicted key as well as on a malformed ciphertext.
    pub fn device_dek_decapsulate(&self, ciphertext: &[u8]) -> Result<[u8; 32]> {
        Ok(self.account.device.dek.decapsulate(ciphertext)?)
    }

    /// Whether this workspace's DEK has its classical half in a secure element rather
    /// than in software — the honest answer to "is this device actually hardware-bound", read
    /// from the account's own recorded binding rather than from whether an element was offered.
    pub fn device_dek_is_hardware_bound(&self) -> bool {
        self.account.device.dek.is_hardware_bound()
    }
}

/// The trivially-fast Argon2id cost the `lifecycle` suite derives under. Named, rather than
/// spelled out per call, because a test now hands it to explicit-parameter entry points
/// (`Workspace::create_with_params`, `Workspace::export_backup_with_params`) instead of getting
/// a cheap cost from a `#[cfg(test)]` fork inside the library.
#[cfg(test)]
const FAST_PARAMS: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// A fast-Argon2 workspace over `dir` — the shared fixture every `lifecycle` test module
/// builds on (the production cost would dominate the suite's runtime).
#[cfg(test)]
pub(crate) fn fast_workspace(dir: &Path) -> Workspace {
    Workspace::create_with_params(dir, b"passphrase", FAST_PARAMS).unwrap()
}

/// The library at `dir`, which [`fast_workspace`] made.
#[cfg(test)]
pub(crate) fn reopen_fast(dir: &Path) -> Workspace {
    Workspace::open(dir, b"passphrase", FAST_PARAMS).unwrap()
}

/// An asset whose sealed metadata cannot be replaced, as on a disk that fails, until it is mended.
#[cfg(test)]
pub(crate) struct Unwritable {
    blob: PathBuf,
    sound: Vec<u8>,
}

#[cfg(test)]
impl Unwritable {
    pub(crate) fn make(ws: &Workspace, asset: &Uuid) -> Self {
        let original = ws.original_path(asset).unwrap();
        let blob = original.with_file_name(format!("{}.metadata.bin", asset.simple()));
        let sound = std::fs::read(&blob).unwrap();
        std::fs::remove_file(&blob).unwrap();
        // No file can be put in the place of a folder.
        std::fs::create_dir(&blob).unwrap();
        Self { blob, sound }
    }

    pub(crate) fn mend(self) {
        std::fs::remove_dir(&self.blob).unwrap();
        std::fs::write(&self.blob, self.sound).unwrap();
    }
}
