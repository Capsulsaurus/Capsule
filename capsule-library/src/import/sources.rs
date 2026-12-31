//! The source files of a run, each read once and handed out in the order of the plan (SSoT:
//! import/pipeline § Staging). Shared by both executors.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, ErrorKind, Read as _};
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::domain::MemberRole;
use capsule_core::import::group::is_media;
use capsule_core::import::scan::{ImportCandidate, SourceRoot};

use crate::import::archive::{FileTimes, SourceFile, SourceStat};
use crate::import::executor::{NotEnoughSpace, RunCopies, shortfall};
use crate::import::executor_cancellation::CancellationToken;
use crate::import::planner::{ImportActionPlan, ImportConfig, identifies_photo, waits_as_copy};
use crate::import::progress::ImportStop;
use crate::import::record::{KnownSources, SeenSource};
use crate::import::rejoin::Rejoined;
use crate::import::relocate::{LeftInPlace, Volume};
use crate::import::roots::{gone, unless_gone};
use crate::import::stages::StageObserver;
use crate::import::staging::{Kept, ReadError, StagedSource, Staging};
use crate::import::suspects::{Looked, Looks, RunEnd, Suspect};
use crate::library::LibraryGone;
use crate::library::volume::{Trouble, is_of_the_device, trouble};
use crate::lifecycle::ahead::{Allowance, Results};
use crate::lifecycle::{
    LifecycleError, Previews, ReadSource, Watched, Workspace, read_failed, watched_from_now,
};
use crate::progress::Progress;

/// How much of the start of a file tells it from others of its size.
const HEAD: u64 = 64 * 1024;

/// What came of taking one source file.
pub(crate) type TakenFile = Result<Taken, ReadError>;

/// A source file whose bytes are known.
pub(crate) enum Taken {
    /// Only the hash is at hand: an earlier run recorded it, or the copy was let go.
    Hashed(SeenSource),
    Staged(Box<StagedSource>, Watched),
    /// Decoded as well.
    Read(SeenSource, Box<ReadSource>),
}

impl Taken {
    pub(crate) fn seen(&self) -> SeenSource {
        match self {
            Self::Hashed(seen) | Self::Read(seen, _) => *seen,
            Self::Staged(staged, _) => SeenSource {
                stat: Some(staged.stat),
                hash: Some(staged.hash),
                only_zeros: staged.only_zeros,
                damage: staged.damage,
            },
        }
    }

    /// What the file was dated when it was read. Nothing for one that was not read in this run, whose
    /// bytes the library holds already.
    fn times(&self) -> FileTimes {
        match self {
            Self::Hashed(_) => FileTimes::default(),
            Self::Staged(staged, _) => staged.times,
            Self::Read(_, source) => source.times,
        }
    }

    /// The bytes it has in staging.
    fn staged_len(&self) -> u64 {
        let has_copy = match self {
            Self::Hashed(_) => false,
            Self::Staged(staged, _) => matches!(staged.copy, Ok(Kept::Copy(_))),
            Self::Read(_, source) => source.has_copy(),
        };
        let stat = self.seen().stat.filter(|_| has_copy);
        stat.map_or(0, |stat| stat.len)
    }
}

/// Why a file that is to be imported is not.
pub(crate) enum NotRead {
    Failed(LifecycleError),
    /// Nothing larger than what is left fits the volume, so the run cannot go on.
    NoSpace(NotEnoughSpace),
}

/// Reads the files of a run, on any thread.
pub(crate) struct Reader<'a> {
    staging: Staging,
    /// Where the files are renamed into, of a run that relocates.
    volume: Option<&'a Volume>,
    /// The files that an earlier run relocated. They are not there to be read.
    rejoined: &'a Rejoined,
    /// The files that the scan could not read what would be signed of, with the reason.
    unread: &'a BTreeMap<PathBuf, String>,
    /// `None` where every file is imported, whatever its hash.
    known: Option<&'a KnownSources>,
    /// The hashes the library held before the run.
    held: HashSet<Hash32>,
    /// The first job found with each hash.
    met: Mutex<HashMap<Hash32, usize>>,
    observer: Option<Arc<dyn StageObserver>>,
    /// The order of a run that relocates, which says of what files there may be copies.
    order: Option<&'a Order<'a>>,
    /// The hash and dates of files that stay where they are and may be copies of one that does not.
    stayed: Mutex<HashMap<PathBuf, io::Result<(Hash32, FileTimes)>>>,
    /// The library.
    root: PathBuf,
    /// Whether a damaged file is imported like any other.
    include_damaged: bool,
    /// What the reads told of the photos and videos.
    looks: Mutex<Vec<(PathBuf, SourceStat, Looked)>>,
    /// The photos and videos of a kind that is not checked for damage.
    not_checked: Mutex<HashSet<PathBuf>>,
    progress: &'a Progress,
}

/// The ending of the name of the file at `path`, in lower case.
fn ending(path: &Path) -> String {
    let ending = path.extension().unwrap_or_default();
    ending.to_string_lossy().to_lowercase()
}

impl<'a> Reader<'a> {
    /// A reader for the files of `plan`. With a `volume` nothing is copied: each file is read where
    /// it is, to be renamed.
    pub(crate) fn new(
        workspace: &Workspace,
        config: &'a ImportConfig,
        volume: Option<&'a Volume>,
        plan: &'a ImportActionPlan,
        rejoined: &'a Rejoined,
    ) -> Self {
        let compares = !config.force_reimport_duplicates;
        Self {
            staging: Staging::of(workspace.root()),
            volume,
            rejoined,
            unread: &plan.unread,
            known: compares.then_some(&config.known),
            held: workspace.originals().map(|(hash, _)| hash).collect(),
            met: Mutex::default(),
            observer: workspace.shared_observer(),
            order: None,
            stayed: Mutex::default(),
            root: workspace.root().to_path_buf(),
            include_damaged: config.include_damaged,
            looks: Mutex::default(),
            not_checked: Mutex::default(),
            progress: &config.progress,
        }
    }

    /// The same reader, which also hashes a file that a relocation leaves where it is, or that waits, if
    /// by `order` it may be a copy of another: the earliest date of identical files counts, wherever
    /// they stay, and copies wait together.
    pub(crate) fn dating_by(mut self, order: &'a Order<'a>) -> Self {
        self.order = Some(order);
        self
    }

    /// Hash the file at `path`, which stays where it is, for the date of its copies.
    fn note_dates(&self, path: &Path, over: &dyn Fn(u64) -> bool) {
        if !self.order.is_some_and(|order| order.alike.contains(path)) {
            return;
        }
        let noted = match self.staging.read_until(path, false, over) {
            Ok(Some(read)) => Ok((read.hash, read.times)),
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "import: a file that stays does not read; its date does not count for its copies");
                let ReadError::Io(error) = error else {
                    return;
                };
                Err(error)
            }
        };
        let mut stayed = self.stayed.lock().unwrap_or_else(PoisonError::into_inner);
        stayed.insert(path.to_path_buf(), noted);
    }

    /// What was noted of the file at `path`, which stays where it is, or why it did not read.
    fn dates_of_stayed(&self, path: &Path) -> Option<io::Result<(Hash32, FileTimes)>> {
        let mut stayed = self.stayed.lock().unwrap_or_else(PoisonError::into_inner);
        stayed.remove(path)
    }

    /// The file at `path`, from the record of an earlier run. Only one whose bytes the library
    /// holds: any other has to be read to be imported.
    fn recorded(&self, path: &Path) -> Option<Taken> {
        if let Some(seen) = self.rejoined.seen(path) {
            return Some(Taken::Hashed(seen));
        }
        let stat = SourceStat::of(path).ok();
        let hash = self.known?.hash_of(path, stat)?;
        self.held.contains(&hash).then(|| {
            tracing::debug!(path = %path.display(), "import: unchanged since an earlier run; not read");
            Taken::Hashed(SeenSource {
                stat,
                hash: Some(hash),
                only_zeros: false,
                damage: None,
            })
        })
    }

    /// Read the file at `path` whole, to import it: with a copy, or where it is. What the read told of
    /// it is noted, and that it is damaged is forgotten where such files are imported.
    fn read_whole(
        &self,
        path: &Path,
        keep: bool,
        over: &dyn Fn(u64) -> bool,
    ) -> Result<Option<StagedSource>, ReadError> {
        let mut read = self.read_to_import(path, keep, over)?;
        if let Some(staged) = &mut read {
            if is_media(path) && staged.looked.as_ref().is_some_and(Looked::is_not_checked) {
                let paths = self.not_checked.lock();
                let mut paths = paths.unwrap_or_else(PoisonError::into_inner);
                paths.insert(path.to_path_buf());
            }
            if self.include_damaged {
                staged.damage = None;
            } else if let Some(looked) = staged.looked.take()
                && is_media(path)
            {
                let mut looks = self.looks.lock().unwrap_or_else(PoisonError::into_inner);
                looks.push((path.to_path_buf(), staged.stat, looked));
            }
        }
        Ok(read)
    }

    /// Which of the `imported` files were not checked for damage, and how many by the ending of their
    /// name.
    pub(crate) fn not_checked<'p>(
        &self,
        imported: impl Iterator<Item = &'p Path>,
    ) -> (BTreeMap<String, usize>, Vec<PathBuf>) {
        let paths = self.not_checked.lock();
        let paths = paths.unwrap_or_else(PoisonError::into_inner);
        let mut kinds = BTreeMap::new();
        let mut files = Vec::new();
        for path in imported.filter(|path| paths.contains(*path)) {
            *kinds.entry(ending(path)).or_insert(0) += 1;
            files.push(path.to_path_buf());
        }
        (kinds, files)
    }

    /// The files of `outcomes` that were left because they are damaged, and what each is a copy of:
    /// another file of the run, or a photo of the library.
    pub(crate) fn damaged(
        &self,
        workspace: &Workspace,
        outcomes: &HashMap<&Path, RunEnd>,
    ) -> BTreeMap<PathBuf, Suspect> {
        if !outcomes.values().any(|end| *end == RunEnd::Damaged) {
            return BTreeMap::new();
        }
        let mut looks = self.looks.lock().unwrap_or_else(PoisonError::into_inner);
        let mut looks = mem::take(&mut *looks);
        looks.sort_by(|(a, ..), (b, ..)| a.cmp(b));
        let mut all = Looks::default();
        for (path, stat, looked) in &looks {
            all.add(path, Some(*stat), looked);
        }
        all.of_run(workspace, outcomes)
    }

    fn read_to_import(
        &self,
        path: &Path,
        keep: bool,
        over: &dyn Fn(u64) -> bool,
    ) -> Result<Option<StagedSource>, ReadError> {
        let unread = self.unread.get(path);
        match self.volume {
            Some(volume) => {
                let read = match unread {
                    // One that stays is told of as that.
                    Some(reason) => volume
                        .inspect(path)
                        .and_then(|_| self.read_waiting(path, reason, over)),
                    None => self.staging.read_in_place(path, volume, over),
                };
                if matches!(&read, Err(ReadError::Left(why)) if *why != LeftInPlace::NotAFile) {
                    self.note_dates(path, over);
                }
                read
            }
            None => match unread {
                Some(reason) => self.read_waiting(path, reason, over),
                None => self.staging.read_until(path, keep, over),
            },
        }
    }

    /// Hash the file at `path`, which waits for the `reason`, if it may have a copy. The copy has to
    /// wait too, because the asset that is made of the first gets what is known of all of them, and a
    /// later run would find the others to be duplicates.
    fn read_waiting(
        &self,
        path: &Path,
        reason: &str,
        over: &dyn Fn(u64) -> bool,
    ) -> Result<Option<StagedSource>, ReadError> {
        let hash = if self.order.is_some_and(|order| order.alike.contains(path)) {
            let Some(read) = self.staging.read_until(path, false, over)? else {
                return Ok(None);
            };
            Some(read.hash)
        } else {
            None
        };
        Err(ReadError::Unknown {
            reason: reason.to_owned(),
            hash,
        })
    }

    /// For a read in its turn, which nothing ends: `read` bytes of `path` are read.
    fn is_never_over(&self, path: &Path, read: u64) -> bool {
        self.progress.read(path, read);
        false
    }

    /// Read the file at `path`, with a copy if `keep`.
    fn read(&self, path: &Path, keep: bool) -> TakenFile {
        if let Some(recorded) = self.recorded(path) {
            return Ok(recorded);
        }
        let watched = watched_from_now(self.observer.as_deref());
        let staged = self.read_whole(path, keep, &|read| self.is_never_over(path, read))?;
        let staged = staged.expect("a read that nothing ends is whole");
        Ok(Taken::Staged(Box::new(staged), watched))
    }

    /// Read the file at `path`, which is job number `job`, ahead of its turn, and decode it unless
    /// it is most likely a duplicate. `None` where the run is over.
    pub(crate) fn read_ahead(
        &self,
        job: usize,
        path: &Path,
        previews: Previews,
        allowance: &dyn Allowance,
    ) -> Option<TakenFile> {
        if let Some(rejoined) = self.rejoined.seen(path) {
            return Some(Ok(Taken::Hashed(rejoined)));
        }
        // What is there now, before a byte is copied. One that cannot be looked at fails below.
        let len = match self.volume {
            Some(_) => 0,
            None => SourceStat::of(path).map_or(0, |stat| stat.len),
        };
        if !allowance.take_staging(len) {
            return None;
        }
        if let Some(recorded) = self.recorded(path) {
            return Some(Ok(recorded));
        }
        let watched = watched_from_now(self.observer.as_deref());
        let read = self
            .read_whole(path, true, &|read| {
                self.progress.read(path, read);
                allowance.is_over()
            })
            .transpose()?;
        let staged = match read {
            Ok(staged) => staged,
            Err(error) => return Some(Err(error)),
        };
        // There is nothing to decode where every byte is zero, and a damaged file stays.
        let stays = staged.only_zeros || staged.damage.is_some();
        if staged.copy.is_err() || stays || self.is_likely_held(staged.hash, job) {
            return Some(Ok(Taken::Staged(Box::new(staged), watched)));
        }
        let seen = SeenSource {
            stat: Some(staged.stat),
            hash: Some(staged.hash),
            only_zeros: staged.only_zeros,
            damage: None,
        };
        let read = ReadSource::read_ahead(staged, path, previews, watched, allowance)?;
        Some(
            read.map(|source| Taken::Read(seen, Box::new(source)))
                .map_err(ReadError::from),
        )
    }

    /// Whether the bytes of `job` are not worth decoding ahead. A guess: the decision is made in
    /// its turn, and a file that is imported after all is decoded then.
    fn is_likely_held(&self, hash: Hash32, job: usize) -> bool {
        if self.known.is_none() {
            return false;
        }
        let mut met = self.met.lock().unwrap_or_else(PoisonError::into_inner);
        let first = met.entry(hash).or_insert(job);
        *first = job.min(*first);
        *first < job || self.held.contains(&hash)
    }

    /// Take `taken`, the file at `path`, as far as `workspace` needs it to import it. One without a
    /// copy is read again, and has to have the bytes it was decided by.
    pub(crate) fn finish(
        &self,
        workspace: &Workspace,
        path: &Path,
        taken: Taken,
    ) -> Result<ReadSource, NotRead> {
        let seen = taken.seen();
        let (staged, watched) = match taken {
            Taken::Read(_, source) => return Ok(*source),
            Taken::Staged(staged, watched) if staged.copy.is_ok() => (*staged, watched),
            Taken::Hashed(_) | Taken::Staged(..) => {
                tracing::info!(path = %path.display(), "import: a file that has no staged copy is read again");
                let watched = watched_from_now(self.observer.as_deref());
                let staged = self
                    .read_whole(path, true, &|read| self.is_never_over(path, read))
                    .map_err(|error| NotRead::Failed(read_failed(path, error)))?
                    .expect("a read that nothing ends is whole");
                if Some(staged.hash) != seen.hash {
                    let changed = read_failed(path, ReadError::Changed);
                    return Err(NotRead::Failed(changed));
                }
                (staged, watched)
            }
        };
        if let Err(error) = &staged.copy
            && matches!(
                error.kind(),
                ErrorKind::StorageFull | ErrorKind::QuotaExceeded
            )
        {
            let space = shortfall(workspace.root(), staged.stat.len);
            return Err(NotRead::NoSpace(space));
        }
        workspace
            .read_staged(staged, path, watched)
            .map_err(NotRead::Failed)
    }
}

/// The order the files of a plan are read in: that of the plan, except that a file which may be a
/// copy of one is read right after its candidate, because its exporter's record and its date count for
/// both.
#[derive(Default)]
pub(crate) struct Order<'p> {
    pub(crate) jobs: Vec<&'p Path>,
    /// Where the jobs that candidate `n` has to have been read end.
    ends: Vec<usize>,
    /// The files that may be copies of another.
    alike: HashSet<&'p Path>,
}

impl<'p> Order<'p> {
    /// The order for `plan`. Files of one size that come to more than `room` bytes are told apart by
    /// their starts, so that few of them wait in staging for their turn.
    ///
    /// # Errors
    ///
    /// Why the run ends before its first file: `cancel` fired, or the source went away meanwhile.
    pub(crate) fn of(
        plan: &'p ImportActionPlan,
        alike: bool,
        room: u64,
        cancel: &CancellationToken,
    ) -> Result<Self, ImportStop> {
        let sets = if alike {
            maybe_copies(plan, room, cancel)?
        } else {
            Vec::new()
        };
        let candidates = plan.actions.iter().map(|(candidate, _)| {
            let members = candidate.members.iter();
            members.map(|(path, _)| path.as_path())
        });
        let (order, looked_at) = Self::with(candidates, sets);
        tracing::debug!(
            files = order.jobs.len(),
            alike = order.alike.len(),
            looked_at,
            "import: the order of the files is settled"
        );
        Ok(order)
    }

    /// The order for `candidates`, each given by its members, where the files of `sets` may be copies.
    /// Every set is gone through once, by the first of its files that comes. Also returns how many
    /// files were looked at.
    fn with<M>(candidates: impl Iterator<Item = M>, mut sets: Vec<MaybeCopies<'p>>) -> (Self, usize)
    where
        M: Iterator<Item = &'p Path> + Clone,
    {
        // The set each file is in, and its group there unless its start does not read.
        let mut places: HashMap<&Path, (usize, Option<usize>)> = HashMap::new();
        for (at, set) in sets.iter().enumerate() {
            for (group, paths) in set.groups.iter().enumerate() {
                places.extend(paths.iter().map(|path| (*path, (at, Some(group)))));
            }
            places.extend(set.unread.iter().map(|path| (*path, (at, None))));
        }
        let mut listed = HashSet::new();
        let mut jobs = Vec::new();
        let mut ends = Vec::new();
        let mut looked_at = 0;
        for members in candidates {
            let copies = members
                .clone()
                .filter_map(|path| places.get(path))
                .flat_map(|(set, group)| sets[*set].take(*group));
            for path in members.clone().chain(copies) {
                looked_at += 1;
                if listed.insert(path) {
                    jobs.push(path);
                }
            }
            ends.push(jobs.len());
        }
        let alike = places.into_keys().collect();
        (Self { jobs, ends, alike }, looked_at)
    }
}

/// Files of one size that may be copies of each other.
#[derive(Debug, Clone, Default)]
struct MaybeCopies<'p> {
    /// Each file may be a copy of the others in its group.
    groups: Vec<Vec<&'p Path>>,
    /// Those whose start does not read. Each may be a copy of any file of the size.
    unread: Vec<&'p Path>,
}

impl<'p> MaybeCopies<'p> {
    /// Take out what a file of `group`, or one that is unread, may be a copy of, in the order it is
    /// read in. Nothing is given a second time.
    fn take(&mut self, group: Option<usize>) -> Vec<&'p Path> {
        let mut groups = match group {
            // They are gone once a file that is unread came.
            Some(group) => self.groups.get_mut(group).map(mem::take),
            None => None,
        }
        .into_iter()
        .chain(match group {
            Some(_) => Vec::new(),
            None => mem::take(&mut self.groups),
        });
        let mut taken = groups.next().unwrap_or_default();
        taken.append(&mut self.unread);
        taken.extend(groups.flatten());
        taken
    }
}

/// The files that may be copies of each other, by their size.
fn maybe_copies<'p>(
    plan: &'p ImportActionPlan,
    room: u64,
    cancel: &CancellationToken,
) -> Result<Vec<MaybeCopies<'p>>, ImportStop> {
    let mut by_len: HashMap<u64, Vec<&Path>> = HashMap::new();
    let members = plan.actions.iter().flat_map(|(c, _)| &c.members);
    for (path, _) in members {
        if let Some(stat) = plan.seen(path).stat.filter(|stat| stat.len > 0) {
            by_len.entry(stat.len).or_default().push(path);
        }
    }
    by_len.retain(|_, paths| paths.len() > 1);
    let (small, large): (Vec<_>, Vec<_>) = by_len
        .into_iter()
        .partition(|(len, paths)| len.saturating_mul(paths.len() as u64) <= room || *len <= HEAD);
    let small = small.into_iter().map(|(_, paths)| MaybeCopies {
        groups: vec![paths],
        unread: Vec::new(),
    });
    let mut sets: Vec<MaybeCopies> = small.collect();
    let total: usize = large.iter().map(|(_, paths)| paths.len()).sum();
    if total > 0 {
        tracing::info!(
            files = total,
            "import: comparing the starts of large files of one size"
        );
    }
    let mut compared = 0_usize;
    for (_, paths) in large {
        let mut by_head: HashMap<Hash32, Vec<&Path>> = HashMap::new();
        let mut unread = Vec::new();
        for path in paths {
            if cancel.is_cancelled() {
                return Err(ImportStop::Cancelled);
            }
            match unless_gone(&plan.roots, path, head_of(path)).map_err(ImportStop::SourceGone)? {
                Ok(head) => by_head.entry(head).or_default().push(path),
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "import: the start of a file does not read; it may be a copy of any of its size");
                    unread.push(path);
                }
            }
            compared += 1;
            if compared.is_multiple_of(1000) {
                tracing::info!(compared, total, "import: comparing the starts of files");
            }
        }
        let mut groups: Vec<_> = by_head.into_values().collect();
        // One that is alone with its start is a copy of none, unless of one that does not read.
        groups.retain(|paths| paths.len() > 1 || !unread.is_empty());
        if !groups.is_empty() || !unread.is_empty() {
            sets.push(MaybeCopies { groups, unread });
        }
    }
    Ok(sets)
}

fn head_of(path: &Path) -> io::Result<Hash32> {
    let mut head = Vec::new();
    SourceFile::open(path)?.take(HEAD).read_to_end(&mut head)?;
    Ok(hash_bytes(&head))
}

/// The files of a run as its one committing thread takes them, candidate by candidate.
pub(crate) struct Sources<'r, 'p, 's> {
    reader: &'r Reader<'r>,
    order: &'r Order<'p>,
    roots: &'r [SourceRoot],
    /// What was read ahead. `None` reads each file in its turn.
    results: Option<Results<'s, Option<TakenFile>>>,
    next: usize,
    /// How many files were read, and how many failed as those of a dead disk do.
    read: usize,
    failed: usize,
    /// Whether something else showed that the disk is there: a file that is as an earlier run
    /// recorded it, or the library on the same disk.
    answers: bool,
    /// Files read before their turn, for their hash.
    aside: HashMap<&'p Path, TakenFile>,
    met: HashSet<Hash32>,
    /// The files that wait and may have copies, by their bytes, with the reason for a copy to wait.
    waiting: HashMap<Hash32, String>,
    /// How many bytes the copies of those may come to, and come to.
    room: u64,
    kept: u64,
}

impl<'r, 'p, 's> Sources<'r, 'p, 's> {
    pub(crate) fn new(
        reader: &'r Reader<'r>,
        order: &'r Order<'p>,
        roots: &'r [SourceRoot],
        results: Option<Results<'s, Option<TakenFile>>>,
        room: u64,
    ) -> Self {
        Self {
            reader,
            order,
            roots,
            results,
            next: 0,
            read: 0,
            failed: 0,
            answers: false,
            aside: HashMap::new(),
            met: HashSet::new(),
            waiting: HashMap::new(),
            room,
            kept: 0,
        }
    }

    /// The members of `candidate`, which is number `index` of the plan, in their order. `copies`
    /// learns the hash of each file that is read on the way.
    ///
    /// The source is looked at after each file that does not read. Once it is gone no other is tried,
    /// and that is given with the members that were tried. The candidate is not to be imported then,
    /// even if all of them read: a file that was not read may be a copy with an earlier date or with a
    /// record, and no later run would add those.
    pub(crate) fn take(
        &mut self,
        index: usize,
        candidate: &ImportCandidate,
        copies: &mut RunCopies<'p>,
    ) -> (Vec<TakenFile>, Option<ImportStop>) {
        let mut lost = None;
        for job in self.next..self.order.ends[index] {
            if lost.is_some() {
                break;
            }
            let path = self.order.jobs[job];
            let own = candidate.members.iter().any(|(member, _)| member == path);
            let ahead = self.results.as_mut().and_then(|r| r.take(job)).flatten();
            let taken = ahead.unwrap_or_else(|| {
                let fits = |stat: SourceStat| self.kept.saturating_add(stat.len) <= self.room;
                self.reader
                    .read(path, own || SourceStat::of(path).is_ok_and(fits))
            });
            lost = self.lost_with(path, &taken);
            if matches!(taken, Err(ReadError::Left(_))) {
                match self.reader.dates_of_stayed(path) {
                    Some(Ok((hash, times))) => copies.learn(path, hash, times),
                    Some(Err(error)) => lost = self.stop_behind(path, &error),
                    None => {}
                }
            }
            if let Err(ReadError::Unknown {
                reason,
                hash: Some(hash),
            }) = &taken
            {
                let reason = waits_as_copy(path, reason);
                self.waiting.entry(*hash).or_insert(reason);
            }
            let taken = taken.map(|taken| {
                if let Some(hash) = taken.seen().hash {
                    copies.learn(path, hash, taken.times());
                    let len = taken.staged_len();
                    // Small files can be alike and each be wanted, as the edits beside two photos.
                    let again = !self.met.insert(hash) && len > HEAD;
                    if !own && (again || self.kept.saturating_add(len) > self.room) {
                        return Taken::Hashed(taken.seen());
                    }
                }
                taken
            });
            self.kept += taken.as_ref().map_or(0, Taken::staged_len);
            self.aside.insert(path, taken);
        }
        self.next = self.next.max(self.order.ends[index]);
        let mut members = Vec::with_capacity(candidate.members.len());
        for (path, role) in &candidate.members {
            let taken = match self.aside.remove(path.as_path()) {
                Some(taken) => taken,
                None if lost.is_some() => break,
                None => {
                    let taken = self.reader.read(path, true);
                    lost = self.lost_with(path, &taken);
                    taken
                }
            };
            let freed = taken.as_ref().map_or(0, Taken::staged_len);
            self.kept = self.kept.saturating_sub(freed);
            members.push(taken.and_then(|taken| self.unless_copy_waits(path, *role, taken)));
        }
        (members, lost)
    }

    /// `taken`, the file at `path`, unless it is a copy of one that waits. One that the library holds
    /// is a duplicate either way.
    fn unless_copy_waits(&self, path: &Path, role: MemberRole, taken: Taken) -> TakenFile {
        let copied = taken
            .seen()
            .hash
            .filter(|hash| identifies_photo(role, hash) && !self.reader.held.contains(hash))
            .and_then(|hash| self.waiting.get(&hash));
        let Some(reason) = copied else {
            return Ok(taken);
        };
        tracing::warn!(path = %path.display(), reason, "import: a copy of a file that waits is not imported in this run");
        Err(ReadError::Unknown {
            reason: reason.clone(),
            hash: None,
        })
    }

    /// Whether files were to be read and each failed as those of a dead disk do, with nothing that
    /// shows the disk to be there.
    pub(crate) const fn nothing_read(&self) -> bool {
        self.failed > 0 && self.read == 0 && !self.answers
    }

    /// Why the run ends, if `taken`, the file at `path`, did not read because a disk is gone. One that
    /// changed was read, so its source is there.
    fn lost_with(&mut self, path: &Path, taken: &TakenFile) -> Option<ImportStop> {
        match taken {
            Err(ReadError::Io(error)) => {
                self.failed += usize::from(is_of_the_device(error));
                self.stop_behind(path, error)
            }
            Ok(Taken::Staged(..) | Taken::Read(..))
            | Err(ReadError::Unknown { hash: Some(_), .. }) => {
                self.read += 1;
                None
            }
            Ok(Taken::Hashed(_)) => {
                self.answers = true;
                None
            }
            Err(_) => None,
        }
    }

    /// Why the run ends, if the file at `path` failed to be read with `error` because a disk is gone.
    ///
    /// A run that relocates moves away the files that read, so that soon only damaged ones may be left
    /// to tell by. Its library is on the same disk, and is tried instead.
    fn stop_behind(&mut self, path: &Path, error: &io::Error) -> Option<ImportStop> {
        if let Some(gone) = gone(self.roots, path, error) {
            return Some(ImportStop::SourceGone(gone));
        }
        let root = &self.reader.root;
        if self.reader.volume.is_none() || !is_of_the_device(error) {
            return None;
        }
        if trouble(root) == Some(Trouble::Gone) {
            return Some(ImportStop::LibraryGone(LibraryGone(root.clone())));
        }
        self.answers = true;
        None
    }
}

/// Whether one asset stands for all copies of a file. They share their exporter's records and their
/// dates then, so they must all be known before the first is imported.
pub(crate) const fn shares_copies(config: &ImportConfig) -> bool {
    !config.force_reimport_duplicates
}

#[cfg(test)]
mod tests;
