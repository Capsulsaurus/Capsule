//! The commitment to an album's past that every commit carries on. The album context of epoch
//! *n + 1* holds two hash chains over the epochs up to *n*: one over their keys, one over what each
//! admitted when it closed. A member checks that a commit extends them, and a joiner recomputes
//! them over the history it is handed. They cover earlier epochs only, because the AMK of the
//! epoch a commit opens comes from the key schedule that the context itself feeds.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::super::admission::EpochClosing;
use super::AMK_LEN;
use crate::crypto::hash::{Hash32, Sha256Hasher};
use crate::crypto::keys::HybridVerifyingKey;
use crate::crypto::label::Label;

/// The heads of the two chains.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryHeads {
    /// `H(n) = SHA-256(label || H(n-1) || album_id || n || write_tier_pub || amk_commitment)`.
    pub keys: Hash32,
    /// `C(n) = SHA-256(label || C(n-1) || album_id || n || digest || count)`.
    pub closings: Hash32,
}

/// What the chains cover of one epoch.
pub(super) struct PastEpoch<'a> {
    pub version: u32,
    pub write_tier_pub: &'a HybridVerifyingKey,
    pub amk_commitment: Hash32,
    pub closing: EpochClosing,
}

impl HistoryHeads {
    /// The heads of an album with no closed epoch.
    pub(super) fn genesis() -> Self {
        let none = Hash32::from_bytes([0; 32]);
        Self {
            keys: none,
            closings: none,
        }
    }

    /// The heads once `epoch` is closed too.
    pub(super) fn extended(self, album_id: Uuid, epoch: &PastEpoch<'_>) -> Self {
        let version = epoch.version.to_be_bytes();
        let link = |label: Label, before: Hash32, rest: [&[u8]; 2]| {
            let mut hasher = Sha256Hasher::new();
            let head: [&[u8]; 4] = [
                label.as_bytes(),
                before.as_bytes(),
                album_id.as_bytes(),
                &version,
            ];
            for part in head.into_iter().chain(rest) {
                hasher.update(part);
            }
            hasher.finalize()
        };
        Self {
            keys: link(
                Label::KeyHistory,
                self.keys,
                [
                    &epoch.write_tier_pub.to_bytes(),
                    epoch.amk_commitment.as_bytes(),
                ],
            ),
            closings: link(
                Label::ClosingHistory,
                self.closings,
                [
                    epoch.closing.digest.as_bytes(),
                    &epoch.closing.count.to_be_bytes(),
                ],
            ),
        }
    }
}

/// The commitment to one epoch's AMK, which anyone may see and only the key itself matches.
pub(super) fn amk_commitment(album_id: Uuid, version: u32, amk: &[u8; AMK_LEN]) -> Hash32 {
    let mut hasher = Sha256Hasher::new();
    hasher.update(Label::AmkCommitment.as_bytes());
    hasher.update(album_id.as_bytes());
    hasher.update(&version.to_be_bytes());
    hasher.update(amk);
    hasher.finalize()
}
