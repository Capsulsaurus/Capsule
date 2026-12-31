//! `capsule library previews`: the thumbnails and previews a library does not have yet
//! (design/thumbnails). The library finds and makes them
//! ([`Workspace::make_missing_derivatives`]); this module says how far it is, stops it on Ctrl-C,
//! and reports it.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use capsule_library::import::CancellationToken;
use capsule_library::lifecycle::{MissingDerivatives, MissingEvent, Workspace};
use colored::Colorize as _;
use eyre::Result;
use serde::Serialize;
use uuid::Uuid;

use crate::failure::{self, Failure};
use crate::output::Report;
use crate::{export, failed, finish, progress};

/// Between how many photos a line says how far the run is.
const PROGRESS_EVERY: usize = 100;

/// A photo that could not be done, or not in full, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct FailedPhoto {
    /// The photo's asset.
    pub asset_id: Uuid,
    /// What went wrong.
    pub reason: String,
}

/// What `capsule library previews --json` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PreviewsReport {
    /// Files that already had all this build can make.
    pub complete: usize,
    /// Photos that gained a thumbnail or a preview. One that did not gain all it lacked is in
    /// `failed` too.
    pub made: usize,
    /// Photos that gained a thumbnail.
    pub thumbnails: usize,
    /// Photos that gained a preview.
    pub previews: usize,
    /// Photos and videos this build has no codec for.
    pub no_codec: usize,
    /// Files that are no picture.
    pub not_pictures: usize,
    /// Photos whose original is not on this device, or that another device added.
    pub elsewhere: usize,
    /// Photos that may have been sent and have no record of which pictures were. A later push
    /// can make what the server does not have.
    pub maybe_sent: usize,
    /// What says which photos were sent and could not be read, and why. Every photo then counted as
    /// sent. Empty for a library that has no account.
    pub sent_unread: Vec<String>,
    /// Photos the run did not come to before it was stopped.
    pub remaining: usize,
    /// Photos that could not be done, or not in full.
    pub failed: Vec<FailedPhoto>,
}

impl PreviewsReport {
    fn of(run: MissingDerivatives, sent_unread: Vec<String>) -> Self {
        let failed = run.failed.into_iter();
        Self {
            complete: run.complete,
            made: run.made,
            thumbnails: run.thumbnails,
            previews: run.previews,
            no_codec: run.no_codec,
            not_pictures: run.not_pictures,
            elsewhere: run.elsewhere,
            maybe_sent: run.maybe_sent,
            sent_unread,
            remaining: run.remaining,
            failed: failed
                .map(|(asset_id, reason)| FailedPhoto { asset_id, reason })
                .collect(),
        }
    }
}

impl Report for PreviewsReport {
    fn shortfall(&self) -> Option<Failure> {
        let mut parts = Vec::new();
        if !self.failed.is_empty() {
            parts.push(format!(
                "{} photo(s) could not be done, or not in full",
                self.failed.len()
            ));
        }
        if self.remaining > 0 {
            parts.push(format!(
                "it was stopped with {} photo(s) to go; run it again to go on",
                self.remaining
            ));
        }
        (!parts.is_empty())
            .then(|| Failure::partial(format!("library previews: {}.", parts.join("; "))))
    }
}

/// The lines a person reads after a run.
fn render(report: &PreviewsReport) -> String {
    let mut lines = vec![format!(
        "Done: {} thumbnail(s) and {} preview(s) made; {} photo(s) had theirs.",
        report.thumbnails, report.previews, report.complete
    )];
    let mut say = |count: usize, what: &str| {
        if count > 0 {
            lines.push(format!("{count} {what}"));
        }
    };
    say(
        report.no_codec,
        "without one, because nothing here reads their format.",
    );
    say(report.not_pictures, "that are no pictures.");
    say(
        report.elsewhere,
        "whose original is not on this device, or that another device added.",
    );
    say(
        report.maybe_sent,
        "that may have been sent, with no record left of which pictures were; a later push can \
         make what the server does not have.",
    );
    for photo in &report.failed {
        lines.push(format!("{}: {}", photo.asset_id, photo.reason));
    }
    if !report.sent_unread.is_empty() {
        lines.push(format!(
            "Warning: what was sent before could not be read, so every photo was taken as sent, and \
             one with no record of its pictures got none. Not read: {}.",
            report.sent_unread.join("; ")
        ));
    }
    lines.push(String::new());
    lines.join("\n")
}

/// Make what is missing in the library `ws` at `path`, and report it. The first Ctrl-C ends the run
/// after the photo it is at, and the second at once. Either way what was made stays.
/// `sent_unread` is what [`sent::note`](crate::sent::note) could not read.
pub(crate) fn make(
    ws: &Workspace,
    path: &Path,
    sent_unread: Vec<String>,
    json: bool,
) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let asked = stop.clone();
    let cut_off = Failure::partial(format!(
        "library previews: it was cut off; 'capsule library previews --library {}' goes on",
        path.display()
    ));
    let listening = tokio::spawn(async move {
        export::interrupted_twice(&asked, tokio::signal::ctrl_c).await;
        failure::print(json, &cut_off);
        std::process::exit(cut_off.kind.exit_status().into());
    });
    let cancel = CancellationToken::new();
    let (mut total, mut done) = (0, 0);
    let run = tokio::task::block_in_place(|| {
        ws.make_missing_derivatives(&cancel, |event| {
            if stop.load(Ordering::Relaxed) {
                cancel.cancel();
            }
            match event {
                MissingEvent::Found(found) => {
                    total = found;
                    if total > 0 {
                        progress(
                            json,
                            format!("Making previews of {total} photo(s)...").green(),
                        );
                    }
                }
                MissingEvent::Done(_) => {
                    done += 1;
                    if done % PROGRESS_EVERY == 0 {
                        progress(json, format!("  {done} of {total}"));
                    }
                }
            }
        })
    });
    listening.abort();
    let run = run.map_err(|error| failed(&error, format!("library previews failed: {error}")))?;
    finish(json, &PreviewsReport::of(run, sent_unread), |report| {
        print!("{}", render(report));
    })
}

#[cfg(test)]
mod tests;
