use std::collections::BTreeMap;
use std::path::PathBuf;

use capsule_core::exif::LeftOut;
use capsule_core::import::scan::ScanNote;
use capsule_core::sidecar::CaptureSource;
use uuid::Uuid;

use crate::import::empty::{DamagedFile, EmptyFile};
use crate::import::executor::NotEnoughSpace;
use crate::import::planner::PlanCounts;
use crate::import::relocate::LeftInPlace;
use crate::import::roots::SourceGone;
use crate::import::suspects::Suspect;
use crate::library::LibraryGone;
use crate::lifecycle::{DerivativeStatus, StrandedOriginal};

/// Outcome for a single imported file.
#[derive(Debug, Clone)]
pub enum ImportOutcome {
    /// The file was imported as a signed, encrypted, verifiable original.
    ///
    /// `derivatives` says whether a thumbnail/preview could be generated alongside it. It is
    /// **not** a success/failure flag: an asset whose format has no codec in this build is a
    /// fully successful import that happens to be missing its derivative.
    Imported {
        /// The asset the file became — what a Move-mode caller releases the source against.
        asset_id: Uuid,
        derivatives: DerivativeStatus,
        /// How many `(tier, format)` pairs were wanted and not made, because the encoder refused
        /// the frame. Orthogonal to `derivatives`: a `Decoded` asset can have a thumbnail and no
        /// preview.
        deferred_formats: u32,
        /// Whether it has no preview yet, because that was left for later or could not be written.
        preview_to_make: bool,
        /// Why its thumbnail or preview is not on disk although it was made. The photo is imported
        /// whole all the same.
        pictures_not_written: Option<String>,
        /// Why its picture was not read, for [`DerivativeStatus::DecodeFailed`]: it may be damaged, or
        /// larger than what is read here.
        not_decoded: Option<String>,
        /// What the caption, keywords and rating embedded in the file have and the sidecar does
        /// not. The original keeps it.
        left_out: Vec<LeftOut>,
        /// What its capture time was taken from. `None` for a file attached to a photo, whose own
        /// date dates no photo.
        capture_source: Option<CaptureSource>,
        /// The names of the extended attributes the source has and the library's copy does not, such
        /// as the tags of a file manager. Empty for a file that was relocated, which keeps them.
        attributes: Vec<String>,
    },
    DuplicateSkipped {
        existing_uuid: String,
    },
    /// The library's copy of the file is in the trash, where it stays, and it goes when the trash is
    /// emptied. The file stays where it is, in any mode: it may be the last copy then.
    DuplicateInTrash {
        asset_id: Uuid,
    },
    /// A second copy, in the same source, of the file at this path. Only that one is imported.
    CopySkipped {
        of: PathBuf,
    },
    /// The library knew the photo and had lost its original. A copy of this file is in its place now,
    /// and the file stays where it is.
    OriginalPutBack {
        asset_id: Uuid,
    },
    /// The library knows the photo and has lost its original, and this file is not in its place. It
    /// may be the last copy.
    OriginalLost {
        asset_id: Uuid,
        /// Why it was not put back.
        why: String,
        /// Whether a repair of the library with the folder of this file is the way to go on.
        needs_repair: bool,
    },
    CorruptUnreadable(String),
    /// The file was written to while the run read it, so it was not imported. The next run takes it
    /// as it is then.
    ChangedSincePlan,
    PermissionDenied(String),
    /// A relocating run could not take the file, which stays where it is, untouched.
    LeftInPlace(LeftInPlace),
    /// The file is empty, or belongs to one that is. It stays where it is.
    Empty(EmptyFile),
    /// The file is damaged, or belongs to one that is. It stays where it is.
    Damaged(DamagedFile),
    /// The import of the file failed after it was renamed into the library, and it could not be
    /// renamed back. It is whole, in the library, without being a photo of it.
    NotPutBack(Box<StrandedOriginal>),
    PartialStackImported {
        imported: Vec<String>,
        skipped: Vec<String>,
    },
    LivePhotoWithoutPair,
    /// An exporter's metadata sidecar that describes no file of the export. Nothing is lost from
    /// the library, but the caption, favourite or location it holds was attached to nothing.
    SidecarWithoutPair {
        /// Whether there was a file it may be of, and nothing that says so.
        ambiguous: bool,
    },
    /// The run was told to leave the file out.
    Excluded,
    /// A symbolic link to a folder, which is not followed: nothing behind it was looked at.
    LinkNotFollowed,
}

impl From<&ScanNote> for ImportOutcome {
    fn from(note: &ScanNote) -> Self {
        match note {
            ScanNote::SidecarWithoutPair => Self::SidecarWithoutPair { ambiguous: false },
            ScanNote::AmbiguousSidecar => Self::SidecarWithoutPair { ambiguous: true },
            ScanNote::UnreadableSidecar(reason) => {
                Self::CorruptUnreadable(format!("the metadata sidecar cannot be parsed: {reason}"))
            }
            ScanNote::UnreadableManifest(reason) => Self::CorruptUnreadable(format!(
                "the manifest of the export could not be read, so names alone decided which XMP \
                 files are the export's own, and one that you attached may have been left out: \
                 {reason}"
            )),
            ScanNote::Excluded => Self::Excluded,
            ScanNote::LinkedFolder => Self::LinkNotFollowed,
            ScanNote::NeverImported => Self::LeftInPlace(LeftInPlace::NeverImported),
            ScanNote::UnreadableFolder(reason) => Self::CorruptUnreadable(format!(
                "the folder could not be read to its end, so files in it may be missing: {reason}"
            )),
        }
    }
}

/// Progress events emitted during import execution.
#[derive(Debug)]
pub enum ImportProgressEvent {
    ImportStarted {
        total_candidates: u64,
        total_files: u64,
        /// The size of those files, duplicates included, as the plan saw it. Every one of them is
        /// read, so this is what the time of a run goes by.
        total_bytes: u64,
    },
    /// A file the source read reports without importing it: an exporter's sidecar that pairs with
    /// nothing or that could not be parsed, the manifest of an export that could not be read, a
    /// file the run was told to leave out, or a link to a folder.
    SourceNoted {
        path: PathBuf,
        outcome: ImportOutcome,
    },
    CandidateStarted {
        index: u64,
        total: u64,
        primary_path: PathBuf,
    },
    CandidateCompleted {
        index: u64,
        /// The size of its files as `total_bytes` counts them, whatever became of them.
        bytes: u64,
        outcomes: Vec<(PathBuf, ImportOutcome)>,
    },
    ImportCompleted {
        summary: ImportExecutionSummary,
    },
}

/// Why a run ended before it came to the end of its plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportStop {
    /// The caller's cancel token fired. The file in hand was finished.
    Cancelled,
    /// The source is no longer there.
    SourceGone(SourceGone),
    /// The library's volume does not have room for the next new file.
    NoSpace(NotEnoughSpace),
    /// The library's volume does not take writes any more.
    LibraryGone(LibraryGone),
}

/// What a file belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    /// It is a file of a photo, such as a sidecar.
    Photo,
    /// It is a member of a stack, such as the RAW of a JPEG.
    Stack,
    /// It is a member of a stack too, but is in another album than the others, and no stack is in two.
    /// No later import changes that.
    Album,
}

/// A file that is in the library but not with the photo beside it, because the record that puts them
/// together could not be written or because they are in two albums. It is shown by itself. The next
/// import of both tries again, unless they are in two albums.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotJoined {
    /// The file in the source.
    pub path: PathBuf,
    /// The asset that holds it.
    pub asset_id: Uuid,
    /// What it was to be joined to.
    pub kind: JoinKind,
    /// Why it was not.
    pub reason: String,
}

/// Summary of an import run.
#[derive(Debug, Clone, Default)]
pub struct ImportExecutionSummary {
    pub outcomes: Vec<(PathBuf, ImportOutcome)>,
    /// The files that could not be put with the photo beside them. Each has its outcome as well.
    pub not_joined: Vec<NotJoined>,
    /// The damaged files that were left where they are, with their whole copies. Each has its outcome
    /// as well.
    pub damaged: BTreeMap<PathBuf, Suspect>,
    /// How many of the imported files are of a kind that is not checked for damage, by the ending of
    /// their name in lower case.
    pub not_checked: BTreeMap<String, usize>,
    /// Those files, in the order they were imported in.
    pub not_checked_files: Vec<PathBuf>,
    /// The id of the run, which its record and its report are kept under.
    pub run_id: Option<Uuid>,
    /// What the run decided of the candidates it came to, before it imported each.
    pub decided: PlanCounts,
    /// Why the run stopped early. `None` when it went through its whole plan.
    pub stopped: Option<ImportStop>,
    /// How many files of the plan a run that stopped did not come to. They have no outcome, and the
    /// next run of the same import takes them.
    pub not_reached: usize,
    /// Whether files were to be read and each failed as those of a dead disk do. Then the disk may be
    /// dead without having been known by it, as none of its files was read before.
    pub nothing_read: bool,
}

impl ImportExecutionSummary {
    pub fn imported_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| matches!(o, ImportOutcome::Imported { .. }))
            .count()
    }

    /// How many of the imported assets landed **without** thumbnail/preview derivatives because
    /// this build has no codec for their format.
    ///
    /// These are counted by [`imported_count`](Self::imported_count) too — they are successful
    /// imports; the original is signed, encrypted and verifiable. This is the number a caller
    /// reports as "N imported without derivatives" so a HEIC-only library does not look like it
    /// silently lost its previews. Genuine decode failures of *supported* formats are excluded;
    /// see [`decode_failed_count`](Self::decode_failed_count).
    pub fn deferred_derivative_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| {
                matches!(
                    o,
                    ImportOutcome::Imported {
                        derivatives: DerivativeStatus::DeferredNoCodec,
                        ..
                    }
                )
            })
            .count()
    }

    /// The total number of `(tier, format)` pairs across the run that the tier table commits to
    /// and this build cannot encode.
    ///
    /// **Not a failure count, and not comparable to
    /// [`deferred_derivative_count`](Self::deferred_derivative_count).** That one counts *assets*
    /// with no thumbnail at all; this one counts *format variants* missing from assets that do
    /// have one. It is zero unless an encoder refused a frame.
    pub fn deferred_format_count(&self) -> usize {
        self.outcomes
            .iter()
            .map(|(_, o)| match o {
                ImportOutcome::Imported {
                    deferred_formats, ..
                } => *deferred_formats as usize,
                _ => 0,
            })
            .sum()
    }

    /// How many imported assets are in a format this build *does* support but whose bytes did
    /// not decode — unlike [`deferred_derivative_count`](Self::deferred_derivative_count) this
    /// is a real problem worth surfacing, not an expected gap. The original is still imported.
    pub fn decode_failed_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| {
                matches!(
                    o,
                    ImportOutcome::Imported {
                        derivatives: DerivativeStatus::DecodeFailed,
                        ..
                    }
                )
            })
            .count()
    }

    /// How many imported files have a capture time that was taken from `source`. Files attached to
    /// a photo are not counted.
    pub fn dated_by(&self, source: CaptureSource) -> usize {
        let from_it = |o: &ImportOutcome| {
            matches!(
                o,
                ImportOutcome::Imported { capture_source: Some(it), .. } if *it == source
            )
        };
        self.outcomes.iter().filter(|(_, o)| from_it(o)).count()
    }

    /// How many imported photos have a thumbnail or preview that could not be written.
    pub fn pictures_not_written(&self) -> usize {
        let is_unwritten = |o: &ImportOutcome| {
            matches!(
                o,
                ImportOutcome::Imported {
                    pictures_not_written: Some(_),
                    ..
                }
            )
        };
        self.outcomes
            .iter()
            .filter(|(_, o)| is_unwritten(o))
            .count()
    }

    /// How many imported photos have no preview yet that
    /// [`make_missing_derivatives`](crate::lifecycle::Workspace::make_missing_derivatives) makes.
    pub fn previews_to_make(&self) -> usize {
        let to_make = |o: &ImportOutcome| {
            matches!(
                o,
                ImportOutcome::Imported {
                    preview_to_make: true,
                    ..
                }
            )
        };
        self.outcomes.iter().filter(|(_, o)| to_make(o)).count()
    }

    /// Every source file the library now holds, paired with the asset that holds it: each
    /// imported file, and each file skipped as a duplicate of an asset already in the library.
    ///
    /// These are the sources a Move-mode import may delete, and only through the release gate
    /// ([`Workspace::release_move_source`](crate::lifecycle::Workspace::release_move_source)):
    /// the executor never deletes one itself. A duplicate is listed so a re-run of a Move import
    /// whose first run kept its sources can release them; the gate's read-back check still
    /// refuses any source whose bytes do not hash to that asset's signed original. A file whose copy
    /// is in the trash is not listed, because that copy goes with the trash.
    pub fn held_sources(&self) -> Vec<(PathBuf, Uuid)> {
        self.outcomes
            .iter()
            .filter_map(|(path, outcome)| match outcome {
                ImportOutcome::Imported { asset_id, .. } => Some((path.clone(), *asset_id)),
                ImportOutcome::DuplicateSkipped { existing_uuid } => Uuid::parse_str(existing_uuid)
                    .ok()
                    .map(|asset_id| (path.clone(), asset_id)),
                _ => None,
            })
            .collect()
    }

    /// How many files the library already held outside its trash, or the source held twice.
    pub fn duplicate_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| {
                matches!(
                    o,
                    ImportOutcome::DuplicateSkipped { .. } | ImportOutcome::CopySkipped { .. }
                )
            })
            .count()
    }

    /// How many files the library has only in its trash.
    pub fn in_trash_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| matches!(o, ImportOutcome::DuplicateInTrash { .. }))
            .count()
    }

    /// How many lost originals are back from a file of the source.
    pub fn put_back_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| matches!(o, ImportOutcome::OriginalPutBack { .. }))
            .count()
    }

    /// How many exporter sidecars described no file of the export.
    pub fn sidecar_without_pair_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| matches!(o, ImportOutcome::SidecarWithoutPair { .. }))
            .count()
    }

    /// How many files the run was told to leave out.
    pub fn excluded_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| matches!(o, ImportOutcome::Excluded))
            .count()
    }

    /// How many symbolic links to folders were met and not followed.
    pub fn link_not_followed_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| matches!(o, ImportOutcome::LinkNotFollowed))
            .count()
    }

    pub fn error_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| {
                matches!(
                    o,
                    ImportOutcome::CorruptUnreadable(_)
                        | ImportOutcome::ChangedSincePlan
                        | ImportOutcome::PermissionDenied(_)
                        | ImportOutcome::NotPutBack(_)
                        | ImportOutcome::OriginalLost { .. }
                )
            })
            .count()
    }

    /// How many files are probably failed copies, because they have no bytes, or only zero bytes.
    pub fn empty_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| matches!(o, ImportOutcome::Empty(why) if why.is_failed_copy()))
            .count()
    }

    /// How many files have no bytes and are no photo or video by their name.
    pub fn other_empty_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| matches!(o, ImportOutcome::Empty(EmptyFile::OtherNoBytes)))
            .count()
    }

    /// How many sidecars were left beside the empty file they belong to.
    pub fn beside_empty_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| matches!(o, ImportOutcome::Empty(why) if why.is_beside()))
            .count()
    }

    /// How many files are damaged and were left where they are.
    pub fn damaged_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| matches!(o, ImportOutcome::Damaged(DamagedFile::Itself(_))))
            .count()
    }

    /// How many sidecars were left beside the damaged file they belong to.
    pub fn beside_damaged_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| matches!(o, ImportOutcome::Damaged(DamagedFile::Beside(_))))
            .count()
    }

    /// How many files a relocating run could not take and left where they are.
    pub fn left_in_place_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| matches!(o, ImportOutcome::LeftInPlace(_)))
            .count()
    }
}
