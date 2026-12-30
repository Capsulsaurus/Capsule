//! The per-asset **upload bundle** — everything a network layer needs to push one managed
//! asset to a server, and nothing of the [`Workspace`] itself.
//!
//! Clients store plaintext locally; the ciphertext that crosses a boundary is re-derived on
//! demand from the manifest's recorded `nonce_prefix` (the same trick
//! [`export_backup`](Workspace::export_backup) has always used, and which now runs through
//! this one accessor so there is exactly one copy of that crypto).
//!
//! The bundle is read out of a *committed* asset, so a push is a pass over the library after the
//! import. A streaming import runs the same pass one asset at a time, through
//! [`AssetUploader`](crate::import::AssetUploader).

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};

use capsule_core::cbor;
use capsule_core::crypto::encryption::{
    AssetEncryption, CIPHERTEXT_CHUNK, CiphertextReader, HEADER_LEN, StreamError, StreamId,
    TAG_LEN, blob_ciphertext_hash, ciphertext_len, rederive_asset,
};
use capsule_core::crypto::hash::{self, Hash32};
use capsule_core::crypto::provenance::{
    Action, DerivativeManifest, DerivativeRole, KeyMode, ManifestCore,
};
use capsule_core::derivative_format::{
    DerivativeFormat, is_original_marker, verify_derivative_format,
};
use uuid::Uuid;

use super::derivatives::local_tiers;
use super::{AlbumKeys, AssetState, LifecycleError, Result, Workspace, media_dir, original_error};
use crate::bounded::read_whole;
use crate::db::upload_guard::UploadGuardRow;
use crate::library::load_receipts;
use crate::library::media_name::Record;
use crate::utils::paths::{sync_dir, sync_file};

/// The original media types the upload protocol's closed `content_type` enum names for this
/// protocol version (server-side validation, invariant 5). Every other blob — and every
/// original whose type is not here — declares [`OPAQUE_CONTENT_TYPE`], which the enum also
/// names.
///
/// The enum is closed per protocol version, so it cannot name every format a user owns. An
/// original is never refused for its type (SSoT: thumbnails § Media Is Rawshift's): a RAW, an
/// AVI, a Matroska video or a file of no known kind uploads as opaque bytes, and its true type
/// travels inside the encrypted sidecar, where a restore reads it back. The E2E suite fails if
/// this list names a type the server's default enum does not.
pub const WIRE_ORIGINAL_CONTENT_TYPES: &[&str] = &[
    "image/jpeg",
    "image/png",
    "image/heic",
    "image/heif",
    "image/webp",
    "image/avif",
    "image/jxl",
    "image/gif",
    "image/tiff",
    "video/mp4",
    "video/quicktime",
    "video/webm",
];

/// The `content_type` of a blob the server is not told the kind of.
pub const OPAQUE_CONTENT_TYPE: &str = "application/octet-stream";

/// The `content_type` an original of media type `content_type` declares on the wire: itself
/// when the protocol's closed enum names it, [`OPAQUE_CONTENT_TYPE`] otherwise.
#[must_use]
pub fn wire_content_type(content_type: &str) -> &str {
    if WIRE_ORIGINAL_CONTENT_TYPES.contains(&content_type) {
        content_type
    } else {
        OPAQUE_CONTENT_TYPE
    }
}

/// The media type a sender states for a file that begins with `head` and is called `name`: what its
/// header says, else what its suffix does, as an import types one.
#[must_use]
pub fn guess_content_type(head: &[u8], name: &str) -> String {
    let ext = Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let guessed = capsule_core::media::StillFormat::detect(head, &ext).map_or_else(
        || super::import::content_type_for(&ext),
        |still| still.mime().to_owned(),
    );
    wire_content_type(&guessed).to_owned()
}

/// One derivative blob of an asset bundle: the **ciphertext** plus the content address its
/// signed [`DerivativeManifest`] committed to.
#[derive(Debug, Clone)]
pub struct DerivativeBlob {
    /// Which derivative this is (`thumbnail` / `preview` / `embedding`).
    pub role: DerivativeRole,
    /// The derivative's MIME/format string, e.g. `image/avif`.
    pub format: String,
    /// The AMK epoch the derivative manifest was authorized under, when it recorded one.
    pub amk_version: Option<u32>,
    /// The derivative's transferable bytes — **ciphertext**, re-derived from the plaintext the
    /// library holds using the nonce prefix the manifest recorded. Derivative bytes are
    /// encrypted client-side exactly like the original
    /// ([Encryption](https://docs/design/cryptography/encryption/)).
    pub bytes: Vec<u8>,
    /// The content address the signed derivative manifest committed to.
    pub ciphertext_hash: Hash32,
}

/// Everything needed to push one managed asset: its identity, the re-derived original
/// ciphertext, the exact sealed metadata blob, any derivative blobs, and the manifest-envelope
/// projection fields the server validates. Carries no [`Workspace`] internals and no album key
/// material — the AMK never leaves the workspace. The one secret it holds is the original's
/// per-file key, privately inside [`OriginalCiphertext`], which can open that one file and
/// nothing else.
///
/// Every field maps one-for-one onto the upload protocol's `POST /upload` body
/// (`capsule_sdk::push` owns that mapping).
#[derive(Debug, Clone)]
pub struct UploadBundle {
    /// The asset id — equal to the manifest's `file_id`.
    pub asset_id: Uuid,
    /// The album the asset belongs to.
    pub album_id: Uuid,
    /// How long the album keeps a deleted photo by default, in seconds: the server is told when it
    /// is told of the album.
    pub album_retention_secs: u64,
    /// The primitive bundle the manifest was produced under.
    pub crypto_suite_id: u16,
    /// The date-based wire protocol version the manifest is pinned to.
    pub protocol_version: String,
    /// The AMK epoch the asset is sealed under.
    pub amk_version: u32,
    /// The original's ciphertext, re-derived on demand from the plaintext on disk and the
    /// manifest's recorded `nonce_prefix`. It is never held whole: see [`OriginalCiphertext`].
    pub original: OriginalCiphertext,
    /// The original ciphertext's content address (equal to the manifest's `ciphertext_hash`).
    pub ciphertext_hash: Hash32,
    /// Total plaintext byte length of the original.
    pub plaintext_size: u64,
    /// Plaintext bytes per STREAM chunk.
    pub chunk_size: u32,
    /// The original's `content_type` **as declared on the wire**: the signed sidecar's MIME
    /// type when the upload protocol's closed enum names it, otherwise the opaque
    /// `application/octet-stream` ([`wire_content_type`]). The sidecar keeps the true type;
    /// this is only what the server is told.
    pub content_type: String,
    /// How the file key is obtained (`derived` / `wrapped`).
    pub key_mode: KeyMode,
    /// The **exact** sealed metadata-blob wire bytes the manifest commits to.
    pub metadata_blob: Vec<u8>,
    /// The **exact** provenance-blob wire bytes: the canonical CBOR of the chain's `create`
    /// [`ProvenanceRecord`](capsule_core::crypto::provenance::ProvenanceRecord), its genesis.
    /// The records after it are not uploaded: they reach the server as lifecycle ops once it
    /// has indexed this one.
    ///
    /// This is the asset's *envelope object* — the `provenance` blob of
    /// [provenance.md § Physical Storage](https://docs/design/cryptography/provenance/#physical-storage),
    /// stored by the server verbatim and served back unchanged on the sync feed. It is the
    /// record and not the bare manifest because the server's chain head is the SHA-256 of these
    /// bytes, while a client's next `prior_provenance_hash` is `record_hash()` — the digest of
    /// the canonical record — so no other encoding lets a later lifecycle op chain onto what
    /// this upload established. The manifest travels inside it, canonically encoded and
    /// therefore byte-identical to its own signed bytes: "the signed bytes are the served
    /// bytes" holds through the wrapper.
    ///
    /// Always present, unlike [`metadata_blob_hash`](Self::metadata_blob_hash): a managed asset
    /// always has a create record, even when it binds no metadata blob.
    pub provenance_blob: Vec<u8>,
    /// The content address of the sealed metadata blob, when the create binds one.
    pub metadata_blob_hash: Option<Hash32>,
    /// The asset's derivative blobs, if any were generated and persisted.
    pub derivatives: Vec<DerivativeBlob>,
    /// The **exact** `derivative_manifest`-blob wire bytes: the canonical CBOR of each signed
    /// [`DerivativeManifest`] a receiver needs to open this bundle's derivative tiers (#556).
    ///
    /// One per shipped [`DerivativeBlob`], in the order the library recorded them. A manifest whose
    /// derivative is skipped is skipped with it, so nothing here names a blob the bundle does not
    /// carry. A `format = "original"` marker is local and never here: a receiver reads from the
    /// sidecar's `dimensions` that the original is the tier.
    ///
    /// Signed CBOR, not ciphertext: like [`Self::provenance_blob`] it is deliberately
    /// server-visible (it holds no plaintext secret by construction), and it is served back
    /// unchanged so the receiver verifies the bytes the producer signed.
    pub derivative_manifests: Vec<Vec<u8>>,
    /// The authoring user.
    pub created_by_user: Uuid,
    /// The authoring device.
    pub created_by_device: Uuid,
    /// The exact client build that authored the create manifest.
    pub client_version: String,
    /// RFC3339 authoring timestamp of the create manifest.
    pub timestamp: String,
    /// The create manifest's lifecycle action: `create`.
    pub action: Action,
    /// The create manifest's prior-provenance link: null, as for every `create`.
    pub prior_provenance_hash: Option<Hash32>,
    /// The create manifest's retention floor: unset, as it is set only for `delete`.
    pub retention_until: Option<String>,
}

impl UploadBundle {
    /// The original ciphertext's size in bytes — what `POST /upload` declares as `size` for
    /// the original blob.
    #[must_use]
    pub fn ciphertext_size(&self) -> u64 {
        self.original.size()
    }
}

/// The original's ciphertext as a **source**, not a buffer: the plaintext's path on disk, the
/// per-file key and the nonce prefix the signed manifest recorded.
///
/// Every read re-derives the requested ciphertext window from the plaintext
/// ([`CiphertextReader`]), so pushing an original holds one transfer window of it, never the
/// file — an original may be as large as the server accepts (4 GiB) and the device it is pushed
/// from may be a phone. The bytes it yields are the bytes [`Workspace::upload_bundle`] verified
/// against the manifest's `ciphertext_hash` when it built the bundle.
///
/// It carries the two source guards of
/// [Encryption — Encryption Workflow](https://docs/design/cryptography/encryption/#encryption-workflow),
/// both recorded by the hashing pass that verified it:
///
/// - **Source identity**, best effort: the plaintext file's length, modification time and, on
///   Unix, inode and status-change time as they stood when that pass began, so
///   [`check_unchanged`](Self::check_unchanged) answers cheaply whether the file is still the one
///   verified.
/// - **Chunk tags**, authoritative: every STREAM chunk's authentication tag.
///   [`read_at`](Self::read_at) re-derives every whole chunk a window touches and refuses the
///   read when any tag differs from the recorded one, so a window it returns is made only of
///   chunks byte-identical to the verified ciphertext's, and re-sending it puts no second
///   ciphertext under a nonce, whatever happened to the file.
#[derive(Clone)]
pub struct OriginalCiphertext {
    path: PathBuf,
    file_key: [u8; 32],
    id: StreamId,
    plaintext_size: u64,
    /// The content address its manifest records. A re-derivation that differs is refused.
    recorded: hash::Hash32,
    identity: FileIdentity,
    /// Every STREAM chunk's tag, in chunk order, as the verifying pass sealed it.
    tags: Arc<[ChunkTag]>,
}

/// One STREAM chunk's authentication tag.
type ChunkTag = [u8; TAG_LEN];

/// A writer that passes a STREAM blob through to `inner` and records the tag that ends
/// each chunk after the header: the last [`TAG_LEN`] bytes of every [`CIPHERTEXT_CHUNK`], and of the shorter
/// final chunk.
struct TagRecorder<W> {
    inner: W,
    /// Header bytes still to come.
    header: usize,
    /// Chunk bytes seen so far.
    offset: u64,
    /// The last (up to [`TAG_LEN`]) bytes of the chunk being written.
    tail: Vec<u8>,
    tags: Vec<ChunkTag>,
}

impl<W: Write> TagRecorder<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            header: HEADER_LEN,
            offset: 0,
            tail: Vec::with_capacity(TAG_LEN),
            tags: Vec::new(),
        }
    }

    fn record(&mut self, mut bytes: &[u8]) {
        let skipped = self.header.min(bytes.len());
        self.header -= skipped;
        bytes = &bytes[skipped..];
        while !bytes.is_empty() {
            let in_chunk = (self.offset % CIPHERTEXT_CHUNK as u64) as usize;
            let room = CIPHERTEXT_CHUNK - in_chunk;
            let (piece, rest) = bytes.split_at(room.min(bytes.len()));
            if piece.len() >= TAG_LEN {
                self.tail.clear();
                self.tail.extend_from_slice(&piece[piece.len() - TAG_LEN..]);
            } else {
                self.tail.extend_from_slice(piece);
                let excess = self.tail.len().saturating_sub(TAG_LEN);
                self.tail.drain(..excess);
            }
            self.offset += piece.len() as u64;
            if piece.len() == room {
                self.close_chunk();
            }
            bytes = rest;
        }
    }

    fn close_chunk(&mut self) {
        let mut tag = [0u8; TAG_LEN];
        tag.copy_from_slice(&self.tail);
        self.tags.push(tag);
        self.tail.clear();
    }

    /// The tags of every chunk written, closing a final chunk shorter than a whole one.
    fn finish(mut self) -> io::Result<Vec<ChunkTag>> {
        match self.tail.len() {
            0 => {}
            TAG_LEN => self.close_chunk(),
            short => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("a STREAM chunk ended {short} bytes in, shorter than its tag"),
                ));
            }
        }
        Ok(self.tags)
    }
}

impl<W: Write> Write for TagRecorder<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.record(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// The plaintext on disk is no longer the file an [`OriginalCiphertext`] was verified from.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the original changed on disk since its ciphertext was verified: {reason}")]
pub struct OriginalChanged {
    /// What differs, in English, for logs.
    pub reason: String,
}

/// What a plaintext file looked like on disk: its length, its modification time and, on Unix,
/// its device and inode (a file replaced by a rename is another inode) and its status-change
/// time (which a write bumps even when the modification time is set back).
///
/// A cheap stand-in for the content: an edit that keeps every one of these is not seen. The
/// per-chunk authentication tags recorded beside it close that gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileIdentity {
    len: u64,
    modified: Option<std::time::SystemTime>,
    file_id: Option<(u64, u64)>,
    status_changed: Option<(i64, i64)>,
}

impl FileIdentity {
    /// The identity of the file at `path` now.
    pub(super) fn of(path: &std::path::Path) -> io::Result<Self> {
        let meta = fs::metadata(path)?;
        #[cfg(unix)]
        let (file_id, status_changed) = {
            use std::os::unix::fs::MetadataExt as _;
            (
                Some((meta.dev(), meta.ino())),
                Some((meta.ctime(), meta.ctime_nsec())),
            )
        };
        #[cfg(not(unix))]
        let (file_id, status_changed) = (None, None);
        Ok(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            file_id,
            status_changed,
        })
    }

    /// What differs between `self` (as recorded) and `now`, or `None` when nothing does.
    pub(super) fn difference(&self, now: &Self) -> Option<String> {
        if self.len != now.len {
            return Some(format!("its length is {} bytes, not {}", now.len, self.len));
        }
        if self.file_id != now.file_id {
            return Some("it was replaced by another file".to_owned());
        }
        if self.modified != now.modified {
            return Some("its modification time changed".to_owned());
        }
        if self.status_changed != now.status_changed {
            return Some("its status-change time changed".to_owned());
        }
        None
    }

    /// The modification time in nanoseconds since the Unix epoch, when it is representable.
    fn modified_ns(&self) -> Option<i64> {
        self.modified
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|since| i64::try_from(since.as_nanos()).ok())
    }

    /// The identity a persisted guard recorded. A modification time the row could not
    /// represent reads back as unknown.
    fn of_row(row: &UploadGuardRow) -> Self {
        Self {
            len: row.source_len as u64,
            modified: row
                .modified_ns
                .and_then(|ns| u64::try_from(ns).ok())
                .map(|ns| std::time::UNIX_EPOCH + std::time::Duration::from_nanos(ns)),
            file_id: row
                .file_dev
                .zip(row.file_ino)
                .map(|(dev, ino)| (dev as u64, ino as u64)),
            status_changed: row.ctime_secs.zip(row.ctime_nanos),
        }
    }
}

impl std::fmt::Debug for OriginalCiphertext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OriginalCiphertext")
            .field("path", &self.path)
            .field("file_key", &"<redacted>")
            .field("plaintext_size", &self.plaintext_size)
            .field("chunk_tags", &self.tags.len())
            .finish_non_exhaustive()
    }
}

impl OriginalCiphertext {
    /// The source over the plaintext at `path`, after one hashing pass over it: the file's
    /// identity is recorded first, so a change made during the pass differs from it, then the
    /// ciphertext is derived once, recording every chunk's tag. A pass that does not come to
    /// `recorded`, the address the signed manifest names, is [`StreamError::NotTheRecorded`]; the
    /// guards kept are those of the bytes it hashed.
    fn seal(
        path: PathBuf,
        file_key: [u8; 32],
        id: StreamId,
        plaintext_size: u64,
        recorded: hash::Hash32,
    ) -> std::result::Result<Self, StreamError> {
        let identity = FileIdentity::of(&path)?;
        let mut recorder = TagRecorder::new(io::sink());
        rederive(&path, &file_key, id, &recorded, &mut recorder)?;
        let tags = recorder.finish()?;
        Ok(Self {
            path,
            file_key,
            id,
            plaintext_size,
            recorded,
            identity,
            tags: tags.into(),
        })
    }

    /// The guard row this original persists for `asset_id`, recorded at `recorded_at`.
    fn guard_row(&self, asset_id: &Uuid, recorded_at: i64) -> UploadGuardRow {
        UploadGuardRow {
            asset_id: asset_id.to_string(),
            nonce_prefix: self.id.nonce_prefix.to_vec(),
            plaintext_size: self.plaintext_size as i64,
            source_len: self.identity.len as i64,
            modified_ns: self.identity.modified_ns(),
            file_dev: self.identity.file_id.map(|(dev, _)| dev as i64),
            file_ino: self.identity.file_id.map(|(_, ino)| ino as i64),
            ctime_secs: self.identity.status_changed.map(|(secs, _)| secs),
            ctime_nanos: self.identity.status_changed.map(|(_, nanos)| nanos),
            chunk_tags: self.tags.iter().flatten().copied().collect(),
            recorded_at,
        }
    }

    /// Whether the plaintext on disk is still the file this ciphertext was verified from: the
    /// same length, modification time and (on Unix) inode and status-change time. One `stat`,
    /// cheap enough to run before every window is read and again after.
    ///
    /// `Ok` is a positive claim that every window read while it holds is the window read
    /// before, up to one limit: an edit that keeps every one of those attributes is not seen.
    ///
    /// # Errors
    ///
    /// [`OriginalChanged`] naming what differs, or that the file can no longer be read.
    pub fn check_unchanged(&self) -> std::result::Result<(), OriginalChanged> {
        let now = FileIdentity::of(&self.path).map_err(|error| OriginalChanged {
            reason: format!("it can no longer be read: {error}"),
        })?;
        match self.identity.difference(&now) {
            None => Ok(()),
            Some(reason) => {
                tracing::warn!(path = %self.path.display(), %reason, "the original changed on disk since its ciphertext was verified");
                Err(OriginalChanged { reason })
            }
        }
    }

    /// The ciphertext's length in bytes — what `POST /upload` declares as `size`.
    #[must_use]
    pub fn size(&self) -> u64 {
        ciphertext_len(self.plaintext_size)
    }

    /// The ciphertext bytes `[offset, offset + len)`, clamped to the end, cut from whole STREAM
    /// chunks each checked against the tag the verifying pass recorded. Memory is the window
    /// plus one STREAM chunk.
    ///
    /// # Errors
    ///
    /// An [`io::Error`] carrying [`OriginalChanged`] (`io::Error::other`) when a chunk the window
    /// touches re-derives to a tag other than the recorded one: the plaintext under it changed,
    /// and none of the window is returned. Any other read failure as it occurred.
    #[tracing::instrument(level = "trace", skip(self), fields(path = %self.path.display()))]
    pub fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let file = fs::File::open(&self.path)?;
        CiphertextReader::new(
            &self.file_key,
            &self.id,
            file,
            self.plaintext_size,
            &self.tags,
        )
        .read_at(offset, len)
        .map_err(|error| match error {
            StreamError::Io(io) => io,
            StreamError::NotTheRecorded => {
                tracing::warn!(path = %self.path.display(), offset, len, "the original changed on disk since its ciphertext was verified; refusing the read");
                io::Error::other(OriginalChanged {
                    reason: "a STREAM chunk re-derived to another authentication tag".to_owned(),
                })
            }
            other => io::Error::other(other),
        })
    }

    /// How many STREAM chunk tags this original's guard holds: one per chunk of the verified
    /// ciphertext. For logs and diagnostics.
    #[must_use]
    pub fn chunk_tags(&self) -> usize {
        self.tags.len()
    }

    /// Stream the whole ciphertext into `writer`, one STREAM chunk at a time, and return its
    /// content address, which is the recorded one: a plaintext that changed is an error, and what
    /// `writer` holds is then to be discarded.
    pub fn write_to<W: Write>(&self, writer: W) -> io::Result<hash::Hash32> {
        rederive(&self.path, &self.file_key, self.id, &self.recorded, writer)
            .map(|derived| derived.ciphertext_hash)
            .map_err(|error| match error {
                StreamError::Io(io) => io,
                StreamError::NotTheRecorded => io::Error::new(
                    io::ErrorKind::InvalidData,
                    OriginalChanged {
                        reason: "it no longer seals to the recorded ciphertext".to_owned(),
                    },
                ),
                other => io::Error::other(other),
            })
    }

    /// The whole ciphertext in memory. For small originals and tests only: it is exactly the
    /// buffer this type exists to avoid.
    pub fn to_vec(&self) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(usize::try_from(self.size()).unwrap_or(0));
        self.write_to(&mut out)?;
        Ok(out)
    }
}

/// Derive the ciphertext at `recorded` again from the plaintext at `path`.
fn rederive<W: Write>(
    path: &std::path::Path,
    file_key: &[u8; 32],
    id: StreamId,
    recorded: &hash::Hash32,
    writer: W,
) -> std::result::Result<AssetEncryption, StreamError> {
    let file = io::BufReader::new(fs::File::open(path)?);
    rederive_asset(file_key, id, recorded, file, writer)
}

/// A backup export streams the original into the artifact through [`OriginalCiphertext::write_to`],
/// one STREAM chunk at a time, exactly as a push reads it.
impl capsule_core::backup::CiphertextSource for OriginalCiphertext {
    fn size(&self) -> u64 {
        OriginalCiphertext::size(self)
    }

    fn write_to(&self, writer: &mut dyn Write) -> io::Result<hash::Hash32> {
        OriginalCiphertext::write_to(self, writer)
    }
}

impl Workspace {
    /// Build the [`UploadBundle`] for one managed asset: its **`create` record** and the bytes
    /// that record commits to.
    ///
    /// An upload establishes an asset on the server, and the server takes nothing but a
    /// `create` through it. So the bundle carries the chain's genesis whatever the chain holds
    /// now: an asset deleted and restored, or edited, before its first upload is uploaded as the
    /// create it began as, and every record after it reaches the server as a lifecycle op once
    /// the create is indexed (Organization — Deletion State Machine, "Held records").
    ///
    /// Re-derives the original ciphertext from the create's recorded `nonce_prefix` (clients
    /// hold plaintext; ciphertext is regenerated deterministically) and gates it on the
    /// manifest's own content address, so a bundle that reaches the network is one the signed
    /// manifest vouches for. The sealed metadata blob the create binds is carried verbatim — it
    /// cannot be regenerated, because `seal_metadata_blob` draws a fresh nonce per call — so an
    /// asset edited since its import carries the copy its first edit kept, not its current blob.
    ///
    /// A preview the import left for later is made first, unless a server has the asset already.
    /// The derivatives the bundle carries, and the record of them, are flushed before it is
    /// returned: a server may have their manifests long before a receipt says so, and what a power
    /// cut tore afterwards could only be replaced by a second chain, which receivers refuse.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::CreateMetadataSuperseded`] when the create binds a metadata blob the
    /// library no longer holds: an edit made before the library kept that blob replaced it.
    /// [`LifecycleError::CiphertextMismatch`] when the plaintext on disk no longer re-derives to
    /// the signed ciphertext. [`LifecycleError::Db`] when the original's source guard cannot be
    /// persisted, and [`LifecycleError::Io`] when the derivatives cannot be flushed.
    ///
    /// The hashing pass that verifies the original records its source guards (identity and
    /// every STREAM chunk's tag), and the bundle persists them in the catalog until
    /// [`release_upload_guard`](Self::release_upload_guard) or a purge forgets them.
    #[tracing::instrument(skip(self), fields(asset_id = %asset_id))]
    pub fn upload_bundle(&self, asset_id: &Uuid) -> Result<UploadBundle> {
        let asset = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        self.make_missing_before_upload(asset);
        let album = self.album(&asset.album_id)?;
        let create_record = asset
            .chain
            .records()
            .first()
            .expect("provenance chain is never empty");
        let create = &create_record.manifest.core;
        // The envelope object, encoded once here so the SDK ladder and the FFI hand the wire
        // the same bytes. Canonical by construction: `record_hash()` is defined as the digest
        // of exactly this encoding, which is what makes the server's chain head and a client's
        // next `prior_provenance_hash` the same value.
        let provenance_blob = cbor::to_canonical_vec(create_record)
            .map_err(|e| LifecycleError::Cbor(format!("encoding the provenance record: {e}")))?;

        let metadata_blob = self.create_metadata_blob(asset, create.metadata_blob_hash)?;

        let epoch = create.amk_version.0;
        let original = self.verified_original(asset, album, create)?;
        let ciphertext_hash = create.ciphertext_hash;

        let set = self.derivative_blobs(asset, album, epoch);
        self.flush_derivatives(asset, &set)?;
        let DerivativeSet {
            blobs: derivatives,
            manifests: derivative_manifests,
        } = set;
        // Last: from here on the derivatives count as sent.
        self.record_upload_guard(&asset.asset_id, &original)?;
        let tiers = derivatives.iter().map(|derivative| derivative.role);
        self.note_carried(asset.asset_id, tiers);
        tracing::debug!(
            album_id = %asset.album_id,
            amk_version = epoch,
            ciphertext_bytes = original.size(),
            metadata_blob_bytes = metadata_blob.len(),
            provenance_blob_bytes = provenance_blob.len(),
            derivatives = derivatives.len(),
            derivative_manifests = derivative_manifests.len(),
            action = ?create.action,
            later_records = asset.chain.records().len() - 1,
            "upload bundle built"
        );

        Ok(UploadBundle {
            asset_id: asset.asset_id,
            album_id: asset.album_id,
            album_retention_secs: self.album_retention_secs(&asset.album_id),
            crypto_suite_id: create.crypto_suite_id,
            protocol_version: create.protocol_version.clone(),
            amk_version: epoch,
            original,
            ciphertext_hash,
            plaintext_size: create.plaintext_size,
            chunk_size: create.chunk_size,
            content_type: wire_content_type(&asset.sidecar.content_type).to_owned(),
            key_mode: create.key_mode,
            metadata_blob,
            metadata_blob_hash: create.metadata_blob_hash,
            provenance_blob,
            derivatives,
            derivative_manifests,
            created_by_user: create.created_by_user,
            created_by_device: create.created_by_device,
            client_version: create.client_version.clone(),
            timestamp: create.timestamp.clone(),
            action: create.action,
            prior_provenance_hash: create.prior_provenance_hash,
            retention_until: create.retention_until.clone(),
        })
    }

    /// The exact sealed metadata blob a create binding `bound` uploads with: the asset's current
    /// blob while no edit has replaced it, otherwise the copy the first edit kept
    /// ([`create_metadata_blob_path`](Self::create_metadata_blob_path)). A create that binds no
    /// blob carries the current one, as it always has.
    ///
    /// Either candidate is checked against `bound` before it is used, so the bytes returned are
    /// the ones the server accepts under that address.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::CreateMetadataSuperseded`] when neither answers `bound`: an edit made
    /// before the library kept the create's blob replaced it, and it is gone.
    /// [`LifecycleError::Io`] when the kept copy exists and cannot be read.
    pub(super) fn create_metadata_blob(
        &self,
        asset: &AssetState,
        bound: Option<Hash32>,
    ) -> Result<Vec<u8>> {
        let Some(bound) = bound else {
            return Ok(asset.metadata_blob.clone());
        };
        if blob_ciphertext_hash(&asset.metadata_blob) == bound {
            return Ok(asset.metadata_blob.clone());
        }
        let path = self.create_metadata_blob_path_of(asset);
        let kept = match read_whole(&path) {
            Ok(kept) => Some(kept),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(LifecycleError::Io(format!(
                    "the create's metadata blob {}: {e}",
                    path.display()
                )));
            }
        };
        match kept {
            Some(kept) if blob_ciphertext_hash(&kept) == bound => {
                tracing::debug!(
                    asset_id = %asset.asset_id,
                    records = asset.chain.records().len(),
                    "upload bundle: an edit superseded the create's metadata blob; carrying the \
                     kept copy"
                );
                Ok(kept)
            }
            kept => {
                tracing::warn!(
                    asset_id = %asset.asset_id,
                    records = asset.chain.records().len(),
                    kept_copy = kept.is_some(),
                    "upload bundle: the metadata blob the create binds was superseded by an edit \
                     and no kept copy answers it"
                );
                Err(LifecycleError::CreateMetadataSuperseded(asset.asset_id))
            }
        }
    }

    /// Persist `original`'s source guard as `asset_id`'s, so it outlives the bundle, the
    /// session and the process until the bundle is custody-confirmed or abandoned.
    ///
    /// The tags `original` holds were recorded by a pass that matched the signed content
    /// address, so they are the signed ciphertext's own. A guard already recorded under the same
    /// nonce prefix holds the same tags, and only its identity is refreshed, when the file's
    /// attributes moved without its content. One under another prefix belonged to a create this
    /// asset has since re-sealed, and is replaced. One whose tags differ under the same prefix
    /// was not recorded from the signed ciphertext; it is replaced by the verified one, loudly.
    fn record_upload_guard(&self, asset_id: &Uuid, original: &OriginalCiphertext) -> Result<()> {
        let db = &self.library.db;
        let id = asset_id.to_string();
        let row = original.guard_row(asset_id, jiff::Timestamp::now().as_second());
        let prior = db
            .upload_guard(&id)
            .map_err(|e| LifecycleError::Db(format!("reading the upload guard of {id}: {e}")))?;
        match prior {
            None => tracing::debug!(
                %asset_id,
                chunk_tags = original.chunk_tags(),
                "upload guard recorded"
            ),
            Some(prior) if prior.nonce_prefix != row.nonce_prefix => tracing::info!(
                %asset_id,
                chunk_tags = original.chunk_tags(),
                "upload guard replaced: the create was re-sealed under another nonce prefix"
            ),
            Some(prior) if prior.chunk_tags != row.chunk_tags => tracing::warn!(
                %asset_id,
                recorded_tags = prior.chunk_tags.len() / TAG_LEN,
                chunk_tags = original.chunk_tags(),
                "upload guard replaced: its recorded tags are not the verified ciphertext's"
            ),
            Some(prior) => {
                let recorded = FileIdentity::of_row(&prior);
                match recorded.difference(&original.identity) {
                    None => {
                        tracing::trace!(%asset_id, "upload guard already recorded");
                        return Ok(());
                    }
                    Some(reason) => tracing::debug!(
                        %asset_id,
                        %reason,
                        "upload guard identity refreshed: the original's content re-verified \
                         unchanged"
                    ),
                }
            }
        }
        db.upsert_upload_guard(&row)
            .map_err(|e| LifecycleError::Db(format!("recording the upload guard of {id}: {e}")))
    }

    /// Forget `asset_id`'s upload source guard: every blob of its bundle is custody-confirmed,
    /// or the bundle is abandoned. Returns whether one was recorded. The next
    /// [`upload_bundle`](Self::upload_bundle) records it again.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Db`] when the catalog refuses the delete.
    pub fn release_upload_guard(&self, asset_id: &Uuid) -> Result<bool> {
        let released = self
            .library
            .db
            .remove_upload_guard(&asset_id.to_string())
            .map_err(|e| {
                LifecycleError::Db(format!("releasing the upload guard of {asset_id}: {e}"))
            })?;
        // The guard was what said that a bundle was built.
        self.note_sent([*asset_id]);
        tracing::debug!(%asset_id, released, "upload guard released");
        Ok(released)
    }

    /// Take note that a server has `asset_ids`, or that they were handed to another device, for as
    /// long as this workspace is open. Others may then hold the chains of their derivatives, so
    /// none is begun again. Whoever knows it from a feed or a hand-off ledger says so before it
    /// builds a bundle or makes what is missing; the library itself knows of its receipts and of
    /// the bundles it built.
    pub fn note_sent(&self, asset_ids: impl IntoIterator<Item = Uuid>) {
        let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
        for asset_id in asset_ids {
            sent.entry(asset_id).or_default();
        }
    }

    /// [`note_sent`](Self::note_sent), where the server's feed was read: it lists derivative
    /// manifests of these `tiers` of `asset_id`, and of no other.
    pub fn note_listed(&self, asset_id: Uuid, tiers: impl IntoIterator<Item = DerivativeRole>) {
        let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
        sent.insert(asset_id, Some(tiers.into_iter().collect()));
    }

    /// A bundle carries these `tiers` of `asset_id`, so what the feed listed before is out of date.
    fn note_carried(&self, asset_id: Uuid, tiers: impl IntoIterator<Item = DerivativeRole>) {
        let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(Some(listed)) = sent.get_mut(&asset_id) {
            listed.extend(tiers);
        }
    }

    /// Whether the feed was read and lists `asset_id` without a manifest of `tier`.
    pub(super) fn is_listed_without(&self, asset_id: &Uuid, tier: DerivativeRole) -> bool {
        let sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
        let listed = sent.get(asset_id).and_then(Option::as_ref);
        listed.is_some_and(|tiers| !tiers.contains(&tier))
    }

    /// Whether a server is known to have `asset`, or another device was given it: by a receipt on
    /// file or by [`note_sent`](Self::note_sent). Receipts that cannot be read count as one.
    pub(super) fn is_known_sent(&self, asset: &AssetState) -> bool {
        let noted = |id| {
            let sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
            sent.contains_key(id)
        };
        noted(&asset.asset_id)
            || load_receipts(&self.root, &asset.asset_id, Some(asset.capture_utc))
                .map_or(true, |receipts| !receipts.is_empty())
    }

    /// Whether a server or another device may have `asset`: it is known to
    /// ([`is_known_sent`](Self::is_known_sent)), or a bundle of it was built, whose manifests go up
    /// long before the receipts are stored. A catalog that cannot be read counts as a bundle.
    pub(super) fn may_be_sent(&self, asset: &AssetState) -> bool {
        self.is_known_sent(asset) || self.has_upload_guard(&asset.asset_id).unwrap_or(true)
    }

    /// Whether the server proved that it holds this asset as it was created: a custody receipt of
    /// it is on file and nothing was signed since. An edit reaches the server without a receipt, so
    /// for an edited asset the answer is no.
    #[must_use]
    pub fn create_is_receipted(&self, asset_id: &Uuid) -> bool {
        self.assets
            .get(asset_id)
            .is_some_and(|asset| asset.chain.records().len() == 1 && self.has_receipt(asset))
    }

    /// Whether `asset_id` has an upload source guard recorded: a bundle of it was built and
    /// has not been custody-confirmed or abandoned since.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Db`] when the catalog cannot be read.
    pub fn has_upload_guard(&self, asset_id: &Uuid) -> Result<bool> {
        self.library
            .db
            .upload_guard(&asset_id.to_string())
            .map(|guard| guard.is_some())
            .map_err(|e| LifecycleError::Db(format!("reading the upload guard of {asset_id}: {e}")))
    }

    /// The original's ciphertext as `core` pins it, checked against `core`'s content address.
    ///
    /// The re-derivation is deterministic, so a mismatch means the library's bytes and its own
    /// signed manifest disagree — never ship or export that. Hashed in one streaming pass, so
    /// this holds one STREAM chunk of the original (and its 16-byte tag per chunk), whatever its
    /// size; that pass records the source guards the returned original checks its reads
    /// against. Every record of a chain pins the same original, so any of them may be `core`.
    pub(super) fn verified_original(
        &self,
        asset: &AssetState,
        album: &AlbumKeys,
        core: &ManifestCore,
    ) -> Result<OriginalCiphertext> {
        let path = self.media_path(asset);
        OriginalCiphertext::seal(
            path.clone(),
            self.original_file_key(album, core)?,
            core.stream_id(),
            core.plaintext_size,
            core.ciphertext_hash,
        )
        .map_err(|error| match error {
            StreamError::NotTheRecorded => {
                tracing::error!(
                    asset_id = %asset.asset_id,
                    expected = %core.ciphertext_hash.to_hex(),
                    "upload bundle: re-derived ciphertext does not match the manifest"
                );
                LifecycleError::CiphertextMismatch(asset.asset_id)
            }
            StreamError::Io(error) => original_error(asset.asset_id, &error),
            other => LifecycleError::Io(format!("{}: {other}", path.display())),
        })
    }

    /// The asset's persisted derivative blobs, read back from
    /// `media/{YYYY}/{YYYY-MM}/derivatives/` and **encrypted** for the wire.
    ///
    /// The library holds derivatives as plaintext, exactly as it holds the original: the local
    /// gallery paints them, and the ciphertext is re-derived here from the nonce prefix the
    /// signed manifest recorded — the same round trip
    /// [`upload_bundle`](Self::upload_bundle) performs for the original. So what leaves this
    /// function in [`DerivativeBlob::bytes`] is ciphertext, and the field's `ciphertext_hash`
    /// name is now true of it. A thumbnail is a recognisable low-resolution copy of a private
    /// photo; the encryption doc admits no exception for it.
    ///
    /// **Still roles only.** An embedding-role manifest is skipped at `debug!` and named as out
    /// of scope: its `embedding/{model_id}/{task}` grammar is not in the still format set, and
    /// `capsule_core::ml` produces no derivative manifest for this reader to have an opinion about.
    ///
    /// Five reasons a manifest is skipped rather than shipped, and two of them are quiet:
    ///
    /// - the `original` sentinel, which references the original blob and is local to this device —
    ///   an **expected** absence, logged at `debug!`;
    /// - an embedding-role manifest, out of scope as above — also `debug!`;
    /// - a still-role `format` outside the closed set, which is the structural rejection the
    ///   tier table specifies;
    /// - an `amk_version` naming an epoch this album does not hold, which would otherwise panic
    ///   on the key lookup;
    /// - bytes missing on disk, or bytes whose re-derived ciphertext does not match the signed
    ///   content address.
    ///
    /// None of them fails the bundle: the original and its metadata are what a backup must not
    /// lose, and a stale thumbnail is regenerable.
    ///
    /// Beside the blobs it returns the signed manifests a receiver opens them with (#556): one
    /// for each blob it keeps, canonically encoded. A manifest whose derivative is skipped is skipped with it.
    fn derivative_blobs(&self, asset: &AssetState, album: &AlbumKeys, epoch: u32) -> DerivativeSet {
        let dir = media_dir(&self.root, asset.capture_utc).join("derivatives");
        let stem = asset.asset_id.simple().to_string();
        let bundle_path = Record::DerivativeManifests.path_in(&dir, &asset.asset_id);
        let Ok(bytes) = fs::read(&bundle_path) else {
            return DerivativeSet::default();
        };
        let manifests: Vec<DerivativeManifest> = match cbor::from_slice(&bytes) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(
                    path = %bundle_path.display(),
                    error = %e,
                    "upload bundle: undecodable derivative manifest bundle; skipping derivatives"
                );
                return DerivativeSet::default();
            }
        };

        let mut set = DerivativeSet {
            blobs: Vec::with_capacity(manifests.len()),
            manifests: Vec::with_capacity(manifests.len()),
        };
        let local = local_tiers(&manifests);
        for manifest in manifests {
            let role_name = derivative_role_name(manifest.core.role);
            if local.contains(&manifest.core.role) {
                tracing::info!(
                    asset_id = %asset.asset_id,
                    role = role_name,
                    "upload bundle: this tier was made again after its record was lost; it stays here"
                );
                continue;
            }

            // The marker stays here. A receiver reads from the sidecar's dimensions that the
            // original is this tier. `debug!`, because an expected absence logged as a warning
            // trains people to ignore warnings.
            if is_original_marker(&manifest) {
                tracing::debug!(
                    asset_id = %asset.asset_id,
                    role = role_name,
                    "upload bundle: this tier is the original itself; nothing to ship"
                );
                continue;
            }

            // The closed-format check the tier table calls a structural rejection. It answers
            // `Ok(None)` for an embedding-role manifest, whose `embedding/{model_id}/{task}`
            // grammar this set deliberately does not model, so those pass through untouched.
            match verify_derivative_format(&manifest) {
                Ok(None) => {
                    // An embedding-role manifest. Its `embedding/{model_id}/{task}` grammar is not
                    // in the still format set, and nothing produces one yet: `capsule_core::ml`
                    // writes no derivative manifest at all. Rather than invent a reader for an
                    // artefact with no writer, this reader says plainly that embeddings are out of
                    // its scope — at `debug!`, because encountering one is not a fault.
                    tracing::debug!(
                        asset_id = %asset.asset_id,
                        role = role_name,
                        "upload bundle: embedding-role derivatives are outside this reader's \
                         scope until `capsule_core::ml` produces manifests for them; skipping"
                    );
                    continue;
                }
                Ok(Some(_)) => {}
                Err(format) => {
                    tracing::warn!(
                        asset_id = %asset.asset_id,
                        role = role_name,
                        %format,
                        "upload bundle: still-role derivative names a format outside the closed \
                         set; skipping"
                    );
                    continue;
                }
            }

            let core = &manifest.core;
            let Some(plaintext) = read_derivative_bytes(&dir, &stem, role_name, &core.format)
            else {
                tracing::warn!(
                    asset_id = %asset.asset_id,
                    role = role_name,
                    "upload bundle: derivative manifest has no bytes on disk; skipping"
                );
                continue;
            };

            let Some(ciphertext) =
                self.derivative_ciphertext(asset, album, epoch, &manifest, &plaintext)
            else {
                continue;
            };
            let Some(encoded) = encode_manifest(&manifest, asset, role_name) else {
                continue;
            };
            set.manifests.push(encoded);
            set.blobs.push(DerivativeBlob {
                role: core.role,
                format: core.format.clone(),
                amk_version: core.amk_version.map(|v| v.0),
                bytes: ciphertext,
                ciphertext_hash: core.ciphertext_hash,
            });
        }
        set
    }
}

impl Workspace {
    /// Flush the pictures of `set`, which an import does not, and the record that names them.
    fn flush_derivatives(&self, asset: &AssetState, set: &DerivativeSet) -> Result<()> {
        if set.manifests.is_empty() {
            return Ok(());
        }
        let month = media_dir(&self.root, asset.capture_utc);
        let dir = month.join("derivatives");
        let stem = asset.asset_id.simple().to_string();
        let pictures = set.blobs.iter().filter_map(|blob| {
            derivative_path(&dir, &stem, derivative_role_name(blob.role), &blob.format)
        });
        let record = Record::DerivativeManifests.path_in(&dir, &asset.asset_id);
        let flush = |path: &Path, sync: fn(&Path) -> io::Result<()>| {
            sync(path).map_err(|e| LifecycleError::Io(format!("flush {}: {e}", path.display())))
        };
        for path in pictures.chain([record]) {
            flush(&path, sync_file)?;
        }
        flush(&dir, sync_dir)?;
        flush(&month, sync_dir)?;
        tracing::trace!(asset_id = %asset.asset_id, "upload bundle: derivatives flushed");
        Ok(())
    }
}

/// What [`Workspace::derivative_blobs`] reads back: the derivative ciphertexts and the signed
/// manifests that open them, as the two [`UploadBundle`] fields they become.
#[derive(Debug, Default)]
struct DerivativeSet {
    blobs: Vec<DerivativeBlob>,
    manifests: Vec<Vec<u8>>,
}

/// The canonical CBOR of one signed derivative manifest — the `derivative_manifest` blob's
/// bytes — or `None`, logged, when it will not encode.
///
/// Canonical for the reason the provenance blob is: one encoding, so the bytes this device
/// ships and the bytes every receiver verifies are the same bytes, and a re-push of an
/// unchanged library names the same content address.
fn encode_manifest(
    manifest: &DerivativeManifest,
    asset: &AssetState,
    role_name: &str,
) -> Option<Vec<u8>> {
    match cbor::to_canonical_vec(manifest) {
        Ok(encoded) => Some(encoded),
        Err(e) => {
            tracing::warn!(
                asset_id = %asset.asset_id,
                role = role_name,
                error = %e,
                "upload bundle: a derivative manifest will not encode; skipping its tier"
            );
            None
        }
    }
}

/// The on-disk / wire name of a derivative role (mirrors `persist_derivatives`' file naming).
pub(super) fn derivative_role_name(role: DerivativeRole) -> &'static str {
    match role {
        DerivativeRole::Thumbnail => "thumbnail",
        DerivativeRole::Preview => "preview",
        DerivativeRole::Embedding => "embedding",
    }
}

/// The persisted bytes of one derivative, addressed by **(role, format)** rather than by role
/// alone.
///
/// Role alone was ambiguous the moment a tier could carry more than one format: with a JXL and
/// an AVIF thumbnail side by side, a prefix match would take whichever sorted first and then
/// content-address it against the *other* manifest, so both would be skipped as mismatched.
/// `#437` lands exactly that pair, so this is a latent break rather than a hypothetical one.
///
/// Returns `None` for any `format` outside the closed set — including the embedding-role
/// grammar, which has no still extension. The caller has already skipped both cases, so reaching
/// this with one is not expected; it answers `None` rather than asserting, because a reader that
/// panics on a manifest it merely does not understand is worse than one that ships nothing. A stale file left by a
/// retired format is simply never read — nothing enumerates the directory any more, so an
/// orphan is inert rather than a candidate, and it is regenerable by design.
pub(super) fn read_derivative_bytes(
    dir: &std::path::Path,
    stem: &str,
    role_name: &str,
    format: &str,
) -> Option<Vec<u8>> {
    fs::read(derivative_path(dir, stem, role_name, format)?).ok()
}

/// Where the bytes of one derivative are, by **(role, format)**. `None` for a `format` that has no
/// file.
fn derivative_path(dir: &Path, stem: &str, role_name: &str, format: &str) -> Option<PathBuf> {
    let extension = DerivativeFormat::parse(format)?.extension()?;
    Some(dir.join(format!("{stem}.{role_name}.{extension}")))
}

#[cfg(test)]
mod tests;
