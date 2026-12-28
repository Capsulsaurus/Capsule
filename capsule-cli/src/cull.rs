//! `capsule cull` — the standalone culling command.
//!
//! The photographer's review pass, exposed over the culling engine in
//! `capsule_library::lifecycle`. One invocation runs the design's loop in order:
//!
//! 1. **Flag** — write the trinary `cull` register of the assets named one by one, or of a whole
//!    [selection](Select). A flag that is there already is not written again. Never touches bytes
//!    and is fully reversible (`--neutral` clears).
//! 2. **Filtered view** — read back the live, non-trashed assets carrying each flag
//!    ([`Workspace::assets_by_cull`]), optionally narrowed to one flag for listing.
//! 3. **Reject sweep** — `--sweep` batch-moves every `reject`-flagged asset to trash
//!    ([`Workspace::sweep`]). The **only** destructive step, and soft per the retention
//!    window, so it is restorable until that window elapses.
//!
//! All of it is planned first. So a dry run shows what the run would do, and a change to more than
//! [`BULK_CAP`] photos waits for a confirmation. Then it is written in batches, each whole or not
//! at all, so the same command again finishes a run that was cut off.
//!
//! The view is captured **before** the sweep on purpose: it is the set the sweep acts on, and
//! reporting the post-sweep view would show an empty reject list next to a non-zero sweep count.
//!
//! Because each invocation opens the library afresh, the loop spans processes: flags written by one
//! `capsule cull` run are read back and swept by the next. That durability comes from the library's
//! on-disk state, and `tests/cull_round_trip.rs` proves it across a real process boundary.
//!
//! SSoT: [Organization — Culling](https://docs/design/organization/#culling).

use std::collections::{BTreeMap, BTreeSet};

use capsule_core::sidecar::CullFlag;
use capsule_library::import::{ImportRecords, RecordError, RecordedOutcome};
use capsule_library::lifecycle::{
    BULK_CAP, CullSelection, LifecycleError, Places, Uneditable, Workspace,
};
use colored::Colorize as _;
use jiff::civil::Date;
use thiserror::Error;
use uuid::Uuid;

use crate::cli::{CullFlagArg, CullWhatArgs};
use crate::failure::Failure;
use crate::output::Report;

/// Which photos a selection takes in.
#[derive(Debug, Clone)]
pub enum What {
    /// These, each with its stack.
    Assets(Vec<Uuid>),
    /// Those of these albums.
    Albums(Vec<Uuid>),
    /// Those a search finds.
    Search(String),
    /// Those an import run added.
    ImportRun(Uuid),
    /// Those taken from the first day to the last.
    Dates(Option<Date>, Option<Date>),
}

impl From<CullWhatArgs> for What {
    fn from(args: CullWhatArgs) -> Self {
        // The parser lets only one kind through.
        if !args.asset.is_empty() {
            Self::Assets(args.asset)
        } else if !args.album.is_empty() {
            Self::Albums(args.album)
        } else if let Some(query) = args.search {
            Self::Search(query)
        } else if let Some(run) = args.import_run {
            Self::ImportRun(run)
        } else {
            Self::Dates(args.from, args.to)
        }
    }
}

/// One flag for many photos.
#[derive(Debug, Clone)]
pub struct Select {
    /// The flag.
    pub flag: CullFlag,
    /// The photos.
    pub what: What,
    /// Whether a photo that has the other flag gets this one.
    pub overwrite: bool,
}

/// One `capsule cull` invocation, independent of the argument parser so the loop is drivable
/// (and testable) without a `clap` round trip.
#[derive(Debug, Clone, Default)]
pub struct CullRequest {
    /// Assets to flag as keepers.
    pub pick: Vec<Uuid>,
    /// Assets whose flag is cleared back to the never-flagged default.
    pub neutral: Vec<Uuid>,
    /// Assets to flag for rejection.
    pub reject: Vec<Uuid>,
    /// One flag for a whole selection. What the three lists above say of an asset
    /// goes before it, and before the want of `overwrite`: the asset is no part of the selection.
    pub select: Option<Select>,
    /// Narrow the printed view to one flag, listing its asset ids.
    pub filter: Option<CullFlag>,
    /// Run the reject sweep after flagging.
    pub sweep: bool,
    /// Retention window the sweep's soft delete stamps, or `None` for each album's own.
    pub retain_days: Option<i64>,
    /// Say what would happen, and change nothing.
    pub dry_run: bool,
    /// Go on although more than [`BULK_CAP`] photos change.
    pub confirm_many: bool,
}

impl CullRequest {
    /// Whether a search chooses the photos.
    pub fn searches(&self) -> bool {
        let what = self.select.as_ref().map(|select| &select.what);
        matches!(what, Some(What::Search(_)))
    }
}

/// One flag that was written, or would be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Change {
    /// The asset.
    pub asset_id: Uuid,
    /// Its flag before.
    pub from: CullFlag,
    /// Its flag after.
    pub to: CullFlag,
}

/// An asset this device may not change.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Refused {
    /// The asset.
    pub asset_id: Uuid,
    /// Why.
    pub reason: String,
}

impl From<Uneditable> for Refused {
    fn from(photo: Uneditable) -> Self {
        Self {
            asset_id: photo.asset_id,
            reason: photo.reason,
        }
    }
}

/// What one invocation did, or with a dry run would do: the flags written, the filtered view as it
/// stood **before** any sweep, and what the sweep moved to trash.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct CullSummary {
    /// Whether it was done. False for a dry run.
    pub applied: bool,
    /// How many `cull` registers this invocation wrote, across all three flags.
    pub flagged: usize,
    /// Each of them, by asset id.
    pub changes: Vec<Change>,
    /// How many of the assets asked for had the flag already, and were not written.
    pub already: usize,
    /// How many of the selection have the other flag and kept it, for want of `--overwrite`.
    pub kept: usize,
    /// How many assets chosen with `--asset` are in the trash, and were left as they are.
    pub in_trash: usize,
    /// Assets this device may not change.
    pub refused: Vec<Refused>,
    /// What there is to know about how the photos were chosen.
    pub remarks: Vec<String>,
    /// Live assets flagged `pick`.
    pub picks: Vec<Uuid>,
    /// Live assets carrying no flag (the never-flagged default reads as `neutral`).
    pub neutrals: Vec<Uuid>,
    /// Live assets flagged `reject` — the set a sweep acts on.
    pub rejects: Vec<Uuid>,
    /// Assets the sweep moved to trash. Empty when `--sweep` was not requested.
    pub swept: Vec<Uuid>,
}

impl Report for CullSummary {
    fn shortfall(&self) -> Option<Failure> {
        let first = self.refused.first()?;
        Some(Failure::partial(format!(
            "cull: {} photo(s) cannot be changed on this device. {}: {}",
            self.refused.len(),
            first.asset_id,
            first.reason
        )))
    }
}

/// Why a cull invocation could not complete.
#[derive(Debug, Error)]
pub enum CullError {
    /// A flag was requested for an asset this library does not manage. Refused rather than
    /// ignored: silently dropping the flag would make the command report success for a review
    /// decision that was never recorded.
    #[error("Unknown asset {0} in this library.")]
    UnknownAsset(Uuid),
    /// The library has no album of this id.
    #[error("This library has no album {0}.")]
    UnknownAlbum(Uuid),
    /// The library has no record of the import run.
    #[error("This library has no import run {0}. `capsule imports list` shows those it has.")]
    NoSuchRun(Uuid),
    /// The record of the import run could not be read.
    #[error("The import run {run} was not read: {reason}")]
    ImportRun {
        /// The run.
        run: Uuid,
        /// Why.
        reason: String,
    },
    /// An empty search finds the whole library, which an empty variable in a script would flag.
    #[error("The search is empty, which would choose every photo.")]
    EmptySearch,
    /// The search was not read as it was written, so it may find other photos than were meant.
    #[error(
        "Nothing was changed, because the search was not read as written. {0}. See what it finds with --dry-run."
    )]
    Misread(String),
    /// Clearing flags without leave to replace one changes nothing.
    #[error(
        "A photo without a flag is neutral already. Pass --overwrite to clear the flags of the others."
    )]
    ClearsNothing,
    /// Too many photos to change without a word from the user.
    #[error(
        "{changes} photos would change, more than {BULK_CAP}. Look at them with --dry-run, then pass --confirm-many"
    )]
    OverCap {
        /// How many.
        changes: usize,
    },
    /// The library refused before anything was written.
    #[error("{0}")]
    Lifecycle(#[from] LifecycleError),
    /// The library refused a batch. Those before it are written.
    #[error(
        "{flagged} of {flags} flags were written, and {swept} photos went to the trash, before it stopped: {error}. Run the same command again for the rest."
    )]
    Cut {
        /// Flags written.
        flagged: usize,
        /// Flags to write.
        flags: usize,
        /// Photos swept.
        swept: usize,
        /// What stopped it.
        error: LifecycleError,
    },
}

impl From<CullFlagArg> for CullFlag {
    fn from(arg: CullFlagArg) -> Self {
        match arg {
            CullFlagArg::Pick => Self::Pick,
            CullFlagArg::Neutral => Self::Neutral,
            CullFlagArg::Reject => Self::Reject,
        }
    }
}

/// The assets the import run `run` added, and what to say about its record.
fn added_by(ws: &Workspace, run: Uuid) -> Result<(Vec<Uuid>, Option<String>), CullError> {
    let record = ImportRecords::of(ws.root())
        .run(run)
        .map_err(|error| match error {
            RecordError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => {
                CullError::NoSuchRun(run)
            }
            error => CullError::ImportRun {
                run,
                reason: error.to_string(),
            },
        })?;
    let added = record.files.iter();
    let added = added
        .filter(|file| file.outcome == RecordedOutcome::Imported)
        .filter_map(|file| file.asset_id)
        .collect();
    let damaged = (record.damaged_lines > 0).then(|| {
        format!(
            "{} line(s) of the import record could not be read, so photos may be missing here",
            record.damaged_lines
        )
    });
    Ok((added, damaged))
}

/// Decide every flag of `request`, writing none. The flags are in the order of their asset ids.
fn plan(
    ws: &Workspace,
    request: &CullRequest,
    places: Places<'_>,
) -> Result<CullSummary, CullError> {
    let mut summary = CullSummary::default();
    let mut flags: BTreeMap<Uuid, CullFlag> = BTreeMap::new();
    for (flag, ids) in [
        (CullFlag::Pick, &request.pick),
        (CullFlag::Neutral, &request.neutral),
        (CullFlag::Reject, &request.reject),
    ] {
        for id in ids {
            if ws.asset(id).is_none() {
                return Err(CullError::UnknownAsset(*id));
            }
            flags.insert(*id, flag);
        }
    }

    let mut selected = Vec::new();
    if let Some(Select {
        flag,
        what,
        overwrite,
    }) = &request.select
    {
        if *flag == CullFlag::Neutral && !overwrite {
            return Err(CullError::ClearsNothing);
        }
        let selection = match what {
            What::Assets(ids) => {
                if let Some(id) = ids.iter().find(|id| ws.asset(id).is_none()) {
                    return Err(CullError::UnknownAsset(*id));
                }
                CullSelection::Assets(ids.clone())
            }
            What::Albums(ids) => {
                if let Some(id) = ids.iter().find(|id| !ws.has_album(id)) {
                    return Err(CullError::UnknownAlbum(*id));
                }
                CullSelection::Albums(ids.clone())
            }
            What::Search(query) if query.trim().is_empty() => return Err(CullError::EmptySearch),
            What::Search(query) => CullSelection::Search(query),
            What::Dates(from, to) => CullSelection::Dates(*from, *to),
            What::ImportRun(run) => {
                let (added, damaged) = added_by(ws, *run)?;
                summary.remarks.extend(damaged);
                CullSelection::Imported(added)
            }
        };
        let (ids, said) = ws.select_to_cull(&selection, places)?;
        // Another set of photos than was meant may be marked, and then swept.
        if !said.is_empty() && !request.dry_run {
            return Err(CullError::Misread(said.join(". ")));
        }
        summary.remarks.extend(said);
        // An asset named with a flag of its own is told of below, once.
        let apart: BTreeSet<Uuid> = flags.keys().copied().collect();
        let plan = ws.plan_cull(&ids, &apart, *flag, *overwrite)?;
        summary.already = plan.already;
        summary.kept = plan.kept;
        summary.in_trash = plan.in_trash;
        let refused = plan.uneditable.into_iter().map(Refused::from);
        summary.refused.extend(refused);
        selected = plan.changes;
    }

    let mut named = Vec::with_capacity(flags.len());
    for (id, flag) in &flags {
        if ws.cull_flag(id) == *flag {
            summary.already += 1;
        } else {
            named.push(*id);
        }
    }
    let (named, refused) = ws.split_editable(named);
    summary
        .refused
        .extend(refused.into_iter().map(Refused::from));
    let change = |asset_id: Uuid, to| Change {
        asset_id,
        from: ws.cull_flag(&asset_id),
        to,
    };
    summary.changes = selected
        .iter()
        .map(|of| change(of.asset_id, of.to))
        .chain(named.iter().map(|id| change(*id, flags[id])))
        .collect();
    summary.changes.sort_by_key(|change| change.asset_id);
    summary.flagged = summary.changes.len();
    Ok(summary)
}

/// Run the flag → filtered view → reject-sweep loop against an open workspace. `places` answers for
/// a place word in a search.
#[tracing::instrument(skip_all, fields(
    pick = request.pick.len(),
    neutral = request.neutral.len(),
    reject = request.reject.len(),
    select = request.select.is_some(),
    sweep = request.sweep,
    dry_run = request.dry_run,
))]
pub fn apply(
    ws: &mut Workspace,
    request: &CullRequest,
    places: Places<'_>,
) -> Result<CullSummary, CullError> {
    let mut summary = plan(ws, request, places)?;
    let flags: BTreeMap<Uuid, CullFlag> = summary
        .changes
        .iter()
        .map(|change| (change.asset_id, change.to))
        .collect();

    // The view as the flags leave it, before any sweep.
    let mut view: BTreeMap<Uuid, CullFlag> = BTreeMap::new();
    for flag in [CullFlag::Pick, CullFlag::Neutral, CullFlag::Reject] {
        let ids = ws.assets_by_cull(flag);
        view.extend(
            ids.into_iter()
                .map(|id| (id, *flags.get(&id).unwrap_or(&flag))),
        );
    }
    for (id, flag) in view {
        match flag {
            CullFlag::Pick => summary.picks.push(id),
            CullFlag::Neutral => summary.neutrals.push(id),
            CullFlag::Reject => summary.rejects.push(id),
        }
    }
    if request.sweep {
        let (rejects, refused) = ws.split_editable(summary.rejects.iter().copied());
        summary.swept = rejects;
        for refused in refused.into_iter().map(Refused::from) {
            if !summary.refused.contains(&refused) {
                summary.refused.push(refused);
            }
        }
    }
    tracing::debug!(
        flags = flags.len(),
        picks = summary.picks.len(),
        neutrals = summary.neutrals.len(),
        rejects = summary.rejects.len(),
        sweep = summary.swept.len(),
        "cull: planned"
    );
    if request.dry_run {
        return Ok(summary);
    }

    let swept_only = summary.swept.iter().filter(|id| !flags.contains_key(id));
    let changes = flags.len() + swept_only.count();
    if changes > BULK_CAP && !request.confirm_many {
        tracing::info!(changes, "cull: over the cap, not confirmed");
        return Err(CullError::OverCap { changes });
    }
    let (mut flagged, mut swept) = (0, 0);
    ws.write_cull(&flags, |batch| flagged += batch.len())
        .and_then(|()| {
            // The only destructive step, and soft per retention.
            ws.sweep(&summary.swept, request.retain_days, |batch| {
                swept += batch.len();
            })
        })
        .map_err(|error| CullError::Cut {
            flagged,
            flags: flags.len(),
            swept,
            error,
        })?;
    summary.applied = true;
    tracing::info!(flagged, swept, retain_days = ?request.retain_days, "cull: done");
    Ok(summary)
}

/// The name of a flag in prose.
const fn flag_name(flag: CullFlag) -> &'static str {
    match flag {
        CullFlag::Pick => "pick",
        CullFlag::Neutral => "neutral",
        CullFlag::Reject => "reject",
    }
}

/// Print what the invocation did, or would do: the flags, the view, and the sweep.
pub fn render(request: &CullRequest, summary: &CullSummary) {
    let dry = !summary.applied;
    for remark in &summary.remarks {
        println!("{}", format!("Note: {remark}.").yellow());
    }
    if dry {
        for change in &summary.changes {
            let (from, to) = (flag_name(change.from), flag_name(change.to));
            println!("  {}  {from} -> {to}", change.asset_id);
        }
    }
    for flag in [CullFlag::Pick, CullFlag::Neutral, CullFlag::Reject] {
        let count = summary.changes.iter().filter(|c| c.to == flag).count();
        if count > 0 {
            let (did, name) = (if dry { "Would flag" } else { "Flagged" }, flag_name(flag));
            println!("{}", format!("{did} {count} asset(s) as {name}.").green());
        }
    }
    for (count, why) in [
        (summary.already, "had the flag already"),
        (
            summary.kept,
            "kept the flag they have; --overwrite replaces it",
        ),
        (summary.in_trash, "are in the trash, and stay as they are"),
    ] {
        if count > 0 {
            println!("{count} asset(s) {why}.");
        }
    }

    let (pick, neutral, reject) = (
        summary.picks.len(),
        summary.neutrals.len(),
        summary.rejects.len(),
    );
    println!(
        "{}",
        format!("Cull view: {pick} pick, {neutral} neutral, {reject} reject.").cyan()
    );

    if let Some(filter) = request.filter {
        let ids = match filter {
            CullFlag::Pick => &summary.picks,
            CullFlag::Neutral => &summary.neutrals,
            CullFlag::Reject => &summary.rejects,
        };
        let name = flag_name(filter);
        if ids.is_empty() {
            println!("{}", format!("No assets are flagged {name}.").yellow());
        } else {
            println!("{} asset(s) flagged {name}:", ids.len());
            for id in ids {
                println!("  {id}");
            }
        }
    }

    if request.sweep {
        let count = summary.swept.len();
        if count == 0 {
            println!("{}", "No rejected assets to sweep.".yellow());
        } else if dry {
            println!("Would sweep {count} rejected asset(s) to trash:");
            for id in &summary.swept {
                println!("  {id}");
            }
        } else {
            let window = request.retain_days.map_or_else(
                || "for as long as their album keeps deleted photos".to_owned(),
                |days| format!("for {days} day(s)"),
            );
            println!(
                "{}",
                format!("Swept {count} rejected asset(s) to trash; recoverable {window}.").green()
            );
        }
    }
    for refused in &summary.refused {
        println!("Left out: {}: {}.", refused.asset_id, refused.reason);
    }
    if dry {
        println!("Nothing was changed.");
    }
}
