//! The album authorization seam — exactly what [`verify_asset`] needs to learn from MLS
//! about an album, behind a trait so the real OpenMLS group state can drop in later.
//!
//! [`verify_asset`] needs only four facts about an album, and the *authority* on all
//! of them is the album's admin-signed MLS commit chain — never the server:
//! 1. the monotonic **epoch ceiling** (the highest `amk_version` the chain attests),
//! 2. the **write-tier public key** for a given epoch (only writers at that epoch held the
//!    private half),
//! 3. whether the **AMK content key** for an epoch is *locally held* (to tell a key still
//!    in flight apart from a forged epoch), and
//! 4. whether a **record of a closed epoch** was [admitted](Admission).
//!
//! Two backends implement this seam:
//! - [`ReferenceAuthority`] — the album's admin-signed epoch ledger: what a client judges by, and what
//!   an escrow and a backup carry.
//!   It preserves every property `verify_asset` tests for with no MLS dependency, and remains
//!   available on every build (including the wasm sealing build).
//! - [`OpenMlsAuthority`] — the design-target backend over a live OpenMLS group pinned to the
//!   X-Wing ciphersuite `0x004D`. Host-only, behind the `mls` feature (implied by
//!   `native`, excluded from wasm since its libcrux provider does not target wasm32).
//!
//! Because `verify_asset` consumes only `&dyn AlbumAuthority`, the two are interchangeable; the
//! [`Authority`] enum lets a caller store either without naming a concrete backend.
//!
//! [`verify_asset`]: crate::crypto::verify_asset::verify_asset
//! SSoT for the rules this seam encodes: [Write Authorization].
//!
//! [Write Authorization]: https://docs/design/cryptography/write-authorization/

mod admission;
mod reference;

#[cfg(feature = "mls")]
mod openmls_authority;

use admission::Admissions;
pub use admission::{
    Admission, AdmissionCore, AdmissionRefused, AdmittedRecords, EpochClosing, SignedAdmission,
};
#[cfg(feature = "mls")]
pub use openmls_authority::{
    AddOutcome, AlbumHistoryBundle, AlbumKeyDistribution, AlbumStateSummary, AmkHistoryEntry,
    BlockOutcome, CommitHash, DEFAULT_UPGRADE_DEADLINE, HistoryPolicy, LostCommitTracker,
    MlsDeviceIdentity, OpenMlsAuthority, OpenMlsAuthorityError, OwnChange, PINNED_CIPHERSUITE_ID,
    ProposalsOutcome, ReconcileOutcome, RekeyOutcome, RekeyReason, RemoveOutcome, ServerChainView,
    SignedHandshake, SignedKeyPackage, SignedUpgradeIntent, TombstoneOutcome, UpgradeIntent,
    UpgradeLineage, UpgradeProposal, WriteTierDistribution,
};
pub use reference::{LedgerEntry, ReferenceAuthority, SignedEpochLedger};
use uuid::Uuid;

use crate::crypto::hash::Hash32;
use crate::crypto::keys::{AmkVersion, DeviceDirectory, HybridVerifyingKey};

/// One album's MLS-attested authorization state, as needed by `verify_asset`.
///
/// An instance represents a single album. All methods reflect the album's admin-signed
/// commit chain; an implementation must never let server-asserted state substitute for it.
pub trait AlbumAuthority {
    /// The album this authority speaks for.
    fn album_id(&self) -> Uuid;

    /// The monotonic epoch ceiling: the highest `amk_version` the admin chain attests. A
    /// manifest claiming a higher epoch is terminal-rejected (the server cannot fabricate
    /// a future epoch a client will honor).
    fn epoch_ceiling(&self) -> AmkVersion;

    /// The write-tier public key for `epoch`, or `None` if the chain attests no such epoch.
    /// `verify_asset` checks the manifest's `write_sig` against this key.
    fn write_tier_pubkey(&self, epoch: AmkVersion) -> Option<HybridVerifyingKey>;

    /// Whether the AMK *content key* for `epoch` is held locally. When an epoch is within
    /// the attested range but its AMK has not yet arrived over MLS, the asset is *pending*,
    /// not forged.
    fn has_amk(&self, epoch: AmkVersion) -> bool;

    /// How the album stands to the record of `asset_id` under `epoch` whose manifest has this
    /// [`statement_hash`](crate::crypto::provenance::AssetManifest::statement_hash).
    fn admission(&self, epoch: AmkVersion, asset_id: &Uuid, statement_hash: &Hash32) -> Admission;

    /// Whether the admin-signed attestation chain itself verifies. If this is false, the
    /// authority is untrusted and `verify_asset` must terminal-reject everything — an
    /// implementation must never trust an unsigned or forged ledger.
    fn admin_chain_verifies(&self) -> bool;
}

/// A concrete album authority behind the [`AlbumAuthority`] seam, so a holder (e.g.
/// `Workspace`) can store either backend without naming a
/// concrete type. `Reference` is the ledger every album has, present on every build; `OpenMls` is
/// the live MLS backend, available only under the `mls` feature (host-only). The enum itself
/// implements [`AlbumAuthority`], so `&Authority` coerces to `&dyn AlbumAuthority` at every
/// `verify_asset` call site.
pub enum Authority {
    /// The admin-signed epoch ledger.
    Reference(Box<ReferenceAuthority>),
    /// The live OpenMLS-group authority (X-Wing suite `0x004D`).
    #[cfg(feature = "mls")]
    OpenMls(Box<OpenMlsAuthority>),
}
// Both variants are boxed: each backend owns substantial per-album state (the reference ledger,
// or a whole MLS group + libcrux provider), so indirection keeps `Authority` a single word and
// avoids a large size difference between variants.

impl Authority {
    /// The reference backend, if this is the offline/reference authority; `None` for the live
    /// MLS backend. Used to capture the admin-signed epoch ledger for persistence.
    pub fn as_reference(&self) -> Option<&ReferenceAuthority> {
        match self {
            Authority::Reference(a) => Some(a.as_ref()),
            #[cfg(feature = "mls")]
            Authority::OpenMls(_) => None,
        }
    }

    /// The reference backend, mutably, if this is the offline/reference authority. Returns
    /// `None` for the live MLS backend — whose epoch advances are self-update commits, not
    /// ledger attestations, and so ride the MLS ceremonies rather than this path.
    pub fn as_reference_mut(&mut self) -> Option<&mut ReferenceAuthority> {
        match self {
            Authority::Reference(a) => Some(a.as_mut()),
            #[cfg(feature = "mls")]
            Authority::OpenMls(_) => None,
        }
    }

    /// Take records as admitted under the current epoch. Whoever closes the epoch takes every
    /// record it has seen first, and so does a member before it takes the commit that closes it.
    pub fn record_admitted(&mut self, records: impl IntoIterator<Item = (Uuid, Hash32)>) {
        self.admissions_mut().record(records);
    }

    /// Take a record this device made again since back out of the current epoch. No other device has
    /// it, so none could rebuild a set that names it.
    pub fn withdraw_admitted(&mut self, asset_id: Uuid, statement_hash: Hash32) {
        self.admissions_mut().withdraw(asset_id, statement_hash);
    }

    /// Take the admission of a late record.
    ///
    /// # Errors
    ///
    /// As [`SignedAdmission::verify`]. Nothing changes on a refusal.
    pub fn admit(
        &mut self,
        admission: &SignedAdmission,
        directory: &DeviceDirectory,
    ) -> Result<(), AdmissionRefused> {
        admission.verify(self, directory)?;
        let core = &admission.core;
        tracing::info!(album_id = %core.album_id, asset_id = %core.asset_id, by = %core.device_id, "late record admitted");
        self.admissions_mut()
            .record([(core.asset_id, core.statement_hash)]);
        Ok(())
    }

    /// Take the records of a closed epoch, from anyone. Answers whether they were the ones it was
    /// closed with. Others are not taken.
    pub fn learn_records(&mut self, epoch: AmkVersion, records: AdmittedRecords) -> bool {
        self.admissions_mut().learn(epoch.0, records)
    }

    /// The records admitted under the current epoch so far.
    #[must_use]
    pub fn open_records(&self) -> &AdmittedRecords {
        match self {
            Authority::Reference(a) => a.admissions.open(),
            #[cfg(feature = "mls")]
            Authority::OpenMls(a) => a.admissions.open(),
        }
    }

    /// The records a closed epoch admitted, when this device holds them.
    #[must_use]
    pub fn records_of(&self, epoch: AmkVersion) -> Option<&AdmittedRecords> {
        match self {
            Authority::Reference(a) => a.admissions.records_of(epoch.0),
            #[cfg(feature = "mls")]
            Authority::OpenMls(a) => a.admissions.records_of(epoch.0),
        }
    }

    fn admissions_mut(&mut self) -> &mut Admissions {
        match self {
            Authority::Reference(a) => &mut a.admissions,
            #[cfg(feature = "mls")]
            Authority::OpenMls(a) => &mut a.admissions,
        }
    }
}

impl From<ReferenceAuthority> for Authority {
    fn from(a: ReferenceAuthority) -> Self {
        Authority::Reference(Box::new(a))
    }
}

#[cfg(feature = "mls")]
impl From<OpenMlsAuthority> for Authority {
    fn from(a: OpenMlsAuthority) -> Self {
        Authority::OpenMls(Box::new(a))
    }
}

impl AlbumAuthority for Authority {
    fn album_id(&self) -> Uuid {
        match self {
            Authority::Reference(a) => a.album_id(),
            #[cfg(feature = "mls")]
            Authority::OpenMls(a) => a.album_id(),
        }
    }

    fn epoch_ceiling(&self) -> AmkVersion {
        match self {
            Authority::Reference(a) => a.epoch_ceiling(),
            #[cfg(feature = "mls")]
            Authority::OpenMls(a) => a.epoch_ceiling(),
        }
    }

    fn write_tier_pubkey(&self, epoch: AmkVersion) -> Option<HybridVerifyingKey> {
        match self {
            Authority::Reference(a) => a.write_tier_pubkey(epoch),
            #[cfg(feature = "mls")]
            Authority::OpenMls(a) => a.write_tier_pubkey(epoch),
        }
    }

    fn has_amk(&self, epoch: AmkVersion) -> bool {
        match self {
            Authority::Reference(a) => a.has_amk(epoch),
            #[cfg(feature = "mls")]
            Authority::OpenMls(a) => a.has_amk(epoch),
        }
    }

    fn admission(&self, epoch: AmkVersion, asset_id: &Uuid, statement_hash: &Hash32) -> Admission {
        match self {
            Authority::Reference(a) => a.admission(epoch, asset_id, statement_hash),
            #[cfg(feature = "mls")]
            Authority::OpenMls(a) => a.admission(epoch, asset_id, statement_hash),
        }
    }

    fn admin_chain_verifies(&self) -> bool {
        match self {
            Authority::Reference(a) => a.admin_chain_verifies(),
            #[cfg(feature = "mls")]
            Authority::OpenMls(a) => a.admin_chain_verifies(),
        }
    }
}
