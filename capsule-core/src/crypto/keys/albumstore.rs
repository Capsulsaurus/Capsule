//! The durable album-key store: every album's AMK ledger, write-tier + admin signing seeds,
//! and attested authority state, sealed at rest under the account master key.
//!
//! Album keys used to be **session-scoped** — minted per `Workspace` and dropped on close — so a
//! reopened library could neither decrypt nor write its own prior assets. This module is the
//! durable half of the [key chain](https://docs/design/cryptography/keys/#key-chain) the
//! keystore (`Account`) already provides for device identity keys: `AccountFile` persists
//! the master key (passphrase-wrapped) and the device private keys (master-sealed);
//! [`AlbumStore`] persists everything below the master key that an album needs.
//!
//! ## On-disk format
//!
//! One file, `{root}/.library/albums.cbor`:
//!
//! ```text
//! MasterKey::seal( AlbumStore{device_id}, canonical_cbor(AlbumStore) )     # nonce(12) ‖ AES-256-GCM(ct+tag)
//! ```
//!
//! - **Sealed under [`MasterKey::seal`]** — the same AES-256-GCM **random-nonce** primitive
//!   `AccountFile` uses for the sealed device seeds. The store is
//!   rewritten on every `create_album` and `rotate_epoch`, so the nonce is drawn per seal.
//! - **Canonical CBOR, sorted by album id** (and each album's AMK rows by epoch), so the
//!   plaintext is byte-stable for a given logical state.
//! - Written **temp-then-rename** by `capsule-library`'s `AlbumStoreFile::save`, so a crash
//!   mid-write never leaves a half-written keystore where the previous good one was.
//! - The AMK rows reuse the backup artifact's row shape `(album_id, epoch, amk)`, so
//!   keystore ↔ backup-ledger conversion is a `map`, not a translation table.
//!
//! ## Recovered (read-only) albums
//!
//! A backup artifact escrows **AMKs** — read access — but never the write-tier or admin signing
//! keys, which are MLS-distributed *capabilities*. It does carry each album's **public**
//! authority, the admin-signed epoch ledger (#468). An album restored from a backup into a
//! library that never held it therefore lands here with `write_tier_seed64 = None`,
//! `admin_seed64 = None`, and `authority = Some(Reference(ledger))` (or `None` from a format-1
//! artifact, which carried no ledger): its photos decrypt, re-export, and verify, but it cannot
//! author new writes until its signing capability is re-established. That is the honest state,
//! and the lifecycle surfaces it as a typed error rather than minting a fresh admin key that
//! attests nothing and no peer trusts. The ledger re-verifies on every load, like any other.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use thiserror::Error;
use uuid::Uuid;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::hybrid_sig::HybridSigningKey;
use super::master::{MasterKey, SealPurpose};
use super::signer::Signer;
use crate::cbor;
use crate::crypto::CryptoError;
use crate::crypto::authority::{AlbumAuthority, Authority, ReferenceAuthority, SignedEpochLedger};

/// The album store's on-disk format version. Bumped only on a breaking layout change; a store
/// declaring a higher version is refused rather than misread.
pub(crate) const ALBUM_STORE_VERSION: u16 = 1;

/// The store's filename beneath `{root}/.library/`.
pub const ALBUM_STORE_FILE: &str = "albums.cbor";

/// Length of the album id an escrow carries ahead of its seal.
const ALBUM_ID_LEN: usize = 16;

/// The most bytes the sets of admitted records take in an escrow, about 5 000 records. A server
/// refuses an escrow of more than 512 KiB, and the keys have to fit whatever the album holds.
const ESCROWED_RECORDS_LEN: usize = 256 * 1024;

/// How an album key escrow the server holds stands against the album a device holds
/// ([`PersistedAlbum::escrow_coverage`]). Only [`Superseded`](Self::Superseded) is a state the
/// device may overwrite: every other one either needs nothing or would lose an epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscrowCoverage {
    /// The escrow is this album's state exactly.
    Current,
    /// The escrow holds every epoch this album holds, with the same keys, and more: another
    /// device rotated further, or the escrow holds a write-tier seed, admin seed or authority
    /// this album lacks (a read-only device). Every local epoch is covered; replacing it would
    /// drop the newer epochs or the capability, so it is left alone.
    Behind,
    /// This album holds every epoch the escrow holds, with the same keys, and more (or the same
    /// epochs with other details changed), and every seed and authority the escrow holds:
    /// replacing the escrow only adds to it.
    Superseded,
    /// The two disagree: a shared epoch under different keys, each holds an epoch the other
    /// lacks, or this album holds an epoch the escrow lacks while the escrow holds a seed or
    /// authority this album lacks. Neither may replace the other without losing an epoch or a
    /// capability, so it is left alone and this album's own epochs stay uncovered.
    Divergent,
    /// The escrow does not open under this master key as this album — sealed under another
    /// master key, or not an escrow of it. Left alone: replacing what cannot be read could
    /// destroy epochs this device cannot see.
    Unreadable,
}

/// One escrowed album content key: `(album_id, epoch, amk)`.
///
/// Identical to the row shape of the backup artifact's AMK ledger, so moving keys between the
/// keystore and a backup is a `map` over rows.
pub type AmkRow = (Uuid, u32, [u8; 32]);

/// Errors from reading, writing, or decoding the album store.
#[derive(Debug, Error)]
pub enum AlbumStoreError {
    /// Filesystem error reading or writing `albums.cbor`.
    #[error("album store io: {0}")]
    Io(String),
    /// The sealed plaintext was not decodable CBOR.
    #[error("album store cbor: {0}")]
    Cbor(String),
    /// The master key did not open the sealed store (wrong key, or tampering).
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    /// The store declares a format version this build does not implement.
    #[error("album store format version {0} is newer than this build supports")]
    UnsupportedVersion(u16),
    /// The store holds an [`OpenMlsAuthority`](crate::crypto::authority::OpenMlsAuthority) state
    /// blob but this build has no `mls` feature. A typed error, never a panic: the library still
    /// opens, and the affected album is reported rather than silently dropped.
    #[error("album {0} has MLS authority state, but this build has no `mls` support")]
    MlsUnavailable(Uuid),
    /// Exporting or importing MLS group state failed.
    #[error("album {album}: mls authority state: {detail}")]
    MlsState {
        /// The album whose authority state failed.
        album: Uuid,
        /// The backend's own message.
        detail: String,
    },
    /// A persisted reference ledger did not re-verify its admin signature chain — a tampered,
    /// forged, or rewound ledger. Never repaired silently.
    #[error("album {0}: persisted authority ledger failed admin-chain verification")]
    LedgerRejected(Uuid),
    /// A persisted signing seed was not the expected 64 bytes.
    #[error("album {0}: persisted signing seed has the wrong length")]
    MalformedSeed(Uuid),
    /// An album key escrow was served under one album id and holds another — a server that
    /// swapped two of an account's escrows. Refused rather than filed under either id.
    #[error("the album key escrow served for album {expected} holds album {found}")]
    EscrowAlbumMismatch {
        /// The album id the escrow was served under.
        expected: Uuid,
        /// The album id the escrow holds.
        found: Uuid,
    },
}

type Result<T> = std::result::Result<T, AlbumStoreError>;

/// One album's persisted authority state, behind the
/// [`AlbumAuthority`] seam.
///
/// Both variants exist on **every** build, `mls` or not: a non-mls build must be able to *decode*
/// an MLS-authority album and report it as [`AlbumStoreError::MlsUnavailable`], which it could not
/// do if the variant were `cfg`-gated away (the decode itself would fail, indistinguishable from
/// corruption).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PersistedAuthority {
    /// The offline reference backend's admin-signed epoch ledger. Re-verified on load. Boxed:
    /// the ledger dwarfs the MLS variant's byte buffer, and this enum is stored per album.
    Reference(Box<SignedEpochLedger>),
    /// [`OpenMlsAuthority::export_state`](crate::crypto::authority::OpenMlsAuthority::export_state)
    /// bytes (its own CBOR envelope, opaque here).
    OpenMls(ByteBuf),
}

impl PersistedAuthority {
    /// Capture an in-memory [`Authority`] for persistence.
    pub fn capture(authority: &Authority) -> Result<Self> {
        match authority {
            Authority::Reference(a) => Ok(Self::Reference(Box::new(a.to_ledger()))),
            #[cfg(feature = "mls")]
            Authority::OpenMls(a) => a
                .export_state()
                .map(|bytes| Self::OpenMls(ByteBuf::from(bytes)))
                .map_err(|e| AlbumStoreError::MlsState {
                    album: authority.album_id(),
                    detail: e.to_string(),
                }),
        }
    }

    /// Rebuild the live [`Authority`]. `held_epochs` are the epochs whose AMK this device
    /// actually holds — the reference backend's `amk_present` flags are local-only state and are
    /// restored from the AMK rows, never from the signed ledger. `dsk` is this device's signing
    /// key, which an MLS group commits with and which its persisted state does not hold.
    ///
    /// A reference ledger whose admin chain does not re-verify is [`LedgerRejected`], and an MLS
    /// state blob on a build without the `mls` feature is [`MlsUnavailable`]. Neither panics.
    ///
    /// [`LedgerRejected`]: AlbumStoreError::LedgerRejected
    /// [`MlsUnavailable`]: AlbumStoreError::MlsUnavailable
    pub fn restore(
        &self,
        album_id: Uuid,
        held_epochs: &BTreeSet<u32>,
        #[cfg_attr(not(feature = "mls"), expect(unused_variables))] dsk: &Arc<dyn Signer>,
    ) -> Result<Authority> {
        match self {
            Self::Reference(ledger) => ReferenceAuthority::from_ledger(ledger, held_epochs)
                .map(|a| Authority::Reference(Box::new(a)))
                .ok_or(AlbumStoreError::LedgerRejected(album_id)),
            #[cfg(feature = "mls")]
            Self::OpenMls(bytes) => crate::crypto::authority::OpenMlsAuthority::import_state(
                bytes.as_ref(),
                dsk.clone(),
            )
            .map(|a| Authority::OpenMls(Box::new(a)))
            .map_err(|e| AlbumStoreError::MlsState {
                album: album_id,
                detail: e.to_string(),
            }),
            #[cfg(not(feature = "mls"))]
            Self::OpenMls(_) => Err(AlbumStoreError::MlsUnavailable(album_id)),
        }
    }
}

/// One album's persisted key material. Its AMKs and seeds are zeroed on drop.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedAlbum {
    /// Album id.
    pub album_id: Uuid,
    /// Display name.
    pub name: String,
    /// The AMK ledger: one `(album_id, epoch, amk)` row per epoch, kept sorted by epoch.
    pub amks: Vec<AmkRow>,
    /// The current (highest) epoch — the one new writes are authored under.
    pub current_epoch: u32,
    /// The per-album write-tier signing key's 64-byte hybrid seed (Ed25519 ‖ ML-DSA-65).
    /// `None` for an album recovered from a backup artifact, which escrows no write capability.
    pub write_tier_seed64: Option<ByteBuf>,
    /// The per-album admin signing key's 64-byte hybrid seed. `None` as above.
    pub admin_seed64: Option<ByteBuf>,
    /// The attested authority state. For a backup-recovered album, the public ledger the artifact
    /// carried, or `None` when it carried none.
    pub authority: Option<PersistedAuthority>,
    /// The state of the album's MLS group
    /// ([`OpenMlsAuthority::export_state`](crate::crypto::authority::OpenMlsAuthority::export_state)),
    /// on a device that is in it. It holds this device's leaf secrets, so it stays in this file: no
    /// escrow and no backup carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<ByteBuf>,
    /// When this device opened the current epoch, in unix seconds, which its rotation schedule
    /// counts from. No escrow and no backup carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch_opened_at: Option<i64>,
}

impl Drop for PersistedAlbum {
    fn drop(&mut self) {
        for (_, _, amk) in &mut self.amks {
            amk.zeroize();
        }
        let secrets = [
            &mut self.write_tier_seed64,
            &mut self.admin_seed64,
            &mut self.group,
        ];
        for seed in secrets.into_iter().flatten() {
            seed.as_mut_slice().zeroize();
        }
    }
}

impl ZeroizeOnDrop for PersistedAlbum {}

impl PersistedAlbum {
    /// A read-only album entry: escrowed AMKs and, when the artifact carried one, the album's
    /// public authority — but no write or admin capability. This is what a backup restore can
    /// honestly reconstruct.
    pub fn recovered(
        album_id: Uuid,
        name: &str,
        amks: Vec<AmkRow>,
        authority: Option<PersistedAuthority>,
    ) -> Self {
        let current_epoch = amks.iter().map(|(_, epoch, _)| *epoch).max().unwrap_or(0);
        let mut album = Self {
            album_id,
            name: name.to_string(),
            amks,
            current_epoch,
            write_tier_seed64: None,
            admin_seed64: None,
            authority,
            group: None,
            epoch_opened_at: None,
        };
        album.normalize();
        album
    }

    /// The epochs whose AMK content key this device holds — the input that restores a reference
    /// authority's local-only `amk_present` flags.
    pub fn held_epochs(&self) -> BTreeSet<u32> {
        self.amks.iter().map(|(_, epoch, _)| *epoch).collect()
    }

    /// Decode the write-tier signing key, if this album carries write capability.
    pub fn write_tier_key(&self) -> Result<Option<HybridSigningKey>> {
        self.decode_seed(self.write_tier_seed64.as_ref())
    }

    /// Decode the admin signing key, if this album carries admin capability.
    pub fn admin_key(&self) -> Result<Option<HybridSigningKey>> {
        self.decode_seed(self.admin_seed64.as_ref())
    }

    fn decode_seed(&self, seed: Option<&ByteBuf>) -> Result<Option<HybridSigningKey>> {
        seed.map(|bytes| {
            let seed64: Zeroizing<[u8; 64]> = bytes
                .as_slice()
                .try_into()
                .map(Zeroizing::new)
                .map_err(|_| AlbumStoreError::MalformedSeed(self.album_id))?;
            Ok(HybridSigningKey::from_seed64(&seed64))
        })
        .transpose()
    }

    /// This album's **server-side key escrow**: the album id, then the album's canonical CBOR
    /// sealed under the account master key for that album ([`SealPurpose::AlbumEscrow`]).
    ///
    /// Every epoch's AMK travels, with the write-tier and admin seeds and the authority, less the oldest sets of admitted records when they take too much room
    /// ([`SignedEpochLedger::trim_records`]) — so a device recovered from the master key alone holds the album as
    /// the device that escrowed it did, but for the MLS group, whose secrets are one device's own. It adds no root: only the master key opens it, and the
    /// master key already opens the keystore file this is a slice of. The seal draws a fresh
    /// nonce, so two escrows of one state differ in their bytes;
    /// [`escrow_matches`](Self::escrow_matches) compares what they open to.
    ///
    /// # Errors
    ///
    /// [`AlbumStoreError::Cbor`] when the album does not encode.
    pub fn seal_escrow(&self, master: &MasterKey) -> Result<Vec<u8>> {
        let album_id = self.album_id;
        let sealed = master.seal(
            SealPurpose::AlbumEscrow { album_id },
            &self.escrow_plaintext()?,
        );
        Ok([album_id.as_bytes().as_slice(), &sealed].concat())
    }

    /// Open an album key escrow [`seal_escrow`](Self::seal_escrow) produced, served under
    /// `album_id`.
    ///
    /// # Errors
    ///
    /// [`AlbumStoreError::Crypto`] when the master key does not open it as an album escrow
    /// (another account's, another kind of blob, or tampered), [`AlbumStoreError::Cbor`] when it
    /// does not decode, and [`AlbumStoreError::EscrowAlbumMismatch`] when it is this account's
    /// escrow of an album other than `album_id`.
    pub fn open_escrow(blob: &[u8], master: &MasterKey, album_id: Uuid) -> Result<Self> {
        let (sealed_for, sealed) = blob
            .split_first_chunk::<ALBUM_ID_LEN>()
            .ok_or(CryptoError::Malformed("album key escrow too short"))?;
        let sealed_for = Uuid::from_bytes(*sealed_for);
        // Opened under the id it declares, which the seal authenticates, so that an escrow filed
        // under another album is told apart from one this master key never sealed.
        let body = master.open(
            SealPurpose::AlbumEscrow {
                album_id: sealed_for,
            },
            sealed,
        )?;
        let mut album: Self =
            cbor::from_slice(&body).map_err(|e| AlbumStoreError::Cbor(e.to_string()))?;
        if let Some(found) = [sealed_for, album.album_id]
            .into_iter()
            .find(|id| *id != album_id)
        {
            return Err(AlbumStoreError::EscrowAlbumMismatch {
                expected: album_id,
                found,
            });
        }
        album.group = None;
        album.epoch_opened_at = None;
        album.normalize();
        Ok(album)
    }

    /// Whether `blob` is an escrow of exactly this album's current state: it opens under
    /// `master` as this album, and what it holds encodes to the same canonical bytes. Any
    /// failure to open is `false`.
    pub fn escrow_matches(&self, blob: &[u8], master: &MasterKey) -> bool {
        self.escrow_coverage(blob, master) == EscrowCoverage::Current
    }

    /// How the escrow `blob` the server holds for this album stands against this album's
    /// state — and so whether replacing it with this album's escrow can only add to it.
    ///
    /// The comparison is per epoch: an escrow is never replaced by one that lacks an epoch it
    /// holds, or that holds a different key for an epoch they share, because a recovery from the
    /// replacement would lose that epoch's assets. Nor is it replaced by one that lacks a
    /// write-tier seed, admin seed or authority it holds: a read-only device (one restored from a
    /// backup) would otherwise strip the capability every later recovery depends on. See
    /// [`EscrowCoverage`].
    pub fn escrow_coverage(&self, blob: &[u8], master: &MasterKey) -> EscrowCoverage {
        let Ok(escrowed) = Self::open_escrow(blob, master, self.album_id) else {
            return EscrowCoverage::Unreadable;
        };
        let local: std::collections::BTreeMap<u32, [u8; 32]> = self
            .amks
            .iter()
            .map(|(_, epoch, amk)| (*epoch, *amk))
            .collect();
        let held: std::collections::BTreeMap<u32, [u8; 32]> = escrowed
            .amks
            .iter()
            .map(|(_, epoch, amk)| (*epoch, *amk))
            .collect();
        if local
            .iter()
            .any(|(epoch, amk)| held.get(epoch).is_some_and(|other| other != amk))
        {
            return EscrowCoverage::Divergent;
        }
        let local_only = local.keys().any(|epoch| !held.contains_key(epoch));
        let held_only = held.keys().any(|epoch| !local.contains_key(epoch));
        let lacks_held_capability = self.lacks_capability_of(&escrowed);
        match (local_only, held_only) {
            (true, true) => EscrowCoverage::Divergent,
            (false, true) => EscrowCoverage::Behind,
            (true, false) if lacks_held_capability => EscrowCoverage::Divergent,
            (true, false) => EscrowCoverage::Superseded,
            (false, false) if lacks_held_capability => EscrowCoverage::Behind,
            (false, false) => match (escrowed.escrow_plaintext(), self.escrow_plaintext()) {
                (Ok(escrowed), Ok(local)) if escrowed == local => EscrowCoverage::Current,
                _ => EscrowCoverage::Superseded,
            },
        }
    }

    /// Whether `other` holds a write-tier seed, an admin seed, an authority or the records of a
    /// closed epoch that this album does not, so that replacing `other` with this album would drop
    /// it.
    fn lacks_capability_of(&self, other: &Self) -> bool {
        (other.write_tier_seed64.is_some() && self.write_tier_seed64.is_none())
            || (other.admin_seed64.is_some() && self.admin_seed64.is_none())
            || (other.authority.is_some() && self.authority.is_none())
            || match (&other.authority, &self.authority) {
                (
                    Some(PersistedAuthority::Reference(other)),
                    Some(PersistedAuthority::Reference(own)),
                ) => other
                    .records
                    .keys()
                    .any(|epoch| !own.records.contains_key(epoch)),
                _ => false,
            }
    }

    /// The bytes [`seal_escrow`](Self::seal_escrow) seals: the album's canonical CBOR in its
    /// normalized form.
    fn escrow_plaintext(&self) -> Result<Zeroizing<Vec<u8>>> {
        let mut album = self.clone();
        album.group = None;
        album.epoch_opened_at = None;
        album.normalize();
        if let Some(PersistedAuthority::Reference(ledger)) = &mut album.authority {
            ledger.trim_records(ESCROWED_RECORDS_LEN);
        }
        cbor::to_canonical_vec(&album)
            .map(Zeroizing::new)
            .map_err(|e| AlbumStoreError::Cbor(e.to_string()))
    }

    /// Sort the AMK rows by epoch and re-derive `current_epoch` as their maximum, so the encoded
    /// form is byte-stable and the epoch pointer can never drift below a held key.
    fn normalize(&mut self) {
        self.amks.sort_unstable_by_key(|(_, epoch, _)| *epoch);
        self.amks.dedup_by_key(|(_, epoch, _)| *epoch);
        if let Some(max) = self.amks.iter().map(|(_, epoch, _)| *epoch).max() {
            self.current_epoch = self.current_epoch.max(max);
        }
    }
}

/// Every album this library holds key material for, sealed at rest under the account master key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumStore {
    /// On-disk format version.
    pub version: u16,
    /// The albums, **sorted by `album_id`** so the canonical encoding is byte-stable.
    albums: Vec<PersistedAlbum>,
}

impl Default for AlbumStore {
    fn default() -> Self {
        Self::new()
    }
}

impl AlbumStore {
    /// An empty store at the current format version.
    pub fn new() -> Self {
        Self {
            version: ALBUM_STORE_VERSION,
            albums: Vec::new(),
        }
    }

    /// The persisted albums, sorted by id.
    pub fn albums(&self) -> &[PersistedAlbum] {
        &self.albums
    }

    /// One album's persisted material.
    pub fn get(&self, album_id: &Uuid) -> Option<&PersistedAlbum> {
        self.albums
            .binary_search_by_key(album_id, |a| a.album_id)
            .ok()
            .map(|i| &self.albums[i])
    }

    /// Insert or replace one album's entry wholesale (the `create_album` / `rotate_epoch` path,
    /// where the workspace holds the complete, authoritative material).
    pub fn upsert(&mut self, mut album: PersistedAlbum) {
        album.normalize();
        match self
            .albums
            .binary_search_by_key(&album.album_id, |a| a.album_id)
        {
            Ok(i) => self.albums[i] = album,
            Err(i) => self.albums.insert(i, album),
        }
    }

    /// Merge escrowed `(album_id, epoch, amk)` rows into the store — the backup-restore path.
    ///
    /// An album already present keeps its write capability, admin key, and authority and simply
    /// gains any epochs it was missing; an unknown album is added as a
    /// [read-only recovered entry](PersistedAlbum::recovered). An epoch already held is **never
    /// overwritten**: the local copy is the one the local authority attests, and silently
    /// swapping a content key underneath it would be a downgrade vector. Returns the number of
    /// epochs actually added.
    ///
    /// `authority` is the album's public authority the artifact carried. It is adopted only by an
    /// album that holds none — an unknown album, or one recovered earlier from an artifact that
    /// carried no ledger. A **held authority is never replaced**, for the same downgrade reason.
    pub fn merge_amks(
        &mut self,
        album_id: Uuid,
        name: &str,
        rows: impl IntoIterator<Item = AmkRow>,
        authority: Option<PersistedAuthority>,
    ) -> usize {
        let rows: Vec<AmkRow> = rows.into_iter().collect();
        match self.albums.binary_search_by_key(&album_id, |a| a.album_id) {
            Ok(i) => {
                let existing = &mut self.albums[i];
                if existing.authority.is_none() {
                    existing.authority = authority;
                }
                let held = existing.held_epochs();
                let mut added = 0;
                for row in rows {
                    if !held.contains(&row.1) {
                        existing.amks.push(row);
                        added += 1;
                    }
                }
                existing.normalize();
                added
            }
            Err(i) => {
                let album = PersistedAlbum::recovered(album_id, name, rows, authority);
                let added = album.amks.len();
                self.albums.insert(i, album);
                added
            }
        }
    }

    /// Unseal a store from the bytes its file holds.
    ///
    /// Refuses bytes the master key did not seal as `device_id`'s keystore and a store declaring a newer format version.
    /// Reading those bytes from `{root}/.library/albums.cbor` is `capsule-library`'s business.
    #[tracing::instrument(skip_all, fields(sealed_bytes = sealed.len()))]
    pub fn open_sealed(sealed: &[u8], master: &MasterKey, device_id: Uuid) -> Result<Self> {
        let plaintext = master.open(SealPurpose::AlbumStore { device_id }, sealed)?;
        let store: Self =
            cbor::from_slice(&plaintext).map_err(|e| AlbumStoreError::Cbor(e.to_string()))?;
        if store.version > ALBUM_STORE_VERSION {
            return Err(AlbumStoreError::UnsupportedVersion(store.version));
        }
        tracing::info!(
            albums = store.albums.len(),
            epochs = store.albums.iter().map(|a| a.amks.len()).sum::<usize>(),
            sealed_bytes = sealed.len(),
            "album store: loaded"
        );
        for album in &store.albums {
            tracing::debug!(
                album_id = %album.album_id,
                current_epoch = album.current_epoch,
                epochs = album.amks.len(),
                writable = album.write_tier_seed64.is_some(),
                has_authority = album.authority.is_some(),
                "album store: album restored"
            );
        }
        Ok(store)
    }

    /// Seal the store for persistence: canonical CBOR, albums sorted by id and normalized, at the
    /// current format version, under the master key for the library of `device_id`. Writing the bytes durably is
    /// `capsule-library`'s business.
    #[tracing::instrument(skip_all, fields(albums = self.albums.len()))]
    pub fn seal(&self, master: &MasterKey, device_id: Uuid) -> Result<Vec<u8>> {
        let mut canonical = self.clone();
        canonical.version = ALBUM_STORE_VERSION;
        canonical
            .albums
            .sort_unstable_by_key(|album| album.album_id);
        for album in &mut canonical.albums {
            album.normalize();
        }
        let plaintext = cbor::to_canonical_vec(&canonical)
            .map(Zeroizing::new)
            .map_err(|e| AlbumStoreError::Cbor(e.to_string()))?;
        let sealed = master.seal(SealPurpose::AlbumStore { device_id }, &plaintext);
        tracing::debug!(
            sealed_bytes = sealed.len(),
            epochs = canonical.albums.iter().map(|a| a.amks.len()).sum::<usize>(),
            "album store: sealed"
        );
        Ok(sealed)
    }
}

#[cfg(test)]
mod tests;
