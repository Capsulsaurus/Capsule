//! The recovery kit: the account's sealed escrows in the user's own hands (SSoT: [Backup —
//! Recovery Kit]).
//!
//! The kit is a file with everything the server's escrow slots hold, byte for byte. Its **printed
//! part** is short enough to type: the wrapped master key and the sealed identity, in lines that
//! each carry a check, so a typing mistake is found on its line. Neither opens anything without the
//! recovery secret, and neither holds it.
//!
//! [Backup — Recovery Kit]: https://docs/design/backup-recovery/#recovery-kit

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cbor;
use crate::crypto::escrow_write::{RootBlobs, RootEscrow};
use crate::crypto::hash::hash_bytes;

/// The version of the file and of the printed part.
pub const RECOVERY_KIT_FORMAT: u16 = 1;

/// What the file says it is.
const KIND: &str = "capsule-recovery-kit";

/// The first line of the printed part.
const PRINTED_TITLE: &str = "CAPSULE RECOVERY KIT 1";

/// The bytes a printed line carries, before its check byte.
const LINE_BYTES: usize = 19;

/// Crockford's base32: no I, L, O or U, so nothing is mistaken for a digit.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Why a kit does not read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KitError {
    /// It is neither the file nor the printed part.
    #[error("this is not a recovery kit")]
    NotAKit,
    /// A newer version of Capsule made it.
    #[error("this recovery kit is of format {found}, and this version reads {RECOVERY_KIT_FORMAT}")]
    Format {
        /// The format it says it has.
        found: u16,
    },
    /// A line of the printed part is mistyped, missing or out of place.
    #[error("line {line} of the recovery kit does not check: compare it with the paper")]
    Line {
        /// The line, as it is numbered.
        line: usize,
    },
    /// Every line checks and the whole does not, so lines are missing at the end or are another
    /// kit's.
    #[error("the recovery kit is incomplete, or its lines are from two kits")]
    Incomplete,
}

/// One album's keys, sealed under the master key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KitAlbum {
    /// The album.
    pub album_id: Uuid,
    /// The generation of the slot it was read from.
    pub generation: u64,
    /// Its sealed keys.
    #[serde(with = "serde_bytes")]
    pub sealed: Vec<u8>,
}

/// The file, and the copy a device keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryKit {
    kind: String,
    format: u16,
    /// The account.
    pub user_id: Uuid,
    /// The master-key escrow, with the statement that authorized it.
    pub root: RootEscrow,
    /// The album escrows, in the order of the albums' ids.
    pub albums: Vec<KitAlbum>,
}

/// What a recovery needs of a kit, from either form of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KitContents {
    /// The account.
    pub user_id: Uuid,
    /// The generation of the escrow the kit holds.
    pub generation: u64,
    /// The wrapped master key and the sealed identity.
    pub blobs: RootBlobs,
    /// The album escrows. `None` from the printed part, which has no room for them.
    pub albums: Option<Vec<KitAlbum>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Printed {
    user_id: Uuid,
    generation: u64,
    blobs: RootBlobs,
}

impl RecoveryKit {
    /// A kit of these escrows.
    #[must_use]
    pub fn new(user_id: Uuid, root: RootEscrow, mut albums: Vec<KitAlbum>) -> Self {
        albums.sort_by_key(|album| album.album_id);
        Self {
            kind: KIND.to_owned(),
            format: RECOVERY_KIT_FORMAT,
            user_id,
            root,
            albums,
        }
    }

    /// The file: canonical CBOR.
    ///
    /// # Panics
    ///
    /// Never: every field encodes.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("a recovery kit encodes")
    }

    /// Read the file.
    ///
    /// # Errors
    ///
    /// [`KitError::NotAKit`] and [`KitError::Format`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, KitError> {
        #[derive(Deserialize)]
        struct Head {
            kind: String,
            format: u16,
        }
        let head: Head = cbor::from_slice(bytes).map_err(|_| KitError::NotAKit)?;
        if head.kind != KIND {
            return Err(KitError::NotAKit);
        }
        if head.format != RECOVERY_KIT_FORMAT {
            return Err(KitError::Format { found: head.format });
        }
        cbor::from_slice(bytes).map_err(|_| KitError::NotAKit)
    }

    /// The part to print: a title, and numbered lines of eight groups of four characters.
    ///
    /// # Panics
    ///
    /// Never: every field encodes.
    #[must_use]
    pub fn printed(&self) -> String {
        let mut bytes = cbor::to_canonical_vec(&Printed {
            user_id: self.user_id,
            generation: self.root.generation(),
            blobs: self.root.blobs.clone(),
        })
        .expect("a printed kit encodes");
        let sum = hash_bytes(&bytes);
        bytes.extend_from_slice(&sum.as_bytes()[..4]);
        let mut text = format!("{PRINTED_TITLE}\n");
        for (index, chunk) in bytes.chunks(LINE_BYTES).enumerate() {
            let number = index + 1;
            let mut line = chunk.to_vec();
            line.push(line_check(number, chunk));
            let encoded = encode(&line);
            let groups: Vec<_> = encoded
                .as_bytes()
                .chunks(4)
                .map(|group| std::str::from_utf8(group).expect("base32 is ASCII"))
                .collect();
            writeln!(text, "{number:02} {}", groups.join(" ")).expect("a string takes any text");
        }
        text
    }
}

impl KitContents {
    /// Read either form of a kit.
    ///
    /// # Errors
    ///
    /// [`KitError`].
    pub fn read(bytes: &[u8]) -> Result<Self, KitError> {
        match std::str::from_utf8(bytes) {
            Ok(text) if text.contains(PRINTED_TITLE) => Self::from_printed(text),
            _ => RecoveryKit::from_bytes(bytes).map(|kit| Self {
                user_id: kit.user_id,
                generation: kit.root.generation(),
                blobs: kit.root.blobs,
                albums: Some(kit.albums),
            }),
        }
    }

    /// Read the printed part as a person typed it: either case, any spacing, and `O`, `I` and `L`
    /// for the digits they look like.
    fn from_printed(text: &str) -> Result<Self, KitError> {
        let mut bytes = Vec::new();
        let mut expected = 1;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line == PRINTED_TITLE {
                continue;
            }
            let wrong = KitError::Line { line: expected };
            let (number, rest) = line.split_once(char::is_whitespace).ok_or(wrong.clone())?;
            if number.parse() != Ok(expected) {
                return Err(wrong);
            }
            let mut decoded = decode(rest).ok_or(wrong.clone())?;
            let check = decoded.pop().ok_or(wrong.clone())?;
            if check != line_check(expected, &decoded) {
                return Err(wrong);
            }
            bytes.extend_from_slice(&decoded);
            expected += 1;
        }
        let split = bytes.len().checked_sub(4).ok_or(KitError::Incomplete)?;
        let (body, sum) = bytes.split_at(split);
        if hash_bytes(body).as_bytes()[..4] != *sum {
            return Err(KitError::Incomplete);
        }
        let printed: Printed = cbor::from_slice(body).map_err(|_| KitError::NotAKit)?;
        Ok(Self {
            user_id: printed.user_id,
            generation: printed.generation,
            blobs: printed.blobs,
            albums: None,
        })
    }
}

/// One byte over a line's number and content. It finds a typing mistake, and no more is asked of
/// it: the whole has a hash, and what is inside is authenticated.
fn line_check(number: usize, chunk: &[u8]) -> u8 {
    let mut input = number.to_string().into_bytes();
    input.push(b':');
    input.extend_from_slice(chunk);
    hash_bytes(&input).as_bytes()[0]
}

fn encode(bytes: &[u8]) -> String {
    let mut text = String::new();
    let (mut held, mut bits) = (0u32, 0u32);
    for byte in bytes {
        held = (held << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            text.push(char::from(ALPHABET[(held >> bits) as usize & 31]));
        }
    }
    if bits > 0 {
        text.push(char::from(ALPHABET[(held << (5 - bits)) as usize & 31]));
    }
    text
}

fn decode(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let (mut held, mut bits) = (0u32, 0u32);
    for letter in text.chars().filter(|letter| !letter.is_whitespace()) {
        let letter = match letter.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            other => other,
        };
        let value = ALPHABET
            .iter()
            .position(|known| char::from(*known) == letter)?;
        held = (held << 5) | u32::try_from(value).ok()?;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((held >> bits) as u8);
        }
        held &= (1 << bits) - 1;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests;
