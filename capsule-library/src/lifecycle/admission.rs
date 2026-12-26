//! What this workspace admits to an album's epochs (SSoT: [Closing an Epoch]): the records it
//! gathers before it closes one, and the ones that come after.
//!
//! [Closing an Epoch]: https://docs/design/cryptography/write-authorization/#closing-an-epoch

use std::collections::{BTreeMap, BTreeSet};

use capsule_core::crypto::authority::{Admission, AdmissionCore, AlbumAuthority as _, Authority};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::{AmkVersion, DeviceDirectory};
use capsule_core::crypto::provenance::{
    AssetManifest, ProvenanceChain, ProvenanceRecord, sealing_manifest,
};
use capsule_core::crypto::verify_asset::{
    PendingReason, RejectReason, VerifyOutcome, verify_asset_hashed,
};
use uuid::Uuid;

use super::{AssetState, QuarantineReason, RemoteHead, Result, SyncApplyOutcome, Workspace};

/// The records on the account's feed that this library does not hold, which closing an epoch must
/// admit all the same. Whoever closes one reads the feed to its head first, and gives the chain of
/// each such asset to [`Workspace::note_feed_chain`].
///
/// The default value says that the feed holds nothing this library lacks.
#[derive(Clone, Debug, Default)]
pub struct FeedRecords {
    /// The records that verified, by asset.
    verified: BTreeMap<Uuid, FeedChain>,
    /// The album of each asset with a record that may be an honest one and could not be verified.
    unsettled: BTreeMap<Uuid, Uuid>,
    /// The assets the server purged.
    purged: BTreeSet<Uuid>,
}

#[derive(Clone, Debug)]
struct FeedChain {
    album_id: Uuid,
    /// Each record's epoch and statement hash.
    records: BTreeSet<(AmkVersion, Hash32)>,
}

impl FeedRecords {
    /// Note that a record of `asset_id` could not be read. Its album stays at its epoch, unless
    /// the chain is noted later on.
    pub fn unsettle(&mut self, album_id: Uuid, asset_id: Uuid) {
        self.unsettled.insert(asset_id, album_id);
    }

    /// Note that the server purged `asset_id`, so there is nothing left to admit.
    pub fn purged(&mut self, asset_id: &Uuid) {
        self.unsettled.remove(asset_id);
        self.purged.insert(*asset_id);
    }

    /// Whether the feed says all there is to know of `asset_id`: its chain verified, or the server
    /// purged the asset.
    pub(super) fn settles(&self, asset_id: &Uuid) -> bool {
        self.verified.contains_key(asset_id) || self.purged.contains(asset_id)
    }

    /// How many assets of `album_id` are not settled.
    pub(super) fn unsettled_of(&self, album_id: &Uuid) -> usize {
        self.unsettled.values().filter(|id| *id == album_id).count()
    }
}

/// What came of admitting the late records of one entry of the feed
/// ([`Workspace::admit_late_records`]).
#[derive(Clone, Debug, PartialEq)]
pub enum LateAdmission {
    /// This many records were admitted.
    Admitted(usize),
    /// No record of the chain is late.
    NothingLate,
    /// A record or the metadata does not verify for another reason, so nothing was admitted.
    Refused(SyncApplyOutcome),
}

/// What closing an epoch does about one record of the feed.
enum Closing {
    /// It is admitted.
    Admits(Box<ProvenanceRecord>),
    /// It is left out, and the records after it are judged on their own.
    LeavesOut(Box<ProvenanceRecord>),
    /// It is refused, and so is all that hangs from it.
    Refuses,
    /// It may verify later, so the epoch stays open.
    WaitsFor,
}

impl Workspace {
    /// `verify_asset` against the album's authority, for a record this device may admit.
    ///
    /// A late record of the account's own is accepted when a live device of `directory` made it:
    /// the account may write, so it is this device's to admit, and
    /// [`admit_if_late`](Self::admit_if_late) does so once the asset is held. Anybody else's waits
    /// for [`admit_late_records`](Self::admit_late_records).
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`](super::LifecycleError::NotFound) when the album has no authority here.
    pub(super) fn judge_record(
        &self,
        album_id: &Uuid,
        manifest: &AssetManifest,
        ciphertext_hash: &Hash32,
        directory: &DeviceDirectory,
        local_chain_head: Option<Hash32>,
    ) -> Result<VerifyOutcome> {
        Ok(judge_under(
            self.authority(album_id)?,
            manifest,
            ciphertext_hash,
            directory,
            local_chain_head,
        ))
    }

    /// Verify `records`, the chain of `asset_id` on the account's feed in `album_id` from its
    /// create on, and note in `feed` what closing the album's epoch has to do about each.
    ///
    /// One that may verify later leaves the album unsettled: it is of a later schema or epoch, or a
    /// device of this account that this one has not heard of made it. One that never verifies ends
    /// the reading, for what follows hangs from it. A late one that waits for the user is left out,
    /// and so is one of another account whose devices this one does not know: the closing cannot
    /// vouch for it, and it is held when it is read.
    ///
    /// # Errors
    ///
    /// The failure of this workspace that stopped the check.
    pub fn note_feed_chain(
        &self,
        feed: &mut FeedRecords,
        album_id: Uuid,
        asset_id: Uuid,
        records: &[Vec<u8>],
    ) -> Result<()> {
        feed.unsettled.remove(&asset_id);
        let mut admitted = BTreeSet::new();
        let mut head = None;
        for (position, bytes) in records.iter().enumerate() {
            let record = match self.closing_takes(album_id, bytes, head)? {
                Closing::Admits(record) if record.asset_id == asset_id => {
                    let manifest = &record.manifest;
                    admitted.insert((manifest.core.amk_version, manifest.statement_hash()));
                    record
                }
                Closing::LeavesOut(record) if record.asset_id == asset_id => record,
                Closing::Admits(record) | Closing::LeavesOut(record) => {
                    tracing::warn!(%album_id, %asset_id, position, found = %record.asset_id, "a feed entry holds a record of another asset; it is not admitted");
                    break;
                }
                Closing::Refuses => break,
                Closing::WaitsFor => {
                    feed.unsettle(album_id, asset_id);
                    break;
                }
            };
            head = Some(record.record_hash());
        }
        if !admitted.is_empty() {
            let chain = feed.verified.entry(asset_id).or_insert(FeedChain {
                album_id,
                records: BTreeSet::new(),
            });
            chain.records.append(&mut admitted);
        }
        Ok(())
    }

    /// What closing the epoch of `album_id` does about the record `bytes` on `head`.
    fn closing_takes(&self, album_id: Uuid, bytes: &[u8], head: Option<Hash32>) -> Result<Closing> {
        use QuarantineReason::{Rejected, UnknownAlbum};
        let outcome = match self.check_record(album_id, bytes, None, head)? {
            Ok(record) => return Ok(Closing::Admits(Box::new(record))),
            Err(outcome) => outcome,
        };
        let decoded = || ProvenanceRecord::decode(bytes).map(Box::new);
        match &outcome {
            SyncApplyOutcome::Pending(PendingReason::NotAdmitted) => {
                tracing::info!(%album_id, "a record came after its epoch closed and waits for the user");
                Ok(decoded().map_or(Closing::Refuses, Closing::LeavesOut))
            }
            SyncApplyOutcome::Quarantined(Rejected(RejectReason::UnknownDevice)) => match decoded()
            {
                Ok(record) => self.closing_takes_foreign(album_id, record, head),
                Err(_) => Ok(Closing::Refuses),
            },
            SyncApplyOutcome::Pending(_)
            | SyncApplyOutcome::Quarantined(
                UnknownAlbum(_)
                | QuarantineReason::NewerVersion(_)
                | Rejected(RejectReason::WrongEpoch | RejectReason::UntrustedAuthority),
            ) => {
                tracing::warn!(%album_id, ?outcome, "a record on the feed does not verify yet");
                Ok(Closing::WaitsFor)
            }
            _ => {
                tracing::warn!(%album_id, ?outcome, "a record on the feed is refused; closing the epoch leaves it out");
                Ok(Closing::Refuses)
            }
        }
    }

    /// [`closing_takes`](Self::closing_takes) of a record whose signer the account's own directory
    /// does not list under the account's id.
    fn closing_takes_foreign(
        &self,
        album_id: Uuid,
        record: Box<ProvenanceRecord>,
        head: Option<Hash32>,
    ) -> Result<Closing> {
        let core = &record.manifest.core;
        let (user, device) = (core.created_by_user, core.created_by_device);
        let authority = self.authority(&album_id)?;
        let verdict = if user == self.account.user_id {
            tracing::warn!(%album_id, asset_id = %core.file_id, %device, "a device of this account that is not in its list made a record; the epoch stays open");
            return Ok(Closing::WaitsFor);
        } else if self.directory.device(&device).is_some() {
            // The account's own device, before the library took the id the account has now.
            let mut former = self.directory.clone();
            former.core.user_id = user;
            judge_under(
                authority,
                &record.manifest,
                &core.ciphertext_hash,
                &former,
                head,
            )
        } else {
            let known = match (self.author_directory(&user), self.author_ended(&user)) {
                (Ok(directory), Ok(false)) => directory,
                (known, _) => {
                    tracing::warn!(%album_id, asset_id = %core.file_id, %user, error = known.err().map(|error| error.to_string()), "another account made a record and its devices are not known here; closing the epoch leaves it out");
                    return Ok(Closing::LeavesOut(record));
                }
            };
            // Not `judge_under`, which takes a late record: only the account's own are its to admit.
            verify_asset_hashed(
                &record.manifest,
                &core.ciphertext_hash,
                &known,
                authority,
                head,
            )
        };
        tracing::debug!(%album_id, asset_id = %core.file_id, %user, ?verdict, "a record signed under another account id was judged for the closing");
        Ok(match verdict {
            VerifyOutcome::Accept => Closing::Admits(record),
            VerifyOutcome::Pending(PendingReason::AmkNotYetLocal) => Closing::WaitsFor,
            VerifyOutcome::Pending(_)
            | VerifyOutcome::TerminalReject(RejectReason::UnknownDevice) => {
                Closing::LeavesOut(record)
            }
            VerifyOutcome::TerminalReject(_) => Closing::Refuses,
        })
    }

    /// Every record that closing the album's current epoch has to admit: those of the epoch that
    /// this library holds or keeps the chain of after a purge, and what `feed` adds. A late record
    /// of the account's own is admitted with them, whether it is held or verified from the feed.
    pub(super) fn records_to_close(
        &self,
        album_id: &Uuid,
        feed: &FeedRecords,
    ) -> Result<Vec<(Uuid, Hash32)>> {
        let authority = self.authority(album_id)?;
        let ceiling = authority.epoch_ceiling();
        let on_feed = feed
            .verified
            .iter()
            .filter(|(_, chain)| chain.album_id == *album_id)
            .flat_map(|(asset_id, chain)| chain.records.iter().map(move |held| (asset_id, held)))
            .filter(|(asset_id, (epoch, hash))| {
                matches!(
                    authority.admission(*epoch, asset_id, hash),
                    Admission::Open | Admission::Late
                )
            })
            .map(|(asset_id, (_, hash))| (*asset_id, *hash));
        let records: Vec<_> = on_feed
            .chain(self.records_held(*album_id, ceiling))
            .chain(self.own_late_records(*album_id))
            .collect();
        tracing::debug!(%album_id, epoch = ceiling.0, records = records.len(), "records gathered for the epoch's closing");
        Ok(records)
    }

    /// Every record of `album_id` signed under `epoch` that this library holds, or keeps after a
    /// purge.
    pub(super) fn records_held(
        &self,
        album_id: Uuid,
        epoch: AmkVersion,
    ) -> impl Iterator<Item = (Uuid, Hash32)> + '_ {
        self.manifests_of(album_id)
            .filter(move |manifest| manifest.core.amk_version == epoch)
            .map(|manifest| (manifest.core.file_id, manifest.statement_hash()))
    }

    /// The signed statement of every record of `album_id` that this library holds, or keeps after
    /// a purge.
    fn manifests_of(&self, album_id: Uuid) -> impl Iterator<Item = &AssetManifest> + '_ {
        self.assets
            .values()
            .map(|asset| &asset.chain)
            .chain(self.purged.values())
            .flat_map(ProvenanceChain::records)
            .map(|record| &record.manifest)
            .filter(move |manifest| manifest.core.album_id == album_id)
    }

    /// The late records of `album_id` that a live device of the account made and this library
    /// holds, or keeps after a purge.
    fn own_late_records(&self, album_id: Uuid) -> Vec<(Uuid, Hash32)> {
        let Ok(authority) = self.authority(&album_id) else {
            return Vec::new();
        };
        self.manifests_of(album_id)
            .filter(|manifest| self.is_own_late(authority, manifest))
            .map(|manifest| (manifest.core.file_id, manifest.statement_hash()))
            .collect()
    }

    /// Whether `manifest` is late and a live device of the account made it.
    fn is_own_late(&self, authority: &Authority, manifest: &AssetManifest) -> bool {
        is_own_and_live(&manifest.core.created_by_device, &self.directory)
            && is_late(authority, manifest)
    }

    /// Admit the late records of the account's own in `album_id` that this library holds. One is
    /// late here without having arrived late when its epoch was closed over creates alone, or when
    /// this device could not write to the album as it took the record.
    pub(super) fn admit_held_records(&mut self, album_id: &Uuid) -> Result<()> {
        let late = self.own_late_records(*album_id);
        self.admit_own(*album_id, late)
    }

    /// [`admit_held_records`](Self::admit_held_records) of every album.
    pub(super) fn admit_all_held(&mut self) -> Result<()> {
        let mut albums: Vec<Uuid> = self.authorities.keys().copied().collect();
        albums.sort_unstable();
        albums
            .iter()
            .try_for_each(|album_id| self.admit_held_records(album_id))
    }

    /// The records of `asset`'s chain that came after their epoch closed and nothing admitted.
    pub(super) fn late_of<'a>(
        &'a self,
        asset: &'a AssetState,
    ) -> impl Iterator<Item = &'a AssetManifest> {
        let authority = self.authority(&asset.album_id).ok();
        asset
            .chain
            .records()
            .iter()
            .map(|record| &record.manifest)
            .filter(move |manifest| authority.is_some_and(|authority| is_late(authority, manifest)))
    }

    /// Admit the records of an asset this workspace now holds that came after their epoch closed,
    /// when a live device of the account made them. Any other stays late until the user admits it.
    /// So does one this device cannot sign for: it is held here all the same, and a device that may
    /// write admits it.
    pub(super) fn admit_if_late(&mut self, asset_id: &Uuid) -> Result<()> {
        let Some(asset) = self.assets.get(asset_id) else {
            return Ok(());
        };
        let album_id = asset.album_id;
        let late = self
            .late_of(asset)
            .filter(|manifest| is_own_and_live(&manifest.core.created_by_device, &self.directory))
            .map(|manifest| (*asset_id, manifest.statement_hash()))
            .collect();
        self.admit_own(album_id, late)
    }

    /// Admit `late` records of the account's own, where this device may write to the album.
    fn admit_own(&mut self, album_id: Uuid, late: Vec<(Uuid, Hash32)>) -> Result<()> {
        if late.is_empty() {
            return Ok(());
        }
        if self.album(&album_id)?.write_tier_signer().is_err() {
            tracing::info!(%album_id, records = late.len(), "late records are held and not admitted: this device cannot write to the album");
            return Ok(());
        }
        self.admit(album_id, late)
    }

    /// Admit every record of an entry of the feed that came after its epoch closed, by the user's
    /// decision: those of a device that was revoked since, or of another account. `history` is the
    /// chain before the entry, oldest first. Every record must verify in every other respect, and
    /// the live metadata must open here. The asset can then be applied as any other.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::AlbumReadOnly`](super::LifecycleError::AlbumReadOnly) when this device holds no write key of the album, and the
    /// failure that stopped the check, the signature or the write of the keystore.
    #[tracing::instrument(skip_all, fields(album_id = %entry.album_id, records = history.len() + 1))]
    pub fn admit_late_records(
        &mut self,
        entry: RemoteHead<'_>,
        history: &[Vec<u8>],
    ) -> Result<LateAdmission> {
        let malformed = |why: String| {
            tracing::warn!(why, "nothing of the entry is admitted");
            Ok(LateAdmission::Refused(SyncApplyOutcome::Quarantined(
                QuarantineReason::MalformedManifest(why),
            )))
        };
        let mut records: Vec<ProvenanceRecord> = Vec::with_capacity(history.len() + 1);
        let mut late = Vec::new();
        for (position, bytes) in history
            .iter()
            .map(Vec::as_slice)
            .chain([entry.manifest_cbor])
            .enumerate()
        {
            let original = (position == history.len()).then_some(entry.original_ciphertext_hash);
            let head = records.last().map(ProvenanceRecord::record_hash);
            let record = match self.check_record(entry.album_id, bytes, original, head)? {
                Ok(record) => record,
                Err(outcome @ SyncApplyOutcome::Pending(PendingReason::NotAdmitted)) => {
                    let Ok(record) = ProvenanceRecord::decode(bytes) else {
                        return Ok(LateAdmission::Refused(outcome));
                    };
                    late.push((record.asset_id, record.manifest.statement_hash()));
                    record
                }
                Err(outcome) => return Ok(LateAdmission::Refused(outcome)),
            };
            if records
                .first()
                .is_some_and(|first| first.asset_id != record.asset_id)
            {
                return malformed("the chain holds records of two assets".to_owned());
            }
            records.push(record);
        }
        if late.is_empty() {
            return Ok(LateAdmission::NothingLate);
        }
        let chain = match ProvenanceChain::of(records) {
            Ok(chain) => chain,
            Err(error) => return malformed(format!("the records are no chain: {error}")),
        };
        let Some(sealing) = sealing_manifest(chain.records()) else {
            return malformed("no record of the chain binds a metadata blob".to_owned());
        };
        if let Err(outcome) = self.open_sidecar(&entry.album_id, sealing, entry.metadata_blob)? {
            return Ok(LateAdmission::Refused(outcome));
        }
        let admitted = late.len();
        self.admit(entry.album_id, late)?;
        Ok(LateAdmission::Admitted(admitted))
    }

    /// Sign the admission of each of `late`, and take them in one write of the keystore.
    pub(super) fn admit(&mut self, album_id: Uuid, late: Vec<(Uuid, Hash32)>) -> Result<()> {
        let amk_version = self.authority(&album_id)?.epoch_ceiling().0;
        let write_key = self.album(&album_id)?.write_tier_signer()?;
        let admissions = late
            .into_iter()
            .map(|(asset_id, statement_hash)| {
                let core = AdmissionCore {
                    album_id,
                    asset_id,
                    statement_hash,
                    amk_version,
                    user_id: self.account.user_id,
                    device_id: self.account.device.device_id,
                };
                Ok(core.sign(write_key, self.device_signer.as_ref())?)
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(authority) = self.authorities.get_mut(&album_id) {
            for admission in &admissions {
                authority.admit(admission, &self.directory)?;
            }
        }
        self.persist_albums()
    }

    /// Take the records of `before`, the chain `asset_id` had, that this device made again since
    /// back out of what the open epoch admitted. No other device ever has them, so none could tell
    /// what the closing is over.
    pub(super) fn withdraw_replaced(
        &mut self,
        asset_id: &Uuid,
        before: &[ProvenanceRecord],
    ) -> Result<()> {
        let Some(asset) = self.assets.get(asset_id) else {
            return Ok(());
        };
        let album_id = asset.album_id;
        let kept: BTreeSet<Hash32> = asset
            .chain
            .records()
            .iter()
            .map(|record| record.manifest.statement_hash())
            .collect();
        let Some(authority) = self.authorities.get_mut(&album_id) else {
            return Ok(());
        };
        let gone: Vec<Hash32> = before
            .iter()
            .map(|record| record.manifest.statement_hash())
            .filter(|hash| {
                !kept.contains(hash) && authority.open_records().contains(asset_id, hash)
            })
            .collect();
        if gone.is_empty() {
            return Ok(());
        }
        for hash in &gone {
            authority.withdraw_admitted(*asset_id, *hash);
        }
        tracing::debug!(%asset_id, records = gone.len(), "admitted records made again since are withdrawn");
        self.persist_albums()
    }

    /// Whether the album admits the whole chain of `asset`: false while a record came after its
    /// epoch closed and nothing admitted it. Until then another member may not see the asset as it
    /// stands, so a local original is kept. A record that an admitted checkpoint stands for is not
    /// asked about: whoever reads the chain is given the checkpoint.
    pub(super) fn chain_is_admitted(&self, asset: &AssetState) -> bool {
        let Ok(authority) = self.authority(&asset.album_id) else {
            return false;
        };
        let mut replaced = BTreeSet::new();
        asset.chain.records().iter().rev().all(|record| {
            if replaced.contains(&record.record_hash()) {
                return true;
            }
            if is_late(authority, &record.manifest) {
                return false;
            }
            if let Some(checkpoint) = &record.manifest.core.checkpoint {
                replaced.extend(checkpoint.replaced.iter().copied());
            }
            true
        })
    }
}

/// Whether `manifest` came after its epoch closed and nothing admitted it.
fn is_late(authority: &Authority, manifest: &AssetManifest) -> bool {
    let core = &manifest.core;
    // Asked first, because it costs no hash: nothing under the current epoch is late.
    core.amk_version < authority.epoch_ceiling()
        && authority.admission(core.amk_version, &core.file_id, &manifest.statement_hash())
            == Admission::Late
}

/// As [`Workspace::judge_record`], against an `authority` this workspace need not hold yet.
pub(super) fn judge_under(
    authority: &Authority,
    manifest: &AssetManifest,
    ciphertext_hash: &Hash32,
    directory: &DeviceDirectory,
    local_chain_head: Option<Hash32>,
) -> VerifyOutcome {
    let outcome = verify_asset_hashed(
        manifest,
        ciphertext_hash,
        directory,
        authority,
        local_chain_head,
    );
    if outcome != VerifyOutcome::Pending(PendingReason::NotAdmitted)
        || !is_own_and_live(&manifest.core.created_by_device, directory)
    {
        return outcome;
    }
    // Everything but the content key was checked before the record was found late.
    if authority.has_amk(manifest.core.amk_version) {
        VerifyOutcome::Accept
    } else {
        VerifyOutcome::Pending(PendingReason::AmkNotYetLocal)
    }
}

/// Whether `device_id` is a device of `directory` that is not revoked.
pub(super) fn is_own_and_live(device_id: &Uuid, directory: &DeviceDirectory) -> bool {
    directory
        .device(device_id)
        .is_some_and(|device| device.revoked_at.is_none())
}

#[cfg(test)]
pub(super) mod tests;
