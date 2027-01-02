//! The durable write of an asset: staging, flushes, renames, their order, and the undo.
//!
//! - A file is written to `{name}.tmp` and flushed before a rename publishes it, so its name holds its
//!   previous bytes or the new ones, never a torn mix. The folder is flushed after the renames.
//! - The renames of an asset run sidecar, sealed metadata, original, chain. The chain is what puts an
//!   asset in the library, so a crash before it leaves files that are reported and no asset.
//! - A new original replaces no other file. A failed first write takes away what it made, and a failed
//!   rewrite puts back what it replaced ([`Rewrite`]).
//!
//! An original that is renamed into the library, and not copied, has an order of its own
//! (`lifecycle/relocate.rs`), made of the same [`stage`] and [`create_dir_durable`].

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use capsule_core::cbor;
use capsule_core::crypto::hash::{Hash32, Sha256Hasher};
use uuid::Uuid;

use super::super::commit::Rewrite;
use super::super::{AssetState, LifecycleError, Result, Workspace, media_dir, media_file_path};
use crate::export::place::move_to_free_name;
use crate::import::relocate::steps::{Step, reach};
#[cfg(test)]
use crate::library::media_name::{MediaName, Record, classify_path};
use crate::utils::paths::{sync_dir, tmp_path};

/// A rename in [`Workspace::write_signed_artifacts`] a test can make fail after its `.tmp`
/// write — the crash the temp-then-rename writes exist to survive (maintenance doc, Atomic
/// Writes).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::lifecycle) enum WriteFault {
    /// Before the signed sidecar is renamed into place.
    SidecarRename,
    /// Before the provenance chain is renamed into place — the sidecar and blob already are.
    ChainRename,
    /// The process dies at the same point: nothing after it runs, the undo of a rewrite included.
    Crash,
    /// After a purge removed the original, before it removes anything else.
    PurgeSidecar,
}

// The armed fault and how many matching renames to let through before it fires.
// `#[cfg(test)]` and thread-local for the same reasons as `derivatives::SealerFault`: absent
// from a release build, and a test seam that stays out of a production signature.
#[cfg(test)]
thread_local! {
    static WRITE_FAULT: std::cell::Cell<Option<(WriteFault, u32)>> =
        const { std::cell::Cell::new(None) };
}

/// Run `body` with the `skip + 1`-th rename at `point` failing after its `.tmp` write (the
/// earlier ones succeed), disarming after.
#[cfg(test)]
pub(in crate::lifecycle) fn with_write_fault<T>(
    point: WriteFault,
    skip: u32,
    body: impl FnOnce() -> T,
) -> T {
    WRITE_FAULT.with(|slot| slot.set(Some((point, skip))));
    let out = body();
    WRITE_FAULT.with(|slot| slot.set(None));
    out
}

/// Whether the armed fault fires at `point` now; counts down the renames it lets through.
#[cfg(test)]
fn write_fault_fires(point: WriteFault) -> bool {
    WRITE_FAULT.with(|slot| match slot.get() {
        Some((armed, 0)) if armed == point => {
            slot.set(None);
            true
        }
        Some((armed, n)) if armed == point => {
            slot.set(Some((armed, n - 1)));
            false
        }
        _ => false,
    })
}

/// Fail with an injected-fault error when the armed fault fires at `point`.
#[cfg(test)]
pub(in crate::lifecycle) fn inject_write_fault(point: WriteFault) -> Result<()> {
    if write_fault_fires(point) {
        return Err(LifecycleError::Io(format!(
            "injected fault: crashed before the {point:?} rename"
        )));
    }
    Ok(())
}

/// Whether `error` stands for the death of the process, after which nothing can be undone.
#[cfg(test)]
fn is_crash(error: &LifecycleError) -> bool {
    error
        .to_string()
        .contains(&format!("{:?}", WriteFault::Crash))
}

/// What the commit of a staged file may replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Over {
    /// The version of the same file that is there.
    Previous,
    /// Nothing. Another file at the target stays, and the commit fails.
    Nothing,
}

/// A file written to `{target}.tmp`, waiting to be renamed to `target`.
#[must_use = "a staged file lands only when committed"]
pub(in crate::lifecycle) struct Staged {
    pub(super) tmp: std::path::PathBuf,
    pub(super) target: std::path::PathBuf,
    pub(super) over: Over,
}

impl Staged {
    /// Rename the staged file into place: atomic on one filesystem, so `target` holds either
    /// its previous bytes or the new ones, never a torn mix.
    ///
    /// # Errors
    ///
    /// The rename failed, or there is another file at `target` that this one may not replace. One
    /// with the same bytes, as a write that was cut before its chain leaves, is no other file.
    pub(in crate::lifecycle) fn commit(self) -> Result<()> {
        let renamed = match self.over {
            Over::Previous => fs::rename(&self.tmp, &self.target),
            Over::Nothing => match move_to_free_name(&self.tmp, &self.target) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if !self.is_at_target() {
                        tracing::error!(target = %self.target.display(), "a file is in the way; it is not replaced");
                        return Err(LifecycleError::Io(format!(
                            "{} exists and is another file; it was not replaced",
                            self.target.display()
                        )));
                    }
                    fs::remove_file(&self.tmp)
                }
                moved => moved,
            },
        };
        renamed.map_err(|e| {
            LifecycleError::Io(format!("rename into {}: {e}", self.target.display()))
        })?;
        #[cfg(test)]
        crate::utils::power_cut::note(crate::utils::power_cut::Step::Rename(self.tmp, self.target));
        Ok(())
    }

    /// Whether the file at the target has the bytes of the staged one.
    fn is_at_target(&self) -> bool {
        let is_file = fs::symlink_metadata(&self.target).is_ok_and(|meta| meta.is_file());
        is_file
            && match (hash_file(&self.tmp), hash_file(&self.target)) {
                (Ok(staged), Ok(there)) => staged == there,
                _ => false,
            }
    }
}

/// Write `bytes` to `{target}.tmp` and fsync it, without touching `target`. The data is on disk
/// before the rename can publish it, so a crash after the rename never exposes an empty file.
pub(in crate::lifecycle) fn stage(target: &Path, bytes: &[u8]) -> Result<Staged> {
    let tmp = tmp_path(target);
    write_synced(&tmp, bytes)
        .map_err(|e| LifecycleError::Io(format!("stage {}: {e}", tmp.display())))?;
    Ok(Staged {
        tmp,
        target: target.to_path_buf(),
        over: Over::Previous,
    })
}

/// Write `bytes` to `path` and fsync the file before returning.
fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    crate::library::volume::faults::check(path)?;
    reach(Step::Write)?;
    let mut file = fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    #[cfg(test)]
    {
        use crate::utils::power_cut::{Step, note};
        note(Step::Write(path.to_owned(), bytes.to_owned()));
        note(Step::Flush(path.to_owned()));
    }
    Ok(())
}

/// Rename every staged file into place, in order.
fn rename_all(staged: impl IntoIterator<Item = Staged>) -> Result<()> {
    for file in staged {
        #[cfg(test)]
        {
            match classify_path(&file.target) {
                Some((_, MediaName::Record(Record::Chain))) => {
                    inject_write_fault(WriteFault::ChainRename)?;
                    inject_write_fault(WriteFault::Crash)?;
                }
                Some((_, MediaName::Record(Record::Sidecar))) => {
                    inject_write_fault(WriteFault::SidecarRename)?;
                }
                _ => {}
            }
        }
        reach(Step::Publish).map_err(|e| LifecycleError::Io(e.to_string()))?;
        file.commit()?;
    }
    Ok(())
}

/// Create `dir` and every missing ancestor, fsyncing each new directory's entry in its parent,
/// so a crash after an import cannot lose the shard directory its files were written into.
pub(in crate::lifecycle) fn create_dir_durable(dir: &Path) -> Result<()> {
    let missing: Vec<&Path> = dir.ancestors().take_while(|p| !p.is_dir()).collect();
    fs::create_dir_all(dir)
        .map_err(|e| LifecycleError::Io(format!("create {}: {e}", dir.display())))?;
    for created in missing {
        if let Some(parent) = created.parent() {
            sync_dir_entries(parent)?;
        }
    }
    Ok(())
}

/// Fsync `dir`, making the entries just written or renamed into it durable.
pub(in crate::lifecycle) fn sync_dir_entries(dir: &Path) -> Result<()> {
    sync_dir(dir).map_err(|e| LifecycleError::Io(format!("fsync {}: {e}", dir.display())))
}

/// A writer that only hashes what it is given: the sink [`io::copy`] streams a file into to
/// digest it one buffer at a time.
struct HashSink<'a>(&'a mut Sha256Hasher);

impl Write for HashSink<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// SHA-256 of the file at `path`, read one buffer at a time.
pub(in crate::lifecycle) fn hash_file(path: &Path) -> io::Result<Hash32> {
    let mut hasher = Sha256Hasher::new();
    io::copy(&mut fs::File::open(path)?, &mut HashSink(&mut hasher))?;
    Ok(hasher.finalize())
}

/// The original of an asset whose files are written.
pub(in crate::lifecycle) enum OriginalToWrite {
    /// It waits under its staged name.
    Staged(StagedOriginal),
    /// The caller put it at the media path for this asset, so it goes again if the write fails.
    Placed,
    /// It was at the media path before, so it stays whatever happens.
    Held,
}

/// An import's library copy of its original, written to `{media}.tmp` while it is encrypted
/// and renamed into place only once the asset has self-verified. Dropped uncommitted — the
/// import failed after the copy began — it removes the `.tmp`, so a failed import leaves no
/// plaintext behind; a crash leaves it to the startup scrub.
#[must_use = "a staged original lands only when committed, and is removed otherwise"]
pub(in crate::lifecycle) struct StagedOriginal(pub(super) Option<Staged>);

impl StagedOriginal {
    /// Let the copy take the place of the original that is there. The caller holds that one.
    pub(in crate::lifecycle) fn replacing(mut self) -> Self {
        if let Some(staged) = &mut self.0 {
            staged.over = Over::Previous;
        }
        self
    }

    /// Rename the copy into place.
    pub(in crate::lifecycle) fn commit(mut self) -> Result<()> {
        let Some(staged) = self.0.take() else {
            return Ok(());
        };
        let tmp = staged.tmp.clone();
        staged.commit().inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }
}

impl Drop for StagedOriginal {
    fn drop(&mut self) {
        if let Some(staged) = self.0.take() {
            let _ = fs::remove_file(&staged.tmp);
        }
    }
}

impl Workspace {
    /// Create the empty `{media}.tmp` of the asset filed under `capture_utc`, `asset_id` and
    /// `ext`, for a caller to stream its original into and read back. The caller fsyncs the file
    /// and hands the guard to [`write_staged_asset`](Self::write_staged_asset) once the bytes
    /// have verified; dropping the guard removes them.
    pub(in crate::lifecycle) fn stage_original(
        &self,
        capture_utc: i64,
        asset_id: Uuid,
        ext: &str,
    ) -> Result<(StagedOriginal, fs::File)> {
        self.ensure_replaceable(&asset_id)?;
        create_dir_durable(&media_dir(&self.root, capture_utc))?;
        let target = media_file_path(&self.root, capture_utc, asset_id, ext);
        let tmp = tmp_path(&target);
        let file = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| LifecycleError::Io(format!("create {}: {e}", tmp.display())))?;
        Ok((
            StagedOriginal(Some(Staged {
                tmp,
                target,
                over: Over::Nothing,
            })),
            file,
        ))
    }

    /// Write the signed artifacts of `asset` and rename its staged original into place among them:
    /// after the sidecar and before the chain, so that a crash at any point leaves no original
    /// without a sidecar that names it. One fsync of the directory makes all of it durable.
    ///
    /// When the write fails before the chain is on disk, nothing anchors the other files, so those
    /// that this run made are removed again: a failed import, restore or adoption leaves nothing
    /// behind. What was there before stays, an original above all.
    pub(in crate::lifecycle) fn write_staged_asset(
        &self,
        asset: &AssetState,
        original: OriginalToWrite,
    ) -> Result<()> {
        // A path that cannot be looked at may hold a file.
        let is_absent = |path: &Path| matches!(path.try_exists(), Ok(false));
        let chain = self.provenance_path(asset);
        let signed = [self.sidecar_path(asset), self.metadata_blob_path(asset)];
        let staged = signed.iter().chain([&chain]).map(|path| tmp_path(path));
        let mut added: Vec<PathBuf> = staged.collect();
        added.extend(signed.into_iter().filter(|path| is_absent(path)));
        let media = self.media_path(asset);
        let is_ours = match &original {
            OriginalToWrite::Staged(_) => is_absent(&media),
            OriginalToWrite::Placed => true,
            OriginalToWrite::Held => false,
        };
        if is_ours {
            added.push(media);
        }
        let original = match original {
            OriginalToWrite::Staged(staged) => Some(staged),
            OriginalToWrite::Placed | OriginalToWrite::Held => None,
        };
        self.commit_with_original(&[asset], original)
            .inspect_err(|error| {
                #[cfg(test)]
                if is_crash(error) {
                    return;
                }
                if chain.exists() {
                    return;
                }
                added.retain(|path| fs::remove_file(path).is_err() && path.exists());
                tracing::warn!(
                    asset_id = %asset.asset_id,
                    %error,
                    left = ?added,
                    "the asset was not written; what there was of it is removed"
                );
            })
    }

    /// Place the plaintext original at `src` as `asset`'s library original, durably, and only if
    /// it hashes to `expected`. Another file at the media path is not replaced. Returns its length.
    pub(in crate::lifecycle) fn place_original_from(
        &self,
        asset: &AssetState,
        src: &Path,
        expected: Hash32,
    ) -> Result<u64> {
        self.place_original(asset, src, expected, Over::Nothing)
    }

    /// [`place_original_from`](Self::place_original_from) over the original that is there, which the
    /// caller holds ([`hold_superseded`](Self::hold_superseded)).
    pub(in crate::lifecycle) fn replace_original_from(
        &self,
        asset: &AssetState,
        src: &Path,
        expected: Hash32,
    ) -> Result<u64> {
        self.place_original(asset, src, expected, Over::Previous)
    }

    /// The file is copied to `{media}.tmp`, the staged copy is hashed, and it is renamed to
    /// the media path only once its SHA-256 is `expected`, then fsynced with its directory.
    /// Hashing the staged copy rather than `src` means the bytes checked are the bytes placed.
    /// The copy is never a hard link: `src` stays where it is for the caller to keep, and a
    /// linked original would share its inode, so a later in-place write to `src` would change
    /// the library original unchecked. `fs::copy` clones the extents where the filesystem can
    /// (`clonefile` on APFS, `copy_file_range` on Btrfs and XFS), which is copy-on-write and
    /// so equally independent of `src`. On a mismatch the staged copy is removed and
    /// [`LifecycleError::OriginalMismatch`] returned; nothing reaches the media path.
    fn place_original(
        &self,
        asset: &AssetState,
        src: &Path,
        expected: Hash32,
        over: Over,
    ) -> Result<u64> {
        self.ensure_in_place(&asset.asset_id)?;
        let dir = self.dir_of(asset);
        create_dir_durable(&dir)?;
        let target = self.media_path(asset);
        let tmp = tmp_path(&target);
        let _ = fs::remove_file(&tmp);
        fs::copy(src, &tmp).map_err(|e| {
            LifecycleError::Io(format!("copy {} to {}: {e}", src.display(), tmp.display()))
        })?;
        let staged = StagedOriginal(Some(Staged {
            tmp: tmp.clone(),
            target: target.clone(),
            over,
        }));
        let mut file = fs::File::open(&tmp)
            .map_err(|e| LifecycleError::Io(format!("open {}: {e}", tmp.display())))?;
        let mut hasher = Sha256Hasher::new();
        let len = io::copy(&mut file, &mut HashSink(&mut hasher))
            .map_err(|e| LifecycleError::Io(format!("read {}: {e}", tmp.display())))?;
        if hasher.finalize() != expected {
            tracing::warn!(
                asset_id = %asset.asset_id,
                src = %src.display(),
                "the original handed over does not hash to its signed digest; not placing it"
            );
            return Err(LifecycleError::OriginalMismatch(asset.asset_id));
        }
        file.sync_all()
            .map_err(|e| LifecycleError::Io(format!("fsync {}: {e}", tmp.display())))?;
        staged.commit()?;
        sync_dir_entries(&dir)?;
        tracing::debug!(
            asset_id = %asset.asset_id,
            bytes = len,
            "verified original copied into the library"
        );
        Ok(len)
    }

    /// The signed half of an asset's files: the sidecar, the
    /// provenance chain, and the sealed metadata blob — everything but the plaintext. The
    /// right call for a writer whose plaintext is already on disk and unchanged (a metadata
    /// edit), which then needs neither to read nor to write the original.
    ///
    /// See [`commit_signed_artifacts`](Self::commit_signed_artifacts), of which this is one
    /// asset.
    pub(in crate::lifecycle) fn write_signed_artifacts(&self, asset: &AssetState) -> Result<()> {
        self.commit_signed_artifacts(&[asset])
    }

    /// Write the signed files of every asset of `assets`, all or none.
    ///
    /// Every file is staged to `{name}.tmp` before any is renamed, so a crash while writing
    /// leaves the previous files. An asset's renames run sidecar, then sealed metadata blob, then
    /// provenance chain: the chain is what anchors an asset
    /// ([`UnanchoredSidecar`](crate::lifecycle::UnanchoredSidecar)), so it lands last, and an
    /// interrupted first write leaves a chainless signed sidecar that `open` reports rather than
    /// a torn chain that counts as anchored and hides the asset.
    ///
    /// When any asset is already on disk the renames are one [`Rewrite`]: what they replace is
    /// recorded first, and a failure or a crash before the last of them puts all of it back. A
    /// stale `.tmp` is the startup scrub's to remove.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NewerVersion`], with nothing written, when a newer version wrote the files
    /// of any of `assets`: every signed file of an asset is written here, so no caller replaces one.
    /// [`LifecycleError::MetadataChanged`], with nothing written either, when the sealed metadata an
    /// asset keeps is not in its file any more.
    pub(in crate::lifecycle) fn commit_signed_artifacts(
        &self,
        assets: &[&AssetState],
    ) -> Result<()> {
        self.commit_with_original(assets, None)
    }

    /// [`commit_signed_artifacts`](Self::commit_signed_artifacts), with the staged `original` of the
    /// last asset renamed right before its chain.
    fn commit_with_original(
        &self,
        assets: &[&AssetState],
        original: Option<StagedOriginal>,
    ) -> Result<()> {
        for asset in assets {
            self.ensure_replaceable(&asset.asset_id)?;
            // An action that mints no blob leaves the file it is in, which must still be the one
            // this library knows. Asked before anything is staged, so a refusal writes nothing.
            if asset.metadata_blob.unwritten().is_none() {
                self.sealed_metadata_of(asset)?;
            }
        }
        let mut staged = Vec::new();
        let mut dirs = std::collections::BTreeSet::new();
        for asset in assets {
            let dir = self.dir_of(asset);
            create_dir_durable(&dir)?;
            dirs.insert(dir);
            let chain = cbor::to_canonical_vec(&asset.chain.records().to_vec())
                .map_err(|e| LifecycleError::Cbor(e.to_string()))?;
            staged.push(stage(
                &self.sidecar_path(asset),
                &asset.sidecar.to_canonical_vec(),
            )?);
            // The sealed metadata blob. Un-regenerable (its nonce is folded into the blob key),
            // AMK ciphertext, and required by `export_backup` and upload — so it is written
            // beside the chain rather than held only in memory. An action that mints no blob
            // (`delete` / `trash-restore`) leaves the previous file in place.
            if let Some(blob) = asset.metadata_blob.unwritten() {
                staged.push(stage(&self.metadata_blob_path(asset), blob)?);
            }
            staged.push(stage(&self.provenance_path(asset), &chain)?);
        }
        let rewrite = if assets
            .iter()
            .any(|asset| self.provenance_path(asset).exists())
        {
            let targets: Vec<std::path::PathBuf> =
                staged.iter().map(|file| file.target.clone()).collect();
            Some(Rewrite::begin(&self.root, &targets)?)
        } else {
            None
        };

        let last = staged.pop();
        let renamed = rename_all(staged)
            .and_then(|()| original.map_or(Ok(()), StagedOriginal::commit))
            .and_then(|()| rename_all(last))
            .and_then(|()| {
                // One fsync of each directory makes its renames durable, and with them that of the
                // original in the same directory.
                dirs.iter().try_for_each(|dir| sync_dir_entries(dir))
            });
        if let Err(error) = renamed {
            #[cfg(test)]
            if error.to_string().contains("Crash") {
                return Err(error);
            }
            if let Some(rewrite) = rewrite {
                rewrite.undo();
            }
            return Err(error);
        }
        if let Some(rewrite) = rewrite {
            rewrite.commit()?;
        }
        let mut copy = self.record_copy();
        for asset in assets {
            copy.changed(self.dir_of(asset), asset.asset_id);
        }
        drop(copy);
        tracing::trace!(
            assets = assets.len(),
            "signed artifacts renamed into place and fsynced: sidecar, blob, chain"
        );
        Ok(())
    }

    /// Durably keep `blob`, the sealed metadata blob `asset`'s `create` binds, at
    /// [`create_metadata_blob_path`](Self::create_metadata_blob_path): staged, renamed and
    /// fsynced before the edit that supersedes it renames anything of its own, so a crash
    /// between the two leaves the create's bytes on disk twice rather than nowhere.
    pub(in crate::lifecycle) fn write_create_metadata_blob(
        &self,
        asset: &AssetState,
        blob: &[u8],
    ) -> Result<()> {
        self.ensure_replaceable(&asset.asset_id)?;
        let path = self.create_metadata_blob_path_of(asset);
        let dir = path
            .parent()
            .expect("the create-metadata path has a shard directory")
            .to_path_buf();
        create_dir_durable(&dir)?;
        stage(&path, blob)?.commit()?;
        sync_dir_entries(&dir)?;
        tracing::debug!(
            asset_id = %asset.asset_id,
            bytes = blob.len(),
            "the metadata blob the create binds is kept before an edit replaces it"
        );
        Ok(())
    }
}
