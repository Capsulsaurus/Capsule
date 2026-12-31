//! `capsule imports`: what earlier import runs did, read from the library's own records. No server
//! is asked about them, and none is told.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use capsule_core::domain::ImportMode;
use capsule_library::import::{ImportRecords, RecordError, RecordedFile, RecordedRun};
use capsule_library::lifecycle::Workspace;
use eyre::Result;
use jiff::Timestamp;
use serde::Serialize;
use uuid::Uuid;

use crate::album::open;
use crate::cli::{AlbumArgs, ImportsCommands};
use crate::failure::{Failure, usage};
use crate::output::{Report, finish, say, say_block, tell};

/// One run.
#[derive(Debug, Serialize)]
struct Run {
    run_id: Uuid,
    started_at: Timestamp,
    ended_at: Option<Timestamp>,
    /// `completed`, `stopped`, `interrupted` or `running`.
    state: &'static str,
    mode: ImportMode,
    /// How many files had each outcome.
    counts: BTreeMap<&'static str, usize>,
    /// Lines of the record that could not be read.
    damaged_lines: usize,
}

impl From<&RecordedRun> for Run {
    fn from(run: &RecordedRun) -> Self {
        Self {
            run_id: run.run_id,
            started_at: run.started_at,
            ended_at: run.ended_at,
            state: run.state.as_str(),
            mode: run.mode,
            counts: run
                .counts()
                .into_iter()
                .map(|(outcome, count)| (outcome.as_str(), count))
                .collect(),
            damaged_lines: run.damaged_lines,
        }
    }
}

/// Where an asset is now, whatever the run did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum AssetState {
    /// In the library.
    Present,
    /// In the trash.
    Trashed,
    /// Not in the library any more.
    Gone,
}

/// One source file of one run.
#[derive(Debug, Serialize)]
struct Entry {
    run_id: Uuid,
    path: String,
    outcome: &'static str,
    /// The asset that has its bytes.
    asset_id: Option<Uuid>,
    asset_state: Option<AssetState>,
    size: Option<u64>,
    modified: Option<Timestamp>,
    sha256: Option<String>,
    reason: Option<String>,
}

impl Entry {
    fn new(ws: &Workspace, run_id: Uuid, file: RecordedFile) -> Self {
        let asset_state = file.asset_id.map(|id| {
            if ws.is_trashed(&id) {
                AssetState::Trashed
            } else if ws.asset(&id).is_some() {
                AssetState::Present
            } else {
                AssetState::Gone
            }
        });
        Self {
            run_id,
            path: file.path.display().to_string(),
            outcome: file.outcome.as_str(),
            asset_id: file.asset_id,
            asset_state,
            size: file.size,
            modified: file.modified,
            sha256: file.sha256,
            reason: file.reason,
        }
    }

    fn line(&self) -> String {
        let mut line = format!("{}  {}", self.outcome, self.path);
        if let Some(asset) = self.asset_id {
            line = format!("{line}  {asset}");
        }
        match self.asset_state {
            Some(AssetState::Trashed) => line.push_str("  (in the trash)"),
            Some(AssetState::Gone) => line.push_str("  (no longer in the library)"),
            Some(AssetState::Present) | None => {}
        }
        if let Some(reason) = &self.reason {
            line = format!("{line}  {reason}");
        }
        line
    }
}

/// A run whose record could not be read.
#[derive(Debug, Serialize)]
struct Unread {
    run_id: Uuid,
    reason: String,
}

fn unread_shortfall(unread: &[Unread]) -> Option<Failure> {
    let first = unread.first()?;
    Some(Failure::partial(format!(
        "imports: the records of {} run(s) could not be read, so what they hold is missing here. \
         {}: {}",
        unread.len(),
        first.run_id,
        first.reason
    )))
}

/// What `capsule imports list` found.
#[derive(Debug, Serialize)]
struct Listing {
    runs: Vec<Run>,
    unread: Vec<Unread>,
}

impl Report for Listing {
    fn shortfall(&self) -> Option<Failure> {
        unread_shortfall(&self.unread)
    }
}

/// What `capsule imports find` and `capsule imports paths` found.
#[derive(Debug, Serialize)]
struct Found {
    files: Vec<Entry>,
    unread: Vec<Unread>,
}

impl Report for Found {
    fn shortfall(&self) -> Option<Failure> {
        unread_shortfall(&self.unread)
    }
}

/// What `capsule imports show` found.
#[derive(Debug, Serialize)]
struct Shown {
    #[serde(flatten)]
    run: Run,
    files: Vec<Entry>,
}

/// What `capsule imports report` found.
#[derive(Debug, Serialize)]
struct KeptReport {
    run_id: Uuid,
    /// The file it is kept in.
    file: String,
    text: String,
}

crate::output::complete!(Shown, KeptReport);

/// Go through every run, oldest first, one in memory at a time. Those that cannot be read are
/// returned.
fn each_run(ws: &Workspace, mut visit: impl FnMut(RecordedRun)) -> Result<Vec<Unread>> {
    let records = ImportRecords::of(ws.root());
    let mut unread = Vec::new();
    for run_id in records.run_ids()? {
        match records.run(run_id) {
            Ok(run) => visit(run),
            Err(error) => {
                tracing::warn!(%run_id, %error, "imports: a run was not read");
                unread.push(Unread {
                    run_id,
                    reason: error.to_string(),
                });
            }
        }
    }
    Ok(unread)
}

fn list(ws: &Workspace) -> Result<Listing> {
    let mut runs = Vec::new();
    let unread = each_run(ws, |run| runs.push(Run::from(&run)))?;
    Ok(Listing { runs, unread })
}

fn found(ws: &Workspace, wanted: impl Fn(&RecordedFile) -> bool) -> Result<Found> {
    let mut files = Vec::new();
    let unread = each_run(ws, |run| {
        let of_run = run.files.into_iter().filter(|file| wanted(file));
        files.extend(of_run.map(|file| Entry::new(ws, run.run_id, file)));
    })?;
    Ok(Found { files, unread })
}

fn show(ws: &Workspace, run_id: Uuid) -> Result<Shown> {
    let run = match ImportRecords::of(ws.root()).run(run_id) {
        Ok(run) => run,
        Err(RecordError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(usage(format!("This library has no import run {run_id}.")));
        }
        Err(error) => return Err(eyre::eyre!("The import run {run_id} was not read: {error}")),
    };
    Ok(Shown {
        run: Run::from(&run),
        files: run
            .files
            .into_iter()
            .map(|file| Entry::new(ws, run_id, file))
            .collect(),
    })
}

fn report(ws: &Workspace, run_id: Option<Uuid>) -> Result<KeptReport> {
    let records = ImportRecords::of(ws.root());
    let runs = match run_id {
        Some(run_id) => vec![run_id],
        None => records.run_ids()?,
    };
    let mut without = None;
    for run_id in runs.into_iter().rev() {
        if let Some(text) = records.report(run_id)? {
            if let Some(later) = without {
                tell(format!(
                    "This is not the report of the last import: run {later} kept none, as one that was \
                     killed, made in the Linux app or took photos back from an edit folder. \
                     'capsule imports show {later}' lists its files."
                ));
            }
            let file = records.report_path(run_id).display().to_string();
            return Ok(KeptReport { run_id, file, text });
        }
        without = without.or(Some(run_id));
    }
    Err(usage(match run_id {
        Some(run_id) => format!(
            "This library has no report of an import run {run_id}. 'capsule imports show {run_id}' \
             lists the files it came to."
        ),
        None => "This library has no report of an import. 'capsule imports list' lists the runs."
            .to_owned(),
    }))
}

fn run_line(run: &Run) -> String {
    let counts: Vec<String> = run
        .counts
        .iter()
        .map(|(outcome, count)| format!("{count} {outcome}"))
        .collect();
    let counts = if counts.is_empty() {
        "no files".to_owned()
    } else {
        counts.join(", ")
    };
    format!(
        "{}  {}  {}  {counts}",
        run.run_id, run.started_at, run.state
    )
}

fn print_files(files: &[Entry]) {
    for file in files {
        say(file.line());
    }
}

fn finish_found(args: &AlbumArgs, found: &Found, none: &str) -> Result<()> {
    finish(args.json, found, |found| {
        if found.files.is_empty() {
            say(none);
        }
        print_files(&found.files);
    })
}

/// Run `capsule imports`.
pub(crate) fn run(command: ImportsCommands) -> Result<()> {
    match command {
        ImportsCommands::List { args } => finish(args.json, &list(&open(&args)?)?, |listing| {
            if listing.runs.is_empty() {
                say("No import has been recorded in this library.");
            }
            for run in &listing.runs {
                say(run_line(run));
            }
        }),
        ImportsCommands::Show { run, args } => {
            finish(args.json, &show(&open(&args)?, run)?, |shown| {
                say(run_line(&shown.run));
                print_files(&shown.files);
            })
        }
        ImportsCommands::Report { run, args } => {
            finish(args.json, &report(&open(&args)?, run)?, |report| {
                say_block(&report.text);
            })
        }
        ImportsCommands::Find { paths, args } => {
            let wanted = absolute(&paths)?;
            let found = found(&open(&args)?, |file| wanted.contains(&file.path))?;
            finish_found(
                &args,
                &found,
                "No recorded import read a file at this path.",
            )
        }
        ImportsCommands::Paths { assets, args } => {
            let wanted: HashSet<Uuid> = assets.into_iter().collect();
            let found = found(&open(&args)?, |file| {
                file.asset_id.is_some_and(|id| wanted.contains(&id))
            })?;
            finish_found(&args, &found, "No recorded import names this asset.")
        }
    }
}

/// The paths as the records hold them.
fn absolute(paths: &[PathBuf]) -> Result<HashSet<PathBuf>> {
    let whole = |path: &PathBuf| {
        std::path::absolute(Path::new(path))
            .map_err(|error| usage(format!("{}: {error}", path.display())))
    };
    paths.iter().map(whole).collect()
}
