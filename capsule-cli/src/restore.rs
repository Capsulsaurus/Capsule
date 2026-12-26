//! `capsule restore`: download originals from the server and verify them byte for byte.
//!
//! The network legs are the SDK's: the feed comes from [`crate::remote::restore`]'s fresh drain,
//! and every blob rides [`RangedFetcher`] over whatever [`BlobSource`] the caller hands in
//! ([`capsule_sdk::fetch::HttpBlobSource`] in production, a mock in tests). Verification is the
//! library's: [`Workspace::begin_remote_original`] runs each entry through the
//! `verify_asset` chokepoint before its original is fetched, decrypts the original under this library's album keys and checks
//! the plaintext against the signed sidecar's digest. What this module owns is the orchestration
//! between them, and the three properties a restore needs on top:
//!
//! - **One pass, in bounded memory.** The original's ciphertext is hashed and decrypted as it
//!   arrives ([`RangedFetcher::fetch_rest_into`]) and only its plaintext touches the disk, in a
//!   staging file. No ciphertext is stored and read again, and whatever the original's size a
//!   restore holds a few STREAM chunks of it.
//! - **Resume without re-fetching.** The staging file under `OUT/.capsule-restore/` is named by
//!   the asset and the ciphertext's address, so a later run finds what this one left. It cuts the file back to
//!   whole chunks, seals them again under the original's own key, which gives back the exact
//!   ciphertext they came from, and asks the server only for the bytes after it. The content
//!   address is still checked over every byte, so a prefix is trusted only once the whole blob
//!   verifies; one that turns out wrong is dropped and the original fetched from its first byte.
//! - **Atomic writes.** Only once the library has verified an original end to end is its staging
//!   file flushed to disk and renamed into `OUT`. A file named for the asset in `OUT` is therefore always a
//!   complete, verified original, and a run that finds one skips the asset without fetching
//!   anything.
//!
//! One asset's failure is that asset's: it is recorded with its reason and the run moves on.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek as _, SeekFrom, Write};
use std::path::{Path, PathBuf};

use capsule_core::content_type::extension_for;
use capsule_core::crypto::encryption::{Unreadable, held_plaintext};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::AlbumStoreError;
use capsule_core::crypto::provenance::ProvenanceRecord;
use capsule_core::crypto::verify_asset::PendingReason;
use capsule_library::library::LibraryError;
/// The staging directory under the output directory: originals not yet complete.
pub use capsule_library::lifecycle::FETCH_STAGING_DIR as STAGING_DIR;
use capsule_library::lifecycle::{
    LifecycleError, OriginalOpening, QuarantineReason, RemoteAssetFacts, RemoteHead,
    RemoteOriginal, SyncApplyOutcome, Workspace, fetch_staging_name,
};
use capsule_sdk::fetch::{BlobSource, FetchError, HeldPrefix, RangedFetcher};
use capsule_sdk::net::{ConnectionClass, StallConfig, SystemClock, TokioSleeper};
use capsule_sdk::sync::{ChangeKind, FeedEntry};
use indexmap::IndexMap;
use serde::Serialize;
use tracing::instrument;
use uuid::Uuid;

/// The largest `Range` window a restore asks for (4 MiB): the most a cut-off run re-fetches.
pub const RESTORE_RANGE_WINDOW: u64 = 4 * 1024 * 1024;

/// What a restore covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreScope {
    /// Every live asset the feed lists.
    Library,
    /// Every live asset of one album.
    Album(Uuid),
    /// One asset.
    Asset(Uuid),
}

impl RestoreScope {
    fn covers(self, album: Uuid, asset: Uuid) -> bool {
        match self {
            Self::Library => true,
            Self::Album(id) => id == album,
            Self::Asset(id) => id == asset,
        }
    }
}

/// How a `capsule restore` run is configured.
#[derive(Debug, Clone)]
pub struct RestoreOptions {
    /// What to restore.
    pub scope: RestoreScope,
    /// The directory the originals are written to.
    pub out: PathBuf,
    /// The connection class the ranged fetch sizes its windows for.
    pub connection: ConnectionClass,
    /// The largest `Range` window to ask for, normally [`RESTORE_RANGE_WINDOW`]. A class with a
    /// smaller window of its own (`adverse`) keeps it.
    pub range_window: u64,
}

/// Where one asset ended up after a restore run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetRestoreStatus {
    /// Fetched, verified, decrypted and written.
    Restored,
    /// A file named for the asset was already in the output directory; nothing was fetched.
    AlreadyPresent,
    /// The asset was not restored; `error` says why.
    Failed,
}

/// Why an asset failed, in the shape `--json` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssetRestoreFailure {
    /// A stable name for where the asset stopped: `no_original`, `awaiting_original`,
    /// `malformed_feed`, `fetch`, `keys_unavailable`, `quarantined`, `undecryptable`,
    /// `address_disagreement`, `digest_mismatch`, `workspace`, `write` or `local_storage`.
    pub kind: &'static str,
    /// What the blob that did not open is, when that is what stopped the asset: `corrupt`,
    /// `unsupported`, `bad_structure`, `key_not_held`, `wrong_key` or `sealed_bad`.
    pub state: Option<Unreadable>,
    /// The server's stable `error.*` code, when it supplied one.
    pub code: Option<String>,
    /// The English detail.
    pub message: String,
    /// Whether the connection, the sign-in or this device's disk is at fault, and so the next
    /// asset would fail too.
    #[serde(skip)]
    pub for_now: bool,
    /// Whether the server says that it does not have what was asked for, and never will.
    #[serde(skip)]
    pub gone: bool,
}

impl AssetRestoreFailure {
    pub(crate) fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            state: None,
            code: None,
            message: message.into(),
            for_now: false,
            gone: false,
        }
    }

    fn for_now(mut self) -> Self {
        self.for_now = true;
        self
    }

    pub(crate) fn fetch(what: &str, error: &FetchError) -> Self {
        Self {
            // No failure: the original is on another device and comes later.
            kind: if matches!(error, FetchError::PendingUpload) {
                "awaiting_original"
            } else {
                "fetch"
            },
            state: matches!(error, FetchError::IntegrityFailed { .. })
                .then_some(Unreadable::Corrupt),
            code: error.error_code().map(str::to_owned),
            message: format!("fetching the {what} failed: {error}"),
            for_now: matches!(
                error,
                FetchError::Transient(_)
                    | FetchError::Exhausted(_)
                    | FetchError::Unauthenticated { .. }
                    | FetchError::Rejected { status: 429, .. }
            ),
            gone: error.is_permanent(),
        }
    }

    fn unreadable(mut self, state: Option<Unreadable>) -> Self {
        self.state = state;
        self
    }

    /// The server signed a receipt for an address and serves other bytes under it.
    fn address_disagreement(expected: &Hash32) -> Self {
        Self::new(
            "address_disagreement",
            format!(
                "the bytes served for {} are not the ones its custody receipt names",
                expected.to_hex()
            ),
        )
    }
}

/// Fetch the original of `remote`, a head of `asset` that verifies, into `workspace`'s fetch
/// directory, going on from what an earlier fetch of it left there. The caller takes the file into
/// the library and removes it.
///
/// # Errors
///
/// Why it was not fetched, as a restore says it.
pub(crate) async fn fetch_original<B: BlobSource + Sync>(
    workspace: &Workspace,
    source: &B,
    fetcher: &RangedFetcher,
    asset: Uuid,
    remote: RemoteHead<'_>,
    size: u64,
) -> Result<PathBuf, AssetRestoreFailure> {
    let out = workspace.fetch_dir();
    let staging = out.join(STAGING_DIR);
    std::fs::create_dir_all(&staging).map_err(|error| write_failure(&error))?;
    let run = AssetRestore {
        workspace,
        source,
        fetcher,
        staging: &staging,
        out: &out,
        flush: &File::sync_all,
    };
    let mut outcome = AssetRestoreOutcome::new(remote.album_id, asset);
    let path = run.fetch(asset, remote, size, &mut outcome).await?;
    tracing::info!(
        %asset,
        fetched_bytes = outcome.fetched_bytes,
        resumed_bytes = outcome.resumed_bytes,
        "restore: an original fetched for the library"
    );
    Ok(path)
}

/// The window every blob request asks for. Never open-ended.
fn bounded_window(connection: ConnectionClass, window: u64) -> u64 {
    let window = window.max(1);
    connection
        .range_window()
        .map_or(window, |class| class.min(window))
}

/// The fetcher originals are downloaded with. Each request asks for `window` bytes, or for fewer
/// where `connection` has a smaller window.
pub(crate) fn fetcher(connection: ConnectionClass, window: u64) -> RangedFetcher {
    let window = bounded_window(connection, window);
    RangedFetcher::from_parts(
        connection,
        StallConfig::default(),
        Some(window),
        TokioSleeper,
        SystemClock::new(),
    )
}

/// What a restore run did for one asset — one line of the `--json` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssetRestoreOutcome {
    /// The asset id.
    pub asset_id: String,
    /// The album the feed lists it in.
    pub album_id: String,
    /// Where the asset ended up.
    pub status: AssetRestoreStatus,
    /// The original's path, for a restored or already present asset.
    pub path: Option<String>,
    /// Ciphertext bytes requested from the server this run.
    pub fetched_bytes: u64,
    /// Ciphertext bytes a part file from an earlier run supplied instead.
    pub resumed_bytes: u64,
    /// Why the asset failed, for a [`AssetRestoreStatus::Failed`] asset only.
    pub error: Option<AssetRestoreFailure>,
}

impl AssetRestoreOutcome {
    /// `asset` of `album`, before anything of it is fetched.
    fn new(album: Uuid, asset: Uuid) -> Self {
        Self {
            asset_id: asset.to_string(),
            album_id: album.to_string(),
            status: AssetRestoreStatus::Restored,
            path: None,
            fetched_bytes: 0,
            resumed_bytes: 0,
            error: None,
        }
    }
}

/// The outcome of a `capsule restore` run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RestoreSummary {
    /// Live assets in scope.
    pub assets: usize,
    /// Assets restored this run.
    pub restored: usize,
    /// Assets whose original was already in the output directory.
    pub already_present: usize,
    /// Assets that were not restored; each is in `outcomes` with its error.
    pub failed: usize,
    /// Assets in scope whose head is a deletion, which a restore leaves out.
    pub skipped_deleted: usize,
    /// Assets in scope that this device purged, whose head is not yet the purge's `delete`. A
    /// restore leaves them out as it leaves a deleted head out: the purge's tombstone means
    /// they are never brought back.
    pub skipped_purged: usize,
    /// Ciphertext bytes requested from the server.
    pub fetched_bytes: u64,
    /// Ciphertext bytes served from part files left by an earlier run.
    pub resumed_bytes: u64,
    /// The output directory.
    pub out: String,
    /// One entry per live asset in scope, in feed order.
    pub outcomes: Vec<AssetRestoreOutcome>,
}

impl RestoreSummary {
    /// The assets that were not restored.
    pub fn failures(&self) -> impl Iterator<Item = &AssetRestoreOutcome> {
        self.outcomes
            .iter()
            .filter(|outcome| outcome.status == AssetRestoreStatus::Failed)
    }

    fn record(&mut self, outcome: AssetRestoreOutcome) {
        self.fetched_bytes += outcome.fetched_bytes;
        self.resumed_bytes += outcome.resumed_bytes;
        match outcome.status {
            AssetRestoreStatus::Restored => self.restored += 1,
            AssetRestoreStatus::AlreadyPresent => self.already_present += 1,
            AssetRestoreStatus::Failed => self.failed += 1,
        }
        self.outcomes.push(outcome);
    }
}

/// The summary line after a restore. English inline, as every CLI line is going to be.
#[must_use]
pub fn summary_line(summary: &RestoreSummary) -> String {
    format!(
        "Restored {} of {} assets to {} ({} already present, {} failed, {} deleted skipped, {} purged skipped).",
        summary.restored,
        summary.assets,
        summary.out,
        summary.already_present,
        summary.failed,
        summary.skipped_deleted,
        summary.skipped_purged
    )
}

/// One failed asset, as the line the human output prints for it.
#[must_use]
pub fn failure_line(outcome: &AssetRestoreOutcome) -> String {
    let detail = outcome
        .error
        .as_ref()
        .map_or("no detail", |error| error.message.as_str());
    format!("asset {} failed: {detail}", outcome.asset_id)
}

/// Why a finished run exits non-zero, or `None` when every asset in scope is in place.
#[must_use]
pub fn failed_run_reason(summary: &RestoreSummary) -> Option<String> {
    (summary.failed > 0).then(|| {
        format!(
            "{} of {} assets were not restored",
            summary.failed, summary.assets
        )
    })
}

/// One asset's current head, as the feed last described it.
struct Head {
    album: Uuid,
    asset: Uuid,
    entry: FeedEntry,
}

/// The heads in scope, one per asset, in the order the feed first named each asset.
///
/// The feed carries every change, so an asset appears once per change; the last entry for an
/// asset is its head. An entry whose ids are not UUIDs names nothing this client can restore
/// into and is dropped with a warning.
fn heads_in_scope(entries: Vec<FeedEntry>, scope: RestoreScope) -> Vec<Head> {
    let mut heads: IndexMap<Uuid, Head> = IndexMap::new();
    for entry in entries {
        let parse = |bytes: &[u8]| {
            std::str::from_utf8(bytes)
                .ok()
                .and_then(|text| Uuid::parse_str(text).ok())
        };
        let (Some(album), Some(asset)) = (parse(&entry.album_id), parse(&entry.asset_id)) else {
            tracing::warn!(
                album = %String::from_utf8_lossy(&entry.album_id),
                asset = %String::from_utf8_lossy(&entry.asset_id),
                "restore: a feed entry's ids are not UUIDs; skipped"
            );
            continue;
        };
        if scope.covers(album, asset) {
            heads.insert(
                asset,
                Head {
                    album,
                    asset,
                    entry,
                },
            );
        }
    }
    heads.into_values().collect()
}

/// Restore every asset `entries` holds in `options.scope` into `options.out`.
///
/// `entries` is a drain of the sync feed; `source` serves blobs by content address.
///
/// # Errors
///
/// Only when the output or staging directory cannot be created. Everything that goes wrong for
/// one asset is recorded in its outcome.
#[instrument(skip_all, fields(out = %options.out.display(), scope = ?options.scope))]
pub async fn restore_entries<B: BlobSource + Sync>(
    workspace: &Workspace,
    source: &B,
    entries: Vec<FeedEntry>,
    options: &RestoreOptions,
) -> std::io::Result<RestoreSummary> {
    let trashed = Trashed::LeftOut;
    restore_entries_on(
        &File::sync_all,
        workspace,
        source,
        entries,
        options,
        trashed,
    )
    .await
}

/// [`restore_entries`], and the original each deleted head names with them: what a library asks
/// for to be whole again, since an asset in trash keeps its original until it is purged.
///
/// # Errors
///
/// As [`restore_entries`].
pub async fn restore_entries_and_trash<B: BlobSource + Sync>(
    workspace: &Workspace,
    source: &B,
    entries: Vec<FeedEntry>,
    options: &RestoreOptions,
) -> std::io::Result<RestoreSummary> {
    let trashed = Trashed::Restored;
    restore_entries_on(
        &File::sync_all,
        workspace,
        source,
        entries,
        options,
        trashed,
    )
    .await
}

/// What a run does with an asset whose head is a deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trashed {
    LeftOut,
    Restored,
}

/// How a staging file is flushed: [`File::sync_all`], or a test's refusing disk.
type Flush<'a> = dyn Fn(&File) -> io::Result<()> + Sync + 'a;

/// [`restore_entries`], flushing each original with `flush`.
async fn restore_entries_on<B: BlobSource + Sync>(
    flush: &Flush<'_>,
    workspace: &Workspace,
    source: &B,
    entries: Vec<FeedEntry>,
    options: &RestoreOptions,
    trashed: Trashed,
) -> std::io::Result<RestoreSummary> {
    let staging = options.out.join(STAGING_DIR);
    std::fs::create_dir_all(&staging)?;
    let present = present_stems(&options.out)?;
    let fetcher = fetcher(options.connection, options.range_window);
    let mut summary = RestoreSummary {
        out: options.out.display().to_string(),
        ..Default::default()
    };

    for head in heads_in_scope(entries, options.scope) {
        if head.entry.kind == ChangeKind::Deleted && trashed == Trashed::LeftOut {
            tracing::debug!(asset = %head.asset, "restore: the head is a deletion; skipped");
            summary.skipped_deleted += 1;
            continue;
        }
        if workspace.purge_record(&head.asset).is_some() {
            tracing::debug!(asset = %head.asset, "restore: this device purged the asset; skipped");
            summary.skipped_purged += 1;
            continue;
        }
        summary.assets += 1;
        let mut outcome = AssetRestoreOutcome::new(head.album, head.asset);
        if let Some(existing) = present.iter().find(|(stem, _)| *stem == head.asset) {
            tracing::info!(asset = %head.asset, path = %existing.1.display(), "restore: already present");
            outcome.status = AssetRestoreStatus::AlreadyPresent;
            outcome.path = Some(existing.1.display().to_string());
            summary.record(outcome);
            continue;
        }
        let run = AssetRestore {
            workspace,
            source,
            fetcher: &fetcher,
            staging: &staging,
            out: &options.out,
            flush,
        };
        match run.restore(&head, &mut outcome).await {
            Ok(path) => {
                tracing::info!(asset = %head.asset, path = %path.display(), "restore: original restored");
                outcome.path = Some(path.display().to_string());
            }
            Err(failure) => {
                tracing::warn!(
                    asset = %head.asset,
                    kind = failure.kind,
                    error = %failure.message,
                    "restore: asset failed; continuing with the next"
                );
                outcome.status = AssetRestoreStatus::Failed;
                outcome.error = Some(failure);
            }
        }
        summary.record(outcome);
    }
    tracing::info!(
        assets = summary.assets,
        restored = summary.restored,
        already_present = summary.already_present,
        failed = summary.failed,
        skipped_deleted = summary.skipped_deleted,
        skipped_purged = summary.skipped_purged,
        fetched_bytes = summary.fetched_bytes,
        resumed_bytes = summary.resumed_bytes,
        "restore complete"
    );
    Ok(summary)
}

/// The files directly in `out` whose stem is an asset id — originals an earlier run wrote.
fn present_stems(out: &Path) -> std::io::Result<Vec<(Uuid, PathBuf)>> {
    let mut present = Vec::new();
    for entry in std::fs::read_dir(out)? {
        let path = entry?.path();
        if !path.is_file() {
            continue;
        }
        if let Some(id) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| Uuid::parse_str(stem).ok())
        {
            present.push((id, path));
        }
    }
    Ok(present)
}

/// Everything restoring one asset borrows from the run.
struct AssetRestore<'a, B> {
    workspace: &'a Workspace,
    source: &'a B,
    fetcher: &'a RangedFetcher,
    staging: &'a Path,
    out: &'a Path,
    flush: &'a Flush<'a>,
}

impl<B: BlobSource + Sync> AssetRestore<'_, B> {
    /// Fetch, verify, decrypt and write one asset, returning the path written.
    async fn restore(
        &self,
        head: &Head,
        outcome: &mut AssetRestoreOutcome,
    ) -> Result<PathBuf, AssetRestoreFailure> {
        let entry = &head.entry;
        let Some(original) = entry.blobs.original.as_ref() else {
            return Err(AssetRestoreFailure::new(
                "no_original",
                "the feed lists no original for this asset",
            ));
        };
        if !entry.original_held {
            return Err(AssetRestoreFailure::new(
                "awaiting_original",
                "the server does not hold the original yet; push it from the device that has it",
            ));
        }

        // The address names a file on this machine, so it must be one: a feed that hands over
        // anything but a SHA-256 in lowercase hex never reaches a path.
        let hash = original.ciphertext_hash.as_str();
        let address = is_content_address(hash)
            .then(|| Hash32::from_hex(hash).ok())
            .flatten()
            .ok_or_else(|| {
                AssetRestoreFailure::new(
                    "malformed_feed",
                    format!(
                        "the feed names the original by {hash:?}, which is not a content address"
                    ),
                )
            })?;

        let metadata = self.fetch_metadata(entry).await?;
        // A restore verifies the head the feed serves against the chain position it names: this
        // client holds no earlier record of the asset to place it after. Its signatures, its
        // signer's directory membership and the bytes it commits to are still all checked.
        let local_chain_head = ProvenanceRecord::decode(&entry.manifest_cbor)
            .ok()
            .and_then(|record| record.prior_provenance_hash);
        let remote = RemoteHead {
            album_id: head.album,
            manifest_cbor: &entry.manifest_cbor,
            metadata_blob: &metadata,
            original_ciphertext_hash: address,
            local_chain_head,
        };
        self.fetch(head.asset, remote, original.size, outcome).await
    }

    /// Fetch the original of `remote`, `size` bytes of ciphertext, and write it under its asset's
    /// name, returning the path written.
    async fn fetch(
        &self,
        asset: Uuid,
        remote: RemoteHead<'_>,
        size: u64,
        outcome: &mut AssetRestoreOutcome,
    ) -> Result<PathBuf, AssetRestoreFailure> {
        let hash = remote.original_ciphertext_hash.to_hex();
        let hash = hash.as_str();
        let staged = self.staging.join(fetch_staging_name(&asset, hash));
        let mut restarted = false;
        loop {
            // Boxed: the attempt holds the whole fetch, which every caller up to the CLI's
            // dispatch would otherwise carry inline.
            match Box::pin(self.open_original(asset, remote, hash, size, &staged, outcome)).await? {
                Attempt::Opened { facts, file } => {
                    let ext = facts
                        .sidecar
                        .as_ref()
                        .map_or("bin", |sidecar| extension_for(&sidecar.content_type));
                    let target = self.out.join(format!("{asset}.{ext}"));
                    match commit_staged(file, &staged, &target, self.flush) {
                        Ok(()) => return Ok(target),
                        // The staging file is whole, or cut at its last whole chunk by the next
                        // run: a full disk or a refused rename costs no second download.
                        Err(error) if !is_failed_flush(&error) => {
                            return Err(write_failure(&error));
                        }
                        Err(error) if restarted => {
                            discard_staged(&staged);
                            return Err(storage_fault(&error));
                        }
                        Err(error) => {
                            tracing::warn!(%asset, %error, "restore: the original could not be flushed; starting it over once");
                        }
                    }
                }
                Attempt::StartOver(failure) if restarted => {
                    discard_staged(&staged);
                    return Err(failure);
                }
                Attempt::StartOver(failure) => {
                    tracing::warn!(%asset, error = %failure.message, "restore: starting the original over once");
                }
            }
            discard_staged(&staged);
            restarted = true;
        }
    }

    /// Fetch the original into `staged`, decrypting as it arrives and going on from whatever an
    /// earlier run left there.
    async fn open_original(
        &self,
        asset: Uuid,
        remote: RemoteHead<'_>,
        hash: &str,
        size: u64,
        staged: &Path,
        outcome: &mut AssetRestoreOutcome,
    ) -> Result<Attempt, AssetRestoreFailure> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(staged)
            .map_err(|error| write_failure(&error))?;
        let left = file
            .metadata()
            .map_err(|error| write_failure(&error))?
            .len();
        let begun = self
            .workspace
            .begin_remote_original(remote, StagedOriginal::new(file, self.flush))
            .map_err(|error| lifecycle_failure(&error));
        let mut opening = match begun {
            Ok(Ok(opening)) => opening,
            Ok(Err(verdict)) => {
                discard_staged(staged);
                return Err(not_opened(verdict));
            }
            Err(failure) => {
                discard_staged(staged);
                return Err(failure);
            }
        };
        let held = held_plaintext(left, size);
        let prefix = take_up(&mut opening, staged, held).map_err(|error| write_failure(&error))?;
        if !prefix.is_empty() {
            tracing::info!(
                hash,
                resumed_from = prefix.len(),
                "restore: resuming the original from its staging file"
            );
        }
        outcome.resumed_bytes = prefix.len();
        let resumed = !prefix.is_empty();
        let mut sink = Counted {
            inner: &mut opening,
            bytes: 0,
        };
        let fetched = self
            .fetcher
            .fetch_rest_into(self.source, hash, size, prefix, &mut sink)
            .await;
        outcome.fetched_bytes += sink.bytes;
        match fetched {
            Ok(_signals) => {}
            // Bytes that do not hash to their address are no prefix to resume from.
            Err(error @ FetchError::IntegrityFailed { .. }) => {
                let failure = AssetRestoreFailure::fetch("original", &error);
                let address = remote.original_ciphertext_hash;
                if !resumed && self.workspace.holds_receipt_for(&asset, &address) {
                    discard_staged(staged);
                    let failure = AssetRestoreFailure::address_disagreement(&address);
                    return self.keep_disagreeing(hash, size, staged, failure).await;
                }
                return Ok(Attempt::StartOver(failure));
            }
            Err(FetchError::Sink(error)) if is_failed_flush(&error) => {
                return Ok(Attempt::StartOver(storage_fault(&error)));
            }
            Err(FetchError::Sink(error)) => return Err(write_failure(&error)),
            Err(error) => {
                // Nothing to go on from: the original is never coming, or no chunk opened.
                if error.is_permanent() || std::fs::metadata(staged).is_ok_and(|m| m.len() == 0) {
                    discard_staged(staged);
                }
                return Err(AssetRestoreFailure::fetch("original", &error));
            }
        }
        match opening.finish() {
            Ok(RemoteOriginal::Opened { facts, plaintext }) => Ok(Attempt::Opened {
                facts,
                file: plaintext.file,
            }),
            Ok(other) => {
                discard_staged(staged);
                Err(not_opened(other))
            }
            Err(error) => {
                discard_staged(staged);
                Err(lifecycle_failure(&error))
            }
        }
    }

    /// Keep the bytes a server serves under an address its own receipt names, when they do not hash
    /// to it: they are evidence. What arrived was decrypted as it came, so they are asked for once
    /// more, as they are, into a file nothing resumes from. Should the right bytes come this time,
    /// the original is started over.
    async fn keep_disagreeing(
        &self,
        hash: &str,
        size: u64,
        staged: &Path,
        failure: AssetRestoreFailure,
    ) -> Result<Attempt, AssetRestoreFailure> {
        let kept = staged.with_extension("disagrees");
        let mut file = File::create(&kept).map_err(|error| write_failure(&error))?;
        let fetched = self
            .fetcher
            .fetch_into(self.source, hash, size, &mut file)
            .await;
        match fetched {
            Ok(_signals) => {
                discard_staged(&kept);
                Ok(Attempt::StartOver(failure))
            }
            Err(FetchError::IntegrityFailed { .. }) => {
                if let Err(error) = file.sync_all() {
                    tracing::warn!(kept = %kept.display(), %error, "restore: the disagreeing bytes could not be flushed");
                }
                tracing::error!(hash, kept = %kept.display(), "restore: the server serves other bytes than its receipt names; they are kept");
                Err(failure)
            }
            Err(error) => {
                tracing::warn!(hash, %error, "restore: the disagreeing bytes could not be fetched whole");
                Err(failure)
            }
        }
    }

    /// The sealed metadata blob the head commits to, or nothing for a head that binds none. A
    /// deletion binds none: the one its entry names is the asset's last live one.
    async fn fetch_metadata(&self, entry: &FeedEntry) -> Result<Vec<u8>, AssetRestoreFailure> {
        if entry.metadata_blob.is_empty() || entry.kind == ChangeKind::Deleted {
            return Ok(Vec::new());
        }
        let hash = String::from_utf8_lossy(&entry.metadata_blob).into_owned();
        // The feed names the metadata blob by address only, so the fetch is bounded by the most a
        // sealed sidecar may be rather than by a size the server claims.
        let fetched = self
            .fetcher
            .fetch_unsized(self.source, &hash, MAX_METADATA_BLOB_BYTES)
            .await;
        fetched.map_err(|error| AssetRestoreFailure::fetch("metadata blob", &error))
    }
}

/// How one attempt at an original ended, when it did not fail the asset.
enum Attempt {
    /// Verified and decrypted into the staging file, which is not flushed yet.
    Opened {
        facts: Box<RemoteAssetFacts>,
        file: File,
    },
    /// What the staging file held cannot be trusted. The failure stands if starting over from
    /// the first byte ends here again.
    StartOver(AssetRestoreFailure),
}

/// Cut the staging file at `staged` back to its first `held` bytes and take them up again.
fn take_up(
    opening: &mut OriginalOpening<StagedOriginal<'_>>,
    staged: &Path,
    held: u64,
) -> io::Result<HeldPrefix> {
    let file = OpenOptions::new().read(true).write(true).open(staged)?;
    file.set_len(held)?;
    let (len, hasher) = opening.take_held(&file, held)?;
    Ok(HeldPrefix::hashed(len, hasher))
}

/// Plaintext written between two flushes of a staging file: the most a crash costs a resume.
const FLUSH_EVERY: u64 = RESTORE_RANGE_WINDOW;

/// The staging file an original is decrypted into: appended to, and flushed every
/// [`FLUSH_EVERY`] bytes. A flush the disk refuses is reported apart from a write it refuses
/// ([`is_failed_flush`]), because after it nothing says which bytes were saved.
struct StagedOriginal<'a> {
    file: File,
    flush: &'a Flush<'a>,
    unflushed: u64,
}

impl<'a> StagedOriginal<'a> {
    fn new(file: File, flush: &'a Flush<'a>) -> Self {
        Self {
            file,
            flush,
            unflushed: 0,
        }
    }
}

impl Write for StagedOriginal<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // The cut in `take_up` moved the end, so the position is taken from it, not kept.
        self.file.seek(SeekFrom::End(0))?;
        let written = self.file.write(buf)?;
        self.unflushed += written as u64;
        if self.unflushed >= FLUSH_EVERY {
            (self.flush)(&self.file).map_err(failed_flush)?;
            self.unflushed = 0;
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// A flush the disk refused.
#[derive(Debug, thiserror::Error)]
#[error("this device's storage failed to save the original: {0}")]
struct FailedFlush(#[source] io::Error);

/// Mark a refused flush, unless the disk is only full: what was flushed before is then intact.
fn failed_flush(error: io::Error) -> io::Error {
    match error.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => error,
        _ => io::Error::other(FailedFlush(error)),
    }
}

/// Whether `error` is a flush the disk refused.
fn is_failed_flush(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<FailedFlush>)
}

/// Counts the bytes a fetch delivers to `inner`.
struct Counted<'a, W> {
    inner: &'a mut W,
    bytes: u64,
}

impl<W: Write> Write for Counted<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.bytes += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn write_failure(error: &io::Error) -> AssetRestoreFailure {
    AssetRestoreFailure::new("write", error.to_string()).for_now()
}

/// The failure for a disk that refused to flush the original twice, from its [`FailedFlush`].
fn storage_fault(error: &io::Error) -> AssetRestoreFailure {
    AssetRestoreFailure::new("local_storage", error.to_string()).for_now()
}

/// What a failure of the library itself says of the asset. One of its files, of its index or of its
/// keystore is this device's disk, and the next asset would meet it too.
pub(crate) fn lifecycle_failure(error: &LifecycleError) -> AssetRestoreFailure {
    let (kind, disk) = match error {
        LifecycleError::Io(_) => ("write", true),
        LifecycleError::Db(_)
        | LifecycleError::AlbumStore(AlbumStoreError::Io(_))
        | LifecycleError::Library(LibraryError::Io(_) | LibraryError::Db(_)) => ("workspace", true),
        _ => ("workspace", false),
    };
    let failure = AssetRestoreFailure::new(kind, error.to_string());
    if disk { failure.for_now() } else { failure }
}

/// The failure for an original the library did not open.
fn not_opened<W>(verdict: RemoteOriginal<W>) -> AssetRestoreFailure {
    match verdict {
        RemoteOriginal::Refused(verdict) => refusal(&verdict),
        RemoteOriginal::Undecryptable { state, .. } => AssetRestoreFailure::new(
            "undecryptable",
            format!("the original did not open: {state}"),
        )
        .unreadable(Some(state)),
        RemoteOriginal::AddressDisagreement { expected, .. } => {
            AssetRestoreFailure::address_disagreement(&expected)
        }
        RemoteOriginal::DigestMismatch { .. } => AssetRestoreFailure::new(
            "digest_mismatch",
            "the decrypted original does not match the digest its signed metadata records",
        ),
        RemoteOriginal::Opened { .. } => {
            AssetRestoreFailure::new("workspace", "the original opened but was not kept")
        }
    }
}

/// Whether `hash` is a content address: 64 lowercase hex characters.
fn is_content_address(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The failure for an entry the library refused to open.
pub(crate) fn refusal(verdict: &SyncApplyOutcome) -> AssetRestoreFailure {
    match verdict {
        SyncApplyOutcome::Quarantined(QuarantineReason::UnknownAlbum(album)) => {
            AssetRestoreFailure::new(
                "keys_unavailable",
                format!("this library holds no keys for album {album}"),
            )
        }
        SyncApplyOutcome::Pending(PendingReason::NotAdmitted) => AssetRestoreFailure::new(
            "not_admitted",
            "the asset came after its album epoch closed, from a device that is not a live one of \
             this account"
                .to_owned(),
        ),
        SyncApplyOutcome::Pending(reason) => AssetRestoreFailure::new(
            "keys_unavailable",
            format!("the album key for this asset's epoch is not held here ({reason:?})"),
        ),
        SyncApplyOutcome::Quarantined(QuarantineReason::Purged(asset)) => AssetRestoreFailure::new(
            "quarantined",
            format!("this device purged asset {asset}; its tombstone refuses the entry"),
        ),
        SyncApplyOutcome::Quarantined(reason) => AssetRestoreFailure::new(
            "quarantined",
            format!("the asset did not verify: {reason:?}"),
        )
        .unreadable(match reason {
            QuarantineReason::Binding(binding) => binding.unreadable(),
            _ => None,
        }),
        SyncApplyOutcome::Applied(_) => {
            AssetRestoreFailure::new("quarantined", "the asset applied but was not opened")
        }
    }
}

/// The most a restore reads of a metadata blob whose size the feed does not list (16 MiB,
/// the bound of every payload that is sealed whole). A sealed sidecar is a few KiB; the cap only stops a
/// server that keeps answering full windows from growing the buffer without bound.
pub const MAX_METADATA_BLOB_BYTES: u64 = capsule_core::crypto::encryption::MAX_BLOB_LEN as u64;

/// Move a fully written staging file into place as `target`, so that `target` is either absent
/// or complete: flushed to disk, then renamed (`staging` is under `OUT`, on the same filesystem,
/// so the rename is atomic).
///
/// A flush the disk refuses is told apart ([`is_failed_flush`]) from a full disk and from a refused
/// rename, after which the staging file is still good.
fn commit_staged(file: File, staged: &Path, target: &Path, flush: &Flush<'_>) -> io::Result<()> {
    flush(&file).map_err(failed_flush)?;
    drop(file);
    std::fs::rename(staged, target)?;
    // Persist the rename itself. Best effort: not every platform opens a directory for sync.
    if let Some(parent) = target.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Remove a staging file that will not be renamed into place.
fn discard_staged(staged: &Path) {
    match std::fs::remove_file(staged) {
        Ok(()) => {
            tracing::debug!(staged = %staged.display(), "restore: unverified staging file removed");
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(staged = %staged.display(), %error, "restore: staging file could not be removed");
        }
    }
}

#[cfg(test)]
mod tests;
