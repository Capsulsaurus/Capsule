//! Renaming an original into the library, and putting one back (SSoT: import/pipeline §
//! Relocating).
//!
//! The original is the user's own file and may be the only one there is, so the order is fixed. The
//! import's record names the file before anything is done to it. The signed sidecar and its blob
//! come first, then the original by a rename, then the chain, each flushed before the next. The
//! chain is what puts the asset in the library: with it the file stays, and without it the file goes
//! back to where it was, at once where the program goes on and at the next open where it was cut.
//!
//! No function here removes an original. The one removal that can meet one takes away the second of
//! two names of the same file, after looking that it is that.

use std::collections::HashSet;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use capsule_core::cbor;
use uuid::Uuid;

use super::import::{create_dir_durable, stage};
use super::{AssetState, LifecycleError, Result, Workspace};
use crate::import::LeftInPlace;
use crate::import::record::{UnfinishedRelocation, unfinished_relocations};
use crate::import::relocate::steps::{Fault, Step, fails, reach};
use crate::import::relocate::{HeldOpen, Identity, rename_back, rename_in};
use crate::library::media_name::{Record, original_ending, original_name};
use crate::utils::paths::{sync_dir, tmp_path};

/// An original that an import renamed into the library and that could not be put back: no chain
/// anchors it, and its old place is taken or cannot be written. It is whole at `library`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrandedOriginal {
    /// Where it was.
    pub source: PathBuf,
    /// Where it is.
    pub library: PathBuf,
    /// Why it was not put back.
    pub why: String,
}

impl StrandedOriginal {
    /// Whether the folder it was in is there to take it back.
    #[must_use]
    pub fn has_its_folder(&self) -> bool {
        self.source.parent().is_none_or(Path::is_dir)
    }
}

/// The files of one asset in its folder.
struct Files {
    dir: PathBuf,
    original: PathBuf,
    sidecar: PathBuf,
    blob: PathBuf,
    chain: PathBuf,
}

/// What came of putting an original back.
enum PutBack {
    /// It is at its source path, and nothing of the import is left in the library.
    Done,
    /// It is whole at its source path, but not everything could be flushed or tidied, for this
    /// reason. The next open does it again.
    AtSource(String),
    /// It is whole in the library and stays there, for this reason.
    Stranded(String),
    /// It was not seen, because a place could not be looked at, for this reason. Nothing was done.
    Unseen(String),
    /// It is at neither place. Somebody else took it from its source path.
    Absent,
}

/// What the file system says of the file at `path`, a link not followed. `None` when nothing is there,
/// as under a name that is too long to be one.
fn look(path: &Path) -> io::Result<Option<Identity>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(Identity::of(&meta))),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::InvalidFilename
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Flush the folder that the file at `path` is in.
fn sync_folder_of(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => sync_dir(folder),
        _ => sync_dir(Path::new(".")),
    }
}

impl Files {
    fn of(dir: &Path, asset_id: Uuid, ext: &str) -> Self {
        Self {
            dir: dir.to_path_buf(),
            original: dir.join(original_name(&asset_id, ext)),
            sidecar: Record::Sidecar.path_in(dir, &asset_id),
            blob: Record::SealedMetadata.path_in(dir, &asset_id),
            chain: Record::Chain.path_in(dir, &asset_id),
        }
    }

    /// Look at the original at its place in the library.
    fn look_at_original(&self) -> io::Result<Option<Identity>> {
        fails(Fault::Look)?;
        look(&self.original)
    }

    /// The files an import made here itself, in the order they are removed in. The original is not
    /// one of them, and neither is the chain: without its original's return nothing is removed, and
    /// with a chain nothing is undone.
    fn records(&self) -> [PathBuf; 5] {
        [
            tmp_path(&self.chain),
            tmp_path(&self.blob),
            tmp_path(&self.sidecar),
            self.blob.clone(),
            self.sidecar.clone(),
        ]
    }

    /// Remove what the import made, now that the original is not here.
    fn remove_records(&self) -> io::Result<()> {
        for path in self.records() {
            debug_assert_ne!(path, self.original);
            reach(Step::RemoveRecords)?;
            match fs::remove_file(&path) {
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        sync_dir(&self.dir)
    }

    /// Put the original back to `source` if it is here. There must be no chain.
    fn put_back(&self, source: &Path) -> PutBack {
        let (here, there) = match (self.look_at_original(), look(source)) {
            (Ok(here), Ok(there)) => (here, there),
            (Err(error), _) | (Ok(None), Err(error)) => {
                return PutBack::Unseen(error.to_string());
            }
            (Ok(Some(_)), Err(error)) => {
                return PutBack::Stranded(format!("its old place cannot be looked at: {error}"));
            }
        };
        let returned = match (here, there) {
            (None, None) => return PutBack::Absent,
            // It may have come back by a rename that nobody flushed before the cut.
            (None, Some(_)) => self.flush_return(source),
            (Some(here), Some(there)) if here.is_second_name_of(&there) => {
                // A move that was cut between giving the one name and taking the other.
                reach(Step::Linked)
                    .and_then(|()| fs::remove_file(&self.original))
                    .and_then(|()| self.flush_return(source))
            }
            (Some(_), Some(_)) => {
                return PutBack::Stranded("something else is at its old place".to_owned());
            }
            (Some(here), None) => {
                let renamed =
                    reach(Step::PutBack).and_then(|()| rename_back(&self.original, source));
                if let Err(error) = renamed {
                    // Both names can be on the file now, and then it is where it was.
                    let is_back = look(source)
                        .ok()
                        .flatten()
                        .is_some_and(|there| there.is_same_file(&here));
                    return if is_back {
                        PutBack::AtSource(error.to_string())
                    } else {
                        PutBack::Stranded(error.to_string())
                    };
                }
                self.flush_return(source)
            }
        };
        match returned.and_then(|()| self.remove_records()) {
            Ok(()) => PutBack::Done,
            Err(error) => PutBack::AtSource(error.to_string()),
        }
    }

    /// Flush the folders the original came to and went from, before anything that says where it was
    /// is removed.
    fn flush_return(&self, source: &Path) -> io::Result<()> {
        reach(Step::FlushBack)?;
        sync_folder_of(source)?;
        sync_dir(&self.dir)
    }
}

/// How far a relocation came before it failed.
struct Failed {
    error: LifecycleError,
    /// Whether the original may have left its source path.
    moved: bool,
}

impl Failed {
    fn before(error: LifecycleError) -> Self {
        Self {
            error,
            moved: false,
        }
    }

    fn after(error: LifecycleError) -> Self {
        Self { error, moved: true }
    }
}

fn failed(what: &str, path: &Path) -> impl FnOnce(io::Error) -> LifecycleError {
    let what = format!("{what} {}", path.display());
    move |error| LifecycleError::Io(format!("{what}: {error}"))
}

impl Workspace {
    /// Write the signed files of `asset` and rename its `original` into the library among them.
    /// Returns whether all of it is known to be on disk; if not, the run's record must stay open, so
    /// that the next open looks again.
    ///
    /// # Errors
    ///
    /// The file is not in the library. It is at its source path, or the error is
    /// [`LifecycleError::NotPutBack`], which says where it is.
    pub(super) fn write_relocated_asset(
        &self,
        asset: &AssetState,
        original: &HeldOpen,
    ) -> Result<bool> {
        self.ensure_replaceable(&asset.asset_id)?;
        let dir = self.dir_of(asset);
        create_dir_durable(&dir)?;
        let files = Files::of(&dir, asset.asset_id, &asset.ext);
        let source = original.path();
        tracing::info!(
            asset_id = %asset.asset_id,
            source = %source.display(),
            library = %files.original.display(),
            "import: relocating an original"
        );
        let renamed = place(asset, original, &files);
        let Failed { error, moved } = match renamed {
            Ok(()) => return Ok(flush_chain(asset.asset_id, &files)),
            Err(failed) => failed,
        };
        match look(&files.chain) {
            Ok(None) => {}
            // The rename of the chain was reported as failed, and it is there.
            Ok(Some(_)) => {
                tracing::warn!(asset_id = %asset.asset_id, %error, "import: the chain is in place, so the original stays in the library");
                return Ok(false);
            }
            Err(unknown) => {
                return Err(not_seen(&files, source, format!("{error}; {unknown}")));
            }
        }
        if !moved {
            if let Err(left) = files.remove_records() {
                tracing::warn!(asset_id = %asset.asset_id, error = %left, "import: records of a file that was not imported stay");
                return Err(LifecycleError::PutBackUnfinished {
                    source_path: source.to_path_buf(),
                    why: format!("{error}; {left}"),
                });
            }
            return Err(error);
        }
        tracing::warn!(asset_id = %asset.asset_id, source = %source.display(), %error, "import: a relocation failed; putting the original back");
        match files.put_back(source) {
            PutBack::Done => {
                tracing::info!(asset_id = %asset.asset_id, source = %source.display(), "import: the original is back where it was");
                Err(error)
            }
            PutBack::AtSource(why) => Err(LifecycleError::PutBackUnfinished {
                source_path: source.to_path_buf(),
                why: format!("{error}; {why}"),
            }),
            PutBack::Stranded(why) => Err(not_put_back(&files, source, format!("{error}; {why}"))),
            PutBack::Unseen(why) => Err(not_seen(&files, source, format!("{error}; {why}"))),
            PutBack::Absent => Err(not_seen(
                &files,
                source,
                format!("{error}; it was found at neither place"),
            )),
        }
    }

    /// Take the index rows away of assets that were begun and have no chain. A row can outlive its
    /// chain in a power cut, and by it the next import would call the file that went back a duplicate
    /// of an asset that is not there, and its user could delete the only copy.
    pub(super) fn forget_chainless(&self, unfinished: &mut Unfinished) {
        for (asset_id, run_id) in &unfinished.chainless {
            if self.assets.contains_key(asset_id) {
                continue;
            }
            if let Err(error) = self.library.db.purge_asset(&asset_id.to_string()) {
                tracing::error!(%asset_id, %error, "workspace open: the index row of an import that was cut stays; the next open tries again");
                if let Some(runs) = &mut unfinished.runs {
                    runs.insert(*run_id);
                }
            }
        }
    }

    /// The originals that [`open`](Self::open) found in the library without a chain and could not
    /// put back. Each is whole, and the next open tries again.
    #[must_use]
    pub fn stranded_originals(&self) -> &[StrandedOriginal] {
        &self.stranded
    }
}

/// The error for an original of which it is not known whether it is at `source` or in the library.
fn not_seen(files: &Files, source: &Path, why: String) -> LifecycleError {
    tracing::error!(source = %source.display(), library = %files.original.display(), why, "import: where an original is could not be looked at; the next open looks again");
    LifecycleError::OriginalNotSeen {
        source_path: source.to_path_buf(),
        library: files.original.clone(),
        why,
    }
}

fn not_put_back(files: &Files, source: &Path, why: String) -> LifecycleError {
    let stranded = StrandedOriginal {
        source: source.to_path_buf(),
        library: files.original.clone(),
        why,
    };
    tracing::error!(source = %source.display(), library = %stranded.library.display(), why = stranded.why, "import: an original could not be put back; it stays in the library");
    LifecycleError::NotPutBack(Box::new(stranded))
}

/// Do every rename of a relocation, each flushed before the next, the chain last.
fn place(
    asset: &AssetState,
    original: &HeldOpen,
    files: &Files,
) -> std::result::Result<(), Failed> {
    let source = original.path();
    let chain = cbor::to_canonical_vec(&asset.chain.records().to_vec())
        .map_err(|e| Failed::before(LifecycleError::Cbor(e.to_string())))?;
    let sidecar = asset.sidecar.to_canonical_vec();
    let staged = |path: &Path, bytes: &[u8]| {
        reach(Step::Stage)
            .map_err(failed("stage", path))
            .and_then(|()| stage(path, bytes))
            .map_err(Failed::before)
    };
    let records = [
        staged(&files.sidecar, &sidecar)?,
        staged(
            &files.blob,
            asset.metadata_blob.unwritten().unwrap_or_default(),
        )?,
    ];
    let chain = staged(&files.chain, &chain)?;
    for record in records {
        reach(Step::Records)
            .map_err(failed("rename a record in", &files.dir))
            .and_then(|()| record.commit())
            .map_err(Failed::before)?;
    }
    reach(Step::FlushRecords)
        .and_then(|()| sync_dir(&files.dir))
        .map_err(failed("fsync", &files.dir))
        .map_err(Failed::before)?;

    let unchanged = original.is_unchanged().map_err(failed("look at", source));
    if !unchanged.map_err(Failed::before)? {
        tracing::warn!(source = %source.display(), "import: the file changed after it was read; it stays where it is");
        return Err(Failed::before(LifecycleError::SourceChanged(
            source.to_path_buf(),
        )));
    }
    reach(Step::Original)
        .and_then(|()| rename_in(source, &files.original))
        .and_then(|()| fails(Fault::RenameReports))
        .map_err(|error| {
            if error.kind() == ErrorKind::CrossesDevices {
                let reason = LeftInPlace::OtherFilesystem;
                return Failed::before(LifecycleError::LeftInPlace {
                    source_path: source.to_path_buf(),
                    reason,
                });
            }
            // A rename that was reported as failed may have been done all the same.
            // Where the library does not say, the source path does.
            let is_it = |found: &Identity| original.is(found);
            let moved = match files.look_at_original() {
                Ok(here) => here.is_some_and(|here| is_it(&here)),
                Err(_) => !matches!(look(source), Ok(Some(there)) if is_it(&there)),
            };
            Failed {
                error: failed("rename", source)(error),
                moved,
            }
        })?;
    let same = original
        .is_now_at(&files.original)
        .map_err(failed("look at", &files.original))
        .map_err(Failed::after)?;
    if !same {
        tracing::warn!(source = %source.display(), "import: the file changed while it was moved");
        return Err(Failed::after(LifecycleError::SourceChanged(
            source.to_path_buf(),
        )));
    }
    // The large-import rehearsal in xtask kills the process at this line.
    tracing::debug!(
        asset_id = %asset.asset_id,
        source = %source.display(),
        library = %files.original.display(),
        "import: the original is in the library, and its chain is not"
    );
    reach(Step::FlushLibrary)
        .and_then(|()| sync_dir(&files.dir))
        .map_err(failed("fsync", &files.dir))
        .map_err(Failed::after)?;
    reach(Step::FlushSource)
        .and_then(|()| sync_folder_of(source))
        .map_err(failed("fsync the folder of", source))
        .map_err(Failed::after)?;
    reach(Step::Chain)
        .map_err(failed("rename", &files.chain))
        .and_then(|()| chain.commit())
        .map_err(Failed::after)
}

/// Flush the rename of the chain. The asset is in the library either way.
fn flush_chain(asset_id: Uuid, files: &Files) -> bool {
    let flushed = reach(Step::FlushChain).and_then(|()| sync_dir(&files.dir));
    if let Err(error) = &flushed {
        tracing::error!(%asset_id, %error, "import: the chain of a relocated original was not flushed; the next open looks again");
    }
    flushed.is_ok()
}

/// What [`put_back_unfinished`] could not finish.
#[derive(Default)]
pub(super) struct Unfinished {
    pub(super) stranded: Vec<StrandedOriginal>,
    /// The assets that were begun and have no chain, so that they are none of the library, each with
    /// its run.
    pub(super) chainless: Vec<(Uuid, Uuid)>,
    /// The runs whose record must stay open, for the next open to try again. `None` when that is not
    /// known, and then every record stays as it is.
    pub(super) runs: Option<HashSet<Uuid>>,
}

/// Put every original back that a relocating import renamed into the library at `root` and was cut
/// before it wrote the chain of.
///
/// This comes before the assets are read and before the records of the imports are settled, because
/// the record is what says where a file was.
#[tracing::instrument(skip_all, fields(root = %root.display()))]
pub(super) fn put_back_unfinished(root: &Path) -> Unfinished {
    let (cut, unread) = match unfinished_relocations(root) {
        Ok(found) => found,
        Err(error) => {
            tracing::error!(%error, "workspace open: the records of the imports could not be listed; no original is put back now, and no record is settled");
            return Unfinished {
                runs: None,
                ..Unfinished::default()
            };
        }
    };
    let mut runs: HashSet<Uuid> = unread.into_iter().collect();
    if cut.is_empty() {
        return Unfinished {
            runs: Some(runs),
            ..Unfinished::default()
        };
    }
    let months = match month_dirs(&root.join("media")) {
        Ok(months) => months,
        Err(error) => {
            tracing::error!(%error, "workspace open: the media folders could not be listed; no original is put back now");
            runs.extend(cut.iter().map(|file| file.run_id));
            return Unfinished {
                runs: Some(runs),
                ..Unfinished::default()
            };
        }
    };
    let (mut stranded, mut chainless) = (Vec::new(), Vec::new());
    for file in cut {
        let mut has_no_chain = true;
        let ext = original_ending(&file.source);
        for dir in &months {
            let files = Files::of(dir, file.asset_id, &ext);
            has_no_chain &= settle_one(&file, &files, &mut stranded, &mut runs);
        }
        if has_no_chain {
            chainless.push((file.asset_id, file.run_id));
        }
    }
    Unfinished {
        stranded,
        chainless,
        runs: Some(runs),
    }
}

/// Settle the files `file` may have left in one folder. Returns whether there is no chain in it.
fn settle_one(
    file: &UnfinishedRelocation,
    files: &Files,
    stranded: &mut Vec<StrandedOriginal>,
    runs: &mut HashSet<Uuid>,
) -> bool {
    let (source, asset_id) = (&file.source, file.asset_id);
    match look(&files.chain) {
        Ok(None) => {}
        Ok(Some(_)) => return false,
        Err(error) => {
            tracing::error!(%asset_id, %error, "workspace open: a chain could not be looked at; nothing of its asset is touched");
            runs.insert(file.run_id);
            return false;
        }
    }
    let here = |path: &PathBuf| !matches!(look(path), Ok(None));
    if matches!(files.look_at_original(), Ok(None)) && !files.records().iter().any(here) {
        return true;
    }
    match files.put_back(source) {
        PutBack::Done => {
            tracing::info!(%asset_id, source = %source.display(), "workspace open: the original of an import that was cut is where it was");
        }
        PutBack::AtSource(why) => {
            tracing::warn!(%asset_id, source = %source.display(), why, "workspace open: an original is where it was, and the rest is left for the next open");
            runs.insert(file.run_id);
        }
        PutBack::Absent => {
            tracing::warn!(%asset_id, source = %source.display(), "workspace open: the source of an import that was cut is gone, and it never came here; its records stay");
        }
        PutBack::Unseen(why) => {
            tracing::error!(%asset_id, source = %source.display(), library = %files.original.display(), why, "workspace open: whether an original without a chain is in the library could not be looked at; the next open looks again");
            runs.insert(file.run_id);
        }
        PutBack::Stranded(why) => {
            tracing::error!(%asset_id, source = %source.display(), library = %files.original.display(), why, "workspace open: an original without a chain could not be put back; it stays in the library");
            runs.insert(file.run_id);
            stranded.push(StrandedOriginal {
                source: source.clone(),
                library: files.original.clone(),
                why,
            });
        }
    }
    true
}

/// Every `{YYYY}/{YYYY-MM}` folder below `media`.
fn month_dirs(media: &Path) -> io::Result<Vec<PathBuf>> {
    let folders = |of: &Path| -> io::Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        for entry in fs::read_dir(of)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                found.push(entry.path());
            }
        }
        Ok(found)
    };
    if look(media)?.is_none() {
        return Ok(Vec::new());
    }
    let mut months = Vec::new();
    for year in folders(media)? {
        months.extend(folders(&year)?);
    }
    Ok(months)
}
