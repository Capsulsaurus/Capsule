//! The signed import path: EXIF scan, encrypt, sign the create manifest, seal the sidecar,
//! self-verify, and write through to the queryable index.
//!
//! This file is the entry points and the order of the steps. `read` takes a file as far as it goes
//! without the workspace, `metadata` resolves what is recorded of it, `seal` seals, signs and verifies,
//! and `write` puts the files into the library. `index` writes the rows, `observe` tells how far an import
//! is, and `release` lets go of a source that was moved, once the server holds the asset.
//!
//! One deletion of a source is in this file and not in `release`: where `move_source` is set without
//! `defer_source_release`, `commit_signed_create` deletes the source after the local commit and asks no
//! server. The executor and the streaming import always defer.

mod content_type;
mod index;
mod metadata;
mod observe;
mod read;
mod release;
mod seal;
mod write;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use capsule_core::crypto::keys::Amk;
use capsule_core::crypto::primitives::CRYPTO_SUITE_ID;
use capsule_core::sidecar::sidecar_v1::{SIDECAR_SCHEMA_V1, SidecarV1};
use uuid::Uuid;

#[cfg(test)]
pub(super) use self::content_type::TYPES_BY_EXTENSION;
pub(super) use self::content_type::content_type_for;
use self::content_type::video_derivatives_deferred;
pub(crate) use self::content_type::video_type_of;
pub(super) use self::index::OriginalOwner;
pub(crate) use self::metadata::folded_source;
use self::metadata::{Recorded, resolve, stack_membership_register};
pub(crate) use self::read::{
    FileOutlook, MAX_HELD_STILL_BYTES, ReadSource, Watched, allow_decode, is_held_for_outlook,
    outlook, outlook_of, read_failed, read_head, scan_embedded, watched_from_now,
};
pub use self::release::ReadBackSource;
pub(super) use self::seal::Tee;
use self::seal::{SealedFrom, SignedCreate, seal_original};
pub(super) use self::write::{
    OriginalToWrite, StagedOriginal, create_dir_durable, hash_file, stage, sync_dir_entries,
};
#[cfg(test)]
pub(super) use self::write::{WriteFault, inject_write_fault, with_write_fault};
use super::derivatives::{PreparedStill, existing_derivatives};
use super::{
    AssetState, LifecycleError, Result, SealedMetadata, SidecarEnrichment, SignedImport,
    SignedImportOptions, StackPlacement, StreamedImport, Workspace, media_dir, media_file_path,
    now_rfc3339,
};
use crate::import::ImportStage;
use crate::import::relocate::steps::{Step, reach};
use crate::import::staging::{StagedSource, Staging};

/// Why a file is not imported when the album it was to go into could not be made.
fn album_not_made(album_id: &Uuid, error: &LifecycleError) -> LifecycleError {
    tracing::error!(%album_id, %error, "import: the album of a folder could not be made");
    LifecycleError::Io(format!(
        "the album of its folder could not be made: {error}"
    ))
}

/// One signed create, as [`Workspace::commit_signed_create`] takes it: everything a caller
/// decides *before* the sealing order starts.
pub(super) struct CreateRequest<'a> {
    /// The asset id. An import mints `Uuid::now_v7()`.
    pub asset_id: Uuid,
    /// The owning album; must be held with write capability.
    pub album_id: Uuid,
    /// The plaintext to admit. When this already *is* the asset's own media path, the bytes are
    /// left where they are rather than rewritten over themselves.
    pub src: &'a Path,
    /// Move-mode release, stack placement, and exporter enrichment.
    pub opts: &'a SignedImportOptions,
}

impl Workspace {
    /// Import a file into `album_id`: encrypt, build the signed create manifest + provenance,
    /// write the signed sidecar, and self-verify through `verify_asset` **and** the
    /// metadata↔manifest binding. Follows the [sealing order] so the manifest commits to the
    /// content address of the sidecar it seals, without a cycle. Returns the asset id.
    ///
    /// [sealing order]: https://docs/design/metadata/#provenance-binding-and-sealing-order
    pub fn import_asset(&mut self, album_id: Uuid, src: &Path) -> Result<Uuid> {
        Ok(self
            .import_asset_with(album_id, src, &SignedImportOptions::default())?
            .asset_id)
    }

    /// Import **bytes already in memory** into `album_id` under the file name `file_name`
    /// (its extension types the file, and the sidecar records the name), returning the asset id.
    ///
    /// This is the entry point a platform app needs and the CLI does not: PhotoKit, the Android
    /// MediaStore, and a browser upload all hand over a byte buffer rather than a path the
    /// library may read at leisure. It stages those bytes in the library's own scratch
    /// directory and drives the **one** signed write path —
    /// [`import_asset_with`](Self::import_asset_with) in Move mode, so the staged copy is
    /// released by the same durable-commit rule that releases any other moved source. There is
    /// no second sealing implementation here and none is wanted: the file key derivation, STREAM
    /// encryption, manifest, sidecar, provenance chain, and `verify_asset` self-check are
    /// byte-for-byte the path a file import takes.
    ///
    /// EXIF is read back off the staged file, so a JPEG carrying capture time and GPS is scanned
    /// exactly as it would be on a file import.
    #[tracing::instrument(skip_all, fields(album_id = %album_id, file_name, bytes = bytes.len()))]
    pub fn import_bytes(&mut self, album_id: Uuid, file_name: &str, bytes: &[u8]) -> Result<Uuid> {
        let staged = Staging::of(self.root())
            .keep(bytes)
            .map_err(|e| LifecycleError::Io(format!("stage {file_name}: {e}")))?;
        let opts = SignedImportOptions {
            enrichment: Some(SidecarEnrichment {
                original_filename: Some(file_name.to_owned()),
                ..SidecarEnrichment::default()
            }),
            staged_copy: true,
            ..SignedImportOptions::default()
        };
        let src = Path::new(file_name);
        let asset_id = Uuid::now_v7();
        let watched = watched_from_now(self.stage_observer());
        self.announce(asset_id, watched);
        let read = self.read_staged(staged, src, watched);
        self.import_read_asset(asset_id, album_id, src, &opts, read, true)?;
        tracing::info!(asset_id = %asset_id, "imported in-memory bytes as a signed asset");
        Ok(asset_id)
    }

    /// As [`import_asset`](Self::import_asset) but with executor-supplied [`SignedImportOptions`]
    /// (Move-mode source release + stack placement). This is the single signed write path the
    /// import executor drives: every imported member lands as a signed `SidecarV1` +
    /// manifest + append-only provenance, self-verified through
    /// [`verify_asset`](capsule_core::crypto::verify_asset::verify_asset), and — when the
    /// still decodes — with a chromahash `lqip` in the sidecar and signed thumbnail derivatives
    /// on disk (the private `prepare_still`).
    ///
    /// Returns a [`SignedImport`]: the asset id, the
    /// [`DerivativeStatus`](crate::lifecycle::DerivativeStatus) saying whether derivatives were generated
    /// and, if not, why, and the per-format deferral count. A format this build has no
    /// codec for **still imports** — the original is the backup, the thumbnail is a bonus — so
    /// the status is a report, never a rejection.
    #[tracing::instrument(skip_all, fields(album_id = %album_id, src = %src.display()))]
    pub fn import_asset_with(
        &mut self,
        album_id: Uuid,
        src: &Path,
        opts: &SignedImportOptions,
    ) -> Result<SignedImport> {
        self.import_asset_as(Uuid::now_v7(), album_id, src, opts)
    }

    /// [`import_asset_with`](Self::import_asset_with) under an id that was minted already, and that
    /// nothing has: an import that records the file first needs the id before it starts.
    pub(crate) fn import_asset_as(
        &mut self,
        asset_id: Uuid,
        album_id: Uuid,
        src: &Path,
        opts: &SignedImportOptions,
    ) -> Result<SignedImport> {
        let watched = watched_from_now(self.stage_observer());
        self.announce(asset_id, watched);
        let read = Staging::of(&self.root)
            .read(src, true)
            .map_err(|error| read_failed(src, error))
            .and_then(|staged| self.read_staged(staged, src, watched));
        self.import_read_asset(asset_id, album_id, src, opts, read, true)
    }

    /// Take a `staged` file as far as it goes without the workspace, on this thread.
    pub(crate) fn read_staged(
        &self,
        staged: StagedSource,
        src: &Path,
        watched: Watched,
    ) -> Result<ReadSource> {
        ReadSource::read(staged, src, watched, None)
            .map(|read| read.expect("a read without an allowance is not given up"))
            .map_err(|error| read_failed(src, error.into()))
    }

    /// [`import_asset_as`](Self::import_asset_as) of a `src` that was `read` already, and that
    /// `is_announced` if its reading was announced by [`announce`](Self::announce).
    pub(crate) fn import_read_asset(
        &mut self,
        asset_id: Uuid,
        album_id: Uuid,
        src: &Path,
        opts: &SignedImportOptions,
        read: Result<ReadSource>,
        is_announced: bool,
    ) -> Result<SignedImport> {
        if !is_announced {
            // Read ahead. The clock was read where the work was done, a while before its turn.
            self.announce(asset_id, read.as_ref().ok().and_then(|read| read.began));
        }
        let request = CreateRequest {
            asset_id,
            album_id,
            src,
            opts,
        };
        let committed = match opts.new_album.as_deref() {
            Some(name) if !self.has_album(&album_id) => {
                self.commit_into_new_album(&request, name, read)
            }
            _ => self.commit_signed_create(&request, read, &mut false),
        };
        // The signed derivative stands in for the provisional one from here, or nothing does.
        self.drop_provisional(asset_id);
        self.stage(
            asset_id,
            if committed.is_ok() {
                ImportStage::Done
            } else {
                ImportStage::Failed
            },
        );
        committed
    }

    /// [`commit_signed_create`](Self::commit_signed_create) into an album made for it as `name`.
    /// If the file does not get as far as being written, no album is left.
    fn commit_into_new_album(
        &mut self,
        request: &CreateRequest<'_>,
        name: &str,
        read: Result<ReadSource>,
    ) -> Result<SignedImport> {
        let album_id = request.album_id;
        self.stage_album(album_id, name)
            .map_err(|error| album_not_made(&album_id, &error))?;
        let mut staged = true;
        let committed = self.commit_signed_create(request, read, &mut staged);
        if staged {
            tracing::debug!(%album_id, "import: the file was not read; no album is made for it");
            self.drop_staged_album(&album_id);
        }
        committed
    }

    /// Note that `asset`, whose import fails, may be in the library all the same: its chain is there, or
    /// cannot be looked for. One whose chain is there is held from here on, so that its bytes are not
    /// stored a second time.
    fn keep_if_written(&mut self, asset: &AssetState) {
        let written = self.provenance_path(asset).try_exists();
        if matches!(written, Ok(false)) {
            return;
        }
        let asset_id = asset.asset_id;
        tracing::warn!(%asset_id, ?written, "import: it failed after its signed files were written; the next open settles it");
        self.kept_though_failed = Some(asset_id);
        if matches!(written, Ok(true)) {
            self.assets.insert_written(asset.clone());
            self.note_missing_rows();
        }
    }

    /// Whether the import of `asset_id`, which failed, may have left the asset in the library. Its
    /// record is for the next open to settle then.
    pub(crate) fn may_be_kept(&self, asset_id: &Uuid) -> bool {
        self.kept_though_failed.as_ref() == Some(asset_id)
    }

    /// The signed create commit every import goes through: EXIF scan, encrypt, derivatives,
    /// author + sign the sidecar, seal it, build + sign the create manifest, self-verify,
    /// write, index. The [`CreateRequest`] carries the few things a caller decides beforehand.
    ///
    /// Where `staged_album` is set, the album exists only in memory. Its keys are stored right
    /// before the first file sealed under them, and `staged_album` is cleared.
    #[tracing::instrument(
        skip_all,
        fields(asset_id = %req.asset_id, album_id = %req.album_id, src = %req.src.display())
    )]
    pub(super) fn commit_signed_create(
        &mut self,
        req: &CreateRequest<'_>,
        read: Result<ReadSource>,
        staged_album: &mut bool,
    ) -> Result<SignedImport> {
        let src = req.src;
        let asset_id = req.asset_id;
        let album_id = req.album_id;
        let opts = req.opts;
        let ReadSource {
            copy,
            hash: read_hash,
            times,
            ext,
            exif,
            video,
            still,
            provisional,
            ..
        } = read?;
        if let Some(thumbnail) = provisional {
            self.offer_provisional(asset_id, thumbnail);
        }
        let Recorded {
            capture,
            capture_source,
            capture_timestamp_user,
            source_times,
            original_filename,
            caption,
            rating,
            tags_user,
            regions,
            cull,
            hidden,
            gps,
            gps_capture,
            gps_user,
            left_out,
        } = resolve(
            req,
            times,
            &exif,
            video.container_time,
            self.account.device.device_id,
            &mut self.counter,
        );

        let album = self.album(&album_id)?;
        let epoch = album.current_epoch;
        let amk = Amk::from_bytes(album.amks[&epoch]);
        // The media bucket every file of this asset resolves to: the resolved capture time.
        let bucket = capture.time.order().as_second();
        let media_path = media_file_path(&self.root, bucket, asset_id, &ext);
        // The staged copy becomes the original: it is encrypted from there, and renamed.
        create_dir_durable(&media_dir(&self.root, bucket))?;
        // A file that is relocated is encrypted from where it is, and renamed the same way.
        let original = SealedFrom::open(copy, &media_path)?;
        self.stage(asset_id, ImportStage::Encrypting);
        let (enc, plaintext_hash) =
            seal_original(&original, &amk, epoch, asset_id, src, read_hash)?;
        self.stage(asset_id, ImportStage::Signing);

        // Still-derived sidecar metadata, from the decode pass above: the
        // header-derived `content_type`, pixel `dimensions`, the chromahash `lqip`, and the
        // signed thumbnail derivatives to persist once the asset's own files are durable. Each
        // generated derivative is encrypted under its own fresh nonce prefix as it is signed —
        // derivative bytes cross the network encrypted exactly like the original.
        //
        // Never fatal. A still this build cannot decode — or cannot decode *these bytes* of —
        // commits exactly as before: EXIF dimensions, no LQIP, no derivatives, and a
        // `DerivativeStatus` recording which reason applied so the gap is reportable rather
        // than silent.
        let PreparedStill {
            format,
            dimensions,
            lqip,
            derivatives,
            deferred_formats,
            status: derivative_status,
            not_decoded,
            preview_to_make,
        } = self.sign_still(
            still.derived(opts.previews),
            asset_id,
            album_id,
            &amk,
            &enc,
            existing_derivatives(&media_dir(&self.root, bucket), asset_id),
        )?;
        // Header-derived wherever the bytes name a still Capsule models; the extension table is
        // the fallback for everything else (video, unknown suffixes).
        let content_type = format.map_or_else(|| content_type_for(&ext), |f| f.mime().to_string());
        let derivative_status = video_derivatives_deferred(derivative_status, &content_type);

        // Sealing order (1) the prior head `H` is `None` on a create; (2) author + sign the
        // sidecar with `provenance_chain_hash = H`.
        let sidecar = SidecarV1 {
            sidecar_schema: SIDECAR_SCHEMA_V1,
            crypto_suite_id: CRYPTO_SUITE_ID,
            uuid: asset_id,
            hash: plaintext_hash,
            capture_timestamp: capture.time.to_string(),
            capture_tz: capture.tz,
            capture_source: Some(capture_source),
            capture_timestamp_user,
            import_timestamp: now_rfc3339(),
            content_type,
            dimensions,
            lqip,
            tags_user,
            tags_ai: Default::default(),
            caption,
            rating,
            // An importer-formed stack is written into the signed sidecar exactly as the
            // manual `set_stack_membership` path writes it, stamped with this device id +
            // now so it converges under the same `(ts, device_id)` LWW rule. A standalone
            // import leaves the register at its default, which is wire-absent — a sidecar for
            // an unstacked asset encodes byte-identically to one with no register at all.
            stack_membership: stack_membership_register(
                opts.stack.clone(),
                self.account.device.device_id,
            ),
            attached_to: self.attached_register(opts.attached_to),
            regions,
            cull,
            hidden,
            copied_from: None,
            camera_id: exif.camera_id,
            capture_settings: exif.capture_settings,
            media_subtype: exif.media_subtype,
            video: video.info,
            original_filename,
            source_times,
            device_id: self.account.device.device_id,
            session_id: Uuid::now_v7(),
            gps_capture,
            gps,
            gps_user,
            provenance_chain_hash: None,
            signed_by_user: None,
            signed_by_device: None,
            unknown: BTreeMap::new(),
            signature: None,
        };
        let SignedCreate {
            sidecar,
            metadata_blob,
            chain,
        } = self.sign_create(album_id, &amk, &enc, sidecar)?;

        let asset = AssetState {
            asset_id,
            album_id,
            ext,
            capture_utc: bucket,
            chain,
            sidecar,
            metadata_blob: SealedMetadata::new(metadata_blob),
            // Kept in step with the register it is projected from; only an asset imported
            // before the register existed reaches `AssetState::stack` by any other route.
            stack: opts.stack.as_ref().map(StackPlacement::from_membership),
        };
        debug_assert_eq!(media_path, self.media_path(&asset));
        if std::mem::take(staged_album) {
            self.keep_staged_album(album_id)
                .map_err(|error| album_not_made(&album_id, &error))?;
            if let Err(error) = self.write_first_album_doc(album_id, None) {
                // Its keys and its name are on disk, and the next edit of it writes the record.
                // Making it again would leave two albums of one name.
                tracing::warn!(%album_id, %error, "import: the album has no label record yet");
            }
            tracing::info!(%album_id, "import: an album made for a folder");
        }
        let mut flushed = true;
        let relocated = matches!(original, SealedFrom::InPlace(_));
        match original {
            SealedFrom::Copy(staged, file) => {
                drop(file);
                if let Err(error) = self.write_staged_asset(&asset, OriginalToWrite::Staged(staged))
                {
                    self.keep_if_written(&asset);
                    return Err(error);
                }
            }
            SealedFrom::InPlace(held) => flushed = self.write_relocated_asset(&asset, &held)?,
        }
        // After the asset's own files, and deliberately: a derivative is regenerable, so a
        // failure to write one must never fail an import whose signed original is already
        // durable. `persist_derivatives` logs and continues rather than returning.
        let unwritten = self.persist_derivatives(&asset, &derivatives);
        let bytes = enc.plaintext_size as usize;
        if relocated {
            // Its chain is on disk, so the file is in the library whatever becomes of its rows. To
            // call it failed would tell the user that it is still where it was.
            let indexed = reach(Step::Index)
                .map_err(|e| LifecycleError::Io(e.to_string()))
                .and_then(|()| {
                    self.index_asset_with_original(&asset, bytes, OriginalOwner::Device)
                });
            if let Err(error) = indexed {
                tracing::error!(%asset_id, %error, "import: a relocated original has no index row; the next import or open writes it");
                self.note_missing_rows();
            }
        } else if let Err(error) = reach(Step::Index)
            .map_err(|e| LifecycleError::Io(e.to_string()))
            .and_then(|()| self.index_asset_with_original(&asset, bytes, OriginalOwner::Device))
        {
            self.keep_if_written(&asset);
            return Err(error);
        }

        // Move mode: release the source only after the durable, self-verified commit — unless
        // the caller defers release to its server-side verify-before-destroy gate,
        // where the source is the only copy until the *server* durably holds it.
        if opts.move_source && !opts.defer_source_release {
            if self.library.db.in_transaction() {
                // The index rows above are not durable until an enclosing batch commits, so the
                // source is not released from inside one: keeping it never loses data, and a
                // batch caller defers release anyway.
                tracing::warn!(
                    asset_id = %asset_id,
                    src = %src.display(),
                    "import: catalog batch still open; Move source kept rather than released \
                     before its index rows commit"
                );
            } else {
                let _ = fs::remove_file(src);
            }
        }

        self.assets.insert_written(asset);
        Ok(SignedImport {
            asset_id,
            derivatives: derivative_status,
            deferred_formats: deferred_formats as u32,
            preview_to_make: preview_to_make || unwritten.as_ref().is_some_and(|it| it.preview),
            pictures_not_written: unwritten.map(|it| it.reason),
            not_decoded,
            left_out,
            flushed,
            capture_source,
        })
    }

    /// Import a file on the signed path for a **streaming** import: identical to
    /// [`import_asset_with`](Self::import_asset_with) but with `defer_source_release` forced on,
    /// and returning the [`StreamedImport`] descriptor the streaming window drives its per-asset
    /// upload → verify → release step from. The local original (and any Move-mode source) is left
    /// in place — the [streaming executor](crate::import::execute_streaming) releases it only
    /// after the server's `durable` verdict + custody receipt clear the release gate.
    ///
    /// `opts` is what [`import_asset_with`](Self::import_asset_with) takes, the folded third-party
    /// exporter metadata included. That enrichment is written *inside the signed sidecar*:
    /// dropping it here would make a streamed Takeout import silently lossier than a bulk one,
    /// and the difference would be unrecoverable without re-importing.
    ///
    /// `asset_id` is a fresh id the caller minted, because it records the file under it first.
    #[tracing::instrument(
        skip_all,
        fields(album_id = %album_id, src = %src.display(), move_source = opts.move_source, enriched = opts.enrichment.is_some())
    )]
    pub fn import_asset_streaming(
        &mut self,
        asset_id: Uuid,
        album_id: Uuid,
        src: &Path,
        opts: SignedImportOptions,
    ) -> Result<StreamedImport> {
        let watched = watched_from_now(self.stage_observer());
        self.announce(asset_id, watched);
        let read = Staging::of(&self.root)
            .read(src, true)
            .map_err(|error| read_failed(src, error))
            .and_then(|staged| self.read_staged(staged, src, watched));
        self.import_read_streaming(asset_id, album_id, src, opts, read, true)
    }

    /// [`import_asset_streaming`](Self::import_asset_streaming) of a `src` that was `read` already.
    pub(crate) fn import_read_streaming(
        &mut self,
        asset_id: Uuid,
        album_id: Uuid,
        src: &Path,
        opts: SignedImportOptions,
        read: Result<ReadSource>,
        is_announced: bool,
    ) -> Result<StreamedImport> {
        let opts = SignedImportOptions {
            defer_source_release: true,
            ..opts
        };
        let move_source = opts.move_source;
        // Listed before the import commits: a process killed right after that has listed what the
        // next run is to release. An entry whose import never commits leaves the list then.
        if let Err(error) = self.list_streamed(&asset_id) {
            if is_announced {
                self.give_up(asset_id);
            }
            return Err(error);
        }
        let imported =
            self.import_read_asset(asset_id, album_id, src, &opts, read, is_announced)?;
        Ok(StreamedImport {
            asset_id,
            left_out: imported.left_out,
            capture_source: imported.capture_source,
            move_source: move_source.then(|| src.to_path_buf()),
        })
    }
}

#[cfg(test)]
mod stream_tests;

#[cfg(test)]
mod stage_tests;

#[cfg(test)]
mod tests;
