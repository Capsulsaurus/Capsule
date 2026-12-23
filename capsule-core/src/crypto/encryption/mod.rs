//! Asset and metadata encryption — the only place AES-256-GCM is invoked for user data.
//!
//! Every blob begins with the `header`, which commits to its key, and a file's manifest signs a
//! root over its `chunks`.
//!
//! The constructions (SSoT: [Cryptography — Encryption]):
//! - `stream` — AES-256-GCM STREAM for asset bytes (originals + derivatives), supporting
//!   streaming, ranged reads, and per-chunk authentication.
//! - `blob` — single-shot AES-256-GCM for small records that are fetched whole.
//! - `envelope` — a key sealed for a record that is not a blob: the drop and share-scope wraps.
//! - `keywrap` — `asset-keywrap/v1` seal/unseal for an externally-chosen file key carried
//!   under `key_mode = wrapped` (an adopted web-upload drop).
//! - `rekey` — the re-keying writers that fold a fresh nonce into the key salt and refuse
//!   to reuse the nonce they supersede (a same-epoch `replace` / `metadata-update`).
//!
//! [Cryptography — Encryption]: https://docs/design/cryptography/encryption/

mod blob;
mod chunks;
mod envelope;
mod header;
mod keywrap;
mod reading;
mod rekey;
mod stream;

// Every public item of the modules, because this barrel is their only public path (#480).
pub use blob::{
    MIN_BLOB_LEN, NONCE_LEN, blob_ciphertext_hash, blob_commitment, blob_nonce, open_blob,
    seal_blob, seal_blob_with_nonce,
};
pub use chunks::{ChunkHasher, ChunkHashes, ChunkRoot, chunk_hash};
pub(crate) use envelope::seal_key_envelope_with_nonce;
pub use envelope::{open_key_envelope, seal_key_envelope};
pub use header::{
    BLOB_FORMAT_VERSION, BLOB_MAGIC, BlobHeader, BlobKind, DescribedBlob, HEADER_LEN, HeaderError,
    NO_EPOCH,
};
pub use keywrap::{
    WRAP_NONCE_LEN, WRAPPED_FILE_KEY_LEN, recover_file_key, recover_file_key_parts, seal_file_key,
    unseal_file_key,
};
pub use reading::{AddressCheck, Unreadable};
pub use rekey::{
    RekeyStreamError, encrypt_asset_rekey, encrypt_asset_rekey_stream,
    encrypt_asset_rekey_stream_with_prefix, encrypt_asset_rekey_with_prefix, open_document,
    seal_document, seal_metadata_blob, seal_metadata_blob_with_nonce,
};
pub use stream::{
    AssetEncryption, CIPHERTEXT_CHUNK, CiphertextReader, NONCE_PREFIX_LEN, PLAINTEXT_CHUNK,
    PlaintextReader, StreamDecryptor, StreamError, StreamId, TAG_LEN, chunk_count, ciphertext_len,
    decrypt_asset, decrypt_asset_vec, decrypt_chunk, encrypt_asset, encrypt_asset_vec_full,
    encrypt_asset_vec_with_prefix, encrypt_asset_with_prefix,
};
