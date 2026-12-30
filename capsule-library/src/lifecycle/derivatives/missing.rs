//! Making the thumbnails and previews a library does not have (SSoT: design/thumbnails).
//!
//! An import leaves the preview for later, and a build without a codec leaves both. A run makes what
//! no manifest of the asset names and this build can encode, and replaces nothing
//! ([#1813](https://github.com/Capsulsaurus/Capsule/issues/1813)). What is missing is read from the
//! library each time, so a run that was stopped, by a kill too, needs no record to go on.

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use capsule_core::cbor;
use capsule_core::crypto::hash::{self, Hash32};
use capsule_core::crypto::keys::{Amk, AmkVersion};
use capsule_core::crypto::provenance::{DerivativeManifest, DerivativeRole};
use capsule_core::derivative_format::{DerivativeFormat, is_original_marker};
use capsule_core::media::{
    DerivativeTier, EncodedStill, MediaError, SealedDerivative, StillFormat, StillVariant,
    encode_still_derivatives, still_variants,
};
use uuid::Uuid;

use super::super::import::{MAX_HELD_STILL_BYTES, allow_decode, read_head};
use super::super::upload::{derivative_role_name, read_derivative_bytes};
use super::super::{
    AssetState, DerivativeStatus, LifecycleError, Result, Workspace, asset_is_deleted, media_dir,
};
use super::ahead::{Allowance, Limits, ahead};
use super::{ExistingDerivatives, Sealing, StillSource, decode_still, stored_manifests};
use crate::exif::ExifExtract;
use crate::import::CancellationToken;
use crate::library::load_receipts;
use crate::library::media_name::Record;
use crate::utils::paths::write_durable;

/// What a run of [`Workspace::make_missing_derivatives`] found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MissingDerivatives {
    /// Files that already have all this build can make.
    pub complete: usize,
    /// Photos that gained a thumbnail or a preview. One that did not gain all it lacked is in
    /// `failed` too.
    pub made: usize,
    /// Thumbnails made, one for each photo however many formats it has.
    pub thumbnails: usize,
    /// Previews made, counted likewise.
    pub previews: usize,
    /// Photos in a format this build has no codec for, videos included.
    pub no_codec: usize,
    /// Files that are no picture.
    pub not_pictures: usize,
    /// Photos whose original is not on this device, or that another device added. That device's
    /// derivatives come from the server.
    pub elsewhere: usize,
    /// Photos nothing could be made of, or not everything, and why.
    pub failed: Vec<(Uuid, String)>,
    /// Photos a cancelled run did not come to.
    pub remaining: usize,
}

/// How far a run has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingEvent {
    /// The library was looked through, and this many files lack something.
    Found(usize),
    /// One of them is done, whether or not anything was made of it.
    Done(Uuid),
}

/// One asset that lacks something, with all a worker needs to make it.
struct Job {
    asset_id: Uuid,
    original: PathBuf,
    ext: String,
    /// What the signed sidecar says the original's bytes hash to.
    signed: Hash32,
    /// Whether someone outside the account may have chosen the bytes, so that no decoder outside
    /// this program may read them.
    from_guest: bool,
    wanted: Vec<StillVariant>,
}

/// What became of one [`Job`] before it was signed.
enum Made {
    Encoded(EncodedStill),
    NoCodec,
    NotAPicture,
    Failed(String),
    /// The run ended first.
    GivenUp,
}

/// What [`Workspace::keep_encoded`] stored, and what there was nothing to store of.
struct Kept {
    /// The role of each derivative stored.
    roles: Vec<DerivativeRole>,
    /// The variants the encoder refused.
    refused: Vec<StillVariant>,
}

/// The variants that `manifests` name none of and this build can encode. A tier the original stands
/// for is complete.
fn missing_from(manifests: &[DerivativeManifest]) -> Vec<StillVariant> {
    still_variants(DerivativeTier::GENERATED)
        .into_iter()
        .filter(|(tier, format)| {
            format.is_encodable()
                && !manifests.iter().any(|manifest| {
                    manifest.core.role == tier.role()
                        && (is_original_marker(manifest) || manifest.core.format == format.mime())
                })
        })
        .collect()
}

impl Job {
    /// Read, check, decode and encode. It needs no key, so any thread can do it.
    fn work(&self, allowance: &dyn Allowance) -> Made {
        match self.try_work(allowance) {
            Ok(made) => made,
            Err(error) => Made::Failed(format!("reading the original failed: {error}")),
        }
    }

    fn try_work(&self, allowance: &dyn Allowance) -> std::io::Result<Made> {
        let mut file = fs::File::open(&self.original)?;
        let size = file.metadata()?.len();
        let head = read_head(&mut file)?;
        match StillFormat::detect(&head, &self.ext) {
            None if super::super::import::content_type_for(&self.ext).starts_with("video/") => {
                return Ok(Made::NoCodec);
            }
            None => return Ok(Made::NotAPicture),
            Some(format)
                if !format.is_decodable()
                    || (self.from_guest && format.needs_platform_decoder()) =>
            {
                return Ok(Made::NoCodec);
            }
            Some(_) => {}
        }
        if size > MAX_HELD_STILL_BYTES {
            return Ok(Made::Failed("the file is too large to decode".to_owned()));
        }
        if !allowance.take(size) {
            return Ok(Made::GivenUp);
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        if hash::hash_bytes(&bytes) != self.signed {
            return Ok(Made::Failed(
                "the original is not the file that was imported; `capsule library check \
                 --content` says more"
                    .to_owned(),
            ));
        }
        if allow_decode(&bytes, &self.ext, allowance).is_none() {
            return Ok(Made::GivenUp);
        }
        let still = decode_still(&StillSource {
            plaintext: &bytes,
            size,
            ext: &self.ext,
            src: &self.original,
            exif: &ExifExtract::default(),
        });
        Ok(match still.decoded {
            Ok(decoded) => match encode_still_derivatives(&decoded, &self.wanted) {
                Ok(encoded) => Made::Encoded(encoded),
                Err(error) => Made::Failed(error.to_string()),
            },
            Err(DerivativeStatus::DeferredNoCodec) => Made::NoCodec,
            Err(DerivativeStatus::NotAKnownStill) => Made::NotAPicture,
            Err(DerivativeStatus::Decoded | DerivativeStatus::DecodeFailed) => {
                Made::Failed("the original does not decode".to_owned())
            }
        })
    }
}

impl Workspace {
    /// Make every thumbnail and preview this build can and the library does not have, on every core.
    /// What exists stays as it is. `cancel` is heard between two photos, each of which is kept as soon
    /// as it is done; the next run goes on from there. `on_event` says how far the run is.
    ///
    /// # Errors
    ///
    /// A derivative could not be signed or written: the workspace or its disk is at fault, not the
    /// photo. What was made before stays.
    pub fn make_missing_derivatives(
        &self,
        cancel: &CancellationToken,
        on_event: impl FnMut(MissingEvent),
    ) -> Result<MissingDerivatives> {
        self.make_missing_within(Limits::default(), cancel, on_event)
    }

    #[tracing::instrument(skip_all, fields(assets = self.assets.len(), threads = limits.threads))]
    pub(super) fn make_missing_within(
        &self,
        limits: Limits,
        cancel: &CancellationToken,
        mut on_event: impl FnMut(MissingEvent),
    ) -> Result<MissingDerivatives> {
        let mut report = MissingDerivatives::default();
        let mut jobs = Vec::new();
        for asset_id in self.asset_ids() {
            let asset = &self.assets[&asset_id];
            if asset_is_deleted(asset) {
                continue;
            }
            let wanted = stored_manifests(&self.derivatives_dir(asset), asset_id)
                .map(|manifests| missing_from(&self.whole_ones(asset, &manifests)));
            if wanted.as_ref().is_ok_and(Vec::is_empty) {
                report.complete += 1;
            } else if !self.may_derive(asset) || !self.has_original(&asset_id) {
                report.elsewhere += 1;
            } else {
                match wanted {
                    Ok(wanted) => jobs.push(self.job(asset, wanted)),
                    Err(reason) => report.failed.push(left_alone(asset_id, &reason)),
                }
            }
        }
        on_event(MissingEvent::Found(jobs.len()));
        ahead(&jobs, limits, Job::work, |mut results| -> Result<()> {
            for (at, job) in jobs.iter().enumerate() {
                if cancel.is_cancelled() {
                    report.remaining = jobs.len() - at;
                    break;
                }
                let made = results.take(at).unwrap_or_else(|| job.work(&()));
                self.settle(job, made, &mut report)?;
                on_event(MissingEvent::Done(job.asset_id));
            }
            Ok(())
        })?;
        tracing::info!(
            complete = report.complete,
            made = report.made,
            no_codec = report.no_codec,
            elsewhere = report.elsewhere,
            failed = report.failed.len(),
            remaining = report.remaining,
            "derivatives: the missing ones were made"
        );
        Ok(report)
    }

    /// Store what was made for `job`, and count in `report` what became of it.
    fn settle(&self, job: &Job, made: Made, report: &mut MissingDerivatives) -> Result<()> {
        match made {
            Made::Encoded(encoded) => {
                let asset = &self.assets[&job.asset_id];
                match stored_manifests(&self.derivatives_dir(asset), job.asset_id) {
                    Ok(manifests) => {
                        let Kept { roles, refused } =
                            self.keep_encoded(asset, manifests, encoded)?;
                        let has = |role| usize::from(roles.contains(&role));
                        report.made += 1;
                        report.thumbnails += has(DerivativeRole::Thumbnail);
                        report.previews += has(DerivativeRole::Preview);
                        if !refused.is_empty() {
                            report.failed.push((job.asset_id, made_in_part(&refused)));
                        }
                    }
                    Err(reason) => report.failed.push(left_alone(job.asset_id, &reason)),
                }
            }
            Made::NoCodec => report.no_codec += 1,
            Made::NotAPicture => report.not_pictures += 1,
            Made::Failed(reason) => report.failed.push((job.asset_id, reason)),
            // Only a run that is over gives a job up, and this one is not.
            Made::GivenUp => report.remaining += 1,
        }
        Ok(())
    }

    /// Make the preview an import left for later, before `asset` is uploaded for the first time. The
    /// server takes the derivatives of an asset with its create, and no client sends one afterwards
    /// once the photo was edited. A failure costs the preview and not the upload, so it is logged.
    pub(in crate::lifecycle) fn make_preview_before_upload(&self, asset: &AssetState) {
        let manifests = match stored_manifests(&self.derivatives_dir(asset), asset.asset_id) {
            Ok(manifests) => manifests,
            Err(reason) => {
                tracing::warn!(asset_id = %asset.asset_id, %reason, "derivatives: left alone");
                return;
            }
        };
        let whole = self.whole_ones(asset, &manifests);
        let has = |of: &[DerivativeManifest], role| of.iter().any(|m| m.core.role == role);
        if !has(&manifests, DerivativeRole::Thumbnail) || has(&whole, DerivativeRole::Preview) {
            return;
        }
        let sent = load_receipts(&self.root, &asset.asset_id, Some(asset.capture_utc))
            .map_or(true, |receipts| !receipts.is_empty());
        if sent || !self.may_derive(asset) || !self.has_original(&asset.asset_id) {
            return;
        }
        let mut wanted = missing_from(&whole);
        wanted.retain(|(tier, _)| tier.role() == DerivativeRole::Preview);
        let kept = match self.job(asset, wanted).work(&()) {
            Made::Encoded(encoded) => self.keep_encoded(asset, manifests, encoded).map(drop),
            Made::Failed(reason) => Err(LifecycleError::Io(reason)),
            Made::NoCodec | Made::NotAPicture | Made::GivenUp => Ok(()),
        };
        if let Err(error) = kept {
            tracing::warn!(
                asset_id = %asset.asset_id,
                %error,
                "derivatives: no preview for this photo; it is uploaded without one"
            );
        }
    }

    /// Those of `manifests` whose picture is here and is the one that was signed. An import does not
    /// flush the pictures, so a power cut can leave one short or empty.
    fn whole_ones(
        &self,
        asset: &AssetState,
        manifests: &[DerivativeManifest],
    ) -> Vec<DerivativeManifest> {
        let Ok(album) = self.album(&asset.album_id) else {
            return manifests.to_vec();
        };
        let dir = self.derivatives_dir(asset);
        let stem = asset.asset_id.simple().to_string();
        let is_whole = |manifest: &&DerivativeManifest| {
            let core = &manifest.core;
            let name = derivative_role_name(core.role);
            is_original_marker(manifest)
                || read_derivative_bytes(&dir, &stem, name, &core.format).is_some_and(|bytes| {
                    self.derivative_ciphertext(asset, album, album.current_epoch, manifest, &bytes)
                        .is_some()
                })
        };
        manifests.iter().filter(is_whole).cloned().collect()
    }

    /// The variants of `asset` that [`make_missing_derivatives`](Self::make_missing_derivatives)
    /// would try to make, each with whether a picture of it was made before and is gone or torn.
    /// Without `content` no picture is read, and one is torn when it has not the size that was signed.
    /// Whether a photo never drawn can be is told by its ending.
    ///
    /// # Errors
    ///
    /// Why the record of its derivatives cannot be read. Such a photo is left as it is.
    pub(in crate::lifecycle) fn derivative_gaps(
        &self,
        asset: &AssetState,
        content: bool,
    ) -> std::result::Result<Vec<(DerivativeRole, bool)>, String> {
        if asset_is_deleted(asset) || !self.may_derive(asset) || !self.has_original(&asset.asset_id)
        {
            return Ok(Vec::new());
        }
        let manifests = stored_manifests(&self.derivatives_dir(asset), asset.asset_id)?;
        let whole = if content {
            self.whole_ones(asset, &manifests)
        } else {
            let mut sized = manifests.clone();
            sized.retain(|manifest| self.has_signed_size(asset, manifest));
            sized
        };
        let can_be_drawn = StillFormat::detect(&[], &asset.ext).is_some_and(|format| {
            format.is_decodable() && !(asset.is_from_guest() && format.needs_platform_decoder())
        });
        Ok(missing_from(&whole)
            .into_iter()
            .map(|(tier, format)| {
                let was_made = manifests.iter().any(|manifest| {
                    manifest.core.role == tier.role() && manifest.core.format == format.mime()
                });
                (tier.role(), was_made)
            })
            .filter(|(_, was_made)| *was_made || can_be_drawn)
            .collect())
    }

    /// Whether the picture of `manifest` is here with the size that was signed, or the original
    /// stands for it.
    fn has_signed_size(&self, asset: &AssetState, manifest: &DerivativeManifest) -> bool {
        let core = &manifest.core;
        let ending = DerivativeFormat::parse(&core.format).and_then(DerivativeFormat::extension);
        is_original_marker(manifest)
            || ending.is_some_and(|ending| {
                let stem = asset.asset_id.simple();
                let name = derivative_role_name(core.role);
                let picture = self
                    .derivatives_dir(asset)
                    .join(format!("{stem}.{name}.{ending}"));
                fs::metadata(picture).is_ok_and(|meta| meta.len() == core.plaintext_size)
            })
    }

    fn derivatives_dir(&self, asset: &AssetState) -> PathBuf {
        media_dir(&self.root, asset.capture_utc).join("derivatives")
    }

    /// Whether a derivative of `asset` is this device's to make. Those of an asset another device
    /// added are links of a chain that device began, and a second chain would fork it.
    fn may_derive(&self, asset: &AssetState) -> bool {
        let ours = asset.chain.records().first().is_some_and(|create| {
            create.manifest.core.created_by_device == self.account.device.device_id
        });
        ours && self
            .album(&asset.album_id)
            .is_ok_and(|album| album.write_tier_signer().is_ok())
    }

    fn job(&self, asset: &AssetState, wanted: Vec<StillVariant>) -> Job {
        Job {
            asset_id: asset.asset_id,
            original: self.media_path(asset),
            ext: asset.ext.clone(),
            signed: asset.sidecar.hash,
            from_guest: asset.is_from_guest(),
            wanted,
        }
    }

    /// Seal, sign and store `encoded` after `manifests`, which are all `asset` has. Returns what
    /// was kept, and what the encoder refused.
    fn keep_encoded(
        &self,
        asset: &AssetState,
        mut manifests: Vec<DerivativeManifest>,
        encoded: EncodedStill,
    ) -> Result<Kept> {
        let asset_id = asset.asset_id;
        let album = self.album(&asset.album_id)?;
        let epoch = album.current_epoch;
        let amk = Amk::from_bytes(album.amks[&epoch]);
        let head = asset
            .chain
            .records()
            .last()
            .expect("a provenance chain is never empty");
        let core = &head.manifest.core;
        let sealing = Sealing {
            amk: &amk,
            original: SealedDerivative {
                ciphertext_hash: core.ciphertext_hash,
                nonce_prefix: core.nonce_prefix,
                plaintext_size: core.plaintext_size,
                key_commitment: core.key_commitment,
                chunk_root: core.chunk_root,
            },
            spent: asset.chain.spent_originals(AmkVersion(epoch)),
        };
        let dir = self.derivatives_dir(asset);
        let existing = ExistingDerivatives::of(&manifests);
        let made = self
            .sign_encoded(encoded, asset_id, asset.album_id, sealing, existing)?
            .map_err(|error: MediaError| {
                LifecycleError::Io(format!("signing a derivative of {asset_id}: {error}"))
            })?;

        fs::create_dir_all(&dir).map_err(|e| write_error(&dir, &e))?;
        let stem = asset_id.simple();
        let mut roles = Vec::new();
        for derivative in made.generated {
            if let Some(ext) = derivative.format.extension() {
                let path = dir.join(format!("{stem}.{}.{ext}", derivative.tier.role_name()));
                write_durable(&path, &derivative.bytes).map_err(|e| write_error(&path, &e))?;
            }
            debug_assert!(
                derivative.format != DerivativeFormat::Original || derivative.bytes.is_empty()
            );
            roles.push(derivative.tier.role());
            manifests.push(derivative.manifest);
        }
        // Last, and whole: until it names them, the files above are nobody's and are made again.
        let path = Record::DerivativeManifests.path_in(&dir, &asset_id);
        let bundle =
            cbor::to_canonical_vec(&manifests).map_err(|e| LifecycleError::Cbor(e.to_string()))?;
        write_durable(&path, &bundle).map_err(|e| write_error(&path, &e))?;
        let refused = made.deferred;
        if !refused.is_empty() {
            tracing::warn!(%asset_id, ?refused, "derivatives: the encoder refused some of the missing");
        }
        tracing::debug!(%asset_id, ?roles, "derivatives: missing ones made");
        Ok(Kept { roles, refused })
    }
}

/// The report of a photo that gained something, but not the `refused` variants.
fn made_in_part(refused: &[StillVariant]) -> String {
    let refused: Vec<String> = refused
        .iter()
        .map(|(tier, format)| format!("{} as {}", tier.role_name(), format.mime()))
        .collect();
    format!(
        "not all it lacks could be made; the encoder refused: {}",
        refused.join(", ")
    )
}

/// The report of a photo whose bundle is there and cannot be read, so that nothing is written over it.
fn left_alone(asset_id: Uuid, reason: &str) -> (Uuid, String) {
    tracing::warn!(%asset_id, %reason, "derivatives: a photo is left as it is");
    let reason = format!("its thumbnails and previews were left as they are, because {reason}");
    (asset_id, reason)
}

fn write_error(path: &Path, error: &std::io::Error) -> LifecycleError {
    LifecycleError::Io(format!("write {}: {error}", path.display()))
}

#[cfg(test)]
mod tests;
