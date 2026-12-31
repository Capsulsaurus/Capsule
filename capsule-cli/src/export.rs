//! `capsule export`: photos and their metadata as ordinary files (design/export).
//!
//! The library plans, names, writes and resumes. This module says what an export would do and has
//! done, and brings the originals that are not on this device.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::ops::ControlFlow;
use std::path::Path;

use capsule_library::export::{
    Event, ExportReport, JobSummary, NoOriginal, Original, Originals, OriginalsHere, Plan, Refusal,
    Renamed,
};
use capsule_library::lifecycle::Workspace;
use capsule_library::progress::{Amount, Phase};
use capsule_sdk::fetch::BlobSource;
use capsule_sdk::sync::FeedEntry;
use serde::Serialize;
use uuid::Uuid;

use crate::cli::ProgressArg;
use crate::failure::Failure;
use crate::human_bytes;
use crate::output::tell;
use crate::progress::Shown;
use crate::restore::{self, RestoreOptions};

/// The originals this device holds, and the others from a server.
pub struct FromServer<'a, B> {
    source: &'a B,
    entries: HashMap<Uuid, FeedEntry>,
    options: RestoreOptions,
}

impl<'a, B: BlobSource + Sync> FromServer<'a, B> {
    /// `entries` is a drain of the sync feed, of which the `wanted` assets are kept.
    pub fn new(
        source: &'a B,
        entries: Vec<FeedEntry>,
        wanted: &[Uuid],
        options: RestoreOptions,
    ) -> Self {
        let id = |entry: &FeedEntry| std::str::from_utf8(&entry.asset_id).ok()?.parse().ok();
        let wanted: std::collections::HashSet<&Uuid> = wanted.iter().collect();
        Self {
            source,
            entries: entries
                .into_iter()
                .filter_map(|entry| Some((id(&entry)?, entry)))
                .filter(|(id, _)| wanted.contains(id))
                .collect(),
            options,
        }
    }
}

impl<B: BlobSource + Sync> Originals for FromServer<'_, B> {
    fn original(&mut self, workspace: &Workspace, asset: &Uuid) -> Result<Original, NoOriginal> {
        if let Ok(here) = OriginalsHere.original(workspace, asset) {
            return Ok(here);
        }
        let unlisted = || {
            let reason = "its original is not on this device, and the server does not list it";
            NoOriginal::Asset(reason.to_owned())
        };
        // Kept, because an archive that is written again asks for it again.
        let entry = self.entries.get(asset).cloned().ok_or_else(unlisted)?;
        let fetch = restore::restore_entries(workspace, self.source, vec![entry], &self.options);
        let summary =
            tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(fetch))
                .map_err(|error| NoOriginal::ForNow(error.to_string()))?;
        let outcome = summary.outcomes.into_iter().next().ok_or_else(unlisted)?;
        match (outcome.path, outcome.error) {
            (Some(path), None) => Ok(Original::Fetched(path.into())),
            (_, Some(error)) if error.for_now => Err(NoOriginal::ForNow(error.message)),
            (_, error) => Err(NoOriginal::Asset(
                error.map_or("it was not fetched".to_owned(), |error| error.message),
            )),
        }
    }
}

/// One archive of a plan, as a dry run prints it.
#[derive(Serialize)]
struct PlannedPart<'a> {
    name: Option<&'a str>,
    bytes: u64,
    entries: &'a [capsule_library::export::Entry],
}

/// What a dry run prints.
#[derive(Serialize)]
pub struct DryRun<'a> {
    destination: &'a Path,
    files: usize,
    bytes: u64,
    parts: Vec<PlannedPart<'a>>,
    pub(crate) refused: &'a [Refusal],
    renamed: &'a [Renamed],
    xmp_aside: usize,
    warnings: &'a [String],
}

impl<'a> DryRun<'a> {
    /// What `plan` would write.
    #[must_use]
    pub fn new(plan: &'a Plan, warnings: &'a [String]) -> Self {
        let part = |part: &'a capsule_library::export::Part| PlannedPart {
            name: part.name.as_deref(),
            bytes: part.bytes(),
            entries: &part.entries,
        };
        Self {
            destination: &plan.destination,
            files: plan.entries().count(),
            bytes: plan
                .parts
                .iter()
                .map(capsule_library::export::Part::bytes)
                .sum(),
            parts: plan.parts.iter().map(part).collect(),
            refused: &plan.refused,
            renamed: &plan.renamed,
            xmp_aside: plan.xmp_aside(),
            warnings,
        }
    }

    /// The same as lines.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            if let Some(name) = part.name {
                let _ = writeln!(out, "{name}, about {}", human_bytes(part.bytes));
            }
            for entry in part.entries {
                let _ = writeln!(out, "  {}  {}", human_bytes(entry.size), entry.path);
            }
        }
        for refusal in self.refused {
            let _ = writeln!(out, "Left out: {}: {}.", refusal.asset, refusal.reason);
        }
        tell_renamed(&mut out, self.renamed);
        tell_xmp_aside(&mut out, self.xmp_aside);
        let _ = writeln!(
            out,
            "{} files, about {}, to {}. Nothing was written.",
            self.files,
            human_bytes(self.bytes),
            self.destination.display()
        );
        out
    }
}

/// A line for each original that has another name than it came with.
pub(crate) fn tell_renamed(out: &mut String, renamed: &[Renamed]) {
    for file in renamed {
        let (imported, path, reason) = (&file.imported, &file.path, file.reason);
        let _ = writeln!(out, "Renamed: {imported:?} is {path:?}: {reason}.");
    }
}

/// A line that counts the photos beside which Capsule's own XMP has a name of its own.
pub(crate) fn tell_xmp_aside(out: &mut String, photos: usize) {
    if photos > 0 {
        let photos = match photos {
            1 => "1 photo".to_owned(),
            several => format!("{several} photos"),
        };
        let _ = writeln!(
            out,
            "Beside {photos} the XMP that Capsule writes ends in .capsule.xmp, because a file of \
             yours has the usual name. Other programs do not look for it."
        );
    }
}

/// What the user should know before an export starts. `free` is what the destination has left.
#[must_use]
pub fn warnings(plan: &Plan, free: Option<u64>) -> Vec<String> {
    let mut said = Vec::new();
    if plan.with_embedded_location > 0 {
        said.push(format!(
            "{} originals hold the place the camera wrote into the file, which this export does not \
             remove. --as jpeg writes copies without it.",
            plan.with_embedded_location
        ));
    }
    if plan.videos_unexamined > 0 {
        said.push(format!(
            "{} videos leave as they are, and were not examined for a place the camera wrote into \
             the file.",
            plan.videos_unexamined
        ));
    }
    for remark in &plan.search_remarks {
        said.push(format!("About the search: {remark}."));
    }
    if !plan.renamed.is_empty() {
        said.push(format!(
            "{} originals get another name than they were imported with.",
            plan.renamed.len()
        ));
    }
    let (assets, bytes) = plan.remote();
    if !assets.is_empty() {
        said.push(format!(
            "{} originals are not on this device; fetching them takes about {}.",
            assets.len(),
            human_bytes(bytes)
        ));
    }
    for name in &plan.oversized {
        said.push(format!(
            "{name} is larger than the split size, because its files belong together."
        ));
    }
    let bytes = plan
        .parts
        .iter()
        .map(capsule_library::export::Part::bytes)
        .sum::<u64>();
    if let Some(free) = free.filter(|free| *free < bytes) {
        said.push(format!(
            "The destination has {} left, and the export takes about {}.",
            human_bytes(free),
            human_bytes(bytes)
        ));
    }
    said
}

/// Tells how far an export is while it runs: its events with `--progress json`, and else as every long
/// command does.
#[derive(Debug)]
pub struct Reporter {
    /// `None` with `--progress json`, whose events are the export's own.
    shown: Option<Shown>,
}

impl Reporter {
    /// One event per line, or a live line, or a sentence every few seconds.
    #[must_use]
    pub fn new(as_json: bool) -> Self {
        Self {
            shown: (!as_json).then(|| Shown::begin(ProgressArg::Plain)),
        }
    }

    /// The line `event` calls for, if any.
    fn line(&self, event: &Event<'_>) -> Option<String> {
        let Some(shown) = &self.shown else {
            return serde_json::to_string(event).ok();
        };
        let progress = shown.progress();
        match *event {
            Event::Planned { files, bytes, .. } => {
                let total = Amount {
                    files: files as u64,
                    bytes,
                };
                progress.begin(Phase::Exporting, Some(total));
                return Some(format!(
                    "Exporting {files} files, about {}",
                    human_bytes(bytes)
                ));
            }
            Event::EntryStarted { path } => progress.at(Path::new(path)),
            Event::EntryFinished { .. } => progress.done(1, 0),
            Event::Bytes { written } => progress.reached(written),
            Event::PartFinished { .. } | Event::Finished { .. } => {}
        }
        None
    }

    /// Print it, and go on unless `stop` says otherwise.
    pub fn hear(&self, event: &Event<'_>, stop: bool) -> ControlFlow<()> {
        if let Some(line) = self.line(event) {
            tell(&line);
        }
        if stop {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

/// The report as lines.
#[must_use]
pub fn render(report: &ExportReport) -> String {
    let mut out = String::new();
    for part in &report.parts {
        let _ = writeln!(out, "{}  {}", part.sha256, part.name);
    }
    for remark in &report.search_remarks {
        let _ = writeln!(out, "About the search: {remark}.");
    }
    for refusal in &report.refused {
        let _ = writeln!(out, "Left out: {}: {}.", refusal.asset, refusal.reason);
    }
    tell_renamed(&mut out, &report.renamed);
    tell_xmp_aside(&mut out, report.xmp_aside);
    for failure in &report.failed {
        let _ = writeln!(out, "Failed: {}: {}.", failure.asset, failure.reason);
    }
    for (what, files) in &report.stripped {
        let what = serde_json::to_value(what).unwrap_or_default();
        let what = what.as_str().unwrap_or_default().replace('_', " ");
        let _ = writeln!(out, "Without its {what}: {files} files");
    }
    let _ = writeln!(
        out,
        "{} files in {}.",
        report.files,
        report.destination.display()
    );
    out
}

/// What a run did, and the library it was of, which the way to go on names.
#[derive(Debug, Serialize)]
pub struct Ran<'a> {
    /// The report, which is the document.
    #[serde(flatten)]
    pub report: &'a ExportReport,
    /// The library's root.
    #[serde(skip)]
    pub library: &'a Path,
}

/// Why a run that ended is not a success, if it is not.
#[must_use]
pub fn failed_run_reason(report: &ExportReport, library: &Path) -> Option<String> {
    if !report.finished {
        return Some(format!(
            "it was stopped; {}",
            resume_hint(&report.job, library)
        ));
    }
    let missing = report.refused.len() + report.failed.len();
    (missing > 0).then(|| format!("{missing} photos are not in it"))
}

/// Return at the second interrupt `next` hears. The first sets `stop`, which ends the run where it
/// can go on.
pub(crate) async fn interrupted_twice<F, Fut>(stop: &std::sync::atomic::AtomicBool, mut next: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::io::Result<()>>,
{
    loop {
        if let Err(error) = next().await {
            // Nothing can be heard any more, so nothing asks for a stop either.
            tracing::warn!(%error, "export: Ctrl-C cannot be heard");
            return std::future::pending().await;
        }
        if stop.swap(true, std::sync::atomic::Ordering::Relaxed) {
            return;
        }
    }
}

/// How a run ends that a second Ctrl-C cut off before it could stop by itself: as one that was
/// stopped, without its report.
pub(crate) fn cut_off(job: &Uuid, library: &Path) -> Failure {
    Failure::partial(format!(
        "Export: it was cut off; {}",
        resume_hint(job, library)
    ))
}

/// How to go on with a job.
#[must_use]
pub fn resume_hint(job: &Uuid, library: &Path) -> String {
    format!(
        "'capsule export resume {job} --library {}' goes on where it stopped",
        library.display()
    )
}

/// The jobs as lines.
#[must_use]
pub fn render_jobs(jobs: &[JobSummary]) -> String {
    if jobs.is_empty() {
        return "No export was cut off.\n".to_owned();
    }
    let mut out = String::new();
    for job in jobs {
        let _ = writeln!(
            out,
            "{}  {}  {} of {} files  {}",
            job.id,
            job.created.strftime("%Y-%m-%d %H:%M"),
            job.finished,
            job.files,
            job.destination.display()
        );
    }
    out
}

#[cfg(test)]
mod tests;
