//! Whether the library's volume has room for an import.
//!
//! A plan whose files are sure not to fit is refused before the first of them is read, and a run
//! stops before the first group that does not fit. Nothing here writes: what was found is returned,
//! as the [`NotEnoughSpace`] or the [`VolumeTrouble`] that the run then ends with.

use std::collections::HashSet;
use std::path::Path;

use capsule_core::domain::ImportMode;
use capsule_core::import::scan::ImportCandidate;
use capsule_core::media::StillFormat;

use super::ExecError;
use super::decided::{Decided, seen_size};
use crate::decoder::SystemDecoder;
use crate::import::planner::{ImportActionPlan, ImportConfig};
use crate::import::progress::ImportStop;
use crate::library::volume::{Trouble, no_more_files, readable, shows_room, trouble_of};
use crate::library::{LibraryGone, available_bytes};
use crate::lifecycle::{LifecycleError, Previews, Workspace};

/// What a run that relocates leaves free on the library's volume. The originals take no room, but the
/// index and the records do, and a file system that is full to the brim fails in ways of its own.
pub(crate) const RELOCATION_FLOOR: u64 = 256 * 1024 * 1024;

/// What the records and the thumbnail of one file may take: some 40 kB of signed records and 20 kB
/// of thumbnail. A preview comes on top ([`preview_estimate`]). Both count as if they were on the
/// library's volume, where they may not be: that asks for too much room and never for too little.
pub(crate) const RELOCATION_PER_FILE: u64 = 64 * 1024;

/// What a preview of a photo of 9 to 30 megapixels takes on average.
pub(super) const PREVIEW_ESTIMATE: u64 = 640 * 1024;

/// More than any preview measured took, the largest of which was 1.3 MB.
const PREVIEW_MOST: u64 = 2 << 20;

/// Whether an import makes a preview of the file at `path`, as far as its name says.
fn has_preview(path: &Path, config: &ImportConfig) -> bool {
    let extension = path
        .extension()
        .map(|ext| ext.to_string_lossy().to_lowercase());
    config.previews == Previews::Now
        && extension
            .and_then(|ext| StillFormat::from_extension(&ext))
            .is_some_and(SystemDecoder::reads)
}

/// What the preview of the file at `path` is likely to take. A photo of few pixels has a small one or
/// none, which its own size tells: a preview takes less than an eighth of a camera's JPEG.
pub(super) fn preview_estimate(path: &Path, len: u64, config: &ImportConfig) -> u64 {
    if has_preview(path, config) {
        (len / 8).min(PREVIEW_ESTIMATE)
    } else {
        0
    }
}

/// The library's volume does not have room for the files an import would bring in: for all of them,
/// and then nothing was written, or for the next one of a run that stopped there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.told())]
pub struct NotEnoughSpace {
    /// The size of the files to import, and what their previews are likely to take. Their thumbnails
    /// and records come on top. For files that are moved in place it is the room for what is made
    /// beside them.
    pub needed: u64,
    /// What this user can still write to the volume, as the volume tells it.
    pub available: u64,
    /// The volume refuses new files although it shows room for them, as one without inodes does. To
    /// free the difference does not help then.
    pub no_more_files: bool,
}

impl NotEnoughSpace {
    /// What is wrong with the library's volume that shows room, and what to do.
    #[must_use]
    pub fn refusal(&self) -> Option<String> {
        self.no_more_files.then(|| {
            let what = no_more_files(self.available);
            format!("the library's volume {what}")
        })
    }

    fn told(&self) -> String {
        self.refusal().unwrap_or_else(|| {
            format!(
                "the import needs {} and the library's volume has {} free; free at least {} more, or \
                 import a part of the source",
                readable(self.needed),
                readable(self.available),
                readable(self.needed.saturating_sub(self.available))
            )
        })
    }
}

/// Why an import cannot go on writing to its library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VolumeTrouble {
    Full(NotEnoughSpace),
    Gone(LibraryGone),
}

impl From<VolumeTrouble> for ImportStop {
    fn from(trouble: VolumeTrouble) -> Self {
        match trouble {
            VolumeTrouble::Full(space) => Self::NoSpace(space),
            VolumeTrouble::Gone(gone) => Self::LibraryGone(gone),
        }
    }
}

/// Whether what failed with `message` failed because the volume of the library at `root` is full or
/// gone, so that every file left would fail too. `next` is the size of what was to be written.
pub(crate) fn volume_trouble(root: &Path, message: &str, next: u64) -> Option<VolumeTrouble> {
    Some(match trouble_of(root, message, next)? {
        Trouble::Gone => VolumeTrouble::Gone(LibraryGone(root.to_path_buf())),
        Trouble::Full => VolumeTrouble::Full(shortfall(root, next)),
    })
}

/// What the full volume of the library at `root` lacks for the next `next` bytes.
pub(crate) fn shortfall(root: &Path, next: u64) -> NotEnoughSpace {
    let available = available_bytes(root).unwrap_or(0);
    let needed = if next > available {
        next
    } else {
        // It was a small file that found no room, or a quota or a reserve ended the room before the
        // volume says so.
        let least = RELOCATION_FLOOR.max(available.saturating_add(RELOCATION_PER_FILE));
        next.saturating_add(least)
    };
    let no_more_files = shows_room(root, next);
    tracing::error!(
        needed,
        available,
        no_more_files,
        "import: the library's volume is full"
    );
    NotEnoughSpace {
        needed,
        available,
        no_more_files,
    }
}

/// [`volume_trouble`], for a file that was not imported because of `error`. Not for one that says
/// itself why.
pub(crate) fn trouble_behind(
    error: &LifecycleError,
    root: &Path,
    next: u64,
) -> Option<VolumeTrouble> {
    match error {
        LifecycleError::SourceChanged(_) | LifecycleError::LeftInPlace { .. } => None,
        _ => volume_trouble(root, &error.to_string(), next),
    }
}

/// Refuse a plan whose files do not fit beside what is on the library's volume, before the first is
/// read. Only files that are sure to be new count, since no file was compared yet, each with the
/// likely size of its preview. For the rest the run stops at the first file that does not fit. Returns
/// what is free.
///
/// An original that is relocated needs no room. What is made beside it does, so a stated amount is
/// asked for each file, and the preview.
pub(super) fn ensure_space(
    plan: &ImportActionPlan,
    workspace: &Workspace,
    config: &ImportConfig,
) -> Result<u64, ExecError> {
    let held = held_sizes(workspace, config);
    let needed = if config.import_mode == ImportMode::Relocate {
        let files = plan.actions.iter().flat_map(|(c, _)| &c.source_paths);
        files.fold(RELOCATION_FLOOR, |sum, path| {
            let len = plan.seen(path).stat.map_or(0, |stat| stat.len);
            sum.saturating_add(RELOCATION_PER_FILE)
                .saturating_add(preview_estimate(path, len, config))
        })
    } else {
        let sure = plan.sure_files(held.as_ref());
        let files = sure.iter().flat_map(|(_, files)| files);
        files.fold(0, |sum: u64, (path, len)| {
            sum.saturating_add(*len)
                .saturating_add(preview_estimate(path, *len, config))
        })
    };
    let available = available_bytes(workspace.root())?;
    tracing::debug!(needed, available, "import: free space looked at");
    if needed > available {
        tracing::error!(needed, available, "import: refused, the files do not fit");
        return Err(NotEnoughSpace {
            needed,
            available,
            no_more_files: false,
        }
        .into());
    }
    Ok(available)
}

/// The sizes of the originals a file may be a copy of. `None` where copies are imported too.
pub(crate) fn held_sizes(workspace: &Workspace, config: &ImportConfig) -> Option<HashSet<u64>> {
    let compares = !config.force_reimport_duplicates;
    compares.then(|| workspace.originals().map(|(_, size)| size).collect())
}

/// What the previews of `candidate` may need and what there is, when that is too little. The copies of
/// its files are in the library's volume by then, so without this the last photos that fit would
/// be stored without their previews. A run that relocates keeps far more than this free.
pub(super) fn previews_do_not_fit(
    candidate: &ImportCandidate,
    decided: &Decided,
    workspace: &Workspace,
    config: &ImportConfig,
) -> Option<NotEnoughSpace> {
    let paths = candidate.source_paths.iter();
    let needed: u64 = paths
        .filter(|path| !decided.decision.holds(path) && has_preview(path, config))
        .map(|path| seen_size(decided, path).min(PREVIEW_MOST))
        .sum();
    if needed == 0 {
        return None;
    }
    let available = available_bytes(workspace.root()).ok()?;
    (available < needed).then(|| {
        tracing::error!(
            needed,
            available,
            "import: no room for the previews of the next group"
        );
        NotEnoughSpace {
            needed,
            available,
            no_more_files: false,
        }
    })
}

/// What a run that relocates needs and what there is, when that is too little to go on.
pub(super) fn below_the_floor(workspace: &Workspace) -> Option<NotEnoughSpace> {
    let available = available_bytes(workspace.root()).ok()?;
    (available < RELOCATION_FLOOR).then(|| {
        tracing::error!(available, "import: the library's volume is all but full");
        NotEnoughSpace {
            needed: RELOCATION_FLOOR,
            available,
            no_more_files: false,
        }
    })
}
