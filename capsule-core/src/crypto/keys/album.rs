//! Album Master Keys (AMKs) and per-file/blob key derivation.
//!
//! An album has one 32-byte content key per epoch (`AMK_v{n}`). Where the album is an MLS group,
//! that key is the epoch's MLS exporter output, exported once and stored before it seals anything
//! (ADR-0027). Where it has no group, which is every album a client makes today, its owner draws
//! the key at random ([`Amk::generate`]). Per-file and per-blob keys are derived from the AMK via
//! HKDF-SHA512 with a scope-unique salt (the file/blob UUID with the write's fresh nonce folded
//! in, so a same-id rewrite re-rolls the key) and a versioned label (SSoT: [Cryptography — Album Keys § Album Master Keys] and
//! [Encryption § Asset Key Derivation]).
//!
//! [Cryptography — Album Keys § Album Master Keys]: https://docs/design/cryptography/album-keys/#album-master-keys-amks
//! [Encryption § Asset Key Derivation]: https://docs/design/cryptography/encryption/#asset-key-derivation

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::crypto::label::Label;
use crate::crypto::{kdf, rng};

/// The monotonic epoch identifier for an AMK (`amk_version`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AmkVersion(pub u32);

impl AmkVersion {
    /// The first epoch minted at album creation.
    pub const FIRST: AmkVersion = AmkVersion(1);

    /// The next epoch after this one.
    pub fn next(self) -> AmkVersion {
        AmkVersion(self.0 + 1)
    }
}

/// The kinds of signed document sealed under an album's AMK.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DocKind {
    /// An album's label record, keyed by its `album_id`.
    Album,
    /// A stack's label record, keyed by its `stack_id`.
    Stack,
    /// An album-group assertion, keyed by the `album_id` it is written into.
    GroupAssertion,
}

impl DocKind {
    /// The kind's versioned HKDF label.
    fn label(self) -> Label {
        match self {
            Self::Album => Label::AlbumDoc,
            Self::Stack => Label::StackDoc,
            Self::GroupAssertion => Label::GroupAssertion,
        }
    }
}

/// The 32-byte album content key of one epoch. Holding it lets you decrypt; not
/// holding it means you cannot (secrecy is enforced by encryption, authorization by
/// signatures — see [`HybridSigningKey`](super::HybridSigningKey) write-tier keys).
/// Zeroed on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct Amk([u8; 32]);

impl Amk {
    /// Draw a random AMK for a new epoch of an album that has no MLS group.
    pub fn generate() -> Self {
        Self(rng::random_array::<32>())
    }

    /// Wrap raw AMK bytes: an epoch's exporter output, or a key from the escrowed ledger.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Borrow the raw bytes (for escrow into the backup AMK ledger).
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Derive the per-file AES-256 key:
    /// `HKDF(ikm=AMK, salt=file_id || nonce_prefix, info="asset-file/v1")`.
    ///
    /// The fresh `nonce_prefix` drawn for *this* encryption is folded into the salt, so a
    /// same-epoch [`replace`] (constant `file_id`) re-rolls the **key**, not merely the
    /// nonce — no `(file_key, nonce_prefix)` pair is ever reused, which is what lets the
    /// STREAM counter safely start at zero. The re-keying writers in
    /// `crypto::encryption`'s re-keying writers draw the nonce and derive together (the salt
    /// depends on the nonce). SSoT: [Encryption § Asset Key Derivation].
    ///
    /// [`replace`]: https://docs/design/cryptography/encryption/#re-keying-on-rewrite
    /// [Encryption § Asset Key Derivation]: https://docs/design/cryptography/encryption/#asset-key-derivation
    pub fn derive_file_key(&self, file_id: &Uuid, nonce_prefix: &[u8]) -> [u8; 32] {
        derive_scoped(&self.0, file_id, nonce_prefix, Label::AssetFile)
    }

    /// Derive the per-metadata-blob AES-256 key:
    /// `HKDF(ikm=AMK, salt=blob_id || nonce, info="metadata-blob/v1")`.
    ///
    /// The blob's fresh 12-byte `nonce` is folded into the salt, so the key is re-derived
    /// per write even though `blob_id` (the asset id) is constant across a `metadata-update`.
    pub fn derive_blob_key(&self, blob_id: &Uuid, nonce: &[u8]) -> [u8; 32] {
        derive_scoped(&self.0, blob_id, nonce, Label::MetadataBlob)
    }

    /// Derive the per-write AES-256 key of a signed document of `kind`:
    /// `HKDF(ikm=AMK, salt=doc_id || nonce, info=kind's label)`.
    ///
    /// Each kind has its own label, so a document of one kind never opens as another, nor as an
    /// asset's metadata blob.
    pub fn derive_doc_key(&self, kind: DocKind, doc_id: &Uuid, nonce: &[u8]) -> [u8; 32] {
        derive_scoped(&self.0, doc_id, nonce, kind.label())
    }

    /// Derive the AES-256 key that wraps an externally-chosen file key `K` for an adopted
    /// [web-upload drop](https://docs/design/web-upload/) (`key_mode = wrapped`):
    /// `HKDF(ikm=AMK, salt=file_id || wrap_nonce, info="asset-keywrap/v1")`.
    ///
    /// The fresh `wrap_nonce` is folded into the salt exactly as `nonce_prefix` is for a
    /// derived file key, so no `(wrap_key, wrap_nonce)` pair repeats even under a constant
    /// `file_id`. Used only by the keywrap seal/unseal path
    /// ([`crate::crypto::encryption::seal_file_key`]).
    pub fn derive_wrap_key(&self, file_id: &Uuid, wrap_nonce: &[u8]) -> [u8; 32] {
        derive_scoped(&self.0, file_id, wrap_nonce, Label::AssetKeywrap)
    }
}

/// Derive a 32-byte key salted on `id || fold`, the shared shape of every per-scope key
/// (file, blob, wrap): the scope UUID gives domain separation and the folded fresh nonce
/// makes the salt unique per write, so no `(key, nonce)` pair repeats.
fn derive_scoped(ikm: &[u8; 32], id: &Uuid, fold: &[u8], info: Label) -> [u8; 32] {
    let mut salt = Vec::with_capacity(id.as_bytes().len() + fold.len());
    salt.extend_from_slice(id.as_bytes());
    salt.extend_from_slice(fold);
    kdf::derive_key32(ikm, &salt, info)
}

impl std::fmt::Debug for Amk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Amk(****)")
    }
}

#[cfg(test)]
mod tests;
