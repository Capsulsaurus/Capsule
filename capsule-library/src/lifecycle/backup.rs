//! The portable backup artifact round-trip — the only `lifecycle` file that reaches
//! [`capsule_core::backup`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Seek};
use std::path::Path;
use std::sync::Arc;

use capsule_core::backup::{
    self, BackupArtifact, BackupAsset, BackupDoc, BackupDocKind, BackupInput,
    VerifyOutcome as RecoveryVerdict,
};
use capsule_core::content_type::extension_for;
use capsule_core::crypto::authority::{AlbumAuthority as _, Authority};
use capsule_core::crypto::encryption::{blob_ciphertext_hash, blob_nonce, open_blob};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::albumstore::{AlbumStore, AmkRow, PersistedAuthority};
use capsule_core::crypto::keys::{Amk, AmkVersion, DeviceDirectory, HybridVerifyingKey, Signer};
#[cfg(any(test, feature = "test-support"))]
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::primitives::{CRYPTO_SUITE_ID, DeviceTier};
use capsule_core::crypto::provenance::{ProvenanceChain, ProvenanceRecord, sealing_manifest};
use capsule_core::crypto::pwkdf::WrappedSecret;
use capsule_core::crypto::verify_asset::{PendingReason, VerifyOutcome};
use capsule_core::domain::CaptureTime;
use capsule_core::metadata::crdt::Lww;
use capsule_core::sidecar::library_version::CURRENT_LIBRARY_VERSION;
use capsule_core::sidecar::shape::newer_schema;
use capsule_core::sidecar::sidecar_v1::{SIDECAR_SCHEMA_V1, SidecarV1};
use capsule_core::sidecar::{ALBUM_DOC_SCHEMA_V1, AlbumDocV1, STACK_DOC_SCHEMA_V1, StackDocV1};
use jiff::Timestamp;
use uuid::Uuid;

use super::admission::judge_under;
use super::album::{read_doc_file, stack_doc_path};
use super::import::{OriginalOwner, OriginalToWrite, StagedOriginal, hash_file};
use super::sync_apply::signed_with_its_record;
use super::{
    AssetState, LifecycleError, Result, SealedMetadata, StackPlacement, Workspace, now_rfc3339,
};
use crate::album_store::AlbumStoreFile;
use crate::bounded::read_whole;
use crate::library::media_name::Record;

/// Display name given to an album that arrives only as escrowed keys in a backup artifact. An
/// artifact that carries the album's label record replaces it with the album's own name once
/// that record is merged; only an artifact exported before the records existed leaves it.
const RECOVERED_ALBUM_NAME: &str = "Recovered album";

/// What [`Workspace::import_backup`] did, or what [`Workspace::check_backup`] says it would do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackupImport {
    /// Assets the artifact carries.
    pub carried: usize,
    /// Assets written into the library, those without their metadata included.
    pub added: usize,
    /// Assets written into the library without their metadata: [`RestoreVerdict::AddedBare`].
    pub stand_ins: usize,
    /// Assets the library already holds as the artifact has them.
    pub held: usize,
    /// Assets the library holds with another history, or purged. They were left as they are.
    pub differing: usize,
    /// Assets the artifact carried that were not written, and why. Nothing of them was.
    pub refused: Vec<RefusedAsset>,
    /// Every asset the artifact carries, once each and in its order, with what became of it. The
    /// counts above are counts of these.
    pub verdicts: Vec<(Uuid, RestoreVerdict)>,
    /// The device that exported the artifact, when the account's directory lists it as revoked.
    /// The import is not refused for it: every asset was judged on its own.
    pub revoked_exporter: Option<Uuid>,
}

impl BackupImport {
    /// Take `verdict` on `asset_id` into the report.
    fn note(&mut self, asset_id: Uuid, verdict: RestoreVerdict) {
        self.carried += 1;
        match &verdict {
            RestoreVerdict::Added => self.added += 1,
            RestoreVerdict::AddedBare { reason } => {
                tracing::warn!(%asset_id, reason, "backup: an asset comes without its metadata");
                self.added += 1;
                self.stand_ins += 1;
            }
            RestoreVerdict::Held => self.held += 1,
            RestoreVerdict::SetAside(why) => {
                tracing::info!(%asset_id, ?why, "backup: an asset is set aside");
                self.differing += 1;
            }
            RestoreVerdict::Refused { reason } => {
                tracing::warn!(%asset_id, reason, "backup: an asset is refused");
                self.refused.push(RefusedAsset {
                    asset_id,
                    reason: reason.clone(),
                });
            }
        }
        self.verdicts.push((asset_id, verdict));
    }
}

/// What a restore does with one asset an artifact carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreVerdict {
    /// Written, with its metadata.
    Added,
    /// Written, and its original with it. Its metadata could not be taken over, so a stand-in made
    /// from its signed history is in its place.
    AddedBare {
        /// English detail: what the sealed metadata failed.
        reason: String,
    },
    /// The library holds it as the artifact has it.
    Held,
    /// The library knows it with another history, which stays as it is.
    SetAside(SetAside),
    /// Not written: its original does not open, its history does not verify, or a newer version of
    /// Capsule wrote something of it that this one cannot read. Only the last leaves the copy in the
    /// artifact sound.
    Refused {
        /// English detail.
        reason: String,
    },
}

/// How the history a library has of an asset differs from the one an artifact carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetAside {
    /// The library went on from the version the artifact has.
    Older,
    /// The artifact goes on from the version the library has.
    Newer,
    /// Each has a change the other does not.
    Divergent,
    /// The library purged the asset.
    Purged,
}

/// One asset a backup carried and the import refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedAsset {
    /// The asset.
    pub asset_id: Uuid,
    /// English detail: what did not decrypt, which record did not verify and why, or what a newer
    /// version of Capsule wrote.
    pub reason: String,
}

/// The assets a peer's delta artifact is cut from ([`Workspace::peer_export`]).
#[derive(Debug, Clone)]
pub struct PeerExport {
    /// Every managed asset, as a backup artifact carries it.
    pub assets: Vec<BackupAsset>,
    /// The AMK of each `(album, epoch)` an asset is sealed under.
    pub amks: BTreeMap<(Uuid, u32), [u8; 32]>,
}

impl Workspace {
    /// Wrap this account's master key under `recovery_secret` into the escrow blob a client
    /// stores server-side (`PUT /backup/escrow`; driven from the SDK by
    /// `capsule_sdk::recovery`).
    ///
    /// The master key **never leaves this workspace**: the raw bytes are handed straight to
    /// [`backup::escrow_master_key`] and what comes back out is the passphrase-wrapped blob.
    /// That is the whole reason this verb lives here rather than a `master_key_bytes()`
    /// accessor — an FFI surface that could read the master key would be a far larger hazard
    /// than one that can only mint an escrow of it.
    ///
    /// `recovery_secret` is the ≥128-bit secret shown to the user exactly once
    /// (`capsule_sdk::recovery::MintedSecret`); `tier` selects the Argon2id cost, which is
    /// recorded in the blob so any device can unwrap it.
    #[tracing::instrument(skip_all, fields(?tier))]
    pub fn escrow_master_key(
        &self,
        recovery_secret: &[u8],
        tier: DeviceTier,
    ) -> Result<WrappedSecret> {
        let blob =
            backup::escrow_master_key(self.account.master.as_bytes(), recovery_secret, tier)?;
        tracing::info!("minted a master-key escrow blob under a fresh recovery secret");
        Ok(blob)
    }

    /// This account's user identity key sealed under its master key — the blob a new device
    /// passes to [`create_from_master`](Self::create_from_master) beside the recovered master
    /// key, so it opens as the same account under the same identity the server has pinned.
    ///
    /// Like [`escrow_master_key`](Self::escrow_master_key), the private key never leaves the
    /// workspace in the clear: only the holder of the master key can open what this returns.
    pub fn sealed_identity(&self) -> Vec<u8> {
        tracing::debug!("sealed the user identity key under the master key");
        self.account.sealed_identity()
    }

    /// Local, network-free check that `recovery_secret` still opens `blob` **to this device's
    /// master key** — the derived-tag compare that backs the recovery verification cadence.
    ///
    /// Delegates wholesale to [`backup::verify_recovery_secret`]; nothing is compared here, and
    /// no key bytes are surfaced either way. The stale-cache rule (refresh the blob once before
    /// recording a genuine failure) belongs to the networked caller, not to this predicate.
    pub fn verify_escrow(&self, blob: &WrappedSecret, recovery_secret: &[u8]) -> RecoveryVerdict {
        backup::verify_recovery_secret(blob, recovery_secret, self.account.master.as_bytes())
    }

    /// The current provenance head hash for each managed asset (for backup reconciliation),
    /// and for each purged one the head of its kept chain, its final `delete`. A purged asset
    /// is held at that head, so an import or a peer offer never reads it as absent and
    /// re-applies an older copy as new.
    pub fn local_heads(&self) -> BTreeMap<Uuid, Hash32> {
        let purged = self
            .purged
            .iter()
            .filter_map(|(id, chain)| chain.head().map(|head| (*id, head)));
        self.assets
            .iter()
            .filter_map(|(id, a)| a.chain.head().map(|h| (*id, h)))
            .chain(purged)
            .collect()
    }

    /// Export every managed asset to a portable backup artifact.
    ///
    /// `recovery_secret` is the account's, proven against this device's copy of the recovery
    /// backup before anything is read or written: under any other passphrase the album keys in
    /// the file would be one guess away.
    ///
    /// The AMK ledger is wrapped at the production Argon2id cost
    /// ([`backup::WRAP_PARAMS`]) and there is no way to ask for another: this method takes no
    /// cost argument and [`backup::export`] takes none either, so no caller reachable from a
    /// production build can write a brute-forceable artifact.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NoRecoveryCopy`] and [`LifecycleError::WrongRecoverySecret`] when the
    /// secret is not proven, and [`LifecycleError::OriginalsNotHere`] naming every asset whose
    /// original is not on this device. Nothing was written then.
    #[tracing::instrument(skip_all, fields(out = %out.display()))]
    pub fn export_backup(&self, out: &Path, recovery_secret: &[u8]) -> Result<()> {
        match self.check_recovery_secret(recovery_secret)? {
            Some(RecoveryVerdict::Verified) => {}
            Some(RecoveryVerdict::NotVerified | RecoveryVerdict::CostRefused) => {
                return Err(LifecycleError::WrongRecoverySecret);
            }
            None => return Err(LifecycleError::NoRecoveryCopy),
        }
        let input = self.backup_input()?;
        write_artifact(out, |w| {
            backup::export_to(&input, recovery_secret, self.device_signer.as_ref(), w)
        })
    }

    /// As [`export_backup`](Self::export_backup) but under any passphrase, and with an explicit
    /// Argon2id cost for the artifact's wrap key.
    ///
    /// The cost is recorded in the artifact, so [`import_backup`](Self::import_backup)
    /// reproduces the wrap key from what it reads rather than from a constant: exporting cheaply
    /// makes *both* legs of a backup round trip cheap, and no import-side entry point is needed.
    ///
    /// **Not in a production build.** Compiled only under `cfg(test)` or the non-default
    /// `test-support` feature, because a weak cost here is a brute-forceable backup and nothing
    /// downstream re-checks it — the same reason
    /// [`escrow_master_key`](Self::escrow_master_key) takes a closed `DeviceTier` rather than
    /// raw parameters.
    #[cfg(any(test, feature = "test-support"))]
    #[tracing::instrument(skip_all, fields(out = %out.display(), ?params))]
    pub fn export_backup_with_params(
        &self,
        out: &Path,
        passphrase: &[u8],
        params: Argon2Params,
    ) -> Result<()> {
        let input = self.backup_input()?;
        write_artifact(out, |w| {
            backup::export_with_params_to(
                &input,
                passphrase,
                params,
                self.device_signer.as_ref(),
                w,
            )
        })
    }

    /// Every managed asset as a backup artifact carries it, with the album key each one is
    /// sealed under: what a peer's delta artifact is cut from
    /// (`capsule_sdk::peering::DeltaExport`). The same assets [`export_backup`](Self::export_backup)
    /// writes, without the library-wide records (album authorities, label records, attestation
    /// pins) a peer delta does not carry.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::OriginalsNotHere`] naming every asset whose original is not on this
    /// device; and when an asset's upload bundle cannot be rebuilt or its evidence logs cannot be read: a
    /// delta silently missing an asset is not offered.
    #[tracing::instrument(skip_all)]
    pub fn peer_export(&self) -> Result<PeerExport> {
        let export = self.backup_assets()?;
        tracing::debug!(
            assets = export.assets.len(),
            epochs = export.amks.len(),
            "backup: assets collected for a peer delta"
        );
        Ok(export)
    }

    /// Everything the artifact needs about this library, collected once so both export entry
    /// points read the same state rather than each walking the library themselves.
    fn backup_input(&self) -> Result<BackupInput> {
        let PeerExport { assets, mut amks } = self.backup_assets()?;

        // Each exported album's public ledger. The album's MLS group stays behind: its state holds
        // this device's leaf secrets.
        let mut authorities = BTreeMap::new();
        for album_id in amks.keys().map(|(album, _)| *album) {
            match self.authorities.get(&album_id) {
                Some(Authority::Reference(a)) => {
                    authorities.insert(album_id, a.to_ledger());
                }
                Some(_) => tracing::warn!(
                    album_id = %album_id,
                    "backup: album authority is not a reference ledger; exported without it"
                ),
                None => tracing::debug!(
                    album_id = %album_id,
                    "backup: album holds no authority; exported without one"
                ),
            }
        }

        let docs = self.backup_docs(&mut amks)?;

        // The pinned attestation-key history of every server this library pushed to. Like the
        // evidence logs, a pin that exists and cannot be read or decoded fails the export: an
        // artifact silently without it restores a library that trusts its servers' next
        // publication on first use again.
        let attestation_key_pins = crate::library::read_attestation_key_pins(&self.root)
            .map_err(backup::BackupError::from)?
            .unwrap_or_default();

        Ok(BackupInput {
            assets,
            amks,
            authorities,
            docs,
            attestation_key_pins,
            exporter_device: self.account.device.device_id,
            source_library_version: CURRENT_LIBRARY_VERSION.to_string(),
            export_timestamp: now_rfc3339(),
        })
    }

    /// Every managed asset as the artifact carries it, and the AMK of each `(album, epoch)` one
    /// is sealed under.
    fn backup_assets(&self) -> Result<PeerExport> {
        // Asked first, so an export that cannot hold every photo names them all and stops
        // before it reads or writes anything.
        let missing = self.assets_without_original();
        if !missing.is_empty() {
            tracing::warn!(
                missing = missing.len(),
                "export: originals are not on this device; nothing is exported"
            );
            return Err(LifecycleError::OriginalsNotHere(missing));
        }
        let mut assets = Vec::new();
        let mut amks: BTreeMap<(Uuid, u32), [u8; 32]> = BTreeMap::new();

        for asset in self.assets.values() {
            // The per-asset re-encrypt (plaintext → the ciphertext the manifest's recorded
            // nonce prefix pins) is `verified_original`'s job — one copy of that crypto, shared
            // with `capsule push`'s upload bundle. It also self-checks the re-derived
            // ciphertext against the manifest's content address. The artifact carries the
            // whole chain and the latest metadata blob, which the head binds, so it is read
            // against the head rather than through the upload bundle, which carries the create.
            let album = self.album(&asset.album_id)?;
            let head = &asset
                .chain
                .records()
                .last()
                .expect("provenance chain is never empty")
                .manifest
                .core;
            let original = self.verified_original(asset, album, head)?;
            // The head's own epoch, the one its file key comes from, and the one that sealed the
            // metadata blob, which a later delete does not seal again.
            let sealed_in = asset
                .chain
                .records()
                .iter()
                .rev()
                .map(|record| &record.manifest.core)
                .find(|core| core.action.binds_metadata_blob())
                .map(|core| core.amk_version);
            for epoch in [
                Some(head.amk_version),
                Some(head.file_key_epoch()),
                sealed_in,
            ]
            .into_iter()
            .flatten()
            {
                let amk = album.amks.get(&epoch.0).ok_or_else(|| {
                    LifecycleError::NotFound(format!("album epoch {} key", epoch.0))
                })?;
                amks.insert((asset.album_id, epoch.0), *amk);
            }
            // The asset's evidence logs — custody receipts and signed storage attestations — if
            // the client has persisted them beside the chain. A log that exists and cannot be
            // read fails the export: an artifact silently missing its evidence is the loss the
            // artifact exists to prevent.
            let (dir, id) = (self.dir_of(asset), &asset.asset_id);
            let receipts = read_evidence_log(&Record::Receipts.path_in(&dir, id))?;
            let attestations = read_evidence_log(&Record::Attestations.path_in(&dir, id))?;
            let create_metadata_blob = self.superseded_create_metadata_blob(asset)?;
            assets.push(BackupAsset {
                album_id: asset.album_id,
                asset_id: asset.asset_id,
                // Export the exact sealed blob the manifest committed to (re-sealing would draw
                // a fresh nonce and break the `metadata_blob_hash` content address).
                metadata_blob: self.sealed_metadata_of(asset)?.into_owned(),
                create_metadata_blob,
                // The original as a source, not its bytes: the export streams it into the
                // artifact one STREAM chunk at a time, as a push does, so exporting never holds
                // the library's ciphertext. `verified_original` has just verified it re-derives
                // to the manifest's address; the export checks the bytes it writes again.
                ciphertext: Arc::new(original),
                provenance: asset.chain.records().to_vec(),
                receipts,
                attestations,
            });
        }
        Ok(PeerExport { assets, amks })
    }

    /// The sealed blob `asset`'s `create` binds, when an edit has replaced it as the asset's
    /// current blob: the copy kept beside the chain, which an upload of the create needs and the
    /// head's blob cannot stand in for. Empty when the create binds the current blob or none.
    ///
    /// A library edited before it kept that copy has nothing that answers the create; the asset
    /// exports without it, as it did before, and a warning says its create stays unuploadable.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Io`] when the kept copy exists and cannot be read: like the evidence
    /// logs, an artifact silently missing it would lose the only bytes that upload the create.
    fn superseded_create_metadata_blob(&self, asset: &AssetState) -> Result<Vec<u8>> {
        let bound = asset
            .chain
            .records()
            .first()
            .expect("provenance chain is never empty")
            .manifest
            .core
            .metadata_blob_hash;
        let Some(bound) = bound else {
            return Ok(Vec::new());
        };
        if asset.metadata_blob.hash() == Some(bound) {
            return Ok(Vec::new());
        }
        match self.create_metadata_blob(asset, Some(bound)) {
            Ok(kept) => {
                tracing::debug!(
                    asset_id = %asset.asset_id,
                    bytes = kept.len(),
                    "backup: carrying the create's superseded metadata blob"
                );
                Ok(kept)
            }
            Err(LifecycleError::CreateMetadataSuperseded(_)) => {
                tracing::warn!(
                    asset_id = %asset.asset_id,
                    "backup: no kept copy answers the create's metadata blob; exported without it"
                );
                Ok(Vec::new())
            }
            Err(e) => Err(e),
        }
    }

    /// The label records that ride the artifact: every exported album's record (so a restore
    /// recovers the album's name and labels) and the record of every stack an exported asset
    /// belongs to that has one. Each is sealed under its album's current-epoch AMK, which is
    /// added to `amks` so the ledger escrows it.
    ///
    /// A record that cannot be read, verified or sealed is left out with a warning rather than
    /// failing the export, mirroring [`absorb_recovered_docs`](Self::absorb_recovered_docs): the
    /// assets and keys are what a backup must carry, and a missing record costs a name or a
    /// label, never data. An album left out restores as `Recovered album`.
    fn backup_docs(&self, amks: &mut BTreeMap<(Uuid, u32), [u8; 32]>) -> Result<Vec<BackupDoc>> {
        let mut docs = Vec::new();
        let mut skipped = 0usize;
        let current_amk = |album_id: Uuid, amks: &mut BTreeMap<(Uuid, u32), [u8; 32]>| {
            let album = self.album(&album_id)?;
            let amk = album.amks[&album.current_epoch];
            amks.insert((album_id, album.current_epoch), amk);
            Ok::<_, LifecycleError>((album.current_epoch, Amk::from_bytes(amk)))
        };

        let albums: BTreeSet<Uuid> = amks.keys().map(|(album, _)| *album).collect();
        for album_id in albums {
            let sealed = self.album_doc(&album_id).and_then(|doc| {
                let (epoch, amk) = current_amk(album_id, amks)?;
                Ok((epoch, doc.seal(&amk, AmkVersion(epoch))?))
            });
            match sealed {
                Ok((epoch, sealed)) => docs.push(BackupDoc {
                    kind: BackupDocKind::Album,
                    doc_id: album_id,
                    album_id,
                    amk_version: epoch,
                    sealed,
                }),
                Err(e) => {
                    skipped += 1;
                    tracing::warn!(
                        album_id = %album_id,
                        error = %e,
                        "backup: album label record left out of the export"
                    );
                }
            }
        }

        let stacks: BTreeSet<Uuid> = self
            .assets
            .values()
            .filter_map(|a| a.sidecar.stack_membership.get().cloned().flatten())
            .map(|m| m.stack_id)
            .collect();
        for stack_id in stacks {
            let sealed = read_doc_file(&stack_doc_path(&self.root, &stack_id)).and_then(|file| {
                if file.is_none() {
                    return Ok(None);
                }
                let doc = self.stack_doc(stack_id)?;
                let (epoch, amk) = current_amk(doc.album_id, amks)?;
                Ok(Some((
                    doc.album_id,
                    epoch,
                    doc.seal(&amk, AmkVersion(epoch))?,
                )))
            });
            match sealed {
                Ok(None) => {}
                Ok(Some((album_id, epoch, sealed))) => docs.push(BackupDoc {
                    kind: BackupDocKind::Stack,
                    doc_id: stack_id,
                    album_id,
                    amk_version: epoch,
                    sealed,
                }),
                Err(e) => {
                    skipped += 1;
                    tracing::warn!(
                        stack_id = %stack_id,
                        error = %e,
                        "backup: stack label record left out of the export"
                    );
                }
            }
        }
        tracing::debug!(
            docs = docs.len(),
            skipped,
            "backup: label records sealed for export"
        );
        Ok(docs)
    }

    /// Open every label record a verified artifact carries with the AMK its ledger escrows, and
    /// merge it into this library: an album's record brings back its name (and labels), so an
    /// album new to this library is named as it was rather than `Recovered album`.
    ///
    /// The records are trusted on the artifact's own authentication — the manifest HMAC and the
    /// exporter's signature cover each entry — and are re-signed here under this account's
    /// device key as they are merged. A record that does not open is skipped with a warning:
    /// the assets and keys it travelled with are already restored, and its absence costs a
    /// name, never data.
    #[tracing::instrument(skip_all)]
    fn absorb_recovered_docs<S: Read + Seek>(
        &mut self,
        artifact: &BackupArtifact<S>,
    ) -> Result<()> {
        let mut merged = 0usize;
        for doc in artifact.docs() {
            let Some(amk) = artifact.amk(&doc.album_id, doc.amk_version) else {
                continue;
            };
            let amk = Amk::from_bytes(amk);
            let outcome = match doc.kind {
                BackupDocKind::Album => {
                    AlbumDocV1::open_sealed(&doc.sealed, &amk, &doc.doc_id, ALBUM_DOC_SCHEMA_V1)
                        .map_err(LifecycleError::from)
                        .and_then(|remote| self.merge_album_doc(&remote))
                }
                BackupDocKind::Stack => {
                    StackDocV1::open_sealed(&doc.sealed, &amk, &doc.doc_id, STACK_DOC_SCHEMA_V1)
                        .map_err(LifecycleError::from)
                        .and_then(|remote| self.merge_stack_doc(&remote))
                }
            };
            match outcome {
                Ok(_) => merged += 1,
                Err(e) => tracing::warn!(
                    kind = ?doc.kind,
                    doc_id = %doc.doc_id,
                    error = %e,
                    "backup: label record not restored"
                ),
            }
        }
        tracing::info!(
            merged,
            carried = artifact.docs().len(),
            "backup: label records restored"
        );
        Ok(())
    }

    /// This device's signing public key (the exporter key a peer verifies a backup against).
    pub fn exporter_verifying_key(&self) -> HybridVerifyingKey {
        self.device_signer.verifying_key()
    }

    /// Open a backup artifact and restore (commit) its assets into this workspace, writing
    /// decrypted plaintext + provenance into the library. The exporting
    /// device's key is the one this workspace's device directory lists for the device the
    /// artifact names. A revoked one is accepted and reported in
    /// [`BackupImport::revoked_exporter`]: no time is compared, since a signer states its own.
    ///
    /// The artifact's own HMAC and signature vouch for the artifact. Each asset in it is then
    /// verified by its own provenance, every record of its chain through `verify_asset` against
    /// this workspace's device directory and the album's authority (held, or carried), before
    /// anything of it is written. One that does not decrypt or verify is reported in
    /// [`BackupImport::refused`] and the rest still restore.
    ///
    /// The directory has to be the account's: a device that joined an existing account adopts it
    /// first ([`extend_account_directory`](Self::extend_account_directory)), and against a
    /// directory that does not list its exporter the artifact is refused
    /// ([`backup::BackupError::UnknownExporter`]).
    ///
    /// The archive is read twice and never held: the first pass verifies all of it before
    /// anything is written, the second streams each original into the library, checking it again.
    ///
    /// # Errors
    ///
    /// [`backup::BackupError`] when the artifact does not verify, and nothing is written then.
    /// [`backup::BackupError::Changed`] when it changed between the passes, and an I/O error:
    /// the import stops there, with the assets already added whole and nothing of the next.
    #[tracing::instrument(skip_all, fields(archive = %archive.display()))]
    pub fn import_backup(&mut self, archive: &Path, passphrase: &[u8]) -> Result<BackupImport> {
        let mut artifact = self.open_backup(archive, passphrase)?;
        let revoked_exporter = self.revoked_exporter(&artifact);
        let import = self.import_verified(&mut artifact)?;
        Ok(BackupImport {
            revoked_exporter,
            ..import
        })
    }

    /// Check the artifact at `archive` and say what [`import_backup`](Self::import_backup) would
    /// do with it. The library is not changed.
    ///
    /// The artifact's own HMAC and signature are checked, every entry is hashed and every original
    /// is decrypted. Each asset's history and metadata are then judged as the import judges them,
    /// with the album keys the library would hold after it, so the report is the import's own.
    /// No original is decoded.
    ///
    /// # Errors
    ///
    /// As [`import_backup`](Self::import_backup), the writes aside.
    #[tracing::instrument(skip_all, fields(archive = %archive.display()))]
    pub fn check_backup(&self, archive: &Path, passphrase: &[u8]) -> Result<BackupImport> {
        let mut artifact = self.open_backup(archive, passphrase)?;
        if let Some(carried) = artifact.attestation_key_pins() {
            crate::library::check_attestation_key_pins(&self.root, carried)
                .map_err(backup::BackupError::from)?;
        }
        let mut check = BackupImport {
            revoked_exporter: self.revoked_exporter(&artifact),
            ..BackupImport::default()
        };
        let keys = self.merged_keys(&artifact)?;
        let held = self.local_heads();
        for (asset_id, head) in artifact.provenance_heads().to_vec() {
            let judged = self.judge_carried(asset_id, head, &held, &keys, &mut artifact)?;
            check.note(asset_id, judged.verdict());
        }
        tracing::info!(
            carried = check.carried,
            stand_ins = check.stand_ins,
            refused = check.refused.len(),
            "backup: the artifact is checked"
        );
        Ok(check)
    }

    fn open_backup(&self, archive: &Path, passphrase: &[u8]) -> Result<BackupArtifact<fs::File>> {
        let file = fs::File::open(archive)
            .map_err(|e| LifecycleError::Io(format!("open {}: {e}", archive.display())))?;
        Ok(BackupArtifact::open_from(
            file,
            passphrase,
            &self.directory,
        )?)
    }

    /// The device that exported `artifact`, when the account's directory lists it as revoked.
    fn revoked_exporter<S: Read + Seek>(&self, artifact: &BackupArtifact<S>) -> Option<Uuid> {
        let exporter = artifact.exporter_device();
        let revoked_exporter = self
            .directory
            .device(&exporter)
            .is_some_and(|entry| entry.revoked_at.is_some())
            .then_some(exporter);
        if revoked_exporter.is_some() {
            tracing::warn!(%exporter, "backup: the artifact was exported by a revoked device");
        }
        revoked_exporter
    }

    /// What a restore does with `asset_id`, whose head in `artifact` is `head`. `held` is
    /// [`local_heads`](Self::local_heads) from before the restore, and `keys` what the library
    /// holds once the artifact's album keys are in it. Nothing is written.
    ///
    /// An asset whose original does not open is refused even when the library has it: the copy in
    /// the artifact is worth nothing, and only a report says so while there is another.
    ///
    /// # Errors
    ///
    /// [`backup::BackupError::Changed`] when the artifact is no longer the one that verified, so no
    /// asset of it is trusted.
    fn judge_carried<S: Read + Seek>(
        &self,
        asset_id: Uuid,
        head: Hash32,
        held: &BTreeMap<Uuid, Hash32>,
        keys: &MergedKeys,
        artifact: &mut BackupArtifact<S>,
    ) -> Result<Judged> {
        let restored = match artifact.restored(&asset_id) {
            Ok(restored) => restored,
            Err(error @ backup::BackupError::Changed(_)) => return Err(error.into()),
            Err(error) => return Ok(Judged::refused(&error)),
        };
        if let Some(local) = held.get(&asset_id) {
            return Ok(Judged::Leave(if *local == head {
                RestoreVerdict::Held
            } else {
                RestoreVerdict::SetAside(self.set_aside(&asset_id, &restored.provenance))
            }));
        }
        let authority = keys.authorities.get(&restored.album_id);
        // What a live device of the account held and exported is not refused for a record that came
        // late: that record stays late here, and waits for the user as it did there.
        let late = if self.revoked_exporter(artifact).is_none() {
            LateRecords::Stand
        } else {
            LateRecords::Wait
        };
        if let Err(error) = self.restored_stands_under(&restored, &self.directory, authority, late)
        {
            return Ok(Judged::refused(&error));
        }
        let metadata = match Self::restored_sidecar(&restored, &self.directory, |epoch| {
            keys.amk(&restored.album_id, epoch)
        }) {
            Ok(sidecar) => Ok(Box::new(sidecar)),
            Err(SealedFault::Refused(why)) => Err(why),
            // A stand-in would be signed over a state this build cannot read, and lose it.
            Err(fault @ SealedFault::Newer) => {
                return Ok(Judged::refused(&fault));
            }
        };
        Ok(Judged::Add {
            restored: Box::new(restored),
            metadata,
        })
    }

    /// How the history held of `asset_id` differs from `carried`.
    fn set_aside(&self, asset_id: &Uuid, carried: &[ProvenanceRecord]) -> SetAside {
        if self.purged.contains_key(asset_id) {
            return SetAside::Purged;
        }
        let local = self
            .assets
            .get(asset_id)
            .map_or(&[][..], |asset| asset.chain.records());
        if passes_through(local, carried.last()) {
            SetAside::Older
        } else if passes_through(carried, local.last()) {
            SetAside::Newer
        } else {
            SetAside::Divergent
        }
    }

    /// The committing half of [`import_backup`](Self::import_backup), over an opened artifact.
    fn import_verified<S: Read + Seek>(
        &mut self,
        artifact: &mut BackupArtifact<S>,
    ) -> Result<BackupImport> {
        let held = self.local_heads();
        let mut import = BackupImport::default();

        // The pinned attestation-key history first: it is the one step that can refuse on the
        // library's own state (a pin that diverges from the carried one), and a refusal must
        // come before anything else is written. Folding it in is a union, so a later failure
        // leaves a pin that only ever grew by keys this account had already pinned.
        if let Some(carried) = artifact.attestation_key_pins() {
            let outcome = crate::library::restore_attestation_key_pins(&self.root, carried)
                .map_err(backup::BackupError::from)?;
            tracing::info!(?outcome, "backup: attestation-key pin restored");
        }

        // Fold the artifact's escrowed AMKs into the durable keystore **before** writing any
        // asset: this is the step that makes a keyless library whole again, and an asset on disk
        // whose key was never persisted is exactly the failure the durable album keystore exists
        // to prevent. An album already known keeps its write capability and authority and simply
        // gains missing epochs; an unknown album lands read-only with the public authority the artifact carried, since
        // a backup escrows content keys and the admin-signed ledger but no signing capability.
        let keys = self.absorb_recovered_amks(artifact)?;
        // Then the albums' and stacks' label records, which need those keys to open: this is
        // what names a recovered album.
        self.absorb_recovered_docs(artifact)?;

        for (asset_id, head) in artifact.provenance_heads().to_vec() {
            let judged = self.judge_carried(asset_id, head, &held, &keys, artifact)?;
            let verdict = judged.verdict();
            if let Judged::Add { restored, metadata } = judged {
                let sidecar = match metadata {
                    Ok(sidecar) => *sidecar,
                    Err(_) => self.stand_in_sidecar(&restored)?,
                };
                self.write_restored(&restored, artifact, sidecar)?;
            }
            import.note(asset_id, verdict);
        }
        tracing::info!(
            added = import.added,
            stand_ins = import.stand_ins,
            set_aside = import.differing,
            refused = import.refused.len(),
            "backup: import complete"
        );
        Ok(import)
    }

    /// Verify a restored asset's whole chain before anything of it is written: each record
    /// through `verify_asset` in order, against `directory` and the album's authority, each on the head the one before it left.
    ///
    /// The bytes are the head's: the artifact opened them from a ciphertext whose digest it
    /// compared with the head's content address, and that is the digest the head is judged on. A
    /// superseded record's bytes may be gone by design, so each is judged on its own address and
    /// vouches for its signatures and its place. The key of an epoch before the head's need not be
    /// held for a record of it to stand, and nothing else may be pending: a record of a schema
    /// this build does not implement is verified no further, so it refuses the asset.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NewerVersion`] when a newer version wrote the asset's files here, which a
    /// restore would replace, and [`LifecycleError::RestoredChain`] naming the first record that
    /// does not stand.
    fn restored_stands(
        &self,
        restored: &backup::RestoredAsset,
        directory: &DeviceDirectory,
    ) -> Result<()> {
        let authority = self.authorities.get(&restored.album_id);
        self.restored_stands_under(restored, directory, authority, LateRecords::Wait)
    }

    /// As [`restored_stands`](Self::restored_stands), under the `authority` the album has once the
    /// artifact's keys are in the library.
    fn restored_stands_under(
        &self,
        restored: &backup::RestoredAsset,
        directory: &DeviceDirectory,
        authority: Option<&Authority>,
        late: LateRecords,
    ) -> Result<()> {
        // Before anything of the asset is written, its evidence logs included.
        self.ensure_replaceable(&restored.asset_id)?;
        let album_id = restored.album_id;
        let stands = match authority {
            Some(authority) => chain_stands_under(
                authority,
                restored.asset_id,
                &restored.provenance,
                directory,
                late,
            ),
            None => Err(ChainFault {
                why: format!("nothing says who may write to album {album_id}"),
                pending: true,
            }),
        };
        stands.map_err(|fault| {
            tracing::warn!(
                asset_id = %restored.asset_id,
                why = fault.why,
                "restore: the asset's chain does not stand; not writing it"
            );
            LifecycleError::RestoredChain {
                asset_id: restored.asset_id,
                why: fault.why,
            }
        })
    }

    /// Whether `records` are the whole verified chain of `asset_id`, as
    /// [`Self::restored_stands`] judges one.
    pub(super) fn chain_stands(
        &self,
        asset_id: Uuid,
        album_id: Uuid,
        records: &[ProvenanceRecord],
        directory: &DeviceDirectory,
    ) -> std::result::Result<(), ChainFault> {
        let authority = self.authority(&album_id).map_err(|error| ChainFault {
            why: error.to_string(),
            pending: true,
        })?;
        chain_stands_under(authority, asset_id, records, directory, LateRecords::Wait)
    }

    /// Write one asset a peer's delta artifact restored (`capsule_sdk::peering::PeerRestore`'s
    /// `applied`) into this library: a new asset, or a forward update of one this library holds,
    /// whose chain extends the local head.
    ///
    /// `restored` is one of `artifact`'s assets; its original is streamed from there into a staged
    /// file, checked again as it is read, and renamed into place only once it is whole.
    ///
    /// Its chain is verified against `directory`, the account's as the pull pinned it and the one
    /// the peer was admitted under: it may list a device enrolled since this workspace last
    /// adopted one.
    ///
    /// The asset's album, and the epoch its head manifest is sealed under, must already be
    /// held: a peer delta carries no album authority or label record, so an asset of an album
    /// this library does not hold would be one it could neither push nor export. A forward
    /// update keeps the held asset's media path (its extension and date bucket) and stack
    /// placement, so the original is rewritten in place, and keeps any evidence log this device
    /// already holds over the peer's copy. The sidecar written is the one the peer's sealed
    /// metadata blob carries, opened and verified, so the peer's metadata arrives and none of
    /// what was held before its head is lost.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Purged`] for an asset this workspace purged,
    /// [`LifecycleError::NotFound`] when the album or its epoch is not held,
    /// [`LifecycleError::NewerVersion`] when a newer version wrote the asset's files here,
    /// [`LifecycleError::RestoredChain`] when a record of its chain does not verify, and
    /// [`LifecycleError::RestoredMetadata`] when the sealed metadata does not stand (nothing is
    /// written in any of these), or the I/O, chain or index failure that stopped the write.
    #[tracing::instrument(skip_all, fields(asset_id = %restored.asset_id, album_id = %restored.album_id))]
    pub fn apply_peer_restored<S: Read + Seek>(
        &mut self,
        restored: &backup::RestoredAsset,
        artifact: &mut BackupArtifact<S>,
        directory: &DeviceDirectory,
    ) -> Result<()> {
        if self.purged.contains_key(&restored.asset_id) {
            tracing::warn!(asset_id = %restored.asset_id, "peer: the asset was purged here; refusing to resurrect it");
            return Err(LifecycleError::Purged(restored.asset_id));
        }
        let epoch = restored
            .provenance
            .last()
            .ok_or_else(|| LifecycleError::Cbor("restored provenance is empty".into()))?
            .manifest
            .core
            .amk_version
            .0;
        if !self.album(&restored.album_id)?.amks.contains_key(&epoch) {
            tracing::warn!(
                epoch,
                "peer: the asset's album epoch is not held; not writing it"
            );
            return Err(LifecycleError::NotFound(format!(
                "album {} epoch {epoch}",
                restored.album_id
            )));
        }
        // The artifact's signature is the peer device's word for what it sent. The chain is what
        // says whether any of it is the account's, and the transfer does not check it.
        self.restored_stands(restored, directory)?;
        let forward = self.assets.contains_key(&restored.asset_id);
        let held = self.assets.get(&restored.asset_id);
        let sidecar = self.open_restored_sidecar(restored, held.map(|h| &h.sidecar), directory)?;
        self.write_restored(restored, artifact, sidecar)?;
        tracing::info!(forward, "peer: restored asset written");
        Ok(())
    }

    /// Write a restored asset's original, signed artifacts, evidence logs and index rows, and
    /// hold it in this workspace, with `sidecar` as its metadata. An asset already held keeps its
    /// media path and stack.
    ///
    /// The original is streamed and checked before anything else is written, so an artifact that
    /// changed since it was opened leaves nothing of the asset here.
    fn write_restored<S: Read + Seek>(
        &mut self,
        restored: &backup::RestoredAsset,
        artifact: &mut BackupArtifact<S>,
        sidecar: SidecarV1,
    ) -> Result<()> {
        let head = &restored
            .provenance
            .last()
            .ok_or_else(|| LifecycleError::Cbor("restored provenance is empty".into()))?
            .manifest;
        let held = self.assets.get(&restored.asset_id);
        // It is replaced, so it has to be the one this library knows.
        let held_metadata = held.map(|held| self.sealed_metadata_of(held)).transpose()?;
        let mut chain = ProvenanceChain::new();
        for rec in &restored.provenance {
            chain
                .append(rec.clone())
                .map_err(|e| LifecycleError::Cbor(format!("restore chain: {e}")))?;
        }
        // Keep `capture_utc` and the sidecar's `capture_timestamp` in agreement: a reopened
        // workspace derives an asset's media directory from that field. A new asset is filed
        // under its sidecar's capture time (wall-clock "now" would file it under a month its
        // own sidecar disagrees with); a held one keeps its own, so its original is rewritten
        // where it already is.
        let (capture_utc, ext, held_stack) = match held {
            Some(held) => (held.capture_utc, held.ext.clone(), held.stack.clone()),
            None => (
                sidecar
                    .capture_timestamp
                    .parse::<CaptureTime>()
                    .or_else(|_| head.core.timestamp.parse::<CaptureTime>())
                    .map_or_else(|_| Timestamp::now(), |time| time.order())
                    .as_second(),
                extension_for(&sidecar.content_type).to_owned(),
                None,
            ),
        };
        // The sidecar's signed `stack_membership` register is the durable placement, as a
        // reopen reads it; an unwritten register keeps the placement already held.
        let stack = match sidecar.stack_membership.get() {
            Some(membership) => membership.as_ref().map(StackPlacement::from_membership),
            None => held_stack,
        };
        let mut asset = AssetState {
            asset_id: restored.asset_id,
            album_id: restored.album_id,
            ext,
            capture_utc,
            chain,
            sidecar,
            // The artifact preserves the exact sealed blob the manifest committed to.
            metadata_blob: SealedMetadata::new(restored.metadata_blob.clone()),
            stack,
        };
        // An original that lost its records can be here under the name it was imported with.
        if held.is_none()
            && let Some((ending, _)) = self.original_in_place(&asset)
        {
            asset.ext = ending;
        }
        let original = self.stage_restored_original(&asset, restored, artifact)?;
        // The evidence logs the artifact carried go back beside the chain, byte for byte —
        // and **before** it: the chain on disk is what marks the asset present, and a later
        // restore skips a present asset, so a crash between the two must leave the logs
        // written and the asset absent (retried whole), never the reverse.
        restore_evidence_log(
            &crate::library::receipts_path(&self.root, &restored.asset_id, Some(capture_utc)),
            &restored.receipts,
        )?;
        restore_evidence_log(
            &crate::library::attestations_path(&self.root, &restored.asset_id, Some(capture_utc)),
            &restored.attestations,
        )?;
        // The create's superseded metadata blob, for the same reason and in the same place: an
        // upload of the create needs these bytes, and the chain must not land without them. A
        // held asset's current blob is offered too: `write_signed_artifacts` is about to
        // overwrite it, and it may be the last copy that answers the create.
        self.restore_create_metadata_blob(
            &asset,
            &restored.create_metadata_blob,
            held_metadata.as_deref(),
        )?;
        // The original of the version held until now, when this one replaces it.
        let superseded = match held.filter(|_| original.is_some()) {
            Some(held) => self.hold_superseded(held)?,
            None => None,
        };
        // With no record of it here, a file in the way may be all that is left of an original. It
        // goes to quarantine, once the signed one is staged whole.
        if held.is_none() && original.is_some() {
            self.set_aside_other_originals(&asset)?;
        }
        let original = match held {
            Some(_) => original.map(StagedOriginal::replacing),
            None => original,
        };
        let original = original.map_or(OriginalToWrite::Held, OriginalToWrite::Staged);
        let fetched = self.original_is_fetched(&asset.asset_id);
        self.write_staged_asset(&asset, original)
            .inspect_err(|_| self.restore_superseded())?;
        self.index_asset_with_original(
            &asset,
            usize::try_from(restored.plaintext_size).unwrap_or(usize::MAX),
            OriginalOwner::Device,
        )?;
        // This device may have written into the sidecar before it lost the asset. No id it gave a
        // tag then is given to another one now.
        let issued = asset.sidecar.max_add_counter_for(&self.device_id());
        if issued.is_some_and(|issued| issued >= self.counter.peek()) {
            self.counter.reseed_from_max(issued);
        }
        self.assets.insert_written(asset);
        self.admit_if_late(&restored.asset_id)?;
        if let Some(superseded) = &superseded {
            self.settle_replaced(superseded, fetched)?;
        }
        Ok(())
    }

    /// Stream a restored asset's original out of the artifact into its `{media}.tmp`, fsynced and
    /// waiting to be renamed, or `None` when the media path already holds exactly those bytes. On
    /// any error the staged plaintext is removed.
    fn stage_restored_original<S: Read + Seek>(
        &self,
        asset: &AssetState,
        restored: &backup::RestoredAsset,
        artifact: &mut BackupArtifact<S>,
    ) -> Result<Option<StagedOriginal>> {
        let media = self.media_path(asset);
        let same_length =
            fs::metadata(&media).is_ok_and(|m| m.is_file() && m.len() == restored.plaintext_size);
        if same_length && hash_file(&media).is_ok_and(|held| held == restored.plaintext_hash) {
            tracing::debug!(asset_id = %asset.asset_id, "restore: the original is already in place");
            return Ok(None);
        }
        let (staged, mut file) =
            self.stage_original(asset.capture_utc, asset.asset_id, &asset.ext)?;
        artifact.write_plaintext(&restored.asset_id, &mut file)?;
        file.sync_all()
            .map_err(|e| LifecycleError::Io(format!("fsync the staged original: {e}")))?;
        tracing::debug!(
            asset_id = %asset.asset_id,
            bytes = restored.plaintext_size,
            "restore: original staged"
        );
        Ok(Some(staged))
    }

    /// Keep the create's metadata blob at
    /// [`create_metadata_blob_path`](Self::create_metadata_blob_path) before a restore writes
    /// `asset` over whatever this workspace held. `carried` is the blob the artifact carried,
    /// which already answers the create's `metadata_blob_hash`
    /// ([`backup::RestoredAsset::create_metadata_blob`]); `held_current` is the current blob of
    /// the asset this workspace already holds, if any.
    ///
    /// When the artifact carried none, the held current blob is kept instead if it answers the
    /// create and the restored head replaces it: a never-edited asset updated by a peer that
    /// edited it without keeping the create's blob (an older build, or an edit made before the
    /// blob was kept) would otherwise lose the last copy that uploads its create. Nothing is
    /// written when neither applies. A copy already on disk that answers the same hash holds the
    /// same bytes and is left alone; one that does not is replaced.
    fn restore_create_metadata_blob(
        &self,
        asset: &AssetState,
        carried: &[u8],
        held_current: Option<&[u8]>,
    ) -> Result<()> {
        let blob = if carried.is_empty() {
            let bound = asset
                .chain
                .records()
                .first()
                .expect("provenance chain is never empty")
                .manifest
                .core
                .metadata_blob_hash;
            match (bound, held_current) {
                (Some(bound), Some(current))
                    if !current.is_empty()
                        && asset.metadata_blob.hash() != Some(bound)
                        && blob_ciphertext_hash(current) == bound =>
                {
                    tracing::debug!(
                        asset_id = %asset.asset_id,
                        "backup: keeping the held blob the create binds before the restore replaces it"
                    );
                    current
                }
                _ => return Ok(()),
            }
        } else {
            carried
        };
        let held = read_whole(&self.create_metadata_blob_path_of(asset)).ok();
        if held.is_some_and(|held| blob_ciphertext_hash(&held) == blob_ciphertext_hash(blob)) {
            tracing::debug!(
                asset_id = %asset.asset_id,
                "backup: the create's metadata blob is already kept; keeping it"
            );
            return Ok(());
        }
        self.write_create_metadata_blob(asset, blob)
    }

    /// Merge a verified artifact's escrowed `(album_id, epoch, amk)` rows — and each album's
    /// public authority ledger — into the durable album keystore, persist it, and re-apply it to
    /// the live workspace so the recovered keys are usable in this session as well as the next.
    #[tracing::instrument(skip_all)]
    fn absorb_recovered_amks<S: Read + Seek>(
        &mut self,
        artifact: &BackupArtifact<S>,
    ) -> Result<MergedKeys> {
        let keys = self.merged_keys(artifact)?;
        if !artifact.amk_rows().is_empty() {
            keys.store.save(&self.root, &self.account)?;
            self.apply_album_store(&keys.store);
            tracing::info!("backup: album keystore updated from the artifact");
        }
        Ok(keys)
    }

    /// The album keystore as it is once the artifact's keys and authority ledgers are in it, and
    /// the authority of each album the artifact has a key of. Nothing is written.
    ///
    /// A ledger is adopted only by an album holding no authority ([`AlbumStore::merge_amks`]),
    /// and an adopted ledger must re-verify against the epochs now held before anything is
    /// persisted: an authority that would be dropped at the next open is refused here instead.
    /// An authority the album already held is not re-checked — see [`merge_album`].
    ///
    /// [`AlbumStore::merge_amks`]: capsule_core::crypto::keys::albumstore::AlbumStore::merge_amks
    #[tracing::instrument(skip_all)]
    fn merged_keys<S: Read + Seek>(&self, artifact: &BackupArtifact<S>) -> Result<MergedKeys> {
        let mut by_album: BTreeMap<Uuid, Vec<(Uuid, u32, [u8; 32])>> = BTreeMap::new();
        for row in artifact.amk_rows() {
            by_album.entry(row.0).or_default().push(row);
        }

        let mut store = self.album_store_snapshot()?;
        let mut authorities = BTreeMap::new();
        for (album_id, rows) in by_album {
            let known = store.get(&album_id).is_some();
            let name = store
                .get(&album_id)
                .map_or_else(|| RECOVERED_ALBUM_NAME.to_string(), |a| a.name.clone());
            let carried = artifact
                .authority_ledgers()
                .get(&album_id)
                .map(|ledger| PersistedAuthority::Reference(Box::new(ledger.clone())));
            let carried_authority = carried.is_some();
            let (added, authority_adopted) = merge_album(
                &mut store,
                album_id,
                &name,
                rows,
                carried,
                &self.device_signer,
            )?;
            // One that cannot be used is left out, as `apply_album_store` leaves it out.
            if let Some(persisted) = store.get(&album_id)
                && let Some(authority) = persisted.authority.as_ref().and_then(|authority| {
                    let held = persisted.held_epochs();
                    authority.restore(album_id, &held, &self.device_signer).ok()
                })
            {
                authorities.insert(album_id, authority);
            }
            tracing::info!(
                album_id = %album_id,
                known_album = known,
                epochs_added = added,
                carried_authority,
                authority_adopted,
                "backup: escrowed album keys merged into the keystore"
            );
        }
        Ok(MergedKeys { store, authorities })
    }

    /// The signed sidecar a restored asset's sealed `metadata_blob` carries: bound to the
    /// latest manifest of its chain that commits to a metadata blob, opened under the album key
    /// of that manifest's epoch, decoded, and verified under the manifest's device, as
    /// `apply_remote_entry` admits a server entry. The sidecar is adopted byte for byte, so the
    /// blob kept beside it still round-trips to the committed hash.
    ///
    /// An empty blob is a library written before sealed metadata was durable: a held asset
    /// keeps its own sidecar, and a new one gets a stand-in from the head manifest.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::RestoredMetadata`] when the blob is not the one the chain commits to,
    /// its epoch's key is not held, or it does not open, decode, verify or describe this asset.
    fn open_restored_sidecar(
        &self,
        restored: &backup::RestoredAsset,
        held: Option<&SidecarV1>,
        directory: &DeviceDirectory,
    ) -> Result<SidecarV1> {
        if restored.metadata_blob.is_empty() {
            tracing::warn!(
                held = held.is_some(),
                "restore: the asset carries no sealed metadata blob; keeping what is held"
            );
            return Ok(match held {
                Some(held) => self.relinked(held, &restored.provenance)?,
                None => self.stand_in_sidecar(restored)?,
            });
        }
        let album = self.album(&restored.album_id)?;
        Self::restored_sidecar(restored, directory, |epoch| album.amks.get(&epoch).copied())
            .map_err(|fault| sealed_refusal(restored.asset_id, &fault.to_string()))
    }

    /// The signed sidecar `restored` carries sealed, when it stands and describes the original
    /// `restored` decrypted. `amk_of` gives the key of an epoch of its album.
    fn restored_sidecar(
        restored: &backup::RestoredAsset,
        directory: &DeviceDirectory,
        amk_of: impl Fn(u32) -> Option<[u8; 32]>,
    ) -> std::result::Result<SidecarV1, SealedFault> {
        if restored.metadata_blob.is_empty() {
            return Err(SealedFault::Refused("no sealed metadata comes with it"));
        }
        let sidecar = open_sealed(
            restored.asset_id,
            &restored.provenance,
            &restored.metadata_blob,
            directory,
            amk_of,
        )?;
        if sidecar.hash != restored.plaintext_hash {
            return Err(SealedFault::Refused(
                "the sealed sidecar describes another original",
            ));
        }
        Ok(sidecar)
    }

    /// The signed sidecar `blob` seals: the metadata blob the latest metadata-bearing manifest
    /// of `records` commits to, opened under the album key of its epoch, decoded, and verified
    /// under
    /// the device that manifest names, in `directory`.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::RestoredMetadata`] naming the step that failed.
    pub(super) fn open_sealed_sidecar(
        &self,
        asset_id: Uuid,
        album_id: Uuid,
        records: &[ProvenanceRecord],
        blob: &[u8],
        directory: &DeviceDirectory,
    ) -> Result<SidecarV1> {
        let album = self.album(&album_id)?;
        open_sealed(asset_id, records, blob, directory, |epoch| {
            album.amks.get(&epoch).copied()
        })
        .map_err(|fault| sealed_refusal(asset_id, &fault.to_string()))
    }

    /// `held`, for the chain `records` that replaces the one it was written under. When that chain
    /// seals another write, this library signs it again: its reader would refuse it otherwise.
    fn relinked(&self, held: &SidecarV1, records: &[ProvenanceRecord]) -> Result<SidecarV1> {
        let mut sidecar = held.clone();
        if let Some(sealing) = sealing_manifest(records)
            && !sidecar.is_sealed_by(sealing)
        {
            sidecar.provenance_chain_hash = sealing.prior_provenance_hash;
            sidecar.sign(self.author(), self.device_signer.as_ref())?;
        }
        Ok(sidecar)
    }

    /// A stand-in sidecar from the head manifest, for an asset that comes with no sealed metadata
    /// or with some that does not stand: no user metadata survives.
    fn stand_in_sidecar(&self, restored: &backup::RestoredAsset) -> Result<SidecarV1> {
        let head = &restored
            .provenance
            .last()
            .ok_or_else(|| LifecycleError::Cbor("restored provenance is empty".into()))?
            .manifest;
        let mut sidecar = SidecarV1 {
            sidecar_schema: SIDECAR_SCHEMA_V1,
            crypto_suite_id: CRYPTO_SUITE_ID,
            uuid: restored.asset_id,
            hash: restored.plaintext_hash,
            capture_timestamp: head.core.timestamp.clone(),
            capture_tz: None,
            capture_source: None,
            capture_timestamp_user: Lww::new(),
            import_timestamp: now_rfc3339(),
            content_type: "application/octet-stream".into(),
            dimensions: None,
            lqip: None,
            tags_user: Default::default(),
            tags_ai: Default::default(),
            caption: Default::default(),
            rating: Default::default(),
            stack_membership: Lww::new(),
            attached_to: Lww::new(),
            regions: Default::default(),
            cull: Lww::new(),
            hidden: Lww::new(),
            copied_from: None,
            copied_files: Default::default(),
            camera_id: None,
            capture_settings: None,
            media_subtype: None,
            video: None,
            original_filename: None,
            source_times: None,
            device_id: head.core.created_by_device,
            session_id: Uuid::now_v7(),
            gps: None,
            gps_capture: None,
            gps_user: Lww::new(),
            provenance_chain_hash: sealing_manifest(&restored.provenance)
                .and_then(|sealing| sealing.prior_provenance_hash),
            signed_by_user: None,
            signed_by_device: None,
            unknown: BTreeMap::new(),
            signature: None,
        };
        sidecar.sign(self.author(), self.device_signer.as_ref())?;
        Ok(sidecar)
    }
}

/// The album keystore a restore leaves behind, and the authority it judges each album's records by
/// ([`Workspace::merged_keys`]).
struct MergedKeys {
    store: AlbumStore,
    authorities: BTreeMap<Uuid, Authority>,
}

impl MergedKeys {
    fn amk(&self, album_id: &Uuid, epoch: u32) -> Option<[u8; 32]> {
        let rows = &self.store.get(album_id)?.amks;
        rows.iter().find(|row| row.1 == epoch).map(|row| row.2)
    }
}

/// What a restore is to do with one asset ([`Workspace::judge_carried`]).
enum Judged {
    /// Write it, with its metadata or, where that is refused, a stand-in.
    Add {
        restored: Box<backup::RestoredAsset>,
        metadata: std::result::Result<Box<SidecarV1>, &'static str>,
    },
    /// Write nothing of it.
    Leave(RestoreVerdict),
}

impl Judged {
    fn refused(error: &dyn std::fmt::Display) -> Self {
        Self::Leave(RestoreVerdict::Refused {
            reason: error.to_string(),
        })
    }

    fn verdict(&self) -> RestoreVerdict {
        match self {
            Self::Add { metadata, .. } => match metadata {
                Ok(_) => RestoreVerdict::Added,
                Err(why) => RestoreVerdict::AddedBare {
                    reason: (*why).to_owned(),
                },
            },
            Self::Leave(verdict) => verdict.clone(),
        }
    }
}

/// Whether the history `records` tells has `record` in it, or a checkpoint that stands for it.
fn passes_through(records: &[ProvenanceRecord], record: Option<&ProvenanceRecord>) -> bool {
    let Some(sought) = record.map(ProvenanceRecord::record_hash) else {
        return false;
    };
    records
        .iter()
        .any(|held| held.record_hash() == sought || held.manifest.core.follows(&sought))
}

/// Merge one album's escrowed AMK `rows` and the authority the artifact `carried` into `store`.
/// Returns the epochs added and whether the carried authority was adopted.
///
/// Only an **adopted** authority is re-verified, and a failure there refuses the import (the
/// ledger already re-verified in [`BackupArtifact::open_from`], so this is defensive). An authority
/// the album already held is left alone, unchecked: an unusable held authority costs the album
/// verification and writes, never read access (as in `Workspace::apply_album_store`), so it must
/// not stop the artifact's content keys from being recovered.
fn merge_album(
    store: &mut AlbumStore,
    album_id: Uuid,
    name: &str,
    rows: Vec<AmkRow>,
    carried: Option<PersistedAuthority>,
    dsk: &Arc<dyn Signer>,
) -> Result<(usize, bool)> {
    let had_authority = store.get(&album_id).is_some_and(|a| a.authority.is_some());
    let carried_authority = carried.is_some();
    let added = store.merge_amks(album_id, name, rows, carried);
    let adopted = carried_authority && !had_authority;
    if adopted {
        let persisted = store
            .get(&album_id)
            .expect("merge_amks leaves the album in the store");
        if let Some(authority) = &persisted.authority {
            authority.restore(album_id, &persisted.held_epochs(), dsk)?;
        }
    }
    Ok((added, adopted))
}

/// An evidence log's bytes for the artifact: empty when the asset has none, an error when one
/// exists and cannot be read.
fn read_evidence_log(path: &Path) -> Result<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(LifecycleError::Io(format!(
            "evidence log {}: {e}",
            path.display()
        ))),
    }
}

/// Stream an artifact into `out` through `export`, atomically.
///
/// The artifact is written to a sibling temporary file and renamed over `out` only once it is
/// complete and synced. A streamed export can fail part-way — an original that changed on disk
/// since its manifest was signed, a full disk — and must then leave neither a truncated artifact
/// nor a clobbered earlier backup at `out`: the temporary file is removed and `out` is untouched.
fn write_artifact(
    out: &Path,
    export: impl FnOnce(&mut dyn std::io::Write) -> std::result::Result<u64, backup::BackupError>,
) -> Result<()> {
    let tmp = crate::library::tmp_path(out);
    let written = stream_then_rename(&tmp, out, export).inspect_err(|e| {
        tracing::error!(
            out = %out.display(),
            error = %e,
            "backup: export failed; discarding the partial artifact"
        );
        let _ = fs::remove_file(&tmp);
    })?;
    tracing::info!(out = %out.display(), bytes = written, "backup: export complete");
    Ok(())
}

/// The fallible body of [`write_artifact`]: export into `tmp`, sync it, rename it over `out`.
fn stream_then_rename(
    tmp: &Path,
    out: &Path,
    export: impl FnOnce(&mut dyn std::io::Write) -> std::result::Result<u64, backup::BackupError>,
) -> Result<u64> {
    let io = |e: std::io::Error| LifecycleError::Io(format!("backup {}: {e}", out.display()));
    let mut writer = std::io::BufWriter::new(fs::File::create(tmp).map_err(io)?);
    let written = export(&mut writer)?;
    let file = writer.into_inner().map_err(|e| io(e.into_error()))?;
    file.sync_all().map_err(io)?;
    fs::rename(tmp, out).map_err(io)?;
    Ok(written)
}

/// Write an evidence log a restore carried back to `path`, verbatim.
///
/// Nothing is written when the artifact carried none. A log already on disk is kept, not
/// overwritten: a restore only adds assets absent locally, so one there is a stray, but it is
/// still evidence, and the artifact's copy stays in the artifact.
///
/// The log is staged in a temporary sibling, flushed, and renamed into place, so a crash leaves
/// either no log or the whole one — never a torn log a retried restore would then keep.
fn restore_evidence_log(path: &Path, bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    if path.exists() {
        tracing::warn!(
            log = %path.display(),
            "backup: an evidence log is already on disk; keeping it over the artifact's copy"
        );
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| LifecycleError::Io(e.to_string()))?;
    }
    let io =
        |e: std::io::Error| LifecycleError::Io(format!("evidence log {}: {e}", path.display()));
    let tmp = crate::library::tmp_path(path);
    {
        let mut file = fs::File::create(&tmp).map_err(io)?;
        std::io::Write::write_all(&mut file, bytes).map_err(io)?;
        file.sync_all().map_err(io)?;
    }
    fs::rename(&tmp, path).map_err(io)?;
    tracing::debug!(log = %path.display(), bytes = bytes.len(), "backup: evidence log restored");
    Ok(())
}

/// What a chain is worth that holds a record its closed epoch did not admit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LateRecords {
    /// It waits, as on the feed.
    Wait,
    /// It stands, with the record still late.
    Stand,
}

/// Whether `records` are the whole verified chain of `asset_id`, in an album `authority` speaks for
/// ([`Workspace::restored_stands`]).
fn chain_stands_under(
    authority: &Authority,
    asset_id: Uuid,
    records: &[ProvenanceRecord],
    directory: &DeviceDirectory,
    late: LateRecords,
) -> std::result::Result<(), ChainFault> {
    let refuse = |why: String| ChainFault {
        why,
        pending: false,
    };
    let last = records.len();
    let head_epoch = records
        .last()
        .map(|record| record.manifest.core.amk_version);
    let mut head = None;
    for (position, record) in records.iter().enumerate() {
        let core = &record.manifest.core;
        if record.asset_id != asset_id
            || core.file_id != asset_id
            || record.prior_provenance_hash != core.prior_provenance_hash
        {
            return Err(refuse(format!("record {position} is not one of its chain")));
        }
        let outcome = judge_under(
            authority,
            &record.manifest,
            &core.ciphertext_hash,
            directory,
            head,
        );
        match outcome {
            VerifyOutcome::Accept => {}
            VerifyOutcome::Pending(PendingReason::NotAdmitted)
                if late == LateRecords::Stand && authority.has_amk(core.amk_version) =>
            {
                tracing::warn!(%asset_id, position, "restore: a record came after its epoch closed; it is restored and waits for the user");
            }
            // Reached only once every signature and the placement have verified, so all that
            // is missing is the content key of an epoch the album has moved past. Every other
            // pending outcome is one the checks did not finish, and refuses the asset.
            VerifyOutcome::Pending(PendingReason::AmkNotYetLocal)
                if position + 1 < last && Some(core.amk_version) < head_epoch => {}
            VerifyOutcome::Pending(reason) => {
                return Err(ChainFault {
                    why: format!("record {position} is pending: {reason:?}"),
                    pending: true,
                });
            }
            VerifyOutcome::TerminalReject(reason) => {
                return Err(refuse(format!("record {position} is refused: {reason:?}")));
            }
        }
        head = Some(record.record_hash());
    }
    if head.is_none() {
        return Err(refuse("its chain is empty".to_owned()));
    }
    // Which records a checkpoint may stand for is the chain's to say, not one record's.
    ProvenanceChain::verify_walk(records)
        .map_err(|error| refuse(format!("its records are no chain: {error}")))?;
    tracing::debug!(%asset_id, records = last, "the asset's chain verified");
    Ok(())
}

/// Why a chain does not stand ([`Workspace::chain_stands`]).
pub(super) struct ChainFault {
    pub(super) why: String,
    /// The checks could not finish, for want of a key or a newer build: nothing is known to be
    /// wrong.
    pub(super) pending: bool,
}

/// What [`Workspace::open_sealed_sidecar`] opens, with `amk_of` for the keys of the album's epochs.
fn open_sealed(
    asset_id: Uuid,
    records: &[ProvenanceRecord],
    blob: &[u8],
    directory: &DeviceDirectory,
    amk_of: impl Fn(u32) -> Option<[u8; 32]>,
) -> std::result::Result<SidecarV1, SealedFault> {
    let refuse = SealedFault::Refused;
    let Some((position, binding)) = records
        .iter()
        .enumerate()
        .rev()
        .map(|(position, rec)| (position, &rec.manifest.core))
        .find(|(_, core)| core.action.binds_metadata_blob())
    else {
        return Err(refuse(
            "no manifest in its chain commits to a metadata blob",
        ));
    };
    if binding.metadata_blob_hash != Some(blob_ciphertext_hash(blob)) {
        return Err(refuse(
            "the metadata blob is not the one its chain commits to",
        ));
    }
    let epoch = binding.amk_version.0;
    let Some(amk) = amk_of(epoch) else {
        return Err(refuse(
            "the album key of the metadata blob's epoch is not held",
        ));
    };
    let Some(nonce) = blob_nonce(blob) else {
        return Err(refuse("the metadata blob is truncated"));
    };
    let blob_key = Amk::from_bytes(amk).derive_blob_key(&asset_id, &nonce);
    let plaintext = open_blob(&blob_key, blob)
        .map_err(|_| refuse("the metadata blob does not open under its album key"))?;
    if newer_schema(&plaintext, SIDECAR_SCHEMA_V1).is_some() {
        return Err(SealedFault::Newer);
    }
    let sidecar = SidecarV1::from_canonical_slice(&plaintext, SIDECAR_SCHEMA_V1)
        .map_err(|_| refuse("the sealed sidecar does not decode"))?;
    if !signed_with_its_record(&sidecar, binding, directory) {
        return Err(refuse("the sealed sidecar's signature does not verify"));
    }
    if !sidecar.is_sealed_by(binding) {
        return Err(refuse(
            "the sealed sidecar names another prior record than its manifest",
        ));
    }
    let depth = ProvenanceChain::of(records.iter().cloned())
        .ok()
        .and_then(|chain| chain.depth_of(position));
    if depth.is_none_or(|depth| sidecar.deepest_write() > depth) {
        return Err(refuse(
            "the sealed sidecar holds a write deeper than its record",
        ));
    }
    if sidecar.uuid != asset_id {
        return Err(refuse("the sealed sidecar describes another asset"));
    }
    tracing::debug!(epoch, "sealed sidecar opened and verified");
    Ok(sidecar)
}

/// Why sealed metadata is not taken over.
#[derive(Debug, Clone, Copy, thiserror::Error)]
enum SealedFault {
    /// A newer version of Capsule wrote it.
    #[error("a newer version of Capsule wrote its metadata; update Capsule, then try again")]
    Newer,
    /// It is not there, or does not stand.
    #[error("{0}")]
    Refused(&'static str),
}

fn sealed_refusal(asset_id: Uuid, why: &str) -> LifecycleError {
    tracing::warn!(%asset_id, why, "the asset's sealed metadata does not stand");
    LifecycleError::RestoredMetadata(format!("asset {asset_id}: {why}"))
}

#[cfg(test)]
pub(super) mod tests;
