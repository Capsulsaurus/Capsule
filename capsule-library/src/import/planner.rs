use std::cmp::Reverse;
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::hash_reader;
use capsule_core::domain::ImportMode;
use capsule_core::import::default_album::{
    DefaultAlbumContext, ResolvedAlbum, resolve_default_album,
};
use capsule_core::import::scan::{ImportCandidate, ScanNote, ScanResult};
use capsule_core::import::upload::{
    StagedStreamingConflict, UploadPolicy, ensure_streaming_compatible,
};
use thiserror::Error;

use crate::db::DatabaseDriver;
use crate::import::archive::{SourceFile, SourceStat, archive_of};
use crate::import::progress::ImportOutcome;
use crate::library::{LibraryError, available_bytes};

/// A Move import of a file inside an archive. A Move deletes each source once the server holds it,
/// and one file cannot be deleted out of an archive, nor the archive for the sake of one file.
#[derive(Debug, Error)]
#[error(
    "a file inside {} cannot be moved, only copied; run the import without --move and delete the \
     archive yourself once it is verified", .0.display()
)]
pub struct MoveFromArchive(pub PathBuf);

/// Configuration for an import run.
#[derive(Debug, Clone)]
pub struct ImportConfig {
    pub import_mode: ImportMode,
    /// Where this import should land, as the **inputs to the resolution order** rather than
    /// a raw destination id (SSoT: organization § The Default Album). The planner runs
    /// [`resolve_default_album`] over it and records the fired rule on the plan; the
    /// executor binds the library's derived de facto album (rule 3) before running the same
    /// single resolution. Default is unbound — "the user filed this nowhere".
    pub album: DefaultAlbumContext,
    /// If true, import even if a file with the same SHA-256 hash already exists.
    pub force_reimport_duplicates: bool,
    /// The per-device upload policy (staged uploads). `Full` (the
    /// default) opens every bundle session eagerly; `Staged` opens them in tier
    /// order gated by the connection class, and is **mutually exclusive** with a
    /// streaming import — the planner rejects the combination at confirmation
    /// ([`ImportActionPlan::confirm_upload_policy`]) and the streaming executor
    /// refuses it by construction.
    pub upload_policy: UploadPolicy,
}

impl Default for ImportConfig {
    fn default() -> Self {
        Self {
            import_mode: ImportMode::Copy,
            album: DefaultAlbumContext::default(),
            force_reimport_duplicates: false,
            upload_policy: UploadPolicy::Full,
        }
    }
}

/// A member file whose bytes the library already holds, and the asset that holds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldMember {
    /// The source file.
    pub path: PathBuf,
    /// The asset whose signed original has these bytes.
    pub existing_uuid: String,
}

/// Decision for a single candidate, over every one of its members (pipeline P2 and P3).
#[derive(Debug, Clone)]
pub enum ImportDecision {
    /// Import every member.
    Import,
    /// Some members are already held: import the others, and stack them with the held ones.
    ImportMissing { held: Vec<HeldMember> },
    /// Every member is already held.
    SkipDuplicate { held: Vec<HeldMember> },
    /// The primary file could not be read.
    SkipError(String),
}

impl ImportDecision {
    /// Whether any file of the candidate will be imported.
    #[must_use]
    pub fn imports(&self) -> bool {
        matches!(self, Self::Import | Self::ImportMissing { .. })
    }

    /// The members the library already holds.
    #[must_use]
    pub fn held(&self) -> &[HeldMember] {
        match self {
            Self::ImportMissing { held } | Self::SkipDuplicate { held } => held,
            Self::Import | Self::SkipError(_) => &[],
        }
    }

    /// Whether `path` is a member the library already holds.
    #[must_use]
    pub fn holds(&self, path: &Path) -> bool {
        self.held().iter().any(|h| h.path == path)
    }

    /// What this decision settles without importing anything: a duplicate for each held member,
    /// and an error for each file of a candidate whose primary could not be read.
    #[must_use]
    pub fn settled_outcomes(&self, candidate: &ImportCandidate) -> Vec<(PathBuf, ImportOutcome)> {
        match self {
            Self::Import => Vec::new(),
            Self::ImportMissing { held } | Self::SkipDuplicate { held } => held
                .iter()
                .map(|h| {
                    (
                        h.path.clone(),
                        ImportOutcome::DuplicateSkipped {
                            existing_uuid: h.existing_uuid.clone(),
                        },
                    )
                })
                .collect(),
            Self::SkipError(reason) => {
                let primary = candidate.primary_path();
                candidate
                    .source_paths
                    .iter()
                    .map(|path| {
                        let reason = if path == primary {
                            reason.clone()
                        } else {
                            format!(
                                "not imported: {}, the primary file of its stack, could not be \
                                 read",
                                primary.display()
                            )
                        };
                        (path.clone(), ImportOutcome::CorruptUnreadable(reason))
                    })
                    .collect()
            }
        }
    }
}

/// What the plan decided, counted in candidates. There is no "unsupported" bucket, by design: a file is
/// imported, already held, or could not be read. Neither its format nor whether this build has
/// a codec for it can keep it out of the library (issue #695).
#[derive(Debug, Default, Clone)]
pub struct PlanCounts {
    pub to_import: usize,
    pub duplicates: usize,
    pub errors: usize,
    /// Total bytes the plan will bring into the library: the summed on-disk size of every
    /// source file the plan will import (skips and members already held contribute nothing). This is the
    /// `total_size` the confirmation UI shows and the free-space probe compares against to set
    /// [`ImportActionPlan::streaming_recommended`]. Missing/unreadable sizes count as zero — the
    /// same file already reports as a `SkipError`, so it is not double-charged as import bytes.
    pub total_size: u64,
}

/// Output of Phase 2 (plan).
#[derive(Debug)]
pub struct ImportActionPlan {
    pub actions: Vec<(ImportCandidate, ImportDecision)>,
    pub counts: PlanCounts,
    /// The files the source read reports without importing, carried from
    /// [`ScanResult::notes`] so every executor and every plan-only report names them.
    pub notes: Vec<(PathBuf, ScanNote)>,
    /// The free-space probe's streaming recommendation, attached **at confirmation** by
    /// [`attach_streaming_recommendation`](Self::attach_streaming_recommendation) — never by the
    /// pure planner (the probe is I/O). `None` until attached; `Some(true)` means the library
    /// volume is near/over full for this plan's `total_size` and the user should confirm a
    /// [streaming import](crate::import::execute_streaming). Recording it on the plan (like the resolved
    /// destination `album_id`) keeps the planner deterministic.
    pub streaming_recommended: Option<bool>,
    /// The destination album and **which resolution rule chose it** (SSoT: organization
    /// § The Default Album), so a surprising destination is explainable after the fact.
    ///
    /// `None` when [`ImportConfig::album`] was still unbound at plan time — the library's
    /// derived de facto album (rule 3) is the workspace's to supply, and the executor binds
    /// it and runs the same [`resolve_default_album`] before writing anything. There is one
    /// resolution policy, never two.
    pub album: Option<ResolvedAlbum>,
}

impl ImportActionPlan {
    /// Per-`Import`-candidate source-byte sizes, largest first — the input to the streaming
    /// minimum-headroom check (the largest single asset must fully materialize locally). Skip
    /// decisions contribute nothing.
    pub fn import_candidate_sizes(&self) -> Vec<u64> {
        let mut sizes: Vec<u64> = self
            .actions
            .iter()
            .filter(|(_, d)| d.imports())
            .map(|(c, d)| import_size(c, d))
            .collect();
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        sizes
    }

    /// The largest single `Import` candidate's size, or `0` when nothing will be imported.
    pub fn largest_import_size(&self) -> u64 {
        self.import_candidate_sizes().into_iter().max().unwrap_or(0)
    }

    /// Attach the free-space probe's streaming recommendation **at confirmation**: probe
    /// `library_root`'s available bytes (I/O — never inside the pure planner) and set
    /// [`streaming_recommended`](Self::streaming_recommended) from the pure
    /// [`streaming_recommended`](crate::library::streaming_recommended) predicate over this
    /// plan's `total_size`. Returns the attached verdict.
    #[tracing::instrument(skip_all, fields(total_size = self.counts.total_size))]
    pub fn attach_streaming_recommendation(
        &mut self,
        library_root: &Path,
        headroom_margin: u64,
    ) -> Result<bool, LibraryError> {
        let available = available_bytes(library_root)?;
        Ok(self.set_streaming_recommendation(available, headroom_margin))
    }

    /// The pure half of [`attach_streaming_recommendation`](Self::attach_streaming_recommendation),
    /// taking an already-probed `available` so the auto-detect verdict is unit-testable without
    /// touching a real volume. Sets and returns [`streaming_recommended`](Self::streaming_recommended).
    pub fn set_streaming_recommendation(&mut self, available: u64, headroom_margin: u64) -> bool {
        let recommended = crate::library::streaming_recommended(
            self.counts.total_size,
            available,
            headroom_margin,
        );
        self.streaming_recommended = Some(recommended);
        recommended
    }

    /// **Confirmation-time upload-policy gate** (staged uploads).
    ///
    /// A [`UploadPolicy::Staged`] run and a streaming import are mutually exclusive
    /// per import (transfer upload doc): streaming exists to release local bytes
    /// quickly, staged defers exactly the T2 upload release depends on. This is the
    /// planner's single rejection point — call it at confirmation with the run's
    /// `policy` and whether a streaming import was chosen (`use_streaming`); a
    /// conflicting combination returns [`StagedStreamingConflict`] instead of ever
    /// entering the executor. Delegates to the pure [`ensure_streaming_compatible`]
    /// invariant so the rule lives in one place.
    pub fn confirm_upload_policy(
        &self,
        policy: UploadPolicy,
        use_streaming: bool,
    ) -> Result<(), StagedStreamingConflict> {
        ensure_streaming_compatible(policy, use_streaming)
    }
}

/// Phase 2 — decide what to do with each candidate from the scan.
///
/// The candidates run in the order [`import_priority`] gives, whatever order the scan listed them
/// in. A Move of anything inside an archive is refused whole ([`MoveFromArchive`]).
/// SHA-256-hashes every member of each candidate and checks the DB for duplicates. Returns an `ImportActionPlan` with per-candidate decisions.
pub fn plan(
    scan: &ScanResult,
    db: &DatabaseDriver,
    config: &ImportConfig,
) -> Result<ImportActionPlan, Box<dyn std::error::Error + Send + Sync>> {
    if config.import_mode == ImportMode::Move
        && let Some(archive) = scan
            .candidates
            .iter()
            .flat_map(|c| &c.source_paths)
            .find_map(|p| archive_of(p))
    {
        return Err(Box::new(MoveFromArchive(archive.to_path_buf())));
    }

    // Resolve the destination album before hashing anything, so a surprising destination is
    // explainable from the plan alone. An unbound context is not an error here: the executor
    // binds the library's derived de facto album and runs the same resolution.
    let album = resolve_default_album(&config.album).ok();

    let mut actions = Vec::new();
    let mut counts = PlanCounts::default();

    let mut ordered: Vec<&ImportCandidate> = scan.candidates.iter().collect();
    ordered.sort_by_cached_key(|c| import_priority(c));

    for candidate in ordered {
        let decision = decide(candidate, db, config)?;
        match &decision {
            ImportDecision::Import | ImportDecision::ImportMissing { .. } => {
                counts.to_import += 1;
                // total_size accumulates only what will actually be imported.
                counts.total_size = counts
                    .total_size
                    .saturating_add(import_size(candidate, &decision));
            }
            ImportDecision::SkipDuplicate { .. } => counts.duplicates += 1,
            ImportDecision::SkipError(_) => counts.errors += 1,
        }
        actions.push((candidate.clone(), decision));
    }

    Ok(ImportActionPlan {
        actions,
        counts,
        notes: scan.notes.clone(),
        streaming_recommended: None,
        album,
    })
}

/// Where a candidate stands in the run (pipeline O2): the most recently modified first, then the
/// one in the shallower directory, then the smaller, by its primary file. The path settles a tie,
/// so the order is the same on every run. A file whose metadata cannot be read counts as the
/// oldest, so it never holds up one that can.
fn import_priority(
    candidate: &ImportCandidate,
) -> (Reverse<Option<std::time::SystemTime>>, usize, u64, PathBuf) {
    let primary = candidate.primary_path();
    let stat = SourceStat::of(primary).ok();
    (
        Reverse(stat.and_then(|s| s.modified)),
        primary.components().count(),
        stat.map_or(u64::MAX, |s| s.len),
        primary.clone(),
    )
}

/// The summed on-disk size of every file of `candidate` that `decision` imports. A file whose metadata cannot be
/// read counts as zero — an unreadable file is already surfaced as a `SkipError`, so it never
/// inflates the import byte total. Shared with the [streaming executor](crate::import::streaming),
/// which names the largest candidate for the minimum-headroom error.
pub(crate) fn import_size(candidate: &ImportCandidate, decision: &ImportDecision) -> u64 {
    candidate
        .source_paths
        .iter()
        .filter(|p| !decision.holds(p))
        .map(|p| SourceStat::of(p).map_or(0, |s| s.len))
        .sum()
}

/// Decide one candidate by comparing every member's bytes with what the library holds, so a new
/// file is never skipped because the file beside it is known.
///
/// A primary that cannot be read fails the candidate. Any other unreadable member counts as not
/// held: the executor then reports that file's own failure and imports the rest.
fn decide(
    candidate: &ImportCandidate,
    db: &DatabaseDriver,
    config: &ImportConfig,
) -> Result<ImportDecision, Box<dyn std::error::Error + Send + Sync>> {
    let primary_path = candidate.primary_path();
    let mut held = Vec::new();
    for path in &candidate.source_paths {
        match hash_file(path) {
            Ok(hash) => {
                if !config.force_reimport_duplicates
                    && let Some(existing) = db.find_by_hash(&hash)?
                {
                    held.push(HeldMember {
                        path: path.clone(),
                        existing_uuid: existing.uuid,
                    });
                }
            }
            Err(e) if path == primary_path => {
                return Ok(ImportDecision::SkipError(format!(
                    "failed to hash {}: {e}",
                    path.display()
                )));
            }
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "import plan: a stack member could not be hashed; its import will report it"
                );
            }
        }
    }

    Ok(if held.is_empty() {
        ImportDecision::Import
    } else if held.len() == candidate.source_paths.len() {
        ImportDecision::SkipDuplicate { held }
    } else {
        tracing::debug!(
            primary = %primary_path.display(),
            members = candidate.source_paths.len(),
            held = held.len(),
            "import plan: the library holds part of this candidate"
        );
        ImportDecision::ImportMissing { held }
    })
}

fn hash_file(path: &Path) -> Result<String, std::io::Error> {
    Ok(hash_reader(SourceFile::open(path)?)?.to_hex())
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests;
