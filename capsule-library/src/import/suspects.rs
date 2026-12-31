//! The photos and videos of a source that are not plainly sound, and what each is a damaged copy of
//! (SSoT: import/pipeline § Damaged Files).
//!
//! The container of a file proves that it is damaged ([`capsule_core::media::whole`]). That another
//! file begins with the same bytes proves nothing, since a photo that was taken out of a motion photo
//! does too. It only names the whole copy of a file that is damaged.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::Hash32;
use capsule_core::import::group::is_media;
use capsule_core::media::RawshiftDecoder;
use capsule_core::media::whole::{Damage, HEAD, Judgement, Passing};

use crate::db::DatabaseDriver;
use crate::import::archive::{SourceFile, SourceStat};
use crate::import::planner::ImportActionPlan;
use crate::lifecycle::Workspace;
use crate::progress::Progress;

/// The most files that one damaged file is compared with.
const MAX_COMPARED: usize = 32;

/// The largest JPEG that is decoded to tell whether its picture is all there.
const MAX_DECODED: u64 = 256 * 1024 * 1024;

/// A file that is not plainly sound.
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
        }
    }

    pub(crate) fn into_judgement(self) -> Judgement {
        self.judgement
    }
}

/// Read the file at `path` whole, and judge it if it is a photo or video by its name. What is read of
/// it is told to `progress`.
pub(crate) fn look_at(path: &Path, progress: &Progress) -> io::Result<Looked> {
    let mut file = SourceFile::open(path)?;
    let mut passing = Passing::new(file.len()?);
    let mut buffer = vec![0; 64 * 1024];
    let mut counted = progress.reading(&mut file);
    loop {
        match counted.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => passing.see(&buffer[..read]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    drop(counted);
    let passed = passing.end();
    let mut judgement = Judgement::Sound;
    if is_media(path) {
        let ext = path.extension().unwrap_or_default().to_string_lossy();
        judgement = passed.judge(&ext.to_lowercase(), &mut file)?;
        if judgement.needs_a_decoder() && file.len()? <= MAX_DECODED {
            let mut bytes = Vec::new();
            file.seek(SeekFrom::Start(0))?;
            file.read_to_end(&mut bytes)?;
            judgement = judgement.settle(&bytes, &RawshiftDecoder);
        }
        if judgement != Judgement::Sound {
            tracing::debug!(path = %path.display(), ?judgement, "import: a file is not plainly sound");
        }
    }
    Ok(Looked {
        hash: passed.hash,
        only_zeros: passed.only_zeros,
        head: passed.head,
        twice: passed.twice,
        judgement,
    })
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

    /// The suspects among the files that `plan` imports. A copy of a file that is imported or held
    /// is told of as that.
    pub(crate) fn suspects(
        self,
        plan: &ImportActionPlan,
        db: &DatabaseDriver,
    ) -> Result<BTreeMap<PathBuf, Suspect>, rusqlite::Error> {
        let imports = plan.actions.iter().filter(|(_, d)| d.imports());
        let imported: std::collections::HashSet<&Path> = imports
            .flat_map(|(c, d)| c.source_paths.iter().filter(|path| !d.holds(path)))
            .map(PathBuf::as_path)
            .collect();
        let mut suspects = BTreeMap::new();
        for (path, judgement, head, twice) in &self.suspects {
            if !imported.contains(path.as_path()) {
                continue;
            }
            let copy_of = match (judgement, twice) {
                (Judgement::Damaged(Damage::WrittenTwice { .. }), Some(half)) => {
                    match self.whole.get(half) {
                        Some(path) => Some(CopyOf::File(path.clone())),
                        None => {
                            (db.find_by_hash(&half.to_hex())?).map(|row| CopyOf::Asset(row.uuid))
                        }
                    }
                }
                (Judgement::Damaged(_), _) => self.longer(path, *head).map(CopyOf::File),
                _ => None,
            };
            let judgement = judgement.clone();
            suspects.insert(path.clone(), Suspect { judgement, copy_of });
        }
        Ok(suspects)
    }

    /// A file of the run that begins with all the bytes of the one at `path`, whose start is `head`.
    fn longer(&self, path: &Path, head: Option<Hash32>) -> Option<PathBuf> {
        let alike = self.by_head.get(&head?)?.iter();
        let mut alike = alike.map(|(other, _)| other).take(MAX_COMPARED);
        alike.find(|other| begins_with(other, path)).cloned()
    }
}

impl ImportActionPlan {
    /// Look in the library for what the damaged files are copies of, where the sources had nothing:
    /// among the photos with the name of the file. One of another name is not found. A photo that was
    /// found by its hash is named only if its original is here.
    ///
    /// # Errors
    ///
    /// The index could not be read.
    pub fn look_for_whole_copies(&mut self, workspace: &Workspace) -> Result<(), rusqlite::Error> {
        for (path, suspect) in &mut self.suspects {
            // The index knows a photo whose original is lost or elsewhere too.
            if let (Judgement::Damaged(Damage::WrittenTwice { half }), Some(CopyOf::Asset(id))) =
                (&suspect.judgement, &suspect.copy_of)
            {
                let original = id.parse().ok().and_then(|id| workspace.original_path(&id));
                let len = original
                    .and_then(|path| path.metadata().ok())
                    .map(|m| m.len());
                suspect.copy_of.take_if(|_| len != Some(*half));
            }
            let damaged = matches!(suspect.judgement, Judgement::Damaged(_));
            if !damaged || suspect.copy_of.is_some() {
                continue;
            }
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let named = workspace.db().assets_named(&name, MAX_COMPARED)?;
            let found = named.into_iter().find(|id| {
                let original = workspace.original_path(id);
                original.is_some_and(|original| begins_with(&original, path))
            });
            suspect.copy_of = found.map(|id| CopyOf::Asset(id.to_string()));
        }
        Ok(())
    }
}

/// Whether the file `whole` is longer than `part` and begins with all of its bytes. The end of `part`
/// is compared first, because many files of one camera begin alike. A file that does not read is no
/// answer.
fn begins_with(whole: &Path, part: &Path) -> bool {
    let compared = || -> io::Result<bool> {
        let mut files = [SourceFile::open(whole)?, SourceFile::open(part)?];
        let len = files[1].len()?;
        if files[0].len()? <= len || len == 0 {
            return Ok(false);
        }
        let end = len.saturating_sub(HEAD);
        Ok(same(&mut files, end, len - end)? && same(&mut files, 0, end)?)
    };
    compared().unwrap_or_else(|error| {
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
