//! Workspace construction and opening: account create/unlock, device-directory publication,
//! and the injected client / still-encoder seams.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::{fs, io};

use capsule_core::cbor;
use capsule_core::content_type::{extension_for, is_extension_of};
use capsule_core::crypto::CryptoError;
use capsule_core::crypto::hash::{hash_bytes, hash_reader};
use capsule_core::crypto::keys::albumstore::AlbumStore;
use capsule_core::crypto::keys::directory::{DekPublic, DeviceEntry, DirectoryCore};
use capsule_core::crypto::keys::{
    Account, AccountFile, DeviceDirectory, HardwareKeyAgreement, HybridVerifyingKey, Signer,
};
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::provenance::{
    Action, ProvenanceChain, ProvenanceRecord, sealing_manifest,
};
use capsule_core::crypto::pwkdf::UnlockKey;
use capsule_core::domain::CaptureTime;
use capsule_core::import::group::may_be_sidecar;
use capsule_core::metadata::crdt::Counter;
use capsule_core::sidecar::sidecar_v1::{SIDECAR_SCHEMA_V1, SidecarV1};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use uuid::Uuid;
use walkdir::WalkDir;

use super::held_assets::HeldAssets;
use super::newer::{album_of_unread, newer_files, newer_record};
use super::organize::trash::purges_begun;
use super::original_names::OriginalNames;
use super::record_copy::{RecordCopy, Verdict};
use super::record_files::{self, Listed, RecordSet, Records};
use super::seen_albums::SEEN_FILE;
use super::unanchored::UnanchoredShape;
use super::{
    AssetState, LifecycleError, Result, SealedMetadata, StackPlacement, UnanchoredSidecar,
    Workspace, asset_is_deleted, now_rfc3339,
};
use crate::account::{DeviceSignerRecord, HardwareSignerBinding};
use crate::album_store::AlbumStoreFile;
use crate::bounded::read_whole;
use crate::db::AttachedHash;
use crate::import::planner::Unindexed;
use crate::library::derivative_root::DerivativeRoot;
use crate::library::media_name::{NO_ENDING, Record, asset_named, original_ending, original_name};
use crate::utils::paths::write_durable;

/// A device is treated as added far in the past so any import timestamp postdates it.
const DEVICE_ADDED_AT: &str = "2020-01-01T00:00:00Z";

/// The signed device directory's file under `{root}/.library/` (#562).
const DIRECTORY_FILE: &str = "directory.cbor";

/// A request to bind this workspace's **device encryption key** to a per-platform secure element:
/// the P-256 key-agreement element itself plus the alias its key is held under.
///
/// Supplying one makes the DEK's classical half hardware-held for the life of the account — see
/// [`DeviceDek`](capsule_core::crypto::keys::DeviceDek). Omitting it keeps the software X-Wing DEK,
/// which is the design's explicit fallback for hosts with no element, not a degraded mode.
///
/// The alias is used only when the account is **created**; on reopen the alias recorded in the
/// account file wins, so renaming it here can never silently re-bind an existing account to a
/// different hardware key.
#[derive(Clone)]
pub struct HardwareDekBinding {
    /// The secure element performing the P-256 ECDH (Secure Enclave / StrongBox / TPM).
    pub element: Arc<dyn HardwareKeyAgreement>,
    /// The element's alias for this device's key-agreement key.
    pub key_alias: String,
}

impl std::fmt::Debug for HardwareDekBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HardwareDekBinding")
            .field("key_alias", &self.key_alias)
            .finish_non_exhaustive()
    }
}

/// How far past the highest counter read the next one starts when a sidecar did not read.
const UNREAD_COUNTER_GAP: u64 = 1 << 32;

/// Recovers `device`'s `add_id` high-water mark from the signed sidecars an open reads: the maximum
/// `add_id.counter` this device has ever written, across every `AddId`-bearing OR-set of every
/// sidecar under `media/`, whether its asset opens or not (SSoT: [Metadata — Add-id Binding § Counter
/// durability across restarts]).
///
/// The sidecars are taken **without re-verifying their signatures**, for the same reason
/// [`rebuild_index`](crate::library::rebuild_index) does not: these are the device's own
/// local plaintext files, and the value recovered is only ever a *floor* on the next counter.
/// A sidecar that does not read may have carried this
/// device's highest counter. The floor is then raised by [`UNREAD_COUNTER_GAP`], more adds than
/// one library issues, so no counter it could have carried is issued again.
///
/// [Metadata — Add-id Binding § Counter durability across restarts]: https://docs/design/metadata/#add-id-binding
struct IssuedCounters {
    device: Uuid,
    max: Option<u64>,
    scanned: usize,
    skipped: usize,
}

impl IssuedCounters {
    fn of(device: Uuid) -> Self {
        Self {
            device,
            max: None,
            scanned: 0,
            skipped: 0,
        }
    }

    /// Take every `AddId`-bearing OR-set of `sidecar` into account: user and AI tags and each
    /// region's labels. The LWW registers (caption, rating, cull, hidden, stack) stamp
    /// `(ts, device_id)` and issue no `add_id`.
    fn count(&mut self, sidecar: &SidecarV1) {
        self.scanned += 1;
        self.max = self.max.max(sidecar.max_add_counter_for(&self.device));
    }

    /// [`count`](Self::count) the sidecar of an asset that did not open, as it was `read` in `dir`.
    fn count_read(&mut self, dir: &Path, asset_id: &Uuid, read: &io::Result<Vec<u8>>) {
        let decoded = (read.as_ref())
            .map_err(ToString::to_string)
            .and_then(|bytes| SidecarV1::from_canonical_slice(bytes, SIDECAR_SCHEMA_V1));
        match decoded {
            Ok(sidecar) => self.count(&sidecar),
            Err(error) => {
                self.skipped += 1;
                tracing::warn!(dir = %dir.display(), %asset_id, error, "add-id reseed: a sidecar that does not read; skipping");
            }
        }
    }

    /// The highest counter that may have been issued. `None` means the device provably issued
    /// nothing: no sidecar on disk bears its `device_id` in any OR-set, so
    /// [`Counter::reseed_from_max`] may safely reset to zero. Anything else is one past the maximum,
    /// which is what makes the counter monotonic over the `device_id`'s lifetime rather than merely
    /// within one process.
    fn highest(&self) -> Option<u64> {
        let (scanned, skipped) = (self.scanned, self.skipped);
        let highest = if skipped > 0 {
            let past = self.max.unwrap_or(0).saturating_add(UNREAD_COUNTER_GAP);
            tracing::warn!(
                skipped,
                max_issued = past,
                "add-id reseed: unread sidecars; the counter starts past any they could carry"
            );
            Some(past)
        } else {
            self.max
        };
        tracing::debug!(scanned, skipped, max_issued = ?highest, "add-id reseed: complete");
        highest
    }
}

/// The extension of an asset's **original** media file in `dir`, which is named `{uuid}.{ext}` with
/// one dot. Of several, one that is a picture or a video goes before one that is not, which an
/// editor may have written beside it. Where the asset's
/// sidecar is known, [`signed_original_extension`] tells them apart.
pub(super) fn original_extension(dir: &Path, asset_id: &Uuid) -> Option<String> {
    OriginalNames::default().ending(dir, asset_id)
}

/// As [`original_extension`], for an asset whose sidecar is known. Another program can write
/// `{uuid}.xmp` beside an original, or where one was. A file is the original without being read only
/// when it is the only one and has a name an original is filed under: the extension of the name it was
/// imported with, or one of its type's. That name may be an exporter's title, whose extension is
/// another or none, so it alone does not tell. Any other file must have the signed digest.
///
/// Where none has it, a file under such a name is the original, damaged, and is answered so that a
/// check reports it.
pub(super) fn signed_original_extension(dir: &Path, sidecar: &SidecarV1) -> Option<String> {
    signed_extension_among(&OriginalNames::default(), dir, sidecar)
}

/// [`signed_original_extension`], by the `names` that were listed.
fn signed_extension_among(
    names: &OriginalNames,
    dir: &Path,
    sidecar: &SidecarV1,
) -> Option<String> {
    let mut found = names.endings(dir, &sidecar.uuid);
    let imported = sidecar.original_filename.as_deref().map(Path::new);
    let imported = imported.map(original_ending);
    // The recorded name is cleaned, so a source whose own ending the library does not keep can have one
    // there that it would.
    let is_filed = |ext: &String| {
        imported.as_ref() == Some(ext)
            || is_extension_of(&sidecar.content_type, ext)
            || ext == NO_ENDING
    };
    if let [only] = found.as_slice()
        && is_filed(only)
    {
        return Some(only.clone());
    }
    found.sort_by_key(|ext| (!is_filed(ext), imported.as_ref() != Some(ext)));
    let signed = found.iter().find(|ext| {
        let path = dir.join(original_name(&sidecar.uuid, ext));
        let digest = fs::File::open(path).and_then(hash_reader);
        digest.is_ok_and(|digest| digest == sidecar.hash)
    });
    if !found.is_empty() {
        tracing::warn!(asset_id = %sidecar.uuid, files = found.len(), signed = signed.is_some(), "workspace: files under an asset's name that may not be its original");
    }
    signed
        .or_else(|| found.first().filter(|ext| is_filed(ext)))
        .cloned()
}

/// Whether the file at `path`, whose name is that of a write to an original of `asset_id` that did not
/// finish, is that original itself, renamed: it is not in `dir`, beside the asset's records, and the
/// file has its signed size and digest. So is one that cannot be told apart from it.
pub(crate) fn is_lost_original(path: &Path, dir: &Path, asset_id: &Uuid) -> bool {
    if original_extension(dir, asset_id).is_some() {
        return false;
    }
    let sidecar = read_whole(&Record::Sidecar.path_in(dir, asset_id))
        .ok()
        .and_then(|bytes| SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).ok());
    let Some(sidecar) = sidecar else {
        return true;
    };
    let size = fs::metadata(path).map(|meta| meta.len()).ok();
    let signed = read_chain(&Record::Chain.path_in(dir, asset_id)).ok();
    let signed = signed
        .as_ref()
        .and_then(|chain| chain.records().last())
        .map(|head| head.manifest.core.plaintext_size);
    if let (Some(size), Some(signed)) = (size, signed)
        && size != signed
    {
        return false;
    }
    let digest = fs::File::open(path).and_then(hash_reader);
    digest.map_or(true, |digest| digest == sidecar.hash)
}

/// The extension an original that is not here is placed with: the one an import gives a file of the
/// name it was imported with ([`original_ending`]), so that a photo that comes back has the name it
/// had. That name may be an exporter's title, so for a type that has endings of its own it counts only
/// when it is one of those. Otherwise the one of its type.
fn absent_original_extension(sidecar: &SidecarV1) -> String {
    let of_type = extension_for(&sidecar.content_type);
    let imported = sidecar.original_filename.as_deref().map(Path::new);
    imported
        .map(original_ending)
        .filter(|ext| is_extension_of(&sidecar.content_type, ext) || of_type == extension_for(""))
        .unwrap_or_else(|| of_type.to_owned())
}

/// Whether the file at `path` may be one another program wrote about a photo.
pub(super) fn is_foreign(path: &Path) -> bool {
    may_be_sidecar(path)
}

/// The UTC timestamp of the first instant of the `{YYYY}/{YYYY-MM}` bucket `dir` names — a value
/// that provably resolves back to `dir` through [`media_dir`](super::media_dir), used
/// as the fallback when an asset's recorded capture time does not.
pub(super) fn month_dir_timestamp(dir: &Path) -> i64 {
    let parse = || -> Option<i64> {
        let name = dir.file_name()?.to_string_lossy().into_owned();
        let (year, month) = name.split_once('-')?;
        let date = Date::new(year.parse().ok()?, month.parse().ok()?, 1).ok()?;
        Some(
            date.to_zoned_datetime(TimeZone::UTC)
                .ok()?
                .timestamp()
                .as_second(),
        )
    };
    parse().unwrap_or(0)
}

/// Read a `{uuid}.provenance.cbor` file, replayed through `append` so the chain's own link
/// invariants are re-checked rather than assumed.
pub(super) fn read_chain(provenance_path: &Path) -> Result<ProvenanceChain> {
    decode_chain(&fs::read(provenance_path).map_err(|e| LifecycleError::Io(e.to_string()))?)
}

/// [`read_chain`] of the bytes of such a file.
fn decode_chain(bytes: &[u8]) -> Result<ProvenanceChain> {
    let records: Vec<ProvenanceRecord> =
        cbor::from_slice(bytes).map_err(|e| LifecycleError::Cbor(e.to_string()))?;
    let mut chain = ProvenanceChain::new();
    for rec in records {
        chain
            .append(rec)
            .map_err(|e| LifecycleError::Cbor(format!("provenance chain: {e}")))?;
    }
    Ok(chain)
}

/// The kept chain of a purged asset, whose files in `dir` have `records`: a provenance chain that reads whole, is
/// headed by a `delete`, and has neither a sidecar nor an original beside it. `None` for
/// anything else, which is damage (a lost sidecar of a live, restored or trashed asset, a
/// corrupt chain) rather than a purge.
fn purged_chain(
    dir: &Path,
    asset_id: Uuid,
    records: &Records,
    names: &OriginalNames,
) -> Option<ProvenanceChain> {
    if Record::Sidecar.path_in(dir, &asset_id).exists() || names.ending(dir, &asset_id).is_some() {
        return None;
    }
    let chain = decode_chain(records.chain.as_ref().ok()?).ok()?;
    let headed_by_delete = chain.records().last()?.manifest.core.action == Action::Delete;
    headed_by_delete.then_some(chain)
}

/// Where the library at `root` keeps its account: the sealed master key, identity and device keys.
pub(super) fn account_path(root: &Path) -> PathBuf {
    root.join(".library").join("account.cbor")
}

/// Whether something is at `path`. A path that leads through a file is of nothing; one that cannot
/// be looked at is an error, because taking it for absent is how an account is written over.
fn is_there(path: &Path) -> Result<bool> {
    match path.try_exists() {
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => Ok(false),
        found => found.map_err(|e| LifecycleError::Io(format!("{}: {e}", path.display()))),
    }
}

/// The first thing found in the library at `root` that only an account can have made: the album
/// keystore, the device directory, or anything of an album ([`made_in_an_album`]). Anything else
/// there, such as what a file manager leaves, is not.
///
/// The account file is written before every one of them, so an open that was cut short leaves none
/// of them without it.
fn made_by_an_account(root: &Path) -> Result<Option<PathBuf>> {
    for path in [AlbumStore::path(root), Workspace::directory_path(root)] {
        if is_there(&path)? {
            return Ok(Some(path));
        }
    }
    made_in_an_album(root)
}

/// The first thing found in the library at `root` that shows it had an album: the record of the
/// albums it has seen, an album's signed document, or any file of an asset. The keystore is written
/// before every one of them, so an open that was cut short leaves none of them without it.
fn made_in_an_album(root: &Path) -> Result<Option<PathBuf>> {
    let state = root.join(".library");
    let seen = state.join(SEEN_FILE);
    if is_there(&seen)? {
        return Ok(Some(seen));
    }
    let documents = state.join("docs").join("albums");
    if is_there(&documents)? {
        let unread =
            |e: std::io::Error| LifecycleError::Io(format!("{}: {e}", documents.display()));
        for entry in fs::read_dir(&documents).map_err(unread)? {
            let path = entry.map_err(unread)?.path();
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            if Uuid::parse_str(&stem).is_ok() {
                return Ok(Some(path));
            }
        }
    }
    file_of_an_asset(root)
}

/// The first file of an asset found in the library at `root`.
fn file_of_an_asset(root: &Path) -> Result<Option<PathBuf>> {
    let media = root.join("media");
    if !is_there(&media)? {
        return Ok(None);
    }
    for entry in WalkDir::new(&media) {
        // A folder that cannot be read may hold assets, so the library is not taken for unused.
        let entry = entry.map_err(|e| LifecycleError::Io(e.to_string()))?;
        if !entry.file_type().is_dir() && asset_named(entry.path()).is_some() {
            return Ok(Some(entry.into_path()));
        }
    }
    Ok(None)
}

/// The account file at `path`, read and still sealed.
pub(super) fn read_account(path: &Path) -> Result<AccountFile> {
    let bytes = fs::read(path).map_err(|e| LifecycleError::Io(e.to_string()))?;
    cbor::from_slice(&bytes).map_err(|e| LifecycleError::Cbor(e.to_string()))
}

/// The sealed account of the library at `root`, or `None` when it has none yet.
fn account_file(root: &Path) -> Result<Option<AccountFile>> {
    if !Workspace::has_account(root)? {
        return Ok(None);
    }
    read_account(&account_path(root)).map(Some)
}

/// The library at `root` has no account, and this is not what gives it one.
fn no_account(root: &Path) -> LifecycleError {
    LifecycleError::NotFound(format!("the account of the library at {}", root.display()))
}

/// What unlocks the account of a library.
enum Credential<'a> {
    /// Its passphrase, or the one that becomes it where there is no account.
    Passphrase(&'a [u8]),
    /// The key its passphrase made. It makes no account.
    Key(&'a UnlockKey),
}

/// How far an open is, by what takes time where the library is large.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenProgress {
    /// It looks at the files that hold the records of the photos.
    Listing {
        /// How many it has looked at.
        done: usize,
        /// Of how many.
        of: usize,
    },
    /// It reads the records.
    Reading {
        /// Of how many photos it has them.
        done: usize,
        /// Of how many.
        of: usize,
        /// Whether what it reads is kept for the next open. There is no copy on a network file
        /// system, on FAT or exFAT, or where it cannot be written.
        is_kept: bool,
    },
}

/// Of how many assets the files are read before the assets are restored.
const READ_AT_ONCE: usize = 256;

/// What an open has gone through so far of the record files under `media/`.
struct Restoring {
    listed: Listed,
    /// Of all that is done until these are let go, only finishing a purge changes `media/`.
    names: OriginalNames,
    /// The assets whose purge was begun. `None` when that could not be listed.
    purging: Option<HashSet<Uuid>>,
    issued: IssuedCounters,
    restored: usize,
    skipped: usize,
    purged: usize,
}

impl Workspace {
    /// Create a fresh workspace: initialise the library directory and a new account, and
    /// publish a device directory. `passphrase` guards the on-disk account; `tier` sets the
    /// Argon2id cost.
    pub fn create(
        root: &Path,
        passphrase: &[u8],
        tier: capsule_core::crypto::primitives::DeviceTier,
    ) -> Result<Self> {
        Self::create_with_params(root, passphrase, tier.params())
    }

    /// As [`create`](Self::create) but with explicit Argon2id parameters (tests use a fast cost).
    pub fn create_with_params(
        root: &Path,
        passphrase: &[u8],
        params: capsule_core::crypto::primitives::Argon2Params,
    ) -> Result<Self> {
        Self::create_inner(root, passphrase, params, None, None)
    }

    /// As [`create_with_params`](Self::create_with_params) but signs with a caller-supplied
    /// device signer — e.g. a [hardware-backed key](capsule_core::crypto::keys::HardwareBackedSigner)
    /// (Secure Enclave / StrongBox / TPM). The published device directory and every asset
    /// manifest are then signed by `device_signer`, and its public half is what peers trust.
    pub fn create_with_hardware_signer(
        root: &Path,
        passphrase: &[u8],
        params: capsule_core::crypto::primitives::Argon2Params,
        device_signer: Box<dyn Signer>,
    ) -> Result<Self> {
        Self::create_inner(root, passphrase, params, Some(device_signer), None)
    }

    /// As [`create_with_params`](Self::create_with_params) but with the device **signing** key's
    /// classical half enrolled in `binding`'s secure element over ECDSA-P256, composed with the
    /// ML-DSA-65 half derived from `ml_seed`. Unlike
    /// [`create_with_hardware_signer`](Self::create_with_hardware_signer), which signs only for
    /// the session that created the library, this records the binding (alias, sealed `ml_seed`,
    /// published key) beside the account, so
    /// [`open_with_hardware_signer`](Self::open_with_hardware_signer) rebuilds the same key on
    /// every later launch.
    ///
    /// The element is enrolled before anything is written under `root`, so a refusal leaves no
    /// library behind. Nothing falls back to the software key: a caller that accepts software
    /// keys calls [`create_with_params`](Self::create_with_params) itself.
    #[tracing::instrument(skip_all, fields(root = %root.display(), key_alias = %binding.key_alias))]
    pub fn create_with_p256_hardware_signer(
        root: &Path,
        passphrase: &[u8],
        params: capsule_core::crypto::primitives::Argon2Params,
        binding: HardwareSignerBinding,
        ml_seed: &[u8; 32],
    ) -> Result<Self> {
        let account = Account::create(crate::ambient::system_ids());
        let (signer, record) = DeviceSignerRecord::enroll(binding, ml_seed, &account)?;
        let library = crate::library::init::init_library(root, "Capsule")
            .map_err(|e| LifecycleError::Io(format!("init library: {e}")))?;
        // Before the account file: a library whose account exists always has its record, and a
        // record with no account beside it is the leftover the first open removes.
        record.persist(root)?;
        Self::finish_create(
            root,
            library,
            passphrase,
            params,
            account,
            Some(Box::new(signer)),
        )
    }

    /// As [`create_with_params`](Self::create_with_params) but with the device **encryption** key's
    /// classical half generated inside `binding`'s secure element and never leaving it.
    /// The ML-KEM-768 half is software-sealed under the master key as usual, so the account file
    /// round-trips; reopening the library needs the same element back, via
    /// [`open_with_hardware_dek`](Self::open_with_hardware_dek).
    ///
    /// This is the DEK counterpart of
    /// [`create_with_hardware_signer`](Self::create_with_hardware_signer); the two are independent
    /// (an element may back one, the other, or both — see
    /// [`create_with_hardware_keys`](Self::create_with_hardware_keys)).
    pub fn create_with_hardware_dek(
        root: &Path,
        passphrase: &[u8],
        params: capsule_core::crypto::primitives::Argon2Params,
        binding: HardwareDekBinding,
    ) -> Result<Self> {
        Self::create_inner(root, passphrase, params, None, Some(binding))
    }

    /// The general hardware-binding constructor: bind the device signing key, the device
    /// encryption key, both, or neither. `None`/`None` is exactly
    /// [`create_with_params`](Self::create_with_params) — the software fallback the design keeps
    /// for hosts with no secure element.
    pub fn create_with_hardware_keys(
        root: &Path,
        passphrase: &[u8],
        params: capsule_core::crypto::primitives::Argon2Params,
        device_signer: Option<Box<dyn Signer>>,
        dek_binding: Option<HardwareDekBinding>,
    ) -> Result<Self> {
        Self::create_inner(root, passphrase, params, device_signer, dek_binding)
    }

    /// Create a fresh library on a **new device** that opens *as an existing account*: the
    /// recovery path ("bootstrap a new device via passphrase and escrow", design/backup-recovery).
    ///
    /// - `master` is the account master key, e.g. from
    ///   [`recover_master_key`](capsule_core::backup::recover_master_key) over the server escrow;
    /// - `user_id` is the account's id — the **server's** id for a registered account, so the
    ///   directory and every manifest this library authors name the account the server knows;
    /// - `sealed_identity` is the account's user identity key sealed under `master`
    ///   ([`Workspace::sealed_identity`] on a device that has it). The IK is random, not derived
    ///   from the master key, and the server pins it on first publish, so a recovered device
    ///   must carry the same one rather than mint its own.
    ///
    /// The device is new — a fresh `device_id`, software DSK and software DEK — and the default
    /// album id is the account's, since it derives from `master`. Album keys are not here: they
    /// arrive through [`import_backup`](Self::import_backup) or MLS, exactly as on any new device.
    ///
    /// Fails with [`CryptoError::Auth`] (before anything is written under `root`) when
    /// `sealed_identity` was not sealed under `master` — which is also the check that `master`
    /// is this account's key at all.
    ///
    /// The directory this returns lists only the new device, at `directory_version` 1. That is
    /// **not** publishable on an account that already has a directory: the server refuses it as
    /// stale, and accepting it would drop every other device. Before publishing, fetch the
    /// account's signed directory and pass it to
    /// [`extend_account_directory`](Self::extend_account_directory), then publish what that
    /// returns.
    #[tracing::instrument(skip_all, fields(root = %root.display(), user_id = %user_id))]
    pub fn create_from_master(
        root: &Path,
        passphrase: &[u8],
        params: capsule_core::crypto::primitives::Argon2Params,
        master: capsule_core::crypto::keys::MasterKey,
        user_id: Uuid,
        sealed_identity: &[u8],
    ) -> Result<Self> {
        let identity = Account::open_sealed_identity(&master, user_id, sealed_identity).inspect_err(|e| {
            tracing::warn!(error = %e, "workspace create from master: the sealed identity did not open");
        })?;
        let account = Account::from_parts(
            crate::ambient::system_ids(),
            user_id,
            master,
            identity,
            capsule_core::crypto::keys::DeviceDek::Software(
                capsule_core::crypto::keys::DekKeypair::generate(),
            ),
        );
        Self::create_from_account(root, passphrase, params, account)
    }

    /// Create the library of a new device of an existing `account`.
    pub(super) fn create_from_account(
        root: &Path,
        passphrase: &[u8],
        params: capsule_core::crypto::primitives::Argon2Params,
        account: Account,
    ) -> Result<Self> {
        let library = crate::library::init::init_library(root, "Capsule")
            .map_err(|e| LifecycleError::Io(format!("init library: {e}")))?;
        tracing::info!(
            device = %account.device.device_id,
            "workspace create: a new device of an existing account"
        );
        Self::finish_create(root, library, passphrase, params, account, None)
    }

    /// Rebind this library to the account id the **server** assigned at registration.
    ///
    /// A library mints its own `user_id` when it is created; a server mints another when the
    /// account registers, and refuses a device directory or a manifest that names any id but its
    /// own. This adopts the server's id: the account file is rewritten (the sealed identity is
    /// bound to the id, so it is sealed again; the wrapped master key is not, so no passphrase is
    /// needed) and the device directory is
    /// re-signed at the next `directory_version` naming it.
    ///
    /// Refused with [`LifecycleError::AccountRebind`] once the library holds any asset: every
    /// manifest already signed names the old id as `created_by_user`, and rebinding under them
    /// would leave a library whose history contradicts its own account. Binding the same id again
    /// is a no-op.
    #[tracing::instrument(skip_all, fields(from = %self.account.user_id, to = %user_id))]
    pub fn bind_account_id(&mut self, user_id: Uuid) -> Result<()> {
        if self.account.user_id == user_id {
            // An earlier bind may have rewritten the account file and failed to persist the
            // re-signed directory; this retry is what writes it, so the next open restores it
            // rather than re-signing the stale one.
            if Self::persisted_directory_is(&self.root, &self.directory) {
                tracing::debug!("account id already bound; nothing to do");
                return Ok(());
            }
            tracing::info!(
                directory_version = self.directory.core.directory_version,
                "account id already bound; persisting the directory an earlier bind failed to write"
            );
            return self.persist_own_directory(&self.directory);
        }
        if !self.assets.is_empty() {
            tracing::warn!(
                assets = self.assets.len(),
                "account rebind refused: the library already authored assets under its old id"
            );
            return Err(LifecycleError::AccountRebind(format!(
                "{} asset(s) already name {} as created_by_user",
                self.assets.len(),
                self.account.user_id
            )));
        }
        let path = account_path(&self.root);
        let bytes = fs::read(&path).map_err(|e| LifecycleError::Io(e.to_string()))?;
        let mut file: AccountFile =
            cbor::from_slice(&bytes).map_err(|e| LifecycleError::Cbor(e.to_string()))?;
        file.rebind(&self.account, user_id);
        let bytes =
            cbor::to_canonical_vec(&file).map_err(|e| LifecycleError::Cbor(e.to_string()))?;
        // Temp-then-rename: this file is the only local wrapped copy of the master and identity
        // keys, so a crash mid-write must leave the old file intact rather than truncated.
        write_durable(&path, &bytes).map_err(|e| LifecycleError::Io(e.to_string()))?;

        self.account.user_id = user_id;
        let mut core = self.directory.core.clone();
        core.user_id = user_id;
        core.directory_version += 1;
        core.updated_at = now_rfc3339();
        // Adopted in memory before it is persisted, unlike the other directory changes: the
        // account file above already names the new id, so a retry is a no-op and memory must not
        // keep a directory naming the old one. Should this write fail, a retry with the same id
        // writes it; failing that, the next open finds the directory naming the old id, signed
        // by this account's IK, and re-signs it under the new id at the next version, keeping
        // every device it lists (`restore_directory`).
        self.directory = core.sign(&self.account.user_ik);
        tracing::info!(
            directory_version = self.directory.core.directory_version,
            "account rebound to the server-assigned id"
        );
        self.persist_own_directory(&self.directory)
    }

    /// Build this device's directory on the account's **published** one instead of replacing it
    /// (#550): the step a device that joined an existing account — a recovered device from
    /// [`create_from_master`](Self::create_from_master) — takes before it publishes.
    ///
    /// `published` is the account's current signed directory as the server serves it. It is
    /// verified under this workspace's user IK (the one opened from the sealed identity) and must
    /// name this workspace's account; then this device's own entry is appended at
    /// `published.directory_version + 1`, the result is re-signed under the user IK, adopted as
    /// this workspace's directory, and returned for publication. Every device `published` lists
    /// is kept, revoked entries included.
    ///
    /// Returns `Ok(None)` when `published` already lists this device under the signing key it
    /// signs with: the published directory is adopted unchanged and there is nothing to publish.
    /// A recovered device that extends again after publishing lands here. Either way the adopted
    /// directory is persisted, so [`open`](Self::open) restores it.
    ///
    /// Refused, leaving this workspace's directory unchanged, with
    /// [`LifecycleError::UntrustedDirectory`] when `published` does not verify or names another
    /// account, with [`LifecycleError::DirectoryRolledBack`] when it is older than one this library
    /// took before, and with [`LifecycleError::Directory`] when it lists this device's id under
    /// another key (or revoked), lists this device's signing key under another id, or its version
    /// cannot advance.
    #[tracing::instrument(
        skip_all,
        fields(
            user_id = %self.account.user_id,
            device_id = %self.account.device.device_id,
            published_version = published.core.directory_version,
        )
    )]
    pub fn extend_account_directory(
        &mut self,
        published: &DeviceDirectory,
    ) -> Result<Option<DeviceDirectory>> {
        self.note_published_directory(published)?;

        let device_id = self.account.device.device_id;
        let own = self.directory.device(&device_id).cloned().ok_or_else(|| {
            LifecycleError::NotFound(format!("device {device_id} in its own directory"))
        })?;
        if published.device(&device_id).is_some_and(|listed| {
            listed.dsk_public == own.dsk_public && listed.revoked_at.is_none()
        }) {
            self.adopt_directory(published.clone())?;
            tracing::info!(
                directory_version = published.core.directory_version,
                devices = published.core.devices.len(),
                "account directory already lists this device; adopted unchanged"
            );
            return Ok(None);
        }

        let mut core = published.core.clone();
        core.add_device(own, now_rfc3339()).inspect_err(|e| {
            tracing::warn!(error = %e, "account directory refused: this device cannot be appended");
        })?;
        self.adopt_directory(core.sign(&self.account.user_ik))?;
        tracing::info!(
            directory_version = self.directory.core.directory_version,
            devices = self.directory.core.devices.len(),
            "account directory extended with this device"
        );
        Ok(Some(self.directory.clone()))
    }

    /// Judge records by `published`, a signed directory of this account, and store nothing: what a
    /// dry run does in place of [`extend_account_directory`](Self::extend_account_directory).
    /// Returns the directory it stands in for, which the caller puts back the same way, or a later
    /// run would take `published` for stored.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::UntrustedDirectory`] when `published` does not verify or names another
    /// account, and [`LifecycleError::DirectoryRolledBack`] when it is older than one this library
    /// took before. This workspace's directory is then unchanged.
    #[tracing::instrument(skip_all, fields(published_version = published.core.directory_version))]
    pub fn use_account_directory(&mut self, published: DeviceDirectory) -> Result<DeviceDirectory> {
        self.check_published_directory(&published)?;
        tracing::debug!("account directory held in memory; nothing stored");
        Ok(std::mem::replace(&mut self.directory, published))
    }

    /// Refuse a directory this account did not sign, or that is another account's.
    pub(super) fn require_own_directory(&self, published: &DeviceDirectory) -> Result<()> {
        if !published.verify(&self.account.user_ik.verifying_key()) {
            tracing::warn!("account directory refused: it does not verify under the user IK");
            return Err(LifecycleError::UntrustedDirectory(
                "the signature does not verify under this account's user identity key".into(),
            ));
        }
        if published.core.user_id != self.account.user_id {
            tracing::warn!(
                published_user = %published.core.user_id,
                "account directory refused: it names another account"
            );
            return Err(LifecycleError::UntrustedDirectory(format!(
                "it names account {}, not {}",
                published.core.user_id, self.account.user_id
            )));
        }
        Ok(())
    }

    fn create_inner(
        root: &Path,
        passphrase: &[u8],
        params: capsule_core::crypto::primitives::Argon2Params,
        device_signer: Option<Box<dyn Signer>>,
        dek_binding: Option<HardwareDekBinding>,
    ) -> Result<Self> {
        let library = crate::library::init::init_library(root, "Capsule")
            .map_err(|e| LifecycleError::Io(format!("init library: {e}")))?;
        let account = match dek_binding {
            Some(binding) => {
                tracing::info!(
                    key_alias = %binding.key_alias,
                    "workspace create: enrolling the device encryption key's classical half in the \
                     secure element"
                );
                Account::create_with_hardware_dek(
                    crate::ambient::system_ids(),
                    binding.element,
                    binding.key_alias,
                )
                .map_err(|e| {
                    // The element's own reason (unavailable / cancelled / backend) is the only
                    // thing that tells an operator whether to retry, so it is logged before it
                    // is flattened into the `&'static str` the crypto error carries.
                    tracing::error!(error = %e, "workspace create: hardware DEK enrollment failed");
                    CryptoError::Key("hardware DEK enrollment failed")
                })?
            }
            None => Account::create(crate::ambient::system_ids()),
        };
        Self::finish_create(root, library, passphrase, params, account, device_signer)
    }

    /// The tail every `create*` constructor shares once it holds an initialised `library` and an
    /// unlocked `account`: persist the account and an empty album keystore, sign the device
    /// directory, and assemble the workspace.
    fn finish_create(
        root: &Path,
        library: crate::library::Library,
        passphrase: &[u8],
        params: capsule_core::crypto::primitives::Argon2Params,
        account: Account,
        device_signer: Option<Box<dyn Signer>>,
    ) -> Result<Self> {
        let file = account.to_file_with(passphrase, params)?;
        let acct_bytes =
            cbor::to_canonical_vec(&file).map_err(|e| LifecycleError::Cbor(e.to_string()))?;
        write_durable(&account_path(root), &acct_bytes)
            .map_err(|e| LifecycleError::Io(e.to_string()))?;

        // The album keystore exists from day one, even empty, and before anything of an album:
        // `open` takes one that is absent beside an album for lost.
        AlbumStore::new().save(root, &account)?;

        // Default to the account's own software DSK; a hardware signer overrides it.
        let device_signer: Box<dyn Signer> =
            device_signer.unwrap_or_else(|| Box::new(account.device.dsk.clone()));
        let dsk_public = device_signer.verifying_key();
        let directory = Self::build_directory(&account, dsk_public.clone());
        Self::persist_directory(root, &account, &dsk_public, &directory)?;
        // A freshly minted `device_id` over a freshly initialised (provably empty) library has
        // provably issued no `add_id`, so it starts at zero with no sweep — the one case the
        // add-id durability rule licenses a reset. Every *re*-open goes through
        // [`open`](Self::open), which reseeds from the sidecars on disk.
        let records = RecordCopy::open(root, &account.device.device_id);
        let counter = Counter::new(account.device.device_id);
        Ok(Self {
            root: root.to_path_buf(),
            account,
            device_signer: device_signer.into(),
            directory,
            client_version: capsule_core::client_build::core_client_version(),
            counter,
            albums: HashMap::new(),
            authorities: HashMap::new(),
            refused_capabilities: HashMap::new(),
            assets: HeldAssets::default(),
            records: Mutex::new(records),
            group_assertions: HashMap::new(),
            group_versions: HashMap::new(),
            sent: Mutex::default(),
            library,
            argon2_params: params,
            share_links: HashMap::new(),
            upload_links: HashMap::new(),
            inbox: HashMap::new(),
            unanchored: Vec::new(),
            purged: BTreeMap::new(),
            stages: None,
            kept_though_failed: None,
            rows_missing: AtomicBool::new(false),
            rows_refused: Mutex::default(),
            newer: BTreeSet::new(),
            newer_files: BTreeSet::new(),
            newer_unread: BTreeMap::new(),
            stranded: Vec::new(),
            derivatives: DerivativeRoot::of_library(root),
            displaced: BTreeMap::new(),
        })
    }

    /// Set the reporting client identity every manifest and derivative this workspace authors
    /// carries: `client_id` names the product (`capsule-cli`, `capsule-ios`, …) and
    /// `semver` is that client's own version. The build-embedded commit + dirty flag are appended
    /// per the [`client_version` grammar](capsule_core::client_build), so an in-repo app supplies only
    /// its id and version. Without this, a workspace reports the bare-core
    /// `capsule-core/{semver}+{commit}` default.
    #[must_use]
    pub fn with_client_id(mut self, client_id: &str, semver: &str) -> Self {
        self.client_version = capsule_core::client_build::client_version(client_id, semver);
        self
    }

    /// Whether the library at `root` has an account, which its passphrase unlocks. `false` for one
    /// that was made and never used: the first open gives it an account. Reads only, and needs no
    /// passphrase.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::AccountFileMissing`] when there is no account file and the library was
    /// used, [`LifecycleError::AlbumKeysMissing`] when there is no album keystore and there was an
    /// album, and [`LifecycleError::Io`] when that cannot be told.
    pub fn has_account(root: &Path) -> Result<bool> {
        let account = account_path(root);
        if is_there(&account)? {
            let keys = AlbumStore::path(root);
            if !is_there(&keys)?
                && let Some(found) = made_in_an_album(root)?
            {
                tracing::error!(
                    missing = %keys.display(),
                    found = %found.display(),
                    "the library's album keys are missing and it had an album; it is not opened"
                );
                return Err(LifecycleError::AlbumKeysMissing(keys));
            }
            return Ok(true);
        }
        if let Some(found) = made_by_an_account(root)? {
            tracing::error!(
                missing = %account.display(),
                found = %found.display(),
                "the library's account file is missing and the library was used; it is not opened"
            );
            return Err(LifecycleError::AccountFileMissing(account));
        }
        tracing::debug!(root = %root.display(), "the library has no account yet");
        Ok(false)
    }

    /// Open an **existing** library at `root` as a signed workspace, unlocking (or, on first use,
    /// creating + persisting) the account under `passphrase`. `params` sets the Argon2id cost for
    /// a first-time account and the share-link wrap tier.
    ///
    /// This restores the workspace's durable state rather than starting empty:
    ///
    /// - **album keys + authorities** from the sealed [`AlbumStore`], so a reopened library can
    ///   decrypt and keep writing into the albums it already has;
    /// - **every managed asset** from its signed artifacts on disk (chain, sidecar, sealed
    ///   metadata blob), a `warn`-and-skip per asset rather than a failed open;
    /// - **the `add_id` counter**, reseeded past everything this device has ever written;
    /// - **the signed device directory** from `{root}/.library/directory.cbor` (#562), once it
    ///   verifies under the user IK and lists this device live (re-signed under this account's
    ///   id at the next version when it still names the id from before a rebind); otherwise a
    ///   fresh version-1 directory listing only this device, with a `warn` naming why.
    ///
    /// A library that had an album and has no `albums.cbor` is refused with
    /// [`LifecycleError::AlbumKeysMissing`], by every `open*`, before anything is written: new keys
    /// in its place would read nothing that is there.
    ///
    /// A library holding sidecars **no provenance chain anchors** — an interrupted write, a
    /// torn or foreign file, a retired unsigned pre-signed-path record — still opens: those
    /// assets are not restored, but each is reported through
    /// [`unanchored_sidecars`](Self::unanchored_sidecars) with a `warn`, and never touched.
    ///
    /// Still session-scoped by design, and dropped on close: the federation group assertions
    /// (re-delivered by the feed), the pending guest-drop inbox (server-authoritative), and the
    /// issued share/upload link records — see the [`Workspace`] fields for why each is deferred.
    ///
    /// A library that was used and has no account file is refused with
    /// [`LifecycleError::AccountFileMissing`], by every `open*`, before anything is written.
    ///
    /// A library whose device signing key is hardware-bound is refused here; it opens through
    /// [`open_with_hardware_signer`](Self::open_with_hardware_signer).
    pub fn open(
        root: &Path,
        passphrase: &[u8],
        params: capsule_core::crypto::primitives::Argon2Params,
    ) -> Result<Self> {
        Self::open_watched(root, passphrase, params, &mut |_| ())
    }

    /// As [`open`](Self::open), telling `watch` how far it is. The first open of a large library on a
    /// disk that seeks can take most of an hour, and so can one after all its files were copied.
    ///
    /// A process that is stopped meanwhile harms nothing. Where [`OpenProgress::Reading`] says that
    /// what was read is kept, the next open goes on from there.
    pub fn open_watched(
        root: &Path,
        passphrase: &[u8],
        params: capsule_core::crypto::primitives::Argon2Params,
        watch: &mut dyn FnMut(OpenProgress),
    ) -> Result<Self> {
        Self::open_inner(
            root,
            Credential::Passphrase(passphrase),
            params,
            None,
            None,
            watch,
        )
    }

    /// As [`open`](Self::open), re-attaching the secure element that holds this device's
    /// hardware-bound DEK. Required for a library created by
    /// [`create_with_hardware_dek`](Self::create_with_hardware_dek): its DEK's classical half is
    /// non-exportable, so plain [`open`](Self::open) refuses it rather than degrading to software.
    ///
    /// Safe to call for a software-DEK library too — the binding recorded in the account file
    /// decides, and a software account simply ignores the element. On a **first** open of an
    /// empty library (no account yet) the fresh account is created hardware-bound under
    /// `binding.key_alias`.
    pub fn open_with_hardware_dek(
        root: &Path,
        passphrase: &[u8],
        params: capsule_core::crypto::primitives::Argon2Params,
        binding: HardwareDekBinding,
    ) -> Result<Self> {
        Self::open_inner(
            root,
            Credential::Passphrase(passphrase),
            params,
            Some(binding),
            None,
            &mut |_| (),
        )
    }

    /// As [`open`](Self::open), re-attaching the secure element that holds this device's
    /// hardware-bound **signing** key. Required for a library created by
    /// [`create_with_p256_hardware_signer`](Self::create_with_p256_hardware_signer): the element
    /// is asked for the key under the alias the library recorded, the ML-DSA-65 half is rebuilt
    /// from its sealed seed, and the result must be the key this device published. Plain
    /// [`open`](Self::open) refuses such a library rather than signing with the software key,
    /// which would change the key the device directory publishes.
    ///
    /// The recorded binding decides, never the caller: a library with no record (every library
    /// created with the software key, including those from before this binding existed) opens
    /// on its software key and ignores the element. On a **first** open of an empty library (no
    /// account yet) the fresh account's signing key is enrolled in the element under
    /// `binding.key_alias` with a freshly drawn ML-DSA-65 seed.
    ///
    /// Refused with [`CryptoError::Key`] when the element does not hold the recorded key (it was
    /// removed, or the element is unavailable) or holds another key under that alias; the element
    /// is never asked to mint a replacement.
    #[tracing::instrument(skip_all, fields(root = %root.display()))]
    pub fn open_with_hardware_signer(
        root: &Path,
        passphrase: &[u8],
        params: capsule_core::crypto::primitives::Argon2Params,
        binding: HardwareSignerBinding,
    ) -> Result<Self> {
        Self::open_inner(
            root,
            Credential::Passphrase(passphrase),
            params,
            None,
            Some(binding),
            &mut |_| (),
        )
    }

    /// [`open_watched`](Self::open_watched) with the key [`unlock_key`](Self::unlock_key) returned, for
    /// a computer that remembers the library. It makes no account: a library that has none is refused
    /// before anything is written.
    ///
    /// # Errors
    ///
    /// Those of [`open`](Self::open). A key that was not made for this account file is
    /// [`CryptoError::Auth`], as a wrong passphrase is.
    pub fn open_with_key(
        root: &Path,
        key: &UnlockKey,
        params: Argon2Params,
        watch: &mut dyn FnMut(OpenProgress),
    ) -> Result<Self> {
        Self::open_inner(root, Credential::Key(key), params, None, None, watch)
    }

    /// The key that opens the library at `root` in place of `passphrase`
    /// ([`open_with_key`](Self::open_with_key)). Reads only.
    ///
    /// # Errors
    ///
    /// [`CryptoError::Auth`] when `passphrase` is not the library's, and [`LifecycleError::NotFound`]
    /// when it has none yet.
    pub fn unlock_key(root: &Path, passphrase: &[u8]) -> Result<UnlockKey> {
        let file = account_file(root)?.ok_or_else(|| no_account(root))?;
        Ok(file.unlock_key(passphrase)?)
    }

    /// Whether `key` is what [`unlock_key`](Self::unlock_key) returns for the library at `root` now.
    /// Reads only, and takes no time.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] when the library has no account, and what keeps its account file
    /// from being read.
    pub fn key_fits(root: &Path, key: &UnlockKey) -> Result<bool> {
        let file = account_file(root)?.ok_or_else(|| no_account(root))?;
        match file.unlock_with_key(key) {
            Ok(_) => Ok(true),
            Err(CryptoError::Auth(_)) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// The id a computer remembers the library at `root` by: the one of its device, which is made with
    /// the library and stays when it is moved, is copied, gets new keys or is bound to a server's
    /// account. `None` for a library without an account. Reads only, and needs no passphrase.
    ///
    /// # Errors
    ///
    /// Those of [`has_account`](Self::has_account), and an account file that cannot be read.
    pub fn library_id(root: &Path) -> Result<Option<Uuid>> {
        Ok(account_file(root)?.map(|file| file.device_id))
    }

    fn open_inner(
        root: &Path,
        credential: Credential<'_>,
        params: Argon2Params,
        dek_binding: Option<HardwareDekBinding>,
        signer_binding: Option<HardwareSignerBinding>,
        watch: &mut dyn FnMut(OpenProgress),
    ) -> Result<Self> {
        Self::open_there(root, credential, params, dek_binding, signer_binding, watch)
            .map_err(|error| error.or_of_the_volume(root))
    }

    fn open_there(
        root: &Path,
        credential: Credential<'_>,
        params: Argon2Params,
        dek_binding: Option<HardwareDekBinding>,
        signer_binding: Option<HardwareSignerBinding>,
        watch: &mut dyn FnMut(OpenProgress),
    ) -> Result<Self> {
        // Before anything that writes, so that a library whose account file comes back is as it was.
        if !Self::has_account(root)? && matches!(credential, Credential::Key(_)) {
            return Err(no_account(root));
        }
        let library = crate::library::open_library(root)?;
        // Before anything reads an asset. A record that cannot be settled does not close the
        // library: it is read as it stands, and no asset is rewritten until the record is.
        match super::commit::settle(root) {
            Ok(0) => {}
            Ok(undone) => tracing::warn!(undone, "workspace open: interrupted edits were undone"),
            Err(error) => tracing::error!(
                %error,
                "workspace open: an interrupted edit could not be undone; edits are refused until it is"
            ),
        }
        // An original that a cut import renamed in goes back where it was, before the assets are read
        // and before the record that says where that is is closed.
        let mut unfinished = super::relocate::put_back_unfinished(root);
        let account_path = account_path(root);
        let (account, device_signer) = if account_path.exists() {
            let file = read_account(&account_path)?;
            let account = match credential {
                Credential::Passphrase(passphrase) => {
                    file.unlock_with_element(passphrase, dek_binding.map(|b| b.element))?
                }
                Credential::Key(key) => file.unlock_with_key(key)?,
            };
            let device_signer = Self::reopen_device_signer(root, &account, signer_binding)?;
            (account, device_signer)
        } else {
            let Credential::Passphrase(passphrase) = credential else {
                return Err(no_account(root));
            };
            let account = match dek_binding {
                Some(binding) => Account::create_with_hardware_dek(
                    crate::ambient::system_ids(),
                    binding.element,
                    binding.key_alias,
                )
                .map_err(|e| {
                    tracing::error!(error = %e, "workspace open: hardware DEK enrollment failed");
                    CryptoError::Key("hardware DEK enrollment failed")
                })?,
                None => Account::create(crate::ambient::system_ids()),
            };
            // Any record here was left by a creation that stopped before its account file was
            // written; it is sealed under a master key nothing holds, so it is replaced or
            // removed, and always before the account file is written.
            let device_signer: Box<dyn Signer> = if let Some(binding) = signer_binding {
                let ml_seed = capsule_core::crypto::rng::random_array::<32>();
                let (signer, record) = DeviceSignerRecord::enroll(binding, &ml_seed, &account)?;
                record.persist(root)?;
                Box::new(signer)
            } else {
                DeviceSignerRecord::remove_stale(root)?;
                Box::new(account.device.dsk.clone())
            };
            let file = account.to_file_with(passphrase, params)?;
            let acct_bytes =
                cbor::to_canonical_vec(&file).map_err(|e| LifecycleError::Cbor(e.to_string()))?;
            write_durable(&account_path, &acct_bytes)
                .map_err(|e| LifecycleError::Io(e.to_string()))?;
            // First use of this library: seed an empty album keystore alongside the account.
            AlbumStore::new().save(root, &account)?;
            (account, device_signer)
        };

        let dsk_public = device_signer.verifying_key();
        let built = Self::build_directory(&account, dsk_public.clone());
        // #562: the directory this device last signed — cross-signed devices, a rebound id, an
        // extension of the account's published one — survives the close.
        let directory = Self::restore_directory(root, &account, &dsk_public, built);
        let user_id = account.user_id;
        // `restore_assets` reseeds it, before anything can add.
        let counter = Counter::new(account.device.device_id);
        let mut ws = Self {
            root: root.to_path_buf(),
            account,
            device_signer: device_signer.into(),
            directory,
            client_version: capsule_core::client_build::core_client_version(),
            counter,
            albums: HashMap::new(),
            authorities: HashMap::new(),
            refused_capabilities: HashMap::new(),
            assets: HeldAssets::default(),
            records: Mutex::default(),
            group_assertions: HashMap::new(),
            group_versions: HashMap::new(),
            sent: Mutex::default(),
            library,
            argon2_params: params,
            share_links: HashMap::new(),
            upload_links: HashMap::new(),
            inbox: HashMap::new(),
            unanchored: Vec::new(),
            purged: BTreeMap::new(),
            stages: None,
            kept_though_failed: None,
            rows_missing: AtomicBool::new(false),
            rows_refused: Mutex::default(),
            newer: BTreeSet::new(),
            newer_files: BTreeSet::new(),
            newer_unread: BTreeMap::new(),
            stranded: std::mem::take(&mut unfinished.stranded),
            derivatives: DerivativeRoot::of_library(root),
            displaced: BTreeMap::new(),
        };
        // Album keys, authorities, and every managed asset come back from disk here.
        // Without this the reopened workspace would hold an unlocked account and nothing else.
        ws.restore_durable_state(watch)?;
        // After the restore, which is what knows every bundle on disk: index the ones an
        // interrupted import left without a catalog row.
        ws.restore_superseded();
        ws.forget_chainless(&mut unfinished);
        ws.reconcile_index();
        ws.reconcile_edits();
        ws.reconcile_stacks();
        ws.reconcile_locations();
        ws.reconcile_search();
        // Which runs have to stay open is not known where the records could not be listed.
        if let Some(unfinished) = &unfinished.runs {
            crate::import::record::settle(root, unfinished, |id| {
                ws.assets.get(id).map(|a| a.sidecar.hash)
            });
        }
        tracing::info!(
            user_id = %user_id,
            albums = ws.albums.len(),
            assets = ws.assets.len(),
            "workspace opened"
        );
        Ok(ws)
    }

    /// The signer an existing account reopens with: the hardware key its record describes,
    /// re-attached through `binding`'s element, or the account's software DSK when the library
    /// has no record. A recorded library opened without an element is refused, never moved onto
    /// the software key.
    fn reopen_device_signer(
        root: &Path,
        account: &Account,
        binding: Option<HardwareSignerBinding>,
    ) -> Result<Box<dyn Signer>> {
        let Some(record) = DeviceSignerRecord::load(root)? else {
            if binding.is_some() {
                tracing::info!(
                    "workspace open: this library signs with its software key; the offered \
                     secure element is not used"
                );
            }
            return Ok(Box::new(account.device.dsk.clone()));
        };
        let Some(binding) = binding else {
            tracing::error!(
                "workspace open: this library's device signing key is hardware-bound and no \
                 secure element was supplied; refusing rather than signing with another key"
            );
            return Err(CryptoError::Key(
                "this library's device signing key is hardware-bound: a HardwareSigner element \
                 is required to open it",
            )
            .into());
        };
        if binding.key_alias != record.key_alias() {
            tracing::warn!(
                offered = %binding.key_alias,
                recorded = %record.key_alias(),
                "workspace open: the offered alias differs from the recorded one; the recorded alias is used"
            );
        }
        Ok(Box::new(record.reattach(account, binding.element)?))
    }

    /// Restore the durable half of the workspace after unlocking the account:
    /// album key material + authorities from `{root}/.library/albums.cbor`, then every managed
    /// asset's in-memory state from the artifacts on disk.
    ///
    /// A library without `albums.cbor` that gets here never had an album
    /// ([`has_account`](Self::has_account)): its first open was cut short before it wrote one.
    #[tracing::instrument(skip_all, fields(root = %self.root.display()))]
    fn restore_durable_state(&mut self, watch: &mut dyn FnMut(OpenProgress)) -> Result<()> {
        // A read failure here — wrong master key, tampered file, unsupported version — is fatal
        // rather than a warn: with zero albums, a subsequent `create_album` would write over it.
        if let Some(store) = AlbumStore::load(&self.root, &self.account)? {
            self.apply_album_store(&store);
        } else {
            tracing::info!("no album keystore yet; an empty one is written before any album");
            AlbumStore::new().save(&self.root, &self.account)?;
        }
        self.restore_assets(watch);
        self.remove_unnamed_fetches();
        Ok(())
    }

    /// Rebuild `self.assets` by walking the signed artifacts under `root/media`.
    ///
    /// The provenance chain is the per-asset anchor: one `{uuid}.provenance.cbor` is one managed
    /// asset, and its head manifest names the owning album. The sidecar, the sealed metadata blob,
    /// and the original bytes are read from its siblings; the queryable index row supplies only
    /// stack placement, which lives nowhere else. The records come from the [copy](RecordCopy) of
    /// those that did not change since it was made, and from their files otherwise.
    ///
    /// The filesystem, not the SQLite index, is the source of truth here for the same
    /// recovery-first reason [`rebuild_index`](crate::library::rebuild_index) exists: an
    /// index can be rebuilt from the signed artifacts, but an artifact the index has forgotten is
    /// gone. A missing or undecodable piece for one asset is a `warn` and a skip — never a failed
    /// open, which would take the whole library down for one bad file.
    fn restore_assets(&mut self, watch: &mut dyn FnMut(OpenProgress)) {
        let device_id = self.account.device.device_id;
        let media = self.root.join("media");
        if !media.exists() {
            tracing::debug!(
                "workspace open: no media directory; there is no asset, and no add-id was issued"
            );
            return;
        }
        let mut pass = Restoring {
            listed: record_files::list(&media, |done, of| {
                watch(OpenProgress::Listing { done, of });
            }),
            names: OriginalNames::default(),
            purging: purges_begun(&self.root),
            issued: IssuedCounters::of(device_id),
            restored: 0,
            skipped: 0,
            purged: 0,
        };
        // The folders of each asset that has a chain in several.
        let mut sets: BTreeMap<Uuid, BTreeSet<PathBuf>> = BTreeMap::new();
        let with_chain: Vec<&RecordSet> = (pass.listed.sets.iter())
            .filter(|set| set.seen.chain.is_there())
            .collect();
        for of_one in with_chain.chunk_by(|a, b| a.asset_id == b.asset_id) {
            if of_one.len() > 1 {
                let folders = of_one
                    .iter()
                    .map(|set| pass.listed.folders[set.folder].clone());
                sets.insert(of_one[0].asset_id, folders.collect());
            }
        }

        let mut copy = RecordCopy::open(&self.root, &device_id);
        let mut left = self.restore_copied(&mut pass, &mut copy, &media, watch);
        let from_copy = pass.listed.sets.len() - left.len();
        // The sidecars no chain anchors. A signed sidecar without one is a write interrupted before its
        // chain landed; anything else is torn, foreign, or a retired unsigned record. None is
        // restorable here — open must not author signed records unasked — so each is recorded and
        // named, never silently dropped.
        let mut unanchored = Vec::new();
        left.sort_unstable_by_key(|at| pass.listed.sets[*at].inode);
        let of = pass.listed.sets.len();
        let mut done = from_copy;
        let is_kept = copy.is_kept();
        watch(OpenProgress::Reading { done, of, is_kept });
        left.retain(|at| {
            let seen = &pass.listed.sets[*at].seen;
            seen.chain.is_there() || seen.sidecar.is_there()
        });
        for some in left.chunks(READ_AT_ONCE) {
            let files: Vec<(&Path, Uuid)> = (some.iter())
                .map(|at| &pass.listed.sets[*at])
                .map(|set| (pass.listed.folders[set.folder].as_path(), set.asset_id))
                .collect();
            for (at, (records, states)) in some.iter().zip(Records::read_all(&files)) {
                let set = &pass.listed.sets[*at];
                let asset_id = set.asset_id;
                let dir = pass.listed.folders[set.folder].clone();
                if set.seen.chain.is_there() {
                    if self.restore_set(&mut pass, *at, &records) {
                        copy.add(&dir, asset_id, states, &records);
                    }
                    continue;
                }
                pass.issued.count_read(&dir, &asset_id, &records.sidecar);
                if !Record::Chain.path_in(&dir, &asset_id).exists() {
                    let path = Record::Sidecar.path_in(&dir, &asset_id);
                    unanchored.push(UnanchoredSidecar::of(path, asset_id, &records.sidecar));
                }
            }
            // A process that is stopped now keeps them for the next open.
            copy.write_out();
            done += some.len();
            let is_kept = copy.is_kept();
            watch(OpenProgress::Reading { done, of, is_kept });
        }
        // In one order, whatever order they were listed in.
        unanchored.sort_by(|a, b| a.path.cmp(&b.path));
        self.unanchored = unanchored;
        if pass.listed.is_whole {
            copy.compact();
        }
        self.records = Mutex::new(copy);
        tracing::info!(
            restored = pass.restored,
            skipped = pass.skipped,
            purged = pass.purged,
            newer = self.newer.len(),
            from_copy,
            "workspace open: assets restored from disk"
        );
        // Without this a reopened library reissues counters from zero and aliases two distinct OR-set
        // adds.
        self.counter.reseed_from_max(pass.issued.highest());
        tracing::info!(
            device = %device_id,
            next_add_counter = self.counter.peek(),
            "workspace open: add-id counter reseeded"
        );
        let names = pass.names;

        // One of a newer schema is a newer version's all the same: nothing may be written over it.
        let newer: Vec<Uuid> = self
            .unanchored
            .iter()
            .filter(|found| {
                matches!(found.shape, UnanchoredShape::SignedWithoutChain { schema } if schema > SIDECAR_SCHEMA_V1)
            })
            .map(|found| found.asset_id)
            .collect();
        for asset_id in newer {
            self.keep_newer(asset_id);
        }
        for found in &self.unanchored {
            if let Some(dir) = found.path.parent() {
                sets.entry(found.asset_id)
                    .or_default()
                    .insert(dir.to_path_buf());
            }
        }
        self.note_other_sets(sets, &names);
        for found in &self.unanchored {
            tracing::warn!(
                sidecar = %found.path.display(),
                asset_id = %found.asset_id,
                shape = ?found.shape,
                "workspace open: sidecar with no provenance chain; the asset is invisible"
            );
        }
        if !self.unanchored.is_empty() {
            tracing::info!(
                unanchored = self.unanchored.len(),
                "workspace open: sidecars with no provenance chain found; left untouched"
            );
        }
    }

    /// Restore what `copy` has of the sets of `pass` and what did not change since. Returns the places
    /// of the others.
    fn restore_copied(
        &mut self,
        pass: &mut Restoring,
        copy: &mut RecordCopy,
        media: &Path,
        watch: &mut dyn FnMut(OpenProgress),
    ) -> Vec<usize> {
        let folders: HashMap<String, usize> = (pass.listed.folders.iter().enumerate())
            .filter_map(|(at, dir)| {
                let folder = dir.strip_prefix(media).ok()?.to_str()?;
                Some((folder.to_owned(), at))
            })
            .collect();
        let mut is_done = vec![false; pass.listed.sets.len()];
        let mut done = 0;
        copy.read(pass.listed.is_whole, |entry| {
            let sets = &pass.listed.sets;
            let at = (folders.get(&entry.folder)).and_then(|folder| {
                sets.binary_search_by_key(&(entry.asset_id, *folder), |set| {
                    (set.asset_id, set.folder)
                })
                .ok()
            });
            let Some(at) = at.filter(|at| !is_done[*at] && sets[*at].is_still(&entry.states))
            else {
                return Verdict::Stale;
            };
            is_done[at] = true;
            done += 1;
            if done % READ_AT_ONCE == 0 {
                watch(OpenProgress::Reading {
                    done,
                    of: is_done.len(),
                    is_kept: true,
                });
            }
            if self.restore_set(pass, at, &entry.into_records()) {
                Verdict::Taken
            } else {
                Verdict::Stale
            }
        });
        (0..is_done.len()).filter(|at| !is_done[*at]).collect()
    }

    /// Restore the asset of the set at `at` of `pass`, whose files have `records`. Returns whether
    /// those files are still there: a purge that was begun is finished here.
    fn restore_set(&mut self, pass: &mut Restoring, at: usize, records: &Records) -> bool {
        let set = &pass.listed.sets[at];
        let (asset_id, has_sidecar) = (set.asset_id, set.seen.sidecar.is_there());
        let dir = &pass.listed.folders[set.folder];
        let path = Record::Chain.path_in(dir, &asset_id);
        if (pass.purging.as_ref()).is_none_or(|purging| purging.contains(&asset_id)) {
            let resumed = self.resume_purge(&path, asset_id);
            if !matches!(resumed, Ok(None)) {
                pass.names.forget();
            }
            match resumed {
                Ok(Some((asset_id, chain))) => {
                    pass.purged += 1;
                    self.purged.insert(asset_id, chain);
                    if has_sidecar {
                        pass.issued.count_read(dir, &asset_id, &records.sidecar);
                    }
                    return false;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(
                    provenance = %path.display(),
                    error = %e,
                    "workspace open: could not finish an interrupted purge; the next open retries"
                ),
            }
        }
        let error = match self.restore_one_asset(dir, asset_id, records, &pass.names) {
            Ok(asset) => {
                pass.restored += 1;
                tracing::trace!(%asset_id, album_id = %asset.album_id, "asset restored");
                if let Some(newer) = newer_record(asset.chain.records()) {
                    tracing::info!(%asset_id, %newer, "workspace open: a newer version wrote this asset; it cannot be edited here");
                    self.keep_newer(asset_id);
                }
                pass.issued.count(&asset.sidecar);
                self.hold_restored(asset, dir, &pass.names);
                return true;
            }
            Err(error) => error,
        };
        if has_sidecar {
            pass.issued.count_read(dir, &asset_id, &records.sidecar);
        }
        // A purge keeps the chain, ends it with a `delete`, and removes the sidecar and
        // the original (`Workspace::purge`): a chain headed by a `delete` with no
        // sidecar beside it is that record, not damage. Anything else falls through to
        // the warning below.
        if let Some(chain) = purged_chain(dir, asset_id, records, &pass.names) {
            pass.purged += 1;
            tracing::trace!(provenance = %path.display(), %asset_id, records = chain.records().len(), restore_error = %error, "workspace open: purged asset; only its provenance chain is kept");
            self.purged.insert(asset_id, chain);
        } else if let Some(newer) = newer_files(dir, &asset_id) {
            tracing::info!(%asset_id, %newer, "workspace open: a newer version wrote this asset; it is kept as it is and cannot be read here");
            self.keep_newer(asset_id);
            let album = album_of_unread(dir, &asset_id);
            self.newer_unread.insert(asset_id, album);
        } else {
            pass.skipped += 1;
            tracing::warn!(
                provenance = %path.display(),
                %error,
                "workspace open: could not restore this asset; skipping it"
            );
        }
        true
    }

    /// Index every restored asset the catalog has no `assets` row for.
    ///
    /// An import makes its bundle durable — original, sidecar, chain, directory fsync — before
    /// it writes index rows, and a bulk import commits those rows once per batch, so a crash in
    /// between leaves bundles this workspace restores but no view can see. This closes that
    /// window on the next open, through the same per-asset path
    /// [`rebuild_index`](crate::library::rebuild_index) uses, plus the device-owned original's
    /// cache row the import would have written
    /// ([`reconcile_originals`](Self::reconcile_originals)).
    ///
    /// Cheap when nothing is missing: one key-only `SELECT uuid FROM assets` compared against
    /// the ids already restored in memory; no file is re-read unless its id is missing. A
    /// failure is a `warn`, never a failed open — the bundles are intact and the next open
    /// retries.
    ///
    /// Returns the assets that had no row. Their search words and place are not written here.
    #[tracing::instrument(skip_all, fields(root = %self.root.display(), restored = self.assets.len()))]
    pub(super) fn reconcile_index(&self) -> Vec<Uuid> {
        let indexed = match self.library.db.asset_ids() {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!(error = %e, "reconcile: could not list indexed assets; skipping");
                return Vec::new();
            }
        };
        let missing: Vec<&AssetState> = self
            .assets
            .values()
            .filter(|asset| !indexed.contains(&asset.asset_id.to_string()))
            .collect();
        if missing.is_empty() {
            tracing::debug!(
                indexed = indexed.len(),
                "reconcile: every restored asset has an index row"
            );
            self.reconcile_originals(&indexed);
            return Vec::new();
        }
        let had_none = missing.iter().map(|asset| asset.asset_id).collect();
        for asset in &missing {
            tracing::debug!(
                asset_id = %asset.asset_id,
                album_id = %asset.album_id,
                "reconcile: bundle on disk has no index row"
            );
        }
        let sidecars: Vec<PathBuf> = missing.iter().map(|a| self.sidecar_path(a)).collect();
        let reindexed = match crate::library::rebuild::reindex_sidecars(&self.library, &sidecars) {
            Ok(ids) => ids.into_iter().collect::<std::collections::HashSet<Uuid>>(),
            Err(e) => {
                tracing::warn!(
                    missing = missing.len(),
                    error = %e,
                    "reconcile: re-indexing unindexed bundles failed; the next open retries"
                );
                return had_none;
            }
        };
        tracing::info!(
            missing = missing.len(),
            reconciled = reindexed.len(),
            "reconcile: unindexed bundles re-indexed from their sidecars"
        );
        let mut indexed = indexed;
        indexed.extend(reindexed.iter().map(Uuid::to_string));
        self.reconcile_originals(&indexed);
        had_none
    }

    /// Bring the rows of edited assets in line with their signed files. An edit writes the files first,
    /// so a crash before its row, or an index that refuses it, leaves the row as it was before.
    ///
    /// Cheap for a large library: one pass over the rows, and only an asset that has more than its
    /// first record can have an old one. A failure is a `warn`, never a failed open: the next open
    /// tries again. Returns whether the rows are in line now.
    #[tracing::instrument(skip_all, fields(root = %self.root.display()))]
    pub(super) fn reconcile_edits(&self) -> bool {
        let db = &self.library.db;
        // This version does not understand all that a newer one wrote, so it leaves the rows of that.
        let edited = |id: &Uuid| {
            let asset = self.assets.get(id).filter(|_| !self.newer.contains(id));
            asset.filter(|asset| asset.chain.records().len() > 1)
        };
        let mut old = Vec::new();
        let repaired = db
            .read_edit_columns(
                |id| edited(id).is_some(),
                |id, stored| {
                    let Some(asset) = edited(&id) else { return };
                    let row = self.asset_row(asset);
                    let now = stored.brought_up_to(row, &asset.sidecar);
                    if now != stored {
                        old.push((id, now));
                    }
                },
            )
            .and_then(|()| {
                if old.is_empty() {
                    return Ok(());
                }
                db.with_transaction(|| {
                    old.iter()
                        .try_for_each(|(id, now)| db.write_edit_columns(id, now))
                })
            });
        if let Err(error) = repaired {
            tracing::warn!(%error, rows = old.len(), "reconcile: the rows of edited assets could not be put right; the next open tries again");
            return false;
        }
        for (asset_id, _) in &old {
            tracing::debug!(%asset_id, "reconcile: the row was older than the signed files");
        }
        if !old.is_empty() {
            tracing::info!(
                rows = old.len(),
                "reconcile: rows older than the signed files written again"
            );
        }
        true
    }

    /// Note that the index has no row, or an old one, for some of the assets held here.
    pub(crate) fn note_missing_rows(&self) {
        self.rows_missing.store(true, Ordering::Relaxed);
    }

    /// Note that the index refused the rows of an edit of `assets`.
    pub(super) fn note_refused_rows(&self, assets: &[Uuid]) {
        self.refused_rows().extend(assets);
        self.note_missing_rows();
    }

    /// Note that the index took all rows of `assets`.
    pub(super) fn forget_refused_rows(&self, assets: &[Uuid]) {
        self.refused_rows().retain(|id| !assets.contains(id));
    }

    fn refused_rows(&self) -> std::sync::MutexGuard<'_, BTreeSet<Uuid>> {
        let refused = self.rows_refused.lock();
        refused.unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Write all rows of the assets that the index refused them for, tags, place and search included.
    /// Each asset is written alone, so one that is refused again holds back no other. Returns whether
    /// none is left.
    fn write_refused_rows(&self) -> bool {
        let mut refused = self.refused_rows();
        refused.retain(|asset_id| {
            let Some(asset) = self.assets.get(asset_id) else {
                return false;
            };
            let db = &self.library.db;
            match db.with_transaction(|| self.write_asset_row(asset)) {
                Ok(()) => {
                    tracing::debug!(%asset_id, "index: wrote the rows that it had refused");
                    false
                }
                Err(error) => {
                    tracing::warn!(%asset_id, %error, "index: the rows of an edit are refused again");
                    true
                }
            }
        });
        refused.is_empty()
    }

    /// Whether the index may have no row, or an old one, for some of the assets held here.
    pub(crate) fn lacks_rows(&self) -> bool {
        self.rows_missing.load(Ordering::Relaxed)
    }

    /// Give the assets a row that the index refused one, or lost it with a batch, since the open. An
    /// import looks in the index for what the library has, so without this it would store them again.
    /// Does nothing while no row is missing.
    ///
    /// Returns the assets that have none even now.
    pub(crate) fn settle_index(&self) -> Unindexed {
        if !self.lacks_rows() {
            return Unindexed::default();
        }
        let had_none = self.reconcile_index();
        self.refused_rows().extend(had_none);
        // What was refused is written whole. A row that only the stacks set back to visible has its place
        // and its names again at the next open.
        let is_in_line =
            self.write_refused_rows() & self.reconcile_edits() & self.reconcile_stacks();
        let indexed = self.library.db.asset_ids().unwrap_or_else(|error| {
            tracing::warn!(%error, "index: could not list the indexed assets; none counts as indexed");
            std::collections::HashSet::new()
        });
        let without = self
            .assets
            .values()
            .filter(|asset| !indexed.contains(&asset.asset_id.to_string()));
        let without: Unindexed = without
            .map(|asset| {
                let attached_to = asset.sidecar.photo();
                let photo = attached_to.and_then(|id| self.assets.get(&id));
                let told = AttachedHash {
                    uuid: asset.asset_id.to_string(),
                    is_deleted: asset_is_deleted(asset),
                    attached_to: attached_to.map(|id| id.to_string()),
                    photo_hash: photo.map(|photo| photo.sidecar.hash.to_hex()),
                    file_name: asset.sidecar.original_filename.clone(),
                };
                (asset.sidecar.hash, told)
            })
            .collect();
        self.rows_missing
            .store(!without.is_empty() || !is_in_line, Ordering::Relaxed);
        tracing::info!(
            without = without.len(),
            "index: wrote the rows that were missing"
        );
        without
    }

    /// Write the row of every original that is here and has none, of the assets in `indexed`. One whose
    /// folder nothing names gets none ([`with_told_folder`](Self::with_told_folder)), and has it at the next
    /// open once its files are back.
    fn reconcile_originals(&self, indexed: &std::collections::HashSet<String>) {
        let recorded = match self.library.db.assets_with_original() {
            Ok(ids) => ids,
            Err(error) => {
                tracing::warn!(%error, "reconcile: could not list the indexed originals; skipping");
                return;
            }
        };
        let mut without: Vec<&AssetState> = self.assets.values().collect();
        without.retain(|asset| {
            let id = asset.asset_id.to_string();
            !recorded.contains(&id) && indexed.contains(&id) && self.has_original(&asset.asset_id)
        });
        let found = without.len();
        let mut written = 0usize;
        for asset in self.with_told_folder(without) {
            let bytes = asset
                .chain
                .records()
                .last()
                .map_or(0, |head| head.manifest.core.plaintext_size);
            match self.write_original_row(
                asset,
                usize::try_from(bytes).unwrap_or(usize::MAX),
                super::import::OriginalOwner::Device,
            ) {
                Ok(()) => written += 1,
                Err(error) => tracing::warn!(
                    asset_id = %asset.asset_id,
                    %error,
                    "reconcile: original's cache row not written; the asset is indexed"
                ),
            }
        }
        tracing::debug!(
            found,
            written,
            "reconcile: looked at the originals without a row"
        );
    }

    pub(super) fn restore_one_asset(
        &self,
        dir: &Path,
        asset_id: Uuid,
        records: &Records,
        names: &OriginalNames,
    ) -> Result<AssetState> {
        let unread = |e: &io::Error| LifecycleError::Io(e.to_string());

        // (1) The provenance chain — the anchor.
        let chain = decode_chain(records.chain.as_ref().map_err(unread)?)?;
        let head = &chain
            .records()
            .last()
            .ok_or_else(|| LifecycleError::Cbor("empty provenance chain".into()))?
            .manifest;
        let album_id = head.core.album_id;

        // (2) The signed sidecar.
        let sidecar_bytes =
            (records.sidecar.as_ref()).map_err(|e| LifecycleError::Io(format!("sidecar: {e}")))?;
        let sidecar = SidecarV1::from_canonical_slice(sidecar_bytes, SIDECAR_SCHEMA_V1)
            .map_err(LifecycleError::Cbor)?;
        if sidecar.uuid != asset_id {
            return Err(LifecycleError::Cbor(format!(
                "sidecar: it names asset {}",
                sidecar.uuid
            )));
        }

        // One the chain does not seal is a version of the metadata that is not in effect, put back
        // by a copy or a restore of the folder. An edit made over it would lose what came after.
        if !sealing_manifest(chain.records()).is_some_and(|sealing| sidecar.is_sealed_by(sealing)) {
            return Err(LifecycleError::Cbor(
                "sidecar: it is not the one its provenance chain seals".into(),
            ));
        }

        // (3) The capture time the import filed the asset under. Where the files are in another
        // folder, `hold_restored` says whether that one is theirs.
        let capture_utc = sidecar
            .capture_timestamp
            .parse::<CaptureTime>()
            .map_or(0, |time| time.order().as_second());

        // (4) The original's extension. An asset whose original is not on
        // this device is not damaged: it opens as itself, under the extension its original
        // would be placed with.
        let ext = signed_extension_among(names, dir, &sidecar).unwrap_or_else(|| {
            tracing::debug!(%asset_id, "workspace open: the asset's original is not on this device");
            absent_original_extension(&sidecar)
        });

        // (5) The sealed metadata blob. Absence is tolerated: libraries written before album
        // keys were durable never persisted it. Such an asset reads and verifies fine; only
        // `export_backup` and upload need the blob, and both fail loudly on the empty value
        // rather than shipping a wrong one.
        let metadata_blob = match &records.sealed {
            Ok(sealed) => sealed.clone(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                tracing::warn!(
                    asset_id = %asset_id,
                    "no sealed metadata blob on disk (asset written before sealed metadata existed); it cannot be exported or \
                     uploaded until its metadata is rewritten"
                );
                SealedMetadata::default()
            }
            Err(e) => return Err(LifecycleError::Io(format!("metadata blob: {e}"))),
        };

        // (6) Stack placement. The durable record is the sidecar's signed
        // `stack_membership` register, so a written register is authoritative — `Some` is a
        // placement, a stamped `None` an explicit departure from a stack. Reading the index is
        // the compatibility path for an asset imported before that register existed, whose
        // placement was written only as `assets.stack_id` / `is_stack_hidden` and exists
        // nowhere else.
        let stack = match sidecar.stack_membership.get() {
            Some(membership) => membership.as_ref().map(StackPlacement::from_membership),
            None => self
                .library
                .db
                .find_by_uuid(&asset_id.to_string())
                .ok()
                .flatten()
                .and_then(|row| {
                    row.stack_id.map(|stack_id| StackPlacement {
                        stack_id,
                        hidden: row.is_stack_hidden,
                    })
                }),
        };

        Ok(AssetState {
            asset_id,
            album_id,
            ext,
            capture_utc,
            chain,
            sidecar,
            metadata_blob,
            stack,
        })
    }

    fn build_directory(account: &Account, dsk_public: HybridVerifyingKey) -> DeviceDirectory {
        DirectoryCore {
            user_id: account.user_id,
            directory_version: 1,
            updated_at: now_rfc3339(),
            devices: vec![DeviceEntry {
                device_id: account.device.device_id,
                dsk_public,
                // The published half of this device's encryption key, so a peer can encapsulate
                // to it using the directory alone. `public_bytes()` is the single seam for both
                // compositions and the recipient tells them apart by length, which is why
                // nothing here says which one it is holding.
                dek_public: Some(DekPublic(account.device.dek.public_bytes())),
                added_at: DEVICE_ADDED_AT.into(),
                revoked_at: None,
                unknown: Default::default(),
            }],
            recovery: None,
            unknown: Default::default(),
        }
        .sign(&account.user_ik)
    }

    /// Where this library keeps its signed device directory: beside `account.cbor` (#562).
    pub(super) fn directory_path(root: &Path) -> PathBuf {
        root.join(".library").join(DIRECTORY_FILE)
    }

    /// Write `directory` to [`directory_path`](Self::directory_path), temp-then-rename like
    /// `account.cbor`, so a crash mid-write leaves the previous directory intact rather than a
    /// truncated one that would no longer verify.
    ///
    /// A file there that [`restore_directory`](Self::restore_directory) would not adopt is copied
    /// aside first: it may list devices and revocations that nothing else on this device does.
    fn persist_directory(
        root: &Path,
        account: &Account,
        dsk_public: &HybridVerifyingKey,
        directory: &DeviceDirectory,
    ) -> Result<()> {
        let path = Self::directory_path(root);
        Self::set_refused_directory_aside(&path, account, dsk_public)?;
        let bytes =
            cbor::to_canonical_vec(directory).map_err(|e| LifecycleError::Cbor(e.to_string()))?;
        write_durable(&path, &bytes).map_err(|e| LifecycleError::Io(e.to_string()))?;
        tracing::debug!(
            directory_version = directory.core.directory_version,
            devices = directory.core.devices.len(),
            "device directory persisted"
        );
        Ok(())
    }

    /// Copy the directory file at `path` to `directory.refused-{sha256}.cbor` beside it, byte for
    /// byte, when this device would not adopt it. Named by its content, so a second one never
    /// replaces the first. A file that cannot be read or copied fails, and is not overwritten.
    fn set_refused_directory_aside(
        path: &Path,
        account: &Account,
        dsk_public: &HybridVerifyingKey,
    ) -> Result<()> {
        let io = |e: std::io::Error| LifecycleError::Io(e.to_string());
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io(e)),
        };
        let reason = match cbor::from_slice::<DeviceDirectory>(&bytes) {
            Ok(held) => Self::refuse_persisted_directory(&held, account, dsk_public),
            Err(_) => Some("it does not decode"),
        };
        let Some(reason) = reason else {
            return Ok(());
        };
        let name = format!("directory.refused-{}.cbor", hash_bytes(&bytes).to_hex());
        let aside = path.with_file_name(name);
        write_durable(&aside, &bytes).map_err(io)?;
        tracing::warn!(
            reason,
            aside = %aside.display(),
            "refused device directory set aside before it is replaced"
        );
        Ok(())
    }

    /// Whether the directory file at `root` already holds exactly `directory`.
    pub(super) fn persisted_directory_is(root: &Path, directory: &DeviceDirectory) -> bool {
        let Ok(on_disk) = fs::read(Self::directory_path(root)) else {
            return false;
        };
        cbor::to_canonical_vec(directory).is_ok_and(|bytes| bytes == on_disk)
    }

    /// [`persist_directory`](Self::persist_directory) for this workspace.
    fn persist_own_directory(&self, directory: &DeviceDirectory) -> Result<()> {
        Self::persist_directory(
            &self.root,
            &self.account,
            &self.device_signer.verifying_key(),
            directory,
        )
    }

    /// Persist `directory` and only then adopt it as this workspace's directory, so a failed
    /// write leaves memory and disk agreeing on the previous one.
    pub(super) fn adopt_directory(&mut self, directory: DeviceDirectory) -> Result<()> {
        self.persist_own_directory(&directory).inspect_err(|e| {
            tracing::warn!(error = %e, "device directory not adopted: persisting it failed");
        })?;
        self.directory = directory;
        Ok(())
    }

    /// The directory a reopened workspace starts from (#562): the persisted one when it is
    /// trustworthy and at least as new as `built` (this device's freshly signed version-1
    /// directory), otherwise `built`.
    ///
    /// The persisted file is trusted only when it verifies under the account's user IK and lists
    /// this device live under the signing key it signs with. One that names another account id
    /// under this account's own IK is the directory a failed [`bind_account_id`](Self::bind_account_id)
    /// left behind, and is re-signed under the bound id at the next version. Anything else —
    /// missing (a library written before #562), unreadable, tampered, foreign, or one that
    /// revoked this device — falls back to `built` with a log line naming why, the behaviour
    /// every reopen had before the directory was persisted. The fallback is not written back,
    /// so the refused file stays where it is until the next directory change, which sets it aside.
    fn restore_directory(
        root: &Path,
        account: &Account,
        dsk_public: &HybridVerifyingKey,
        built: DeviceDirectory,
    ) -> DeviceDirectory {
        let path = Self::directory_path(root);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!("workspace open: no persisted device directory; using a fresh one");
                return built;
            }
            Err(e) => {
                tracing::warn!(error = %e, "workspace open: persisted device directory unreadable; using a fresh one");
                return built;
            }
        };
        let persisted: DeviceDirectory = match cbor::from_slice(&bytes) {
            Ok(directory) => directory,
            Err(e) => {
                tracing::warn!(error = %e, "workspace open: persisted device directory does not decode; using a fresh one");
                return built;
            }
        };
        if let Some(reason) = Self::refuse_persisted_directory(&persisted, account, dsk_public) {
            tracing::warn!(
                reason,
                persisted_version = persisted.core.directory_version,
                "workspace open: persisted device directory refused; using a fresh one"
            );
            return built;
        }
        let persisted = if persisted.core.user_id == account.user_id {
            persisted
        } else {
            // Signed by this account's own IK yet naming another id: the directory from before a
            // `bind_account_id` whose directory write never landed (the account file is the
            // authority on the id). Re-sign it under the bound id at the next version, as that
            // bind did, rather than dropping every device it lists for a version-1 rebuild.
            tracing::warn!(
                persisted_version = persisted.core.directory_version,
                from = %persisted.core.user_id,
                to = %account.user_id,
                "workspace open: persisted device directory names the pre-rebind account id; re-signing it under the bound id"
            );
            let mut core = persisted.core;
            core.user_id = account.user_id;
            core.directory_version += 1;
            core.updated_at = now_rfc3339();
            core.sign(&account.user_ik)
        };
        if persisted.core.directory_version < built.core.directory_version {
            tracing::warn!(
                persisted_version = persisted.core.directory_version,
                "workspace open: persisted device directory is older than a fresh one; using the fresh one"
            );
            return built;
        }
        tracing::info!(
            directory_version = persisted.core.directory_version,
            devices = persisted.core.devices.len(),
            "workspace open: persisted device directory restored"
        );
        persisted
    }

    /// Why a persisted directory may not be adopted on open, or `None` when it may.
    fn refuse_persisted_directory(
        persisted: &DeviceDirectory,
        account: &Account,
        dsk_public: &HybridVerifyingKey,
    ) -> Option<&'static str> {
        if !persisted.verify(&account.user_ik.verifying_key()) {
            return Some("it does not verify under the user identity key");
        }
        match persisted.device(&account.device.device_id) {
            None => Some("it does not list this device"),
            Some(entry) if entry.dsk_public != *dsk_public => {
                Some("it lists this device under another signing key")
            }
            Some(entry) if entry.revoked_at.is_some() => Some("it lists this device as revoked"),
            Some(_) => None,
        }
    }
}

#[cfg(test)]
mod tests;
