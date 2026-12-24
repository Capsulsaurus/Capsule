//! The backup artifact: a deterministically laid out, self-describing, signed tar container
//! (SSoT: [Backup — Backup Artifact]).
//!
//! Layout (entries after the header are sorted by `(album_id, asset_id, blob_role)`):
//! ```text
//! VERSION                 # plaintext: format version, crypto_suite_id, wrap salt + params
//! MANIFEST.cbor           # entry list/hashes + provenance heads; HMAC + hybrid exporter sig
//! keys/amk-ledger.cbor    # the AMKs needed, sealed under a subkey of the wrap key
//! blobs/{ciphertext_hash} # encrypted asset ciphertext
//! meta/{asset_id}         # encrypted metadata blob
//! create-meta/{asset_id}  # encrypted metadata blob the create binds, when an edit superseded it
//! provenance/{asset_id}   # the full per-asset provenance chain (canonical CBOR)
//! receipts/{asset_id}     # the asset's custody-receipt log, verbatim (when held)
//! attestations/{asset_id} # the asset's signed storage-attestation log, verbatim (when held)
//! authority/{album_id}    # the album's admin-signed epoch ledger (public; canonical CBOR)
//! library/attestation-keys.cbor # the library's pinned attestation-key history, verbatim (when held)
//! ```
//!
//! The `authority/` entries (format version 2) carry each album's **public** authority — the
//! admin verifying key and the admin-signed epoch ledger a manifest's write signature is checked
//! against — so a restored asset verifies, not merely decrypts. No signing seed rides the
//! artifact: a restored album stays read-only.
//!
//! The MANIFEST is authenticated **two ways**: an HMAC under its own subkey (catches
//! tamper/truncation before any decrypt) and a hybrid exporter signature (defeats a
//! wrap-key thief who could otherwise re-HMAC). Restore is a **chain reconciliation**, never
//! a blind overwrite, and **dry-run is the default**.
//!
//! Both directions stream. A restore reads the artifact twice: [`BackupArtifact::open_from`]
//! verifies all of it, and only then does [`BackupArtifact::write_plaintext`] hand out an
//! original, checking it again. Neither holds one whole.
//!
//! [Backup — Backup Artifact]: https://docs/design/backup-recovery/#backup-artifact

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Seek, Write};
use std::sync::Arc;

use ciborium::Value;
use hmac::{Hmac, KeyInit as _, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use uuid::Uuid;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::{ARTIFACT_FORMAT_VERSION, BackupError};
use crate::cbor;
use crate::cbor::OpenMap;
use crate::crypto::authority::{ReferenceAuthority, SignedEpochLedger};
use crate::crypto::encryption::{
    StreamDecryptor, StreamError, StreamId, blob_ciphertext_hash, recover_file_key,
};
use crate::crypto::hash::{self, Hash32, Sha256Hasher};
use crate::crypto::keys::{Amk, DeviceDirectory, HybridVerifyingKey, Signer};
use crate::crypto::label::Label;
use crate::crypto::primitives::{Argon2Params, CRYPTO_SUITE_ID, PROTOCOL_VERSION};
use crate::crypto::provenance::ProvenanceRecord;
use crate::crypto::signed_kind::SignedKind;
use crate::crypto::{kdf, pwkdf, rng};

mod entries;

use entries::Entries;

type HmacSha256 = Hmac<Sha256>;

/// The production Argon2id cost for the backup wrap key: the normal device tier.
///
/// The parameters an export actually used are recorded in the artifact's `VERSION` entry, so a
/// restore reproduces the wrap key from the artifact and never from a constant. That is why
/// this is a *default* and not a rule: [`export`] and [`export_to`] — the two entry
/// points a production build has — apply it and take no cost argument, while the `*_with_params`
/// pair takes the cost from the caller and is compiled only under `cfg(test)` or the non-default
/// `test-support` feature. [`BackupArtifact::open`] reads the cost back off the artifact either
/// way.
///
/// It is one constant for every build. It used to be forked on `#[cfg(test)]`, which meant
/// `capsule-core`'s own tests were the only code in the workspace that never exercised the
/// production cost, while every downstream test paid it in full with no way to opt out.
pub const WRAP_PARAMS: Argon2Params = Argon2Params {
    mem_kib: 256 * 1024,
    t_cost: 3,
    p_cost: 1,
};

/// Where an asset's STREAM ciphertext comes from when it is written into an artifact.
///
/// A **source**, not a buffer: the export streams each original straight into the artifact's
/// writer, so exporting holds one STREAM chunk of it rather than the whole library's ciphertext.
/// The library's sources re-derive the ciphertext from the plaintext on disk
/// (`OriginalCiphertext`); an in-memory `Vec<u8>` is a
/// source too, for callers that already hold the bytes.
pub trait CiphertextSource: std::fmt::Debug + Send + Sync {
    /// The ciphertext's exact length in bytes — what the artifact's tar header declares before
    /// a byte of the body is written.
    fn size(&self) -> u64;

    /// Stream the whole ciphertext into `writer` and return its SHA-256 content address.
    ///
    /// A source that finds its bytes are not the ones the manifest names fails with
    /// [`io::ErrorKind::InvalidData`], which ends the export as [`BackupError::Corrupt`].
    fn write_to(&self, writer: &mut dyn Write) -> io::Result<Hash32>;
}

impl CiphertextSource for Vec<u8> {
    fn size(&self) -> u64 {
        self.len() as u64
    }

    fn write_to(&self, writer: &mut dyn Write) -> io::Result<Hash32> {
        writer.write_all(self)?;
        Ok(hash::hash_bytes(self))
    }
}

/// One asset to back up: its ciphertext, metadata blob, and full provenance chain.
#[derive(Debug, Clone)]
pub struct BackupAsset {
    /// Album the asset belongs to.
    pub album_id: Uuid,
    /// The asset id.
    pub asset_id: Uuid,
    /// The STREAM ciphertext blob, as a source the export streams from. Its bytes must hash to
    /// the head manifest's `ciphertext_hash`: the MANIFEST commits to that address before the
    /// body is written, and an export whose source yields anything else fails.
    pub ciphertext: Arc<dyn CiphertextSource>,
    /// Encrypted metadata blob (wire format).
    pub metadata_blob: Vec<u8>,
    /// The sealed metadata blob the chain's `create` binds, when a later edit replaced it as
    /// [`metadata_blob`](Self::metadata_blob) (empty = none: the create binds the current blob,
    /// or no blob). An upload carries the create, and only these exact bytes answer its
    /// `metadata_blob_hash`, so a library that has not uploaded the asset yet needs them back.
    /// Rides the `create-meta/{asset_id}` entry, additive within format 2.
    pub create_metadata_blob: Vec<u8>,
    /// The asset's provenance chain (oldest first).
    pub provenance: Vec<ProvenanceRecord>,
    /// The asset's custody-receipt log (`{uuid}.receipts.cbor` bytes; empty = none). Evidence,
    /// not a cache — a server destroying the record of its own liability is the adversary — so
    /// it rides the artifact verbatim.
    pub receipts: Vec<u8>,
    /// The asset's signed storage-attestation log (`{uuid}.attestations.cbor` bytes; empty =
    /// none). Evidence for the same reason as `receipts` — a signed attestation is how a client
    /// later proves the server reported a blob lost — so it rides the artifact verbatim.
    pub attestations: Vec<u8>,
}

impl BackupAsset {
    fn head(&self) -> Result<&crate::crypto::provenance::AssetManifest, BackupError> {
        self.provenance
            .last()
            .map(|r| &r.manifest)
            .ok_or(BackupError::Auth("asset has empty provenance chain"))
    }
}

/// Which organization record a [`BackupDoc`] carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BackupDocKind {
    /// An album's `AlbumDocV1` (its labels and name), keyed by `album_id`.
    Album,
    /// A stack's `StackDocV1` (its labels), keyed by `stack_id`.
    Stack,
}

impl BackupDocKind {
    fn path_segment(self) -> &'static str {
        match self {
            Self::Album => "album",
            Self::Stack => "stack",
        }
    }

    fn from_path_segment(segment: &str) -> Option<Self> {
        match segment {
            "album" => Some(Self::Album),
            "stack" => Some(Self::Stack),
            _ => None,
        }
    }
}

/// One sealed organization record riding the artifact: `docs/{kind}/{doc_id}`.
///
/// The record stays sealed under its album's AMK exactly as it travels between members; the
/// artifact escrows that AMK in its ledger like any asset's, so a restore opens it with nothing
/// but the passphrase. An older reader skips the entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupDoc {
    /// Album or stack record.
    pub kind: BackupDocKind,
    /// The record's key: the `album_id` or `stack_id`.
    pub doc_id: Uuid,
    /// The album whose AMK seals it.
    pub album_id: Uuid,
    /// The epoch of that AMK.
    pub amk_version: u32,
    /// The sealed record (metadata-blob wire format).
    pub sealed: Vec<u8>,
}

/// The on-wire body of a `docs/` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DocEntry {
    album_id: Uuid,
    amk_version: u32,
    #[serde(with = "serde_bytes")]
    sealed: Vec<u8>,
}

/// Everything needed to assemble an artifact.
pub struct BackupInput {
    /// The assets to include.
    pub assets: Vec<BackupAsset>,
    /// The AMK bytes for every `(album_id, amk_version)` an asset references.
    pub amks: BTreeMap<(Uuid, u32), [u8; 32]>,
    /// Each album's public authority: the admin-signed epoch ledger its manifests' write
    /// signatures verify under. Only albums an included asset belongs to are written; an album
    /// with no entry here (e.g. one itself recovered from a format-1 artifact) exports without
    /// one, and restores readable but unverifiable.
    pub authorities: BTreeMap<Uuid, SignedEpochLedger>,
    /// Sealed album and stack label records. Each one's `(album_id, amk_version)` AMK must be
    /// in [`amks`](Self::amks); the ledger escrows it.
    pub docs: Vec<BackupDoc>,
    /// The library's pinned attestation-key history (`.library/attestation-keys.cbor` bytes;
    /// empty = none). It rides the artifact verbatim so a restored library keeps checking
    /// receipts under the keys it pinned, instead of trusting whatever a server publishes first
    /// after the restore.
    pub attestation_key_pins: Vec<u8>,
    /// The exporting device id.
    pub exporter_device: Uuid,
    /// Source library version string.
    pub source_library_version: String,
    /// RFC3339 export timestamp.
    pub export_timestamp: String,
}

/// A manifest entry: a path and the SHA-256 + size of its content.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct EntryRef {
    path: String,
    hash: Hash32,
    size: u64,
    /// Keys a newer writer added that this build does not know, preserved verbatim and signed
    /// over. Empty (and so wire-absent) on everything this build writes.
    #[serde(flatten)]
    unknown: BTreeMap<String, Value>,
}

// `Value` holds floats, so it is only `PartialEq`; see `provenance::ManifestCore`.
impl Eq for EntryRef {}

impl<'de> Deserialize<'de> for EntryRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let mut m = OpenMap::deserialize("backup manifest entry", d)?;
        Ok(Self {
            path: m.take("path")?,
            hash: m.take("hash")?,
            size: m.take("size")?,
            unknown: m.into_unknown(),
        })
    }
}

/// The signed core of the backup MANIFEST.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct ManifestCore {
    artifact_version: u16,
    crypto_suite_id: u16,
    min_protocol_version: String,
    exporter_device: Uuid,
    export_timestamp: String,
    source_library_version: String,
    entries: Vec<EntryRef>,
    provenance_heads: Vec<(Uuid, Hash32)>,
    /// Keys a newer writer added that this build does not know, preserved verbatim and signed
    /// over. Empty (and so wire-absent) on everything this build writes.
    #[serde(flatten)]
    unknown: BTreeMap<String, Value>,
}

// `Value` holds floats, so it is only `PartialEq`; see `provenance::ManifestCore`.
impl Eq for ManifestCore {}

impl<'de> Deserialize<'de> for ManifestCore {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let mut m = OpenMap::deserialize("backup manifest core", d)?;
        Ok(Self {
            artifact_version: m.take("artifact_version")?,
            crypto_suite_id: m.take("crypto_suite_id")?,
            min_protocol_version: m.take("min_protocol_version")?,
            exporter_device: m.take("exporter_device")?,
            export_timestamp: m.take("export_timestamp")?,
            source_library_version: m.take("source_library_version")?,
            entries: m.take("entries")?,
            provenance_heads: m.take("provenance_heads")?,
            unknown: m.into_unknown(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    core: ManifestCore,
    #[serde(with = "serde_bytes")]
    hmac: Vec<u8>,
    exporter_sig: crate::crypto::keys::HybridSignature,
}

/// The AMK ledger plaintext: every AMK needed to decrypt the included assets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
struct AmkLedger {
    /// `(album_id, amk_version) -> amk bytes`.
    entries: Vec<(Uuid, u32, [u8; 32])>,
}

impl Drop for AmkLedger {
    fn drop(&mut self) {
        for (_, _, amk) in &mut self.entries {
            amk.zeroize();
        }
    }
}

/// The artifact entry carrying the sealed AMK ledger.
const LEDGER_ENTRY: &str = "keys/amk-ledger.cbor";

/// The artifact entry carrying the library's pinned attestation-key history.
const ATTESTATION_KEY_PINS_ENTRY: &str = "library/attestation-keys.cbor";

fn blob_role_order(role: &str) -> u8 {
    match role {
        "blobs" => 0,
        "meta" => 1,
        "provenance" => 2,
        "receipts" => 3,
        "authority" => 4,
        "docs" => 5,
        "attestations" => 6,
        "library" => 7,
        "create-meta" => 8,
        _ => 9,
    }
}

// ── tar I/O (deterministic) ─────────────────────────────────────────────────

/// The tar block size: every entry body is zero-padded to a multiple of it.
const TAR_BLOCK: u64 = 512;

fn tar_io(e: &io::Error) -> BackupError {
    BackupError::Format(format!("writing the artifact: {e}"))
}

/// The deterministic header every entry carries: a regular file, mode 0644, owned by 0:0 at
/// the epoch, declaring `size` body bytes.
fn tar_header(size: u64) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_size(size);
    h.set_mode(0o644);
    h.set_mtime(0);
    h.set_uid(0);
    h.set_gid(0);
    h.set_entry_type(tar::EntryType::Regular);
    h
}

fn tar_append<W: Write>(
    builder: &mut tar::Builder<W>,
    path: &str,
    data: &[u8],
) -> Result<(), BackupError> {
    let mut h = tar_header(data.len() as u64);
    builder
        .append_data(&mut h, path, data)
        .map_err(|e| tar_io(&e))
}

/// Append an entry whose body is streamed from `source` rather than held, byte-identical to
/// [`tar_append`] over the same bytes.
///
/// `tar` takes an entry body only as a [`Read`], and a [`CiphertextSource`] pushes into a
/// writer, so the entry is written in two halves: `tar` writes the header — with the same path
/// encoding [`tar_append`] gets — over an empty body (zero bytes copied, so no padding), and the
/// body and its padding then go straight into the builder's writer. The body must be exactly
/// the `size` the header declared and hash to `expected`, the address the MANIFEST already
/// committed to; anything else fails the export, whose output must then be discarded.
fn tar_append_stream<W: Write>(
    builder: &mut tar::Builder<W>,
    path: &str,
    source: &dyn CiphertextSource,
    expected: Hash32,
) -> Result<(), BackupError> {
    let size = source.size();
    let mut h = tar_header(size);
    builder
        .append_data(&mut h, path, io::empty())
        .map_err(|e| tar_io(&e))?;
    let mut body = CountingWriter::new(builder.get_mut());
    let written_hash = source.write_to(&mut body).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidData {
            tracing::error!(path, %error, "backup: a ciphertext source refused to yield its bytes");
            return BackupError::Corrupt(format!("{path}: {error}"));
        }
        tar_io(&error)
    })?;
    let written = body.written;
    if written != size || written_hash != expected {
        tracing::error!(
            path,
            declared_size = size,
            written,
            expected = %expected.to_hex(),
            actual = %written_hash.to_hex(),
            "backup: a ciphertext source disagrees with its manifest"
        );
        return Err(BackupError::Corrupt(format!(
            "{path}: the source yielded {written} bytes hashing to {}, not the {size} bytes \
             hashing to {} the manifest commits to",
            written_hash.to_hex(),
            expected.to_hex()
        )));
    }
    let padding = (TAR_BLOCK - size % TAR_BLOCK) % TAR_BLOCK;
    builder
        .get_mut()
        .write_all(&[0; TAR_BLOCK as usize][..padding as usize])
        .map_err(|e| tar_io(&e))
}

/// A writer that counts what passes through it to `inner`.
struct CountingWriter<W> {
    inner: W,
    written: u64,
}

impl<W> CountingWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, written: 0 }
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// The plaintext `VERSION` entry. `params` is the cost this export actually derived under, not
/// a compiled-in default: [`parse_version`] reads it straight back, which is what makes a
/// restore reproduce the wrap key of an artifact exported at any cost.
fn version_blob(salt: &[u8; 32], params: Argon2Params) -> Vec<u8> {
    format!(
        "artifact_format={ARTIFACT_FORMAT_VERSION}\ncrypto_suite_id={CRYPTO_SUITE_ID}\nmin_protocol_version={PROTOCOL_VERSION}\nwrap_salt={}\nwrap_mem_kib={}\nwrap_t={}\nwrap_p={}\n",
        hex::encode(salt),
        params.mem_kib,
        params.t_cost,
        params.p_cost,
    )
    .into_bytes()
}

/// Refuse an artifact sealed under a suite this build does not implement, by name.
fn known_suite(suite: Option<u16>) -> Result<(), BackupError> {
    if suite == Some(CRYPTO_SUITE_ID) {
        return Ok(());
    }
    let found = suite.map_or_else(|| "unnamed".to_owned(), |found| found.to_string());
    Err(BackupError::Format(format!(
        "crypto suite {found} is not one this build supports ({CRYPTO_SUITE_ID})"
    )))
}

fn parse_version(blob: &[u8]) -> Result<([u8; 32], Argon2Params), BackupError> {
    let text =
        std::str::from_utf8(blob).map_err(|_| BackupError::Format("VERSION not utf8".into()))?;
    let mut salt = None;
    let (mut mem, mut t, mut p) = (None, None, None);
    let (mut format, mut suite) = (None, None);
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k {
                "artifact_format" => format = v.parse::<u16>().ok(),
                "crypto_suite_id" => suite = v.parse::<u16>().ok(),
                "wrap_salt" => {
                    salt = Hash32::from_hex(v).ok().map(|h| h.0);
                }
                "wrap_mem_kib" => mem = v.parse().ok(),
                "wrap_t" => t = v.parse().ok(),
                "wrap_p" => p = v.parse().ok(),
                _ => {}
            }
        }
    }
    // Not authenticated yet, so it only ever refuses: the keys of another format are derived
    // differently, and a refusal by name beats a MAC that cannot match.
    if format != Some(ARTIFACT_FORMAT_VERSION) {
        let found = format.map_or_else(|| "unnamed".to_owned(), |found| found.to_string());
        let side = if format > Some(ARTIFACT_FORMAT_VERSION) {
            "newer"
        } else {
            "older"
        };
        return Err(BackupError::Format(format!(
            "artifact format {found} is {side} than the one this build supports ({ARTIFACT_FORMAT_VERSION})"
        )));
    }
    known_suite(suite)?;
    Ok((
        salt.ok_or(BackupError::Format("VERSION missing wrap_salt".into()))?,
        Argon2Params {
            mem_kib: mem.ok_or(BackupError::Format("VERSION missing wrap_mem_kib".into()))?,
            t_cost: t.ok_or(BackupError::Format("VERSION missing wrap_t".into()))?,
            p_cost: p.ok_or(BackupError::Format("VERSION missing wrap_p".into()))?,
        },
    ))
}

/// The length of the nonce the sealed ledger carries.
const LEDGER_NONCE_LEN: usize = 12;

/// The two keys a passphrase-derived wrap key expands to: one seals the AMK ledger, the other
/// authenticates the MANIFEST. The wrap key itself keys neither.
#[derive(ZeroizeOnDrop)]
struct ArtifactKeys {
    seal: [u8; 32],
    mac: [u8; 32],
}

impl ArtifactKeys {
    /// `HKDF(ikm = wrap key, salt = the artifact's wrap salt, info = label)` for each label.
    fn derive(
        passphrase: &[u8],
        salt: &[u8; 32],
        params: Argon2Params,
    ) -> Result<Self, BackupError> {
        let wrap_key = pwkdf::derive_wrap_key(passphrase, salt, params)?;
        Ok(Self {
            seal: kdf::derive_key32(wrap_key.as_slice(), salt, Label::BackupLedgerSeal),
            mac: kdf::derive_key32(wrap_key.as_slice(), salt, Label::BackupManifestMac),
        })
    }

    /// The MAC over the MANIFEST core, keyed and fed.
    fn manifest_mac(&self, core_bytes: &[u8]) -> HmacSha256 {
        let mut mac = HmacSha256::new_from_slice(&self.mac).expect("hmac key");
        mac.update(core_bytes);
        mac
    }

    /// Seal the AMK ledger under a fresh random nonce: `nonce(12) ‖ ciphertext+tag`.
    fn seal_ledger(&self, ledger: &AmkLedger) -> Vec<u8> {
        use aes_gcm::aead::{Aead, KeyInit};
        use aes_gcm::{Aes256Gcm, Key, Nonce};
        let plaintext = Zeroizing::new(cbor::to_canonical_vec(ledger).expect("ledger serializes"));
        let nonce = rng::random_array::<LEDGER_NONCE_LEN>();
        let sealed = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&self.seal))
            .encrypt(Nonce::from_slice(&nonce), plaintext.as_slice())
            .expect("ledger seal");
        [nonce.as_slice(), &sealed].concat()
    }

    /// Open a ledger [`seal_ledger`](Self::seal_ledger) sealed.
    fn open_ledger(&self, sealed: &[u8]) -> Result<AmkLedger, BackupError> {
        use aes_gcm::aead::{Aead, KeyInit};
        use aes_gcm::{Aes256Gcm, Key, Nonce};
        let (nonce, ct) = sealed
            .split_first_chunk::<LEDGER_NONCE_LEN>()
            .ok_or(BackupError::Auth("AMK ledger shorter than its nonce"))?;
        let plaintext = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&self.seal))
            .decrypt(Nonce::from_slice(nonce), ct)
            .map(Zeroizing::new)
            .map_err(|_| BackupError::Auth("AMK ledger decryption failed"))?;
        cbor::from_slice(&plaintext).map_err(|e| BackupError::Format(e.to_string()))
    }
}

// ── Export ──────────────────────────────────────────────────────────────────

/// Assemble a backup artifact with an explicit wrap salt **and** an explicit Argon2id cost.
///
/// `params` is written into the artifact's `VERSION` entry, so whatever cost is chosen here is
/// the cost [`BackupArtifact::open`] pays to reproduce the wrap key — a caller that exports
/// cheaply gets a cheap restore, and neither side needs to be told twice.
///
/// **Not in a production build.** A weak `params` produces a brute-forceable artifact, and
/// only a test build accepts a cost below [`Argon2Params::FLOOR`] at all. So the entry point
/// that can do it is compiled only under `cfg(test)` or the non-default `test-support` feature, and weakening a real backup therefore
/// takes a visible line in a production manifest rather than an unnoticed call. The always-
/// available [`export`] and [`export_to`] cannot be given a cost at all.
///
/// This is the same guard [`escrow_master_key`](super::escrow_master_key) gets from taking a
/// closed [`DeviceTier`](crate::crypto::primitives::DeviceTier) instead of raw parameters,
/// reached differently: every `DeviceTier` arm is memory-hard by design, so the tier enum has no
/// arm a test could use as the fast path.
#[cfg(any(test, feature = "test-support"))]
pub fn export_with_salt_and_params(
    input: &BackupInput,
    passphrase: &[u8],
    salt: [u8; 32],
    params: Argon2Params,
    exporter: &dyn Signer,
) -> Result<Vec<u8>, BackupError> {
    let mut out = Vec::new();
    export_inner(input, passphrase, salt, params, exporter, &mut out)?;
    Ok(out)
}

/// One entry body awaiting its place in the tar: bytes assembled (or borrowed) up front, or a
/// ciphertext streamed from its source only when the entry is written.
enum Payload<'a> {
    Bytes(Cow<'a, [u8]>),
    Ciphertext {
        source: &'a dyn CiphertextSource,
        hash: Hash32,
    },
}

/// The one implementation every export entry point delegates to. Private, so the only way to
/// reach it with a caller-chosen cost is through the gated entry points above.
///
/// Writes the artifact into `out` and returns its length. Each original's ciphertext is
/// streamed from its [`CiphertextSource`] as its entry is written, so the export holds one
/// STREAM chunk of an original at a time, never the library's ciphertext. Its MANIFEST entry
/// is the head manifest's `ciphertext_hash` and the source's declared size, known before the
/// body is read; the write then checks the body against both. On an error `out` holds a
/// partial artifact the caller must discard.
fn export_inner(
    input: &BackupInput,
    passphrase: &[u8],
    salt: [u8; 32],
    params: Argon2Params,
    exporter: &dyn Signer,
    out: &mut dyn Write,
) -> Result<u64, BackupError> {
    let keys = ArtifactKeys::derive(passphrase, &salt, params)?;

    // Build the AMK ledger, asserting completeness for every referenced epoch.
    let mut ledger = AmkLedger::default();
    let mut needed: BTreeSet<(Uuid, u32)> = BTreeSet::new();
    for a in &input.assets {
        let head = a.head()?;
        needed.insert((a.album_id, head.core.amk_version.0));
        needed.insert((a.album_id, head.core.file_key_epoch().0));
    }
    for doc in &input.docs {
        needed.insert((doc.album_id, doc.amk_version));
    }
    for (album, epoch) in &needed {
        let amk = input
            .amks
            .get(&(*album, *epoch))
            .ok_or_else(|| BackupError::AmkIncomplete(format!("album {album} epoch {epoch}")))?;
        ledger.entries.push((*album, *epoch, *amk));
    }
    ledger.entries.sort();
    let sealed_ledger = keys.seal_ledger(&ledger);

    // Sort assets deterministically by (album_id, asset_id).
    let mut assets: Vec<&BackupAsset> = input.assets.iter().collect();
    assets.sort_by_key(|a| (a.album_id, a.asset_id));

    // Collect entries (sorted by album, asset, then blob role) and provenance heads.
    let mut entries: Vec<EntryRef> = Vec::new();
    let mut payloads: Vec<(String, Payload<'_>)> = Vec::new();
    let mut provenance_heads: Vec<(Uuid, Hash32)> = Vec::new();

    entries.push(EntryRef {
        path: LEDGER_ENTRY.into(),
        hash: hash::hash_bytes(&sealed_ledger),
        size: sealed_ledger.len() as u64,
        unknown: Default::default(),
    });

    // Each included album's public authority, when the exporter holds one. Public data, so it
    // rides in the clear; the MANIFEST's HMAC and exporter signature cover it like every entry.
    let albums: BTreeSet<Uuid> = needed.iter().map(|(album, _)| *album).collect();
    for album in &albums {
        let Some(ledger) = input.authorities.get(album) else {
            tracing::warn!(
                album_id = %album,
                "backup: album has no reference authority to export; it restores unverifiable"
            );
            continue;
        };
        if ledger.album_id != *album {
            return Err(BackupError::Format(format!(
                "authority ledger for album {album} speaks for album {}",
                ledger.album_id
            )));
        }
        let path = format!("authority/{album}");
        let data = cbor::to_canonical_vec(ledger).expect("authority ledger serializes");
        entries.push(EntryRef {
            path: path.clone(),
            hash: hash::hash_bytes(&data),
            size: data.len() as u64,
            unknown: Default::default(),
        });
        payloads.push((path, Payload::Bytes(Cow::Owned(data))));
    }

    // Album and stack label records, still sealed under their album's AMK.
    for doc in &input.docs {
        let path = format!("docs/{}/{}", doc.kind.path_segment(), doc.doc_id);
        let data = cbor::to_canonical_vec(&DocEntry {
            album_id: doc.album_id,
            amk_version: doc.amk_version,
            sealed: doc.sealed.clone(),
        })
        .expect("doc entry serializes");
        entries.push(EntryRef {
            path: path.clone(),
            hash: hash::hash_bytes(&data),
            size: data.len() as u64,
            unknown: Default::default(),
        });
        payloads.push((path, Payload::Bytes(Cow::Owned(data))));
    }

    // The library's pinned attestation-key history, verbatim. Public keys, so it rides in the
    // clear under the MANIFEST's HMAC and exporter signature like every entry. Additive: an
    // older reader hash-checks it as a manifest entry and otherwise ignores it.
    if !input.attestation_key_pins.is_empty() {
        let data = input.attestation_key_pins.as_slice();
        entries.push(EntryRef {
            path: ATTESTATION_KEY_PINS_ENTRY.into(),
            hash: hash::hash_bytes(data),
            size: data.len() as u64,
            unknown: Default::default(),
        });
        payloads.push((
            ATTESTATION_KEY_PINS_ENTRY.into(),
            Payload::Bytes(Cow::Borrowed(data)),
        ));
    }

    for a in &assets {
        let head = a.head()?;
        let ct_path = format!("blobs/{}", head.core.ciphertext_hash.to_hex());
        let meta_path = format!("meta/{}", a.asset_id);
        let prov_bytes = cbor::to_canonical_vec(&a.provenance).expect("provenance serializes");
        let prov_path = format!("provenance/{}", a.asset_id);

        // The original's entry is committed to from what is known without reading it: the
        // address its signed manifest names and the size its source declares. Its bytes are
        // read once, when the entry is written, and checked against both there.
        entries.push(EntryRef {
            path: ct_path.clone(),
            hash: head.core.ciphertext_hash,
            size: a.ciphertext.size(),
            unknown: Default::default(),
        });
        payloads.push((
            ct_path,
            Payload::Ciphertext {
                source: a.ciphertext.as_ref(),
                hash: head.core.ciphertext_hash,
            },
        ));

        let mut asset_entries: Vec<(String, Cow<'_, [u8]>)> = vec![
            (meta_path, Cow::Borrowed(&a.metadata_blob)),
            (prov_path, Cow::Owned(prov_bytes)),
        ];
        // The custody-receipt log rides the artifact only when present (absent = no key).
        if !a.receipts.is_empty() {
            asset_entries.push((
                format!("receipts/{}", a.asset_id),
                Cow::Borrowed(&a.receipts),
            ));
        }
        // The create's superseded metadata blob, likewise, still sealed. Additive: an older
        // reader hash-checks it as a manifest entry and otherwise ignores it.
        if !a.create_metadata_blob.is_empty() {
            asset_entries.push((
                format!("create-meta/{}", a.asset_id),
                Cow::Borrowed(&a.create_metadata_blob),
            ));
        }
        // So does the signed storage-attestation log.
        if !a.attestations.is_empty() {
            asset_entries.push((
                format!("attestations/{}", a.asset_id),
                Cow::Borrowed(&a.attestations),
            ));
        }
        for (path, data) in asset_entries {
            entries.push(EntryRef {
                path: path.clone(),
                hash: hash::hash_bytes(&data),
                size: data.len() as u64,
                unknown: Default::default(),
            });
            payloads.push((path, Payload::Bytes(data)));
        }
        let head_rec = a
            .provenance
            .last()
            .expect("provenance chain is never empty")
            .record_hash();
        provenance_heads.push((a.asset_id, head_rec));
    }
    entries.sort_by(|x, y| {
        let rank = |p: &str| {
            let role = p.split('/').next().unwrap_or("");
            blob_role_order(role)
        };
        x.path
            .split('/')
            .next()
            .cmp(&y.path.split('/').next())
            .then(rank(&x.path).cmp(&rank(&y.path)))
            .then(x.path.cmp(&y.path))
    });

    let core = ManifestCore {
        artifact_version: ARTIFACT_FORMAT_VERSION,
        crypto_suite_id: CRYPTO_SUITE_ID,
        min_protocol_version: PROTOCOL_VERSION.into(),
        exporter_device: input.exporter_device,
        export_timestamp: input.export_timestamp.clone(),
        source_library_version: input.source_library_version.clone(),
        entries,
        provenance_heads,
        unknown: Default::default(),
    };
    let core_bytes = cbor::to_canonical_vec(&core).expect("manifest core serializes");
    let hmac = keys
        .manifest_mac(&core_bytes)
        .finalize()
        .into_bytes()
        .to_vec();
    let exporter_sig = exporter.sign(SignedKind::BackupManifest, &core_bytes)?;
    let manifest = Manifest {
        core,
        hmac,
        exporter_sig,
    };
    let manifest_bytes = cbor::to_canonical_vec(&manifest).expect("manifest serializes");

    // Write the tar: VERSION, MANIFEST, ledger, then sorted payloads.
    let mut builder = tar::Builder::new(CountingWriter::new(out));
    tar_append(&mut builder, "VERSION", &version_blob(&salt, params))?;
    tar_append(&mut builder, "MANIFEST.cbor", &manifest_bytes)?;
    tar_append(&mut builder, LEDGER_ENTRY, &sealed_ledger)?;
    // Re-sort payloads to match the manifest entry order.
    payloads.sort_by(|x, y| {
        x.0.split('/')
            .next()
            .cmp(&y.0.split('/').next())
            .then(x.0.cmp(&y.0))
    });
    for (path, payload) in &payloads {
        match payload {
            Payload::Bytes(data) => tar_append(&mut builder, path, data)?,
            Payload::Ciphertext { source, hash } => {
                tar_append_stream(&mut builder, path, *source, *hash)?;
            }
        }
    }
    let mut counted = builder.into_inner().map_err(|e| tar_io(&e))?;
    counted.flush().map_err(|e| tar_io(&e))?;
    tracing::debug!(
        assets = assets.len(),
        entries = payloads.len() + 3,
        bytes = counted.written,
        "backup: artifact written"
    );
    Ok(counted.written)
}

/// Assemble a backup artifact in memory, drawing a fresh random wrap salt, at the production
/// [`WRAP_PARAMS`] cost.
///
/// The whole artifact is returned as one buffer, so this suits a caller that needs the bytes
/// themselves (a peer delta it content-addresses). Exporting a library goes through
/// [`export_to`], which streams.
pub fn export(
    input: &BackupInput,
    passphrase: &[u8],
    exporter: &dyn Signer,
) -> Result<Vec<u8>, BackupError> {
    let mut out = Vec::new();
    export_to(input, passphrase, exporter, &mut out)?;
    Ok(out)
}

/// Write a backup artifact into `out`, drawing a fresh random wrap salt, at the production
/// [`WRAP_PARAMS`] cost (production path), and return its length in bytes.
///
/// Each asset's ciphertext is streamed from its [`CiphertextSource`] as its entry is written,
/// so memory stays at one STREAM chunk of an original whatever the library's size. On an error
/// `out` holds a partial artifact, which the caller must discard.
///
/// This is the entry point `Workspace::export_backup`
/// runs, and it takes no cost argument, so no caller of it can produce a weak artifact.
pub fn export_to(
    input: &BackupInput,
    passphrase: &[u8],
    exporter: &dyn Signer,
    out: &mut dyn Write,
) -> Result<u64, BackupError> {
    export_inner(
        input,
        passphrase,
        rng::random_array::<32>(),
        WRAP_PARAMS,
        exporter,
        out,
    )
}

/// As [`export`] but with an explicit Argon2id cost for the wrap key — the entry point a test
/// uses instead of reaching for a build-configuration fork.
///
/// **Not in a production build**, for the reason given on [`export_with_salt_and_params`].
#[cfg(any(test, feature = "test-support"))]
pub fn export_with_params(
    input: &BackupInput,
    passphrase: &[u8],
    params: Argon2Params,
    exporter: &dyn Signer,
) -> Result<Vec<u8>, BackupError> {
    let mut out = Vec::new();
    export_with_params_to(input, passphrase, params, exporter, &mut out)?;
    Ok(out)
}

/// As [`export_to`] but with an explicit Argon2id cost for the wrap key.
///
/// **Not in a production build**, for the reason given on [`export_with_salt_and_params`].
#[cfg(any(test, feature = "test-support"))]
pub fn export_with_params_to(
    input: &BackupInput,
    passphrase: &[u8],
    params: Argon2Params,
    exporter: &dyn Signer,
    out: &mut dyn Write,
) -> Result<u64, BackupError> {
    export_inner(
        input,
        passphrase,
        rng::random_array::<32>(),
        params,
        exporter,
        out,
    )
}

// ── Restore ─────────────────────────────────────────────────────────────────

/// How aggressively a restore acts. Dry-run is the safe default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreMode {
    /// Verify structure only; no decrypt, no write.
    Preview,
    /// Verify decryption + hashes and compute the diff; **no write** (default).
    DryRun,
    /// Apply (the caller writes the returned assets); never a silent overwrite.
    Commit,
}

/// An asset ready to write into a library (returned only on `Commit`): its records, and what its
/// original decrypts to. The original itself is never held: [`BackupArtifact::write_plaintext`]
/// streams it.
#[derive(Debug, Clone)]
pub struct RestoredAsset {
    /// Album id.
    pub album_id: Uuid,
    /// Asset id.
    pub asset_id: Uuid,
    /// SHA-256 of the original's plaintext, as the verifying pass decrypted it.
    pub plaintext_hash: Hash32,
    /// The original's plaintext length in bytes, the one its head manifest signs.
    pub plaintext_size: u64,
    /// The metadata blob (still encrypted; written verbatim).
    pub metadata_blob: Vec<u8>,
    /// The sealed metadata blob the chain's `create` binds, when the artifact carried one that
    /// answers the create's `metadata_blob_hash` (empty otherwise: an artifact from before the
    /// entry existed, an asset whose create binds its current blob, or a carried blob that did
    /// not answer, which is dropped with a warning) — kept beside the chain on commit.
    pub create_metadata_blob: Vec<u8>,
    /// The provenance chain.
    pub provenance: Vec<ProvenanceRecord>,
    /// The asset's custody-receipt log (`{uuid}.receipts.cbor` bytes; empty if the artifact
    /// carried none) — written back beside the provenance chain on commit.
    pub receipts: Vec<u8>,
    /// The asset's signed storage-attestation log (`{uuid}.attestations.cbor` bytes; empty if
    /// the artifact carried none) — written back beside the receipts on commit.
    pub attestations: Vec<u8>,
}

/// The outcome of a restore (chain-reconciliation; newer local state always wins).
#[derive(Debug, Default)]
pub struct RestoreReport {
    /// Entries whose content hash (and, past preview, decryption) verified.
    pub verified: usize,
    /// Assets absent locally — applied on commit.
    pub would_add: Vec<Uuid>,
    /// Assets already current locally — no-op.
    pub identical: Vec<Uuid>,
    /// Assets whose local head differs — not applied (quarantined for explicit merge).
    pub conflicts: Vec<Uuid>,
    /// The assets to write (populated only on `Commit`).
    pub applied: Vec<RestoredAsset>,
}

/// What the verifying pass learned of one asset's original: how to open it again, and what it
/// opened to.
struct OpenedOriginal {
    /// Its `blobs/` entry.
    path: String,
    file_key: Zeroizing<[u8; 32]>,
    id: StreamId,
    key_commitment: Hash32,
    plaintext_hash: Hash32,
    plaintext_size: u64,
}

/// A writer that keeps only the digest and the length of what it is given.
#[derive(Default)]
struct Digest {
    hasher: Sha256Hasher,
    len: u64,
}

impl Write for Digest {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hasher.update(buf);
        self.len += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// An original being decrypted by the verifying pass, its plaintext digested and discarded.
struct Checking {
    asset_id: Uuid,
    original: OpenedOriginal,
    /// `None` once a chunk failed to authenticate; the body is still hashed to its end.
    decryptor: Option<StreamDecryptor<Digest>>,
}

impl Checking {
    fn new(asset_id: Uuid, original: OpenedOriginal) -> Self {
        let decryptor = StreamDecryptor::new(&original.file_key, &original.id, Digest::default())
            .with_commitment(original.key_commitment);
        Self {
            asset_id,
            original,
            decryptor: Some(decryptor),
        }
    }

    fn update(&mut self, ciphertext: &[u8]) {
        if let Some(decryptor) = &mut self.decryptor
            && decryptor.update(ciphertext).is_err()
        {
            self.decryptor = None;
        }
    }

    /// The original with its plaintext's digest, when every tag held and it is as long as signed.
    fn finish(self) -> (Uuid, Result<OpenedOriginal, BackupError>) {
        let Some(digest) = self.decryptor.and_then(|d| d.finish().ok()) else {
            return (
                self.asset_id,
                Err(BackupError::Auth("asset decryption failed")),
            );
        };
        if digest.len != self.original.plaintext_size {
            return (
                self.asset_id,
                Err(BackupError::Auth(
                    "asset plaintext is not the length its manifest signs",
                )),
            );
        }
        (
            self.asset_id,
            Ok(OpenedOriginal {
                plaintext_hash: digest.hasher.finalize(),
                ..self.original
            }),
        )
    }
}

/// A verified, opened backup artifact, ready to restore.
///
/// `S` is where the artifact lives, a file or bytes in memory, and stays open for the commit: the
/// originals are read from it a second time ([`write_plaintext`](Self::write_plaintext)). What
/// is held is the MANIFEST, the keys, the album and label records and one line per asset; an
/// asset's own records are read when it is restored.
pub struct BackupArtifact<S> {
    entries: Entries<S>,
    originals: BTreeMap<Uuid, Result<OpenedOriginal, BackupError>>,
    ledger: BTreeMap<(Uuid, u32), [u8; 32]>,
    authorities: BTreeMap<Uuid, SignedEpochLedger>,
    docs: Vec<BackupDoc>,
    attestation_key_pins: Option<Vec<u8>>,
    core: ManifestCore,
}

impl<S> std::fmt::Debug for BackupArtifact<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupArtifact")
            .field("entries", &self.core.entries.len())
            .field("assets", &self.core.provenance_heads.len())
            .finish_non_exhaustive()
    }
}

impl<S> Drop for BackupArtifact<S> {
    fn drop(&mut self) {
        for amk in self.ledger.values_mut() {
            amk.zeroize();
        }
    }
}

/// A read of an entry the verifying pass already accepted: a mismatch now is not corruption but
/// an artifact that changed under the restore.
fn changed_since(error: BackupError) -> BackupError {
    match error {
        BackupError::Corrupt(entry) => {
            tracing::error!(entry, "backup: the artifact changed after it was verified");
            BackupError::Changed(entry)
        }
        other => other,
    }
}

/// Where the key an artifact's exporter signed with is looked up.
pub trait Exporters {
    /// The signing key held for `device`, or `None` when it is not one of them.
    fn key_of(&self, device: &Uuid) -> Option<&HybridVerifyingKey>;
}

/// A restore's source: the account's directory, which the caller has verified.
impl Exporters for DeviceDirectory {
    fn key_of(&self, device: &Uuid) -> Option<&HybridVerifyingKey> {
        self.device(device).map(|entry| &entry.dsk_public)
    }
}

/// The one device a session has already authenticated: a peer, or this device's own export.
impl Exporters for HybridVerifyingKey {
    fn key_of(&self, _device: &Uuid) -> Option<&HybridVerifyingKey> {
        Some(self)
    }
}

impl<'a> BackupArtifact<io::Cursor<&'a [u8]>> {
    /// [`open_from`](BackupArtifact::open_from) over an artifact already in memory.
    pub fn open(
        bytes: &'a [u8],
        passphrase: &[u8],
        exporters: &impl Exporters,
    ) -> Result<Self, BackupError> {
        Self::open_from(io::Cursor::new(bytes), passphrase, exporters)
    }
}

impl<S: Read + Seek> BackupArtifact<S> {
    /// Open and fully verify an artifact: HMAC (wrap key) + exporter signature + per-entry
    /// content hashes + AMK-ledger completeness + every tag of every original. The exporter's key
    /// is the one `exporters` holds for the device the authenticated MANIFEST names, so a restore
    /// passes its account's verified [`DeviceDirectory`] and an exporter that is not in it is
    /// [`BackupError::UnknownExporter`]. A revoked exporter's entry still verifies: the caller
    /// reports it from [`exporter_device`](Self::exporter_device).
    ///
    /// This is the first of a restore's two passes, and it reads each original once: hashed and
    /// decrypted together, a buffer at a time, its plaintext digested and discarded. An entry
    /// that does not hash as the MANIFEST says, or that the source ends inside, refuses the
    /// artifact. An original that hashes but does not decrypt is that asset's failure alone, and
    /// [`restored`](Self::restored) reports it.
    #[tracing::instrument(skip_all)]
    pub fn open_from(
        source: S,
        passphrase: &[u8],
        exporters: &impl Exporters,
    ) -> Result<Self, BackupError> {
        let mut entries = Entries::index(source)?;
        for path in ["VERSION", "MANIFEST.cbor"] {
            if !entries.holds(path) {
                return Err(BackupError::Format(format!("missing {path}")));
            }
        }
        let (salt, params) = parse_version(&entries.read_unauthenticated("VERSION")?)?;
        let manifest: Manifest = cbor::from_slice(&entries.read_unauthenticated("MANIFEST.cbor")?)
            .map_err(|e| BackupError::Format(e.to_string()))?;
        let keys = ArtifactKeys::derive(passphrase, &salt, params)?;
        let core_bytes = cbor::to_canonical_vec(&manifest.core).expect("manifest core serializes");

        // (1) HMAC under the MANIFEST key (catches tamper before any decrypt).
        keys.manifest_mac(&core_bytes)
            .verify_slice(&manifest.hmac)
            .map_err(|_| {
                BackupError::Auth("MANIFEST HMAC mismatch (tamper or wrong passphrase)")
            })?;
        // (2) Exporter hybrid signature (defeats a wrap-key thief), under the key held for the
        // device the MANIFEST names.
        let device = manifest.core.exporter_device;
        let exporter = exporters.key_of(&device).ok_or_else(|| {
            tracing::warn!(%device, "backup: the exporter is not in the device directory");
            BackupError::UnknownExporter(device)
        })?;
        if !exporter.verify(
            SignedKind::BackupManifest,
            &core_bytes,
            &manifest.exporter_sig,
        ) {
            return Err(BackupError::Auth("MANIFEST exporter signature invalid"));
        }
        // An authenticated manifest from a newer format is refused rather than half-read.
        if manifest.core.artifact_version > ARTIFACT_FORMAT_VERSION {
            return Err(BackupError::Format(format!(
                "artifact format {} is newer than this build supports ({ARTIFACT_FORMAT_VERSION})",
                manifest.core.artifact_version
            )));
        }
        let core = manifest.core;
        known_suite(Some(core.crypto_suite_id))?;
        entries.admit(&core)?;

        // (3) Unseal + load the AMK ledger.
        if !entries.holds(LEDGER_ENTRY) {
            return Err(BackupError::Format("missing AMK ledger".into()));
        }
        let ledger = keys.open_ledger(&entries.read(LEDGER_ENTRY)?)?;
        let ledger: BTreeMap<(Uuid, u32), [u8; 32]> = ledger
            .entries
            .iter()
            .map(|(album, epoch, amk)| ((*album, *epoch), *amk))
            .collect();

        // (4) Every remaining entry, once, in the order it lies in the artifact.
        let mut artifact = Self {
            entries,
            originals: BTreeMap::new(),
            ledger,
            authorities: BTreeMap::new(),
            docs: Vec::new(),
            attestation_key_pins: None,
            core,
        };
        let mut records = artifact.verify_entries()?;

        // (5) Decode + re-verify every album authority the (authenticated) manifest lists.
        artifact.authorities = load_authorities(&artifact.core, &records)?;

        // (6) Decode every album/stack label record the manifest lists; each must be sealed under
        // an AMK the ledger escrows.
        artifact.docs = load_docs(&artifact.core, &records, &artifact.ledger)?;

        // (7) The pinned attestation-key history, when the (authenticated) manifest lists one.
        // Its bytes were hash-checked in (4); the restore decodes them.
        artifact.attestation_key_pins = records.remove(ATTESTATION_KEY_PINS_ENTRY);
        tracing::debug!(
            ?artifact,
            unopenable = artifact.originals.values().filter(|o| o.is_err()).count(),
            "backup: artifact verified"
        );
        Ok(artifact)
    }

    /// The verifying pass over the entries: hash each, decrypt each asset's original as it is
    /// hashed, and return the library-wide records, which are small and decoded next.
    fn verify_entries(&mut self) -> Result<BTreeMap<String, Vec<u8>>, BackupError> {
        // What opens each original is in its asset's chain, so the chains come first.
        let mut originals: BTreeMap<String, Vec<(Uuid, OpenedOriginal)>> = BTreeMap::new();
        for (asset_id, _) in self.core.provenance_heads.clone() {
            match self.locate_original(&asset_id)? {
                Ok(original) => originals
                    .entry(original.path.clone())
                    .or_default()
                    .push((asset_id, original)),
                Err(error) => {
                    self.originals.insert(asset_id, Err(error));
                }
            }
        }

        let mut records = BTreeMap::new();
        for path in self.entries.in_order() {
            let library_wide = path.starts_with("authority/")
                || path.starts_with("docs/")
                || path == ATTESTATION_KEY_PINS_ENTRY;
            if library_wide {
                if path.starts_with("docs/") {
                    self.entries.hold_whole(&path)?;
                }
                let bytes = self.entries.read(&path)?;
                records.insert(path, bytes);
                continue;
            }
            // A decryptor holds two STREAM chunks, so each is made only as its entry comes up.
            let mut checking: Vec<Checking> = originals
                .remove(&path)
                .unwrap_or_default()
                .into_iter()
                .map(|(asset_id, original)| Checking::new(asset_id, original))
                .collect();
            self.entries.stream(&path, |chunk| {
                for check in &mut checking {
                    check.update(chunk);
                }
            })?;
            for check in checking {
                let (asset_id, opened) = check.finish();
                if let Err(error) = &opened {
                    tracing::warn!(%asset_id, %error, "backup: an original does not open");
                }
                self.originals.insert(asset_id, opened);
            }
        }
        Ok(records)
    }

    /// How `asset_id`'s original opens, from its chain's head and the ledger. The outer error
    /// refuses the artifact; the inner one is this asset's alone.
    #[allow(clippy::type_complexity)]
    fn locate_original(
        &mut self,
        asset_id: &Uuid,
    ) -> Result<Result<OpenedOriginal, BackupError>, BackupError> {
        let path = format!("provenance/{asset_id}");
        if !self.entries.holds(&path) {
            return Ok(Err(BackupError::Corrupt(format!(
                "missing provenance {asset_id}"
            ))));
        }
        let bytes = self.entries.read(&path)?;
        Ok(self.original_of(asset_id, &bytes))
    }

    /// The asset's half of [`locate_original`](Self::locate_original), over its chain's bytes.
    fn original_of(&self, asset_id: &Uuid, chain: &[u8]) -> Result<OpenedOriginal, BackupError> {
        let provenance: Vec<ProvenanceRecord> =
            cbor::from_slice(chain).map_err(|e| BackupError::Format(e.to_string()))?;
        let head = &provenance
            .last()
            .ok_or(BackupError::Auth("empty provenance chain"))?
            .manifest
            .core;
        let path = format!("blobs/{}", head.ciphertext_hash.to_hex());
        match self.entries.hash_of(&path) {
            None => {
                return Err(BackupError::Corrupt(format!(
                    "missing ciphertext for {asset_id}"
                )));
            }
            Some(hash) if hash != head.ciphertext_hash => {
                return Err(BackupError::Corrupt(format!(
                    "ciphertext hash for {asset_id}"
                )));
            }
            Some(_) => {}
        }
        let amk = self
            .ledger
            .get(&(head.album_id, head.file_key_epoch().0))
            .ok_or_else(|| {
                BackupError::AmkIncomplete(format!(
                    "album {} epoch {}",
                    head.album_id,
                    head.file_key_epoch().0
                ))
            })?;
        // Honour the head's `key_mode`: an adopted drop carries its key wrapped, not derived.
        let file_key = recover_file_key(&Amk::from_bytes(*amk), head)
            .map_err(|_| BackupError::Auth("asset file key recovery failed"))?;
        Ok(OpenedOriginal {
            path,
            file_key: Zeroizing::new(file_key),
            id: head.stream_id(),
            key_commitment: head.key_commitment,
            plaintext_hash: Hash32([0; 32]),
            plaintext_size: head.plaintext_size,
        })
    }

    /// Restore against a target library's current provenance heads (`asset_id -> head hash`).
    /// `Preview` reconciles only; `DryRun` (default) also fails on an asset whose original did
    /// not open; `Commit` returns the records of the assets to write, whose originals
    /// [`write_plaintext`](Self::write_plaintext) streams. Never overwrites newer local state.
    ///
    /// `Commit` holds every returned asset's records at once. A caller restoring a whole library
    /// takes a `Preview` and then [`restored`](Self::restored) one asset at a time.
    pub fn restore(
        &mut self,
        mode: RestoreMode,
        local_heads: &BTreeMap<Uuid, Hash32>,
    ) -> Result<RestoreReport, BackupError> {
        let mut report = RestoreReport::default();

        for (asset_id, head_hash) in &self.core.provenance_heads.clone() {
            report.verified += 1;

            // Reconcile against local state (newer local always wins; no silent overwrite).
            match local_heads.get(asset_id) {
                Some(local) if local == head_hash => {
                    report.identical.push(*asset_id);
                    continue;
                }
                Some(_) => {
                    report.conflicts.push(*asset_id);
                    continue;
                }
                None => report.would_add.push(*asset_id),
            }

            if mode == RestoreMode::Preview {
                continue;
            }

            self.original(asset_id)?;
            if mode == RestoreMode::Commit {
                report.applied.push(self.restored(asset_id)?);
            }
        }
        Ok(report)
    }

    /// The original the verifying pass opened for `asset_id`, or why it did not open.
    fn original(&self, asset_id: &Uuid) -> Result<&OpenedOriginal, BackupError> {
        self.originals
            .get(asset_id)
            .ok_or_else(|| BackupError::Corrupt(format!("no asset {asset_id}")))?
            .as_ref()
            .map_err(Clone::clone)
    }

    /// One asset's records, read back from the artifact and verified again.
    ///
    /// # Errors
    ///
    /// Why the asset's original did not open, when it did not: that is the asset's failure and
    /// the others still restore. [`BackupError::Changed`] when the artifact no longer holds what
    /// [`open_from`](Self::open_from) verified: nothing more of it can be trusted.
    pub fn restored(&mut self, asset_id: &Uuid) -> Result<RestoredAsset, BackupError> {
        let original = self.original(asset_id)?;
        let (plaintext_hash, plaintext_size) = (original.plaintext_hash, original.plaintext_size);
        let provenance = self
            .provenance_chain(asset_id)?
            .ok_or_else(|| BackupError::Corrupt(format!("missing provenance {asset_id}")))?;
        let album_id = provenance
            .last()
            .ok_or(BackupError::Auth("empty provenance chain"))?
            .manifest
            .core
            .album_id;
        let metadata_blob = self.record("meta", asset_id)?;
        let create_metadata_blob = self.create_metadata_blob(asset_id, &provenance)?;
        // The custody-receipt log and the signed storage-attestation log ride the artifact when
        // the exporter held one; an artifact without them restores empty logs.
        let receipts = self.record("receipts", asset_id)?;
        let attestations = self.record("attestations", asset_id)?;
        Ok(RestoredAsset {
            album_id,
            asset_id: *asset_id,
            plaintext_hash,
            plaintext_size,
            metadata_blob: metadata_blob.unwrap_or_default(),
            create_metadata_blob,
            provenance,
            receipts: receipts.unwrap_or_default(),
            attestations: attestations.unwrap_or_default(),
        })
    }

    /// Stream `asset_id`'s original, decrypted, into `out`: the committing pass, holding at most
    /// two STREAM chunks of it.
    ///
    /// Nothing the verifying pass found is taken on trust: every chunk's tag and the whole
    /// ciphertext's hash are checked again. What `out` holds is **unverified** until this returns
    /// `Ok`, so the caller writes to a temporary file and discards it on any error.
    ///
    /// # Errors
    ///
    /// As [`restored`](Self::restored), and [`BackupError::Format`] when `out` refuses a write.
    #[tracing::instrument(skip(self, out))]
    pub fn write_plaintext(
        &mut self,
        asset_id: &Uuid,
        out: &mut dyn Write,
    ) -> Result<(), BackupError> {
        let original = self.original(asset_id)?;
        let path = original.path.clone();
        let mut decryptor = StreamDecryptor::new(&original.file_key, &original.id, out)
            .with_commitment(original.key_commitment);
        let mut failed: Option<StreamError> = None;
        let streamed = self.entries.stream(&path, |chunk| {
            if failed.is_none() {
                failed = decryptor.update(chunk).err();
            }
        });
        let finished = match failed {
            Some(error) => Err(error),
            None => streamed
                .map_err(changed_since)
                .map(|()| decryptor.finish().map(drop))?,
        };
        finished.map_err(|error| match error {
            StreamError::Io(error) => BackupError::Format(format!("writing an original: {error}")),
            // The verifying pass opened it with this key, so whatever fails now has changed.
            _ => changed_since(BackupError::Corrupt(path)),
        })
    }

    /// An asset's `{role}/{asset_id}` record, when the artifact carries one.
    fn record(&mut self, role: &str, asset_id: &Uuid) -> Result<Option<Vec<u8>>, BackupError> {
        let path = format!("{role}/{asset_id}");
        if !self.entries.holds(&path) {
            return Ok(None);
        }
        if matches!(role, "meta" | "create-meta") {
            self.entries.hold_whole(&path)?;
        }
        self.entries.read(&path).map(Some).map_err(changed_since)
    }

    /// The `create-meta/{asset_id}` blob, when it answers the `metadata_blob_hash` the chain's
    /// `create` signed; empty otherwise.
    ///
    /// A carried blob that does not answer is dropped with a warning rather than refusing the
    /// restore: it only matters to uploading the create, and the asset, its chain and its current
    /// metadata restore without it. Checking it against the signed create (not only the
    /// manifest's entry hash) keeps a library from ever holding create bytes the server would
    /// refuse under that address.
    fn create_metadata_blob(
        &mut self,
        asset_id: &Uuid,
        provenance: &[ProvenanceRecord],
    ) -> Result<Vec<u8>, BackupError> {
        let Some(carried) = self.record("create-meta", asset_id)? else {
            return Ok(Vec::new());
        };
        let bound = provenance
            .first()
            .and_then(|create| create.manifest.core.metadata_blob_hash);
        if bound == Some(blob_ciphertext_hash(&carried)) {
            tracing::debug!(
                asset_id = %asset_id,
                bytes = carried.len(),
                "backup: the create's kept metadata blob restored"
            );
            return Ok(carried);
        }
        tracing::warn!(
            asset_id = %asset_id,
            create_binds_blob = bound.is_some(),
            "backup: the carried create metadata blob does not answer the create; dropped, and \
             the create cannot be uploaded from this library"
        );
        Ok(Vec::new())
    }

    /// The escrowed AMK rows this artifact carries: `(album_id, epoch, amk)`.
    ///
    /// The same row shape the durable album keystore holds
    /// ([`AmkRow`](crate::crypto::keys::AmkRow)), so folding a restore's recovered keys into a
    /// library's keystore is a `map`, not a translation table. This is the path by which a
    /// library that lost its album keys becomes able to read its photos again — the backup path
    /// is deliberately independent of the MLS ratchet (SSoT: [Keys]).
    ///
    /// Note what is *not* here: the write-tier and admin signing keys. Those are MLS-distributed
    /// capabilities, not escrowed secrets, so an album restored into a library that never held
    /// it is readable but not writable. Its public authority rides separately
    /// ([`authority_ledgers`](Self::authority_ledgers)), which is what makes it verifiable.
    ///
    /// [Keys]: https://docs/design/cryptography/album-keys/#album-master-keys-amks
    pub fn amk_rows(&self) -> Vec<(Uuid, u32, [u8; 32])> {
        self.ledger
            .iter()
            .map(|((album, epoch), amk)| (*album, *epoch, *amk))
            .collect()
    }

    /// Each album's public authority the artifact carries: the admin-signed epoch ledger, keyed
    /// by album id. Every ledger here was listed in the authenticated manifest, speaks for the
    /// album it is filed under, and re-verified its admin signature chain when the artifact opened.
    /// Empty for a format-1 artifact, which carried none.
    pub fn authority_ledgers(&self) -> &BTreeMap<Uuid, SignedEpochLedger> {
        &self.authorities
    }

    /// The sealed album and stack label records the artifact carries, each listed in the
    /// authenticated manifest and sealed under an AMK [`amk`](Self::amk) returns. Empty for an
    /// artifact exported before the records existed.
    pub fn docs(&self) -> &[BackupDoc] {
        &self.docs
    }

    /// The library's pinned attestation-key history the artifact carries
    /// (`.library/attestation-keys.cbor` bytes, verbatim), listed in the authenticated manifest.
    /// `None` for an artifact exported by a library that had pinned nothing, or before the pin
    /// rode the artifact; such an artifact restores exactly as it did before.
    pub fn attestation_key_pins(&self) -> Option<&[u8]> {
        self.attestation_key_pins.as_deref()
    }

    /// The escrowed AMK for `(album_id, epoch)`, if the ledger holds it.
    pub fn amk(&self, album_id: &Uuid, epoch: u32) -> Option<[u8; 32]> {
        self.ledger.get(&(*album_id, epoch)).copied()
    }

    /// The exporter device id recorded in the manifest (provenance: who exported).
    pub fn exporter_device(&self) -> Uuid {
        self.core.exporter_device
    }

    /// The `(asset_id, head_hash)` provenance heads the artifact carries — the same list
    /// [`restore`](Self::restore) reconciles against local state. Exposed so a chain-aware
    /// consumer (LAN peering) can decide *forward-update vs. stale* per asset
    /// before restoring, rather than treating every differing head as an opaque conflict.
    pub fn provenance_heads(&self) -> &[(Uuid, Hash32)] {
        &self.core.provenance_heads
    }

    /// The full provenance chain (oldest first) the artifact carries for `asset_id`, decoded
    /// from its `provenance/{asset_id}` entry. `None` when the artifact carries no such asset.
    ///
    /// Peering walks this chain to distinguish a **forward** artifact (whose chain contains the
    /// receiver's current head as an ancestor — safe to adopt) from a **stale** one (whose head
    /// the receiver has already superseded — quarantined, never applied). The bytes are read back
    /// from the artifact and verified again.
    pub fn provenance_chain(
        &mut self,
        asset_id: &Uuid,
    ) -> Result<Option<Vec<ProvenanceRecord>>, BackupError> {
        match self.record("provenance", asset_id)? {
            Some(bytes) => {
                let chain: Vec<ProvenanceRecord> =
                    cbor::from_slice(&bytes).map_err(|e| BackupError::Format(e.to_string()))?;
                Ok(Some(chain))
            }
            None => Ok(None),
        }
    }
}

/// Decode every `authority/{album_id}` entry the manifest lists (the manifest is authenticated
/// by this point, so a file the manifest does not name is ignored, never trusted), and refuse a
/// ledger filed under the wrong album or whose admin signature chain does not re-verify.
fn load_authorities(
    core: &ManifestCore,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<BTreeMap<Uuid, SignedEpochLedger>, BackupError> {
    let mut out = BTreeMap::new();
    for entry in &core.entries {
        let Some(album) = entry.path.strip_prefix("authority/") else {
            continue;
        };
        let album_id = Uuid::parse_str(album)
            .map_err(|_| BackupError::Format(format!("bad authority entry {}", entry.path)))?;
        let bytes = files
            .get(&entry.path)
            .ok_or_else(|| BackupError::Corrupt(format!("missing entry {}", entry.path)))?;
        let ledger: SignedEpochLedger =
            cbor::from_slice(bytes).map_err(|e| BackupError::Format(e.to_string()))?;
        if ledger.album_id != album_id {
            return Err(BackupError::Auth(
                "authority ledger filed under another album",
            ));
        }
        if ReferenceAuthority::from_ledger(&ledger, &BTreeSet::new()).is_none() {
            return Err(BackupError::Auth(
                "authority ledger failed admin-chain verification",
            ));
        }
        tracing::debug!(
            album_id = %album_id,
            epochs = ledger.entries.len(),
            "backup: album authority ledger verified"
        );
        out.insert(album_id, ledger);
    }
    Ok(out)
}

/// Decode every `docs/{kind}/{doc_id}` entry the (authenticated) manifest lists, refusing one
/// whose path is malformed or whose sealing AMK the ledger does not escrow.
fn load_docs(
    core: &ManifestCore,
    files: &BTreeMap<String, Vec<u8>>,
    ledger: &BTreeMap<(Uuid, u32), [u8; 32]>,
) -> Result<Vec<BackupDoc>, BackupError> {
    let mut out = Vec::new();
    for entry in &core.entries {
        let Some(rest) = entry.path.strip_prefix("docs/") else {
            continue;
        };
        let bad = || BackupError::Format(format!("bad doc entry {}", entry.path));
        let (kind, id) = rest.split_once('/').ok_or_else(bad)?;
        let kind = BackupDocKind::from_path_segment(kind).ok_or_else(bad)?;
        let doc_id = Uuid::parse_str(id).map_err(|_| bad())?;
        let bytes = files
            .get(&entry.path)
            .ok_or_else(|| BackupError::Corrupt(format!("missing entry {}", entry.path)))?;
        let body: DocEntry =
            cbor::from_slice(bytes).map_err(|e| BackupError::Format(e.to_string()))?;
        if !ledger.contains_key(&(body.album_id, body.amk_version)) {
            return Err(BackupError::AmkIncomplete(format!(
                "album {} epoch {} (doc {})",
                body.album_id, body.amk_version, entry.path
            )));
        }
        out.push(BackupDoc {
            kind,
            doc_id,
            album_id: body.album_id,
            amk_version: body.amk_version,
            sealed: body.sealed,
        });
    }
    tracing::debug!(docs = out.len(), "backup: label records loaded");
    Ok(out)
}

#[cfg(test)]
mod tests;
