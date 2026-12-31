//! One photo in several albums (owner: [Organization — Several Albums]).
//!
//! An **entry** is one album's asset of a photo: its own id, provenance chain, sealed metadata
//! and derivatives. Every entry of a photo names the same original, byte for byte, so the library
//! and the server hold it once. The file key goes with it, wrapped for the album of each entry
//! after the first; nothing in an entry names another album.
//!
//! The owner's devices find the entries of a photo by the digest of its bytes, which each entry's
//! signed metadata holds. So a file that was imported twice is one photo too, whose original is
//! stored twice until its duplicates are removed.
//!
//! [Organization — Several Albums]: https://docs/design/organization/#several-albums

mod carry;

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use capsule_core::crypto::encryption::{
    AssetEncryption, Spent, StreamError, blob_ciphertext_hash, blob_commitment, rederive_asset,
    seal_file_key, seal_metadata_blob,
};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::{Amk, AmkVersion};
use capsule_core::crypto::primitives::{CRYPTO_SUITE_ID, PROTOCOL_VERSION};
use capsule_core::crypto::provenance::{
    ASSET_MANIFEST_VERSION, Action, KeyMode, ManifestCore, ProvenanceChain, ProvenanceRecord,
    WrappedFileKey,
};
use capsule_core::crypto::verify_asset::{
    MetadataBinding, VerifyOutcome, verify_asset_hashed, verify_metadata_binding,
};
use capsule_core::media::{GeneratedDerivative, StillFormat};
use capsule_core::metadata::crdt::{Lww, OrSet};
use capsule_core::sidecar::sidecar_v1::SidecarV1;
use capsule_core::sidecar::{live_region, write_region};
use uuid::Uuid;

pub(super) use self::carry::went_to;
use super::derivatives::{ExistingDerivatives, PreparedStill, StillSource, decode_original};
use super::duplicates::{TextField, left_behind};
use super::held_assets::marked_hidden;
use super::import::{MAX_HELD_STILL_BYTES, OriginalOwner, read_head};
use super::{
    AssetState, LifecycleError, Result, SealedMetadata, Workspace, asset_is_deleted, now_rfc3339,
    original_error,
};
use crate::decoder::SystemDecoder;
use crate::exif::ExifExtract;

/// One album's entry of a photo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhotoEntry {
    /// The entry's own asset id.
    pub asset_id: Uuid,
    /// The album it is in.
    pub album_id: Uuid,
    /// Whether the entry is in the trash. The others are not affected.
    pub trashed: bool,
}

/// What [`Workspace::add_to_album`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddedEntry {
    /// The photo's entry in the album.
    pub asset_id: Uuid,
    /// `false` when the album already had the photo, and nothing was written.
    pub created: bool,
}

/// What [`Workspace::move_to_album`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedEntry {
    /// The photo's entry in the album.
    pub asset_id: Uuid,
    /// `false` when the album already had the photo.
    pub created: bool,
    /// Set when the album had the photo from elsewhere, so that the moved one went to the trash:
    /// the fields in which that one says something the entry does not. They are in the trash
    /// alone.
    pub trashed: Option<Vec<TextField>>,
}

/// What a create over an original that is already sealed is made from.
pub(super) struct WrappedCreate<'a> {
    pub(super) asset_id: Uuid,
    pub(super) album_id: Uuid,
    /// Any record of an asset that holds the original.
    pub(super) original: &'a ManifestCore,
    pub(super) file_key: &'a [u8; 32],
    /// The original's plaintext.
    pub(super) media: &'a Path,
    pub(super) ext: &'a str,
    pub(super) capture_utc: i64,
    /// The metadata to sign and seal. Its signature is replaced.
    pub(super) sidecar: SidecarV1,
    /// Every key `asset_id` has sealed a derivative with.
    pub(super) sealed: Vec<(AmkVersion, Hash32)>,
    /// Every sealing of `asset_id`'s metadata.
    pub(super) metadata: Spent,
}

impl Workspace {
    /// Every entry of the photo `asset_id` is an entry of, itself included, in id order: the
    /// oldest entry first. Empty for an unknown id.
    #[must_use]
    pub fn photo_entries(&self, asset_id: &Uuid) -> Vec<PhotoEntry> {
        let Some(asset) = self.assets.get(asset_id) else {
            return Vec::new();
        };
        let digest = asset.sidecar.hash;
        // The catalog has an index on the digest. What it names is checked against the signed
        // metadata, and it is only passed over when it cannot be read.
        let ids: Vec<Uuid> = match self.library.db.ids_by_hash(&digest.to_hex()) {
            // An entry without a row is found among the assets alone.
            Ok(_) if self.lacks_rows() => self.assets.keys().copied().collect(),
            Ok(ids) => ids.iter().filter_map(|id| id.parse().ok()).collect(),
            Err(error) => {
                tracing::warn!(%asset_id, %error, "the catalog was not read; every asset is looked at");
                self.assets.keys().copied().collect()
            }
        };
        let identity = self.photo_identity(asset);
        let mut entries: Vec<PhotoEntry> = ids
            .iter()
            .filter_map(|id| self.assets.get(id))
            // An attached file that was put into an album by itself is attached to nothing there.
            .filter(|other| {
                self.photo_identity(other) == identity
                    || other.sidecar.is_copy_of(asset_id)
                    || asset.sidecar.is_copy_of(&other.asset_id)
            })
            .map(|asset| PhotoEntry {
                asset_id: asset.asset_id,
                album_id: asset.album_id,
                trashed: asset_is_deleted(asset),
            })
            .collect();
        entries.sort_unstable_by_key(|entry| entry.asset_id);
        entries
    }

    /// The albums the photo of `asset_id` is in, the trash left out, in the order the photo was
    /// put in them.
    #[must_use]
    pub fn photo_albums(&self, asset_id: &Uuid) -> Vec<Uuid> {
        self.photo_entries(asset_id)
            .iter()
            .filter(|entry| !entry.trashed)
            .map(|entry| entry.album_id)
            .collect()
    }

    /// One entry of each photo in `assets`, in the order given: the first of its entries there.
    /// What a list of photos shows where it is not a list of one album.
    #[must_use]
    pub fn one_per_photo(&self, assets: impl IntoIterator<Item = Uuid>) -> Vec<Uuid> {
        let mut seen = std::collections::HashSet::new();
        assets
            .into_iter()
            .filter(|id| {
                self.assets
                    .get(id)
                    .is_none_or(|asset| seen.insert(self.photo_identity(asset)))
            })
            .collect()
    }

    /// Put the photo of `asset_id` in `album_id` as well: a new entry there, over the same stored
    /// original, whose file key is wrapped for that album. It starts with what the user wrote on
    /// `asset_id`, but for its stack, and from then on the two are edited apart. The files attached to
    /// `asset_id` get entries beside it, and so do those that it left in the trash
    /// ([`left_behind`](Self::left_behind)).
    ///
    /// An album that has the photo already answers its entry and nothing is written, so a caller
    /// that was cut off asks again.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an unknown asset or album, [`LifecycleError::InTrash`]
    /// for an asset in the trash, [`LifecycleError::AlbumReadOnly`] when this device cannot write
    /// to both albums, [`LifecycleError::OriginalNotHere`] when the original is only on the
    /// server, and [`LifecycleError::CiphertextMismatch`] when the one here changed on disk.
    #[tracing::instrument(skip(self), fields(asset_id = %asset_id, album_id = %album_id))]
    pub fn add_to_album(&mut self, asset_id: &Uuid, album_id: Uuid) -> Result<AddedEntry> {
        self.ensure_editable(asset_id)?;
        self.album(&album_id)?.write_tier_signer()?;
        if !self.is_trashed(asset_id) {
            // What stays in the trash all the same gets a copy in the album.
            if let Err(error) = self.bring_left_behind(asset_id) {
                tracing::warn!(%asset_id, %error, "a file that a photo left behind could not be brought before it goes into an album");
            }
        }
        let source = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        if let Some(held) = self
            .photo_entries(asset_id)
            .into_iter()
            .find(|entry| entry.album_id == album_id && !entry.trashed)
        {
            tracing::debug!(entry = %held.asset_id, "the album has the photo already");
            self.carry_attached(asset_id, &held.asset_id)?;
            return Ok(AddedEntry {
                asset_id: held.asset_id,
                created: false,
            });
        }
        if asset_is_deleted(source) {
            return Err(LifecycleError::InTrash(*asset_id));
        }
        self.album(&source.album_id)?.write_tier_signer()?;
        Ok(AddedEntry {
            asset_id: self.new_entry(asset_id, album_id)?,
            created: true,
        })
    }

    /// Make an entry in `album_id` over the original of `asset_id`, whatever the album has, with the
    /// files attached to it.
    pub(super) fn new_entry(&mut self, asset_id: &Uuid, album_id: Uuid) -> Result<Uuid> {
        let entry = self.new_entry_on(asset_id, album_id, None)?;
        self.carry_attached(asset_id, &entry)?;
        Ok(entry)
    }

    /// Make an entry of `asset_id` alone in `album_id`, attached to `photo`.
    pub(super) fn new_entry_on(
        &mut self,
        asset_id: &Uuid,
        album_id: Uuid,
        photo: Option<Uuid>,
    ) -> Result<Uuid> {
        let mut source = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?
            .clone();
        // The stack that hides the source does not go along. Marked before the copy is made, which gives
        // what it takes the depth of its own first record.
        if self.is_hidden(asset_id) && !marked_hidden(&source) {
            let stamp = self.next_stamp(asset_id)?;
            source.sidecar.hidden.set(true, stamp);
        }
        let from = self.album(&source.album_id)?;
        let original = source
            .chain
            .records()
            .last()
            .expect("provenance chain is never empty")
            .manifest
            .core
            .clone();
        let file_key = self.original_file_key(from, &original)?;
        let media = self.media_path(&source);
        let entry_id = Uuid::now_v7();
        let epoch = AmkVersion(self.album(&album_id)?.current_epoch);
        let mut sidecar = source.sidecar.copied_to(entry_id);
        sidecar.attached_to = self.attached_register(photo);
        let (entry, derivatives) = self.seal_wrapped_create(WrappedCreate {
            asset_id: entry_id,
            album_id,
            original: &original,
            file_key: &file_key,
            media: &media,
            ext: &source.ext,
            capture_utc: source.capture_utc,
            sidecar,
            sealed: Vec::new(),
            metadata: Spent::new(epoch),
        })?;

        let owner = self
            .recorded_owner(asset_id)
            .unwrap_or(OriginalOwner::Device);
        self.link_original(&media, &entry)?;
        self.write_staged_asset(&entry, super::import::OriginalToWrite::Placed)?;
        self.persist_derivatives(&entry, &derivatives);
        // The entry is filed with its source, so what tells the folder of the one tells the other's.
        let indexed = if self.folder_is_told(&source) {
            let bytes = usize::try_from(original.plaintext_size).unwrap_or(usize::MAX);
            self.index_asset_with_original(&entry, bytes, owner)
        } else {
            tracing::debug!(entry = %entry_id, "index: no row for this original; nothing names the folder of its photo");
            self.index_asset_row(&entry)
        };
        if let Err(error) = indexed {
            // Its files are written, so the album has the photo whatever becomes of the row.
            tracing::error!(entry = %entry_id, %error, "the entry has no index row; the next edit, import or open writes it");
            self.note_missing_rows();
        }
        self.assets.insert_written(entry);
        tracing::info!(
            entry = %entry_id,
            from_album = %source.album_id,
            derivatives = derivatives.len(),
            "the photo has an entry in another album"
        );
        Ok(entry_id)
    }

    /// Move the photo of `asset_id` to `album_id`: it gets an entry there
    /// ([`add_to_album`](Self::add_to_album)), leaves the stack it was in, and a signed departure
    /// ends `asset_id` in its own album. The departure says that the photo left, and not where to.
    ///
    /// The entry comes first, so a move that was cut off leaves the photo in both albums and never
    /// in neither. Asked again, it goes on from what it finds: what was written on `asset_id` since
    /// goes to the entry with the departure, and once the photo is where it should be it changes
    /// nothing. Two devices that move one photo to different albums leave it in both of those.
    ///
    /// An album may have the photo from elsewhere: imported there, or added from a third album.
    /// That entry is not `asset_id`'s to change, so `asset_id` then goes to the trash as any deleted
    /// photo does, where the user sees it with all that was written on it, and the result says what
    /// that entry does not ([`MovedEntry::trashed`]).
    ///
    /// # Errors
    ///
    /// Those of [`add_to_album`](Self::add_to_album).
    #[tracing::instrument(skip(self), fields(asset_id = %asset_id, album_id = %album_id))]
    pub fn move_to_album(&mut self, asset_id: &Uuid, album_id: Uuid) -> Result<MovedEntry> {
        let asset = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        let trashed = asset_is_deleted(asset);
        if asset.album_id == album_id && !trashed {
            return Ok(MovedEntry {
                asset_id: *asset_id,
                created: false,
                trashed: None,
            });
        }
        // What the entry needs nothing of when the album has the photo already, the departure does.
        self.album(&asset.album_id)?.write_tier_signer()?;
        let stacked = asset
            .sidecar
            .stack_membership
            .get()
            .is_some_and(Option::is_some);
        let entry = self.add_to_album(asset_id, album_id)?;
        let mut left = None;
        if !trashed {
            if stacked {
                let left = self.set_stack_membership(asset_id, None);
                self.unless_written(left, |ws| {
                    ws.assets[asset_id].sidecar.stack_membership.get() == Some(&None)
                })?;
            }
            if self.assets[&entry.asset_id].sidecar.is_copy_of(asset_id) {
                // The entry takes the edits in the write that says they left.
                let departed = self.departed(asset_id, &entry.asset_id)?;
                let left = self.commit_states(vec![departed]);
                self.unless_written(left, |ws| asset_is_deleted(&ws.assets[asset_id]))?;
            } else {
                let fields = left_behind(
                    &self.assets[&entry.asset_id].sidecar,
                    &self.assets[asset_id].sidecar,
                );
                tracing::info!(
                    ?fields,
                    "the album has the photo from elsewhere; this one goes to the trash"
                );
                let deleted = self.soft_delete(asset_id, None);
                self.unless_written(deleted, |ws| asset_is_deleted(&ws.assets[asset_id]))?;
                left = Some(fields);
            }
            tracing::info!(entry = %entry.asset_id, "the photo moved to another album");
        }
        Ok(MovedEntry {
            asset_id: entry.asset_id,
            created: entry.created,
            trashed: left,
        })
    }

    /// `result` of a write, and no error where only the index failed and `is_written` finds the write in
    /// the signed files. A move that stopped there would leave the photo in both albums.
    fn unless_written(
        &self,
        result: Result<()>,
        is_written: impl FnOnce(&Self) -> bool,
    ) -> Result<()> {
        match result {
            Err(LifecycleError::Db(_)) if is_written(self) => Ok(()),
            result => result,
        }
    }

    /// The path of an original on this device whose bytes hash to `digest`: that of another entry
    /// of the photo.
    pub(super) fn entry_original(&self, digest: &Hash32) -> Option<std::path::PathBuf> {
        self.assets
            .values()
            .filter(|asset| asset.sidecar.hash == *digest)
            .map(|asset| self.media_path(asset))
            .find(|path| path.is_file())
    }

    /// Give `entry` the original at `media`, which is another entry's: a second name for the same
    /// file where the filesystem has them, and a copy where it does not. Neither is ever written
    /// in place, and removing one name leaves the other.
    pub(super) fn link_original(&self, media: &Path, entry: &AssetState) -> Result<()> {
        let target = self.media_path(entry);
        super::import::create_dir_durable(target.parent().expect("a media path has a shard"))?;
        match fs::hard_link(media, &target) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Err(original_error(entry.asset_id, &error))
            }
            Err(error) => {
                tracing::debug!(%error, "no hard link here; copying the original");
                self.place_original_from(entry, media, entry.sidecar.hash)
                    .map(|_| ())
            }
        }
    }

    /// The regions of `source`, each under a new id with its labels added anew.
    pub(super) fn regions_anew(
        &mut self,
        source: &SidecarV1,
        stamp: &capsule_core::metadata::crdt::Stamp,
    ) -> capsule_core::sidecar::Regions {
        let mut regions = capsule_core::sidecar::Regions::new();
        for region in source.regions.values().filter_map(live_region) {
            let mut region = region.clone();
            let labels = region.labels.value();
            region.labels = OrSet::new();
            for label in labels {
                region.labels.add(label, self.counter.issue());
            }
            let mut register = Lww::new();
            write_region(&mut register, Some(region), stamp.clone());
            regions.insert(Uuid::now_v7(), register);
        }
        regions
    }

    /// Sign and seal the `create` of an asset whose original is sealed already: the key goes in
    /// wrapped for the album, and the metadata and derivatives are sealed anew. Verified whole,
    /// and nothing of it is written.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::CiphertextMismatch`] when the plaintext is no longer the original's.
    pub(super) fn seal_wrapped_create(
        &self,
        req: WrappedCreate<'_>,
    ) -> Result<(AssetState, Vec<GeneratedDerivative>)> {
        let WrappedCreate {
            asset_id,
            album_id,
            original,
            file_key,
            media,
            ext,
            capture_utc,
            mut sidecar,
            sealed,
            mut metadata,
        } = req;
        let album = self.album(&album_id)?;
        let write_tier = album.write_tier_signer()?;
        let epoch = AmkVersion(album.current_epoch);
        let amk = Amk::from_bytes(album.amks[&epoch.0]);

        let (enc, still) = self.reread_original(asset_id, original, file_key, media, ext)?;
        let source = StillSource {
            plaintext: &still,
            size: enc.plaintext_size,
            ext,
            src: media,
            exif: &ExifExtract::default(),
        };
        let decoded = decode_original(&source, original);
        let PreparedStill { derivatives, .. } = self.prepare_still_with(
            decoded,
            asset_id,
            album_id,
            &amk,
            &enc,
            ExistingDerivatives {
                heads: HashMap::new(),
                sealed,
            },
        )?;
        drop(still);

        sidecar.sign(self.author(), self.device_signer.as_ref())?;
        let sidecar_bytes = sidecar.to_canonical_vec();
        let (metadata_blob, blob_key) =
            seal_metadata_blob(&amk, &asset_id, &sidecar_bytes, &mut metadata)?;

        let named = original.stream_id().key_epoch;
        let core = ManifestCore {
            version: ASSET_MANIFEST_VERSION.into(),
            crypto_suite_id: CRYPTO_SUITE_ID,
            protocol_version: PROTOCOL_VERSION.into(),
            file_id: asset_id,
            album_id,
            amk_version: epoch,
            ciphertext_hash: enc.ciphertext_hash,
            plaintext_size: enc.plaintext_size,
            chunk_size: enc.chunk_size,
            nonce_prefix: enc.nonce_prefix,
            key_commitment: enc.key_commitment,
            chunk_root: enc.chunk_root,
            key_mode: KeyMode::Wrapped,
            wrapped_file_key: Some(WrappedFileKey(seal_file_key(&amk, &asset_id, file_key))),
            key_epoch: None,
            departed: None,
            sealed_epoch: (named != capsule_core::crypto::encryption::NO_EPOCH)
                .then_some(AmkVersion(named)),
            metadata_blob_hash: Some(blob_ciphertext_hash(&metadata_blob)),
            metadata_key_commitment: blob_commitment(&metadata_blob),
            created_by_user: self.account.user_id,
            created_by_device: self.account.device.device_id,
            client_version: self.client_version.clone(),
            timestamp: now_rfc3339(),
            action: Action::Create,
            prior_provenance_hash: None,
            retention_until: None,
            upgraded_from: None,
            checkpoint: None,
            unknown: Default::default(),
        };
        let manifest = core.sign(self.device_signer.as_ref(), write_tier)?;
        let mut chain = ProvenanceChain::new();
        chain
            .append(ProvenanceRecord::new(asset_id, manifest.clone(), None))
            .map_err(|e| LifecycleError::Cbor(format!("chain: {e}")))?;

        let outcome = verify_asset_hashed(
            &manifest,
            &enc.ciphertext_hash,
            &self.directory,
            self.authority(&album_id)?,
            None,
        );
        if outcome != VerifyOutcome::Accept {
            return Err(LifecycleError::SelfVerify(outcome));
        }
        let binding = verify_metadata_binding(&manifest, &metadata_blob, &blob_key, &sidecar_bytes);
        if binding != MetadataBinding::Bound {
            return Err(LifecycleError::MetadataUnbound(binding));
        }

        let stack = sidecar
            .stack_membership
            .get()
            .and_then(Option::as_ref)
            .map(super::StackPlacement::from_membership);
        let asset = AssetState {
            asset_id,
            album_id,
            ext: ext.to_owned(),
            capture_utc,
            chain,
            sidecar,
            metadata_blob: SealedMetadata::new(metadata_blob),
            stack,
        };
        Ok((asset, derivatives))
    }

    /// Read the original at `media` through once: it must seal to exactly what `original` names.
    /// Returned with the whole of a still the decoder takes, or the head of anything else.
    fn reread_original(
        &self,
        asset_id: Uuid,
        original: &ManifestCore,
        file_key: &[u8; 32],
        media: &Path,
        ext: &str,
    ) -> Result<(AssetEncryption, Vec<u8>)> {
        let failed = |e: io::Error| original_error(asset_id, &e);
        let mut file = fs::File::open(media).map_err(failed)?;
        let mut still = read_head(&mut file).map_err(failed)?;
        file.seek(SeekFrom::Start(0)).map_err(failed)?;
        let enc = rederive_asset(
            file_key,
            original.stream_id(),
            &original.ciphertext_hash,
            io::BufReader::new(&mut file),
            io::sink(),
        )
        .map_err(|error| match error {
            StreamError::NotTheRecorded => {
                tracing::error!(%asset_id, media = %media.display(), "the original on disk is no longer the signed one; no entry is made of it");
                LifecycleError::CiphertextMismatch(asset_id)
            }
            StreamError::Io(error) => original_error(asset_id, &error),
            other => LifecycleError::Io(format!("{}: {other}", media.display())),
        })?;
        let decodable = StillFormat::detect(&still, ext).is_some_and(SystemDecoder::reads);
        if decodable && enc.plaintext_size <= MAX_HELD_STILL_BYTES {
            file.seek(SeekFrom::Start(0)).map_err(failed)?;
            still.clear();
            file.read_to_end(&mut still).map_err(failed)?;
        }
        Ok((enc, still))
    }
}

#[cfg(test)]
mod tests;
