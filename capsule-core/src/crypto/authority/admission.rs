//! What each epoch of an album admitted (SSoT: [Closing an Epoch]).
//!
//! A create has no chain head to be judged by, and whoever held an old epoch's write key can still
//! sign a new create under it. So closing an epoch fixes the set of creates it admitted: the
//! commit that opens the next one, or the ledger's attestation of it, carries an [`EpochClosing`].
//! A create that comes later waits for a [`SignedAdmission`] by somebody who may write now.
//!
//! [Closing an Epoch]: https://docs/design/cryptography/write-authorization/#closing-an-epoch

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use thiserror::Error;
use uuid::Uuid;

use super::AlbumAuthority;
use crate::cbor;
use crate::crypto::CryptoError;
use crate::crypto::hash::{Hash32, Sha256Hasher};
use crate::crypto::keys::{AmkVersion, DeviceDirectory, HybridSignature, HybridSigningKey, Signer};
use crate::crypto::label::Label;
use crate::crypto::signed_kind::SignedKind;

/// The bytes one create takes in an encoded set: its asset id, then its hash.
const PAIR_LEN: usize = 16 + 32;

/// The creates one epoch admitted: for each asset id the hash of its create manifest
/// ([`AssetManifest::statement_hash`](crate::crypto::provenance::AssetManifest::statement_hash)).
/// An asset has one create, so the first hash recorded for an id stays.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ByteBuf", into = "ByteBuf")]
pub struct AdmittedCreates(BTreeMap<Uuid, Hash32>);

impl AdmittedCreates {
    /// Add one create.
    pub fn insert(&mut self, asset_id: Uuid, create_hash: Hash32) {
        self.0.entry(asset_id).or_insert(create_hash);
    }

    /// Whether the set holds this create.
    #[must_use]
    pub fn contains(&self, asset_id: &Uuid, create_hash: &Hash32) -> bool {
        self.0.get(asset_id) == Some(create_hash)
    }

    /// The creates of the set, by asset id.
    pub fn iter(&self) -> impl Iterator<Item = (Uuid, Hash32)> + '_ {
        self.0.iter().map(|(asset_id, hash)| (*asset_id, *hash))
    }

    /// How many creates the set holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the set holds none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The bytes the set takes when it is stored.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        self.0.len() * PAIR_LEN
    }

    /// What closing an epoch that admitted this set says of it.
    #[must_use]
    pub fn closing(&self) -> EpochClosing {
        let mut hasher = Sha256Hasher::new();
        hasher.update(Label::EpochCreates.as_bytes());
        for (asset_id, create_hash) in &self.0 {
            hasher.update(asset_id.as_bytes());
            hasher.update(create_hash.as_bytes());
        }
        EpochClosing {
            digest: hasher.finalize(),
            count: self.0.len() as u64,
        }
    }
}

impl FromIterator<(Uuid, Hash32)> for AdmittedCreates {
    fn from_iter<I: IntoIterator<Item = (Uuid, Hash32)>>(creates: I) -> Self {
        let mut set = Self::default();
        for (asset_id, create_hash) in creates {
            set.insert(asset_id, create_hash);
        }
        set
    }
}

impl From<AdmittedCreates> for ByteBuf {
    fn from(set: AdmittedCreates) -> Self {
        let mut bytes = Vec::with_capacity(set.encoded_len());
        for (asset_id, create_hash) in &set.0 {
            bytes.extend_from_slice(asset_id.as_bytes());
            bytes.extend_from_slice(create_hash.as_bytes());
        }
        Self::from(bytes)
    }
}

impl TryFrom<ByteBuf> for AdmittedCreates {
    type Error = &'static str;

    fn try_from(bytes: ByteBuf) -> Result<Self, Self::Error> {
        let (pairs, rest) = bytes.as_chunks::<PAIR_LEN>();
        if !rest.is_empty() {
            return Err("a set of admitted creates ends inside an entry");
        }
        let mut set = BTreeMap::new();
        for pair in pairs {
            let (id, hash) = pair.split_at(16);
            let (Ok(id), Ok(hash)) = (Uuid::from_slice(id), <[u8; 32]>::try_from(hash)) else {
                return Err("a malformed entry in a set of admitted creates");
            };
            if set.last_key_value().is_some_and(|(last, _)| *last >= id) {
                return Err("a set of admitted creates is not in order");
            }
            set.insert(id, Hash32::from_bytes(hash));
        }
        Ok(Self(set))
    }
}

/// What closing an epoch fixes: a digest over the sorted creates it admitted, and their number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EpochClosing {
    /// `SHA-256(label || asset_id || create_hash || …)`, in the order of the asset ids.
    pub digest: Hash32,
    /// How many creates that is.
    pub count: u64,
}

/// How an album stands to one create of one epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// The epoch is the current one. Its write key decides alone.
    Open,
    /// The epoch admitted the create, or a later admission names it.
    Admitted,
    /// The epoch is closed and nothing admits the create. It is held.
    Late,
    /// The epoch is closed, and this device does not hold everything that was admitted since. It
    /// cannot tell an admitted create from a late one.
    Unknown,
}

/// One closed epoch.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Closed {
    closing: EpochClosing,
    /// The set itself, when this device holds it. It always matches `closing`.
    creates: Option<AdmittedCreates>,
}

/// What an album admitted, epoch by epoch, as one device knows it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Admissions {
    /// The creates admitted while the current epoch is open: those written under it, and the late
    /// ones an admission of this epoch names.
    open: AdmittedCreates,
    closed: BTreeMap<u32, Closed>,
}

impl Admissions {
    /// The parts a store kept. `None` when a set is not the one its epoch was closed with.
    pub(super) fn from_parts(
        open: AdmittedCreates,
        closings: impl IntoIterator<Item = (u32, EpochClosing)>,
        mut sets: BTreeMap<u32, AdmittedCreates>,
    ) -> Option<Self> {
        let mut closed = BTreeMap::new();
        for (epoch, closing) in closings {
            let creates = sets.remove(&epoch);
            if creates.as_ref().is_some_and(|set| set.closing() != closing) {
                return None;
            }
            closed.insert(epoch, Closed { closing, creates });
        }
        sets.is_empty().then_some(Self { open, closed })
    }

    /// The creates the open epoch admitted so far.
    pub(super) fn open(&self) -> &AdmittedCreates {
        &self.open
    }

    /// Take creates as admitted under the open epoch. One takes the place of a late create of the
    /// same asset, which was sealed again since.
    pub(super) fn record(&mut self, creates: impl IntoIterator<Item = (Uuid, Hash32)>) {
        for (asset_id, create_hash) in creates {
            if !self.is_admitted(&asset_id, &create_hash) {
                self.open.0.insert(asset_id, create_hash);
            }
        }
    }

    /// Close `epoch` with `closing`. `creates` is what this device saw admitted. It is kept when it
    /// is the set that was closed, and otherwise the epoch's creates are unknown until
    /// [`learn`](Self::learn).
    pub(super) fn close(&mut self, epoch: u32, closing: EpochClosing, creates: AdmittedCreates) {
        let agrees = creates.closing() == closing;
        if agrees {
            tracing::debug!(epoch, count = closing.count, "epoch closed");
        } else {
            tracing::warn!(
                epoch,
                admitted = closing.count,
                seen = creates.len(),
                "the epoch was closed over other creates than this device saw"
            );
        }
        let creates = agrees.then_some(creates);
        self.closed.insert(epoch, Closed { closing, creates });
        self.open = AdmittedCreates::default();
    }

    /// Note an epoch that closed before this device came.
    #[cfg_attr(not(feature = "mls"), expect(dead_code))]
    pub(super) fn note_closed(&mut self, epoch: u32, closing: EpochClosing) {
        let creates = None;
        self.closed
            .entry(epoch)
            .or_insert(Closed { closing, creates });
    }

    /// Take the creates of a closed epoch from anyone. Only the set it was closed with is taken.
    pub(super) fn learn(&mut self, epoch: u32, creates: AdmittedCreates) -> bool {
        match self.closed.get_mut(&epoch) {
            Some(closed) if creates.closing() == closed.closing => {
                closed.creates = Some(creates);
                true
            }
            _ => false,
        }
    }

    /// The creates of closed `epoch`, when this device holds them.
    pub(super) fn creates_of(&self, epoch: u32) -> Option<&AdmittedCreates> {
        self.closed.get(&epoch)?.creates.as_ref()
    }

    /// What `epoch` was closed with.
    pub(super) fn closing_of(&self, epoch: u32) -> Option<EpochClosing> {
        self.closed.get(&epoch).map(|closed| closed.closing)
    }

    fn is_admitted(&self, asset_id: &Uuid, create_hash: &Hash32) -> bool {
        let mut held = self.closed.values().filter_map(|c| c.creates.as_ref());
        self.open.contains(asset_id, create_hash)
            || held.any(|set| set.contains(asset_id, create_hash))
    }

    /// How the album stands to a create of `epoch`, when `ceiling` is the current one.
    pub(super) fn judge(
        &self,
        ceiling: u32,
        epoch: u32,
        asset_id: &Uuid,
        create_hash: &Hash32,
    ) -> Admission {
        if epoch >= ceiling {
            return Admission::Open;
        }
        if self.is_admitted(asset_id, create_hash) {
            return Admission::Admitted;
        }
        // It may have been admitted by its own epoch, or late by any that closed after it.
        if (epoch..ceiling).all(|epoch| self.creates_of(epoch).is_some()) {
            Admission::Late
        } else {
            Admission::Unknown
        }
    }
}

/// The statement that admits one late create, by a device whose account may write now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionCore {
    /// The album.
    pub album_id: Uuid,
    /// The asset whose create came late.
    pub asset_id: Uuid,
    /// The hash of that create manifest.
    pub create_hash: Hash32,
    /// The current epoch, under whose write key the admission is signed.
    pub amk_version: u32,
    /// The admitting account.
    pub user_id: Uuid,
    /// The admitting device.
    pub device_id: Uuid,
}

impl AdmissionCore {
    fn signing_bytes(&self) -> Vec<u8> {
        cbor::to_canonical_vec(self).expect("an admission encodes")
    }

    /// Sign the admission with the epoch's write key and the device's own.
    ///
    /// # Errors
    ///
    /// Whatever a hardware-backed device key fails with.
    pub fn sign(
        self,
        write_key: &HybridSigningKey,
        dsk: &dyn Signer,
    ) -> Result<SignedAdmission, CryptoError> {
        let bytes = self.signing_bytes();
        Ok(SignedAdmission {
            write_sig: write_key.sign(SignedKind::LateCreateAdmission, &bytes),
            device_sig: dsk.sign(SignedKind::LateCreateAdmission, &bytes)?,
            core: self,
        })
    }
}

/// An [`AdmissionCore`] with both of its signatures.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedAdmission {
    /// What is said.
    pub core: AdmissionCore,
    /// By the current epoch's write key.
    pub write_sig: HybridSignature,
    /// By the admitting device.
    pub device_sig: HybridSignature,
}

/// Why an admission was not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum AdmissionRefused {
    /// It is about another album.
    #[error("the admission is of another album")]
    WrongAlbum,
    /// It was signed under an epoch that is not the current one. The key of a closed epoch admits
    /// nothing, and what it admitted while it was open is in the closing.
    #[error("the admission is not of the current epoch")]
    NotCurrent,
    /// The admitting device is not listed, or is revoked.
    #[error("the admitting device is not one of the account's")]
    UnknownDevice,
    /// One of the two signatures does not verify.
    #[error("the admission's signature does not verify")]
    BadSignature,
}

impl SignedAdmission {
    /// Check the admission against the album's current epoch and the directory of the account it
    /// names.
    ///
    /// # Errors
    ///
    /// The first check that failed.
    pub fn verify(
        &self,
        authority: &dyn AlbumAuthority,
        directory: &DeviceDirectory,
    ) -> Result<(), AdmissionRefused> {
        let core = &self.core;
        if core.album_id != authority.album_id() {
            return Err(AdmissionRefused::WrongAlbum);
        }
        if AmkVersion(core.amk_version) != authority.epoch_ceiling() {
            return Err(AdmissionRefused::NotCurrent);
        }
        let device = directory
            .device(&core.device_id)
            .filter(|device| directory.core.user_id == core.user_id && device.revoked_at.is_none())
            .ok_or(AdmissionRefused::UnknownDevice)?;
        let bytes = core.signing_bytes();
        let kind = SignedKind::LateCreateAdmission;
        let written = authority
            .write_tier_pubkey(AmkVersion(core.amk_version))
            .is_some_and(|key| key.verify(kind, &bytes, &self.write_sig));
        if written && device.dsk_public.verify(kind, &bytes, &self.device_sig) {
            Ok(())
        } else {
            Err(AdmissionRefused::BadSignature)
        }
    }
}

#[cfg(test)]
mod tests;
