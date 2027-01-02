//! Making the thumbnails and previews a library does not have (SSoT: design/thumbnails).
//!
//! An import leaves the preview for later, and a build without a codec leaves both. A run makes what
//! no manifest of the asset names and this build can encode, and replaces nothing
//! ([#1813](https://github.com/Capsulsaurus/Capsule/issues/1813)). What is missing is read from the
//! library each time, so a run that was stopped, by a kill too, needs no record to go on.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use capsule_core::crypto::hash::{self, Hash32};
use capsule_core::crypto::keys::{Amk, AmkVersion};
use capsule_core::crypto::provenance::{DerivativeManifest, DerivativeRole};
use capsule_core::derivative_format::{DerivativeFormat, is_original_marker, is_shown_everywhere};
use capsule_core::media::{
    DerivativeTier, EncodedStill, MediaError, SealedDerivative, StillFormat, StillVariant,
    encode_still_derivatives, still_variants,
};
use uuid::Uuid;

use super::super::import::{MAX_HELD_STILL_BYTES, allow_decode, read_head};
use super::super::upload::{derivative_role_name, read_derivative_bytes};
use super::super::{
    AssetState, DerivativeStatus, LifecycleError, Result, Workspace, asset_is_deleted,
};
use super::ahead::{Allowance, Limits, ahead};
use super::{DerivativeRecord, ExistingDerivatives, Sealing, StillSource, decode_still};
use crate::decoder::SystemDecoder;
use crate::exif::ExifExtract;
use crate::import::{CancellationToken, Interlude};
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
    /// Photos that may have been sent, where nothing here says which derivatives the server has: the
    /// record of them is lost, or names an `original` marker that an early build may have sent. A
    /// later push can make what the server does not have, once the feed lists the photo without it.
    pub maybe_sent: usize,
    /// Photos nothing could be made of, or not everything, and why.
    pub failed: Vec<(Uuid, String)>,
    /// Photos a cancelled run did not come to. One that was not even looked at counts, whether or not
    /// it lacks something.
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
    lacks: Lacks,
}

/// What an asset has not got.
struct Lacks {
    wanted: Vec<StillVariant>,
    /// The tiers whose manifests are replaced by those of `wanted`, and not continued.
    anew: Vec<DerivativeRole>,
    /// Whether more is missing that must not be made, because it may have been sent
    /// ([`Workspace::lost_tiers`]).
    withheld: bool,
}

/// What became of one [`Job`] before it was signed.
enum Made {
    Encoded(EncodedStill),
    NoCodec,
    NotAPicture,
    /// All it lacks may have been sent.
    Withheld,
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

/// Whether `manifest` is an `original` marker that does not stand: an earlier build wrote it for a
/// photo in a format that not every client shows, such as a HEIC. Its tier is missing.
fn is_void_marker(asset: &AssetState, manifest: &DerivativeManifest) -> bool {
    is_original_marker(manifest) && !is_shown_everywhere(&asset.sidecar.content_type)
}

/// The variants that `manifests`, none of them a void marker, name none of and this build can encode.
/// A tier the original stands for is complete.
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
                if !SystemDecoder::reads(format)
                    || (self.from_guest && format.needs_platform_decoder()) =>
            {
                SystemDecoder::turn_away(format);
                return Ok(Made::NoCodec);
            }
            Some(_) => {}
        }
        if self.lacks.wanted.is_empty() {
            return Ok(Made::Withheld);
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
        if allowance.is_over() {
            // Somebody waits for the end, and nobody for the pictures.
            return Ok(Made::GivenUp);
        }
        Ok(match still.decoded {
            Ok(decoded) => match encode_still_derivatives(&decoded, &self.lacks.wanted) {
                Ok(encoded) => Made::Encoded(encoded),
                Err(error) => {
                    tracing::warn!(
                        path = %self.original.display(),
                        %error,
                        "derivatives: a picture that was read could not be encoded"
                    );
                    Made::Failed(MediaError::NOT_MADE_SMALLER.to_owned())
                }
            },
            Err(DerivativeStatus::DeferredNoCodec) => Made::NoCodec,
            Err(DerivativeStatus::NotAKnownStill) => Made::NotAPicture,
            Err(DerivativeStatus::Decoded | DerivativeStatus::DecodeFailed) => {
                let why = still.not_decoded;
                Made::Failed(why.unwrap_or_else(|| "the original does not decode".to_owned()))
            }
        })
    }
}

/// How many photos are looked at before somebody else may use the library.
const LOOKED_AT_ONCE: usize = 32;

/// How long nobody else may use the library while a picture is waited for.
const PATIENCE: Duration = Duration::from_millis(20);

/// How many photos each thread is given before it is asked again which are wanted first.
const GIVEN_AT_ONCE: usize = 4;

/// Make what `ws` lacks. `between` may change the library before each photo is stored, and while one
/// is waited for. Those that `first` names come before the others.
#[tracing::instrument(skip_all, fields(threads = limits.threads))]
fn make_missing<W: Borrow<Workspace>>(
    mut ws: W,
    mut between: impl FnMut(&mut W),
    first: Option<&dyn Fn() -> Vec<Uuid>>,
    limits: Limits,
    cancel: &CancellationToken,
    mut on_event: impl FnMut(MissingEvent),
) -> Result<MissingDerivatives> {
    let mut report = MissingDerivatives::default();
    let mut jobs = Vec::new();
    let ids = ws.borrow().asset_ids();
    // A run beside somebody at the screen begins each time the library is opened, and reading all
    // pictures would keep the disk busy for minutes. One that was asked for looks properly.
    let by_size = first.is_some();
    for (at, ids_now) in ids.chunks(LOOKED_AT_ONCE).enumerate() {
        between(&mut ws);
        if cancel.is_cancelled() {
            report.remaining = jobs.len() + ids.len() - at * LOOKED_AT_ONCE;
            return Ok(report);
        }
        for asset_id in ids_now {
            jobs.extend(ws.borrow().missing_job(asset_id, by_size, &mut report));
        }
    }
    on_event(MissingEvent::Found(jobs.len()));
    while !jobs.is_empty() && report.remaining == 0 {
        let mut now = jobs.len();
        if let Some(first) = first {
            let wanted: HashMap<Uuid, usize> = first().into_iter().zip(0..).collect();
            // Stable, so the others keep their order.
            jobs.sort_by_key(|job| wanted.get(&job.asset_id).copied().unwrap_or(usize::MAX));
            now = now.min(limits.threads * GIVEN_AT_ONCE);
        }
        let later = jobs.split_off(now);
        ahead(&jobs, limits, Job::work, |mut results| -> Result<()> {
            for (at, job) in jobs.iter().enumerate() {
                between(&mut ws);
                while !cancel.is_cancelled() && !results.is_ready(at, PATIENCE) {
                    between(&mut ws);
                }
                if cancel.is_cancelled() {
                    report.remaining = jobs.len() - at + later.len();
                    break;
                }
                let made = results.take(at).unwrap_or_else(|| job.work(&()));
                ws.borrow().settle(job, made, &mut report)?;
                on_event(MissingEvent::Done(job.asset_id));
            }
            Ok(())
        })?;
        jobs = later;
    }
    tracing::info!(
        complete = report.complete,
        made = report.made,
        no_codec = report.no_codec,
        elsewhere = report.elsewhere,
        maybe_sent = report.maybe_sent,
        failed = report.failed.len(),
        remaining = report.remaining,
        "derivatives: the missing ones were made"
    );
    Ok(report)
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

    /// [`make_missing_derivatives`](Self::make_missing_derivatives), letting `interlude` use the
    /// library between two photos and while one is waited for. It takes half of the cores, and the
    /// photos that `first` names come before the others: it is asked again every few photos. A
    /// stored picture counts as whole when it has the size that was signed, and is not read.
    ///
    /// # Errors
    ///
    /// As it.
    pub fn make_missing_beside(
        &mut self,
        interlude: &mut dyn Interlude,
        first: &dyn Fn() -> Vec<Uuid>,
        cancel: &CancellationToken,
        on_event: impl FnMut(MissingEvent),
    ) -> Result<MissingDerivatives> {
        make_missing(
            self,
            |ws| {
                if interlude.waiting() {
                    interlude.serve(ws);
                }
            },
            Some(first),
            Limits::beside_others(),
            cancel,
            on_event,
        )
    }

    pub(super) fn make_missing_within(
        &self,
        limits: Limits,
        cancel: &CancellationToken,
        on_event: impl FnMut(MissingEvent),
    ) -> Result<MissingDerivatives> {
        make_missing(self, |_| (), None, limits, cancel, on_event)
    }

    /// What the photo lacks that this device can make. One that there is nothing to do for is counted
    /// in `report`. `by_size` tells a whole picture by its size alone.
    fn missing_job(
        &self,
        asset_id: &Uuid,
        by_size: bool,
        report: &mut MissingDerivatives,
    ) -> Option<Job> {
        // It may have gone since the photos were listed.
        let asset = self.assets.get(asset_id)?;
        if asset_is_deleted(asset) {
            return None;
        }
        let lacks = self.derivative_record(asset).map(|record| {
            if by_size {
                self.lacks_beside(asset, &record, self.sized_ones(asset, &record.manifests()))
            } else {
                self.lacks(asset, &record)
            }
        });
        if lacks
            .as_ref()
            .is_ok_and(|lacks| lacks.wanted.is_empty() && !lacks.withheld)
        {
            report.complete += 1;
        } else if !self.may_derive(asset) || !self.has_original(asset_id) {
            report.elsewhere += 1;
        } else {
            match lacks {
                Ok(lacks) => return Some(self.job(asset, lacks)),
                Err(reason) => report.failed.push(left_alone(*asset_id, &reason)),
            }
        }
        None
    }

    /// Store what was made for `job`, and count in `report` what became of it.
    fn settle(&self, job: &Job, made: Made, report: &mut MissingDerivatives) -> Result<()> {
        match made {
            Made::Encoded(encoded) => {
                // It may have gone while the pictures were made.
                let asset = self.assets.get(&job.asset_id);
                let Some(asset) = asset.filter(|asset| !asset_is_deleted(asset)) else {
                    report.elsewhere += 1;
                    return Ok(());
                };
                match self.derivative_record(asset) {
                    Ok(record) => {
                        let Kept { roles, refused } =
                            self.keep_encoded(asset, record, &job.lacks.anew, encoded)?;
                        let has = |role| usize::from(roles.contains(&role));
                        report.made += usize::from(!roles.is_empty());
                        report.thumbnails += has(DerivativeRole::Thumbnail);
                        report.previews += has(DerivativeRole::Preview);
                        report.maybe_sent += usize::from(job.lacks.withheld);
                        if !refused.is_empty() {
                            report.failed.push((job.asset_id, made_in_part(&refused)));
                        }
                    }
                    Err(reason) => report.failed.push(left_alone(job.asset_id, &reason)),
                }
            }
            Made::NoCodec => report.no_codec += 1,
            Made::NotAPicture => report.not_pictures += 1,
            Made::Withheld => report.maybe_sent += 1,
            Made::Failed(reason) => report.failed.push((job.asset_id, reason)),
            // Only a run that is over gives a job up, and this one is not.
            Made::GivenUp => report.remaining += 1,
        }
        Ok(())
    }

    /// Make the preview an import left for later, and again what a power cut left short of its
    /// thumbnail, before `asset` is uploaded for the first time. The
    /// server takes the derivatives of an asset with its create, and no client sends one afterwards
    /// once the photo was edited. A failure costs the preview and not the upload, so it is logged.
    pub(in crate::lifecycle) fn make_missing_before_upload(&self, asset: &AssetState) {
        let record = match self.derivative_record(asset) {
            Ok(record) => record,
            Err(reason) => {
                tracing::warn!(asset_id = %asset.asset_id, %reason, "derivatives: left alone");
                return;
            }
        };
        let mut manifests = record.manifests();
        manifests.retain(|manifest| !is_void_marker(asset, manifest));
        let has = |role| manifests.iter().any(|m| m.core.role == role);
        if has(DerivativeRole::Thumbnail) && self.is_known_sent(asset) {
            return;
        }
        let mut lacks = self.lacks(asset, &record);
        if has(DerivativeRole::Thumbnail) {
            // A format that the import could not make of a tier it did make is left to a run.
            lacks.wanted.retain(|(tier, _)| {
                let role = tier.role();
                lacks.anew.contains(&role) || !has(role)
            });
        } else if self.may_be_sent(asset) {
            // The record may have been lost. What the feed does not list is made now, and sent.
            lacks.wanted.retain(|(tier, _)| !has(tier.role()));
        } else if !manifests.is_empty() {
            // The import could make no thumbnail of it.
            return;
        }
        if lacks.wanted.is_empty() {
            return;
        }
        if !self.may_derive(asset) || !self.has_original(&asset.asset_id) {
            return;
        }
        let job = self.job(asset, lacks);
        let kept = match job.work(&()) {
            Made::Encoded(encoded) => self
                .keep_encoded(asset, record, &job.lacks.anew, encoded)
                .map(drop),
            Made::Failed(reason) => Err(LifecycleError::Io(reason)),
            Made::NoCodec | Made::NotAPicture | Made::Withheld | Made::GivenUp => Ok(()),
        };
        if let Err(error) = kept {
            tracing::warn!(
                asset_id = %asset.asset_id,
                %error,
                "derivatives: what this photo lacks could not be made; it is uploaded without"
            );
        }
    }

    /// What `asset` has not got, by its `record` and the pictures that are whole. A tier that a newer
    /// version went on with is that version's to complete.
    ///
    /// A tier with a picture that is not whole is made anew as long as nobody else has seen its
    /// chain. A second manifest after the old one would send the picture twice, or link to one that
    /// is not sent. Once others may have the chain, it goes on.
    fn lacks(&self, asset: &AssetState, record: &DerivativeRecord) -> Lacks {
        self.lacks_beside(asset, record, self.whole_ones(asset, &record.manifests()))
    }

    /// [`lacks`](Self::lacks), where the pictures of `whole` are the whole ones.
    fn lacks_beside(
        &self,
        asset: &AssetState,
        record: &DerivativeRecord,
        mut whole: Vec<DerivativeManifest>,
    ) -> Lacks {
        let manifests = &record.manifests();
        let mut anew: Vec<DerivativeRole> = Vec::new();
        for DerivativeManifest { core, .. } in manifests {
            let is_whole = whole
                .iter()
                .any(|m| m.core.role == core.role && m.core.format == core.format);
            if !is_whole && !anew.contains(&core.role) {
                anew.push(core.role);
            }
        }
        // A tier with something this build cannot make, such as an embedding or a format it has no
        // encoder for, is not replaced: that would drop a picture that may be sound.
        anew.retain(|role| {
            let is_tier = DerivativeTier::GENERATED
                .iter()
                .any(|tier| tier.role() == *role);
            let mut of_role = manifests.iter().filter(|m| m.core.role == *role);
            let is_ours_to_make = |m: &DerivativeManifest| {
                is_original_marker(m)
                    || DerivativeFormat::parse(&m.core.format)
                        .is_some_and(DerivativeFormat::is_encodable)
            };
            is_tier && of_role.all(is_ours_to_make)
        });
        anew.retain(|role| !record.is_newer(*role));
        if !anew.is_empty() && self.may_be_sent(asset) {
            anew.clear();
        }
        whole.retain(|manifest| !anew.contains(&manifest.core.role));
        let mut wanted = missing_from(&whole);
        wanted.retain(|(tier, _)| !record.is_newer(tier.role()));
        let missing = wanted.len();
        let lost = self.lost_tiers(asset, manifests);
        wanted.retain(|(tier, _)| !lost.contains(&tier.role()));
        Lacks {
            withheld: wanted.len() < missing,
            wanted,
            anew,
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
        let dir = self.pictures_dir(&self.home_folder(asset));
        let stem = asset.asset_id.simple().to_string();
        let is_whole = |manifest: &&DerivativeManifest| {
            let core = &manifest.core;
            let name = derivative_role_name(core.role);
            if is_original_marker(manifest) {
                return !is_void_marker(asset, manifest);
            }
            read_derivative_bytes(&dir, &stem, name, &core.format).is_some_and(|bytes| {
                self.derivative_ciphertext(asset, album, album.current_epoch, manifest, &bytes)
                    .is_some()
            })
        };
        manifests.iter().filter(is_whole).cloned().collect()
    }

    /// The variants of `asset` that [`make_missing_derivatives`](Self::make_missing_derivatives)
    /// would try to make, each with whether a picture of it was made before and is gone or torn.
    /// Without `content` no picture is read, and one is torn when it has not the size that was signed.
    /// Whether a photo never drawn can be is told by its ending. With it comes whether more is
    /// missing that is not made because it may have been sent.
    ///
    /// # Errors
    ///
    /// Why the record of its derivatives cannot be read. Such a photo is left as it is.
    pub(in crate::lifecycle) fn derivative_gaps(
        &self,
        asset: &AssetState,
        content: bool,
    ) -> std::result::Result<(Vec<(DerivativeRole, bool)>, bool), String> {
        if asset_is_deleted(asset) || !self.may_derive(asset) || !self.has_original(&asset.asset_id)
        {
            return Ok((Vec::new(), false));
        }
        let record = self.derivative_record(asset)?;
        let manifests = record.manifests();
        let whole = if content {
            self.whole_ones(asset, &manifests)
        } else {
            self.sized_ones(asset, &manifests)
        };
        let can_be_drawn = StillFormat::detect(&[], &asset.ext).is_some_and(|format| {
            SystemDecoder::reads(format)
                && !(asset.is_from_guest() && format.needs_platform_decoder())
        });
        let mut missing = missing_from(&whole);
        missing.retain(|(tier, _)| !record.is_newer(tier.role()));
        let all = missing.len();
        let lost = self.lost_tiers(asset, &manifests);
        missing.retain(|(tier, _)| !lost.contains(&tier.role()));
        let withheld = can_be_drawn && missing.len() < all;
        let gaps = missing
            .into_iter()
            .map(|(tier, format)| {
                let was_made = manifests.iter().any(|manifest| {
                    manifest.core.role == tier.role() && manifest.core.format == format.mime()
                });
                (tier.role(), was_made)
            })
            .filter(|(_, was_made)| *was_made || can_be_drawn)
            .collect();
        Ok((gaps, withheld))
    }

    /// Those of `manifests` whose picture is here with the size that was signed. No picture is read,
    /// so one of zeros passes.
    fn sized_ones(
        &self,
        asset: &AssetState,
        manifests: &[DerivativeManifest],
    ) -> Vec<DerivativeManifest> {
        let sized = manifests.iter();
        sized
            .filter(|manifest| self.has_signed_size(asset, manifest))
            .cloned()
            .collect()
    }

    /// Whether the picture of `manifest` is here with the size that was signed, or the original
    /// stands for it.
    fn has_signed_size(&self, asset: &AssetState, manifest: &DerivativeManifest) -> bool {
        let core = &manifest.core;
        let ending = DerivativeFormat::parse(&core.format).and_then(DerivativeFormat::extension);
        if is_original_marker(manifest) {
            return !is_void_marker(asset, manifest);
        }
        ending.is_some_and(|ending| {
            let stem = asset.asset_id.simple();
            let name = derivative_role_name(core.role);
            let picture = self
                .pictures_dir(&self.home_folder(asset))
                .join(format!("{stem}.{name}.{ending}"));
            fs::metadata(picture).is_ok_and(|meta| meta.len() == core.plaintext_size)
        })
    }

    /// What is recorded of the derivatives of `asset`.
    fn derivative_record(
        &self,
        asset: &AssetState,
    ) -> std::result::Result<DerivativeRecord, String> {
        DerivativeRecord::read(&self.home_folder(asset), asset.asset_id)
    }

    /// Whether a derivative of `asset` is this device's to make. Those of an asset another device
    /// added are links of a chain that device began, and a second chain would fork it.
    fn may_derive(&self, asset: &AssetState) -> bool {
        let ours = asset.chain.records().first().is_some_and(|create| {
            create.manifest.core.created_by_device == self.account.device.device_id
        });
        ours && self.is_in_place(&asset.asset_id)
            && self
                .album(&asset.album_id)
                .is_ok_and(|album| album.write_tier_signer().is_ok())
    }

    fn job(&self, asset: &AssetState, lacks: Lacks) -> Job {
        Job {
            asset_id: asset.asset_id,
            original: self.media_path(asset),
            ext: asset.ext.clone(),
            signed: asset.sidecar.hash,
            from_guest: asset.is_from_guest(),
            lacks,
        }
    }

    /// The tiers a server or another device may have of `asset` without its record, which is
    /// `manifests`, naming them: they were sent, and the record was lost since. Nothing of them is
    /// signed, because receivers refuse a second chain.
    ///
    /// A record is flushed before anything is sent, so one that was not lost names all that was. One
    /// made after a loss must not pass for it. So a record is taken for whole when it names a
    /// thumbnail, and a thumbnail is begun only where that leaves no other tier unaccounted for.
    ///
    /// A void marker names nothing. Early builds sent markers, so a tier with one is begun only where
    /// the feed lists the photo without that tier: a server may have the marker at the chain's start.
    fn lost_tiers(
        &self,
        asset: &AssetState,
        manifests: &[DerivativeManifest],
    ) -> Vec<DerivativeRole> {
        let (void, named): (Vec<_>, Vec<_>) =
            manifests.iter().partition(|m| is_void_marker(asset, m));
        let is_in = |those: &[&DerivativeManifest], role| those.iter().any(|m| m.core.role == role);
        let is_whole = is_in(&named, DerivativeRole::Thumbnail);
        if (is_whole && void.is_empty()) || !self.may_be_sent(asset) {
            return Vec::new();
        }
        let tiers = DerivativeTier::GENERATED.iter().map(|tier| tier.role());
        let mut lost: Vec<_> = tiers
            .filter(|role| {
                !is_in(&named, *role)
                    && (!is_whole || is_in(&void, *role))
                    && !self.is_listed_without(&asset.asset_id, *role)
            })
            .collect();
        if is_whole {
            return lost;
        }
        if !lost.is_empty() && !lost.contains(&DerivativeRole::Thumbnail) {
            lost.push(DerivativeRole::Thumbnail);
        }
        lost
    }

    /// Seal, sign and store `encoded` after the manifests of `record`, which are all `asset` has, and in the place
    /// of those of the tiers `anew`. Returns what was kept, and what the encoder refused.
    fn keep_encoded(
        &self,
        asset: &AssetState,
        mut record: DerivativeRecord,
        anew: &[DerivativeRole],
        encoded: EncodedStill,
    ) -> Result<Kept> {
        let asset_id = asset.asset_id;
        let manifests = record.manifests();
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
        let home = self.home_folder(asset);
        let dir = self.pictures_dir(&home);
        // No key of a manifest that goes is drawn again either.
        let ExistingDerivatives { sealed, .. } = ExistingDerivatives::of(&manifests);
        record.remove(|role| anew.contains(&role));
        let ExistingDerivatives { heads, .. } = ExistingDerivatives::of(&record.manifests());
        let existing = ExistingDerivatives { heads, sealed };
        let made = self
            .sign_encoded(encoded, asset_id, asset.album_id, sealing, existing)?
            .map_err(|error: MediaError| {
                LifecycleError::Io(format!("signing a derivative of {asset_id}: {error}"))
            })?;

        let refused = made.deferred;
        if !refused.is_empty() {
            tracing::warn!(%asset_id, ?refused, "derivatives: the encoder refused some of the missing");
        }
        if made.generated.is_empty() {
            return Ok(Kept {
                roles: Vec::new(),
                refused,
            });
        }
        let stem = asset_id.simple();
        let mut roles = Vec::new();
        for derivative in made.generated {
            if let Some(ext) = derivative.format.extension() {
                fs::create_dir_all(&dir).map_err(|e| write_error(&dir, &e))?;
                let path = dir.join(format!("{stem}.{}.{ext}", derivative.tier.role_name()));
                write_durable(&path, &derivative.bytes).map_err(|e| write_error(&path, &e))?;
            }
            debug_assert!(
                derivative.format != DerivativeFormat::Original || derivative.bytes.is_empty()
            );
            roles.push(derivative.tier.role());
            record
                .push(derivative.manifest)
                .map_err(|e| LifecycleError::Cbor(e.to_string()))?;
        }
        // Last, and whole: until it names them, the files above are nobody's and are made again.
        let path = DerivativeRecord::path(&home, asset_id);
        let bundle = record
            .encode()
            .map_err(|e| LifecycleError::Cbor(e.to_string()))?;
        write_durable(&path, &bundle).map_err(|e| write_error(&path, &e))?;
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
