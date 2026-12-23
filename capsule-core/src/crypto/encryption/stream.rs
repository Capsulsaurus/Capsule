//! Authenticated asset encryption with the AES-256-GCM **STREAM** construction
//! (Hoang-Reyhanitabar-Rogaway-Vizár 2015), via RustCrypto `aead::stream`.
//!
//! Plaintext is split into 65,520-byte chunks, each sealed with AES-256-GCM under a
//! structured nonce `prefix(7) ‖ counter_be32(4) ‖ last_flag(1)`, producing 64 KiB
//! ciphertext chunks (16-byte tag each). STREAM detects truncation, reordering, and chunk
//! deletion. Because each chunk's nonce is derived deterministically from its index, any
//! chunk decrypts **independently** ([`decrypt_chunk`]) for ranged reads. The chunks follow the
//! blob's [header](super::header), which is the associated data of each.
//!
//! A fresh per-file key (see [`crate::crypto::keys::Amk::derive_file_key`]) lets the
//! counter safely start at zero. SSoT: [Cryptography — Encryption § STREAM Construction].
//!
//! **Bounded memory.** Nothing here needs a whole file in memory. [`encrypt_asset`] and
//! [`decrypt_asset`] run reader-to-writer one chunk at a time; [`CiphertextReader`] re-derives
//! any byte range of a ciphertext from its plaintext (a chunk's ciphertext depends only on its
//! own plaintext, its index and whether it is last), which is what lets an upload resume at any
//! offset without holding the ciphertext; and [`StreamDecryptor`] opens a ciphertext that
//! arrives in arbitrary pieces, holding at most two chunks, as [`PlaintextReader`] does for a
//! consumer that reads. ADR-0012 records why originals keep
//! this format rather than a new segmented one.
//!
//! [Cryptography — Encryption § STREAM Construction]: https://docs/design/cryptography/encryption/#stream-construction

use std::io::{self, Read, Write};

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::Payload;
use aes_gcm::aead::generic_array::GenericArray;
use aes_gcm::aead::stream::EncryptorBE32;
use thiserror::Error;

use super::chunks::{ChunkHashes, ChunkRoot, chunk_hash};
use super::header::{BlobCipher, BlobHeader, BlobKind, HEADER_LEN, HeaderError, NO_EPOCH};
use crate::crypto::hash::{Hash32, Sha256Hasher};
use crate::crypto::rng;

/// Plaintext bytes per STREAM chunk.
pub const PLAINTEXT_CHUNK: usize = 65_520;
/// Ciphertext bytes per full STREAM chunk (plaintext chunk + 16-byte GCM tag = 64 KiB).
pub const CIPHERTEXT_CHUNK: usize = PLAINTEXT_CHUNK + TAG_LEN;
/// STREAM nonce prefix length (12-byte nonce − 4-byte counter − 1-byte last flag).
pub const NONCE_PREFIX_LEN: usize = 7;
/// GCM authentication tag length.
pub const TAG_LEN: usize = 16;

/// Which sealing of a file a blob is: what its key is derived with, beside the file's id. A signed
/// manifest records both values, and the blob's header repeats them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StreamId {
    /// The `amk_version` the file key is derived from, or [`NO_EPOCH`] for a key
    /// that comes from no album key: a guest's drop, before and after its adoption.
    pub key_epoch: u32,
    /// The random prefix of every chunk's nonce.
    pub nonce_prefix: [u8; NONCE_PREFIX_LEN],
}

impl StreamId {
    /// A sealing under a key that comes from no album key: a guest's drop.
    #[must_use]
    pub const fn without_epoch(nonce_prefix: [u8; NONCE_PREFIX_LEN]) -> Self {
        Self {
            key_epoch: NO_EPOCH,
            nonce_prefix,
        }
    }
}

/// Result of encrypting an asset: everything the [signed manifest] commits to.
///
/// [signed manifest]: crate::crypto::provenance
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetEncryption {
    /// SHA-256 over the whole blob, header included (the content address).
    pub ciphertext_hash: Hash32,
    /// Total plaintext byte length.
    pub plaintext_size: u64,
    /// Plaintext bytes per chunk (always [`PLAINTEXT_CHUNK`]).
    pub chunk_size: u32,
    /// The random STREAM nonce prefix for this file.
    pub nonce_prefix: [u8; NONCE_PREFIX_LEN],
    /// The epoch in the blob's header.
    pub key_epoch: u32,
    /// The commitment to the file key in the blob's header.
    pub key_commitment: Hash32,
    /// The root over the ciphertext chunks ([`ChunkRoot`]).
    pub chunk_root: Hash32,
}

impl AssetEncryption {
    /// Which sealing this is, as every reader of the blob names it.
    #[must_use]
    pub fn id(&self) -> StreamId {
        StreamId {
            key_epoch: self.key_epoch,
            nonce_prefix: self.nonce_prefix,
        }
    }
}

/// Errors from streaming encrypt/decrypt.
#[derive(Debug, Error)]
pub enum StreamError {
    /// Underlying reader/writer I/O failure.
    #[error("stream io error: {0}")]
    Io(#[from] io::Error),
    /// A chunk failed AEAD authentication (tamper, wrong key, truncation, reorder).
    #[error("stream authentication failed at chunk {0}")]
    Auth(u32),
    /// The blob's header is not one this key opens, and nothing was decrypted.
    #[error(transparent)]
    Header(#[from] HeaderError),
    /// A chunk is not the one the manifest's signed root names, and it was not decrypted.
    #[error("chunk {0} is not the one the manifest signs")]
    Chunk(u32),
    /// A chunk just sealed did not open to its plaintext. The write stopped, and the source is
    /// untouched.
    #[error("sealed chunk {0} does not open to its plaintext")]
    SealedBad(u32),
    /// The plaintext does not seal to the recorded ciphertext any more: it changed.
    #[error("the plaintext no longer seals to the recorded ciphertext")]
    NotTheRecorded,
}

/// The number of STREAM chunks a `plaintext_size`-byte plaintext encrypts to. An empty
/// plaintext is still one (empty, last) chunk: its ciphertext is a bare tag.
#[must_use]
pub const fn chunk_count(plaintext_size: u64) -> u64 {
    if plaintext_size == 0 {
        1
    } else {
        plaintext_size.div_ceil(PLAINTEXT_CHUNK as u64)
    }
}

/// The exact length of the blob a `plaintext_size`-byte plaintext encrypts to: the header, the
/// plaintext and one [`TAG_LEN`] tag per chunk.
#[must_use]
pub const fn ciphertext_len(plaintext_size: u64) -> u64 {
    HEADER_LEN as u64 + plaintext_size + chunk_count(plaintext_size) * TAG_LEN as u64
}

/// How much of an interrupted decryption's output can be taken up again
/// ([`StreamDecryptor::take_held`]): of `written` plaintext bytes, those in whole chunks that are
/// not the last of a `ciphertext_size`-byte ciphertext. What lies past it is cut off and opened
/// again.
#[must_use]
pub const fn held_plaintext(written: u64, ciphertext_size: u64) -> u64 {
    let before_last = ciphertext_size
        .saturating_sub(HEADER_LEN as u64)
        .div_ceil(CIPHERTEXT_CHUNK as u64)
        .saturating_sub(1);
    let whole = written / PLAINTEXT_CHUNK as u64;
    let taken = if whole < before_last {
        whole
    } else {
        before_last
    };
    taken * PLAINTEXT_CHUNK as u64
}

/// The STREAM-BE32 nonce of chunk `index`: `prefix(7) ‖ counter_be32(4) ‖ last_flag(1)`.
fn chunk_nonce(nonce_prefix: &[u8; NONCE_PREFIX_LEN], index: u32, is_last: bool) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[..NONCE_PREFIX_LEN].copy_from_slice(nonce_prefix);
    nonce[NONCE_PREFIX_LEN..11].copy_from_slice(&index.to_be_bytes());
    nonce[11] = u8::from(is_last);
    nonce
}

fn read_chunk<R: Read>(reader: &mut R, n: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    let mut filled = 0;
    while filled < n {
        let k = reader.read(&mut buf[filled..])?;
        if k == 0 {
            break;
        }
        filled += k;
    }
    buf.truncate(filled);
    Ok(buf)
}

/// The header and AEAD that seal or open the blob `id` names under `file_key`.
fn blob_cipher(file_key: &[u8; 32], id: &StreamId) -> (BlobHeader, BlobCipher) {
    let header = BlobHeader::stream(file_key, id.key_epoch, &id.nonce_prefix);
    let cipher = header
        .cipher(file_key)
        .expect("a header commits to the key it was built from");
    (header, cipher)
}

/// Check the header a blob begins with against the one `id` says it has, then against the key.
fn open_header(
    file_key: &[u8; 32],
    id: &StreamId,
    bytes: &[u8],
) -> Result<BlobCipher, HeaderError> {
    let header = BlobHeader::parse(bytes)?;
    if header.kind != BlobKind::Stream {
        return Err(HeaderError::Disagrees("kind"));
    }
    if header.key_epoch != id.key_epoch {
        return Err(HeaderError::Disagrees("key epoch"));
    }
    if header.nonce[..NONCE_PREFIX_LEN] != id.nonce_prefix {
        return Err(HeaderError::Disagrees("nonce prefix"));
    }
    header.cipher(file_key)
}

/// Encrypt `reader` to `writer` under `file_key`, returning the content metadata.
/// Computes the ciphertext hash incrementally — the whole file is never buffered.
/// Draws a fresh random nonce prefix.
pub fn encrypt_asset<R: Read, W: Write>(
    file_key: &[u8; 32],
    key_epoch: u32,
    reader: R,
    writer: W,
) -> Result<AssetEncryption, StreamError> {
    let id = StreamId {
        key_epoch,
        nonce_prefix: rng::random_array::<NONCE_PREFIX_LEN>(),
    };
    seal_stream(file_key, id, reader, writer).map(|(sealed, _)| sealed)
}

/// Seal `reader` into `writer` as `id` names, opening every chunk again before it is written.
/// Returns, beside the metadata, the SHA-256 of the plaintext the sealed bytes opened to.
///
/// The one implementation every new sealing goes through. `id` holds the nonce prefix, so nothing
/// outside this module's writers may choose one: they draw it.
pub(crate) fn seal_stream<R: Read, W: Write>(
    file_key: &[u8; 32],
    id: StreamId,
    reader: R,
    writer: W,
) -> Result<(AssetEncryption, Hash32), StreamError> {
    seal_with_fault(file_key, id, reader, writer, |_, _| {})
}

/// [`seal_stream`], with `fault` let at each sealed chunk before it is checked. A test damages one
/// there, as a bad encryptor or a flipped bit would.
fn seal_with_fault<R: Read, W: Write>(
    file_key: &[u8; 32],
    id: StreamId,
    reader: R,
    writer: W,
    mut fault: impl FnMut(u32, &mut Vec<u8>),
) -> Result<(AssetEncryption, Hash32), StreamError> {
    let mut opened = Sha256Hasher::new();
    let sealed = encrypt_stream(file_key, id, reader, writer, |cipher, chunk| {
        fault(chunk.index, chunk.sealed);
        let nonce = chunk_nonce(&id.nonce_prefix, chunk.index, chunk.is_last);
        let back = cipher.open(&nonce, chunk.sealed);
        if back.as_deref() != Some(chunk.plaintext) {
            tracing::error!(
                index = chunk.index,
                "a chunk just sealed does not open to its plaintext; the write stops"
            );
            return Err(StreamError::SealedBad(chunk.index));
        }
        opened.update(chunk.plaintext);
        Ok(())
    })?;
    Ok((sealed, opened.finalize()))
}

/// Derive again a ciphertext that was sealed before, from its plaintext and the values its manifest
/// recorded. A client keeps the plaintext only, so this is how it uploads, verifies and exports.
///
/// `recorded` is the content address that sealing produced. Anything else means the plaintext
/// changed, and its bytes under that key and nonce must never leave the device: they are
/// [`StreamError::NotTheRecorded`], and whatever `writer` was given is to be discarded.
pub fn rederive_asset<R: Read, W: Write>(
    file_key: &[u8; 32],
    id: StreamId,
    recorded: &Hash32,
    reader: R,
    writer: W,
) -> Result<AssetEncryption, StreamError> {
    let derived = encrypt_stream(file_key, id, reader, writer, |_, _| Ok(()))?;
    if derived.ciphertext_hash == *recorded {
        Ok(derived)
    } else {
        Err(StreamError::NotTheRecorded)
    }
}

/// [`rederive_asset`] of a plaintext in memory.
pub fn rederive_asset_vec(
    file_key: &[u8; 32],
    id: StreamId,
    recorded: &Hash32,
    plaintext: &[u8],
) -> Result<Vec<u8>, StreamError> {
    let mut out = Vec::new();
    rederive_asset(file_key, id, recorded, plaintext, &mut out)?;
    Ok(out)
}

/// Seal `reader` under a nonce prefix the caller chooses. Reusing one under the same key breaks
/// both files, so no shipping build has this.
#[cfg(any(test, feature = "test-support"))]
pub fn encrypt_asset_with_prefix<R: Read, W: Write>(
    file_key: &[u8; 32],
    id: StreamId,
    reader: R,
    writer: W,
) -> Result<AssetEncryption, StreamError> {
    seal_stream(file_key, id, reader, writer).map(|(sealed, _)| sealed)
}

/// One chunk as [`encrypt_stream`] shows it before writing it.
struct SealedChunk<'a> {
    index: u32,
    is_last: bool,
    plaintext: &'a [u8],
    sealed: &'a mut Vec<u8>,
}

/// The STREAM encryptor. `check` sees each chunk before `writer` does.
fn encrypt_stream<R: Read, W: Write>(
    file_key: &[u8; 32],
    id: StreamId,
    mut reader: R,
    mut writer: W,
    mut check: impl FnMut(&BlobCipher, SealedChunk<'_>) -> Result<(), StreamError>,
) -> Result<AssetEncryption, StreamError> {
    let (header, cipher) = blob_cipher(file_key, &id);
    let mut enc = EncryptorBE32::<Aes256Gcm>::from_aead(
        cipher.aead().clone(),
        GenericArray::from_slice(&id.nonce_prefix),
    );

    let mut hasher = Sha256Hasher::new();
    let mut root = ChunkRoot::default();
    hasher.update(&cipher.header);
    writer.write_all(&cipher.header)?;
    let mut emit = |index, is_last, plaintext: &[u8], mut sealed: Vec<u8>| {
        check(
            &cipher,
            SealedChunk {
                index,
                is_last,
                plaintext,
                sealed: &mut sealed,
            },
        )?;
        hasher.update(&sealed);
        root.push(chunk_hash(&sealed));
        writer.write_all(&sealed).map_err(StreamError::from)
    };
    let mut plaintext_size: u64 = 0;
    let mut index: u32 = 0;

    // Read one chunk ahead so we know which chunk is the last (it gets the last-block flag). The
    // encryptor consumes itself on the last one, and refuses a counter that would wrap.
    let mut cur = read_chunk(&mut reader, PLAINTEXT_CHUNK)?;
    loop {
        let next = read_chunk(&mut reader, PLAINTEXT_CHUNK)?;
        plaintext_size += cur.len() as u64;
        let payload = Payload {
            msg: &cur,
            aad: &cipher.header,
        };
        let refused = |_| StreamError::Auth(index);
        if next.is_empty() {
            let sealed = enc.encrypt_last(payload).map_err(refused)?;
            emit(index, true, &cur, sealed)?;
            break;
        }
        let sealed = enc.encrypt_next(payload).map_err(refused)?;
        emit(index, false, &cur, sealed)?;
        cur = next;
        index += 1;
    }

    Ok(AssetEncryption {
        ciphertext_hash: hasher.finalize(),
        plaintext_size,
        chunk_size: PLAINTEXT_CHUNK as u32,
        nonce_prefix: id.nonce_prefix,
        key_epoch: id.key_epoch,
        key_commitment: header.commitment,
        chunk_root: root.finish(),
    })
}

/// Decrypt a STREAM blob from `reader` to `writer`. The header is checked before anything is
/// decrypted, and every chunk's tag is verified: any tamper, truncation or reorder fails.
pub fn decrypt_asset<R: Read, W: Write>(
    file_key: &[u8; 32],
    id: &StreamId,
    mut reader: R,
    writer: W,
) -> Result<(), StreamError> {
    let mut decryptor = StreamDecryptor::new(file_key, id, writer);
    loop {
        let piece = read_chunk(&mut reader, CIPHERTEXT_CHUNK)?;
        if piece.is_empty() {
            return decryptor.finish().map(|_| ());
        }
        decryptor.update(&piece)?;
    }
}

/// The plaintext of a STREAM ciphertext as a reader: the pull-shaped counterpart of
/// [`StreamDecryptor`], for a consumer that reads, such as an encryptor. It holds two chunks.
///
/// Every byte it yields belongs to a chunk that authenticated, but only its end says the whole
/// did: a truncated ciphertext fails at its last chunk. A chunk that does not authenticate is an
/// [`io::ErrorKind::InvalidData`] carrying [`StreamError::Auth`], and every read after a failure
/// fails too, so a failure is never mistaken for the end.
pub struct PlaintextReader<R> {
    ciphertext: R,
    file_key: [u8; 32],
    id: StreamId,
    /// The cipher, once the header has been read, until something fails.
    cipher: Option<BlobCipher>,
    /// The chunk after the one last opened, read ahead to know which is the last.
    ahead: Option<Vec<u8>>,
    plaintext: io::Cursor<Vec<u8>>,
    index: u32,
    failed: bool,
    ended: bool,
}

impl<R> std::fmt::Debug for PlaintextReader<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlaintextReader")
            .field("index", &self.index)
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

impl<R: Read> PlaintextReader<R> {
    /// The plaintext of `ciphertext`, which is read to its end.
    pub fn new(file_key: &[u8; 32], id: &StreamId, ciphertext: R) -> Self {
        Self {
            ciphertext,
            file_key: *file_key,
            id: *id,
            cipher: None,
            ahead: None,
            plaintext: io::Cursor::new(Vec::new()),
            index: 0,
            failed: false,
            ended: false,
        }
    }

    /// Open the next chunk. A failure leaves `failed` set, so it stays one.
    fn open_next(&mut self) -> io::Result<()> {
        let invalid = |error: StreamError| io::Error::new(io::ErrorKind::InvalidData, error);
        if std::mem::replace(&mut self.failed, true) {
            return Err(invalid(StreamError::Auth(self.index)));
        }
        let cipher = if let Some(cipher) = self.cipher.take() {
            cipher
        } else {
            let head = read_chunk(&mut self.ciphertext, HEADER_LEN)?;
            open_header(&self.file_key, &self.id, &head).map_err(|error| invalid(error.into()))?
        };
        let chunk = match self.ahead.take() {
            Some(chunk) => chunk,
            None => read_chunk(&mut self.ciphertext, CIPHERTEXT_CHUNK)?,
        };
        let ahead = read_chunk(&mut self.ciphertext, CIPHERTEXT_CHUNK)?;
        let is_last = ahead.is_empty();
        let nonce = chunk_nonce(&self.id.nonce_prefix, self.index, is_last);
        let opened = cipher
            .open(&nonce, &chunk)
            .ok_or_else(|| invalid(StreamError::Auth(self.index)))?;
        if !is_last {
            // The counter never wraps: that would accept one nonce for two chunks.
            self.index = self
                .index
                .checked_add(1)
                .ok_or_else(|| invalid(StreamError::Auth(self.index)))?;
            self.ahead = Some(ahead);
        }
        self.plaintext = io::Cursor::new(opened);
        self.cipher = Some(cipher);
        self.ended = is_last;
        self.failed = false;
        Ok(())
    }
}

impl<R: Read> Read for PlaintextReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let read = self.plaintext.read(buf)?;
            if read > 0 || buf.is_empty() || self.ended {
                return Ok(read);
            }
            self.open_next()?;
        }
    }
}

/// Decrypt a single ciphertext chunk in isolation (ranged read). `index` is the 0-based
/// chunk number; `is_last` must be true only for the final chunk of the file (it carries
/// the STREAM last-block flag). The chunk lies at blob offset
/// `HEADER_LEN + index * CIPHERTEXT_CHUNK`; the header itself is a function of the key and `id`,
/// so a reader compares the commitment in the manifest rather than fetching it. Returns
/// [`crate::crypto::CryptoError::Auth`] on tamper.
pub fn decrypt_chunk(
    file_key: &[u8; 32],
    id: &StreamId,
    index: u32,
    is_last: bool,
    ct_chunk: &[u8],
) -> Result<Vec<u8>, crate::crypto::CryptoError> {
    let (_, cipher) = blob_cipher(file_key, id);
    cipher
        .open(&chunk_nonce(&id.nonce_prefix, index, is_last), ct_chunk)
        .ok_or(crate::crypto::CryptoError::Auth(
            "STREAM chunk authentication failed",
        ))
}

/// Random-access re-derivation of a STREAM ciphertext from its plaintext.
///
/// A chunk's ciphertext is a function of the key, the nonce prefix, the chunk's plaintext, its
/// index and whether it is the last chunk, so any byte range of the ciphertext can be produced
/// by reading and encrypting only the plaintext chunks that range covers. That is what lets an
/// upload send — and re-send, on a resume or a realign — any window of an original without the
/// ciphertext ever existing in memory or on disk.
///
/// It repeats a sealing and never makes one. `tags` holds the tag of every chunk, in order, as the
/// pass that checked the whole ciphertext against its recorded address wrote it
/// ([`rederive_asset`]), and no byte of a chunk whose tag is another is handed out: other plaintext
/// under that key and nonce would break both.
///
/// `plaintext_size` is the size the signed manifest committed to. The reader never reads past
/// it, and a source shorter than it is an [`io::ErrorKind::UnexpectedEof`] rather than a short
/// ciphertext.
pub struct CiphertextReader<'t, R> {
    cipher: BlobCipher,
    nonce_prefix: [u8; NONCE_PREFIX_LEN],
    plaintext: R,
    plaintext_size: u64,
    tags: &'t [[u8; TAG_LEN]],
}

impl<R> std::fmt::Debug for CiphertextReader<'_, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CiphertextReader")
            .field("plaintext_size", &self.plaintext_size)
            .finish_non_exhaustive()
    }
}

impl<'t, R: Read + io::Seek> CiphertextReader<'t, R> {
    /// A reader over `plaintext`, which holds `plaintext_size` bytes and sealed to `tags`.
    pub fn new(
        file_key: &[u8; 32],
        id: &StreamId,
        plaintext: R,
        plaintext_size: u64,
        tags: &'t [[u8; TAG_LEN]],
    ) -> Self {
        Self {
            cipher: blob_cipher(file_key, id).1,
            nonce_prefix: id.nonce_prefix,
            plaintext,
            plaintext_size,
            tags,
        }
    }

    /// The ciphertext's total length ([`ciphertext_len`] of the plaintext size).
    #[must_use]
    pub fn ciphertext_size(&self) -> u64 {
        ciphertext_len(self.plaintext_size)
    }

    /// The ciphertext bytes `[offset, offset + len)`, clamped to the ciphertext's end. Memory is
    /// the returned window plus one chunk.
    ///
    /// # Errors
    ///
    /// [`StreamError::NotTheRecorded`] when a chunk the window touches does not seal to its
    /// recorded tag, and [`StreamError::Io`] when the plaintext cannot be read. Nothing of the
    /// window is returned.
    pub fn read_at(&mut self, offset: u64, len: usize) -> Result<Vec<u8>, StreamError> {
        let total = self.ciphertext_size();
        let end = offset.saturating_add(len as u64).min(total);
        if offset >= end {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity((end - offset) as usize);
        let header = HEADER_LEN as u64;
        if offset < header {
            let to = end.min(header) as usize;
            out.extend_from_slice(&self.cipher.header[offset as usize..to]);
        }
        // Where the window lies among the chunks, which begin after the header.
        let (from, to) = (offset.saturating_sub(header), end.saturating_sub(header));
        if from >= to {
            return Ok(out);
        }
        let last_index = chunk_count(self.plaintext_size) - 1;
        let first = from / CIPHERTEXT_CHUNK as u64;
        let last = (to - 1) / CIPHERTEXT_CHUNK as u64;
        let mut pt = vec![0u8; PLAINTEXT_CHUNK];
        for index in first..=last {
            let pt_start = index * PLAINTEXT_CHUNK as u64;
            let pt_len = (self.plaintext_size - pt_start).min(PLAINTEXT_CHUNK as u64) as usize;
            self.plaintext.seek(io::SeekFrom::Start(pt_start))?;
            self.plaintext.read_exact(&mut pt[..pt_len])?;
            let counter = u32::try_from(index).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "STREAM chunk counter overflow")
            })?;
            let nonce = chunk_nonce(&self.nonce_prefix, counter, index == last_index);
            let ct = self.cipher.seal(&nonce, &pt[..pt_len]);
            let recorded = self
                .tags
                .get(counter as usize)
                .map(<[u8; TAG_LEN]>::as_slice);
            if recorded != Some(&ct[pt_len..]) {
                tracing::warn!(
                    index,
                    "a chunk sealed again has another tag than the recorded one; the read is refused"
                );
                return Err(StreamError::NotTheRecorded);
            }
            let ct_start = index * CIPHERTEXT_CHUNK as u64;
            let begin = from.saturating_sub(ct_start) as usize;
            let finish = ((to - ct_start) as usize).min(ct.len());
            out.extend_from_slice(&ct[begin..finish]);
        }
        Ok(out)
    }
}

/// Incremental STREAM decryption of a ciphertext that arrives in pieces of any size.
///
/// The header is checked as soon as it is whole, before anything is decrypted.
/// [`update`](Self::update) buffers at most two ciphertext chunks: a chunk is opened as soon as
/// a byte past it has arrived (proving it is not the last), and [`finish`](Self::finish) opens
/// the final chunk under the last-block flag. Truncation, reordering, a chunk swapped in from
/// another file and a toggled last flag all fail authentication, and an empty ciphertext fails
/// at `finish`. After the first failure every later call fails too.
///
/// Plaintext reaches the inner writer chunk by chunk, each chunk authenticated before it is
/// written; the whole file is authentic only once `finish` returns `Ok`. A caller that writes
/// to a file must treat it as unverified, and discard it, until then. A tag shows only that a
/// holder of the key sealed the chunk. With the signed chunk hashes
/// ([`with_chunk_hashes`](Self::with_chunk_hashes)) each chunk is also the signer's own before it
/// is opened, and a file with too few or too many chunks fails.
///
/// A decryption that stopped partway is taken up again from the plaintext it wrote: hand each
/// whole chunk of it back through [`take_held`](Self::take_held), which hashes the ciphertext it
/// came from, then feed what follows.
pub struct StreamDecryptor<W> {
    file_key: [u8; 32],
    id: StreamId,
    /// The cipher, once the header was checked, until something fails.
    cipher: Option<BlobCipher>,
    failed: bool,
    commitment: Option<Hash32>,
    hashes: Option<ChunkHashes>,
    pending: Vec<u8>,
    index: u32,
    inner: W,
}

impl<W> std::fmt::Debug for StreamDecryptor<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamDecryptor")
            .field("index", &self.index)
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

impl<W: Write> StreamDecryptor<W> {
    /// A decryptor of the blob `id` names, writing plaintext to `inner`.
    pub fn new(file_key: &[u8; 32], id: &StreamId, inner: W) -> Self {
        Self {
            file_key: *file_key,
            id: *id,
            cipher: None,
            failed: false,
            commitment: None,
            hashes: None,
            pending: Vec::with_capacity(2 * CIPHERTEXT_CHUNK),
            index: 0,
            inner,
        }
    }

    /// Also hold the header to the commitment the signed manifest mirrors.
    #[must_use]
    pub fn with_commitment(mut self, commitment: Hash32) -> Self {
        self.commitment = Some(commitment);
        self
    }

    /// Also hold every chunk to `hashes`, which were verified against the manifest's signed root,
    /// before it is opened. What the inner writer has then received is a prefix of the signed
    /// file, and not only of some file a member sealed.
    #[must_use]
    pub fn with_chunk_hashes(mut self, hashes: ChunkHashes) -> Self {
        self.hashes = Some(hashes);
        self
    }

    /// Take the next chunk as already opened: `plaintext` is what an earlier decryption of this
    /// blob wrote for it. The bytes of the blob it came from go into `address`, for a content
    /// address over the whole, and their count is returned. Nothing is written, and the bytes
    /// themselves are not handed out: `plaintext` may have changed, and it is sealed here under a
    /// nonce the blob already uses. The first chunk brings the header with it.
    ///
    /// Only a chunk that is not the last can be taken, before any of the blob was fed
    /// ([`held_plaintext`] says how much of a file qualifies). A chunk that was damaged on disk
    /// seals to other ciphertext. The signed chunk hashes refuse it here, and without them the
    /// content address over the whole does not match.
    ///
    /// # Panics
    ///
    /// When `plaintext` is not exactly [`PLAINTEXT_CHUNK`] bytes, or part of the blob was already
    /// fed.
    pub fn take_held(
        &mut self,
        plaintext: &[u8],
        address: &mut Sha256Hasher,
    ) -> Result<u64, StreamError> {
        assert!(
            self.pending.is_empty() && plaintext.len() == PLAINTEXT_CHUNK,
            "held plaintext is taken in whole chunks, before any ciphertext"
        );
        let taken = self.seal_held(plaintext, address);
        self.failed |= taken.is_err();
        taken
    }

    fn seal_held(
        &mut self,
        plaintext: &[u8],
        address: &mut Sha256Hasher,
    ) -> Result<u64, StreamError> {
        if self.failed {
            return Err(StreamError::Auth(self.index));
        }
        let mut taken = 0;
        if self.cipher.is_none() {
            let cipher = blob_cipher(&self.file_key, &self.id).1;
            let header = cipher.header;
            self.admit(cipher)?;
            address.update(&header);
            taken += header.len() as u64;
        }
        let nonce = chunk_nonce(&self.id.nonce_prefix, self.index, false);
        let cipher = self.cipher.as_ref().ok_or(StreamError::Auth(self.index))?;
        let chunk = cipher.seal(&nonce, plaintext);
        self.check_hash(&chunk, false)?;
        address.update(&chunk);
        self.advance()?;
        Ok(taken + chunk.len() as u64)
    }

    /// The writer plaintext goes to.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    /// Go on under `cipher`, unless it commits to another key than the manifest does.
    fn admit(&mut self, cipher: BlobCipher) -> Result<(), StreamError> {
        if self
            .commitment
            .is_some_and(|signed| signed != cipher.commitment)
        {
            return Err(HeaderError::Disagrees("key commitment").into());
        }
        self.cipher = Some(cipher);
        Ok(())
    }

    /// Move to the next chunk. The counter never wraps: that would accept one nonce for two chunks.
    fn advance(&mut self) -> Result<(), StreamError> {
        self.index = self
            .index
            .checked_add(1)
            .ok_or(StreamError::Auth(self.index))?;
        Ok(())
    }

    /// Hold the ciphertext `chunk` at the current index to the signed hashes, when there are any.
    fn check_hash(&self, chunk: &[u8], is_last: bool) -> Result<(), StreamError> {
        match &self.hashes {
            Some(hashes)
                if !hashes.admits(self.index, chunk)
                    || is_last != (self.index as usize + 1 == hashes.count()) =>
            {
                Err(StreamError::Chunk(self.index))
            }
            _ => Ok(()),
        }
    }

    /// Open the first `len` pending bytes as the next chunk.
    fn open(&mut self, len: usize, is_last: bool) -> Result<(), StreamError> {
        let chunk = &self.pending[..len];
        self.check_hash(chunk, is_last)?;
        let nonce = chunk_nonce(&self.id.nonce_prefix, self.index, is_last);
        let plaintext = self
            .cipher
            .as_ref()
            .and_then(|cipher| cipher.open(&nonce, chunk))
            .ok_or(StreamError::Auth(self.index))?;
        self.inner.write_all(&plaintext)?;
        Ok(())
    }

    fn feed(&mut self, mut data: &[u8]) -> Result<(), StreamError> {
        while !data.is_empty() {
            let take = data.len().min(2 * CIPHERTEXT_CHUNK - self.pending.len());
            self.pending.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.cipher.is_none() {
                if self.pending.len() < HEADER_LEN {
                    continue;
                }
                let cipher = open_header(&self.file_key, &self.id, &self.pending)?;
                self.admit(cipher)?;
                self.pending.drain(..HEADER_LEN);
            }
            while self.pending.len() > CIPHERTEXT_CHUNK {
                self.open(CIPHERTEXT_CHUNK, false)?;
                self.pending.drain(..CIPHERTEXT_CHUNK);
                self.advance()?;
            }
        }
        Ok(())
    }

    /// Feed the next bytes of the blob.
    pub fn update(&mut self, data: &[u8]) -> Result<(), StreamError> {
        if self.failed {
            return Err(StreamError::Auth(self.index));
        }
        let fed = self.feed(data);
        self.failed = fed.is_err();
        fed
    }

    /// Open the final chunk and return the inner writer.
    pub fn finish(mut self) -> Result<W, StreamError> {
        if self.failed {
            return Err(StreamError::Auth(self.index));
        }
        if self.cipher.is_none() {
            // Fewer bytes than a header: whatever it is, it is not a blob.
            return Err(HeaderError::NotABlob.into());
        }
        self.open(self.pending.len(), true)?;
        self.inner.flush()?;
        Ok(self.inner)
    }
}

/// `io::Write` over [`StreamDecryptor::update`], so the decryptor can be the sink of anything
/// that writes bytes. An authentication failure surfaces as [`io::ErrorKind::InvalidData`].
impl<W: Write> Write for StreamDecryptor<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.update(buf).map_err(|error| match error {
            StreamError::Io(io) => io,
            refused => io::Error::new(io::ErrorKind::InvalidData, refused),
        })?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Convenience: encrypt a whole slice in memory and also return the blob.
pub fn encrypt_asset_vec_full(
    file_key: &[u8; 32],
    key_epoch: u32,
    plaintext: &[u8],
) -> (AssetEncryption, Vec<u8>) {
    let mut out = Vec::new();
    // A slice reader and a `Vec` writer cannot fail.
    let meta =
        encrypt_asset(file_key, key_epoch, plaintext, &mut out).expect("in-memory encryption");
    (meta, out)
}

/// [`encrypt_asset_with_prefix`] of a plaintext in memory.
#[cfg(any(test, feature = "test-support"))]
pub fn encrypt_asset_vec_with_prefix(
    file_key: &[u8; 32],
    id: StreamId,
    plaintext: &[u8],
) -> (AssetEncryption, Vec<u8>) {
    let mut out = Vec::new();
    let meta =
        encrypt_asset_with_prefix(file_key, id, plaintext, &mut out).expect("in-memory encryption");
    (meta, out)
}

/// Convenience: decrypt a whole blob in memory.
pub fn decrypt_asset_vec(
    file_key: &[u8; 32],
    id: &StreamId,
    ciphertext: &[u8],
) -> Result<Vec<u8>, StreamError> {
    let mut out = Vec::new();
    decrypt_asset(file_key, id, ciphertext, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests;
