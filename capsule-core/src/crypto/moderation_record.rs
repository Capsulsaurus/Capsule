//! The moderation record: what an operator did to an account, in a form the account can keep and
//! check (SSoT: [Moderation — The Moderation Record]).
//!
//! Every action writes one [`ModerationEntry`], signed under the server's attestation key and
//! chained to the entry before it. An honest operator's action is then provable, and a record
//! that was rewritten or cut short is seen by the client that holds the earlier copy
//! ([`check_record`]). No signature makes a dishonest operator write an entry: an effect that no
//! entry explains is the client's to notice.
//!
//! It lives in `crypto` for the reason [`crate::crypto::receipts`] does: the server that signs and
//! the client that checks share one definition.
//!
//! [Moderation — The Moderation Record]: https://docs/design/moderation/#the-moderation-record

use std::collections::{BTreeMap, BTreeSet};

use ciborium::Value;
use serde::{Deserialize, Serialize};

use crate::cbor::{self, CanonicalError, OpenMap};
use crate::crypto::hash::{Hash32, hash_bytes};
use crate::crypto::keys::{HybridSignature, HybridVerifyingKey};
use crate::crypto::signed_kind::SignedKind;

/// The version every entry carries. A custody receipt's version and fields are others, so neither
/// can be read as the other, and each is signed as its own [`SignedKind`].
pub const MODERATION_ENTRY_VERSION: &str = "moderation-entry/v1";

/// The signed core of a [`ModerationEntry`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModerationEntryCore {
    /// Schema version ([`MODERATION_ENTRY_VERSION`]).
    pub version: String,
    /// The server's canonical origin, which binds the entry to one server.
    pub server_id: String,
    /// Fingerprint of the attestation key that signed; survives rotation.
    pub server_key_id: Hash32,
    /// The account the action was taken against.
    pub account: String,
    /// Counts from 1 in the account's record.
    pub seq: u64,
    /// SHA-256 over the entry before this one; absent only for the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_entry_hash: Option<Hash32>,
    /// What was done.
    pub action: String,
    /// The assets it was done to. Empty when it was the account.
    pub assets: Vec<String>,
    /// Why, where policy permits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The server's clock when it was done (RFC 3339).
    pub recorded_at: String,
    /// Keys a newer writer added that this build does not know, preserved verbatim and signed
    /// over. Empty (and so wire-absent) on everything this build writes.
    #[serde(flatten)]
    pub unknown: BTreeMap<String, Value>,
}

// `Value` holds floats, so it is only `PartialEq`; see `provenance::ManifestCore`.
impl Eq for ModerationEntryCore {}

impl<'de> Deserialize<'de> for ModerationEntryCore {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let mut m = OpenMap::deserialize("moderation entry core", d)?;
        Ok(Self {
            version: m.take("version")?,
            server_id: m.take("server_id")?,
            server_key_id: m.take("server_key_id")?,
            account: m.take("account")?,
            seq: m.take("seq")?,
            prior_entry_hash: m.take_opt("prior_entry_hash")?,
            action: m.take("action")?,
            assets: m.take("assets")?,
            reason: m.take_opt("reason")?,
            recorded_at: m.take("recorded_at")?,
            unknown: m.into_unknown(),
        })
    }
}

impl ModerationEntryCore {
    /// The canonical bytes the attestation signature covers.
    #[must_use]
    pub fn signing_bytes(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("moderation-entry core serializes")
    }
}

/// One entry of an account's moderation record, with the server's hybrid signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModerationEntry {
    /// The signed core.
    pub core: ModerationEntryCore,
    /// Hybrid Ed25519 + ML-DSA-65 signature under the server attestation key.
    pub server_sig: HybridSignature,
}

impl ModerationEntry {
    /// Decode a canonical-CBOR entry (the served and persisted form).
    pub fn from_canonical_cbor(bytes: &[u8]) -> Result<Self, CanonicalError> {
        cbor::from_slice(bytes)
    }

    /// Encode the full signed entry as canonical CBOR.
    #[must_use]
    pub fn to_canonical_cbor(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("moderation entry serializes")
    }

    /// What the next entry names as its `prior_entry_hash`.
    #[must_use]
    pub fn chain_hash(&self) -> Hash32 {
        hash_bytes(&self.to_canonical_cbor())
    }

    /// Verify the hybrid signature under a specific attestation public key.
    #[must_use]
    pub fn verify_under(&self, key: &HybridVerifyingKey) -> bool {
        key.verify(
            SignedKind::ModerationEntry,
            &self.core.signing_bytes(),
            &self.server_sig,
        )
    }
}

/// Why a served record is not the account's whole record. Each names the entry it was found at.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecordFault {
    /// The signature verifies under no attestation key this client trusts.
    #[error("entry {seq} is not signed by an attestation key this library trusts")]
    Signature {
        /// The entry's own number.
        seq: u64,
    },
    /// The entry is of a version this build does not know, so what it says is not known either.
    #[error("entry {seq} is of a version this build does not know")]
    Version {
        /// The entry's own number.
        seq: u64,
    },
    /// The entry is of another account or another server.
    #[error("entry {seq} is not of this account's record on this server")]
    Foreign {
        /// The entry's own number.
        seq: u64,
    },
    /// An entry is missing: the numbers do not run on, or fewer were served than this client has
    /// seen.
    #[error("entry {seq} is missing from the record")]
    Gap {
        /// The first number that is missing.
        seq: u64,
    },
    /// There are two records: an entry does not follow the one before it, or differs from the one
    /// this client kept under the same number.
    #[error("entry {seq} does not continue the record this library has seen")]
    Fork {
        /// The first number at which they part.
        seq: u64,
    },
}

/// Whose record it is, and what its signatures are checked with.
#[derive(Debug, Clone, Copy)]
pub struct RecordOf<'a> {
    /// The account.
    pub account: &'a str,
    /// The server's canonical origin.
    pub server_id: &'a str,
    /// The attestation keys this client trusts for the server.
    pub keys: &'a [HybridVerifyingKey],
}

/// Check `served`, the record as the server gives it now, against `kept`, the entries this client
/// verified before, both oldest first.
///
/// # Errors
///
/// The first [`RecordFault`], in the order of the record. The entries before it are sound, and
/// what is kept is still evidence whatever was served.
pub fn check_record(
    of: RecordOf<'_>,
    kept: &[ModerationEntry],
    served: &[ModerationEntry],
) -> Result<(), RecordFault> {
    let mut before: Option<&ModerationEntry> = None;
    for (index, entry) in served.iter().enumerate() {
        let core = &entry.core;
        let seq = core.seq;
        if !of.keys.iter().any(|key| entry.verify_under(key)) {
            return Err(RecordFault::Signature { seq });
        }
        if core.version != MODERATION_ENTRY_VERSION {
            return Err(RecordFault::Version { seq });
        }
        if core.account != of.account || core.server_id != of.server_id {
            return Err(RecordFault::Foreign { seq });
        }
        let expected = before.map_or(1, |before| before.core.seq.saturating_add(1));
        if seq > expected {
            return Err(RecordFault::Gap { seq: expected });
        }
        let follows = core.prior_entry_hash == before.map(ModerationEntry::chain_hash);
        let same = kept.get(index).is_none_or(|kept| kept == entry);
        if seq < expected || !follows || !same {
            return Err(RecordFault::Fork { seq });
        }
        before = Some(entry);
    }
    match kept.get(served.len()) {
        Some(missing) => Err(RecordFault::Gap {
            seq: missing.core.seq,
        }),
        None => Ok(()),
    }
}

/// What a verified record says is in force now: whether the account is suspended, and the assets
/// that are held. An effect the server applies that is not here is one no entry explains.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Explained {
    /// Whether the last act on the account itself suspended it.
    pub suspended: bool,
    /// The assets taken down or held and not released since.
    pub held: BTreeSet<String>,
}

/// Replay `entries`, oldest first. An action this build does not know explains nothing.
#[must_use]
pub fn explained(entries: &[ModerationEntry]) -> Explained {
    let mut state = Explained::default();
    for ModerationEntry { core, .. } in entries {
        match core.action.as_str() {
            "suspended" => state.suspended = true,
            "reinstated" => state.suspended = false,
            "taken_down" | "legal_hold" => state.held.extend(core.assets.iter().cloned()),
            "hold_lifted" => state.held.retain(|asset| !core.assets.contains(asset)),
            action => tracing::debug!(action, seq = core.seq, "an unknown moderation action"),
        }
    }
    state
}

#[cfg(test)]
mod tests;
