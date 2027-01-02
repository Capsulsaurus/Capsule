use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::domain::{ImportMode, MemberRole};
use capsule_core::import::default_album::{
    DefaultAlbumContext, ResolvedAlbum, resolve_default_album,
};
use capsule_core::import::scan::{ImportCandidate, ScanNote, ScanResult, SourceRoot};
use capsule_core::import::upload::{
    StagedStreamingConflict, UploadPolicy, ensure_streaming_compatible,
};
use capsule_core::sidecar::{CullFlag, clean_file_name};
use thiserror::Error;
use uuid::Uuid;

use crate::db::DatabaseDriver;
use crate::import::archive::{SourceFile, SourceStat, archive_of};
use crate::import::empty::{hash_and_watch, without_unfit};
use crate::import::enrichment::SourceMetadataIndex;
use crate::import::folders::FolderAlbums;
use crate::import::progress::ImportOutcome;
use crate::import::record::{KnownSources, SeenSource};
use crate::import::rejoin::Rejoined;
use crate::import::relocate::{LeftInPlace, Volume, volume_for};
use crate::import::roots::{SourceGone, gone, unless_gone};
use crate::import::scanner::passed_over_files;
use crate::import::sources::shares_copies;
use crate::import::suspects::{Looked, Looks, Suspect, look_at};
use crate::library::{LibraryError, available_bytes};
use crate::lifecycle::Previews;
use crate::lifecycle::ahead::{Allowance, Limits, ahead};
use crate::progress::{Amount, Phase, Progress};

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
    /// The albums of the folders right below the sources, when the user asked for them. A file in
    /// one of those folders goes into its album, and `album` takes the rest.
    pub folders: Option<FolderAlbums>,
    /// The culling flag of every asset the run makes. It is written with the asset, so a run that
    /// is cut off leaves none without it. An asset the library already holds is not changed.
    pub cull: CullFlag,
    /// If true, import even if a file with the same SHA-256 hash already exists.
    pub force_reimport_duplicates: bool,
    /// The per-device upload policy (staged uploads). `Full` (the
    /// default) opens every bundle session eagerly; `Staged` opens them in tier
    /// order gated by the connection class, and is **mutually exclusive** with a
    /// streaming import — the planner rejects the combination at confirmation
    /// ([`ImportActionPlan::confirm_upload_policy`]) and the streaming executor
    /// refuses it by construction.
    pub upload_policy: UploadPolicy,
    /// Files whose hash is taken from the [record](crate::import::ImportRecords) of an earlier run
    /// instead of being read, while their size and modification time are the same. Empty by default,
    /// because bytes that changed while both stayed the same would be reported as held.
    pub known: KnownSources,
    /// Whether the run makes each preview with the thumbnail, or leaves it for
    /// [`Workspace::make_missing_derivatives`](crate::lifecycle::Workspace::make_missing_derivatives).
    /// A streaming import makes them whatever this says, because its originals leave the device.
    pub previews: Previews,
    /// Whether a photo or video that is damaged is imported like any other. Without it, one stays
    /// where it is.
    pub include_damaged: bool,
    /// Is told how far the run is, or the reading for a dry run.
    pub progress: Progress,
}

impl Default for ImportConfig {
    fn default() -> Self {
        Self {
            import_mode: ImportMode::Copy,
            album: DefaultAlbumContext::default(),
            folders: None,
            cull: CullFlag::Neutral,
            force_reimport_duplicates: false,
            upload_policy: UploadPolicy::Full,
            known: KnownSources::default(),
            previews: Previews::Now,
            include_damaged: false,
            progress: Progress::default(),
        }
    }
}

/// A member file that is not to be imported, and what has its bytes instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldMember {
    /// The source file.
    pub path: PathBuf,
    /// What has these bytes.
    pub by: Holder,
}

/// What has the bytes of a [`HeldMember`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holder {
    /// The asset with this id, whose signed original has them.
    Asset(String),
    /// A file this same plan imports earlier. The asset is not known until that import has run,
    /// and if it fails, this member is imported in its place.
    EarlierFile {
        /// The earlier file.
        path: PathBuf,
        /// The hash of the bytes both had when the plan was made.
        hash: Hash32,
    },
}

/// Decision for a single candidate, over every one of its members (pipeline P2 and P3).
#[derive(Debug, Clone)]
pub enum ImportDecision {
    /// No file of it has been read, so nothing says yet what the library holds. The import decides
    /// when it comes to it.
    Undecided,
    /// Import every member.
    Import,
    /// Some members are already held, by the library or by an earlier file of the plan: import
    /// the others, and stack them with the held ones.
    ImportMissing { held: Vec<HeldMember> },
    /// Every member is already held, by the library or by an earlier file of the plan.
    SkipDuplicate { held: Vec<HeldMember> },
    /// The primary file could not be read.
    SkipError(String),
}

impl ImportDecision {
    /// Whether the plan imports any file of the candidate, as far as it knows.
    #[must_use]
    pub fn imports(&self) -> bool {
        matches!(
            self,
            Self::Undecided | Self::Import | Self::ImportMissing { .. }
        )
    }

    /// The members that are already held.
    #[must_use]
    pub fn held(&self) -> &[HeldMember] {
        match self {
            Self::ImportMissing { held } | Self::SkipDuplicate { held } => held,
            Self::Undecided | Self::Import | Self::SkipError(_) => &[],
        }
    }

    /// What has the bytes of the member `path`, when it is already held.
    #[must_use]
    pub fn holder(&self, path: &Path) -> Option<&Holder> {
        self.held().iter().find(|h| h.path == path).map(|h| &h.by)
    }

    /// Whether `path` is a member that is already held.
    #[must_use]
    pub fn holds(&self, path: &Path) -> bool {
        self.holder(path).is_some()
    }

    /// Whether what becomes of a member depends on how the import of an earlier file ends.
    #[must_use]
    pub fn awaits_earlier_file(&self) -> bool {
        self.held()
            .iter()
            .any(|h| matches!(h.by, Holder::EarlierFile { .. }))
    }

    /// What this decision settles without importing anything: a duplicate for each member the
    /// library holds, and an error for each file of a candidate whose primary could not be read.
    /// A copy of an earlier file of the plan is not settled until that file's import has run, so
    /// it is not here: the executor reports it.
    #[must_use]
    pub fn settled_outcomes(&self, candidate: &ImportCandidate) -> Vec<(PathBuf, ImportOutcome)> {
        match self {
            Self::Undecided | Self::Import => Vec::new(),
            Self::ImportMissing { held } | Self::SkipDuplicate { held } => held
                .iter()
                .filter_map(|h| match &h.by {
                    Holder::Asset(existing_uuid) => Some((
                        h.path.clone(),
                        ImportOutcome::DuplicateSkipped {
                            existing_uuid: existing_uuid.clone(),
                        },
                    )),
                    Holder::EarlierFile { .. } => None,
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

/// What was decided, counted in candidates. In a plan whose files were not read, `to_import` is every
/// candidate and `total_size` an estimate. The run counts again as it decides, in
/// [`ImportExecutionSummary::decided`](crate::import::ImportExecutionSummary::decided). There is no
/// "unsupported" bucket, by design: a file is imported, already held (by the library, or by an
/// earlier file of the plan), or could not be read. Neither its format nor whether this build has a
/// codec for it can keep it out of the library (issue #695).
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
    /// Where the files were not read, a file counts unless an original in the library has its size.
    pub total_size: u64,
    /// The photos to import that the library had and of which nothing is left, so that they come in as
    /// new ones. After a run, those of them that are in the library again.
    pub lost_before: usize,
}

/// Output of Phase 2 (plan).
#[derive(Debug, Clone)]
pub struct ImportActionPlan {
    pub actions: Vec<(ImportCandidate, ImportDecision)>,
    pub counts: PlanCounts,
    /// The files the source read reports without importing, carried from
    /// [`ScanResult::notes`] so every executor and every plan-only report names them.
    pub notes: Vec<(PathBuf, ScanNote)>,
    /// The files that were found to be empty or damaged, which are not imported. Only a plan that read the files
    /// ([`plan_by_reading`]) knows of any, and its `actions` have them no more. An import finds the
    /// others as it reads them.
    pub unfit: Vec<(PathBuf, ImportOutcome)>,
    /// The photos and videos that are not plainly sound, by path, but for the copies of a file of the
    /// plan. Only a plan that read the files ([`plan_by_reading`]) knows of any.
    pub suspects: BTreeMap<PathBuf, Suspect>,
    /// The files whose photo the library knows and whose original it lost or has in its trash, and
    /// what becomes of them. Only [`look_at_held`](Self::look_at_held) finds any.
    pub lost: HashMap<PathBuf, ImportOutcome>,
    /// What was told of each file that such a plan read, for [`KnownSources::read_by`].
    pub looked: HashMap<PathBuf, Looked>,
    /// What the plan saw of each file it looked at, for the record of the run.
    pub seen: HashMap<PathBuf, SeenSource>,
    /// The sources the files are in, from [`ScanResult::roots`], for a run to stop when one goes
    /// away.
    pub roots: Vec<SourceRoot>,
    /// The files that a run reports and does not import, from [`ScanResult::unread`].
    pub unread: BTreeMap<PathBuf, String>,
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

impl PlanCounts {
    /// Count `decision` over a candidate whose files to import have `size` bytes.
    pub(crate) fn add(&mut self, decision: &ImportDecision, size: u64) {
        if decision.imports() {
            self.to_import += 1;
            self.total_size = self.total_size.saturating_add(size);
        } else if matches!(decision, ImportDecision::SkipError(_)) {
            self.errors += 1;
        } else {
            self.duplicates += 1;
        }
    }
}

/// The primary file of a candidate, and files of it with their sizes.
type SureFiles<'a> = (&'a Path, Vec<(&'a Path, u64)>);

impl ImportActionPlan {
    /// What the plan saw of `path`.
    pub(crate) fn seen(&self, path: &Path) -> SeenSource {
        self.seen.get(path).copied().unwrap_or_default()
    }

    /// How many bytes of each candidate are sure to be imported, if they can be read, in the order of
    /// the plan. Bytes of a size that no asset has are not in the library, and of several files of
    /// one size the first is not a copy of another. `held` are the sizes of the assets, or `None`
    /// where every file is imported whatever the library holds.
    pub(crate) fn sure_sizes(&self, held: Option<&HashSet<u64>>) -> Vec<(&Path, u64)> {
        let files = self.sure_files(held).into_iter();
        files
            .map(|(primary, files)| (primary, files.iter().map(|(_, len)| len).sum()))
            .collect()
    }

    /// The files behind [`Self::sure_sizes`]: for each candidate its primary file, and those of its
    /// files that are sure to be imported, with their sizes.
    pub(crate) fn sure_files(&self, held: Option<&HashSet<u64>>) -> Vec<SureFiles<'_>> {
        let mut met = HashSet::new();
        let importing = self.actions.iter().filter(|(_, d)| d.imports());
        importing
            .map(|(candidate, decision)| {
                let paths = candidate.source_paths.iter();
                let files = paths
                    .filter(|path| !decision.holds(path))
                    .filter_map(|path| Some((path.as_path(), self.seen(path).stat?.len)))
                    .filter(|(_, len)| {
                        held.is_none_or(|held| !held.contains(len) && met.insert(*len))
                    });
                (candidate.primary_path().as_path(), files.collect())
            })
            .collect()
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

/// Phase 2 — put the candidates of the scan in the order they are imported in, without reading a file.
///
/// The order is that of `import_priority`, whatever order the scan listed them in. A Move of
/// anything inside an archive is refused whole ([`MoveFromArchive`]). Which files the library holds
/// already is known once their bytes are, so each decision is
/// [`Undecided`](ImportDecision::Undecided) and the import makes it, from the copy it makes of the
/// file. [`plan_by_reading`] makes them now. A source that goes away meanwhile ends the plan with
/// [`SourceGone`].
pub fn plan(
    scan: &ScanResult,
    db: &DatabaseDriver,
    config: &ImportConfig,
) -> Result<ImportActionPlan, Box<dyn std::error::Error + Send + Sync>> {
    let mut plan = in_order(scan, config)?;
    let held = if config.force_reimport_duplicates {
        HashSet::new()
    } else {
        db.original_sizes()?
    };
    for (candidate, decision) in &plan.actions {
        let sizes = candidate.source_paths.iter().filter_map(|path| {
            let len = plan.seen.get(path)?.stat?.len;
            (!held.contains(&len)).then_some(len)
        });
        plan.counts.add(decision, sizes.sum());
    }
    Ok(plan)
}

/// [`plan`], with every decision made now: it reads and hashes every file, which for a large source
/// takes as long as reading it from its disk. It reads them on all cores and decides in the order of the
/// plan, so the plan is the same for any number of them. This is for a dry run. An import decides again, from the bytes it
/// copies. `source` is what the adapter that read the source says of its files.
pub fn plan_by_reading(
    scan: &ScanResult,
    db: &DatabaseDriver,
    config: &ImportConfig,
    source: &SourceMetadataIndex,
) -> Result<ImportActionPlan, Box<dyn std::error::Error + Send + Sync>> {
    plan_by_reading_while(scan, db, config, source, |_| true)
}

/// [`plan_by_reading`] for an import that relocates into the library at `root`. A file that it would
/// leave where it is is not read and counts as one that is not imported.
///
/// # Errors
///
/// Those of [`plan_by_reading`], and [`CannotRelocate`](crate::import::CannotRelocate).
pub fn plan_relocation(
    scan: &ScanResult,
    db: &DatabaseDriver,
    config: &ImportConfig,
    source: &SourceMetadataIndex,
    root: &Path,
) -> Result<ImportActionPlan, Box<dyn std::error::Error + Send + Sync>> {
    let plan = in_order(scan, config)?;
    let volume = volume_for(&plan, source, root)?;
    let limits = Limits::default();
    read_plan(plan, db, config, source, Some(&volume), limits, |_| true)
}

/// The caller of [`plan_by_reading_while`] ended it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the reading of the sources was stopped")]
pub struct ReadingStopped;

/// How far [`plan_by_reading_while`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadSoFar {
    /// The files that were read, or could not be.
    pub files: u64,
    /// All there are to read.
    pub total_files: u64,
    /// The size of those that were read.
    pub bytes: u64,
    /// The size of all.
    pub total_bytes: u64,
}

/// [`plan_by_reading`] for someone who waits for it. `go_on` is told how far it is before each
/// candidate, again and again while it waits for a file, and at the end. It ends it by answering false:
/// the error is [`ReadingStopped`] then.
pub fn plan_by_reading_while(
    scan: &ScanResult,
    db: &DatabaseDriver,
    config: &ImportConfig,
    source: &SourceMetadataIndex,
    go_on: impl FnMut(ReadSoFar) -> bool,
) -> Result<ImportActionPlan, Box<dyn std::error::Error + Send + Sync>> {
    let plan = in_order(scan, config)?;
    read_plan(plan, db, config, source, None, Limits::default(), go_on)
}

/// How long the plan waits for a file before it asks again whether to go on.
const PATIENCE: Duration = Duration::from_millis(100);

/// A file of the plan, to be looked at.
struct Job<'p> {
    path: &'p Path,
    /// Whether it is read although an earlier run recorded its hash, because the library does not hold
    /// its bytes.
    is_wanted: bool,
}

/// What looking at a [`Job`] gave.
struct Look {
    /// From before its bytes were read, so that a change after it shows.
    stat: Option<SourceStat>,
    /// What was told of it, or why it stays where it is.
    found: Result<io::Result<Looked>, LeftInPlace>,
}

/// Looks at the files of a plan, on any thread.
struct Looking<'a> {
    config: &'a ImportConfig,
    volume: Option<&'a Volume>,
    /// The files that the scan could not read what would be signed of, with the reason.
    unread: BTreeMap<PathBuf, String>,
}

impl Looking<'_> {
    /// Look at `job`, and read it whole unless what is known of it is enough. `None` if the run is over.
    fn at(&self, job: &Job<'_>, allowance: &dyn Allowance) -> Option<Look> {
        let path = job.path;
        let stat = SourceStat::of(path).ok();
        // As in the import, one that stays is not read, so that no other is a copy of it.
        if let Some(reason) = self.volume.and_then(|volume| volume.leaves(path)) {
            let found = Err(reason);
            return Some(Look { stat, found });
        }
        let known = self.config.known.looked_at(path, stat);
        let found = if let Some(known) = known.filter(|known| !(known.is_recorded && job.is_wanted))
        {
            tracing::debug!(path = %path.display(), "import plan: unchanged since an earlier run; not read");
            Ok(known.clone())
        } else if let Some(reason) = self.unread.get(path) {
            Err(io::Error::other(reason.clone()))
        } else {
            look_at(path, allowance, &self.config.progress)?
        };
        let found = Ok(found);
        Some(Look { stat, found })
    }
}

/// Make every decision of `plan`, which has none yet, for an import that relocates on `volume` if
/// that is given. The files are read ahead within `limits`, and this thread decides in the order of the
/// plan.
fn read_plan(
    mut plan: ImportActionPlan,
    db: &DatabaseDriver,
    config: &ImportConfig,
    source: &SourceMetadataIndex,
    volume: Option<&Volume>,
    limits: Limits,
    mut go_on: impl FnMut(ReadSoFar) -> bool,
) -> Result<ImportActionPlan, Box<dyn std::error::Error + Send + Sync>> {
    let size = |stat: Option<SourceStat>| stat.map_or(0, |stat| stat.len);
    let members = plan.actions.iter().flat_map(|(c, _)| &c.members);
    let mut far = ReadSoFar::default();
    for (path, _) in members {
        far.total_files += 1;
        far.total_bytes += size(plan.seen(path).stat);
    }
    config.progress.begin(
        Phase::Checking,
        Some(Amount {
            files: far.total_files,
            bytes: far.total_bytes,
        }),
    );
    let mut decider = Decider::new(config, source);
    let mut looks = Looks::default();
    let mut decided = Vec::with_capacity(plan.actions.len());
    let waiting = if shares_copies(config) {
        waiting_bytes(&plan, volume)?
    } else {
        HashMap::new()
    };
    let actions = std::mem::take(&mut plan.actions);
    let mut jobs = Vec::new();
    for (path, _) in actions.iter().flat_map(|(c, _)| &c.members) {
        // As in the import, only one whose bytes the library holds is not read. Any other would be
        // imported, and the record does not say whether it is damaged or was checked.
        let known = config.known.looked_at(path, plan.seen(path).stat);
        let is_wanted = match known.filter(|known| known.is_recorded) {
            Some(known) => {
                if !go_on(far) {
                    return Err(Box::new(ReadingStopped));
                }
                !decider.is_held(known.hash, db)?
            }
            // Should it be as it was recorded after all.
            None => true,
        };
        jobs.push(Job { path, is_wanted });
    }
    let looking = Looking {
        config,
        volume,
        unread: plan.unread.clone(),
    };
    let look = |job: &Job<'_>, allowance: &dyn Allowance| looking.at(job, allowance);
    ahead(
        &jobs,
        limits,
        look,
        |mut results| -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            let mut next = 0;
            for (candidate, _) in &actions {
                if !go_on(far) {
                    return Err(Box::new(ReadingStopped));
                }
                let mut files = Vec::new();
                for (path, role) in &candidate.members {
                    config.progress.at(path);
                    let job = next;
                    next += 1;
                    while !results.is_ready(job, PATIENCE) {
                        if !go_on(far) {
                            return Err(Box::new(ReadingStopped));
                        }
                    }
                    // A job that panicked is done again, with nothing beside it.
                    let Look { stat, found } = results.take(job).flatten().unwrap_or_else(|| {
                        looking
                            .at(&jobs[job], &())
                            .expect("a file that need not wait is not given up")
                    });
                    let bytes = size(plan.seen(path).stat);
                    far.files += 1;
                    far.bytes += bytes;
                    config.progress.finished([path], 1, bytes);
                    let hash = match found {
                        Ok(hash) => hash,
                        Err(reason) => {
                            plan.seen.insert(
                                path.clone(),
                                SeenSource {
                                    stat,
                                    ..SeenSource::default()
                                },
                            );
                            files.push((plan.seen(path), Err(reason.to_string())));
                            continue;
                        }
                    };
                    if let Err(error) = &hash {
                        gone(&plan.roots, path, error).map_or(Ok(()), Err)?;
                    }
                    // As in the import, a copy of a file that waits does too.
                    let of = hash
                        .as_ref()
                        .ok()
                        .and_then(|found| waiting.get(&found.hash));
                    let of = of.filter(|_| *role != MemberRole::Sidecar);
                    let hash = if let (Some(of), Ok(found)) = (of, &hash)
                        && db.find_by_hash(&found.hash.to_hex())?.is_none()
                    {
                        plan.unread.insert(path.clone(), of.clone());
                        Err(io::Error::other(of.clone()))
                    } else {
                        hash
                    };
                    let read = SeenSource {
                        stat,
                        hash: hash.as_ref().ok().map(|found| found.hash),
                        only_zeros: hash.as_ref().is_ok_and(|found| found.only_zeros),
                        damage: match hash.as_ref().ok().and_then(Looked::damage) {
                            Some(damage) if !config.include_damaged => {
                                let read = hash.as_ref().ok().map(|found| found.hash);
                                let held =
                                    read.map(|hash| decider.is_held(hash, db)).transpose()?;
                                (held != Some(true)).then_some(damage)
                            }
                            _ => None,
                        },
                    };
                    if let Ok(found) = &hash {
                        looks.add(path, stat, found);
                        plan.looked.insert(path.clone(), found.clone());
                    }
                    plan.seen.insert(path.clone(), read);
                    files.push((
                        read,
                        hash.map(|found| found.hash).map_err(|e| e.to_string()),
                    ));
                }
                let filled = without_unfit(candidate, files, |(seen, _)| Some(*seen), |_| false);
                plan.unfit.extend(filled.unfit);
                let Some(candidate) = filled.candidate else {
                    continue;
                };
                let hashes: Vec<_> = filled.files.into_iter().map(|(_, hash)| hash).collect();
                let decision = decider.decide(&candidate, &hashes, db)?;
                let size = import_size(&candidate, &decision, &plan.seen);
                plan.counts.add(&decision, size);
                decided.push((candidate.into_owned(), decision));
            }
            Ok(())
        },
    )?;
    plan.actions = decided;
    plan.suspects = looks.of_plan(&plan, db)?;
    if !go_on(far) {
        return Err(Box::new(ReadingStopped));
    }
    Ok(plan)
}

/// The bytes of the files of `plan` that wait and may have a copy in it, with the reason for the copy.
fn waiting_bytes(
    plan: &ImportActionPlan,
    volume: Option<&Volume>,
) -> Result<HashMap<Hash32, String>, SourceGone> {
    let mut of_size: HashMap<u64, usize> = HashMap::new();
    let members = || plan.actions.iter().flat_map(|(c, _)| &c.members);
    let size = |path: &Path| plan.seen(path).stat.map(|stat| stat.len);
    for (path, _) in members() {
        if let Some(size) = size(path) {
            *of_size.entry(size).or_default() += 1;
        }
    }
    let mut waiting = HashMap::new();
    for (path, role) in members() {
        let Some(reason) = plan.unread.get(path) else {
            continue;
        };
        // One that stays does not wait.
        let stays = volume.is_some_and(|volume| volume.leaves(path).is_some());
        if stays || size(path).is_none_or(|size| of_size[&size] < 2) {
            continue;
        }
        let read = SourceFile::open(path).and_then(hash_and_watch);
        if let Ok((hash, _)) = unless_gone(&plan.roots, path, read)?
            && identifies_photo(*role, &hash)
        {
            waiting.insert(hash, waits_as_copy(path, reason));
        }
    }
    Ok(waiting)
}

/// Why a copy of the file at `path`, which waits for the `reason`, waits too.
pub(crate) fn waits_as_copy(path: &Path, reason: &str) -> String {
    format!("it is a copy of {}, which waits: {reason}", path.display())
}

/// The candidates in the order of the run, none decided and none counted.
fn in_order(
    scan: &ScanResult,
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

    // Resolve the destination album first, so a surprising destination is
    // explainable from the plan alone. An unbound context is not an error here: the executor
    // binds the library's derived de facto album and runs the same resolution.
    let album = resolve_default_album(&config.album).ok();

    let mut notes = scan.notes.clone();
    if config.import_mode == ImportMode::Relocate {
        // Whoever looks at what is left of the source has to find every file of it in the report.
        let mut all = passed_over_files(scan);
        all.extend(notes);
        notes = all.into_iter().collect();
    }

    let members = scan.candidates.iter().flat_map(|c| &c.source_paths);
    let mut seen = HashMap::new();
    for path in members.chain(notes.iter().map(|(path, _)| path)) {
        let stat = SourceStat::of(path);
        if let Err(error) = &stat {
            // A source that went away would fail each file for itself, after a wait for each.
            gone(&scan.roots, path, error).map_or(Ok(()), Err)?;
        }
        let stat = stat.ok();
        seen.insert(
            path.clone(),
            SeenSource {
                stat,
                ..SeenSource::default()
            },
        );
    }
    let candidates: Vec<&ImportCandidate> = scan.candidates.iter().collect();
    let order = import_order(&candidates, &seen, config.folders.as_ref());
    let actions = order
        .into_iter()
        .map(|at| (candidates[at].clone(), ImportDecision::Undecided));

    Ok(ImportActionPlan {
        actions: actions.collect(),
        counts: PlanCounts::default(),
        notes,
        lost: HashMap::new(),
        unfit: Vec::new(),
        suspects: BTreeMap::new(),
        looked: HashMap::new(),
        seen,
        roots: scan.roots.clone(),
        unread: scan.unread.clone(),
        streaming_recommended: None,
        album,
    })
}

/// The order of the run (pipeline O2), as places in `candidates`: by [`import_priority`], except that
/// a candidate with fewer photo files comes after each with more that may hold the same file and goes
/// into another album of `folders`. Else a newer copy of a JPEG in another folder would take it away
/// from its RAW, because a stack is in one album.
///
/// No file is open yet, so any file of the same size may be the same one. The number of files says
/// which candidate is the group because an import groups no bursts: a folder of copies is no group.
pub(crate) fn import_order(
    candidates: &[&ImportCandidate],
    seen: &HashMap<PathBuf, SeenSource>,
    folders: Option<&FolderAlbums>,
) -> Vec<usize> {
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by_cached_key(|at| import_priority(candidates[*at], seen));
    let Some(folders) = folders else {
        return order;
    };
    let mut places: Vec<Place<'_>> = order
        .into_iter()
        .enumerate()
        .map(|(rank, at)| {
            let (photos, sizes) = photo_files(candidates[at], seen);
            Place {
                at,
                rank,
                after: rank,
                photos,
                sizes,
                album: folders.of(candidates[at]).map(|(_, album)| &*album.name),
            }
        })
        .collect();
    places.sort_by_key(|place| (Reverse(place.photos), place.rank));
    // For each size the last of the larger candidates with such a file, and the last of those that go
    // into another album than that one.
    let mut larger: HashMap<u64, [Option<Last<'_>>; 2]> = HashMap::new();
    for alike in places.chunk_by_mut(|a, b| a.photos == b.photos) {
        for place in alike.iter_mut() {
            let last = place.sizes.iter().filter_map(|size| larger.get(size));
            let others = last.flatten().flatten();
            let others = others.filter(|(_, album)| *album != place.album);
            let after = others.map(|(after, _)| *after).max();
            place.after = place.rank.max(after.unwrap_or_default());
        }
        // Not before all of this number of files are placed, or they would wait for each other.
        for place in alike.iter() {
            for size in &place.sizes {
                note_last(larger.entry(*size).or_default(), (place.after, place.album));
            }
        }
    }
    places.sort_by_key(|place| (place.after, Reverse(place.photos), place.rank));
    places.into_iter().map(|place| place.at).collect()
}

/// One candidate while [`import_order`] places it.
struct Place<'a> {
    at: usize,
    /// Where it stands by its priority alone.
    rank: usize,
    /// The rank that it does not come before.
    after: usize,
    photos: usize,
    sizes: Vec<u64>,
    album: Option<&'a str>,
}

/// The rank a candidate does not come before, and its album.
type Last<'a> = (usize, Option<&'a str>);

/// Keep in `last` the later of its two and `new`, each of another album.
fn note_last<'a>(last: &mut [Option<Last<'a>>; 2], new: Last<'a>) {
    let mut all: Vec<Last<'a>> = last.iter().flatten().copied().chain([new]).collect();
    all.sort_by_key(|(after, _)| Reverse(*after));
    let first = all[0];
    *last = [
        Some(first),
        all.into_iter().find(|(_, album)| *album != first.1),
    ];
}

/// How many files of `candidate` are photos or videos with bytes, and the sizes of those. One that
/// an earlier run relocated is no longer there and is not in `seen`: it counts, without a size.
fn photo_files(
    candidate: &ImportCandidate,
    seen: &HashMap<PathBuf, SeenSource>,
) -> (usize, Vec<u64>) {
    let mut count = 0;
    let mut sizes = Vec::new();
    let members = candidate.members.iter();
    for (path, _) in members.filter(|(_, role)| *role != MemberRole::Sidecar) {
        match seen.get(path).map(|seen| seen.stat) {
            None => count += 1,
            Some(Some(stat)) if stat.len > 0 => {
                count += 1;
                sizes.push(stat.len);
            }
            Some(_) => {}
        }
    }
    (count, sizes)
}

/// Where a candidate stands in the run by itself (pipeline O2): the most recently modified first, then
/// the one in the shallower directory, then the smaller, by its primary file, or by the first that is
/// there where an earlier run relocated that one. The path settles a tie, so the order is the same on
/// every run. A file whose metadata cannot be read counts as the oldest, so it never holds up one that
/// can.
fn import_priority(
    candidate: &ImportCandidate,
    seen: &HashMap<PathBuf, SeenSource>,
) -> (Reverse<Option<std::time::SystemTime>>, usize, u64, PathBuf) {
    let there = candidate.members.iter().map(|(path, _)| path);
    let primary = std::iter::once(candidate.primary_path())
        .chain(there)
        .find(|path| seen.contains_key(*path))
        .unwrap_or_else(|| candidate.primary_path());
    let stat = seen.get(primary).and_then(|seen| seen.stat);
    (
        Reverse(stat.and_then(|s| s.modified)),
        primary.components().count(),
        stat.map_or(u64::MAX, |s| s.len),
        primary.clone(),
    )
}

/// The summed on-disk size of every file of `candidate` that `decision` imports. A file whose metadata cannot be
/// read counts as zero — an unreadable file is already surfaced as a `SkipError`, so it never
/// inflates the import byte total.
pub(crate) fn import_size(
    candidate: &ImportCandidate,
    decision: &ImportDecision,
    seen: &HashMap<PathBuf, SeenSource>,
) -> u64 {
    candidate
        .source_paths
        .iter()
        .filter(|p| !decision.holds(p))
        .filter_map(|p| Some(seen.get(p)?.stat?.len))
        .sum()
}

/// The files the plan imports, by the hash of their bytes and, for a file whose bytes do not say
/// which photo it is of, by the hash of each file beside it that does ([`copy_keys`]).
type PlannedFiles = HashMap<CopyKey, PathBuf>;

/// What a copy of a file is known by: its bytes, and for a file whose bytes do not say which photo it
/// is of, those of that photo.
pub(crate) type CopyKey = (Hash32, Option<Hash32>);

/// The asset that holds the sidecar with the bytes of `hash` that stands beside one of `photos`.
///
/// Editors write the same bytes for many photos, so an asset counts only when it is attached to one
/// of these, or to nothing: a file that was imported before its photo, which the executor then
/// attaches. That one must have the name of `path` too, since the photo would lose the name
/// otherwise. `claimed` are those the plan has already given to a photo, with its files, and `made`
/// the assets of this run.
fn held_sidecar(
    db: &DatabaseDriver,
    path: &Path,
    hash: &Hash32,
    photos: &[Hash32],
    claimed: &mut HashMap<String, Vec<String>>,
    made: &HashSet<String>,
) -> Result<Option<String>, rusqlite::Error> {
    let mut same = db.attachments_by_hash(&hash.to_hex())?;
    same.retain(|file| !made.contains(&file.uuid));
    let photos: Vec<String> = photos.iter().map(Hash32::to_hex).collect();
    let is_of = |photo: &Option<String>| photo.as_ref().is_some_and(|hash| photos.contains(hash));
    // A photo that was moved to another album left its files in the trash, and has them there too.
    let own = same.iter().filter(|file| is_of(&file.photo_hash));
    if let Some(own) = own.min_by_key(|file| file.is_deleted) {
        return Ok(Some(own.uuid.clone()));
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let name = clean_file_name(&name).map(|name| name.to_lowercase());
    let is_named = |held: &Option<String>| {
        name.is_some() && held.as_ref().map(|held| held.to_lowercase()) == name
    };
    let free = same.iter().find(|file| {
        let taken = claimed.get(&file.uuid);
        file.attached_to.is_none()
            && !file.is_deleted
            && is_named(&file.file_name)
            && taken.is_none_or(|by| by.iter().any(|photo| photos.contains(photo)))
    });
    let free = free.map(|file| file.uuid.clone());
    if let Some(uuid) = &free {
        claimed.entry(uuid.clone()).or_insert(photos);
    }
    Ok(free)
}

/// Whether the bytes of a member say which photo it is of. A metadata sidecar's do not, because
/// editors write the same one for many photos, and neither do those of an empty file, which a
/// failed copy leaves behind under any name.
pub(crate) fn identifies_photo(role: MemberRole, hash: &Hash32) -> bool {
    role != MemberRole::Sidecar && *hash != hash_bytes(b"")
}

/// Every key a member has in [`PlannedFiles`]. Two members are copies when they share one.
///
/// `photos` are the hashes that say which photo it is of. For a sidecar that is the photo its name
/// resolves to, so that `a.arw.dop` and an equal `a.jpg.dop` are two files. For an empty file it is
/// every member of its candidate that identifies a photo, and one in common is enough, because a
/// folder may hold only the RAW of a pair that another holds whole.
fn copy_keys(role: MemberRole, hash: Hash32, photos: &[Hash32]) -> Vec<CopyKey> {
    if photos.is_empty() || identifies_photo(role, &hash) {
        vec![(hash, None)]
    } else {
        photos.iter().map(|photo| (hash, Some(*photo))).collect()
    }
}

/// Decides candidate after candidate, in the order of the plan, by comparing every member's bytes with
/// what the library held before the run and with the files decided so far. So a new file is never
/// skipped because the file beside it is known, and the decisions do not depend on who reads the
/// files, or when.
pub(crate) struct Decider<'a> {
    source: &'a SourceMetadataIndex,
    /// Import copies too.
    force: bool,
    /// The files that are to be imported.
    planned: PlannedFiles,
    /// The sidecars of the library given to a photo.
    claimed: HashMap<String, Vec<String>>,
    /// The assets this run made. They are in the index by now, and are told of as copies of a file.
    made: HashSet<String>,
    /// The first of the files that are one file of an export, by which one and by their bytes.
    twins: HashMap<(PathBuf, Hash32), PathBuf>,
    /// The files an earlier run relocated, whose assets are known whatever their bytes say.
    rejoined: Option<&'a Rejoined>,
    /// The assets of the library that its index has no row for.
    unindexed: HashMap<CopyKey, Uuid>,
}

impl<'a> Decider<'a> {
    pub(crate) fn new(config: &ImportConfig, source: &'a SourceMetadataIndex) -> Self {
        Self {
            source,
            force: config.force_reimport_duplicates,
            planned: PlannedFiles::new(),
            claimed: HashMap::new(),
            made: HashSet::new(),
            twins: HashMap::new(),
            rejoined: None,
            unindexed: HashMap::new(),
        }
    }

    /// Take the files of `unindexed` as held too ([`Workspace::settle_index`]).
    ///
    /// [`Workspace::settle_index`]: crate::lifecycle::Workspace::settle_index
    pub(crate) fn holding(mut self, unindexed: HashMap<CopyKey, Uuid>) -> Self {
        self.unindexed = unindexed;
        self
    }

    /// Take the files of `rejoined` as held by the assets they are.
    pub(crate) fn knowing(mut self, rejoined: &'a Rejoined) -> Self {
        self.rejoined = Some(rejoined);
        self
    }

    /// Whether an earlier run relocated the file that was at `path`.
    pub(crate) fn is_rejoined(&self, path: &Path) -> bool {
        self.rejoined
            .is_some_and(|files| files.asset(path).is_some())
    }

    /// Whether the library has a photo with the bytes of `hash`, or had it and lost its original. Such
    /// a file is settled as that, damaged or not. With `--force` the library is not asked.
    pub(crate) fn is_held(&self, hash: Hash32, db: &DatabaseDriver) -> rusqlite::Result<bool> {
        Ok(!self.force
            && (self.unindexed.contains_key(&(hash, None))
                || db.find_by_hash(&hash.to_hex())?.is_some()))
    }

    /// `decision` over `candidate`, with the files an earlier run relocated held by their assets.
    fn with_rejoined(
        &self,
        candidate: &ImportCandidate,
        decision: ImportDecision,
    ) -> ImportDecision {
        let assets = candidate.members.iter().filter_map(|(path, _)| {
            let asset = self.rejoined?.asset(path)?;
            Some(HeldMember {
                path: path.clone(),
                by: Holder::Asset(asset.to_string()),
            })
        });
        let mut held: Vec<HeldMember> = assets.collect();
        if held.is_empty() || matches!(decision, ImportDecision::SkipError(_)) {
            return decision;
        }
        let others = decision.held().iter();
        held.extend(others.filter(|h| !self.is_rejoined(&h.path)).cloned());
        decision_of(candidate, held)
    }

    /// Note that the run made `asset`.
    pub(crate) fn made(&mut self, asset: Uuid) {
        self.made.insert(asset.to_string());
    }

    /// The members of `candidate` that are again a file this run has: with `--force` a copy is
    /// imported, but an export that lies in the sources twice is not imported twice.
    fn there_twice(
        &mut self,
        candidate: &ImportCandidate,
        hashed: &[Hashed<'_>],
    ) -> ImportDecision {
        let mut held = Vec::new();
        for (path, _, hash) in hashed {
            let Some(one) = self.source.one_file(path) else {
                continue;
            };
            let key = (one.to_path_buf(), *hash);
            let first = self.twins.entry(key).or_insert_with(|| (*path).clone());
            if first != *path {
                held.push(HeldMember {
                    path: (*path).clone(),
                    by: Holder::EarlierFile {
                        path: first.clone(),
                        hash: *hash,
                    },
                });
            }
        }
        decision_of(candidate, held)
    }

    /// Decide `candidate`, whose members have the bytes of `hashes`, in their order.
    ///
    /// A member whose bytes do not identify a photo is a copy only of one beside the same photo.
    /// Otherwise the second of two photos with equal sidecars would lose its own, in this run or in
    /// a later one ([`held_sidecar`]).
    ///
    /// A primary that cannot be read fails the candidate. Any other unreadable member counts as not
    /// held: the executor then reports that file's own failure and imports the rest.
    ///
    /// # Errors
    ///
    /// The index could not be read.
    pub(crate) fn decide(
        &mut self,
        candidate: &ImportCandidate,
        hashes: &[Result<Hash32, String>],
        db: &DatabaseDriver,
    ) -> Result<ImportDecision, rusqlite::Error> {
        let mut hashed: Vec<Hashed<'_>> = Vec::new();
        for ((path, role), hash) in candidate.members.iter().zip(hashes) {
            match hash {
                Ok(hash) => hashed.push((path, *role, *hash)),
                Err(error) if path == candidate.primary_path() => {
                    return Ok(ImportDecision::SkipError(format!(
                        "failed to read {}: {error}",
                        path.display()
                    )));
                }
                Err(error) => {
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "import plan: a stack member could not be read; its import will report it"
                    );
                }
            }
        }
        let decision = if self.force {
            self.there_twice(candidate, &hashed)
        } else {
            self.compare(candidate, &hashed, db)?
        };
        Ok(self.with_rejoined(candidate, decision))
    }

    fn compare(
        &mut self,
        candidate: &ImportCandidate,
        hashed: &[Hashed<'_>],
        db: &DatabaseDriver,
    ) -> Result<ImportDecision, rusqlite::Error> {
        let photos: Vec<Hash32> = hashed
            .iter()
            .filter(|(_, role, hash)| identifies_photo(*role, hash))
            .map(|(_, _, hash)| *hash)
            .collect();
        let own_photo = |path: &PathBuf, role: MemberRole| -> Vec<Hash32> {
            let photo = candidate
                .photo_of(path)
                .filter(|_| role == MemberRole::Sidecar);
            let own = photo.and_then(|photo| hashed.iter().find(|(member, ..)| *member == photo));
            own.filter(|(_, role, hash)| identifies_photo(*role, hash))
                .map_or_else(|| photos.clone(), |(_, _, hash)| vec![*hash])
        };
        let mut held = Vec::new();
        for &(path, role, hash) in hashed {
            let photos = own_photo(path, role);
            let mut keys = copy_keys(role, hash, &photos);
            let earlier = keys.iter().find_map(|key| self.planned.get(key)).cloned();
            // A copy of a file this run imports is that one's, not a second one of the library.
            let existing = if earlier.is_some() {
                None
            } else if role == MemberRole::Sidecar && !photos.is_empty() {
                held_sidecar(db, path, &hash, &photos, &mut self.claimed, &self.made)?
            } else {
                let held = db.find_by_hash(&hash.to_hex())?.map(|row| row.uuid);
                held.filter(|uuid| !self.made.contains(uuid))
            };
            let existing = existing.or_else(|| {
                let unindexed = keys.iter().find_map(|key| self.unindexed.get(key));
                let unindexed = unindexed.filter(|_| earlier.is_none())?;
                tracing::debug!(path = %path.display(), asset_id = %unindexed, "import plan: held by an asset without an index row");
                Some(unindexed.to_string())
            });
            if let Some(uuid) = existing {
                held.push(HeldMember {
                    path: path.clone(),
                    by: Holder::Asset(uuid),
                });
                continue;
            }
            if let Some(earlier) = &earlier {
                tracing::debug!(
                    path = %path.display(),
                    earlier = %earlier.display(),
                    "import plan: a file has the bytes of one planned before it"
                );
                held.push(HeldMember {
                    path: path.clone(),
                    by: Holder::EarlierFile {
                        path: earlier.clone(),
                        hash,
                    },
                });
            } else {
                // The same bytes on their own are a copy of this one.
                keys.push((hash, None));
            }
            let first = earlier.as_ref().unwrap_or(path);
            for key in keys {
                self.planned.entry(key).or_insert_with(|| first.clone());
            }
        }

        Ok(decision_of(candidate, held))
    }
}

/// A member that was read.
type Hashed<'a> = (&'a PathBuf, MemberRole, Hash32);

/// The decision over `candidate` when `held` of its members are.
pub(crate) fn decision_of(candidate: &ImportCandidate, held: Vec<HeldMember>) -> ImportDecision {
    if held.is_empty() {
        ImportDecision::Import
    } else if held.len() == candidate.source_paths.len() {
        ImportDecision::SkipDuplicate { held }
    } else {
        tracing::debug!(
            primary = %candidate.primary_path().display(),
            members = candidate.source_paths.len(),
            held = held.len(),
            "import plan: part of this candidate is already held"
        );
        ImportDecision::ImportMissing { held }
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests;
