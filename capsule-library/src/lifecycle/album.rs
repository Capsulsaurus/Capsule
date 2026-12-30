//! Container albums: key material (AMK epochs, write-tier + admin keys), the attested
//! [`Authority`] behind the album-authority seam, offline epoch rotation, and per-file key
//! re-derivation.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use capsule_core::cbor;
use capsule_core::crypto::authority::{Authority, ReferenceAuthority};
use capsule_core::crypto::encryption::check_plaintext_len;
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::albumstore::{
    AlbumStore, AlbumStoreError, EscrowCoverage, PersistedAlbum, PersistedAuthority,
};
use capsule_core::crypto::keys::{Amk, AmkVersion, HybridSigningKey};
use capsule_core::metadata::crdt::{AddId, OrSet, Stamp};
use capsule_core::sidecar::{
    ALBUM_DOC_SCHEMA_V1, AlbumDocV1, Merged, SeenVersions, album_retention_secs, normalize_label,
};
use jiff::Timestamp;
use serde_bytes::ByteBuf;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::mls_group::OpenedEpoch;
use super::seen_albums::LedgerRefused;
use super::{AlbumKeys, FeedRecords, LifecycleError, Result, Workspace};
use crate::album_store::AlbumStoreFile;
use crate::bounded::read_whole;
use crate::utils::paths::write_durable;

/// What one album's keystore entry holds that this build could not use, exactly as it was read.
///
/// None of it signs or verifies anything here. It is kept so that the next write of the keystore
/// carries it on instead of erasing what another build can still read.
#[derive(Debug, Default)]
pub(super) struct RefusedCapabilities {
    /// An authority that did not restore, or that is not the one this library has seen.
    authority: Option<PersistedAuthority>,
    /// Whether `authority` is refused only because it ends before an epoch this library has seen.
    /// The album's escrow may bring the newest one.
    rewound: bool,
    /// A write-tier signing seed that did not decode.
    write_tier_seed: Option<Zeroizing<Vec<u8>>>,
    /// An admin signing seed that did not decode.
    admin_seed: Option<Zeroizing<Vec<u8>>>,
}

impl RefusedCapabilities {
    fn holds_a_seed(&self) -> bool {
        self.write_tier_seed.is_some() || self.admin_seed.is_some()
    }

    /// Whether an escrow with later epochs puts right all that was refused.
    pub(super) fn needs_later_epochs(&self) -> bool {
        self.rewound && !self.holds_a_seed()
    }

    fn any(&self) -> bool {
        self.authority.is_some() || self.holds_a_seed()
    }

    /// Remove from `album` everything refused, leaving what this build can use.
    fn strip_from(&self, album: &mut PersistedAlbum) {
        if self.authority.is_some() {
            album.authority = None;
        }
        if self.write_tier_seed.is_some() {
            album.write_tier_seed64 = None;
        }
        if self.admin_seed.is_some() {
            album.admin_seed64 = None;
        }
    }
}

/// The signing key a persisted seed decodes to, or `None` with the seed's bytes put in `refused`.
fn usable_seed(
    album_id: Uuid,
    which: &'static str,
    key: std::result::Result<Option<HybridSigningKey>, AlbumStoreError>,
    seed: Option<&ByteBuf>,
    refused: &mut Option<Zeroizing<Vec<u8>>>,
) -> Option<HybridSigningKey> {
    match key {
        Ok(key) => key,
        Err(error) => {
            tracing::warn!(
                %album_id,
                which,
                %error,
                "album store: undecodable signing seed; it is kept as it is, and the album cannot \
                 use it"
            );
            *refused = seed.map(|bytes| Zeroizing::new(bytes.to_vec()));
            None
        }
    }
}

/// What [`Workspace::plan_album_key_escrows`] decided, per album, in album id order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlbumKeyEscrowPlan {
    /// Albums whose escrow the server lacks or that this device strictly extends: store each.
    pub to_store: Vec<Uuid>,
    /// Albums whose server escrow already covers every epoch this device holds.
    pub current: usize,
    /// Albums whose server escrow disagrees with this device or does not open under its master
    /// key: left alone, and this device's epochs of them are not covered by the server.
    pub uncovered: Vec<Uuid>,
}

/// What [`Workspace::adopt_album_key_escrows`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdoptedAlbumKeys {
    /// Albums the library did not hold and now does.
    pub adopted: usize,
    /// The epochs those albums brought with them.
    pub epochs: usize,
    /// Escrowed albums the library already held, left as they were.
    pub already_held: usize,
    /// Escrows that did not open under this account's master key — sealed under another one —
    /// and were skipped.
    pub unopenable: usize,
}

impl Workspace {
    /// Create a container album: found its MLS group, whose exporter gives AMK_v1, attest the
    /// epoch in the ledger under a new admin key, then **persist** the album keystore. Returns the new album id.
    ///
    /// Fallible because the keys only exist once they are on disk: a workspace that reports an
    /// album it could not persist would hand the caller an album whose assets become
    /// undecryptable at the next close.
    pub fn create_album(&mut self, name: &str) -> Result<Uuid> {
        self.create_album_with_id(Uuid::now_v7(), name)
    }

    /// Create an album that keeps deleted photos for `retention_days` unless a delete asks for
    /// something else. That stays so for the album's life, and it is never under 30 days.
    ///
    /// # Errors
    ///
    /// Those of [`create_album`](Self::create_album), and [`LifecycleError::AlbumRetention`] for a
    /// window an album cannot have. No album is made.
    pub fn create_album_keeping(&mut self, name: &str, retention_days: u32) -> Result<Uuid> {
        let secs = u64::from(retention_days) * 24 * 60 * 60;
        if album_retention_secs(Some(secs)) != secs {
            return Err(LifecycleError::AlbumRetention(retention_days));
        }
        self.found_album(Uuid::now_v7(), name, Some(secs))
    }

    /// How long `album_id` keeps a deleted photo by default, in seconds. An album whose record
    /// cannot be read has the shortest window an album may have.
    #[must_use]
    pub fn album_retention_secs(&self, album_id: &Uuid) -> u64 {
        self.album_doc(album_id).map_or_else(
            |error| {
                tracing::warn!(%album_id, %error, "the album's record was not read; deletes keep the shortest default window");
                album_retention_secs(None)
            },
            |doc| doc.default_retention_secs(),
        )
    }

    /// Create an album with a specific id (e.g. the derived default-album id).
    ///
    /// Refuses with [`LifecycleError::AlbumExists`] if the workspace already holds key material
    /// for `album_id`: minting over it would discard the AMKs every existing asset in that album
    /// was encrypted under. Use [`ensure_album`](Self::ensure_album) for resolve-or-create.
    ///
    /// The name follows the label rule, as [`rename_album`](Self::rename_album)'s does, so
    /// creation never accepts a name a rename would refuse: [`LifecycleError::InvalidLabel`]
    /// before any key is minted.
    pub fn create_album_with_id(&mut self, album_id: Uuid, name: &str) -> Result<Uuid> {
        self.found_album(album_id, name, None)
    }

    #[tracing::instrument(skip_all, fields(album_id = %album_id, name = name, retention_secs))]
    fn found_album(
        &mut self,
        album_id: Uuid,
        name: &str,
        retention_secs: Option<u64>,
    ) -> Result<Uuid> {
        self.stage_album(album_id, name)?;
        self.keep_staged_album(album_id)?;
        self.write_first_album_doc(album_id, retention_secs)?;
        tracing::info!(
            "album created: group founded, AMK_v1 exported, epoch attested, keystore persisted"
        );
        Ok(album_id)
    }

    /// Make the keys of a new album in memory only. Until
    /// [`keep_staged_album`](Self::keep_staged_album) stores them, the caller must not write the
    /// keystore for anything else, and [`drop_staged_album`](Self::drop_staged_album) leaves no
    /// trace of the album.
    pub(super) fn stage_album(&mut self, album_id: Uuid, name: &str) -> Result<()> {
        if self.albums.contains_key(&album_id) {
            return Err(LifecycleError::AlbumExists(album_id));
        }
        let name = normalize_label(name)?;
        let OpenedEpoch {
            amk,
            write_tier,
            group,
        } = self.found_group(album_id)?;
        let admin = HybridSigningKey::generate();
        // The group makes the keys, and the ledger states them where no group is read: to a
        // recovered device and to whoever restores a backup.
        let authority = ReferenceAuthority::new(album_id, admin.verifying_key()).with_epoch(
            &admin,
            AmkVersion(1),
            &write_tier.verifying_key(),
            true,
        );
        self.authorities
            .insert(album_id, Authority::Reference(Box::new(authority)));
        self.albums.insert(
            album_id,
            AlbumKeys {
                album_id,
                name,
                amks: BTreeMap::from([(1, *amk.as_bytes())]),
                write_tier: Some(write_tier),
                admin: Some(admin),
                current_epoch: 1,
                group,
                epoch_opened_at: Some(Timestamp::now().as_second()),
            },
        );
        Ok(())
    }

    /// Store the keys of a staged album, or drop it.
    pub(super) fn keep_staged_album(&mut self, album_id: Uuid) -> Result<()> {
        // Left in memory after a failure, the next write of the keystore would store an album
        // nobody was given, beside the one that a second attempt makes.
        self.persist_albums()
            .inspect_err(|_| self.drop_staged_album(&album_id))
    }

    /// Forget an album whose keys were never stored.
    pub(super) fn drop_staged_album(&mut self, album_id: &Uuid) {
        self.albums.remove(album_id);
        self.authorities.remove(album_id);
    }

    /// Write a new album's label record, carrying the name so a restored or newly joined device
    /// sees it rather than `Recovered album`.
    pub(super) fn write_first_album_doc(
        &mut self,
        album_id: Uuid,
        retention_secs: Option<u64>,
    ) -> Result<()> {
        let name = self.album(&album_id)?.name.clone();
        let mut doc = AlbumDocV1::new(album_id);
        doc.name.set(name, self.document_stamp(doc.version));
        doc.retention_secs = retention_secs;
        self.store_album_doc(doc)
    }

    /// Write the document of an album that has none, as when the import that made the album was cut
    /// before it. It holds the name of the keystore under the oldest stamp there is, so a name or a
    /// label that another device wrote is kept when the two merge. A document that exists stays.
    pub fn write_missing_album_doc(&mut self, album_id: &Uuid) -> Result<()> {
        if album_doc_path(&self.root, album_id)
            .try_exists()
            .map_err(|error| LifecycleError::Io(error.to_string()))?
        {
            return Ok(());
        }
        let doc = self.album_doc(album_id)?;
        self.store_album_doc(doc)?;
        tracing::info!(%album_id, "an album without a document has one again");
        Ok(())
    }

    /// Resolve `album_id` to the album this workspace already holds, or create it under `name`.
    ///
    /// This is the verb a client's "default album" wiring wants: minting a fresh
    /// `Imports` album on **every run** would leave a reopened library unable to decrypt or
    /// extend its own prior imports.
    pub fn ensure_album(&mut self, album_id: Uuid, name: &str) -> Result<Uuid> {
        if self.albums.contains_key(&album_id) {
            tracing::debug!(album_id = %album_id, "album resolved from the durable keystore");
            return Ok(album_id);
        }
        self.create_album_with_id(album_id, name)
    }

    /// The name of an album this workspace holds.
    pub fn album_name(&self, album_id: &Uuid) -> Option<&str> {
        self.albums.get(album_id).map(|album| album.name.as_str())
    }

    /// Whether this workspace holds key material for `album_id`.
    pub fn has_album(&self, album_id: &Uuid) -> bool {
        self.albums.contains_key(album_id)
    }

    /// Every album this workspace holds key material for, as `(album_id, name)`, in the album
    /// order ([`AlbumRecency`](crate::db::AlbumRecency)): the album with the most recent
    /// visible, untrashed asset first; an empty album by its id's creation time; ties by
    /// ascending id. Every client lists albums in this order rather than sorting its own.
    ///
    /// Recency is read from the index on each call. Should that read fail, the albums are
    /// listed by creation time and id alone (logged at `ERROR`): a listing that is complete but
    /// coarser rather than one that loses albums.
    #[tracing::instrument(level = "debug", skip_all, fields(albums = self.albums.len()))]
    pub fn albums(&self) -> Vec<(Uuid, String)> {
        let mut out: Vec<(Uuid, String)> = self
            .albums
            .values()
            .map(|a| (a.album_id, a.name.clone()))
            .collect();
        let recency = self.library.db.album_recency().unwrap_or_else(|error| {
            tracing::error!(
                %error,
                "album recency unreadable from the index; listing albums by creation time"
            );
            crate::db::AlbumRecency::default()
        });
        recency.sort(&mut out, |(id, _)| id.to_string());
        out
    }

    /// `album_id`'s server-side key escrow: the whole album — every epoch's AMK, its signing
    /// seeds and its authority — sealed under the account master key
    /// ([`PersistedAlbum::seal_escrow`]). The bytes a client stores at
    /// `PUT /v1/auth/escrow/albums/{album_id}`; the master key never leaves the workspace.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an album this workspace holds no keys for, and
    /// [`LifecycleError::AlbumStore`] when the album does not encode.
    #[tracing::instrument(skip_all, fields(album_id = %album_id))]
    pub fn album_key_escrow(&self, album_id: &Uuid) -> Result<Vec<u8>> {
        let store = self.album_store_snapshot()?;
        let album = store
            .get(album_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("album {album_id}")))?;
        let blob = album.seal_escrow(&self.account.master)?;
        tracing::debug!(
            epochs = album.amks.len(),
            bytes = blob.len(),
            "album key escrow sealed under the master key"
        );
        Ok(blob)
    }

    /// What to do about each album's key escrow, given `escrowed` (album id → the escrow the
    /// server holds): which albums to store, and which this device's epochs the server's escrow
    /// does not cover and cannot safely be made to.
    ///
    /// **An escrow is never shrunk.** An album is stored only when the server holds none for it,
    /// or holds one this album strictly extends ([`EscrowCoverage::Superseded`]). An escrow that
    /// holds epochs this device lacks ([`EscrowCoverage::Behind`], another device rotated
    /// further), or the same epochs plus a signing seed or authority this device lacks (a
    /// read-only device restored from a backup), is left alone and counts as covering this
    /// device's epochs. One that disagrees
    /// with this device ([`EscrowCoverage::Divergent`]) or does not open under this master key
    /// ([`EscrowCoverage::Unreadable`]) is left alone too, and the album is reported
    /// [`uncovered`](AlbumKeyEscrowPlan::uncovered): replacing it could lose epochs a recovery
    /// needs, so the caller holds the album's assets back instead. A seed or authority this build
    /// could not read counts as lacking, so it never replaces one the server holds. It is still
    /// escrowed for an album the server holds nothing for, beside the content keys.
    ///
    /// Network-free. A client fetches what the server holds, asks this, and stores
    /// [`album_key_escrow`](Self::album_key_escrow) for each album in
    /// [`to_store`](AlbumKeyEscrowPlan::to_store) — before any asset of that album or epoch
    /// leaves the device, so the server never holds ciphertext whose key it does not also hold
    /// sealed under the master key.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::AlbumStore`] when the live album state cannot be captured.
    pub fn plan_album_key_escrows(
        &self,
        escrowed: &BTreeMap<Uuid, Vec<u8>>,
    ) -> Result<AlbumKeyEscrowPlan> {
        let store = self.album_store_snapshot()?;
        let mut plan = AlbumKeyEscrowPlan::default();
        for album in store.albums() {
            let Some(blob) = escrowed.get(&album.album_id) else {
                plan.to_store.push(album.album_id);
                continue;
            };
            // What this build refused does not count as held: another device's escrow may carry a
            // capability that works, and unequal bytes here must not replace it.
            let mut usable = album.clone();
            if let Some(refused) = self.refused_capabilities.get(&album.album_id) {
                refused.strip_from(&mut usable);
            }
            match self.escrow_coverage(&usable, blob) {
                EscrowCoverage::Current => plan.current += 1,
                EscrowCoverage::Behind => {
                    tracing::info!(
                        album_id = %album.album_id,
                        "album key escrow holds epochs or capabilities this device lacks; left \
                         as it is"
                    );
                    plan.current += 1;
                }
                EscrowCoverage::Superseded => plan.to_store.push(album.album_id),
                coverage @ (EscrowCoverage::Divergent | EscrowCoverage::Unreadable) => {
                    tracing::warn!(
                        album_id = %album.album_id,
                        ?coverage,
                        "album key escrow cannot be replaced without losing epochs or \
                         capabilities; the album is held back"
                    );
                    plan.uncovered.push(album.album_id);
                }
            }
        }
        tracing::debug!(
            albums = store.albums().len(),
            escrowed = escrowed.len(),
            to_store = plan.to_store.len(),
            current = plan.current,
            uncovered = plan.uncovered.len(),
            "album key escrows compared against what the server holds"
        );
        Ok(plan)
    }

    /// How the escrow `blob` stands against `album`. One still sealed under a master key that is
    /// being replaced is [`Superseded`](EscrowCoverage::Superseded) at best.
    pub(super) fn escrow_coverage(&self, album: &PersistedAlbum, blob: &[u8]) -> EscrowCoverage {
        let replaced = &self.account.replaced;
        match (
            album.escrow_coverage(blob, &self.account.master),
            replaced.masters.last(),
        ) {
            (EscrowCoverage::Unreadable, Some(before)) if replaced.unfinished.is_some() => {
                match album.escrow_coverage(blob, before) {
                    EscrowCoverage::Current => EscrowCoverage::Superseded,
                    other => other,
                }
            }
            (coverage, _) => coverage,
        }
    }

    /// Adopt the account's escrowed albums into this library — the step `capsule auth recover`
    /// runs on a library it has just created from the master key, **before** anything calls
    /// [`ensure_album`](Self::ensure_album). An album recovered here is held as the device that
    /// escrowed it held it, so `ensure_album` resolves the derived default album rather than
    /// minting a fresh AMK under an id the account's other devices already wrote under.
    ///
    /// Every escrow is opened before the keystore is written, and an escrow that opens but is inconsistent refuses the whole adoption with
    /// nothing persisted — a library that silently lacked one album would mint over it at the
    /// next `ensure_album`. An album this workspace already holds keeps its own keys and is
    /// counted in [`AdoptedAlbumKeys::already_held`]: a held content key is never swapped
    /// underneath the authority that attests it.
    ///
    /// An authority or signing seed this build cannot use is no inconsistency. The album is adopted
    /// with its content keys and is read-only, and the refused bytes are kept, as when a library is
    /// opened (`apply_album_store`). Refusing it would make one such album cost the account every
    /// other one.
    ///
    /// An escrow that does **not open** under this master key is skipped and counted in
    /// [`AdoptedAlbumKeys::unopenable`]. It is sealed under another master key — the escrow was
    /// later replaced from another library of the account — and its albums are that key's, never
    /// this one's: their ids cannot collide with this master key's derived default album, and
    /// refusing them would lock the account out of recovery for good, since nothing can remove
    /// them. Skipping one costs no more than a server omitting it from the listing would.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::AlbumStore`] when an escrow opens but holds
    /// another album than the id it was served under, or when the keystore cannot be written.
    #[tracing::instrument(skip_all, fields(escrowed = escrowed.len()))]
    pub fn adopt_album_key_escrows(
        &mut self,
        escrowed: &[(Uuid, Vec<u8>)],
    ) -> Result<AdoptedAlbumKeys> {
        let mut store = self.album_store_snapshot()?;
        let mut adopted = Vec::new();
        let mut already_held = 0;
        let mut unopenable = 0;
        for (album_id, blob) in escrowed {
            let album = match self
                .account
                .open_either(|master| PersistedAlbum::open_escrow(blob, master, *album_id))
            {
                Ok(album) => album,
                Err(AlbumStoreError::Crypto(error)) => {
                    tracing::warn!(
                        album_id = %album_id,
                        %error,
                        "an album key escrow is sealed under another master key; skipped"
                    );
                    unopenable += 1;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(album_id = %album_id, %error, "an album key escrow is inconsistent");
                    return Err(error.into());
                }
            };
            if store.get(album_id).is_some() {
                tracing::info!(album_id = %album_id, "album already held; its escrow is not adopted");
                already_held += 1;
                continue;
            }
            tracing::debug!(
                album_id = %album_id,
                epochs = album.amks.len(),
                has_write_tier = album.write_tier_seed64.is_some(),
                "album key escrow opened"
            );
            adopted.push(album);
        }
        let report = AdoptedAlbumKeys {
            adopted: adopted.len(),
            epochs: adopted.iter().map(|album| album.amks.len()).sum(),
            already_held,
            unopenable,
        };
        if adopted.is_empty() {
            tracing::info!(already_held, unopenable, "no album key escrow to adopt");
            return Ok(report);
        }
        for album in adopted {
            store.upsert(album);
        }
        store.save(&self.root, &self.account)?;
        self.apply_album_store(&store);
        tracing::info!(
            adopted = report.adopted,
            epochs = report.epochs,
            already_held,
            unopenable,
            "album key escrows adopted into the keystore"
        );
        Ok(report)
    }

    /// Rotate `album_id` to a fresh epoch: commit in its MLS group, take the new AMK and write-tier
    /// key from it, and attest the epoch in the album's ledger. An album that runs on the ledger
    /// alone gets random keys. One write of the keystore holds all of it, so the keys, the group and
    /// the ledger never name different epochs after a crash. The admin key (the ledger root) is
    /// stable across epochs, and existing assets stay verifiable under their original epoch.
    /// Returns the new epoch.
    ///
    /// The epoch that closes admits every record of it that this library holds or `feed`, the
    /// account's feed read to its head, names. The closing and what it is over are in that same
    /// write, so a crash leaves the album either at its epoch or past it with all of them admitted.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::CreatesUnsettled`] when `feed` holds a create of the album that may still
    /// verify, [`LifecycleError::CreatesUnread`] when this library holds one that only a newer
    /// version can read, [`LifecycleError::AlbumReadOnly`] without the admin key, [`LifecycleError::Group`]
    /// when the group does not open or move on, and [`LifecycleError::AlbumStore`] when a signing
    /// seed of the album does not decode or the keystore cannot be written. The album stays at its
    /// epoch, here as on disk.
    #[tracing::instrument(skip_all, fields(album_id = %album_id))]
    pub fn rotate_epoch(&mut self, album_id: Uuid, feed: &FeedRecords) -> Result<u32> {
        // Refuse up front on a read-only (backup-recovered) album: a rotation needs the admin key
        // to attest the new epoch, so half-mutating the AMK map first would leave the workspace
        // holding a content key no authority covers.
        self.album(&album_id)?.admin_signer()?;
        // The same for an album whose authority did not restore: the next write of the keystore
        // would otherwise replace its write-tier key with one nothing attests.
        let mut ledger = self
            .authority(&album_id)?
            .as_reference()
            .cloned()
            .ok_or_else(|| LifecycleError::NotFound(format!("reference authority {album_id}")))?;
        // And for one whose signing seed did not decode: the new write-tier key would take the
        // place of bytes that a build which can read them still needs.
        if self
            .refused_capabilities
            .get(&album_id)
            .is_some_and(RefusedCapabilities::holds_a_seed)
        {
            return Err(AlbumStoreError::MalformedSeed(album_id).into());
        }
        let creates = feed.unsettled_of(&album_id);
        if creates > 0 {
            tracing::warn!(
                creates,
                "the feed holds creates that do not verify yet; the epoch stays open"
            );
            return Err(LifecycleError::CreatesUnsettled { album_id, creates });
        }
        let creates = self.unread_records(&album_id, feed);
        if creates > 0 {
            tracing::warn!(
                creates,
                "a newer version wrote photos whose creates are not known here; the epoch stays open"
            );
            return Err(LifecycleError::CreatesUnread { album_id, creates });
        }
        // Everything is made beside what the workspace holds, and takes its place at the end.
        ledger.record_admitted(self.records_to_close(&album_id, feed)?);
        let OpenedEpoch {
            amk,
            write_tier,
            group,
        } = self.advance_group(&album_id, ledger.open_records())?;
        let mut album = self.album(&album_id)?.clone();
        let next = album.current_epoch + 1;
        ledger.attest_epoch(
            album.admin_signer()?,
            AmkVersion(next),
            &write_tier.verifying_key(),
            true,
        );
        album.amks.insert(next, *amk.as_bytes());
        album.write_tier = Some(write_tier);
        album.group = group;
        album.current_epoch = next;
        album.epoch_opened_at = Some(Timestamp::now().as_second());
        let before = (
            self.albums.insert(album_id, album),
            self.authorities.insert(album_id, ledger.into()),
        );
        // The new AMK and write-tier key exist only once they are durable. Without the write the
        // workspace goes back to the epoch on disk, or it would seal assets no reopen can read.
        if let Err(error) = self.persist_albums() {
            tracing::error!(%error, epoch = next, "the keystore was not written; the album stays at its epoch");
            if let (Some(album), Some(authority)) = before {
                self.albums.insert(album_id, album);
                self.authorities.insert(album_id, authority);
            }
            return Err(error);
        }
        tracing::info!(epoch = next, "album epoch rotated and keystore persisted");
        Ok(next)
    }

    /// The album's authority, behind the [`AlbumAuthority`](capsule_core::crypto::authority::AlbumAuthority)
    /// seam. A [`NotFound`](LifecycleError::NotFound) rather than a panic: a backup-recovered
    /// album holds content keys with no attested authority, and asking it to verify must be a
    /// typed refusal, not an index-out-of-bounds.
    pub(super) fn authority(&self, album_id: &Uuid) -> Result<&Authority> {
        self.authorities
            .get(album_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("authority for album {album_id}")))
    }

    /// Snapshot the workspace's live album state as a [`AlbumStore`] — the single conversion
    /// between the in-memory maps and the sealed on-disk form, so the two can never drift.
    pub(super) fn album_store_snapshot(&self) -> Result<AlbumStore> {
        let mut store = AlbumStore::new();
        for (album_id, keys) in &self.albums {
            let refused = self.refused_capabilities.get(album_id);
            let authority = self
                .authorities
                .get(album_id)
                .map(PersistedAuthority::capture)
                .transpose()?
                .or_else(|| refused.and_then(|refused| refused.authority.clone()));
            let seed = |key: Option<&HybridSigningKey>, refused: Option<&Zeroizing<Vec<u8>>>| {
                key.map(|key| ByteBuf::from(key.to_seed_bytes().to_vec()))
                    .or_else(|| refused.map(|bytes| ByteBuf::from(bytes.to_vec())))
            };
            store.upsert(PersistedAlbum {
                album_id: *album_id,
                name: keys.name.clone(),
                amks: keys
                    .amks
                    .iter()
                    .map(|(epoch, amk)| (*album_id, *epoch, *amk))
                    .collect(),
                current_epoch: keys.current_epoch,
                epoch_opened_at: keys.epoch_opened_at,
                write_tier_seed64: seed(
                    keys.write_tier.as_ref(),
                    refused.and_then(|refused| refused.write_tier_seed.as_ref()),
                ),
                admin_seed64: seed(
                    keys.admin.as_ref(),
                    refused.and_then(|refused| refused.admin_seed.as_ref()),
                ),
                authority,
                group: keys
                    .group
                    .as_ref()
                    .map(|state| ByteBuf::from(state.to_vec())),
            });
        }
        Ok(store)
    }

    /// Seal and durably replace `{root}/.library/albums.cbor` from the live album maps. Called
    /// after every mutation of album key material.
    pub(super) fn persist_albums(&self) -> Result<()> {
        self.album_store_snapshot()?
            .save(&self.root, &self.account)?;
        self.note_albums();
        Ok(())
    }

    /// Replace the live album + authority maps with `store`'s contents.
    ///
    /// A per-album failure is a `warn` and a skip rather than a failed open: one album whose
    /// authority ledger no longer verifies (or whose MLS state this build cannot decode) must not
    /// make the whole library unopenable. The album's **content keys are restored regardless** —
    /// an unusable authority costs verification and new writes, never read access — so a warn here
    /// is a degraded album, not a lost one. The authority itself is kept as it was read, and every
    /// later [`album_store_snapshot`](Self::album_store_snapshot) carries it. A signing seed that
    /// does not decode is kept the same way, and the other seed stays in use. A ledger that verifies
    /// and is not the one this library has seen is refused like one that does not.
    ///
    /// `store` is on disk already: what it holds is remembered from here on.
    pub(super) fn apply_album_store(&mut self, store: &AlbumStore) {
        let mut albums = HashMap::new();
        let mut authorities = HashMap::new();
        let mut refused_capabilities = HashMap::new();
        let seen = self.seen_albums();
        for persisted in store.albums() {
            let album_id = persisted.album_id;
            let mut refused = RefusedCapabilities::default();
            let write_tier = usable_seed(
                album_id,
                "write-tier",
                persisted.write_tier_key(),
                persisted.write_tier_seed64.as_ref(),
                &mut refused.write_tier_seed,
            );
            let admin = usable_seed(
                album_id,
                "admin",
                persisted.admin_key(),
                persisted.admin_seed64.as_ref(),
                &mut refused.admin_seed,
            );
            if let Some(persisted_authority) = &persisted.authority {
                match persisted_authority.restore(
                    album_id,
                    &persisted.held_epochs(),
                    &self.device_signer,
                ) {
                    Ok(authority) => match seen.judge(&album_id, &authority) {
                        Ok(()) => {
                            authorities.insert(album_id, authority);
                        }
                        Err(why) => {
                            tracing::error!(%album_id, %why, "album store: the album's ledger is not the one this library has seen; it is kept as it is, and the album is readable but takes no write");
                            refused.rewound = matches!(why, LedgerRefused::Rewound { .. });
                            refused.authority = Some(persisted_authority.clone());
                        }
                    },
                    Err(e) => {
                        tracing::warn!(
                            album_id = %album_id,
                            error = %e,
                            "album store: authority could not be restored; it is kept as it is, and \
                             the album is readable but cannot verify or author writes"
                        );
                        refused.authority = Some(persisted_authority.clone());
                    }
                }
            }
            if refused.any() {
                refused_capabilities.insert(album_id, refused);
            }
            albums.insert(
                album_id,
                AlbumKeys {
                    album_id,
                    name: persisted.name.clone(),
                    amks: persisted
                        .amks
                        .iter()
                        .map(|(_, epoch, amk)| (*epoch, *amk))
                        .collect(),
                    write_tier,
                    admin,
                    current_epoch: persisted.current_epoch,
                    epoch_opened_at: persisted.epoch_opened_at,
                    group: persisted
                        .group
                        .as_ref()
                        .map(|state| Zeroizing::new(state.to_vec())),
                },
            );
        }
        tracing::info!(
            albums = albums.len(),
            authorities = authorities.len(),
            "album store: applied to the workspace"
        );
        self.albums = albums;
        self.authorities = authorities;
        self.refused_capabilities = refused_capabilities;
        self.note_albums();
    }

    pub(super) fn album(&self, album_id: &Uuid) -> Result<&AlbumKeys> {
        self.albums
            .get(album_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("album {album_id}")))
    }

    /// Re-derive the per-file key under a *specific* epoch's AMK for a known `nonce_prefix`
    /// (the value recorded in the manifest). Callers pass the epoch the asset was written
    /// under (`amk_version`), never assuming the album's current epoch — so an asset imported
    /// before a rotation still derives the key it was encrypted with. Because the fresh
    /// `nonce_prefix` is folded into the salt, this is the read/regenerate path; a *fresh*
    /// write goes through
    /// [`encrypt_asset_rekey`](capsule_core::crypto::encryption::encrypt_asset_rekey), which draws the
    /// nonce and derives together.
    pub(super) fn file_key(
        &self,
        album: &AlbumKeys,
        epoch: u32,
        file_id: &Uuid,
        nonce_prefix: &[u8],
    ) -> [u8; 32] {
        let amk = Amk::from_bytes(album.amks[&epoch]);
        amk.derive_file_key(file_id, nonce_prefix)
    }

    /// The file key of the **original** a manifest describes, honouring its `key_mode`.
    ///
    /// Resolves the epoch's AMK from `album` and recovers the key through
    /// [`recover_file_key`](capsule_core::crypto::encryption::recover_file_key): a `derived` original
    /// re-derives, a `wrapped` one — an adopted web-upload drop, whose key a guest chose and
    /// nobody can derive — unwraps `wrapped_file_key` under the epoch's AMK
    /// (`asset-keywrap/v1`). Every workspace reader of an original's key goes through here —
    /// verify, upload and share-link issue — so an adopted asset behaves exactly as an
    /// imported one does.
    pub(super) fn original_file_key(
        &self,
        album: &AlbumKeys,
        core: &capsule_core::crypto::provenance::ManifestCore,
    ) -> Result<[u8; 32]> {
        let epoch = core.file_key_epoch().0;
        let amk_bytes = album
            .amks
            .get(&epoch)
            .ok_or_else(|| LifecycleError::NotFound(format!("album epoch {epoch} key")))?;
        Ok(capsule_core::crypto::encryption::recover_file_key(
            &Amk::from_bytes(*amk_bytes),
            core,
        )?)
    }
}

// ── Album labels and name: the album's `AlbumDocV1` (owner: Organization — Labels) ──────────
//
// The record is persisted beside the album keystore as signed canonical CBOR — local plaintext,
// like every sidecar — and sealed under the album's current AMK whenever it leaves the device.
// An album that predates the record reads as one whose name no device wrote (the nil id, in the
// record's first version), so a name any device did write wins over it.

/// The stamp of a name an album held before it had an [`AlbumDocV1`].
const LEGACY_NAME_TS: &str = "1970-01-01T00:00:00Z";

pub(super) fn docs_dir(root: &Path, kind: &str) -> PathBuf {
    root.join(".library").join("docs").join(kind)
}

/// Where an album's signed label record lives in the library.
pub(super) fn album_doc_path(root: &Path, album_id: &Uuid) -> PathBuf {
    docs_dir(root, "albums").join(format!("{}.cbor", album_id.simple()))
}

/// Where a stack's signed label record lives in the library.
pub(super) fn stack_doc_path(root: &Path, stack_id: &Uuid) -> PathBuf {
    docs_dir(root, "stacks").join(format!("{}.cbor", stack_id.simple()))
}

/// Temp-then-rename, so a crash mid-write leaves the previous record intact. A record over the
/// bound [`read_doc_file`] reads under is refused, and the previous one stays.
pub(super) fn write_doc_file(path: &Path, bytes: &[u8]) -> Result<()> {
    check_plaintext_len(bytes)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| LifecycleError::Io(e.to_string()))?;
    }
    write_durable(path, bytes).map_err(|e| LifecycleError::Io(e.to_string()))
}

/// Read a record file, `None` when absent.
pub(super) fn read_doc_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match read_whole(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(LifecycleError::Io(e.to_string())),
    }
}

/// Where the versions of the record at `path` that this device has verified are remembered.
fn seen_path(path: &Path) -> PathBuf {
    path.with_extension("versions")
}

/// The versions of the record at `path` verified before. None while the record itself is absent:
/// a record that was lost is restored from any version, however old.
pub(super) fn seen_versions(path: &Path) -> Result<SeenVersions> {
    if !path.exists() {
        return Ok(SeenVersions::default());
    }
    let Some(bytes) = read_doc_file(&seen_path(path))? else {
        return Ok(SeenVersions::default());
    };
    Ok(cbor::from_slice(&bytes).unwrap_or_else(|error| {
        // It only tells a replay from an edit made apart, so without it the replay is merged.
        tracing::warn!(%error, path = %path.display(), "the list of verified versions does not decode; starting it again");
        SeenVersions::default()
    }))
}

/// Write a label record and remember its version. A list left by a record that was lost goes first:
/// it names versions newer than the one now restored, and those have to be taken again.
pub(super) fn write_record(path: &Path, bytes: &[u8], version: Hash32) -> Result<()> {
    let seen = seen_path(path);
    if !path.exists() && seen.exists() {
        tracing::info!(path = %path.display(), "a lost record is written again; its list of verified versions starts over");
        fs::remove_file(seen).map_err(|e| LifecycleError::Io(e.to_string()))?;
    }
    write_doc_file(path, bytes)?;
    remember_version(path, version)
}

/// Remember `version` of the record at `path` as verified. After the record is written, never
/// before: an interruption between the two merges the version once more, which changes nothing.
pub(super) fn remember_version(path: &Path, version: Hash32) -> Result<()> {
    let mut seen = seen_versions(path)?;
    if !seen.insert(version) {
        return Ok(());
    }
    let bytes = cbor::to_canonical_vec(&seen).map_err(|e| LifecycleError::Cbor(e.to_string()))?;
    write_doc_file(&seen_path(path), &bytes)
}

/// Remove every live add of `label` from `labels` (observed-remove), returning how many.
pub(super) fn remove_label(labels: &mut OrSet<String>, label: &str) -> usize {
    let targets: Vec<AddId> = labels
        .entries()
        .into_iter()
        .filter(|(_, el)| el == label)
        .map(|(id, _)| id)
        .collect();
    for id in &targets {
        labels
            .remove(*id)
            .expect("a live entry's add_id was observed");
    }
    targets.len()
}

impl Workspace {
    /// Issue an `add_id` for an add into `set`, a label set held in a document rather than a
    /// sidecar. The open-time counter reseed sweeps sidecars only, so the issued counter is
    /// floored at one past the highest this device ever wrote into `set` — never re-issuing an
    /// `add_id` the set already holds.
    pub(super) fn issue_add_id_for(&mut self, set: &OrSet<String>) -> AddId {
        let mut id = self.counter.issue();
        if let Some(max) = set.max_add_counter_for(&id.device)
            && id.counter <= max
        {
            id.counter = max + 1;
        }
        id
    }

    /// `album_id`'s label record: the persisted one, or — for an album that predates the
    /// record — one holding the keystore's name under the legacy stamp.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an album this workspace holds no keys for;
    /// [`LifecycleError::UnverifiedDocument`] when the persisted record does not verify.
    pub fn album_doc(&self, album_id: &Uuid) -> Result<AlbumDocV1> {
        let album = self.album(album_id)?;
        if let Some(bytes) = read_doc_file(&album_doc_path(&self.root, album_id))? {
            let mut doc = AlbumDocV1::from_canonical_slice(&bytes, ALBUM_DOC_SCHEMA_V1)?;
            if doc.album_id != *album_id {
                return Err(LifecycleError::UnverifiedDocument(*album_id));
            }
            if !doc.verify(&self.directory) {
                let author = doc.signed_by;
                if !self.is_former_self(author.as_ref())
                    || !doc.verify(&self.former_directory(author.as_ref()))
                {
                    return Err(LifecycleError::UnverifiedDocument(*album_id));
                }
                tracing::debug!(%album_id, "album label record predates the account id; signed again");
                doc.sign(self.author(), self.device_signer.as_ref())?;
            }
            return Ok(doc);
        }
        let mut doc = AlbumDocV1::new(*album_id);
        doc.name.set(
            album.name.clone(),
            Stamp::new(doc.version, LEGACY_NAME_TS, Uuid::nil()),
        );
        doc.sign(self.author(), self.device_signer.as_ref())?;
        Ok(doc)
    }

    /// Sign and persist `doc`, and make the keystore's name follow the record's.
    fn store_album_doc(&mut self, mut doc: AlbumDocV1) -> Result<()> {
        if !doc.verify(&self.directory) {
            doc.sign(self.author(), self.device_signer.as_ref())?;
        }
        let path = album_doc_path(&self.root, &doc.album_id);
        write_record(&path, &doc.to_canonical_vec(), doc.version_hash())?;
        if let Some(name) = doc.current_name() {
            let album = self
                .albums
                .get_mut(&doc.album_id)
                .ok_or_else(|| LifecycleError::NotFound(format!("album {}", doc.album_id)))?;
            if album.name != name {
                album.name = name.to_string();
                self.persist_albums()?;
            }
        }
        tracing::debug!(
            album_id = %doc.album_id,
            labels = doc.labels.value().len(),
            "album label record persisted"
        );
        self.follow_record(|asset| asset.album_id == doc.album_id);
        Ok(())
    }

    /// Rename an album: a stamped write to its record's name register, so concurrent renames
    /// on two devices converge by the register order. The name follows the label rule.
    #[tracing::instrument(skip(self, name), fields(album_id = %album_id))]
    pub fn rename_album(&mut self, album_id: Uuid, name: &str) -> Result<()> {
        let name = normalize_label(name)?;
        let mut doc = self.album_doc(&album_id)?;
        doc.revise()?;
        doc.name.set(name, self.document_stamp(doc.version));
        doc.unsign();
        self.store_album_doc(doc)?;
        tracing::info!("album renamed");
        Ok(())
    }

    /// Add a label to an album.
    #[tracing::instrument(skip(self, label), fields(album_id = %album_id))]
    pub fn add_album_label(&mut self, album_id: Uuid, label: &str) -> Result<()> {
        let label = normalize_label(label)?;
        let mut doc = self.album_doc(&album_id)?;
        doc.revise()?;
        let add_id = self.issue_add_id_for(&doc.labels);
        doc.labels.add(label, add_id);
        self.store_album_doc(doc)
    }

    /// Remove a label from an album: every add of it this device has observed. Returns how
    /// many adds were removed (0 when the album does not carry the label).
    #[tracing::instrument(skip(self, label), fields(album_id = %album_id))]
    pub fn remove_album_label(&mut self, album_id: Uuid, label: &str) -> Result<usize> {
        let label = normalize_label(label)?;
        let mut doc = self.album_doc(&album_id)?;
        doc.revise()?;
        let removed = remove_label(&mut doc.labels, &label);
        if removed > 0 {
            self.store_album_doc(doc)?;
        }
        Ok(removed)
    }

    /// The album's current labels.
    pub fn album_labels(&self, album_id: &Uuid) -> Result<BTreeSet<String>> {
        Ok(self.album_doc(album_id)?.labels.value())
    }

    /// Seal the album's record under its current-epoch AMK — the bytes that travel to the
    /// album's other members and into a backup.
    pub fn seal_album_doc(&self, album_id: &Uuid) -> Result<Vec<u8>> {
        let album = self.album(album_id)?;
        let amk = Amk::from_bytes(album.amks[&album.current_epoch]);
        Ok(self
            .album_doc(album_id)?
            .seal(&amk, AmkVersion(album.current_epoch))?)
    }

    /// Open a sealed record another device of this account sent for `album_id`, verify it under
    /// the device it names in this account's directory, and merge it into the local one. Every epoch this workspace
    /// holds is tried, newest first, since the sender may be an epoch ahead or behind. A version
    /// this device verified before, and has since replaced, is refused as [`Merged::Stale`].
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Document`] when no held AMK opens it or it does not decode;
    /// [`LifecycleError::UnverifiedDocument`] when it does not verify. Nothing is merged.
    #[tracing::instrument(skip(self, wire), fields(album_id = %album_id))]
    pub fn apply_remote_album_doc(&mut self, album_id: Uuid, wire: &[u8]) -> Result<Merged> {
        let album = self.album(&album_id)?;
        let mut last_err = None;
        let mut opened = None;
        for amk in album.amks.values().rev() {
            match AlbumDocV1::open_sealed(
                wire,
                &Amk::from_bytes(*amk),
                &album_id,
                ALBUM_DOC_SCHEMA_V1,
            ) {
                Ok(doc) => {
                    opened = Some(doc);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let remote = match (opened, last_err) {
            (Some(doc), _) => doc,
            (None, Some(e)) => return Err(e.into()),
            (None, None) => return Err(LifecycleError::NotFound(format!("album {album_id} keys"))),
        };
        if !remote.verify(&self.directory) {
            tracing::warn!("remote album label record does not verify; refused");
            return Err(LifecycleError::UnverifiedDocument(album_id));
        }
        self.merge_album_doc(&remote)
    }

    /// Merge an already-trusted record into the local one and persist the result.
    pub(super) fn merge_album_doc(&mut self, remote: &AlbumDocV1) -> Result<Merged> {
        let path = album_doc_path(&self.root, &remote.album_id);
        let mut doc = self.album_doc(&remote.album_id)?;
        let merged = doc.merge(remote, &seen_versions(&path)?)?;
        if matches!(merged, Merged::Adopted | Merged::Combined) {
            self.store_album_doc(doc)?;
        }
        remember_version(&path, remote.version_hash())?;
        tracing::info!(
            album_id = %remote.album_id,
            version = remote.version,
            ?merged,
            "album label record merged"
        );
        Ok(merged)
    }
}

#[cfg(test)]
mod tests;
