//! What each epoch of an album admitted (SSoT: [Closing an Epoch]).
//!
//! Whoever held an old epoch's write key can still sign under it: a new create, or a later record on
//! a chain's current head. So closing an epoch fixes the set of records it admitted: the commit that
//! opens the next one, or the ledger's attestation of it, carries an [`EpochClosing`]. A record that
//! comes later waits for a [`SignedAdmission`] by somebody who may write now.
//!
//! [Closing an Epoch]: https://docs/design/cryptography/write-authorization/#closing-an-epoch

use std::collections::{BTreeMap, BTreeSet};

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

/// The bytes one record takes in an encoded set: its asset id, then its hash.
const PAIR_LEN: usize = 16 + 32;

/// The records one epoch admitted, of every action: each an asset id and the hash of a manifest of
/// that asset
/// ([`AssetManifest::statement_hash`](crate::crypto::provenance::AssetManifest::statement_hash)).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ByteBuf", into = "ByteBuf")]
pub struct AdmittedRecords(BTreeSet<(Uuid, Hash32)>);

impl AdmittedRecords {
    /// Add one record.
    pub fn insert(&mut self, asset_id: Uuid, statement_hash: Hash32) {
        self.0.insert((asset_id, statement_hash));
    }

    /// Whether the set holds this record.
    #[must_use]
    pub fn contains(&self, asset_id: &Uuid, statement_hash: &Hash32) -> bool {
        self.0.contains(&(*asset_id, *statement_hash))
    }

    /// The records of the set, by asset id and then by hash.
    pub fn iter(&self) -> impl Iterator<Item = (Uuid, Hash32)> + '_ {
        self.0.iter().copied()
    }

    /// How many records the set holds.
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
        for (asset_id, statement_hash) in &self.0 {
            hasher.update(asset_id.as_bytes());
            hasher.update(statement_hash.as_bytes());
        }
        EpochClosing {
            digest: hasher.finalize(),
            count: self.0.len() as u64,
        }
    }
}

impl FromIterator<(Uuid, Hash32)> for AdmittedRecords {
    fn from_iter<I: IntoIterator<Item = (Uuid, Hash32)>>(records: I) -> Self {
        Self(records.into_iter().collect())
    }
}

impl From<AdmittedRecords> for ByteBuf {
    fn from(set: AdmittedRecords) -> Self {
        let mut bytes = Vec::with_capacity(set.encoded_len());
        for (asset_id, statement_hash) in &set.0 {
            bytes.extend_from_slice(asset_id.as_bytes());
            bytes.extend_from_slice(statement_hash.as_bytes());
        }
        Self::from(bytes)
    }
}

impl TryFrom<ByteBuf> for AdmittedRecords {
    type Error = &'static str;

    fn try_from(bytes: ByteBuf) -> Result<Self, Self::Error> {
        let (pairs, rest) = bytes.as_chunks::<PAIR_LEN>();
        if !rest.is_empty() {
            return Err("a set of admitted records ends inside an entry");
        }
        let mut set = BTreeSet::new();
        for pair in pairs {
            let (id, hash) = pair.split_at(16);
            let (Ok(id), Ok(hash)) = (Uuid::from_slice(id), <[u8; 32]>::try_from(hash)) else {
                return Err("a malformed entry in a set of admitted records");
            };
            let entry = (id, Hash32::from_bytes(hash));
            if set.last().is_some_and(|last| *last >= entry) {
                return Err("a set of admitted records is not in order");
            }
            set.insert(entry);
        }
        Ok(Self(set))
    }
}

/// What closing an epoch fixes: a digest over the sorted records it admitted, and their number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EpochClosing {
    /// `SHA-256(label || asset_id || statement_hash || …)`, in the order of the set.
    pub digest: Hash32,
    /// How many records that is.
    pub count: u64,
}

/// How an album stands to one record of one epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// The epoch is the current one. Its write key decides alone.
    Open,
    /// The epoch admitted the record, or a later admission names it.
    Admitted,
    /// The epoch is closed and nothing admits the record. It is held.
    Late,
    /// The epoch is closed, and this device does not hold everything that was admitted since. It
    /// cannot tell an admitted record from a late one.
    Unknown,
}

/// One closed epoch.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Closed {
    closing: EpochClosing,
    /// The set itself, when this device holds it. It always matches `closing`.
    #[serde(rename = "creates")]
    records: Option<AdmittedRecords>,
}

/// What an album admitted, epoch by epoch, as one device knows it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Admissions {
    /// The records admitted while the current epoch is open: those written under it, and the late
    /// ones an admission of this epoch names.
    open: AdmittedRecords,
    closed: BTreeMap<u32, Closed>,
}

impl Admissions {
    /// The parts a store kept. `None` when a set is not the one its epoch was closed with.
    pub(super) fn from_parts(
        open: AdmittedRecords,
        closings: impl IntoIterator<Item = (u32, EpochClosing)>,
        mut sets: BTreeMap<u32, AdmittedRecords>,
    ) -> Option<Self> {
        let mut closed = BTreeMap::new();
        for (epoch, closing) in closings {
            let records = sets.remove(&epoch);
            if records.as_ref().is_some_and(|set| set.closing() != closing) {
                return None;
            }
            closed.insert(epoch, Closed { closing, records });
        }
        sets.is_empty().then_some(Self { open, closed })
    }

    /// The records the open epoch admitted so far.
    pub(super) fn open(&self) -> &AdmittedRecords {
        &self.open
    }

    /// Take records as admitted under the open epoch, less those an earlier epoch did.
    pub(super) fn record(&mut self, records: impl IntoIterator<Item = (Uuid, Hash32)>) {
        for (asset_id, statement_hash) in records {
            if !self.is_admitted(&asset_id, &statement_hash) {
                self.open.insert(asset_id, statement_hash);
            }
        }
    }

    /// Take a record back out of the open epoch: its author made it again and nobody else has it.
    pub(super) fn withdraw(&mut self, asset_id: Uuid, statement_hash: Hash32) {
        self.open.0.remove(&(asset_id, statement_hash));
    }

    /// Close `epoch` with `closing`. `records` is what this device saw admitted. It is kept when it
    /// is the set that was closed, and otherwise the epoch's records are unknown until
    /// [`learn`](Self::learn).
    pub(super) fn close(&mut self, epoch: u32, closing: EpochClosing, records: AdmittedRecords) {
        let agrees = records.closing() == closing;
        if agrees {
            tracing::debug!(epoch, count = closing.count, "epoch closed");
        } else {
            tracing::warn!(
                epoch,
                admitted = closing.count,
                seen = records.len(),
                "the epoch was closed over other records than this device saw"
            );
        }
        let records = agrees.then_some(records);
        self.closed.insert(epoch, Closed { closing, records });
        self.open = AdmittedRecords::default();
    }

    /// Note an epoch that closed before this device came.
    #[cfg_attr(not(feature = "mls"), expect(dead_code))]
    pub(super) fn note_closed(&mut self, epoch: u32, closing: EpochClosing) {
        let records = None;
        self.closed
            .entry(epoch)
            .or_insert(Closed { closing, records });
    }

    /// Take the records of a closed epoch from anyone. Only the set it was closed with is taken.
    pub(super) fn learn(&mut self, epoch: u32, records: AdmittedRecords) -> bool {
        match self.closed.get_mut(&epoch) {
            Some(closed) if records.closing() == closed.closing => {
                closed.records = Some(records);
                true
            }
            _ => false,
        }
    }

    /// The records of closed `epoch`, when this device holds them.
    pub(super) fn records_of(&self, epoch: u32) -> Option<&AdmittedRecords> {
        self.closed.get(&epoch)?.records.as_ref()
    }

    /// What `epoch` was closed with.
    pub(super) fn closing_of(&self, epoch: u32) -> Option<EpochClosing> {
        self.closed.get(&epoch).map(|closed| closed.closing)
    }

    fn is_admitted(&self, asset_id: &Uuid, statement_hash: &Hash32) -> bool {
        let mut held = self.closed.values().filter_map(|c| c.records.as_ref());
        self.open.contains(asset_id, statement_hash)
            || held.any(|set| set.contains(asset_id, statement_hash))
    }

    /// How the album stands to a record of `epoch`, when `ceiling` is the current one.
    pub(super) fn judge(
        &self,
        ceiling: u32,
        epoch: u32,
        asset_id: &Uuid,
        statement_hash: &Hash32,
    ) -> Admission {
        if epoch >= ceiling {
            return Admission::Open;
        }
        if self.is_admitted(asset_id, statement_hash) {
            return Admission::Admitted;
        }
        // It may have been admitted by its own epoch, or late by any that closed after it.
        if (epoch..ceiling).all(|epoch| self.records_of(epoch).is_some()) {
            Admission::Late
        } else {
            Admission::Unknown
        }
    }
}

/// The statement that admits one late record, by a device whose account may write now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionCore {
    /// The album.
    pub album_id: Uuid,
    /// The asset whose record came late.
    pub asset_id: Uuid,
    /// The hash of that record's manifest.
    pub statement_hash: Hash32,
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
