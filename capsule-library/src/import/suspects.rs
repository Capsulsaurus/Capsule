//! The photos and videos of a source that are not plainly sound, and what each is a damaged copy of
//! (SSoT: import/pipeline § Damaged Files).
//!
//! The container of a file proves that it is damaged ([`capsule_core::media::whole`]). That another
//! file begins with the same bytes proves nothing, since a photo that was taken out of a motion photo
//! does too. It only names the whole copy of a file that is damaged.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::Hash32;
use capsule_core::import::group::is_media;
use capsule_core::media::RawshiftDecoder;
use capsule_core::media::whole::{Damage, HEAD, Judgement, Passed, Passing};
use uuid::Uuid;

use crate::db::DatabaseDriver;
use crate::import::archive::{SourceFile, SourceStat};
use crate::import::planner::{HeldMember, Holder, ImportActionPlan, ImportDecision};
use crate::library::media_name::original_ending;
use crate::lifecycle::ahead::Allowance;
use crate::lifecycle::{FileOutlook, Workspace, allow_decode, is_held_for_outlook, outlook_of};
use crate::progress::Progress;

/// The most files that one damaged file is compared with.
const MAX_COMPARED: usize = 32;

/// The largest JPEG that is decoded to tell whether its picture is all there.
const MAX_DECODED: u64 = 256 * 1024 * 1024;

/// How much is read at a time.
const BUFFER: usize = 256 * 1024;

/// A file that is not plainly sound, or that was not checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suspect {
    /// What it is, with the reason.
    pub judgement: Judgement,
    /// The whole file that it is a damaged copy of, if one was found.
    pub copy_of: Option<CopyOf>,
}

/// What a damaged file is a copy of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyOf {
    /// The asset with this id.
    Asset(String),
    /// Another file of the same import.
    File(PathBuf),
}

/// What one read of a file told.
#[derive(Debug, Clone)]
pub struct Looked {
    pub(crate) hash: Hash32,
    pub(crate) only_zeros: bool,
    head: Option<Hash32>,
    twice: Option<Hash32>,
    judgement: Judgement,
    /// What an import can say of it, for a file whose one read told that ([`is_held_for_outlook`]).
    pub(crate) outlook: Option<FileOutlook>,
    /// Whether only its hash is known, by the record of an earlier run.
    pub(crate) is_recorded: bool,
}

impl Looked {
    /// Of a file that was not read, whose hash an earlier run recorded.
    pub(crate) const fn known(hash: Hash32) -> Self {
        Self {
            hash,
            only_zeros: false,
            head: None,
            twice: None,
            judgement: Judgement::Sound,
            outlook: None,
            is_recorded: true,
        }
    }

    /// Of a file whose bytes `passed`.
    fn of(passed: &Passed, judgement: Judgement, outlook: Option<FileOutlook>) -> Self {
        Self {
            hash: passed.hash,
            only_zeros: passed.only_zeros,
            head: passed.head,
            twice: passed.twice,
            judgement,
            outlook,
            is_recorded: false,
        }
    }

    /// Whether it could not be checked for damage.
    pub(crate) fn is_not_checked(&self) -> bool {
        self.judgement == Judgement::NotChecked
    }

    /// What proves that the file is damaged.
    pub(crate) const fn damage(&self) -> Option<Damage> {
        match self.judgement {
            Judgement::Damaged(damage) => Some(damage),
            _ => None,
        }
    }
}

/// Read the file at `path` whole, once, and judge it if it is a photo or video by its name. What is
/// read of it is told to `progress`. `None` if the run is over.
///
/// A file that [`is_held_for_outlook`] is held meanwhile, so that nothing else has to read it again.
/// The memory for that is taken from `allowance` and given back, because what is told is small.
pub(crate) fn look_at(
    path: &Path,
    allowance: &dyn Allowance,
    progress: &Progress,
) -> Option<io::Result<Looked>> {
    let look = || -> io::Result<Option<Looked>> {
        let mut file = SourceFile::open(path)?;
        let size = file.len()?;
        let times = file.times();
        let mut passing = Passing::new(size);
        let mut buffer = vec![0; BUFFER];
        let mut read = fill(&mut file, &mut buffer)?;
        let is_held = is_held_for_outlook(&buffer[..read], &original_ending(path), size);
        if is_held && !allowance.take(size) {
            return Ok(None);
        }
        let room = usize::try_from(size).unwrap_or(usize::MAX);
        let mut held = is_held.then(|| Vec::with_capacity(room));
        let mut passed = 0;
        while read > 0 {
            if allowance.is_over() {
                tracing::debug!(path = %path.display(), read = passed, bytes = size, "import: a read was given up, the run is over");
                return Ok(None);
            }
            passing.see(&buffer[..read]);
            // One that grows has more than was asked for.
            held = held.filter(|held| read <= room - held.len());
            if let Some(held) = &mut held {
                held.extend_from_slice(&buffer[..read]);
            }
            passed += read as u64;
            progress.read(path, passed);
            read = fill(&mut file, &mut buffer)?;
        }
        let seen = passing.end();
        let judgement = if is_media(path) {
            judge(path, &seen, size, held.as_deref(), &mut file, allowance)?
        } else {
            Some(Judgement::Sound)
        };
        let Some(judgement) = judgement else {
            return Ok(None);
        };
        let outlook = held.map(|held| outlook_of(path, size, times, held));
        if is_held {
            allowance.give_back(size);
        }
        Ok(Some(Looked::of(&seen, judgement, outlook)))
    };
    look().transpose()
}

/// Read from `file` until `buffer` is full or the file ends, and return how much there was.
fn fill(file: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// What is told of the file at `path`, whose bytes `passed`, and which is a photo or video by its name.
/// What did not show in passing is read from `file`, which has the same `len` bytes.
pub(crate) fn judged(
    path: &Path,
    passed: &Passed,
    len: u64,
    file: &mut (impl Read + Seek),
) -> io::Result<Looked> {
    let judgement = if is_media(path) {
        judge(path, passed, len, None, file, &())?
            .expect("a file that need not wait is not given up")
    } else {
        Judgement::Sound
    };
    Ok(Looked::of(passed, judgement, None))
}

/// Whether the file at `path`, whatever its name, is whole. The rest is as for [`judged`], but what
/// did not show in passing is taken from `held`, all the bytes of the file, where they are at hand.
///
/// The memory for a JPEG that has to be decoded is taken from `allowance` and given back. `None` if the
/// run is over.
pub(crate) fn judge(
    path: &Path,
    passed: &Passed,
    len: u64,
    held: Option<&[u8]>,
    file: &mut (impl Read + Seek),
    allowance: &dyn Allowance,
) -> io::Result<Option<Judgement>> {
    let ext = path.extension().unwrap_or_default().to_string_lossy();
    let ext = ext.to_lowercase();
    let mut judgement = match held {
        Some(held) => passed.judge(&ext, &mut Cursor::new(held))?,
        None => passed.judge(&ext, file)?,
    };
    if judgement.needs_a_decoder() && len <= MAX_DECODED {
        let mut taken = 0;
        let bytes = if let Some(held) = held {
            Cow::Borrowed(held)
        } else {
            if !allowance.take(len) {
                return Ok(None);
            }
            taken = len;
            let mut bytes = Vec::new();
            file.seek(SeekFrom::Start(0))?;
            file.read_to_end(&mut bytes)?;
            Cow::Owned(bytes)
        };
        let Some(decoding) = allow_decode(&bytes, "jpg", allowance) else {
            return Ok(None);
        };
        judgement = judgement.settle(&bytes, &RawshiftDecoder);
        allowance.give_back(taken + decoding);
    }
    if judgement != Judgement::Sound {
        tracing::debug!(path = %path.display(), ?judgement, "import: a file is not plainly sound");
    }
    Ok(Some(judgement))
}

/// What became of a file of a run, for the search of whole copies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RunEnd {
    /// It was left because it is damaged.
    Damaged,
    /// The library has it as the asset with this id.
    In(Uuid),
}

/// What was told of the files of a run, to name what the damaged ones are copies of.
#[derive(Default)]
pub(crate) struct Looks {
    /// The first file with each hash, unless it is damaged.
    whole: HashMap<Hash32, PathBuf>,
    /// The files that begin alike, with their sizes.
    by_head: HashMap<Hash32, Vec<(PathBuf, u64)>>,
    suspects: Vec<(PathBuf, Judgement, Option<Hash32>, Option<Hash32>)>,
}

impl Looks {
    /// Note what was `found` of the file at `path`.
    pub(crate) fn add(&mut self, path: &Path, stat: Option<SourceStat>, found: &Looked) {
        if !matches!(found.judgement, Judgement::Damaged(_)) {
            self.whole
                .entry(found.hash)
                .or_insert_with(|| path.to_path_buf());
            if let (Some(head), Some(stat)) = (found.head, stat) {
                let alike = self.by_head.entry(head).or_default();
                alike.push((path.to_path_buf(), stat.len));
            }
        }
        if found.judgement != Judgement::Sound {
            let judgement = found.judgement.clone();
            let suspect = (path.to_path_buf(), judgement, found.head, found.twice);
            self.suspects.push(suspect);
        }
    }

    /// The suspects among the files of `plan`, but for the copies of another file of it. One that the
    /// library knows is among them, because the library may have lost it, and then it is imported.
    pub(crate) fn of_plan(
        &self,
        plan: &ImportActionPlan,
        db: &DatabaseDriver,
    ) -> Result<BTreeMap<PathBuf, Suspect>, rusqlite::Error> {
        let copies = |d: &ImportDecision, path: &Path| {
            let by = |held: &HeldMember| matches!(held.by, Holder::EarlierFile { .. });
            d.held().iter().any(|held| held.path == path && by(held))
        };
        let files = plan.actions.iter();
        let wanted: HashSet<&Path> = files
            .flat_map(|(c, d)| c.source_paths.iter().filter(|path| !copies(d, path)))
            .chain(plan.unfit.iter().map(|(path, _)| path))
            .map(PathBuf::as_path)
            .collect();
        let as_file = |path: &Path| (path.to_path_buf(), CopyOf::File(path.to_path_buf()));
        let known = |half: &Hash32| {
            let row = db.find_by_hash(&half.to_hex())?;
            Ok(row.map(|row| CopyOf::Asset(row.uuid)))
        };
        self.named(|path| wanted.contains(path), as_file, known)
    }

    /// The damaged files among those of a run that ended in `ends`. A whole copy that the library has
    /// now is named as its asset, and looked at there if its source is gone. One in the trash is not.
    pub(crate) fn of_run(
        &self,
        workspace: &Workspace,
        ends: &HashMap<&Path, RunEnd>,
    ) -> BTreeMap<PathBuf, Suspect> {
        let was_left = |path: &Path| ends.get(path) == Some(&RunEnd::Damaged);
        let place = |path: &Path| match ends.get(path) {
            // A photo in the trash is no copy to rely on. The file it is a copy of is, if it is there.
            Some(RunEnd::In(asset)) if !(workspace.is_trashed(asset) && path.exists()) => {
                let moved = workspace.original_path(asset).filter(|_| !path.exists());
                let at = moved.unwrap_or_else(|| path.to_path_buf());
                (at, CopyOf::Asset(asset.to_string()))
            }
            _ => (path.to_path_buf(), CopyOf::File(path.to_path_buf())),
        };
        let known = |half: &Hash32| {
            let row = workspace.db().find_by_hash(&half.to_hex())?;
            Ok(row.map(|row| CopyOf::Asset(row.uuid)))
        };
        let mut found = self.named(was_left, place, known).and_then(|mut suspects| {
            look_in_library(&mut suspects, workspace)?;
            Ok(suspects)
        });
        if let Err(error) = &found {
            // The import is done. That the copies are not named does not make it fail.
            tracing::warn!(%error, "import: the whole copies of damaged files were not looked for");
            let left = self.suspects.iter().filter(|(path, ..)| was_left(path));
            let unnamed = left.map(|(path, judgement, ..)| {
                let judgement = judgement.clone();
                (
                    path.clone(),
                    Suspect {
                        judgement,
                        copy_of: None,
                    },
                )
            });
            found = Ok(unnamed.collect());
        }
        found.unwrap_or_default()
    }

    /// The suspects that are `wanted`. `place` is where a file of the run is now, and how it is named,
    /// and `known` the photo of the library with a hash.
    fn named(
        &self,
        wanted: impl Fn(&Path) -> bool,
        place: impl Fn(&Path) -> (PathBuf, CopyOf),
        known: impl Fn(&Hash32) -> Result<Option<CopyOf>, rusqlite::Error>,
    ) -> Result<BTreeMap<PathBuf, Suspect>, rusqlite::Error> {
        let mut suspects = BTreeMap::new();
        for (path, judgement, head, twice) in &self.suspects {
            if !wanted(path) {
                continue;
            }
            let copy_of = match (judgement, twice) {
                (Judgement::Damaged(Damage::WrittenTwice { .. }), Some(half)) => {
                    match self.whole.get(half) {
                        Some(path) => Some(place(path).1),
                        None => known(half)?,
                    }
                }
                (Judgement::Damaged(_), _) => self.longer(path, *head, &place),
                _ => None,
            };
            let judgement = judgement.clone();
            suspects.insert(path.clone(), Suspect { judgement, copy_of });
        }
        Ok(suspects)
    }

    /// A file of the run that begins with all the bytes of the one at `path`, whose start is `head`.
    fn longer(
        &self,
        path: &Path,
        head: Option<Hash32>,
        place: impl Fn(&Path) -> (PathBuf, CopyOf),
    ) -> Option<CopyOf> {
        let alike = self.by_head.get(&head?)?.iter().take(MAX_COMPARED);
        let mut alike = alike.map(|(other, _)| place(other));
        let (_, name) = alike.find(|(at, _)| begins_with(at, path))?;
        Some(name)
    }
}

impl ImportActionPlan {
    /// Look in the library for what the damaged files are copies of, where the sources had nothing:
    /// among the photos with the name of the file. One of another name is not found. A photo is named
    /// only if it is not in the trash, and its original is here and has the bytes.
    ///
    /// # Errors
    ///
    /// The index could not be read.
    pub fn look_for_whole_copies(&mut self, workspace: &Workspace) -> Result<(), rusqlite::Error> {
        look_in_library(&mut self.suspects, workspace)
    }
}

/// The original of the asset `id`, unless it is in the trash: whoever empties that deletes it.
fn kept_original(workspace: &Workspace, id: &Uuid) -> Option<PathBuf> {
    let original = workspace.original_path(id);
    original.filter(|_| !workspace.is_trashed(id))
}

/// Whether the asset `id` is not in the trash, and its original has the bytes that the damaged file at
/// `path` has once. The index knows a photo whose original is lost, elsewhere or changed on the disk too.
fn holds(workspace: &Workspace, id: &Uuid, path: &Path, damage: Damage) -> bool {
    kept_original(workspace, id).is_some_and(|original| match damage {
        // An import that was told to take damaged files may have brought in a half that is one.
        Damage::WrittenTwice { half } => {
            is_the_first(&original, path, half) && !is_damaged(&original)
        }
        _ => begins_with(&original, path),
    })
}

/// Name for each damaged one of `suspects` without a whole copy the photo of the library that is one.
/// A photo that was named before gives way to another one with its hash if it is in the trash or its
/// original does not have the bytes.
fn look_in_library(
    suspects: &mut BTreeMap<PathBuf, Suspect>,
    workspace: &Workspace,
) -> Result<(), rusqlite::Error> {
    suspects
        .iter_mut()
        .try_for_each(|(path, suspect)| suspect.look_for_whole_copy(path, workspace))
}

impl Suspect {
    /// [`ImportActionPlan::look_for_whole_copies`] for this one, the file at `path`. Files are read for
    /// it, so whoever shares the library with others gives it back between two.
    ///
    /// # Errors
    ///
    /// The index could not be read.
    pub fn look_for_whole_copy(
        &mut self,
        path: &Path,
        workspace: &Workspace,
    ) -> Result<(), rusqlite::Error> {
        let Judgement::Damaged(damage) = self.judgement else {
            return Ok(());
        };
        if let Some(CopyOf::Asset(id)) = &self.copy_of {
            let named: Option<Uuid> = id.parse().ok();
            let mut found = named.filter(|id| holds(workspace, id, path, damage));
            if found.is_none() {
                if named.is_some_and(|id| workspace.is_trashed(&id)) {
                    tracing::debug!(path = %path.display(), asset = %id, "import: a photo in the trash is no whole copy");
                } else {
                    tracing::warn!(path = %path.display(), asset = %id, "import: the original of a photo is not here, is damaged, or does not have the bytes that its record says");
                }
                let hash = named.and_then(|id| workspace.asset(&id));
                let same = match hash {
                    Some(asset) => workspace.db().ids_by_hash(&asset.sidecar.hash.to_hex())?,
                    None => Vec::new(),
                };
                let mut same = same.iter().filter_map(|id| id.parse().ok());
                found = same.find(|id| holds(workspace, id, path, damage));
            }
            self.copy_of = found.map(|id| CopyOf::Asset(id.to_string()));
        }
        if self.copy_of.is_some() {
            return Ok(());
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let named = workspace.db().assets_named(&name, MAX_COMPARED)?;
        let found = named.into_iter().find(|id| {
            let original = kept_original(workspace, id);
            original.is_some_and(|original| begins_with(&original, path) && !is_damaged(&original))
        });
        self.copy_of = found.map(|id| CopyOf::Asset(id.to_string()));
        Ok(())
    }
}

/// Whether the file at `path` is damaged too, or does not read. It is read whole for that, which only
/// happens to one that holds all the bytes of a damaged file.
fn is_damaged(path: &Path) -> bool {
    let looked = look_at(path, &(), &Progress::default())
        .expect("a file that need not wait is not given up");
    looked.map_or(true, |looked| looked.damage().is_some())
}

/// Whether the file `whole` is longer than `part` and begins with all of its bytes. The end of `part`
/// is compared first, because many files of one camera begin alike. A file that does not read is no
/// answer.
fn begins_with(whole: &Path, part: &Path) -> bool {
    compared(whole, part, |files| {
        let len = files[1].len()?;
        if files[0].len()? <= len || len == 0 {
            return Ok(false);
        }
        let end = len.saturating_sub(HEAD);
        Ok(same(files, end, len - end)? && same(files, 0, end)?)
    })
}

/// Whether the file `whole` is the first `half` bytes of `twice`, and no more.
fn is_the_first(whole: &Path, twice: &Path, half: u64) -> bool {
    compared(whole, twice, |files| {
        Ok(files[0].len()? == half && same(files, 0, half)?)
    })
}

/// What `compare` says of the files `whole` and `part`. A file that does not read is no answer.
fn compared(
    whole: &Path,
    part: &Path,
    compare: impl Fn(&mut [SourceFile; 2]) -> io::Result<bool>,
) -> bool {
    let opened = || Ok([SourceFile::open(whole)?, SourceFile::open(part)?]);
    let answer = opened().and_then(|mut files| compare(&mut files));
    answer.unwrap_or_else(|error: io::Error| {
        tracing::warn!(whole = %whole.display(), part = %part.display(), %error, "import: two files could not be compared");
        false
    })
}

/// Whether both files have the same `len` bytes at `at`.
fn same(files: &mut [SourceFile; 2], at: u64, len: u64) -> io::Result<bool> {
    let mut left = len;
    let mut buffers = [vec![0; 64 * 1024], vec![0; 64 * 1024]];
    for file in files.iter_mut() {
        file.seek(SeekFrom::Start(at))?;
    }
    while left > 0 {
        let now = usize::try_from(left).unwrap_or(usize::MAX).min(64 * 1024);
        for (file, buffer) in files.iter_mut().zip(&mut buffers) {
            file.read_exact(&mut buffer[..now])?;
        }
        if buffers[0][..now] != buffers[1][..now] {
            return Ok(false);
        }
        left -= now as u64;
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
