//! A deterministic, admin-signature-backed [`AlbumAuthority`] used in place of a live
//! OpenMLS group (deferred). It is an **admin-signed epoch ledger**: each epoch entry
//! binds `(album_id, epoch, write_tier_pubkey)` under the album's admin-tier signing key,
//! plus a local-only flag for whether that epoch's AMK content key has arrived.
//!
//! Guardrails that keep the deferral honest:
//! - The admin signature on every entry is **mandatory** and verified by
//!   [`admin_chain_verifies`](AlbumAuthority::admin_chain_verifies); a forged or unsigned
//!   entry makes the whole authority untrusted.
//! - The epoch ceiling is **data, not honor system**: it is the max attested epoch and
//!   never regresses across `attest_epoch` calls.
//! - Minting an epoch sets the write-tier key and (optionally) the AMK presence **together**
//!   — the design's "AMK epoch bump + write-tier rotation are one commit" atomicity.

use std::collections::{BTreeMap, BTreeSet};

use ciborium::Value;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::AlbumAuthority;
use super::admission::{Admission, Admissions, AdmittedRecords, EpochClosing};
use crate::cbor;
use crate::cbor::OpenMap;
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{AmkVersion, HybridSignature, HybridSigningKey, HybridVerifyingKey};
use crate::crypto::signed_kind::SignedKind;

/// The canonical bytes an admin signs to attest one epoch.
#[derive(Serialize)]
struct EpochAttestation<'a> {
    album_id: Uuid,
    epoch: u32,
    #[serde(with = "serde_bytes")]
    write_tier_pub: Vec<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    closes: Option<EpochClosing>,
    #[serde(flatten)]
    unknown: &'a BTreeMap<String, Value>,
}

#[derive(Clone)]
struct Entry {
    write_tier_pub: HybridVerifyingKey,
    closes: Option<EpochClosing>,
    admin_sig: HybridSignature,
    amk_present: bool,
    unknown: BTreeMap<String, Value>,
}

/// The portable, admin-signed epoch ledger: every attested `(epoch, write_tier_pub)` with its
/// admin signature. `amk_present` is **local-only** state and deliberately is *not* part of this
/// signed artifact — on reload it is restored from the epochs a device actually holds AMKs for.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignedEpochLedger {
    /// Album this ledger speaks for.
    pub album_id: Uuid,
    /// The admin-tier public key every entry is signed under.
    pub admin_pub: HybridVerifyingKey,
    /// The attested epoch ceiling (must equal the max attested epoch).
    pub ceiling: u32,
    /// One entry per attested epoch.
    pub entries: Vec<LedgerEntry>,
    /// The records each closed epoch admitted, for the epochs whose set this device holds. No
    /// signature covers a set: the closing its successor attests is over it.
    #[serde(
        rename = "creates",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub records: BTreeMap<u32, AdmittedRecords>,
    /// The late records admitted under the current epoch, each by an admission this device
    /// verified. The next closing covers them.
    #[serde(default, skip_serializing_if = "AdmittedRecords::is_empty")]
    pub open: AdmittedRecords,
}

impl SignedEpochLedger {
    /// Leave out the records of the oldest closed epochs, until what is left takes no more than
    /// `budget` bytes. Whoever restores the ledger cannot tell a late record of those epochs from
    /// an admitted one, until it holds the set again. The late records admitted under the open
    /// epoch count first, and stay out when they alone take more: they wait to be admitted again.
    pub fn trim_records(&mut self, budget: usize) {
        if self.open.encoded_len() > budget {
            tracing::warn!(album_id = %self.album_id, records = self.open.len(), "ledger: the late records admitted since are left out");
            self.open = AdmittedRecords::default();
        }
        let mut left = budget - self.open.encoded_len();
        let mut full = false;
        let before = self.records.len();
        for epoch in self.records.keys().rev().copied().collect::<Vec<_>>() {
            let taken = self.records[&epoch].encoded_len();
            full |= taken > left;
            if full {
                self.records.remove(&epoch);
            } else {
                left -= taken;
            }
        }
        if full {
            tracing::warn!(album_id = %self.album_id, epochs = before - self.records.len(), "ledger: the records of the oldest epochs are left out");
        }
    }
}

/// One epoch's signed attestation within a [`SignedEpochLedger`].
#[derive(Clone, Debug, Serialize)]
pub struct LedgerEntry {
    /// Epoch number (`amk_version`).
    pub epoch: u32,
    /// The write-tier public key attested for this epoch.
    pub write_tier_pub: HybridVerifyingKey,
    /// What the epoch before this one admitted. `None` on the first epoch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closes: Option<EpochClosing>,
    /// The admin signature over `(album_id, epoch, write_tier_pub, closes)`.
    pub admin_sig: HybridSignature,
    /// Keys a newer writer added to the attestation that this build does not know, preserved
    /// verbatim and covered by `admin_sig`. Empty (and so wire-absent) on everything this build writes.
    #[serde(flatten)]
    pub unknown: BTreeMap<String, Value>,
}

impl<'de> Deserialize<'de> for LedgerEntry {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let mut m = OpenMap::deserialize("epoch ledger entry", d)?;
        if m.contains("album_id") {
            // The attestation takes it from the ledger; here it would be a second value for it.
            return Err(serde::de::Error::custom(
                "an epoch ledger entry names no album of its own",
            ));
        }
        Ok(Self {
            epoch: m.take("epoch")?,
            write_tier_pub: m.take("write_tier_pub")?,
            closes: m.take_opt("closes")?,
            admin_sig: m.take("admin_sig")?,
            unknown: m.into_unknown(),
        })
    }
}

/// A reference album authority backed by an admin-signed epoch ledger.
#[derive(Clone)]
pub struct ReferenceAuthority {
    album_id: Uuid,
    admin_pub: HybridVerifyingKey,
    ceiling: AmkVersion,
    entries: BTreeMap<u32, Entry>,
    pub(super) admissions: Admissions,
}

fn attestation_bytes(
    album_id: Uuid,
    epoch: AmkVersion,
    write_tier_pub: &HybridVerifyingKey,
    closes: Option<EpochClosing>,
    unknown: &BTreeMap<String, Value>,
) -> Vec<u8> {
    cbor::to_canonical_vec(&EpochAttestation {
        album_id,
        epoch: epoch.0,
        write_tier_pub: write_tier_pub.to_bytes(),
        closes,
        unknown,
    })
    .expect("attestation serializes")
}

impl ReferenceAuthority {
    /// An empty authority for `album_id` whose attestations are signed by `admin`.
    pub fn new(album_id: Uuid, admin_pub: HybridVerifyingKey) -> Self {
        Self {
            album_id,
            admin_pub,
            ceiling: AmkVersion(0),
            entries: BTreeMap::new(),
            admissions: Admissions::default(),
        }
    }

    /// Attest an epoch: bind `(album_id, epoch, write_tier_pub)` with an admin signature and
    /// record whether this epoch's AMK is locally held. Advances the ceiling monotonically. An
    /// epoch past the ceiling closes the one at it, over the records taken so far.
    /// The `admin` key's public half must match this authority's `admin_pub`.
    pub fn attest_epoch(
        &mut self,
        admin: &HybridSigningKey,
        epoch: AmkVersion,
        write_tier_pub: &HybridVerifyingKey,
        amk_present: bool,
    ) {
        debug_assert_eq!(
            admin.verifying_key(),
            self.admin_pub,
            "attesting admin key must match the authority's admin public key"
        );
        let unknown = BTreeMap::new();
        let closes = if epoch > self.ceiling && self.ceiling.0 > 0 {
            let admitted = self.admissions.open().clone();
            let closing = admitted.closing();
            self.admissions.close(self.ceiling.0, closing, admitted);
            Some(closing)
        } else {
            self.entries.get(&epoch.0).and_then(|entry| entry.closes)
        };
        let admin_sig = admin.sign(
            SignedKind::EpochAttestation,
            &attestation_bytes(self.album_id, epoch, write_tier_pub, closes, &unknown),
        );
        self.entries.insert(
            epoch.0,
            Entry {
                write_tier_pub: write_tier_pub.clone(),
                closes,
                admin_sig,
                amk_present,
                unknown,
            },
        );
        if epoch > self.ceiling {
            self.ceiling = epoch;
        }
    }

    /// Builder-style variant of [`attest_epoch`](Self::attest_epoch).
    pub fn with_epoch(
        mut self,
        admin: &HybridSigningKey,
        epoch: AmkVersion,
        write_tier_pub: &HybridVerifyingKey,
        amk_present: bool,
    ) -> Self {
        self.attest_epoch(admin, epoch, write_tier_pub, amk_present);
        self
    }

    /// Take records as admitted under the current epoch, ahead of
    /// [`attest_epoch`](Self::attest_epoch) closing it.
    pub fn record_admitted(&mut self, records: impl IntoIterator<Item = (Uuid, Hash32)>) {
        self.admissions.record(records);
    }

    /// The records admitted under the current epoch so far.
    #[must_use]
    pub fn open_records(&self) -> &AdmittedRecords {
        self.admissions.open()
    }

    /// Mark an epoch's AMK content key as now locally held (e.g. an in-flight
    /// `AlbumKeyDistribution` arrived), flipping a *pending* asset to verifiable.
    pub fn mark_amk_present(&mut self, epoch: AmkVersion) {
        if let Some(e) = self.entries.get_mut(&epoch.0) {
            e.amk_present = true;
        }
    }

    /// Export the admin-signed epoch ledger for persistence or transport. The local-only
    /// AMK-presence flags are excluded — they are not part of the signed history.
    pub fn to_ledger(&self) -> SignedEpochLedger {
        SignedEpochLedger {
            album_id: self.album_id,
            admin_pub: self.admin_pub.clone(),
            ceiling: self.ceiling.0,
            entries: self
                .entries
                .iter()
                .map(|(epoch, e)| LedgerEntry {
                    epoch: *epoch,
                    write_tier_pub: e.write_tier_pub.clone(),
                    closes: e.closes,
                    admin_sig: e.admin_sig.clone(),
                    unknown: e.unknown.clone(),
                })
                .collect(),
            records: self
                .entries
                .keys()
                .filter_map(|epoch| Some((*epoch, self.admissions.records_of(*epoch)?.clone())))
                .collect(),
            open: self.admissions.open().clone(),
        }
    }

    /// Rebuild an authority from a serialized ledger, **re-verifying the entire admin chain**.
    /// `held_epochs` are the epochs whose AMK content key this device actually holds, restoring
    /// the local-only `amk_present` state. Returns `None` if the admin chain does not verify (a
    /// tampered, forged, or rewound ledger), or a set of records is not the one its epoch closed with.
    pub fn from_ledger(ledger: &SignedEpochLedger, held_epochs: &BTreeSet<u32>) -> Option<Self> {
        let mut epochs: Vec<_> = ledger
            .entries
            .iter()
            .map(|le| (le.epoch, le.closes))
            .collect();
        epochs.sort_unstable_by_key(|(epoch, _)| *epoch);
        let closings = epochs
            .windows(2)
            .filter_map(|pair| Some((pair[0].0, pair[1].1?)));
        let admissions =
            Admissions::from_parts(ledger.open.clone(), closings, ledger.records.clone())?;
        let entries = ledger
            .entries
            .iter()
            .map(|le| {
                (
                    le.epoch,
                    Entry {
                        write_tier_pub: le.write_tier_pub.clone(),
                        closes: le.closes,
                        admin_sig: le.admin_sig.clone(),
                        amk_present: held_epochs.contains(&le.epoch),
                        unknown: le.unknown.clone(),
                    },
                )
            })
            .collect();
        let authority = Self {
            album_id: ledger.album_id,
            admin_pub: ledger.admin_pub.clone(),
            ceiling: AmkVersion(ledger.ceiling),
            entries,
            admissions,
        };
        authority.admin_chain_verifies().then_some(authority)
    }
}

impl AlbumAuthority for ReferenceAuthority {
    fn album_id(&self) -> Uuid {
        self.album_id
    }

    fn epoch_ceiling(&self) -> AmkVersion {
        self.ceiling
    }

    fn write_tier_pubkey(&self, epoch: AmkVersion) -> Option<HybridVerifyingKey> {
        self.entries.get(&epoch.0).map(|e| e.write_tier_pub.clone())
    }

    fn has_amk(&self, epoch: AmkVersion) -> bool {
        self.entries.get(&epoch.0).is_some_and(|e| e.amk_present)
    }

    fn admission(&self, epoch: AmkVersion, asset_id: &Uuid, statement_hash: &Hash32) -> Admission {
        self.admissions
            .judge(self.ceiling.0, epoch.0, asset_id, statement_hash)
    }

    fn admin_chain_verifies(&self) -> bool {
        // Ceiling must equal the highest attested epoch (no fabricated/rewound ceiling)...
        let max = self.entries.keys().copied().max().unwrap_or(0);
        if self.ceiling.0 != max {
            return false;
        }
        // ...and every entry's admin signature must verify against admin_pub.
        self.entries.iter().all(|(epoch, e)| {
            let bytes = attestation_bytes(
                self.album_id,
                AmkVersion(*epoch),
                &e.write_tier_pub,
                e.closes,
                &e.unknown,
            );
            self.admin_pub
                .verify(SignedKind::EpochAttestation, &bytes, &e.admin_sig)
        })
    }
}

#[cfg(test)]
mod tests;
