//! Applying a **remote** asset entry — the receiving half of the lifecycle.
//!
//! Everything else in [`lifecycle`](super) authors state this device owns. This module is the
//! other direction: a signed manifest + sealed metadata blob that arrived from a server feed
//! (the [download & sync] `Sync` entry), turned into **verified facts** a client may upsert
//! into its own catalog — or into a quarantine verdict it must surface.
//!
//! # The chokepoint is not re-implemented here
//!
//! [`verify_asset`] is *the* single path by which an asset enters a client's trusted set, and
//! this module calls it — it does not re-derive, re-check, or re-order any of its twelve
//! steps. What this module adds is the orchestration a feed entry needs and a local import
//! does not:
//!
//! 1. decode the **provenance record** from the opaque canonical CBOR the feed carries
//!    verbatim (never re-encoded — re-encoding would detach the manifest inside it from its
//!    signatures), check the record's `prior_provenance_hash` against the manifest's, and
//!    refuse an asset this workspace purged (its tombstone, [`Workspace::tombstones`]);
//! 2. run [`verify_asset`] against this workspace's device directory, the album's attested
//!    authority, and the caller's local provenance head;
//! 3. bind the sealed metadata blob to the manifest (content address, then AEAD open under the
//!    nonce-folded blob key) and decode the signed [`SidecarV1`] inside it;
//! 4. check that the device the manifest names signed that sidecar too;
//! 5. project the result into [`RemoteAssetFacts`].
//!
//! Every failure is a **verdict**, never a silent drop and never a silent accept: the three
//! [`SyncApplyOutcome`] variants are exactly `Applied` / `Pending` (hold and retry as MLS
//! state catches up) / `Quarantined`, mirroring [`VerifyOutcome`]'s own trichotomy.
//!
//! # Why the original ciphertext is required
//!
//! [`verify_asset`] step 5 is content integrity: the ciphertext must hash to the manifest's
//! declared `ciphertext_hash`. There is no variant of the chokepoint that skips it, and this
//! module does not invent one — so a caller applies an entry once it holds the original blob
//! (the T2 rung of the tier ladder). A client that has pulled only the T0 index rung *holds*
//! the entry; it does not yet *apply* it.
//!
//! An original too large to hold is applied as a [`RemoteHead`], which names the ciphertext by
//! its SHA-256 instead of carrying it, through [`verify_asset_hashed`] — the same twelve steps
//! over a digest. The digest is a claim until the bytes are read:
//! [`Workspace::open_remote_original_from`] hashes the ciphertext it streams and opens nothing
//! unless that hash is the one the chokepoint accepted.
//!
//! # Adopting what applied
//!
//! Applying is read-only: it says what is true and writes nothing. A client whose catalog *is*
//! this workspace's library adopts the entry instead ([`Workspace::adopt_remote_head`],
//! [`Workspace::adopt_remote_original`]): the same verdict, and then the verified record joins a
//! chain this workspace holds — a `create` starts one, with its sidecar, sealed metadata blob and
//! original written under `media/` and its row and user tags indexed, and a later record that
//! chains onto the held head is appended. The chain held is the records the chokepoint accepted,
//! byte for byte, so the asset's next signed record chains onto the head the server holds, and
//! a reopen reads the asset back from its files like any other.
//!
//! A chain begins at its create and nowhere else, and the feed serves only an asset's latest
//! record. An asset first seen at a later record is therefore not held from that record alone
//! ([`Adoption::MissingHistory`]) — anchoring a chain at a non-create head would forge a chain
//! that never verifies from its start — and a record that does not chain onto the held head is
//! not appended ([`Adoption::Diverged`]). The server keeps serving an asset's superseded records
//! by their address, so a caller walks each record's `prior_provenance_hash` back to the create
//! and hands the records over ([`Workspace::adopt_remote_history`]): each is verified through the
//! chokepoint in order, and the asset is held from its create.
//!
//! # Transport independence
//!
//! Nothing below names a transport. The gRPC sync feed, a REST re-fronting of the same feed, a
//! federation pull, and a LAN peering delta all deliver the identical three byte strings, so
//! these signatures are unaffected by which one a client speaks.
//!
//! # What the feed's `manifest_cbor` actually carries
//!
//! The **provenance blob's** bytes, unchanged — and the provenance blob is the canonical CBOR
//! of a [`ProvenanceRecord`], not of a bare [`AssetManifest`]. That is forced, not chosen:
//! [provenance.md § Physical Storage] makes the server-side chain an append-only sequence of
//! envelope objects "served back unchanged", and the server's chain head is the SHA-256 of
//! those bytes while a client's next `prior_provenance_hash` is
//! [`record_hash()`](capsule_core::crypto::provenance::ProvenanceRecord::record_hash) — the digest of
//! the canonical *record*. Any other encoding makes the two disagree, and no lifecycle op could
//! ever chain onto a synced asset.
//!
//! The manifest is not re-encoded by the wrapper: canonical CBOR is deterministic, so the
//! manifest sub-map inside the record is byte-identical to the manifest's own signed bytes, and
//! [provenance.md § Asset Manifest]'s "the signed bytes are the served bytes" holds through it.
//! [`verify_asset`] still verifies over the manifest's recomputed signing bytes, exactly as
//! before.
//!
//! The record's `prior_provenance_hash` is checked against the manifest's own before either is
//! used — [provenance.md § Chained, Append-Only Structure] calls the pair "a checked invariant,
//! not trusted redundancy", and this is the wire path where nothing else would check it.
//!
//! # The payload leads with its version
//!
//! `manifest_cbor` is decoded through [`ProvenanceRecord::decode`], which reads the record's
//! leading `version` before anything else (ADR-0009, superseding ADR-0008). A record from a
//! newer writer is quarantined as `NewerVersion` — kept for the caller to store
//! verbatim and retry after an update, never applied and never dropped. A byte string that is
//! not a record is quarantined as `MalformedManifest`, never guessed at. Within a version the
//! manifest keeps keys this build does not know under its signatures, so a newer writer that
//! only adds a field still verifies here. The sealed sidecar inside carries its own version
//! (`sidecar_schema`, refused forward below).
//!
//! [download & sync]: https://docs/design/sync/
//! [provenance.md § Asset Manifest]: https://docs/design/cryptography/provenance/#asset-manifest
//! [provenance.md § Chained, Append-Only Structure]: https://docs/design/cryptography/provenance/#chained-append-only-structure
//! [provenance.md § Physical Storage]: https://docs/design/cryptography/provenance/#physical-storage
//! [`verify_asset`]: capsule_core::crypto::verify_asset::verify_asset
//! [`verify_asset_hashed`]: capsule_core::crypto::verify_asset::verify_asset_hashed
//! [`VerifyOutcome`]: capsule_core::crypto::verify_asset::VerifyOutcome

use std::io::{Read, Write};
use std::path::Path;

use capsule_core::content_type::extension_for;
use capsule_core::crypto::encryption::{
    AddressCheck, CIPHERTEXT_CHUNK, PLAINTEXT_CHUNK, StreamDecryptor, StreamError, Unreadable,
    blob_ciphertext_hash, blob_nonce, open_blob,
};
use capsule_core::crypto::hash::{Hash32, Sha256Hasher, hash_bytes};
use capsule_core::crypto::keys::{Amk, Author, DeviceDirectory};
use capsule_core::crypto::primitives::ProtocolDate;
use capsule_core::crypto::provenance::{
    Action, AssetManifest, ManifestCore, NewerVersion, ProvenanceChain, ProvenanceRecord,
    RecordDecodeError,
};
use capsule_core::crypto::verify_asset::{
    BindingReject, PendingReason, RejectReason, VerifyOutcome, diagnose_misattributed_signer,
    metadata_header_agrees,
};
use capsule_core::domain::CaptureTime;
use capsule_core::sidecar::shape::newer_schema;
use capsule_core::sidecar::sidecar_v1::{SIDECAR_SCHEMA_V1, SidecarV1};
use uuid::Uuid;

use super::open::signed_original_extension;
use super::{
    AssetState, LifecycleError, Result, StackPlacement, Workspace, media_dir, media_file_path,
};
use crate::library::receipts::load_receipts;

/// One remote feed entry, exactly as a sync feed delivers it: opaque bytes plus the album the
/// entry claims and the head the receiving catalog already holds. Borrowed rather than owned so
/// a caller hands over buffers it already has without a copy.
#[derive(Debug, Clone, Copy)]
pub struct RemoteEntry<'a> {
    /// The album the feed says this entry belongs to. Cross-checked against the manifest by
    /// [`verify_asset`](capsule_core::crypto::verify_asset::verify_asset) itself
    /// ([`RejectReason::WrongAlbum`]), never trusted on its own.
    pub album_id: Uuid,
    /// The signed `AssetManifest` as **opaque canonical CBOR**, carried verbatim.
    pub manifest_cbor: &'a [u8],
    /// The sealed metadata blob the manifest commits to via `metadata_blob_hash`.
    pub metadata_blob: &'a [u8],
    /// The asset's original ciphertext — required for the chokepoint's content-integrity step.
    pub original_ciphertext: &'a [u8],
    /// The provenance head **the receiving catalog** holds for this asset, or `None` if it has
    /// never seen it. Passed straight through to
    /// [`verify_asset`](capsule_core::crypto::verify_asset::verify_asset)'s parameter of the same name,
    /// which is what decides replay ([`RejectReason::Replayed`]) and fork
    /// ([`RejectReason::ForgedChain`]).
    ///
    /// It is a caller parameter rather than something read off the workspace because the
    /// catalog that tracks synced assets is the client's, not this workspace's asset map — an
    /// iOS gallery, a CLI report, and a peering reconciler each hold their own head. Feed back
    /// [`RemoteAssetFacts::provenance_head`] after applying.
    pub local_chain_head: Option<Hash32>,
}

impl<'a> RemoteEntry<'a> {
    /// This entry with its original named by the SHA-256 of
    /// [`original_ciphertext`](Self::original_ciphertext) — a digest these bytes back, so the
    /// head is no weaker.
    #[must_use]
    pub fn head(&self) -> RemoteHead<'a> {
        RemoteHead {
            album_id: self.album_id,
            manifest_cbor: self.manifest_cbor,
            metadata_blob: self.metadata_blob,
            original_ciphertext_hash: hash_bytes(self.original_ciphertext),
            local_chain_head: self.local_chain_head,
        }
    }
}

/// A [`RemoteEntry`] whose original ciphertext is named by its SHA-256 rather than carried: what
/// a caller holds when the original is too large to keep in memory — a restore that streams it
/// to disk, say.
///
/// [`original_ciphertext_hash`](Self::original_ciphertext_hash) stands in for the bytes at the
/// chokepoint's content-integrity step, so on its own it is a claim. Applying a head therefore
/// vouches for the ciphertext only once something has hashed the bytes and found this digest:
/// [`Workspace::open_remote_original_from`] does, over exactly the bytes it decrypts.
#[derive(Debug, Clone, Copy)]
pub struct RemoteHead<'a> {
    /// As [`RemoteEntry::album_id`].
    pub album_id: Uuid,
    /// As [`RemoteEntry::manifest_cbor`].
    pub manifest_cbor: &'a [u8],
    /// As [`RemoteEntry::metadata_blob`].
    pub metadata_blob: &'a [u8],
    /// The SHA-256 of the asset's original ciphertext: the content address the chokepoint checks
    /// against the manifest's `ciphertext_hash`.
    pub original_ciphertext_hash: Hash32,
    /// As [`RemoteEntry::local_chain_head`].
    pub local_chain_head: Option<Hash32>,
}

/// The SHA-256 and length of the original ciphertext `ciphertext` yields, read one STREAM chunk
/// at a time: the [`RemoteHead::original_ciphertext_hash`] for an original that is on disk
/// rather than in memory, computed in memory bounded by one chunk whatever the original's size.
///
/// The digest is of exactly the bytes read, so a head built from it vouches for those bytes:
/// [`Workspace::apply_remote_head`] then checks it against the manifest's content address as
/// [`Workspace::apply_remote_entry`] checks the bytes themselves.
///
/// # Errors
///
/// [`LifecycleError::Io`] when `ciphertext` cannot be read.
pub fn hash_ciphertext_from<R: Read>(mut ciphertext: R) -> Result<(Hash32, u64)> {
    let mut hasher = Sha256Hasher::new();
    let mut window = vec![0u8; CIPHERTEXT_CHUNK];
    let mut read: u64 = 0;
    loop {
        let n = match ciphertext.read(&mut window) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(LifecycleError::Io(format!(
                    "reading the original's ciphertext: {error}"
                )));
            }
        };
        hasher.update(&window[..n]);
        read += n as u64;
    }
    tracing::debug!(
        bytes = read,
        "sync-apply: original ciphertext hashed from a stream"
    );
    Ok((hasher.finalize(), read))
}

/// The verdict on an entry a newer writer made: keep it, and judge it again after an update.
fn held_until_update(newer: NewerVersion) -> SyncApplyOutcome {
    tracing::warn!(%newer, "sync-apply: the entry is from a newer writer; quarantined until update");
    SyncApplyOutcome::Quarantined(QuarantineReason::NewerVersion(newer))
}

/// Why an entry was quarantined: surfaced to the user, never silently dropped.
///
/// Each variant names the check that refused it, so a client's quarantine surface can say what
/// happened rather than "sync failed".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuarantineReason {
    /// The manifest bytes are not a decodable `AssetManifest`.
    MalformedManifest(String),
    /// The provenance record, the manifest in it or the sidecar it seals is of a version newer
    /// than this build reads. Nothing about it was applied; the caller keeps the entry verbatim
    /// and retries it once the user updates (versioning invariants 3 and 5).
    NewerVersion(NewerVersion),
    /// This workspace holds no key material or authority for the album the entry names, so
    /// there is nothing to verify it against. Not a rejection of the entry — a statement that
    /// this device cannot adjudicate it.
    UnknownAlbum(Uuid),
    /// [`verify_asset`](capsule_core::crypto::verify_asset::verify_asset) terminally rejected the
    /// manifest.
    Rejected(RejectReason),
    /// [`verify_asset`](capsule_core::crypto::verify_asset::verify_asset) rejected the manifest as
    /// [`RejectReason::BadDeviceSig`], and the
    /// rejection is the **legacy inherited-device defect** (issue #475), not a forgery: an older
    /// client's continuation names `named_device` (inherited from the chain head) but was signed
    /// by `signing_device`, another device of the same account, and every other step of the
    /// chokepoint holds (see [`diagnose_misattributed_signer`]).
    ///
    /// Still a quarantine: the record is never accepted, the caller's chain head does not
    /// advance, and every later record of this asset's chain is refused as
    /// [`RejectReason::ForgedChain`] behind it. `record_hash` is this record's hash — the value
    /// the *next* record's `prior_provenance_hash` carries — so a client can attribute that tail
    /// to this stall rather than to an attack. SSoT: [provenance.md § Legacy Inherited-Device
    /// Records].
    ///
    /// [provenance.md § Legacy Inherited-Device Records]: https://docs/design/cryptography/provenance/#legacy-inherited-device-records
    LegacyInheritedDevice {
        /// The device the record claims as its author (the chain head's, inherited).
        named_device: Uuid,
        /// The device of the same account whose DSK actually signed the record.
        signing_device: Uuid,
        /// The refused record's hash, where the asset's chain stalls.
        record_hash: Hash32,
    },
    /// The manifest verified, but its metadata blob does not bind to it.
    Binding(BindingReject),
    /// The metadata blob opened, but its plaintext is not a decodable `SidecarV1`.
    MalformedSidecar(String),
    /// The sidecar decoded, but the device its record names did not sign it: it is unsigned,
    /// names another author, or its signature does not verify under that device's key.
    SidecarSignature,
    /// This workspace purged the asset: its tombstone ([`Workspace::tombstones`]) refuses every
    /// later entry for it, whatever the entry says, so a feed cannot revive a purged asset. Not a
    /// verdict on the entry's authenticity — nothing past the record's decode was checked. The
    /// purge's own `delete` ([`Workspace::purge_record`]) is unaffected and can still be sent.
    Purged(Uuid),
}

/// The verified facts one remote entry contributes to the receiving catalog.
///
/// Every field is downstream of an `Accept` from
/// [`verify_asset`](capsule_core::crypto::verify_asset::verify_asset) plus — when the action carries
/// metadata — a bound, correctly signed sidecar, so a client may persist all of it without
/// re-checking anything.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteAssetFacts {
    /// The asset id (the manifest's `file_id`).
    pub asset_id: Uuid,
    /// The album the asset belongs to.
    pub album_id: Uuid,
    /// The AMK epoch the asset is sealed under.
    pub amk_version: u32,
    /// The original's ciphertext content address.
    pub ciphertext_hash: Hash32,
    /// The original's plaintext length in bytes.
    pub plaintext_size: u64,
    /// The head manifest's lifecycle action (`create`, `metadata-update`, `delete`, …).
    pub action: Action,
    /// RFC3339 authoring timestamp of the head manifest.
    pub timestamp: String,
    /// The device that authored it, resolved in the signed device directory.
    pub created_by_device: Uuid,
    /// The provenance-record hash this entry establishes — the value a client persists as the
    /// asset's new head and passes back as [`RemoteEntry::local_chain_head`] next time.
    pub provenance_head: Hash32,
    /// The decrypted, signature-checked sidecar: capture time, content type, dimensions, LQIP,
    /// and the CRDT registers. Carried whole rather than pre-projected, so a client upserts
    /// exactly the facts it indexes without this layer guessing at its schema.
    ///
    /// `None` exactly when the head action mints no metadata blob — `delete`,
    /// `trash-restore`, and the derivative actions, per
    /// [`Action::binds_metadata_blob`]. A tombstone is a legitimate, fully-verified entry that
    /// simply carries no metadata; treating its absent blob as a binding failure would
    /// quarantine every deletion the feed delivers.
    pub sidecar: Option<SidecarV1>,
}

/// How applying one remote entry resolved. These three are the verdicts the
/// [client validation duties] permit — there is no fourth, "ignored" case.
///
/// [client validation duties]: https://docs/design/clients/#client-validation-duties
#[derive(Debug, Clone, PartialEq)]
pub enum SyncApplyOutcome {
    /// Verified end to end; the facts may be upserted.
    Applied(Box<RemoteAssetFacts>),
    /// The entry cannot be judged yet, normally because the epoch's AMK has not arrived locally.
    /// Hold it and retry — never quarantine (SSoT: [`PendingReason`]).
    Pending(PendingReason),
    /// Refused, with the reason to surface.
    Quarantined(QuarantineReason),
}

impl SyncApplyOutcome {
    /// The facts, if the entry applied.
    pub fn facts(&self) -> Option<&RemoteAssetFacts> {
        match self {
            Self::Applied(facts) => Some(facts),
            _ => None,
        }
    }
}

/// Whether `sidecar` is signed by the device `core`, the record that binds it, names, under the
/// key `directory` lists for that device. One write seals both, so a sidecar naming any other
/// author was not written with the record.
pub(super) fn signed_with_its_record(
    sidecar: &SidecarV1,
    core: &ManifestCore,
    directory: &DeviceDirectory,
) -> bool {
    let author = Author {
        user_id: core.created_by_user,
        device_id: core.created_by_device,
    };
    if sidecar.author() != Some(author) {
        tracing::debug!(
            record = ?author,
            sidecar = ?sidecar.author(),
            "the sidecar names another author than its record"
        );
        return false;
    }
    sidecar.verify(directory)
}

/// The refusal of a sidecar that holds a register write deeper than the record that seals it, at
/// `depth`. Such a write would win over every later one, so nothing of its carrier is used.
pub(super) fn too_deep(sidecar: &SidecarV1, depth: u64) -> Option<SyncApplyOutcome> {
    let deepest = sidecar.deepest_write();
    if deepest <= depth {
        return None;
    }
    tracing::warn!(asset_id = %sidecar.uuid, deepest, depth, "sync-apply: a register write is deeper than its record");
    Some(SyncApplyOutcome::Quarantined(
        QuarantineReason::MalformedSidecar(format!(
            "a write of depth {deepest} in the record of depth {depth}"
        )),
    ))
}

/// What a client that keeps no records remembers of the head it verified for an asset, so that it
/// can judge the records after it ([`Workspace::verify_remote_chain`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedHead {
    /// The record's hash, which the next record names.
    pub record: Hash32,
    /// What the head says about a wrapped file key
    /// ([`wrapped_key_binding`](ManifestCore::wrapped_key_binding)).
    pub wrapped_key: Option<Hash32>,
}

impl VerifiedHead {
    /// What to remember of `record`.
    #[must_use]
    pub fn of(record: &ProvenanceRecord) -> Self {
        Self {
            record: record.record_hash(),
            wrapped_key: record.manifest.core.wrapped_key_binding(),
        }
    }
}

impl Workspace {
    /// The position from 1 of the record with `core` in its asset's chain, as far as this
    /// workspace can tell: a create is the first, and any other follows a record held here,
    /// directly or behind the ones its checkpoint stands for. `None` when neither holds, as for
    /// the head of an asset this workspace does not hold.
    fn record_depth(&self, core: &ManifestCore) -> Option<u64> {
        if core.prior_provenance_hash.is_none() {
            return Some(1);
        }
        self.assets.get(&core.file_id)?.chain.depth_after(core)
    }

    /// Apply one remote feed entry: verify it through the
    /// [`verify_asset`](capsule_core::crypto::verify_asset::verify_asset) chokepoint, bind and
    /// open its metadata blob, and project the result into [`RemoteAssetFacts`].
    ///
    /// Read-only with respect to this workspace — it decides *what is true* and leaves *what to
    /// persist* to the caller's catalog. That split is deliberate: the same verdict feeds an
    /// iOS gallery upsert, a CLI `sync` report, and a quarantine surface, none of which want
    /// this layer writing to their index. A client whose catalog is this workspace's own adopts
    /// the entry instead ([`adopt_remote_head`](Self::adopt_remote_head)).
    ///
    /// `Err` is reserved for a failure of *this workspace* (an unreadable album keystore, say).
    /// A refused **entry** is never an `Err` — it is a [`SyncApplyOutcome::Quarantined`],
    /// because a hostile feed must not be able to abort a whole sync by handing over one bad
    /// row.
    pub fn apply_remote_entry(&self, entry: RemoteEntry<'_>) -> Result<SyncApplyOutcome> {
        self.apply_remote_head(entry.head())
    }

    /// [`apply_remote_entry`](Self::apply_remote_entry) for an entry whose original is named by
    /// its SHA-256 ([`RemoteHead`]): the same chokepoint, metadata binding and verdicts, with
    /// the content-integrity step run against the digest.
    ///
    /// An `Applied` verdict here attests the manifest and its metadata, and that the manifest
    /// commits to `original_ciphertext_hash`; it says nothing about any bytes until the caller
    /// has hashed them to that digest. [`open_remote_original_from`](Self::open_remote_original_from)
    /// is the caller that does.
    ///
    /// # Errors
    ///
    /// As [`apply_remote_entry`](Self::apply_remote_entry).
    #[tracing::instrument(skip_all, fields(album_id = %entry.album_id))]
    pub fn apply_remote_head(&self, entry: RemoteHead<'_>) -> Result<SyncApplyOutcome> {
        let record = match self.check_record(
            entry.album_id,
            entry.manifest_cbor,
            Some(entry.original_ciphertext_hash),
            entry.local_chain_head,
        )? {
            Ok(record) => record,
            Err(refused) => return Ok(refused),
        };
        let manifest: AssetManifest = record.manifest;
        let core = manifest.core.clone();

        // ── Metadata: bind the blob to the manifest, then open it. ─────────────────────
        //
        // Only for an action that mints one. `delete`, `trash-restore`, and the derivative
        // actions commit to no `metadata_blob_hash` by the presence-by-action rule — and
        // `verify_asset`'s structural check already refused any manifest that disagrees with
        // that rule, so this branch is a statement about the action, not a second guess at it.
        // A tombstone is a fully-verified entry with no metadata; quarantining it for the
        // absence would drop every deletion the feed delivers.
        let sidecar = if core.action.binds_metadata_blob() {
            match self.open_sidecar(&entry.album_id, &core, entry.metadata_blob)? {
                Ok(sidecar) => {
                    let depth = self.record_depth(&core);
                    if let Some(refused) = depth.and_then(|depth| too_deep(&sidecar, depth)) {
                        return Ok(refused);
                    }
                    Some(sidecar)
                }
                Err(refused) => return Ok(refused),
            }
        } else {
            tracing::debug!(
                action = ?core.action,
                "sync-apply: action mints no metadata blob; applying without a sidecar"
            );
            None
        };

        // The record hash this entry establishes — the caller's next `local_chain_head`.
        let provenance_head =
            ProvenanceRecord::new(core.file_id, manifest, core.prior_provenance_hash).record_hash();

        tracing::info!(
            asset_id = %core.file_id,
            action = ?core.action,
            "sync-apply: entry verified and applied"
        );
        Ok(SyncApplyOutcome::Applied(Box::new(RemoteAssetFacts {
            asset_id: core.file_id,
            album_id: core.album_id,
            amk_version: core.amk_version.0,
            ciphertext_hash: core.ciphertext_hash,
            plaintext_size: core.plaintext_size,
            action: core.action,
            timestamp: core.timestamp,
            created_by_device: core.created_by_device,
            provenance_head,
            sidecar,
        })))
    }

    /// Verify an asset's records in chain order, oldest first and the served head last, without
    /// its metadata: what a client that lists an asset and applies nothing asks before it lists
    /// it. The first record follows `held`, the head the caller has already verified, or is the
    /// asset's `create` when it has none. Each keeps the file key of the one before it, or replaces
    /// the bytes ([Provenance — M6](https://docs/design/cryptography/provenance/)). `original` is
    /// the address the feed gives for the original, compared with the one the head commits to.
    ///
    /// A checkpoint is judged only in a chain that starts at the `create`, which says who may sign
    /// one, so after `held` it is refused.
    ///
    /// `Ok(Err(verdict))` is the first record that did not verify. Never `Applied`.
    ///
    /// # Errors
    ///
    /// Only a failure of this workspace, as for [`apply_remote_head`](Self::apply_remote_head).
    #[tracing::instrument(skip_all, fields(album_id = %album_id, records = records.len()))]
    pub fn verify_remote_chain(
        &self,
        album_id: Uuid,
        records: &[Vec<u8>],
        original: Option<Hash32>,
        held: Option<VerifiedHead>,
    ) -> Result<std::result::Result<(), SyncApplyOutcome>> {
        let malformed = |why: &str| {
            tracing::warn!(why, "sync-apply: the chain is refused");
            Ok(Err(SyncApplyOutcome::Quarantined(
                QuarantineReason::MalformedManifest(why.to_owned()),
            )))
        };
        let mut head = held;
        let mut asset = None;
        let mut chain = ProvenanceChain::new();
        for (index, bytes) in records.iter().enumerate() {
            let claimed = original.filter(|_| index + 1 == records.len());
            let local = head.map(|head| head.record);
            let record = match self.check_record(album_id, bytes, claimed, local)? {
                Ok(record) => record,
                Err(refused) => return Ok(Err(refused)),
            };
            if *asset.get_or_insert(record.asset_id) != record.asset_id {
                return malformed("the chain holds records of two assets");
            }
            let core = &record.manifest.core;
            let is_checkpoint = core.checkpoint.is_some();
            if head.is_some_and(|head| !core.keeps_file_key(head.wrapped_key.as_ref())) {
                return malformed("a record changes the file key without replacing the file");
            }
            head = Some(VerifiedHead::of(&record));
            if held.is_none() {
                if let Err(error) = chain.append(record) {
                    return malformed(&error.to_string());
                }
            } else if is_checkpoint {
                return malformed("a checkpoint is judged from the create");
            }
        }
        Ok(Ok(()))
    }

    /// What the record `manifest_cbor` waits for, as the verdict applying it would answer, or
    /// `None` when nothing it needs is missing here. It costs no fetch: a client asks before it
    /// downloads an original that it may never have the key of, and again at each sync.
    ///
    /// The album, its epoch or its key can arrive later, and a current writer can admit a record
    /// that came late. `None` says nothing else of the record, which may still be refused.
    ///
    /// # Errors
    ///
    /// Only a failure of this workspace, as for [`apply_remote_head`](Self::apply_remote_head).
    pub fn waiting_for(
        &self,
        album_id: Uuid,
        manifest_cbor: &[u8],
    ) -> Result<Option<SyncApplyOutcome>> {
        let Ok(record) = ProvenanceRecord::decode(manifest_cbor) else {
            return Ok(None);
        };
        // What it follows is not asked here, so it is taken to follow what it names.
        let prior = record.manifest.core.prior_provenance_hash;
        let core = match self.check_record(album_id, manifest_cbor, None, prior)? {
            Ok(record) => record.manifest.core,
            Err(refused) => {
                let waits = match &refused {
                    SyncApplyOutcome::Pending(_) => true,
                    SyncApplyOutcome::Quarantined(reason) => matches!(
                        reason,
                        QuarantineReason::UnknownAlbum(_)
                            | QuarantineReason::Rejected(RejectReason::WrongEpoch)
                    ),
                    SyncApplyOutcome::Applied(_) => false,
                };
                return Ok(waits.then_some(refused));
            }
        };
        let key = self.original_file_key(self.album(&album_id)?, &core);
        let missing = matches!(key, Err(LifecycleError::NotFound(_)));
        Ok(missing.then_some(SyncApplyOutcome::Pending(PendingReason::AmkNotYetLocal)))
    }

    /// Decode one provenance record off the wire and run it through the chokepoint: steps 1
    /// and 2 of the module docs, everything an entry's verdict needs but its metadata.
    ///
    /// `original_ciphertext_hash` is the digest the content-integrity step checks against the
    /// manifest's `ciphertext_hash`. `None` checks the record against the address it commits
    /// to itself, which is how a **superseded** record of a fetched chain is checked
    /// ([`Workspace::adopt_remote_history`]): the original it named may have been replaced
    /// since, and the held original is the head's, which the head's own check binds.
    ///
    /// `Ok(Err(verdict))` is a refused record; `Err` only a failure of this workspace.
    pub(super) fn check_record(
        &self,
        album_id: Uuid,
        manifest_cbor: &[u8],
        original_ciphertext_hash: Option<Hash32>,
        local_chain_head: Option<Hash32>,
    ) -> Result<std::result::Result<ProvenanceRecord, SyncApplyOutcome>> {
        use QuarantineReason::{
            LegacyInheritedDevice, MalformedManifest, Purged, Rejected, UnknownAlbum,
        };

        // The feed serves the provenance blob's bytes, which are a *record* — see the module
        // docs. Decoding them as a bare manifest is why a correctly pushed asset used to be
        // quarantined by every receiving device.
        let record = match ProvenanceRecord::decode(manifest_cbor) {
            Ok(record) => record,
            Err(RecordDecodeError::Newer(newer)) => return Ok(Err(held_until_update(newer))),
            Err(RecordDecodeError::Malformed(e)) => {
                tracing::warn!(error = %e, "sync-apply: provenance record CBOR did not decode");
                return Ok(Err(SyncApplyOutcome::Quarantined(MalformedManifest(e))));
            }
        };
        // The two copies of the chain link, checked before either is used. A record that
        // disagrees with the manifest it carries is malformed whichever copy is right, and the
        // manifest's is the signed one — so preferring either would be trusting a value no
        // signature covers.
        if !record.mirrors_manifest() {
            tracing::warn!(
                asset_id = %record.asset_id,
                "sync-apply: the record's prior_provenance_hash does not mirror the manifest's"
            );
            return Ok(Err(SyncApplyOutcome::Quarantined(MalformedManifest(
                "the record's prior_provenance_hash does not mirror the manifest's".to_owned(),
            ))));
        }
        // The record names its asset too; a record whose subject is not the manifest's `file_id`
        // is a splice of two assets' history and never applies.
        if record.asset_id != record.manifest.core.file_id {
            tracing::warn!(
                record_asset = %record.asset_id,
                manifest_asset = %record.manifest.core.file_id,
                "sync-apply: the record names a different asset than its manifest"
            );
            return Ok(Err(SyncApplyOutcome::Quarantined(MalformedManifest(
                format!(
                    "record names asset {} but its manifest names {}",
                    record.asset_id, record.manifest.core.file_id
                ),
            ))));
        }
        // A purged asset's tombstone outranks anything a feed says about it: checked before the
        // album or the chokepoint, so no later entry, however well signed, revives it.
        if self.purged.contains_key(&record.asset_id) {
            tracing::warn!(
                asset_id = %record.asset_id,
                action = ?record.manifest.core.action,
                "sync-apply: the asset was purged here; its tombstone refuses the entry"
            );
            return Ok(Err(SyncApplyOutcome::Quarantined(Purged(record.asset_id))));
        }
        let core = &record.manifest.core;
        tracing::debug!(
            asset_id = %core.file_id,
            action = ?core.action,
            amk_version = core.amk_version.0,
            "sync-apply: manifest decoded"
        );

        // No keys, no authority, no verdict. Say so, rather than rejecting an entry this device
        // simply cannot adjudicate.
        if !self.has_album(&album_id) {
            tracing::info!("sync-apply: no local key material for the album");
            return Ok(Err(SyncApplyOutcome::Quarantined(UnknownAlbum(album_id))));
        }
        let authority = self.authority(&album_id)?;
        let original_ciphertext_hash = original_ciphertext_hash.unwrap_or(core.ciphertext_hash);

        // ── The chokepoint. Not re-implemented, not partially applied. ─────────────────
        match self.judge_record(
            &album_id,
            &record.manifest,
            &original_ciphertext_hash,
            &self.directory,
            local_chain_head,
        )? {
            VerifyOutcome::Accept => Ok(Ok(record)),
            VerifyOutcome::Pending(PendingReason::NewerProtocolVersion) => {
                let ProtocolDate::Newer(date) = ProtocolDate::of(&core.protocol_version) else {
                    unreachable!("the chokepoint held it for its protocol date")
                };
                Ok(Err(held_until_update(NewerVersion::Protocol(date))))
            }
            VerifyOutcome::Pending(reason) => {
                tracing::info!(?reason, "sync-apply: held pending");
                Ok(Err(SyncApplyOutcome::Pending(reason)))
            }
            VerifyOutcome::TerminalReject(RejectReason::BadDeviceSig) => {
                // Tell the pre-#475 continuation apart from a forgery. Either way it is refused.
                if let Some(signing_device) = diagnose_misattributed_signer(
                    &record.manifest,
                    &original_ciphertext_hash,
                    &self.directory,
                    authority,
                    local_chain_head,
                ) {
                    let record_hash = ProvenanceRecord::new(
                        core.file_id,
                        record.manifest.clone(),
                        core.prior_provenance_hash,
                    )
                    .record_hash();
                    tracing::warn!(
                        asset_id = %core.file_id,
                        named_device = %core.created_by_device,
                        %signing_device,
                        %record_hash,
                        "sync-apply: quarantined a legacy inherited-device record; the chain stalls here"
                    );
                    return Ok(Err(SyncApplyOutcome::Quarantined(LegacyInheritedDevice {
                        named_device: core.created_by_device,
                        signing_device,
                        record_hash,
                    })));
                }
                tracing::warn!(
                    reason = ?RejectReason::BadDeviceSig,
                    "sync-apply: quarantined by verify_asset"
                );
                Ok(Err(SyncApplyOutcome::Quarantined(Rejected(
                    RejectReason::BadDeviceSig,
                ))))
            }
            VerifyOutcome::TerminalReject(reason) => {
                tracing::warn!(?reason, "sync-apply: quarantined by verify_asset");
                Ok(Err(SyncApplyOutcome::Quarantined(Rejected(reason))))
            }
        }
    }

    /// Bind `metadata_blob` to the manifest `core` the chokepoint accepted, open it, and check
    /// the signed [`SidecarV1`] inside: steps 3 and 4 of the module docs. `core` must bind a
    /// metadata blob ([`Action::binds_metadata_blob`]).
    ///
    /// `Ok(Err(verdict))` is a blob that does not bind or open, or a sidecar that does not
    /// decode or verify; `Err` only a failure of this workspace.
    pub(super) fn open_sidecar(
        &self,
        album_id: &Uuid,
        core: &ManifestCore,
        metadata_blob: &[u8],
    ) -> Result<std::result::Result<SidecarV1, SyncApplyOutcome>> {
        use QuarantineReason::{Binding, MalformedSidecar, SidecarSignature};

        let Some(committed) = core.metadata_blob_hash else {
            return Ok(Err(SyncApplyOutcome::Quarantined(Binding(
                BindingReject::NoManifestCommitment,
            ))));
        };
        if blob_ciphertext_hash(metadata_blob) != committed {
            tracing::warn!("sync-apply: metadata blob does not hash to the committed address");
            return Ok(Err(SyncApplyOutcome::Quarantined(Binding(
                BindingReject::BlobHashMismatch,
            ))));
        }
        let album = self.album(album_id)?;
        // `verify_asset` accepted, so the authority attests this epoch's AMK is held; a
        // missing entry here would be a keystore inconsistency — reported as pending,
        // never panicked.
        let Some(amk_bytes) = album.amks.get(&core.amk_version.0).copied() else {
            tracing::warn!(
                epoch = core.amk_version.0,
                "sync-apply: authority attests the AMK but the keystore holds no bytes for it"
            );
            return Ok(Err(SyncApplyOutcome::Pending(
                PendingReason::AmkNotYetLocal,
            )));
        };
        let unreadable = |state: Unreadable| {
            tracing::warn!(
                state = state.as_str(),
                "sync-apply: the metadata blob does not open"
            );
            Ok(Err(SyncApplyOutcome::Quarantined(Binding(
                BindingReject::Unreadable(state),
            ))))
        };
        if let Err(state) = metadata_header_agrees(core, metadata_blob) {
            return unreadable(state);
        }
        let Some(nonce) = blob_nonce(metadata_blob) else {
            return unreadable(Unreadable::BadStructure);
        };
        let blob_key = Amk::from_bytes(amk_bytes).derive_blob_key(&core.file_id, &nonce);
        let plaintext = match open_blob(&blob_key, metadata_blob) {
            Ok(plaintext) => plaintext,
            Err(error) => {
                return unreadable(
                    Unreadable::of_blob(&error, AddressCheck::Matches)
                        .unwrap_or(Unreadable::SealedBad),
                );
            }
        };

        if let Some(found) = newer_schema(&plaintext, SIDECAR_SCHEMA_V1) {
            return Ok(Err(held_until_update(NewerVersion::Sidecar(found))));
        }
        // `from_canonical_slice` is also where the **forward-version refusal** lives: a
        // sidecar whose `sidecar_schema` exceeds this build's max known is refused rather
        // than strip-and-re-signed, which is a client validation duty in its own right.
        let sidecar = match SidecarV1::from_canonical_slice(&plaintext, SIDECAR_SCHEMA_V1) {
            Ok(sidecar) => sidecar,
            Err(e) => {
                tracing::warn!(error = %e, "sync-apply: sidecar did not decode");
                return Ok(Err(SyncApplyOutcome::Quarantined(MalformedSidecar(e))));
            }
        };
        // The sidecar carries the hybrid signature of the device that sealed it. Checking it
        // here is what makes the decrypted metadata *facts* rather than merely plaintext.
        if !signed_with_its_record(&sidecar, core, &self.directory) {
            tracing::warn!("sync-apply: the sidecar is not signed by its record's device");
            return Ok(Err(SyncApplyOutcome::Quarantined(SidecarSignature)));
        }
        if !sidecar.is_sealed_by(core) {
            tracing::warn!("sync-apply: the sidecar names another prior record than its manifest");
            return Ok(Err(SyncApplyOutcome::Quarantined(Binding(
                BindingReject::ChainLinkMismatch,
            ))));
        }
        Ok(Ok(sidecar))
    }

    /// Verify a remote entry and **open its original**: run it through
    /// [`apply_remote_entry`](Self::apply_remote_entry), recover the original's file key from
    /// this workspace's album keys (honouring the manifest's `key_mode`), decrypt the STREAM
    /// ciphertext, and check the plaintext digest against the signed sidecar's `hash`.
    ///
    /// The read half of a restore: what comes back as [`RemoteOriginal::Opened`] is byte for
    /// byte the original the account's device signed, because every link from the bytes to a
    /// signature has been checked — the ciphertext against the manifest's `ciphertext_hash`
    /// (inside the chokepoint), every chunk against its AEAD tag, and the plaintext against the
    /// sidecar's digest, which its author's device signs. A head that binds no metadata
    /// blob (a `trash-restore`, say) has no sidecar, so its plaintext stands on the first two.
    ///
    /// An entry that does not apply is handed back unchanged as [`RemoteOriginal::Refused`] —
    /// nothing is decrypted. Read-only with respect to this workspace, like the apply it wraps.
    ///
    /// # Errors
    ///
    /// As [`apply_remote_entry`](Self::apply_remote_entry): only a failure of this workspace
    /// itself. A file key that cannot be recovered or bytes that do not open are verdicts
    /// ([`RemoteOriginal::Undecryptable`], [`RemoteOriginal::DigestMismatch`]), never errors.
    pub fn open_remote_original(&self, entry: RemoteEntry<'_>) -> Result<RemoteOriginal> {
        self.open_remote_original_from(entry.head(), entry.original_ciphertext, Vec::new())
    }

    /// [`open_remote_original`](Self::open_remote_original) in bounded memory: the original's
    /// ciphertext is read from `ciphertext` and its plaintext written to `plaintext` one STREAM
    /// chunk at a time, so opening an original of any size holds a few chunks of it.
    ///
    /// The checks are [`open_remote_original`](Self::open_remote_original)'s, in an order a
    /// stream allows. The head goes through the chokepoint first
    /// ([`apply_remote_head`](Self::apply_remote_head)), against its claimed
    /// `original_ciphertext_hash`; then every ciphertext byte read is hashed while it is
    /// decrypted, and the original opens only if that hash is the manifest's `ciphertext_hash`,
    /// every chunk authenticated, and the plaintext hashes to the signed sidecar's digest.
    /// Bytes that are not the committed ciphertext are refused as the chokepoint refuses them
    /// ([`RejectReason::CiphertextHashMismatch`]), whichever check they fail first.
    ///
    /// Plaintext reaches `plaintext` before those checks finish, so the writer holds
    /// **unverified** bytes until this returns [`RemoteOriginal::Opened`], which hands the writer
    /// back. On any other outcome the caller must discard what it wrote. An entry that does not
    /// apply is refused before anything is read or written.
    ///
    /// # Errors
    ///
    /// As [`open_remote_original`](Self::open_remote_original), plus [`LifecycleError::Io`] when
    /// `ciphertext` cannot be read or `plaintext` cannot be written.
    #[tracing::instrument(skip_all, fields(album_id = %entry.album_id))]
    pub fn open_remote_original_from<R: Read, W: Write>(
        &self,
        entry: RemoteHead<'_>,
        mut ciphertext: R,
        plaintext: W,
    ) -> Result<RemoteOriginal<W>> {
        let mut opening = match self.begin_remote_original(entry, plaintext)? {
            Ok(opening) => opening,
            Err(refused) => return Ok(refused),
        };
        let mut window = vec![0u8; CIPHERTEXT_CHUNK];
        loop {
            let n = match ciphertext.read(&mut window) {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(LifecycleError::Io(format!(
                        "reading the original's ciphertext: {error}"
                    )));
                }
            };
            opening.write_all(&window[..n]).map_err(|error| {
                LifecycleError::Io(format!("writing the original's plaintext: {error}"))
            })?;
        }
        opening.finish()
    }

    /// Verify a remote head and start opening its original into `plaintext`, for a caller whose
    /// ciphertext arrives as it is downloaded: write it to the [`OriginalOpening`] and
    /// [`finish`](OriginalOpening::finish).
    ///
    /// The checks are [`open_remote_original_from`](Self::open_remote_original_from)'s, and the
    /// chokepoint runs here, so an entry that does not apply is refused (`Ok(Err(verdict))`)
    /// before a byte of its original is fetched.
    ///
    /// # Errors
    ///
    /// As [`open_remote_original`](Self::open_remote_original): a failure of this workspace.
    pub fn begin_remote_original<W: Write>(
        &self,
        entry: RemoteHead<'_>,
        plaintext: W,
    ) -> Result<std::result::Result<OriginalOpening<W>, RemoteOriginal<W>>> {
        let facts = match self.apply_remote_head(entry)? {
            SyncApplyOutcome::Applied(facts) => facts,
            refused => return Ok(Err(self.refused_original(entry.manifest_cbor, refused))),
        };
        // The apply decoded these exact bytes a moment ago, so this cannot fail; answered as a
        // verdict rather than unwrapped all the same.
        let Ok(record) = ProvenanceRecord::decode(entry.manifest_cbor) else {
            return Ok(Err(RemoteOriginal::Undecryptable {
                facts,
                state: Unreadable::BadStructure,
            }));
        };
        let core = &record.manifest.core;
        let album = self.album(&facts.album_id)?;
        let file_key = match self.original_file_key(album, core) {
            Ok(key) => key,
            Err(error) => {
                tracing::warn!(asset_id = %facts.asset_id, %error, "open-remote: the file key could not be recovered");
                // A wrapped key that its album key does not open is another key's.
                let state = if matches!(error, LifecycleError::Crypto(_)) {
                    Unreadable::WrongKey
                } else {
                    Unreadable::KeyNotHeld
                };
                return Ok(Err(RemoteOriginal::Undecryptable { facts, state }));
            }
        };
        Ok(Ok(OriginalOpening {
            committed: core.ciphertext_hash,
            ciphertext_hash: Sha256Hasher::new(),
            read: 0,
            decryptor: Some(
                StreamDecryptor::new(&file_key, &core.stream_id(), DigestWriter::new(plaintext))
                    .with_commitment(core.key_commitment),
            ),
            state: Unreadable::SealedBad,
            receipted: self.holds_receipt_for(&facts.asset_id, &core.ciphertext_hash),
            facts,
        }))
    }

    /// `refused`, unless what was refused is bytes a server signed a receipt for and they are not
    /// the ones it signed for. That is a disagreement about an address and not a damaged copy, so
    /// it is told apart: fetching again cannot explain it.
    fn refused_original<P>(
        &self,
        manifest_cbor: &[u8],
        refused: SyncApplyOutcome,
    ) -> RemoteOriginal<P> {
        let mismatch = SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(
            RejectReason::CiphertextHashMismatch,
        ));
        if refused == mismatch
            && let Ok(record) = ProvenanceRecord::decode(manifest_cbor)
            && self.holds_receipt_for(&record.asset_id, &record.manifest.core.ciphertext_hash)
        {
            return disagreement(record.asset_id, record.manifest.core.ciphertext_hash);
        }
        RemoteOriginal::Refused(refused)
    }

    /// Whether this library holds a custody receipt that names `address` for `asset_id`. Only
    /// receipts that verified are ever written to its log.
    #[must_use]
    pub fn holds_receipt_for(&self, asset_id: &Uuid, address: &Hash32) -> bool {
        let Some(asset) = self.assets.get(asset_id) else {
            return false;
        };
        let receipts = load_receipts(&self.root, asset_id, Some(asset.capture_utc))
            .inspect_err(
                |error| tracing::warn!(%asset_id, %error, "the receipt log could not be read"),
            )
            .unwrap_or_default();
        receipts
            .iter()
            .any(|receipt| receipt.core.ciphertext_hash == *address)
    }
}

/// The verdict on bytes that are not the ones a receipt this library holds names for `asset_id`.
fn disagreement<P>(asset_id: Uuid, expected: Hash32) -> RemoteOriginal<P> {
    tracing::error!(%asset_id, address = %expected.to_hex(), "bytes served for an address do not hash to it, and a custody receipt names it");
    RemoteOriginal::AddressDisagreement { asset_id, expected }
}

/// A verified head whose original is being opened ([`Workspace::begin_remote_original`]): a
/// writer that takes the ciphertext in pieces of any size, hashes it and decrypts it in the same
/// pass.
///
/// The plaintext writer holds **unverified** bytes until [`finish`](Self::finish) returns
/// [`RemoteOriginal::Opened`].
pub struct OriginalOpening<W> {
    facts: Box<RemoteAssetFacts>,
    /// The content address the signed manifest commits to.
    committed: Hash32,
    ciphertext_hash: Sha256Hasher,
    read: u64,
    /// `None` once a chunk failed to authenticate. The rest is still hashed, so bytes that are
    /// not the committed ciphertext earn the chokepoint's verdict, not a decrypt failure.
    decryptor: Option<StreamDecryptor<DigestWriter<W>>>,
    /// What stopped the decryption, should the bytes turn out to be the committed ones.
    state: Unreadable,
    /// Whether a custody receipt this library holds names `committed`.
    receipted: bool,
}

impl<W> std::fmt::Debug for OriginalOpening<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OriginalOpening")
            .field("asset_id", &self.facts.asset_id)
            .field("read", &self.read)
            .finish_non_exhaustive()
    }
}

impl<W: Write> OriginalOpening<W> {
    /// Take up an opening that stopped partway. `held` is the plaintext it wrote, `len` bytes of
    /// it, cut to what [`held_plaintext`](capsule_core::crypto::encryption::held_plaintext)
    /// allows. The plaintext writer already holds those bytes, so none are written again. Returns
    /// how much ciphertext they came from and the hash state over it, which is what a download
    /// needs to go on after them.
    ///
    /// Nothing here trusts `held`: bytes that changed on disk seal to other ciphertext, and
    /// [`finish`](Self::finish) refuses the whole.
    ///
    /// # Errors
    ///
    /// When `held` cannot be read, or is shorter than `len`.
    pub fn take_held<R: Read>(
        &mut self,
        mut held: R,
        len: u64,
    ) -> std::io::Result<(u64, Sha256Hasher)> {
        let mut chunk = vec![0u8; PLAINTEXT_CHUNK];
        for _ in 0..len / PLAINTEXT_CHUNK as u64 {
            held.read_exact(&mut chunk)?;
            let Some(decryptor) = self.decryptor.as_mut() else {
                break;
            };
            self.read += decryptor
                .take_held(&chunk, &mut self.ciphertext_hash)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            decryptor.get_mut().skip(&chunk);
        }
        Ok((self.read, self.ciphertext_hash.clone()))
    }

    /// Check the whole, now that every byte is in, and hand the writer back if it opened.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Io`] when the last chunk cannot be written.
    pub fn finish(self) -> Result<RemoteOriginal<W>> {
        let Self {
            facts,
            committed,
            ciphertext_hash,
            read,
            decryptor,
            state,
            receipted,
        } = self;
        if ciphertext_hash.finalize() != committed {
            tracing::warn!(
                asset_id = %facts.asset_id,
                bytes = read,
                "open-remote: the streamed ciphertext does not hash to the manifest's content address"
            );
            if receipted {
                return Ok(disagreement(facts.asset_id, committed));
            }
            return Ok(RemoteOriginal::Refused(SyncApplyOutcome::Quarantined(
                QuarantineReason::Rejected(RejectReason::CiphertextHashMismatch),
            )));
        }
        let Some(decryptor) = decryptor else {
            return Ok(RemoteOriginal::Undecryptable { facts, state });
        };
        let opened = match decryptor.finish() {
            Ok(opened) => opened,
            Err(StreamError::Io(error)) => {
                return Err(LifecycleError::Io(format!(
                    "writing the original's plaintext: {error}"
                )));
            }
            Err(refused) => {
                tracing::warn!(asset_id = %facts.asset_id, error = %refused, "open-remote: the original's end does not open");
                let state = Unreadable::of_stream(&refused, AddressCheck::Matches).unwrap_or(state);
                return Ok(RemoteOriginal::Undecryptable { facts, state });
            }
        };
        let (plaintext, digest, written) = opened.into_parts();
        if let Some(sidecar) = &facts.sidecar
            && digest != sidecar.hash
        {
            tracing::warn!(
                asset_id = %facts.asset_id,
                "open-remote: the plaintext digest differs from the signed sidecar's"
            );
            return Ok(RemoteOriginal::DigestMismatch { facts });
        }
        tracing::debug!(
            asset_id = %facts.asset_id,
            ciphertext_bytes = read,
            plaintext_bytes = written,
            "open-remote: original verified and decrypted"
        );
        Ok(RemoteOriginal::Opened { facts, plaintext })
    }
}

/// Takes the original's ciphertext. An error is the plaintext writer's; a chunk that does not
/// authenticate is not one, and is answered by [`OriginalOpening::finish`].
impl<W: Write> Write for OriginalOpening<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.ciphertext_hash.update(buf);
        self.read += buf.len() as u64;
        if let Some(open) = self.decryptor.as_mut() {
            match open.update(buf) {
                Ok(()) => {}
                Err(StreamError::Io(error)) => return Err(error),
                Err(refused) => {
                    tracing::warn!(asset_id = %self.facts.asset_id, error = %refused, "open-remote: the original does not open");
                    self.state = Unreadable::of_stream(&refused, AddressCheck::Matches)
                        .unwrap_or(self.state);
                    self.decryptor = None;
                }
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.decryptor.as_mut() {
            Some(open) => open.flush(),
            None => Ok(()),
        }
    }
}

/// What adopting one applied entry did to the assets this workspace holds
/// ([`Workspace::adopt_remote_head`], [`Workspace::adopt_remote_original`]).
///
/// Adoption never decides whether an entry is true; the chokepoint did. It decides only
/// whether the verified record can become part of a chain this workspace holds without
/// breaking that chain's rules: a chain starts at its `create`
/// ([`ProvenanceChain::append`]), and each later record names the head before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adoption {
    /// A `create` of an asset this workspace did not hold. Its record, sidecar, sealed metadata
    /// blob and original are written under `media/`, its row and user tags indexed, and the
    /// asset is held: the trash verbs, tag edits and uploads work on it, and its next signed
    /// record chains onto the create.
    Adopted,
    /// A record of a held asset that chains onto its head. It is appended; the sidecar and
    /// sealed metadata blob follow it when it binds one, the original when it replaces it, and
    /// the index row is rewritten.
    Advanced,
    /// The held chain already contains this record. Nothing was written.
    AlreadyHeld,
    /// An asset this workspace does not hold, whose record is not its `create`. A chain cannot
    /// start anywhere but at its create, and the feed carries only an asset's latest record, so
    /// the asset stays unheld until its earlier records are fetched and handed to
    /// [`Workspace::adopt_remote_history`]. Nothing was written.
    MissingHistory,
    /// A record that needs the plaintext original — one of an unheld asset, or one that replaces a
    /// held original — applied without it. Nothing was written; adopt it
    /// through [`Workspace::adopt_remote_original`].
    NeedsOriginal,
    /// A record of a held asset that replaced records this device made and no other accepted.
    /// The chain continues from the accepted record, with this device's edits made again on it
    /// and signed: one record more at its head where the accepted sidecar lacked any of them.
    /// Send what follows the accepted record.
    Rebased,
    /// A record of a held asset that this workspace cannot place: there is a gap of records it
    /// has not seen, which [`Workspace::adopt_remote_history`] fills, or the held records it
    /// would replace are not all this device's own edits, deletes and restores, or the original
    /// was replaced. Also a record of an asset whose files here a newer version of Capsule wrote:
    /// they are kept until this app is updated. Nothing was written; the held chain stands.
    Diverged,
}

impl Adoption {
    /// Whether the workspace holds the asset at the entry's record afterwards, so its own index
    /// row and user tags describe the asset and a catalog writer has nothing to add.
    #[must_use]
    pub fn holds(self) -> bool {
        matches!(
            self,
            Self::Adopted | Self::Advanced | Self::AlreadyHeld | Self::Rebased
        )
    }
}

impl Workspace {
    /// [`apply_remote_head`](Self::apply_remote_head), then **adopt** what applied: a record
    /// that chains onto an asset this workspace holds is appended to its chain, with the
    /// sealed metadata it binds, and written under `media/` and indexed, so the asset's next
    /// signed record chains onto the head the server holds.
    ///
    /// A record that needs the original's plaintext (a `create`, or a replace) is not adopted
    /// here: it answers [`Adoption::NeedsOriginal`], and
    /// [`adopt_remote_original`](Self::adopt_remote_original) adopts it. A record that does
    /// not change the original needs none, because the held original is the one it commits to.
    ///
    /// The verdict is exactly [`apply_remote_head`](Self::apply_remote_head)'s, and the
    /// [`Adoption`] is `Some` only for an `Applied` one.
    ///
    /// # Errors
    ///
    /// As [`apply_remote_head`](Self::apply_remote_head), plus the I/O or index failure that
    /// stopped an adoption's write.
    #[tracing::instrument(skip_all, fields(album_id = %entry.album_id))]
    pub fn adopt_remote_head(
        &mut self,
        entry: RemoteHead<'_>,
    ) -> Result<(SyncApplyOutcome, Option<Adoption>)> {
        self.adopt_remote(entry, None)
    }

    /// [`adopt_remote_head`](Self::adopt_remote_head) for an entry whose original's verified
    /// plaintext is the file at `plaintext` — the one an
    /// [`open_remote_original_from`](Self::open_remote_original_from) of the same head answered
    /// [`RemoteOriginal::Opened`] for. This is what adopts a `create`: the asset is held with
    /// that original as its library copy.
    ///
    /// The file is not trusted for being handed over. It is placed only if it hashes to the
    /// digest the entry's signed sidecar commits to, and is copied into `media/` (never
    /// hard-linked), so `plaintext` is left in place for its owner to keep or remove, and
    /// nothing later written to it reaches the library original.
    /// An entry that does not need the original adopts as
    /// [`adopt_remote_head`](Self::adopt_remote_head) would, without reading the file.
    ///
    /// # Errors
    ///
    /// As [`adopt_remote_head`](Self::adopt_remote_head), and
    /// [`LifecycleError::OriginalMismatch`] when the file is not the signed original (nothing of
    /// the asset is written).
    #[tracing::instrument(skip_all, fields(album_id = %entry.album_id, plaintext = %plaintext.display()))]
    pub fn adopt_remote_original(
        &mut self,
        entry: RemoteHead<'_>,
        plaintext: &Path,
    ) -> Result<(SyncApplyOutcome, Option<Adoption>)> {
        self.adopt_remote(entry, Some(plaintext))
    }

    /// [`adopt_remote_original`](Self::adopt_remote_original) for an asset first seen **past its
    /// create**: `history` is every record of its chain before the entry's, oldest first and
    /// starting at its `create`, each the canonical CBOR the server stores (the provenance blob
    /// a record's successor names by `prior_provenance_hash`). This is what adopts an asset
    /// [`adopt_remote_head`](Self::adopt_remote_head) answers [`Adoption::MissingHistory`] for.
    ///
    /// Every record goes through the chokepoint in order, each against the hash of the one
    /// before it and the create against no head, so the chain held is one that verifies from its
    /// start; the entry's record is then applied against the last of them, whatever
    /// [`RemoteHead::local_chain_head`] says. A superseded record's content-integrity step is
    /// checked against the ciphertext it commits to itself: the original it named may have been
    /// replaced since, and the original held is the entry's, which the entry's own check binds.
    ///
    /// A superseded record's sealed metadata is not on the server any more (a newer blob
    /// replaced it and the collector reclaimed it), so the sidecar is opened from the entry's
    /// `metadata_blob`, the asset's live one: bound to the entry's record when it binds one, and
    /// otherwise to the newest record of `history` that does. The original at `plaintext` is
    /// placed only if it hashes to that sidecar's digest.
    ///
    /// The verdict returned is the first one that is not `Applied`, in chain order: a record of
    /// `history` that does not verify, a record naming another asset, or a live metadata blob
    /// that does not bind, refuses the whole adoption and writes nothing. An empty `history`
    /// adopts as [`adopt_remote_original`](Self::adopt_remote_original) would.
    ///
    /// So does an entry of an asset this workspace already holds, checked against
    /// [`RemoteHead::local_chain_head`]. Only where that answers [`Adoption::Diverged`] is the
    /// history read, for the records between the newest one held here and the entry's: they
    /// advance the held chain, and this device's own records past that point are made again on
    /// the entry's ([`Adoption::Rebased`]).
    ///
    /// # Errors
    ///
    /// As [`adopt_remote_original`](Self::adopt_remote_original).
    pub fn adopt_remote_history(
        &mut self,
        entry: RemoteHead<'_>,
        history: &[Vec<u8>],
        plaintext: &Path,
    ) -> Result<(SyncApplyOutcome, Option<Adoption>)> {
        self.adopt_history(entry, history, Some(plaintext))
    }

    /// [`adopt_remote_history`](Self::adopt_remote_history) before anything of the original is
    /// fetched. A record that needs an original this library does not have answers
    /// [`Adoption::NeedsOriginal`], with nothing written, once every other check has passed. Fetch
    /// the original then and adopt it through that verb.
    ///
    /// # Errors
    ///
    /// As [`adopt_remote_head`](Self::adopt_remote_head).
    pub fn adopt_remote_history_head(
        &mut self,
        entry: RemoteHead<'_>,
        history: &[Vec<u8>],
    ) -> Result<(SyncApplyOutcome, Option<Adoption>)> {
        self.adopt_history(entry, history, None)
    }

    /// The head to verify a fetched entry against ([`RemoteHead::local_chain_head`]), where
    /// `history`, the records before `record`, decides it: the last of them, for an asset this
    /// workspace does not hold, and for one it holds when `record` follows that one. `None` where the
    /// chain held here decides it, and for a `create`.
    #[must_use]
    pub fn head_of_history(
        &self,
        record: &ProvenanceRecord,
        history: &[Vec<u8>],
    ) -> Option<Hash32> {
        let last = hash_bytes(history.last()?);
        let core = &record.manifest.core;
        let held = self.assets.contains_key(&core.file_id);
        (!held || core.kept_prior() == Some(last)).then_some(last)
    }

    #[tracing::instrument(skip_all, fields(album_id = %entry.album_id, records = history.len(), with_original = plaintext.is_some()))]
    fn adopt_history(
        &mut self,
        entry: RemoteHead<'_>,
        history: &[Vec<u8>],
        plaintext: Option<&Path>,
    ) -> Result<(SyncApplyOutcome, Option<Adoption>)> {
        let decoded = ProvenanceRecord::decode(entry.manifest_cbor);
        // Kept as they are, whatever the history says: `adopt_remote` answers that.
        let kept = decoded
            .as_ref()
            .is_ok_and(|record| self.keeps_newer_files(&record.manifest.core.file_id));
        if history.is_empty() || kept {
            return self.adopt_remote(entry, plaintext);
        }
        // An asset held here already has a chain, so the entry is adopted onto it as
        // `adopt_remote_original` adopts it, against the caller's `local_chain_head`. A history
        // record that would not verify cannot refuse an advance that verb applies. Bytes that do
        // not decode fall through to the checks below, which refuse them.
        if let Ok(record) = decoded
            && self.assets.contains_key(&record.manifest.core.file_id)
        {
            tracing::info!(
                asset_id = %record.manifest.core.file_id,
                records = history.len(),
                "sync-adopt: the asset is held already; adopting the entry onto the held chain"
            );
            return match self.adopt_remote(entry, plaintext)? {
                (SyncApplyOutcome::Applied(facts), Some(Adoption::Diverged)) => {
                    self.adopt_remote_gap(entry, facts, record, history)
                }
                answered => Ok(answered),
            };
        }
        // The superseded records, in order, each against the one before it.
        let mut records = Vec::with_capacity(history.len() + 1);
        let mut head = None;
        for (position, bytes) in history.iter().enumerate() {
            let record = match self.check_record(entry.album_id, bytes, None, head)? {
                Ok(record) => record,
                Err(refused) => {
                    tracing::warn!(
                        position,
                        ?refused,
                        "sync-adopt: a record of the fetched history did not verify; nothing adopted"
                    );
                    return Ok((refused, None));
                }
            };
            head = Some(record.record_hash());
            records.push(record);
        }
        let entry = RemoteHead {
            local_chain_head: head,
            ..entry
        };
        let outcome = self.apply_remote_head(entry)?;
        let SyncApplyOutcome::Applied(facts) = &outcome else {
            return Ok((outcome, None));
        };
        let Ok(record) = ProvenanceRecord::decode(entry.manifest_cbor) else {
            return Ok((outcome, None));
        };
        // A chain is one asset's. A record of another asset's history linked in by hash is a
        // splice, however well each record verifies on its own.
        if let Some(stray) = records.iter().find(|r| r.asset_id != facts.asset_id) {
            tracing::warn!(
                asset_id = %facts.asset_id,
                stray = %stray.asset_id,
                "sync-adopt: the fetched history names another asset; nothing adopted"
            );
            return Ok((
                SyncApplyOutcome::Quarantined(QuarantineReason::MalformedManifest(format!(
                    "the history of asset {} holds a record of asset {}",
                    facts.asset_id, stray.asset_id
                ))),
                None,
            ));
        }
        records.push(record);
        let chain = match ProvenanceChain::of(records) {
            Ok(chain) => chain,
            Err(error) => {
                tracing::warn!(asset_id = %facts.asset_id, %error, "sync-adopt: the fetched records are no chain; nothing adopted");
                return Ok((
                    SyncApplyOutcome::Quarantined(QuarantineReason::MalformedManifest(format!(
                        "the history of asset {}: {error}",
                        facts.asset_id
                    ))),
                    None,
                ));
            }
        };
        let records = chain.records();
        let (position, sidecar) = if let Some(sidecar) = facts.sidecar.clone() {
            (records.len() - 1, sidecar)
        } else {
            // A create binds a metadata blob, so a verified history always holds one.
            let Some((position, binding)) = records
                .iter()
                .enumerate()
                .rev()
                .find(|(_, r)| r.manifest.core.action.binds_metadata_blob())
            else {
                return Err(LifecycleError::RestoredMetadata(format!(
                    "asset {}: a verified history binds no metadata blob",
                    facts.asset_id
                )));
            };
            match self.open_sidecar(&entry.album_id, &binding.manifest.core, entry.metadata_blob)? {
                Ok(sidecar) => (position, sidecar),
                Err(refused) => {
                    tracing::warn!(
                        asset_id = %facts.asset_id,
                        ?refused,
                        "sync-adopt: the live metadata blob does not bind to the newest record that binds one"
                    );
                    return Ok((refused, None));
                }
            }
        };
        let depth = chain.depth_of(position).unwrap_or(0);
        if let Some(refused) = too_deep(&sidecar, depth) {
            return Ok((refused, None));
        }
        // Another entry of the photo may hold the same original already.
        let sibling = self.entry_original(&sidecar.hash);
        let Some(plaintext) = plaintext.or(sibling.as_deref()) else {
            tracing::debug!(asset_id = %facts.asset_id, "sync-adopt: a fetched history needs its original");
            return Ok((outcome, Some(Adoption::NeedsOriginal)));
        };
        let records = records.len();
        let adoption = self.hold_adopted(chain, facts, sidecar, entry.metadata_blob, plaintext)?;
        self.settle_adopted(&facts.asset_id)?;
        tracing::info!(
            asset_id = %facts.asset_id,
            action = ?facts.action,
            records,
            ?adoption,
            "sync-adopt: an asset first seen past its create adopted from its fetched history"
        );
        Ok((outcome, Some(adoption)))
    }

    fn adopt_remote(
        &mut self,
        entry: RemoteHead<'_>,
        plaintext: Option<&Path>,
    ) -> Result<(SyncApplyOutcome, Option<Adoption>)> {
        let outcome = self.apply_remote_head(entry)?;
        let SyncApplyOutcome::Applied(facts) = &outcome else {
            return Ok((outcome, None));
        };
        // The apply decoded these exact bytes a moment ago, so this cannot fail; answered as
        // "nothing adopted" rather than unwrapped all the same.
        let Ok(record) = ProvenanceRecord::decode(entry.manifest_cbor) else {
            return Ok((outcome, None));
        };
        let holds_record = |asset: &AssetState| {
            asset
                .chain
                .records()
                .iter()
                .any(|held| held.record_hash() == facts.provenance_head)
        };
        let adoption = if self.keeps_newer_files(&facts.asset_id)
            && !self.assets.get(&facts.asset_id).is_some_and(holds_record)
        {
            tracing::warn!(asset_id = %facts.asset_id, "sync-adopt: a newer version wrote this asset's files; they are kept and nothing is adopted over them");
            Adoption::Diverged
        } else if self.assets.contains_key(&facts.asset_id) {
            self.advance_held(record, facts, entry.metadata_blob, plaintext)?
        } else {
            self.adopt_unheld(record, facts, entry.metadata_blob, plaintext)?
        };
        // Also of one held already: the write that brought it may have been cut before this.
        self.admit_if_late(&facts.asset_id)?;
        self.settle_adopted(&facts.asset_id)?;
        tracing::info!(
            asset_id = %facts.asset_id,
            action = ?facts.action,
            ?adoption,
            "sync-adopt: applied entry adopted"
        );
        Ok((outcome, Some(adoption)))
    }

    /// Hold an asset from its verified `create`: the record, sidecar and sealed blob the entry
    /// carried, and the original at `plaintext`.
    fn adopt_unheld(
        &mut self,
        record: ProvenanceRecord,
        facts: &RemoteAssetFacts,
        metadata_blob: &[u8],
        plaintext: Option<&Path>,
    ) -> Result<Adoption> {
        if record.manifest.core.action != Action::Create {
            tracing::info!(
                asset_id = %facts.asset_id,
                action = ?facts.action,
                "sync-adopt: an unheld asset's record is not its create; its earlier records are not here"
            );
            return Ok(Adoption::MissingHistory);
        }
        // Another entry of the photo may hold the same original already.
        let sibling = facts
            .sidecar
            .as_ref()
            .and_then(|sidecar| self.entry_original(&sidecar.hash));
        let Some(plaintext) = plaintext.or(sibling.as_deref()) else {
            tracing::debug!(asset_id = %facts.asset_id, "sync-adopt: a create needs its original");
            return Ok(Adoption::NeedsOriginal);
        };
        // A create binds a metadata blob, so the apply opened and verified its sidecar.
        let Some(sidecar) = facts.sidecar.clone() else {
            return Err(LifecycleError::RestoredMetadata(format!(
                "asset {}: an applied create carries no sidecar",
                facts.asset_id
            )));
        };
        let mut chain = ProvenanceChain::new();
        chain
            .append(record)
            .map_err(|e| LifecycleError::Cbor(format!("adopted chain: {e}")))?;
        self.hold_adopted(chain, facts, sidecar, metadata_blob, plaintext)
    }

    /// Hold a newly adopted asset: `chain` from its create, the verified `sidecar` and the
    /// sealed `metadata_blob` it was opened from, and the original at `plaintext`.
    fn hold_adopted(
        &mut self,
        chain: ProvenanceChain,
        facts: &RemoteAssetFacts,
        sidecar: SidecarV1,
        metadata_blob: &[u8],
        plaintext: &Path,
    ) -> Result<Adoption> {
        // Filed under the sidecar's capture time, as a reopen reads it back
        // (`restore_one_asset` step 3) and as a restore files a new asset.
        let capture_utc = sidecar
            .capture_timestamp
            .parse::<CaptureTime>()
            .or_else(|_| facts.timestamp.parse::<CaptureTime>())
            .map_or(0, |time| time.order().as_second());
        let stack = sidecar
            .stack_membership
            .get()
            .and_then(|membership| membership.as_ref().map(StackPlacement::from_membership));
        let mut asset = AssetState {
            asset_id: facts.asset_id,
            album_id: facts.album_id,
            ext: extension_for(&sidecar.content_type).to_owned(),
            capture_utc,
            chain,
            sidecar,
            metadata_blob: metadata_blob.to_vec(),
            stack,
        };
        let bytes = self.place_adopted_original(&mut asset, plaintext)?;
        self.write_signed_artifacts(&asset)?;
        self.index_asset_with_original(
            &asset,
            usize::try_from(bytes).unwrap_or(usize::MAX),
            self.owner_once_fetched(&asset),
        )?;
        let asset_id = asset.asset_id;
        self.assets.insert(asset_id, asset);
        self.admit_if_late(&asset_id)?;
        Ok(Adoption::Adopted)
    }

    /// The library original of a newly adopted asset, placed from `plaintext`. An original the
    /// library already holds under the asset's name — one an app placed before the workspace
    /// adopted synced assets — is kept when it is the signed original, under its own extension,
    /// and removed when it is not.
    fn place_adopted_original(&self, asset: &mut AssetState, plaintext: &Path) -> Result<u64> {
        let dir = media_dir(&self.root, asset.capture_utc);
        if let Some(found) = signed_original_extension(&dir, &asset.sidecar) {
            let held = media_file_path(&self.root, asset.capture_utc, asset.asset_id, &found);
            let (digest, len) = std::fs::File::open(&held)
                .map_err(|e| LifecycleError::Io(format!("open {}: {e}", held.display())))
                .and_then(hash_ciphertext_from)?;
            if digest == asset.sidecar.hash {
                tracing::debug!(asset_id = %asset.asset_id, ext = %found, "sync-adopt: keeping the signed original already in the library");
                asset.ext = found;
                return Ok(len);
            }
            tracing::warn!(asset_id = %asset.asset_id, ext = %found, "sync-adopt: removing a file under the asset's name that is not its signed original");
            std::fs::remove_file(&held)
                .map_err(|e| LifecycleError::Io(format!("remove {}: {e}", held.display())))?;
        }
        self.place_original_from(asset, plaintext, asset.sidecar.hash)
    }

    /// Append a verified record onto the held chain it extends.
    fn advance_held(
        &mut self,
        record: ProvenanceRecord,
        facts: &RemoteAssetFacts,
        metadata_blob: &[u8],
        plaintext: Option<&Path>,
    ) -> Result<Adoption> {
        let asset_id = facts.asset_id;
        let held = &self.assets[&asset_id];
        if held
            .chain
            .records()
            .iter()
            .any(|held| held.record_hash() == facts.provenance_head)
        {
            tracing::debug!(%asset_id, "sync-adopt: the held chain already contains the record");
            return Ok(Adoption::AlreadyHeld);
        }
        let follows = held
            .chain
            .head()
            .is_some_and(|head| record.manifest.core.follows(&head));
        if !follows {
            return self.rebase_held(vec![record], facts, metadata_blob);
        }
        let mut chain = held.chain.clone();
        if let Err(error) = chain.append(record) {
            tracing::warn!(%asset_id, %error, "sync-adopt: the record may not follow the held chain, which stands");
            return Ok(Adoption::Diverged);
        }
        let held_ciphertext = held
            .chain
            .records()
            .last()
            .expect("provenance chain is never empty")
            .manifest
            .core
            .ciphertext_hash;
        let replaces_original = facts.ciphertext_hash != held_ciphertext;
        if replaces_original && plaintext.is_none() {
            tracing::debug!(%asset_id, "sync-adopt: the record replaces the original; it needs the new one");
            return Ok(Adoption::NeedsOriginal);
        }
        let binds = facts.action.binds_metadata_blob();
        // A replaced original is placed before anything of the asset changes, so an original
        // that is not the signed one leaves the held asset exactly as it was. It keeps the held
        // original's name: its shard and extension.
        let mut superseded = None;
        let placed = match plaintext.filter(|_| replaces_original) {
            Some(plaintext) => {
                superseded = self.hold_superseded(held)?;
                let expected = facts.sidecar.as_ref().map_or(held.sidecar.hash, |s| s.hash);
                Some(
                    self.replace_original_from(held, plaintext, expected)
                        .inspect_err(|_| self.restore_superseded())?,
                )
            }
            None => None,
        };
        // The record's sealed metadata replaces the held one, so the blob the create binds is
        // kept first, as a local edit keeps it: an upload of the create needs those bytes.
        if binds {
            self.keep_create_metadata_blob(&asset_id)
                .inspect_err(|_| self.restore_superseded())?;
        }
        let mut asset = self.assets[&asset_id].clone();
        if let Some(sidecar) = facts.sidecar.as_ref().filter(|_| binds) {
            asset.sidecar = sidecar.clone();
            asset.metadata_blob = metadata_blob.to_vec();
            if let Some(membership) = asset.sidecar.stack_membership.get() {
                asset.stack = membership.as_ref().map(StackPlacement::from_membership);
            }
        }
        asset.chain = chain;
        let fetched = self.original_is_fetched(&asset_id);
        if let Err(error) = self.commit_adopted(vec![asset]) {
            self.restore_superseded();
            return Err(error);
        }
        if let Some(bytes) = placed {
            self.index_original_representation(
                &self.assets[&asset_id],
                usize::try_from(bytes).unwrap_or(usize::MAX),
                self.owner_once_fetched(&self.assets[&asset_id]),
            )?;
        }
        if let Some(superseded) = &superseded {
            self.settle_replaced(superseded, fetched)?;
        }
        Ok(Adoption::Advanced)
    }
}

/// A writer that hashes and counts what passes through it to `inner`.
struct DigestWriter<W> {
    inner: W,
    hasher: Sha256Hasher,
    written: u64,
}

impl<W> DigestWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256Hasher::new(),
            written: 0,
        }
    }

    /// Count and hash bytes the inner writer already holds, without writing them.
    fn skip(&mut self, held: &[u8]) {
        self.hasher.update(held);
        self.written += held.len() as u64;
    }

    /// The inner writer, the SHA-256 of everything written, and its length.
    fn into_parts(self) -> (W, Hash32, u64) {
        (self.inner, self.hasher.finalize(), self.written)
    }
}

impl<W: Write> Write for DigestWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// How [`Workspace::open_remote_original`] (`P` = `Vec<u8>`) or
/// [`Workspace::open_remote_original_from`] (`P` = the caller's writer) resolved.
#[derive(Debug, Clone, PartialEq)]
pub enum RemoteOriginal<P = Vec<u8>> {
    /// Verified end to end and decrypted; when the head carries a sidecar, the plaintext hashes
    /// to its signed digest.
    Opened {
        /// The verified facts of the entry.
        facts: Box<RemoteAssetFacts>,
        /// The original's bytes, or the writer they were streamed into.
        plaintext: P,
    },
    /// The entry did not apply (held pending or quarantined), or the ciphertext streamed to
    /// [`Workspace::open_remote_original_from`] is not the one its head named
    /// ([`RejectReason::CiphertextHashMismatch`]). Nothing decrypted is to be kept.
    Refused(SyncApplyOutcome),
    /// The entry applied and the bytes are the ones it names, but they do not open.
    Undecryptable {
        /// The verified facts of the entry.
        facts: Box<RemoteAssetFacts>,
        /// Why, which decides what can be done about it.
        state: Unreadable,
    },
    /// The bytes are not the ones the head names, and a custody receipt this library holds says
    /// the server did hold those. Keep the bytes and report it: either the server lies, or two
    /// files share an address. Nothing was decrypted.
    AddressDisagreement {
        /// The asset.
        asset_id: Uuid,
        /// The address the head and the receipt name.
        expected: Hash32,
    },
    /// The ciphertext opened, but the plaintext does not hash to the signed sidecar's digest.
    DigestMismatch {
        /// The verified facts of the entry.
        facts: Box<RemoteAssetFacts>,
    },
}

#[cfg(test)]
pub(super) mod tests;
