//! The signed root over a file's ciphertext chunks (SSoT: [Cryptography — Encryption § Chunk
//! Root]).
//!
//! A STREAM tag proves that some holder of the file key sealed a chunk at its place, and every
//! album member holds that key. The manifest therefore signs the root of a Merkle tree over the
//! chunks, so a chunk can be trusted as the signer's before the rest of the file has arrived. The
//! tree is the Merkle Tree Hash of RFC 9162 § 2.1.1 with SHA-256: a leaf is a ciphertext chunk
//! with its tag, and the header is in no leaf because the manifest signs each of its fields.
//!
//! The list of leaf hashes is not secret and not signed. Whoever holds the blob derives it, and a
//! reader accepts one only when it has as many leaves as the signed length makes chunks and hashes
//! to the signed root.
//!
//! [Cryptography — Encryption § Chunk Root]: https://docs/design/cryptography/encryption/#chunk-root

use super::header::HEADER_LEN;
use super::stream::{CIPHERTEXT_CHUNK, chunk_count};
use crate::crypto::hash::{Hash32, Sha256Hasher};

const LEAF: u8 = 0x00;
const NODE: u8 = 0x01;

/// The leaf hash of one ciphertext chunk, its tag included.
#[must_use]
pub fn chunk_hash(chunk: &[u8]) -> Hash32 {
    let mut hasher = Sha256Hasher::new();
    hasher.update(&[LEAF]);
    hasher.update(chunk);
    hasher.finalize()
}

fn node(left: &Hash32, right: &Hash32) -> Hash32 {
    let mut hasher = Sha256Hasher::new();
    hasher.update(&[NODE]);
    hasher.update(&left.0);
    hasher.update(&right.0);
    hasher.finalize()
}

/// The root over leaves that arrive in order, holding one hash for each level of the tree.
#[derive(Debug, Clone, Default)]
pub struct ChunkRoot {
    leaves: u64,
    /// The roots of the complete subtrees so far, the largest first: one for each set bit of
    /// `leaves`.
    subtrees: Vec<Hash32>,
}

impl ChunkRoot {
    /// Add the next leaf.
    pub fn push(&mut self, leaf: Hash32) {
        let mut hash = leaf;
        // Each trailing one bit is a complete subtree of the size `hash` now covers.
        for _ in 0..self.leaves.trailing_ones() {
            let left = self.subtrees.pop().expect("one subtree for each set bit");
            hash = node(&left, &hash);
        }
        self.subtrees.push(hash);
        self.leaves += 1;
    }

    /// The root. Of no leaves it is the hash of nothing, which no blob has.
    #[must_use]
    pub fn finish(self) -> Hash32 {
        let mut subtrees = self.subtrees.into_iter().rev();
        let Some(last) = subtrees.next() else {
            return Sha256Hasher::new().finalize();
        };
        subtrees.fold(last, |right, left| node(&left, &right))
    }
}

/// Derives the leaf hashes of a STREAM blob from its bytes, which may arrive in pieces of any
/// size. It holds no part of them.
#[derive(Clone)]
pub struct ChunkHasher {
    /// Bytes of the blob seen so far, the header included.
    offset: u64,
    current: Sha256Hasher,
    leaves: Vec<Hash32>,
}

impl std::fmt::Debug for ChunkHasher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkHasher")
            .field("offset", &self.offset)
            .field("leaves", &self.leaves.len())
            .finish_non_exhaustive()
    }
}

impl Default for ChunkHasher {
    fn default() -> Self {
        Self {
            offset: 0,
            current: Self::leaf(),
            leaves: Vec::new(),
        }
    }
}

impl ChunkHasher {
    fn leaf() -> Sha256Hasher {
        let mut hasher = Sha256Hasher::new();
        hasher.update(&[LEAF]);
        hasher
    }

    fn close(&mut self) {
        let done = std::mem::replace(&mut self.current, Self::leaf());
        self.leaves.push(done.finalize());
    }

    /// Feed the next bytes of the blob.
    pub fn update(&mut self, mut bytes: &[u8]) {
        let header = (HEADER_LEN as u64).saturating_sub(self.offset);
        let skipped = usize::try_from(header).map_or(bytes.len(), |left| left.min(bytes.len()));
        self.offset += skipped as u64;
        bytes = &bytes[skipped..];
        while !bytes.is_empty() {
            let within = (self.offset - HEADER_LEN as u64) % CIPHERTEXT_CHUNK as u64;
            let room = CIPHERTEXT_CHUNK - within as usize;
            let (piece, rest) = bytes.split_at(room.min(bytes.len()));
            self.current.update(piece);
            self.offset += piece.len() as u64;
            if piece.len() == room {
                self.close();
            }
            bytes = rest;
        }
    }

    /// The leaves, once every byte has been fed.
    #[must_use]
    pub fn finish(mut self) -> Vec<Hash32> {
        let body = self.offset.saturating_sub(HEADER_LEN as u64);
        if !body.is_multiple_of(CIPHERTEXT_CHUNK as u64) {
            self.close();
        }
        self.leaves
    }
}

/// The leaf hashes of one file, proven against its signed root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkHashes(Vec<Hash32>);

impl ChunkHashes {
    /// How many bytes the list of a file of `plaintext_size` bytes has on the wire.
    #[must_use]
    pub const fn wire_len(plaintext_size: u64) -> u64 {
        chunk_count(plaintext_size) * 32
    }

    /// Accept `wire`, the leaf hashes one after another, as those of the file a manifest signs.
    /// `None` unless there is one for each chunk that `plaintext_size` makes and they hash to
    /// `root`. Whoever sent another list is wrong, whatever it holds.
    #[must_use]
    pub fn verified(wire: &[u8], plaintext_size: u64, root: &Hash32) -> Option<Self> {
        if wire.len() as u64 != Self::wire_len(plaintext_size) {
            return None;
        }
        let (leaves, _) = wire.as_chunks::<32>();
        let mut tree = ChunkRoot::default();
        for leaf in leaves {
            tree.push(Hash32(*leaf));
        }
        (tree.finish() == *root).then(|| Self(leaves.iter().copied().map(Hash32).collect()))
    }

    /// How many chunks the file has.
    #[must_use]
    pub fn count(&self) -> usize {
        self.0.len()
    }

    /// Whether `chunk` is chunk `index` of the signed file.
    #[must_use]
    pub fn admits(&self, index: u32, chunk: &[u8]) -> bool {
        self.0
            .get(index as usize)
            .is_some_and(|leaf| *leaf == chunk_hash(chunk))
    }
}

#[cfg(test)]
mod tests;
