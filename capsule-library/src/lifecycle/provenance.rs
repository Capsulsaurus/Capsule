//! The append-only provenance chain: signing a lifecycle manifest, appending it under the
//! sealing order (re-signing + re-sealing the sidecar), and the `verify_asset` self-check.

use std::collections::BTreeMap;
use std::fs;

use capsule_core::crypto::encryption::{
    blob_ciphertext_hash, blob_commitment, rederive_asset_vec, seal_metadata_blob,
};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::{Amk, AmkVersion};
use capsule_core::crypto::provenance::{
    Action, AssetManifest, Checkpoint, ManifestCore, ProvenanceRecord,
};
use capsule_core::crypto::verify_asset::{
    MetadataBinding, RejectReason, VerifyOutcome, verify_metadata_binding,
};
use capsule_core::metadata::crdt::{AddId, Stamp};
use capsule_core::sidecar::SidecarV1;
use uuid::Uuid;

use super::held_assets::stack_of;
use super::{
    AlbumKeys, AssetState, LifecycleError, Result, SealedMetadata, Workspace, now_rfc3339,
    original_error,
};

/// What a `delete` says beside its action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Deletion {
    /// The signed `retention_until`.
    pub(super) until: String,
    /// The link to the entry the photo went to in another album
    /// ([`ManifestCore::departed`](capsule_core::crypto::provenance::ManifestCore::departed)).
    pub(super) departed: Option<Uuid>,
}

impl Workspace {
    /// Build a signed lifecycle manifest for `asset`, sharing the create manifest's content
    /// fields. Used for metadata-update / delete / trash-restore. `metadata_blob` is the fresh
    /// blob a metadata-update sealed and `None` for delete / trash-restore: what the manifest
    /// says of a blob is never inherited from `base`.
    ///
    /// # Who a continuation names, and why it cannot be the creator
    ///
    /// `created_by_user` / `created_by_device` name the **signer of this record**, re-minted per
    /// write like `timestamp` and `client_version` — never inherited from `base`.
    ///
    /// That is not a preference, it is what
    /// `verify_asset` requires: it resolves
    /// `created_by_device` *inside `created_by_user`'s* published directory (step 6) and then
    /// verifies `device_sig` under **that entry's** key (step 8). A record naming a device that
    /// did not sign it fails step 8 and is unverifiable by every reader. Inheriting the pair
    /// therefore broke the ordinary two-device case — device B deleting an asset created on
    /// device A produced a manifest claiming A and signed by B — as well as every write by a
    /// shared album's member.
    ///
    /// Album authority is a separate check and is unaffected: step 10 verifies `write_sig`
    /// under the epoch's attested write-tier key, so naming the acting member as this record's
    /// author does not weaken the owner's album.
    ///
    /// The asset's original creator stays recoverable where it always was — the `create` record
    /// at the head of the provenance chain, which is append-only.
    #[expect(
        clippy::too_many_arguments,
        reason = "each is one signed field of the manifest"
    )]
    fn sign_lifecycle(
        &self,
        album: &AlbumKeys,
        base: &ManifestCore,
        action: Action,
        prior: Option<Hash32>,
        deletion: Option<Deletion>,
        metadata_blob: Option<&[u8]>,
        checkpoint: Option<Checkpoint>,
    ) -> Result<AssetManifest> {
        let amk_version = AmkVersion(album.current_epoch);
        // A replacement derives its key at its own epoch; every other action keeps the file.
        let kept = (action != Action::Replace).then(|| base.file_key_epoch());
        let core = ManifestCore {
            action,
            amk_version,
            key_epoch: kept.filter(|epoch| *epoch != amk_version),
            prior_provenance_hash: prior,
            departed: deletion.as_ref().and_then(|deletion| deletion.departed),
            retention_until: deletion.map(|deletion| deletion.until),
            metadata_blob_hash: metadata_blob.map(blob_ciphertext_hash),
            metadata_key_commitment: metadata_blob.and_then(blob_commitment),
            checkpoint,
            timestamp: now_rfc3339(),
            // This record's signer, not the asset's creator — see the doc comment above. The
            // same pair every create path writes (`import.rs`, `drops.rs`, `drop/mod.rs`), for
            // the same reason: it is the device whose DSK signs the bytes below.
            created_by_user: self.account.user_id,
            created_by_device: self.account.device.device_id,
            // Each write records the exact client build that produced *this* record, not
            // the creator's — so an edit by a different client identifies itself in the chain.
            client_version: self.client_version.clone(),
            ..base.clone()
        };
        Ok(core.sign(self.device_signer.as_ref(), album.write_tier_signer()?)?)
    }

    /// Run `verify_asset` for a managed asset (regenerating its ciphertext deterministically).
    pub fn verify(&self, asset_id: &Uuid) -> Result<VerifyOutcome> {
        let asset = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        let album = self.album(&asset.album_id)?;
        let head = &asset
            .chain
            .records()
            .last()
            .expect("provenance chain is never empty")
            .manifest;
        let plaintext =
            fs::read(self.media_path(asset)).map_err(|e| original_error(*asset_id, &e))?;
        // The head's `key_mode` / `wrapped_file_key` are read before they are verified, so a
        // tampered pair must not surface as an `Err`: a wrapped key that does not open (or a
        // `wrapped` head with none) yields no regenerated ciphertext, and `verify_asset` then
        // rejects it like any other content the signed manifest does not commit to. A missing
        // epoch key is local state, not tamper, and stays an error.
        let ciphertext = match self.original_file_key(album, &head.core) {
            Ok(file_key) => rederive_asset_vec(
                &file_key,
                head.core.stream_id(),
                &head.core.ciphertext_hash,
                &plaintext,
            )
            .ok(),
            Err(LifecycleError::Crypto(e)) => {
                tracing::warn!(
                    asset_id = %asset_id,
                    error = %e,
                    "the head's file key does not open; verifying it against no ciphertext"
                );
                None
            }
            Err(e) => return Err(e),
        };

        // Walk the whole chain forward; the head is what enters the trusted set.
        let prior = asset
            .chain
            .records()
            .len()
            .checked_sub(2)
            .map(|i| asset.chain.records()[i].record_hash());
        let outcome = self.judge_record(
            &asset.album_id,
            head,
            &capsule_core::crypto::hash::hash_bytes(ciphertext.as_deref().unwrap_or_default()),
            &self.directory,
            prior,
        )?;
        // No STREAM ciphertext is empty, so an accept here is unreachable; refuse it anyway
        // rather than accept content that was never regenerated.
        Ok(match (ciphertext, outcome) {
            (None, VerifyOutcome::Accept) => {
                VerifyOutcome::TerminalReject(RejectReason::CiphertextHashMismatch)
            }
            (_, outcome) => outcome,
        })
    }

    /// The stamp of a register write that `asset_id`'s next record seals: its depth is that
    /// record's position in the chain.
    pub(super) fn next_stamp(&self, asset_id: &Uuid) -> Result<Stamp> {
        let asset = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        Ok(self.document_stamp(asset.chain.depth() + 1))
    }

    /// The stamp of a write by this device, now, at `depth`: the version of the document that
    /// carries it.
    pub(super) fn document_stamp(&self, depth: u64) -> Stamp {
        Stamp::new(depth, now_rfc3339(), self.account.device.device_id)
    }

    /// Append one signed record to `asset_id`'s chain and write the asset: `mutate_sidecar`
    /// edits the sidecar of an action that binds one. When the write fails the asset is as it
    /// was, here and on disk.
    pub(super) fn append_lifecycle(
        &mut self,
        asset_id: &Uuid,
        action: Action,
        deletion: Option<Deletion>,
        mutate_sidecar: impl FnOnce(&mut SidecarV1, AddId),
    ) -> Result<()> {
        let next = self.next_state(asset_id, action, deletion, mutate_sidecar)?;
        self.commit_states(vec![next])
    }

    /// Write every asset of `next` as one ([`Self::commit_signed_artifacts`]), then hold and
    /// index them. An edit of an asset that a move left behind goes to the entry its photo went
    /// to in the same write ([`Self::with_heirs`]), and the files attached to a photo follow it into
    /// and out of the trash ([`Self::with_attached`]).
    pub(super) fn commit_states(&mut self, next: Vec<AssetState>) -> Result<()> {
        let next = self.with_stacks_hidden(next)?;
        let next = self.with_attached(next)?;
        let next = self.with_heirs(next)?;
        let photos: Vec<Uuid> = next.iter().map(|asset| asset.asset_id).collect();
        self.write_states(next)?;
        // What was asked for is written. The next write tries these again.
        if let Err(error) = self.copy_left_behind(&photos) {
            tracing::warn!(%error, "a file that a photo left behind could not be copied to it");
        }
        Ok(())
    }

    /// [`Self::commit_states`] of what another device signed. That device signed for the attached
    /// files too, and its records of them come on their own: signed here as well, every device would
    /// add a delete of its own to each file.
    pub(super) fn commit_adopted(&mut self, next: Vec<AssetState>) -> Result<()> {
        let next = self.with_heirs(next)?;
        self.write_states(next)
    }

    /// [`Self::commit_states`] of `next` and nothing else.
    pub(super) fn write_states(&mut self, next: Vec<AssetState>) -> Result<()> {
        self.commit_signed_artifacts(&next.iter().collect::<Vec<_>>())?;
        let mut ids: Vec<Uuid> = next.iter().map(|asset| asset.asset_id).collect();
        let mut stacks: BTreeMap<Uuid, bool> = BTreeMap::new();
        for asset in &next {
            let before = self.assets.get(&asset.asset_id).and_then(stack_of);
            for stack in [before, stack_of(asset)].into_iter().flatten() {
                stacks.insert(stack, self.assets.has_hidden(&stack));
            }
        }
        for asset in next {
            self.assets.insert_written(asset);
        }
        // The rows of the others in a stack say whether it is hidden too.
        for (stack, was_hidden) in stacks {
            if self.assets.has_hidden(&stack) != was_hidden {
                let others = self.assets.ids_of(&stack).into_iter();
                let others: Vec<Uuid> = others.filter(|id| !ids.contains(id)).collect();
                ids.extend(others);
            }
        }
        let left = self.assets.take_left();
        let written = self.library.db.with_transaction(|| {
            ids.iter()
                .try_for_each(|id| self.write_asset_row(&self.assets[id]))?;
            left.iter()
                .try_for_each(|stack| self.show_one_of(stack).map(|_| ()))
        });
        if let Err(error) = written {
            tracing::error!(%error, assets = ids.len(), "the edit is written, but not its index rows; the next edit, import or open writes them");
            self.note_refused_rows(&ids);
            return Err(LifecycleError::Db(error.to_string()));
        }
        self.forget_refused_rows(&ids);
        // The index takes rows, so those it did not take before are written too. Nothing is to do
        // while none is missing.
        self.settle_index();
        Ok(())
    }

    /// `asset_id` with one more signed record: the state [`Self::commit_states`] writes. The
    /// held asset is untouched.
    pub(super) fn next_state(
        &mut self,
        asset_id: &Uuid,
        action: Action,
        deletion: Option<Deletion>,
        mutate_sidecar: impl FnOnce(&mut SidecarV1, AddId),
    ) -> Result<AssetState> {
        self.ensure_editable(asset_id)?;
        let mut asset = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?
            .clone();
        let album_id = asset.album_id;
        // Sealing order (1): the prior head `H` is this asset's current chain head.
        let prior = asset.chain.head();
        let base = asset
            .chain
            .records()
            .last()
            .expect("provenance chain is never empty")
            .manifest
            .core
            .clone();
        let binds = action.binds_metadata_blob();
        // The write is authorized at the album's epoch and not at the one the original was sealed
        // in, whose write key may be held by somebody who was removed since.
        let (epoch, album_amk) = {
            let album = self.album(&album_id)?;
            let epoch = album.current_epoch;
            (epoch, Amk::from_bytes(album.amks[&epoch]))
        };
        // Set by the metadata-bearing branch to the new blob and its derived key (nonce-folded),
        // for the binding self-check below.
        let mut sealed: Option<(Vec<u8>, [u8; 32])> = None;

        // Before the first edit replaces the blob the create binds, keep it: an upload carries
        // the create, and only these bytes answer its `metadata_blob_hash`. Written before
        // anything of the edit is, so a failure here leaves the asset untouched.
        if binds {
            self.keep_create_metadata_blob(asset_id)?;
        }

        // Sealing order (2)+(3) for a metadata-bearing action: mutate + re-sign the sidecar with
        // `provenance_chain_hash = H`, then re-seal it under a fresh nonce folded into the blob
        // key (refusing every key and nonce the blob has had).
        // `delete` / `trash-restore` mint no new blob, so the sidecar and its stored blob are
        // left as the last metadata-bearing write produced them (their manifests commit to no
        // blob).
        if binds {
            let add_id = self.counter.issue();
            let author = self.author();
            // Every sealing of this blob so far: none of them is drawn again.
            let mut spent = asset.chain.spent_metadata(AmkVersion(epoch));
            mutate_sidecar(&mut asset.sidecar, add_id);
            asset.sidecar.provenance_chain_hash = prior;

            asset.sidecar.sign(author, self.device_signer.as_ref())?;
            let (blob, blob_key) = seal_metadata_blob(
                &album_amk,
                asset_id,
                &asset.sidecar.to_canonical_vec(),
                &mut spent,
            )?;
            sealed = Some((blob, blob_key));
        }

        // An edit of a long chain also stands for the edits before it, so a server may let them go.
        let checkpoint = (action == Action::MetadataUpdate)
            .then(|| asset.chain.due_checkpoint(self.account.user_id))
            .flatten();
        if let Some(checkpoint) = &checkpoint {
            tracing::info!(%asset_id, replaced = checkpoint.replaced.len(), "this edit is a checkpoint of its chain");
        }

        // Sealing order (4): build + sign the manifest with `prior_provenance_hash = H` over
        // the blob from (3); append it as the new chain head.
        let album = self.album(&album_id)?;
        let manifest = self.sign_lifecycle(
            album,
            &base,
            action,
            prior,
            deletion,
            sealed.as_ref().map(|(blob, _)| blob.as_slice()),
            checkpoint,
        )?;
        asset
            .chain
            .append(ProvenanceRecord::new(*asset_id, manifest.clone(), prior))
            .map_err(|e| LifecycleError::Cbor(format!("chain: {e}")))?;

        // Self-check the metadata↔manifest binding for a metadata-bearing write, enforcement on.
        if let Some((blob, blob_key)) = sealed {
            let binding = verify_metadata_binding(
                &manifest,
                &blob,
                &blob_key,
                &asset.sidecar.to_canonical_vec(),
            );
            if binding != MetadataBinding::Bound {
                return Err(LifecycleError::MetadataUnbound(binding));
            }
            asset.metadata_blob = SealedMetadata::new(blob);
        }

        // Only the signed artifacts are written after this: a lifecycle write never changes the
        // original, so it neither reads nor rewrites it — a caption edit on a multi-gigabyte
        // video touches the sidecar, the chain, and the blob, and nothing else.
        Ok(asset)
    }

    /// Keep the metadata blob `asset_id`'s `create` binds when the library still holds it as
    /// the asset's current blob, which is exactly until the first metadata-bearing edit. A
    /// create that binds no blob, a blob an earlier edit already moved aside, and a library
    /// written before the blob was kept (whose current blob no longer answers the create) keep
    /// nothing.
    ///
    /// Called before anything replaces the current blob, so it is also what refuses that when the
    /// file is not the one this library knows.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::MetadataChanged`], with nothing written, and the failure of the write.
    pub(super) fn keep_create_metadata_blob(&self, asset_id: &Uuid) -> Result<()> {
        let asset = &self.assets[asset_id];
        let bound = asset
            .chain
            .records()
            .first()
            .expect("provenance chain is never empty")
            .manifest
            .core
            .metadata_blob_hash;
        let current = self.sealed_metadata_of(asset)?;
        match bound {
            Some(bound) if asset.metadata_blob.hash() == Some(bound) => {
                self.write_create_metadata_blob(asset, &current)
            }
            _ => {
                tracing::trace!(
                    asset_id = %asset_id,
                    create_binds_blob = bound.is_some(),
                    "the create's metadata blob is not the current one; nothing to keep"
                );
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests;
