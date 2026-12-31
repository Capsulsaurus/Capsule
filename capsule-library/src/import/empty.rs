//! Source files that hold nothing, which a failed copy leaves behind under the name of a photo (SSoT:
//! import/pipeline § Plan & Confirm).
//!
//! All empty files have the same bytes, so by their bytes one is a copy of any other. To say so would
//! hide that a photo is missing. They are taken out of their candidate before anything is compared, and
//! the files beside them import as if they were not there. So are the files that are damaged
//! (§ Damaged Files).

use std::borrow::Cow;
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::{Hash32, Sha256Hasher, hash_bytes};
use capsule_core::domain::MemberRole;
use capsule_core::import::group::{is_media, is_video, photo_of_sidecar, stands_at};
use capsule_core::import::scan::ImportCandidate;
use capsule_core::media::whole::Damage;
use capsule_core::metadata::AssetType;

use crate::import::progress::ImportOutcome;
use crate::import::record::SeenSource;

/// Why a file is not imported although it reads.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EmptyFile {
    /// It has no bytes.
    #[error("empty (0 bytes), probably a failed copy")]
    NoBytes,
    /// It has this many bytes, and each of them is zero.
    #[error("all of its {0} bytes are zero, probably a failed copy")]
    OnlyZeros(u64),
    /// It has no bytes, and its name is not that of a photo or video, so it may be empty on purpose, as
    /// a `.nomedia` is.
    #[error("empty (0 bytes), and by its name no photo or video")]
    OtherNoBytes,
    /// It is a sidecar of the file at this path, which is one of the above, and waits for it.
    #[error("it belongs to {}, which is empty, and stays beside it", .0.display())]
    Beside(PathBuf),
}

impl EmptyFile {
    /// Whether it is probably what is left of a photo or video whose copy failed.
    #[must_use]
    pub const fn is_failed_copy(&self) -> bool {
        matches!(self, Self::NoBytes | Self::OnlyZeros(_))
    }

    /// Whether it holds something itself, and only the file it belongs to is empty.
    #[must_use]
    pub const fn is_beside(&self) -> bool {
        matches!(self, Self::Beside(_))
    }
}

/// Why a file that is not empty stays at its source.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DamagedFile {
    /// It is damaged.
    #[error("{0}")]
    Itself(Damage),
    /// It is a sidecar of the file at this path, which is damaged, and waits for it.
    #[error("it belongs to {}, which is damaged, and stays beside it", .0.display())]
    Beside(PathBuf),
}

/// Whether the bytes that went by are all zero.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ZeroWatch {
    only_zeros: bool,
    any: bool,
}

impl ZeroWatch {
    pub(crate) const fn new() -> Self {
        Self {
            only_zeros: true,
            any: false,
        }
    }

    pub(crate) fn see(&mut self, bytes: &[u8]) {
        self.any |= !bytes.is_empty();
        // Most files end this at their first byte.
        self.only_zeros = self.only_zeros && bytes.iter().all(|byte| *byte == 0);
    }

    /// Whether there were bytes, and each was zero.
    pub(crate) const fn only_zeros(self) -> bool {
        self.any && self.only_zeros
    }
}

/// The hash of what `reader` gives, and whether it is only zeros.
pub(crate) fn hash_and_watch(mut reader: impl Read) -> io::Result<(Hash32, bool)> {
    let mut hasher = Sha256Hasher::new();
    let mut zeros = ZeroWatch::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok((hasher.finalize(), zeros.only_zeros())),
            Ok(read) => {
                hasher.update(&buffer[..read]);
                zeros.see(&buffer[..read]);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Whether `reason`, from an import record, says that a file with bytes was left for a whole one to
/// replace it. One without bytes shows by its size.
pub(crate) fn waits_for_a_whole_one(reason: &str) -> bool {
    let is_of_zeros = reason.starts_with("all of its ") && reason.contains(" bytes are zero");
    is_of_zeros || Damage::is_told_by(reason)
}

/// Why the file at `path`, of which `seen` is known, is empty, if it is.
fn emptiness(path: &Path, seen: SeenSource) -> Option<EmptyFile> {
    if seen.hash? == hash_bytes(b"") {
        Some(if is_media(path) {
            EmptyFile::NoBytes
        } else {
            EmptyFile::OtherNoBytes
        })
    } else if seen.only_zeros {
        Some(EmptyFile::OnlyZeros(seen.stat.map_or(0, |stat| stat.len)))
    } else {
        None
    }
}

/// Why the file at `path`, of which `seen` is known, is not to be imported, if it is not.
fn unfitness(path: &Path, seen: SeenSource) -> Option<ImportOutcome> {
    let empty = emptiness(path, seen).map(ImportOutcome::Empty);
    let damaged = || Some(ImportOutcome::Damaged(DamagedFile::Itself(seen.damage?)));
    empty.or_else(damaged)
}

/// A candidate without its empty and damaged files.
pub(crate) struct Filled<'c, T> {
    /// What is left to import. `None` when that is nothing.
    pub(crate) candidate: Option<Cow<'c, ImportCandidate>>,
    /// What was given of each member that is left, in their order.
    pub(crate) files: Vec<T>,
    /// The files that are not imported, and why.
    pub(crate) unfit: Vec<(PathBuf, ImportOutcome)>,
}

/// Take the empty and the damaged files out of `candidate`, of whose members `files` were read, in their order. `seen`
/// is what is known of one of them, and `is_held` whether an earlier run took the one at a path.
///
/// A sidecar may be empty on purpose, so one beside a photo goes with it. One whose photo is taken
/// out waits for it, unless its name is that of another photo here too. If the primary is taken out, the
/// next photo stands in its place.
pub(crate) fn without_unfit<T>(
    candidate: &ImportCandidate,
    files: Vec<T>,
    seen: impl Fn(&T) -> Option<SeenSource>,
    is_held: impl Fn(&Path) -> bool,
) -> Filled<'_, T> {
    let is_photo = |role: MemberRole| role != MemberRole::Sidecar;
    let own: Vec<Option<ImportOutcome>> = candidate
        .members
        .iter()
        .zip(&files)
        .map(|((path, _), file)| {
            seen(file)
                .and_then(|seen| unfitness(path, seen))
                .filter(|_| !is_held(path.as_path()))
        })
        .collect();
    // With fewer files than members the source is gone, and the next run takes all of them.
    if files.len() < candidate.members.len() || own.iter().all(Option::is_none) {
        return Filled {
            candidate: Some(Cow::Borrowed(candidate)),
            files,
            unfit: Vec::new(),
        };
    }
    let has_photo = candidate.members.iter().any(|(_, role)| is_photo(*role));
    let photos = || {
        let members = candidate.members.iter().zip(&own);
        members.filter(|((_, role), _)| is_photo(*role))
    };
    let beside = |photo: &PathBuf| {
        let out = photos().find(|((at, _), _)| at == photo)?.1.as_ref()?;
        Some(match out {
            ImportOutcome::Damaged(_) => ImportOutcome::Damaged(DamagedFile::Beside(photo.clone())),
            _ => ImportOutcome::Empty(EmptyFile::Beside(photo.clone())),
        })
    };
    let filled: Vec<&PathBuf> = photos()
        .filter(|(_, own)| own.is_none())
        .map(|((path, _), _)| path)
        .collect();
    let mut members = Vec::new();
    let mut left = Vec::new();
    let mut unfit = Vec::new();
    for (((path, role), own), file) in candidate.members.iter().zip(&own).zip(files) {
        let why = if is_photo(*role) || !has_photo {
            own.clone()
        } else {
            candidate
                .photo_of(path)
                .filter(|_| !is_held(path))
                .and_then(beside)
                .filter(|_| photo_of_sidecar(path, filled.iter().copied()).is_none())
                .map(|beside| own.clone().unwrap_or(beside))
        };
        if let Some(why) = why {
            tracing::warn!(path = %path.display(), ?why, "import: a file stays where it is");
            unfit.push((path.clone(), why));
        } else {
            members.push((path.clone(), *role));
            left.push(file);
        }
    }
    Filled {
        candidate: (!members.is_empty()).then(|| {
            let first = promote(&mut members);
            // Each member's file goes to the same place as its member.
            left[..=first].rotate_right(1);
            Cow::Owned(of_members(candidate, members))
        }),
        files: left,
        unfit,
    }
}

/// Have one of `members` stand for the others, before them, if none does. Returns where it was.
fn promote(members: &mut [(PathBuf, MemberRole)]) -> usize {
    if members.iter().any(|(_, role)| *role == MemberRole::Primary) {
        return 0;
    }
    let photos = members.iter().enumerate();
    let photos = photos.filter(|(_, (_, role))| *role != MemberRole::Sidecar);
    let next = photos.min_by_key(|(_, (path, _))| (stands_at(path), path));
    let Some(at) = next.map(|(at, _)| at) else {
        return 0;
    };
    members[at].1 = MemberRole::Primary;
    members[..=at].rotate_right(1);
    at
}

/// `candidate` with only `members`.
fn of_members(candidate: &ImportCandidate, members: Vec<(PathBuf, MemberRole)>) -> ImportCandidate {
    let photos = members
        .iter()
        .filter(|(_, role)| *role != MemberRole::Sidecar);
    let is_stack = photos.count() > 1;
    let mut left = ImportCandidate {
        source_paths: members.iter().map(|(path, _)| path.clone()).collect(),
        stack_type: candidate.stack_type.filter(|_| is_stack),
        detection_method: candidate.detection_method.filter(|_| is_stack),
        detection_key: candidate.detection_key.clone().filter(|_| is_stack),
        detected_type: candidate.detected_type,
        members,
    };
    let primary = left.primary_path();
    if primary != candidate.primary_path() {
        let extension = primary.extension().unwrap_or_default().to_string_lossy();
        left.detected_type = match left.members[0].1 {
            MemberRole::Sidecar => AssetType::Sidecar,
            _ if is_video(&extension) => AssetType::Video,
            _ => AssetType::Photo,
        };
    }
    left
}

#[cfg(test)]
mod tests;
