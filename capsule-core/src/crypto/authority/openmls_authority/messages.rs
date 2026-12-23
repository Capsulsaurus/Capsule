//! The in-band key-delivery messages an album group exchanges over MLS application messages,
//! and the per-album [`HistoryPolicy`] that governs what a joiner is entitled to.
//!
//! SSoT: [Cryptography — MLS § History Delivery](https://docs/design/cryptography/mls/#history-delivery-for-new-joiners)
//! and [Album Keys — AMKs](https://docs/design/cryptography/album-keys/#album-master-keys-amks) (the
//! read/write capability split).
//!
//! Three payloads ride the group's encrypted application-message channel:
//!
//! - [`AlbumKeyDistribution`] `{ amk_version, amk_bytes }` — the doc-named steady-state broadcast:
//!   when a commit advances the epoch, the committer broadcasts the fresh epoch's AMK content key
//!   to **all members** (read capability), flipping their *pending* epoch (ceiling attested, key
//!   not yet local) to *present*.
//! - [`WriteTierDistribution`] `{ amk_version, write_tier_seed }` — the **write capability**: the
//!   private half of the per-epoch write-tier signing keypair the committer *minted* for the fresh
//!   epoch. Per the keys doc it is "distributed via MLS to **writers only**"; the public half rides
//!   the commit itself (authenticated AAD), so readers can verify manifests without ever holding
//!   the private half. See [`OpenMlsAuthority::writers`](super::OpenMlsAuthority::writers) for the
//!   recipient-set seam (today: all members).
//! - [`AlbumHistoryBundle`] — the join-time batch a committer sends a freshly-added member, one
//!   [`AmkHistoryEntry`] per prior epoch the album's [`HistoryPolicy`] entitles them to. Each entry
//!   carries that epoch's AMK **and** its write-tier public key, because a joiner cannot re-derive
//!   either for an epoch it never held (it joined after those epochs closed) — so without the
//!   bundle it could neither decrypt nor authorization-check a pre-join asset. Prior epochs are
//!   delivered **read-only** (no private write-tier halves — nobody signs new writes under an old
//!   epoch).
//!
//! All are wrapped in [`MlsAppPayload`] so one deprotected application message self-describes which
//! kind it is. The AMK content key itself is owned by
//! [Album Keys — AMKs](https://docs/design/cryptography/album-keys/#album-master-keys-amks); this module owns
//! only the *delivery envelope*.

use std::collections::{BTreeMap, BTreeSet};

use openmls::prelude::tls_codec::Deserialize as _;
use openmls::prelude::{MlsMessageIn, MlsMessageOut};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::upgrade::SignedUpgradeIntent;
use super::{AMK_LEN, WRITE_TIER_SEED_LEN};
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{HybridSignature, HybridVerifyingKey};

/// How much history a new joiner may decrypt, fixed **per album** at creation and read from the
/// album's MLS metadata on every add — never chosen per-add, so a member's history visibility
/// never depends on which device added them or in what order (SSoT: MLS § History Delivery).
/// Changing it is an album upgrade ceremony, never an ad-hoc per-add decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryPolicy {
    /// Full history (the default for shared albums): the joiner receives every prior AMK
    /// (`AMK_v1..AMK_current`) and can read every prior asset.
    Full,
    /// Capped history: the joiner receives only the most-recent `n` epochs' AMKs. Older assets
    /// remain visible but not decryptable (placeholders). `n = 0` collapses to "current epoch
    /// only"; a value ≥ the current epoch count is equivalent to [`Full`](Self::Full).
    Capped(u32),
}

impl HistoryPolicy {
    /// The inclusive `amk_version` range a joiner is entitled to when the album's current epoch
    /// (ceiling) is `ceiling`. Always includes the current epoch; the lower bound is `1` for
    /// [`Full`](Self::Full) and `ceiling - n + 1` (floored at `1`) for [`Capped(n)`](Self::Capped).
    ///
    /// This is a **pure function of `(policy, ceiling)`** — the load-bearing property that makes a
    /// joiner's history independent of which admin device performs the add.
    pub fn entitled_range(self, ceiling: u32) -> std::ops::RangeInclusive<u32> {
        debug_assert!(
            ceiling >= 1,
            "an album always has at least the genesis epoch"
        );
        let lo = match self {
            HistoryPolicy::Full => 1,
            HistoryPolicy::Capped(n) => ceiling.saturating_sub(n.saturating_sub(1)).max(1),
        };
        lo..=ceiling
    }
}

/// The doc-named steady-state AMK broadcast for **one** epoch: read capability delivered to all
/// members over an MLS application message. Its shape is fixed by MLS § History Delivery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumKeyDistribution {
    /// The epoch this key belongs to.
    pub amk_version: u32,
    /// The 32-byte AMK content key for that epoch.
    pub amk_bytes: [u8; AMK_LEN],
}

/// The per-epoch **write capability** delivery: the private half of the write-tier signing
/// keypair the committer minted for `amk_version`, sent over an MLS application message to the
/// epoch's writers (SSoT: [Album Keys — AMKs], "distributed via MLS to writers only"). The public half
/// is attested by the epoch's commit (authenticated AAD), so this message is the *only* way a
/// member obtains signing capability — it is never derivable from group secrets.
///
/// [Album Keys — AMKs]: https://docs/design/cryptography/album-keys/#album-master-keys-amks
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteTierDistribution {
    /// The epoch this write-tier key signs for.
    pub amk_version: u32,
    /// The 64-byte hybrid seed (Ed25519 secret ‖ ML-DSA ξ) of the epoch's write-tier signing key.
    #[serde(with = "serde_bytes")]
    pub write_tier_seed: Vec<u8>,
}

impl WriteTierDistribution {
    /// The seed as the fixed 64-byte array [`HybridSigningKey::from_seed64`] consumes, or a
    /// [`Message`](super::OpenMlsAuthorityError::Message) error on a malformed length.
    ///
    /// [`HybridSigningKey::from_seed64`]: crate::crypto::keys::HybridSigningKey::from_seed64
    pub(crate) fn seed64(
        &self,
    ) -> Result<Zeroizing<[u8; WRITE_TIER_SEED_LEN]>, super::OpenMlsAuthorityError> {
        self.write_tier_seed
            .as_slice()
            .try_into()
            .map(Zeroizing::new)
            .map_err(|_| {
                super::OpenMlsAuthorityError::Message(format!(
                    "write-tier seed for epoch {} is {} bytes, expected {WRITE_TIER_SEED_LEN}",
                    self.amk_version,
                    self.write_tier_seed.len()
                ))
            })
    }
}

/// One prior-epoch record in a join-time [`AlbumHistoryBundle`]. Carries both halves a joiner
/// needs but cannot re-derive for a pre-join epoch: the AMK (to decrypt) and the write-tier public
/// key (to authorization-check the epoch's manifests through `verify_asset`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmkHistoryEntry {
    /// The prior epoch.
    pub amk_version: u32,
    /// The 32-byte AMK content key for that epoch.
    pub amk_bytes: [u8; AMK_LEN],
    /// The write-tier public key attested for that epoch (what a manifest's `write_sig` is
    /// verified against).
    pub write_tier_pub: HybridVerifyingKey,
}

/// The join-time history batch a committer sends a newly-added member: the prior epochs the
/// album's [`HistoryPolicy`] entitles them to, current epoch excluded (the joiner derives that
/// from the group state delivered in its Welcome).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumHistoryBundle {
    /// One entry per entitled prior epoch, ascending by `amk_version`.
    pub entries: Vec<AmkHistoryEntry>,
}

/// The device signatures over leaves, each under the hash of the leaf it covers. A signature
/// verifies by itself or not at all, so the set needs no protection of its own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LeafSignatures(BTreeMap<Hash32, HybridSignature>);

/// One [`LeafSignatures`] entry on the wire.
#[derive(Serialize, Deserialize)]
struct LeafSignatureRow {
    leaf: Hash32,
    sig: HybridSignature,
}

impl<const N: usize> From<[(Hash32, HybridSignature); N]> for LeafSignatures {
    fn from(entries: [(Hash32, HybridSignature); N]) -> Self {
        Self(entries.into())
    }
}

impl Extend<(Hash32, HybridSignature)> for LeafSignatures {
    fn extend<T: IntoIterator<Item = (Hash32, HybridSignature)>>(&mut self, entries: T) {
        self.0.extend(entries);
    }
}

impl LeafSignatures {
    /// The signature over the leaf with this hash.
    pub(super) fn get(&self, leaf: &Hash32) -> Option<&HybridSignature> {
        self.0.get(leaf)
    }

    /// The entries of `leaves` alone.
    pub(super) fn of(&self, leaves: &BTreeSet<Hash32>) -> Self {
        Self(
            self.0
                .iter()
                .filter(|(leaf, _)| leaves.contains(leaf))
                .map(|(leaf, sig)| (*leaf, sig.clone()))
                .collect(),
        )
    }

    /// Every entry, by leaf hash.
    pub(super) fn into_entries(self) -> impl Iterator<Item = (Hash32, HybridSignature)> {
        self.0.into_iter()
    }
}

impl Serialize for LeafSignatures {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|(leaf, sig)| LeafSignatureRow {
            leaf: *leaf,
            sig: sig.clone(),
        }))
    }
}

impl<'de> Deserialize<'de> for LeafSignatures {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let rows = Vec::<LeafSignatureRow>::deserialize(deserializer)?;
        Ok(Self(rows.into_iter().map(|r| (r.leaf, r.sig)).collect()))
    }
}

/// A KeyPackage as a device publishes it: its TLS encoding, the device's hybrid signature over
/// every byte of it, and the one over its leaf, which outlives the package. The leaf signature
/// goes on to the other members, who never see the package itself signed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedKeyPackage {
    #[serde(with = "serde_bytes")]
    pub(super) key_package: Vec<u8>,
    pub(super) leaf_sig: HybridSignature,
    pub(super) package_sig: HybridSignature,
}

/// An MLS commit or Welcome with the hybrid signature of every leaf it brings to its reader: the
/// leaves a commit adds or replaces, and for a Welcome every leaf of the group. This is what the
/// delivery service carries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedHandshake {
    #[serde(with = "serde_bytes")]
    pub(super) mls: Vec<u8>,
    pub(super) leaves: LeafSignatures,
}

impl SignedHandshake {
    pub(super) fn new(
        message: &MlsMessageOut,
        leaves: LeafSignatures,
    ) -> Result<Self, super::OpenMlsAuthorityError> {
        let mls = message
            .to_bytes()
            .map_err(|e| super::OpenMlsAuthorityError::Message(format!("encode: {e:?}")))?;
        Ok(Self { mls, leaves })
    }

    /// The MLS message inside.
    pub(super) fn message(&self) -> Result<MlsMessageIn, super::OpenMlsAuthorityError> {
        MlsMessageIn::tls_deserialize_exact(self.mls.as_slice())
            .map_err(|e| super::OpenMlsAuthorityError::Message(format!("decode: {e:?}")))
    }
}

/// Implements the canonical CBOR wire form of a message another device reads.
macro_rules! wire_form {
    ($($message:ty),+) => {$(
        impl $message {
            /// The canonical CBOR bytes to deliver.
            pub fn to_bytes(&self) -> Result<Vec<u8>, super::OpenMlsAuthorityError> {
                crate::cbor::to_canonical_vec(self)
                    .map_err(|e| super::OpenMlsAuthorityError::Message(format!("encode: {e}")))
            }

            /// Decode delivered bytes. Nothing is verified here.
            pub fn from_bytes(bytes: &[u8]) -> Result<Self, super::OpenMlsAuthorityError> {
                crate::cbor::from_slice(bytes)
                    .map_err(|e| super::OpenMlsAuthorityError::Message(format!("decode: {e}")))
            }
        }
    )+};
}

wire_form!(SignedKeyPackage, SignedHandshake);

/// The self-describing wrapper for every Capsule application message on the group channel, so a
/// deprotected message names which key-delivery kind it carries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum MlsAppPayload {
    /// A single-epoch steady-state AMK broadcast (read capability, all members).
    KeyDistribution(AlbumKeyDistribution),
    /// A single-epoch write-tier private-key delivery (write capability, writers).
    WriteTier(WriteTierDistribution),
    /// A join-time history batch (read-only prior epochs).
    History(AlbumHistoryBundle),
    /// A hybrid-signed album [upgrade](super::upgrade) intent. Processed via
    /// [`receive_upgrade_intent`](super::OpenMlsAuthority::receive_upgrade_intent), **not** the
    /// key-delivery path — [`process_key_delivery`](super::OpenMlsAuthority::process_key_delivery)
    /// rejects it.
    Upgrade(Box<SignedUpgradeIntent>),
}

impl MlsAppPayload {
    /// Encode to canonical CBOR — the plaintext of an MLS application message.
    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>, super::OpenMlsAuthorityError> {
        crate::cbor::to_canonical_vec(self)
            .map_err(|e| super::OpenMlsAuthorityError::Message(format!("encode: {e}")))
    }

    /// Decode from an MLS application message plaintext.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, super::OpenMlsAuthorityError> {
        crate::cbor::from_slice(bytes)
            .map_err(|e| super::OpenMlsAuthorityError::Message(format!("decode: {e}")))
    }
}

#[cfg(test)]
mod tests;
