use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::{Hash32, hash_bytes, hash_reader};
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

use crate::db::DatabaseDriver;
use crate::import::archive::{SourceFile, SourceStat, archive_of};
use crate::import::folders::FolderAlbums;
use crate::import::progress::ImportOutcome;
use crate::import::record::{KnownSources, SeenSource};
use crate::import::roots::gone;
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
    /// Whether the plan imports any file of the candidate.
    #[must_use]
    pub fn imports(&self) -> bool {
        matches!(self, Self::Import | Self::ImportMissing { .. })
    }

    /// The members that are already held.
    #[must_use]
    pub fn held(&self) -> &[HeldMember] {
        match self {
            Self::ImportMissing { held } | Self::SkipDuplicate { held } => held,
            Self::Import | Self::SkipError(_) => &[],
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
            Self::Import => Vec::new(),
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

/// What the plan decided, counted in candidates. There is no "unsupported" bucket, by design: a file is
/// imported, already held (by the library, or by an earlier file of the plan), or could not be
/// read. Neither its format nor whether this build has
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
    /// What the plan saw of each file it looked at, for the record of the run.
    pub seen: HashMap<PathBuf, SeenSource>,
    /// The sources the files are in, from [`ScanResult::roots`], for a run to stop when one goes
    /// away.
    pub roots: Vec<SourceRoot>,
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
    /// What the plan saw of `path`.
    pub(crate) fn seen(&self, path: &Path) -> SeenSource {
        self.seen.get(path).copied().unwrap_or_default()
    }

    /// Per-`Import`-candidate source-byte sizes, largest first — the input to the streaming
    /// minimum-headroom check (the largest single asset must fully materialize locally). Skip
    /// decisions contribute nothing.
    pub fn import_candidate_sizes(&self) -> Vec<u64> {
        let mut sizes: Vec<u64> = self
            .actions
            .iter()
            .filter(|(_, d)| d.imports())
            .map(|(c, d)| import_size(c, d, &self.seen))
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
/// The candidates run in the order `import_priority` gives, whatever order the scan listed them
/// in. A Move of anything inside an archive is refused whole ([`MoveFromArchive`]).
/// SHA-256-hashes every member of each candidate and checks the DB and the files planned before it
/// for duplicates, so of identical files the first in that order is the one imported. Returns
/// an `ImportActionPlan` with per-candidate decisions. A source that goes away meanwhile ends the
/// plan with [`SourceGone`](crate::import::SourceGone).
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

    // A source that went away would fail each file for itself, after a wait for each.
    let still_there = |path: &Path| gone(&scan.roots, path).map_or(Ok(()), Err);
    let mut ordered = Vec::with_capacity(scan.candidates.len());
    for candidate in &scan.candidates {
        let stat = SourceStat::of(candidate.primary_path()).ok();
        if stat.is_none() {
            still_there(candidate.primary_path())?;
        }
        ordered.push((import_priority(candidate, stat), candidate));
    }
    ordered.sort_by(|(a, _), (b, _)| a.cmp(b));

    let mut planned = PlannedFiles::new();
    let mut claimed = HashMap::new();
    let mut seen = HashMap::new();
    for (path, _) in &scan.notes {
        let stat = SourceStat::of(path).ok();
        if stat.is_none() {
            still_there(path)?;
        }
        seen.insert(path.clone(), SeenSource { stat, hash: None });
    }
    for (_, candidate) in ordered {
        let decision = decide(candidate, db, config, &mut planned, &mut claimed, &mut seen)?;
        for path in &candidate.source_paths {
            // It was not read, or not reached because the primary was not.
            if seen.get(path).is_none_or(|seen| seen.hash.is_none()) {
                still_there(path)?;
            }
        }
        match &decision {
            ImportDecision::Import | ImportDecision::ImportMissing { .. } => {
                counts.to_import += 1;
                // total_size accumulates only what will actually be imported.
                counts.total_size = counts
                    .total_size
                    .saturating_add(import_size(candidate, &decision, &seen));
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
        seen,
        roots: scan.roots.clone(),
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
    stat: Option<SourceStat>,
) -> (Reverse<Option<std::time::SystemTime>>, usize, u64, PathBuf) {
    let primary = candidate.primary_path();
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
/// which names the largest candidate for the minimum-headroom error. A size in `seen` is taken from
/// there, so that a slow source is not asked again.
pub(crate) fn import_size(
    candidate: &ImportCandidate,
    decision: &ImportDecision,
    seen: &HashMap<PathBuf, SeenSource>,
) -> u64 {
    let stat_of = |path: &PathBuf| match seen.get(path) {
        Some(seen) => seen.stat,
        None => SourceStat::of(path).ok(),
    };
    candidate
        .source_paths
        .iter()
        .filter(|p| !decision.holds(p))
        .map(|p| stat_of(p).map_or(0, |s| s.len))
        .sum()
}

/// The files the plan imports, by the hash of their bytes and, for a file whose bytes do not say
/// which photo it is of, by the hash of each file beside it that does ([`copy_keys`]).
type PlannedFiles = HashMap<(Hash32, Option<Hash32>), PathBuf>;

/// The asset that holds the sidecar with the bytes of `hash` that stands beside one of `photos`.
///
/// Editors write the same bytes for many photos, so an asset counts only when it is attached to one
/// of these, or to nothing: a file that was imported before its photo, which the executor then
/// attaches. That one must have the name of `path` too, since the photo would lose the name
/// otherwise. `claimed` are those the plan has already given to a photo, with its files.
fn held_sidecar(
    db: &DatabaseDriver,
    path: &Path,
    hash: &Hash32,
    photos: &[Hash32],
    claimed: &mut HashMap<String, Vec<String>>,
) -> Result<Option<String>, rusqlite::Error> {
    let same = db.attachments_by_hash(&hash.to_hex())?;
    let photos: Vec<String> = photos.iter().map(Hash32::to_hex).collect();
    let is_of = |photo: &Option<String>| photo.as_ref().is_some_and(|hash| photos.contains(hash));
    if let Some(own) = same.iter().find(|file| is_of(&file.photo_hash)) {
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
fn copy_keys(role: MemberRole, hash: Hash32, photos: &[Hash32]) -> Vec<(Hash32, Option<Hash32>)> {
    if photos.is_empty() || identifies_photo(role, &hash) {
        vec![(hash, None)]
    } else {
        photos.iter().map(|photo| (hash, Some(*photo))).collect()
    }
}

/// Decide one candidate by comparing every member's bytes with what the library holds and with
/// the files `planned` so far, so a new file is never skipped because the file beside it is known.
/// The files it imports are added to `planned`.
///
/// A member whose bytes do not identify a photo is a copy only of one beside the same photo.
/// Otherwise the second of two photos with equal sidecars would lose its own, in this run or in a
/// later one ([`held_sidecar`]).
///
/// A primary that cannot be read fails the candidate. Any other unreadable member counts as not
/// held: the executor then reports that file's own failure and imports the rest.
fn decide(
    candidate: &ImportCandidate,
    db: &DatabaseDriver,
    config: &ImportConfig,
    planned: &mut PlannedFiles,
    claimed: &mut HashMap<String, Vec<String>>,
    seen: &mut HashMap<PathBuf, SeenSource>,
) -> Result<ImportDecision, Box<dyn std::error::Error + Send + Sync>> {
    let primary_path = candidate.primary_path();
    let mut hashed = Vec::new();
    for (path, role) in &candidate.members {
        // Before the bytes are read, so that a change after it shows.
        let stat = SourceStat::of(path).ok();
        let hash = if let Some(known) = config.known.hash_of(path, stat) {
            tracing::debug!(path = %path.display(), "import plan: unchanged since an earlier run; not read");
            Ok(known)
        } else {
            hash_file(path)
        };
        seen.insert(
            path.clone(),
            SeenSource {
                stat,
                hash: hash.as_ref().ok().copied(),
            },
        );
        match hash {
            Ok(hash) => hashed.push((path, *role, hash)),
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
    if config.force_reimport_duplicates {
        return Ok(ImportDecision::Import);
    }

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
    for &(path, role, hash) in &hashed {
        let photos = own_photo(path, role);
        let mut keys = copy_keys(role, hash, &photos);
        let earlier = keys.iter().find_map(|key| planned.get(key)).cloned();
        let existing = if role == MemberRole::Sidecar && !photos.is_empty() {
            // A copy of a file this plan gives to the same photo is that one's, not a second one's.
            match earlier {
                Some(_) => None,
                None => held_sidecar(db, path, &hash, &photos, claimed)?,
            }
        } else {
            db.find_by_hash(&hash.to_hex())?.map(|row| row.uuid)
        };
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
            planned.entry(key).or_insert_with(|| first.clone());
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
            "import plan: part of this candidate is already held"
        );
        ImportDecision::ImportMissing { held }
    })
}

fn hash_file(path: &Path) -> Result<Hash32, std::io::Error> {
    hash_reader(SourceFile::open(path)?)
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests;
