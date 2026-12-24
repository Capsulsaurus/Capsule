//! How an entry of a resync stands to the chain head a client holds for its asset.
//!
//! The server's word that the numbering was rebuilt resets a client's marks, so during a resync
//! they order nothing. The chain does: every record names its predecessor, so an entry is newer
//! than what is held exactly when it descends from it, whatever number it was given
//! ([Sync — cursor authenticity and anti-rewind]). Every client judges by this one function.
//!
//! [Sync — cursor authenticity and anti-rewind]: https://docs/design/sync/#cursor-authenticity-and-anti-rewind

use super::ProvenanceRecord;
use crate::crypto::hash::{self, Hash32};

/// The most records a walk back from a head reads: a chain longer than this is refused rather than
/// followed without bound. Every record of a chain is one lifecycle write of one asset, so a real
/// chain is far shorter.
pub const MAX_HISTORY_RECORDS: usize = 4096;

/// What a client holds for one asset, as far as a resync is judged by it: the chain head and
/// whether that head deleted the asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldHead {
    /// The SHA-256 of the head's provenance record, as the feed served it.
    pub hash: Hash32,
    /// Whether the asset is deleted here.
    pub deleted: bool,
}

/// One feed entry, as far as its place in the chain goes.
#[derive(Debug, Clone, Copy)]
pub struct ServedEntry<'a> {
    /// The asset the entry names, as the feed spells it: an id's text or its bytes.
    pub asset_id: &'a [u8],
    /// The served provenance record; empty when the entry carries none.
    pub record: &'a [u8],
    /// Whether the entry deletes the asset.
    pub deleted: bool,
    /// Whether the server says it purged the asset.
    pub purged: bool,
}

/// How an entry of a resync stands to the head a client holds for its asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Continuity {
    /// Nothing is held for the asset: the entry applies.
    New,
    /// The entry is the held head, deleted or live as it is held: there is nothing to apply.
    Same,
    /// The entry's record names the held head as its predecessor, or its checkpoint stands for it:
    /// it applies.
    Extends,
    /// The entry is neither. It may descend from the held head through records it does not
    /// carry, which walking its chain back establishes; until then what is held stands.
    Unproven,
}

impl ServedEntry<'_> {
    /// The record, when it decodes and is one of the asset the entry names.
    fn decoded(&self) -> Option<ProvenanceRecord> {
        let record = ProvenanceRecord::decode(self.record).ok()?;
        let named = self.asset_id == record.asset_id.as_bytes()
            || self.asset_id == record.asset_id.to_string().as_bytes();
        named.then_some(record)
    }

    /// The chain head the entry serves: its record's hash, when the record decodes and is one of
    /// the asset the entry names.
    #[must_use]
    pub fn head(&self) -> Option<Hash32> {
        self.decoded().map(|_| hash::hash_bytes(self.record))
    }

    /// Judge the entry against what is held for its asset.
    ///
    /// A purge carries no record. It ends an asset already deleted here and takes back nothing
    /// else.
    #[must_use]
    pub fn continuity(&self, held: Option<&HeldHead>) -> Continuity {
        let Some(held) = held else {
            return Continuity::New;
        };
        let Some(record) = self.decoded() else {
            return if self.deleted && self.purged && held.deleted {
                Continuity::Extends
            } else {
                Continuity::Unproven
            };
        };
        if hash::hash_bytes(self.record) == held.hash {
            // A delete can land with no record of its own, so the head alone does not say that
            // the asset is live: one entry's word for that is not a restore.
            return if self.deleted == held.deleted {
                Continuity::Same
            } else {
                Continuity::Unproven
            };
        }
        if record.manifest.core.follows(&held.hash) {
            Continuity::Extends
        } else {
            Continuity::Unproven
        }
    }
}
