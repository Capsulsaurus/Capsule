//! The decision for one candidate, made once its files were read.
//!
//! A file is imported as what it was when it was read, so the decision is of those bytes and not of
//! what the plan expected. A candidate of which a file could not be read because its source is gone is
//! not decided at all: the next run takes all of it. Shared with the
//! [streaming executor](crate::import::streaming).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use capsule_core::import::scan::ImportCandidate;

use super::copies::RunCopies;
use super::space::volume_trouble;
use crate::import::empty::{Filled, without_unfit};
use crate::import::enrichment::Embedded;
use crate::import::held::HeldCheck;
use crate::import::planner::{Decider, ImportActionPlan, ImportDecision, import_size};
use crate::import::progress::{ImportOutcome, ImportStop};
use crate::import::record::{RunRecorder, SeenSource};
use crate::import::relocate::LeftInPlace;
use crate::import::sources::{NotRead, Reader, Taken, TakenFile};
use crate::import::staging::{Kept, ReadError};
use crate::import::steady::waits_on;
use crate::lifecycle::{ReadSource, Watched, Workspace, read_failed, scan_embedded};

/// `candidate` without its empty and damaged files, with what was read of the others ([`Sources::take`](crate::import::sources::Sources::take)).
pub(crate) fn filled_of<'c>(
    candidate: &'c ImportCandidate,
    (taken, gone): (Vec<TakenFile>, Option<ImportStop>),
    decider: &Decider<'_>,
    workspace: &Workspace,
) -> rusqlite::Result<(Filled<'c, TakenFile>, Option<ImportStop>)> {
    if gone.is_some() {
        // The next run takes all of it.
        let filled = Filled {
            candidate: Some(Cow::Borrowed(candidate)),
            files: taken,
            unfit: Vec::new(),
        };
        return Ok((filled, gone));
    }
    let mut held = HashSet::new();
    for seen in taken.iter().flatten().map(Taken::seen) {
        if let Some(hash) = seen.hash.filter(|_| seen.damage.is_some())
            && decider.is_held(hash, workspace.db())?
        {
            held.insert(hash);
        }
    }
    let seen = |taken: &TakenFile| {
        let seen = taken.as_ref().ok()?.seen();
        let damage = seen
            .damage
            .filter(|_| seen.hash.is_none_or(|hash| !held.contains(&hash)));
        Some(SeenSource { damage, ..seen })
    };
    let filled = without_unfit(candidate, taken, seen, |path| decider.is_rejoined(path));
    Ok((filled, gone))
}

/// Record that the `unfit` files are not imported, and tell it.
pub(crate) fn record_unfit(
    record: &mut RunRecorder,
    unfit: &[(PathBuf, ImportOutcome)],
    seen: impl Fn(&Path) -> SeenSource,
) -> Vec<(PathBuf, ImportOutcome)> {
    for (path, outcome) in unfit {
        record.skipped(path, seen(path), outcome);
    }
    unfit.to_vec()
}

/// A candidate whose files were read, with what is to become of it. Shared with the
/// [streaming executor](crate::import::streaming).
pub(crate) struct Decided {
    pub(crate) decision: ImportDecision,
    /// How many bytes the decision imports.
    pub(crate) size: u64,
    /// The members that were read, by path.
    taken: HashMap<PathBuf, Taken>,
    /// What each member was when it was read.
    pub(super) seen: HashMap<PathBuf, SeenSource>,
    /// The members that could not be read, and why.
    unread: HashMap<PathBuf, ReadError>,
    /// The members an earlier run relocated. No outcome is told of them again.
    rejoined: HashSet<PathBuf>,
    /// What became of the members whose photo the library knows and had lost, or has in its trash.
    lost: HashMap<PathBuf, ImportOutcome>,
    /// Why the run ends here, where a disk turned out to be gone. Nothing of the candidate is to be
    /// imported then.
    pub(crate) gone: Option<ImportStop>,
}

impl Decided {
    /// Decide `candidate`, of whose members `taken` came, in their order ([`Sources::take`](crate::import::sources::Sources::take)). The
    /// original of a photo that the library lost is put back from its copy here.
    pub(crate) fn of(
        plan: &ImportActionPlan,
        candidate: &ImportCandidate,
        (taken, mut gone): (Vec<TakenFile>, Option<ImportStop>),
        decider: &mut Decider<'_>,
        check: &mut HeldCheck,
        workspace: &Workspace,
    ) -> Result<Self, rusqlite::Error> {
        let mut read = HashMap::new();
        let mut seen = HashMap::new();
        let mut unread = HashMap::new();
        let mut hashes = Vec::new();
        for ((path, _), taken) in candidate.members.iter().zip(taken) {
            let saw = taken.as_ref().map(Taken::seen);
            let hash = saw.as_ref().map_err(ToString::to_string);
            hashes.push(hash.and_then(|s| s.hash.ok_or_else(|| "it has no hash".to_owned())));
            seen.insert(path.clone(), saw.unwrap_or_else(|_| plan.seen(path)));
            match taken {
                Ok(taken) => {
                    read.insert(path.clone(), taken);
                }
                Err(error) => {
                    unread.insert(path.clone(), error);
                }
            }
        }
        // One whose source went away is not decided: the next run takes all of it.
        let decision = if gone.is_some() {
            ImportDecision::Undecided
        } else {
            decider.decide(candidate, &hashes, workspace.db())?
        };
        let hash = |path: &Path| seen.get(path).and_then(|seen: &SeenSource| seen.hash);
        let is_rejoined = |path: &Path| decider.is_rejoined(path);
        let (decision, members) = check.look(workspace, candidate, decision, hash, is_rejoined)?;
        let mut lost = HashMap::new();
        for member in members {
            let outcome = member.put_back(workspace);
            // Where the library itself is gone, every original seems to be.
            if let ImportOutcome::OriginalLost { why, .. } = &outcome
                && let Some(trouble) = volume_trouble(workspace.root(), why, 0)
            {
                gone = Some(trouble.into());
                break;
            }
            lost.insert(member.path, outcome);
        }
        Ok(Self {
            size: import_size(candidate, &decision, &seen),
            decision,
            taken: read,
            seen,
            unread,
            rejoined: candidate
                .members
                .iter()
                .filter(|(path, _)| decider.is_rejoined(path))
                .map(|(path, _)| path.clone())
                .collect(),
            lost,
            gone,
        })
    }

    /// What is known without importing anything: what the decision settles, or, where the source is
    /// gone, the files that could not be read for it.
    pub(crate) fn settled(
        &self,
        candidate: &ImportCandidate,
        record: &mut RunRecorder,
    ) -> Vec<(PathBuf, ImportOutcome)> {
        let mut settled = self.decision.settled_outcomes(candidate);
        if self.gone.is_some() {
            settled = Vec::new();
            for (path, _) in &candidate.members {
                if let Some(error) = self.unread.get(path) {
                    let outcome = ImportOutcome::CorruptUnreadable(error.to_string());
                    settled.push((path.clone(), outcome));
                }
            }
        }
        settled.retain(|(path, _)| !self.rejoined.contains(path));
        let primary_left = matches!(
            self.unread.get(candidate.primary_path()),
            Some(ReadError::Left(_))
        );
        for (path, outcome) in &mut settled {
            if let Some(found) = self.lost.get(path) {
                *outcome = found.clone();
            }
            match self.unread.get(path) {
                Some(ReadError::Changed) => *outcome = ImportOutcome::ChangedSincePlan,
                Some(ReadError::Left(reason)) => *outcome = ImportOutcome::LeftInPlace(*reason),
                // A group whose main file stays is not split.
                _ if primary_left && matches!(outcome, ImportOutcome::CorruptUnreadable(_)) => {
                    *outcome = ImportOutcome::LeftInPlace(LeftInPlace::WithPrimary);
                }
                _ => {}
            }
            record.skipped(path, self.seen(path), outcome);
        }
        settled
    }

    pub(crate) fn seen(&self, path: &Path) -> SeenSource {
        self.seen.get(path).copied().unwrap_or_default()
    }

    /// What the primary file says of itself, where `copies` has it go before the records of the
    /// other files of `candidate`. If it cannot be read, none of the files is to be imported, because
    /// a time or a place would be signed that is not theirs.
    pub(crate) fn primary_says(
        &mut self,
        candidate: &ImportCandidate,
        copies: &RunCopies<'_>,
    ) -> Option<Embedded> {
        if candidate.members.len() < 2 || !copies.embedded_unread() {
            return None;
        }
        let path = candidate.primary_path();
        let scanned = |at: &Path, len: u64| {
            let (exif, container_time) = scan_embedded(path, at, len)?;
            Ok::<_, io::Error>(Embedded::of(&exif).with_container_time(container_time))
        };
        let says = match self.taken.get(path)? {
            Taken::Read(_, source) => {
                let container_time = source.container_time().cloned();
                return Some(Embedded::of(source.exif()).with_container_time(container_time));
            }
            Taken::Staged(staged, _) if let Ok(copy) = &staged.copy => {
                scanned(Kept::path(copy), staged.stat.len)
            }
            // Nothing else reads it.
            taken => scanned(path, taken.seen().stat.map_or(0, |stat| stat.len)),
        };
        match says {
            Ok(says) => Some(says),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "import: the time and place in a primary file do not read; nothing of its group is imported");
                let reason = waits_on(path, &error.to_string());
                for (path, _) in self.taken.drain() {
                    self.unread.insert(
                        path,
                        ReadError::Unknown {
                            reason: reason.clone(),
                            hash: None,
                        },
                    );
                }
                None
            }
        }
    }

    /// When the reading of the member at `path` began, where some of it is left to do in its turn.
    /// `None` for one that was read ahead, or could not be.
    pub(crate) fn read_in_turn(&self, path: &Path) -> Option<Watched> {
        if self.unread.contains_key(path) {
            return None;
        }
        match self.taken.get(path) {
            Some(Taken::Read(..)) => None,
            Some(Taken::Staged(staged, watched)) if staged.copy.is_ok() => Some(*watched),
            _ => Some(None),
        }
    }

    /// Take the member at `path` to import it.
    pub(crate) fn source(
        &mut self,
        path: &Path,
        reader: &Reader<'_>,
        workspace: &Workspace,
    ) -> Result<ReadSource, NotRead> {
        if let Some(error) = self.unread.remove(path) {
            return Err(NotRead::Failed(read_failed(path, error)));
        }
        let taken = self.taken.remove(path);
        let taken = taken.unwrap_or_else(|| Taken::Hashed(self.seen(path)));
        reader.finish(workspace, path, taken)
    }
}

/// The size of the member `path` when it was read.
pub(crate) fn seen_size(decided: &Decided, path: &Path) -> u64 {
    decided.seen(path).stat.map_or(0, |stat| stat.len)
}
