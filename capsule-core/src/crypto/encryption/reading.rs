//! What a blob that will not open is (SSoT: [Cryptography — Encryption § Reading a Blob]).
//!
//! It is in exactly one state, the first test that fails decides which, and each state has one
//! action: a corrupt copy is fetched again, a missing key is waited for, a blob sealed badly can
//! only be repaired by its author.
//!
//! [Cryptography — Encryption § Reading a Blob]: https://docs/design/cryptography/encryption/#reading-a-blob

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::header::HeaderError;
use super::stream::StreamError;
use crate::crypto::CryptoError;

/// Whether the bytes were compared with the content address their record names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressCheck {
    /// All of them were hashed, and they are the record's.
    Matches,
    /// All of them were hashed, and they are not.
    Differs,
    /// The address is unknown, or only a window of the blob was read. A failed tag then says the
    /// window is corrupt, and nothing about the blob.
    NotChecked,
}

/// The state of a blob that will not open, in the order the tests are made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unreadable {
    /// These bytes are not the blob. Fetch it again, from another copy.
    #[error("the copy is damaged")]
    Corrupt,
    /// A format, kind or suite this build does not know. Keep it and update.
    #[error("the blob needs a newer version of Capsule")]
    Unsupported,
    /// The right bytes, and not a well-formed blob of what the manifest describes. Only its author
    /// can repair it.
    #[error("the blob is not the one its manifest describes")]
    BadStructure,
    /// The key of its epoch is not on this device. Wait for it.
    #[error("this device does not hold the key")]
    KeyNotHeld,
    /// The key held for its epoch is not the one it was sealed under.
    #[error("the key held is not the blob's key")]
    WrongKey,
    /// The right key does not open the right bytes. Only its author can repair it.
    #[error("the blob was sealed badly by its author")]
    SealedBad,
}

impl Unreadable {
    /// The state's name in machine-readable output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Corrupt => "corrupt",
            Self::Unsupported => "unsupported",
            Self::BadStructure => "bad_structure",
            Self::KeyNotHeld => "key_not_held",
            Self::WrongKey => "wrong_key",
            Self::SealedBad => "sealed_bad",
        }
    }

    /// The state behind a header that was refused.
    #[must_use]
    pub fn of_header(error: HeaderError, address: AddressCheck) -> Self {
        match (error, address) {
            // With no address to say these are the right bytes, a strange beginning is damage.
            (_, AddressCheck::Differs) | (HeaderError::NotABlob, AddressCheck::NotChecked) => {
                Self::Corrupt
            }
            (HeaderError::Unsupported { .. }, _) => Self::Unsupported,
            (HeaderError::NotABlob | HeaderError::Disagrees(_), _) => Self::BadStructure,
            (HeaderError::WrongKey, _) => Self::WrongKey,
        }
    }

    fn of_tag(address: AddressCheck) -> Self {
        match address {
            AddressCheck::Matches => Self::SealedBad,
            AddressCheck::Differs | AddressCheck::NotChecked => Self::Corrupt,
        }
    }

    /// The state behind a file that did not decrypt, or `None` when the reader or the writer
    /// failed and the blob is not at fault.
    #[must_use]
    pub fn of_stream(error: &StreamError, address: AddressCheck) -> Option<Self> {
        match error {
            StreamError::Io(_) | StreamError::NotTheRecorded => None,
            StreamError::Header(error) => Some(Self::of_header(*error, address)),
            StreamError::Auth(_) => Some(Self::of_tag(address)),
            StreamError::SealedBad(_) => Some(Self::SealedBad),
            StreamError::Chunk(_) => Some(Self::Corrupt),
        }
    }

    /// The state behind a single-shot blob that did not open, or `None` for an error that says
    /// nothing about a blob.
    #[must_use]
    pub fn of_blob(error: &CryptoError, address: AddressCheck) -> Option<Self> {
        match error {
            CryptoError::Header(error) => Some(Self::of_header(*error, address)),
            CryptoError::Auth(_) => Some(Self::of_tag(address)),
            // No writer seals one over the bound, so it is not what its author meant to send.
            CryptoError::TooLarge { .. } => Some(match address {
                AddressCheck::Matches => Self::BadStructure,
                AddressCheck::Differs | AddressCheck::NotChecked => Self::Corrupt,
            }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
