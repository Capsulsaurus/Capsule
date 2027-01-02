//! The sync screen: bring what the server lists into a library, as `capsule sync --library` does.
//!
//! The scriptable twin is `capsule sync --library PATH --json`; both run [`crate::remote::sync`]
//! over the same session, local store and library, so a sync started here and one started from a
//! script cannot differ. The screen always asks for a library, because nothing can be verified or
//! brought in without its keys.

use std::path::{Path, PathBuf};

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use super::form::{Field, Form, FormKey, FormOutcome, REMEMBERED_HINT, Secret};
use super::state::{Effect, Loadable, ResolvedLibrary, Writer, refused_by};
use crate::remote::SyncSummary;

/// The most assets that did not come in the screen lists, of those that wait and of those that
/// failed; `capsule sync --json` lists every one.
pub const NOT_APPLIED_SHOWN: usize = 5;

/// One sync, as the form collected it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRequest {
    /// The library that verifies what the server sends and takes it in.
    pub library: PathBuf,
    /// Its passphrase, empty to open it with what this computer remembers.
    pub passphrase: Secret,
    /// Discard the saved cursor and drain the feed again (`capsule sync --force`).
    pub from_start: bool,
}

/// What the sync screen does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    /// Start typing into the form; `from_start` says that the sync it starts discards the saved
    /// cursor (`capsule sync --force`).
    Edit {
        /// Re-drain the feed from the start.
        from_start: bool,
    },
    /// [`SyncEffect::Run`] finished.
    Finished(Result<SyncSummary, String>),
}

/// The work the sync screen asks the ports for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncEffect {
    /// Run the sync; answered by [`SyncAction::Finished`].
    Run(SyncRequest),
}

impl SyncEffect {
    /// The action reporting this effect failing with `reason`.
    #[must_use]
    pub fn failed(self, reason: String) -> SyncAction {
        match self {
            Self::Run(_) => SyncAction::Finished(Err(reason)),
        }
    }
}

const LIBRARY: usize = 0;
const PASSPHRASE: usize = 1;

/// The sync screen's state: the form, and the last run this session, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncScreen {
    form: Form,
    editing: bool,
    /// Whether the sync the form starts drains the feed again.
    from_start: bool,
    /// Why the form was refused before anything ran.
    invalid: Option<String>,
    run: Option<Loadable<SyncSummary>>,
    /// The library typed, resolved outside the reducer.
    resolved: Option<ResolvedLibrary>,
    /// The library the last run started writes.
    run_library: Option<PathBuf>,
}

impl Default for SyncScreen {
    fn default() -> Self {
        Self {
            form: Form::new(vec![
                Field::text("Library"),
                Field::secret("Library passphrase"),
            ]),
            editing: false,
            from_start: false,
            invalid: None,
            run: None,
            resolved: None,
            run_library: None,
        }
    }
}

impl SyncScreen {
    /// Whether keys go into the form.
    #[must_use]
    pub fn is_editing(&self) -> bool {
        self.editing
    }

    /// Why the form was last refused, if it was.
    #[must_use]
    pub fn invalid(&self) -> Option<&str> {
        self.invalid.as_deref()
    }

    fn running(&self) -> bool {
        self.run == Some(Loadable::Loading)
    }

    /// The library a sync in flight is writing, or `None` when none runs.
    #[must_use]
    pub fn running_library(&self) -> Option<&Path> {
        self.running()
            .then_some(self.run_library.as_deref())
            .flatten()
    }

    /// Record the canonical form of the library typed now, made by the caller outside the
    /// reducer; the next submit compares it, not the typed text.
    pub(super) fn resolve_library(&mut self, canonicalize: impl Fn(&Path) -> PathBuf) {
        let typed = self.form.value(LIBRARY);
        if !typed.is_empty() {
            self.resolved = Some(ResolvedLibrary::new(typed, canonicalize(Path::new(typed))));
        }
    }

    /// The last run: `None` before the first, `Loading` while one is in flight.
    #[must_use]
    pub fn run(&self) -> Option<&Loadable<SyncSummary>> {
        self.run.as_ref()
    }

    /// Apply `action`; pure, as [`super::state::AppState::update`] is.
    pub fn update(&mut self, action: SyncAction) -> Vec<Effect> {
        match action {
            SyncAction::Edit { from_start } => {
                // One run at a time: a second press while the first drains is not a second
                // drain racing the first over the same cursor.
                if !self.running() {
                    self.from_start = from_start;
                    self.invalid = None;
                    self.editing = true;
                }
                Vec::new()
            }
            SyncAction::Finished(result) => {
                self.run = Some(match result {
                    Ok(summary) => Loadable::Ready(summary),
                    Err(reason) => Loadable::Failed(reason),
                });
                Vec::new()
            }
        }
    }

    /// Apply a key typed into the form, while the other screens' `writers` are in flight. A sync of
    /// a library one of them writes is refused, because the workspace has no lock.
    pub(super) fn on_form_key(&mut self, key: FormKey, writers: &[Writer<'_>]) -> Vec<Effect> {
        if !self.editing {
            return Vec::new();
        }
        match self.form.apply(key) {
            FormOutcome::Editing => Vec::new(),
            FormOutcome::Cancelled => {
                self.editing = false;
                Vec::new()
            }
            FormOutcome::Submitted => match self.request(writers) {
                Ok(request) => {
                    tracing::info!(target: "capsule_cli::tui", from_start = request.from_start, "sync requested");
                    self.run_library = Some(self.library_identity());
                    self.invalid = None;
                    self.form.clear_secrets();
                    self.editing = false;
                    self.run = Some(Loadable::Loading);
                    vec![Effect::Sync(SyncEffect::Run(request))]
                }
                Err(reason) => {
                    self.invalid = Some(reason);
                    Vec::new()
                }
            },
        }
    }

    fn library_identity(&self) -> PathBuf {
        ResolvedLibrary::identity(self.resolved.as_ref(), self.form.value(LIBRARY))
    }

    /// The form as a request, or why it is not one.
    fn request(&self, writers: &[Writer<'_>]) -> Result<SyncRequest, String> {
        let library = self.form.value(LIBRARY);
        let passphrase = self.form.secret(PASSPHRASE);
        if library.is_empty() {
            return Err("Enter the library.".to_owned());
        }
        if let Some(reason) = refused_by(writers, &self.library_identity(), "sync") {
            return Err(reason);
        }
        Ok(SyncRequest {
            library: PathBuf::from(library),
            passphrase,
            from_start: self.from_start,
        })
    }
}

/// What a finished sync did, as the lines the screen shows: the same sentences `capsule sync`
/// prints.
#[must_use]
pub fn summary_lines(summary: &SyncSummary) -> Vec<Line<'static>> {
    let mut lines = vec![if summary.applied == 0 {
        Line::from("Already up to date.".fg(Color::Green))
    } else {
        Line::from(
            format!(
                "Sync complete: applied {} change(s) across {} album(s) in {} page(s).",
                summary.applied, summary.albums, summary.pages
            )
            .fg(Color::Green),
        )
    }];
    if summary.dry_run {
        lines.push(Line::from("Dry run: nothing was persisted."));
    }
    for warning in summary
        .recovery
        .iter()
        .flat_map(crate::remote::RecoveryReport::warnings)
    {
        lines.push(Line::from(warning.fg(Color::Yellow)));
    }
    if summary.resynced {
        lines.push(Line::from(
            "The server rebuilt this library's index; resynced from the start.".fg(Color::Yellow),
        ));
    }
    if !summary.held.is_empty() {
        lines.push(Line::from(
            format!(
                "The server's copy of {} asset(s) is behind what this device holds; what this \
                 device holds was kept.",
                summary.held.len()
            )
            .fg(Color::Yellow),
        ));
    }
    for advice in crate::syncstore::unverified_advice(&summary.unverified) {
        lines.push(Line::from(advice.fg(Color::Yellow)));
    }
    if summary.resynced || !summary.held.is_empty() {
        lines.push(Line::from(
            "Run `capsule sync reannounce --library PATH` to give it back what your library holds.",
        ));
    }
    if let Some(library) = &summary.library {
        let (said, waiting) = library.lines();
        lines.extend(said.into_iter().map(Line::from));
        lines.extend(first_of(waiting, Color::Yellow));
        lines.extend(first_of(library.failures(), Color::Red));
        if let Some(reason) = library.failed_run_reason() {
            lines.push(Line::from(format!("{reason}.").fg(Color::Red)));
        }
    }
    lines
}

/// The first [`NOT_APPLIED_SHOWN`] of `lines`, and how many more there are.
fn first_of(lines: Vec<String>, colour: Color) -> Vec<Line<'static>> {
    let more = lines.len().saturating_sub(NOT_APPLIED_SHOWN);
    let mut shown: Vec<Line<'static>> = lines
        .into_iter()
        .take(NOT_APPLIED_SHOWN)
        .map(|line| Line::from(line.fg(colour)))
        .collect();
    if more > 0 {
        shown.push(Line::from(format!(
            "  …and {more} more; `capsule sync --json` lists every one."
        )));
    }
    shown
}

/// Draw the sync screen into `area`.
pub fn render(frame: &mut Frame, area: Rect, screen: &SyncScreen, title: &'static str) {
    let mut lines = vec![
        Line::from("Bring what your other devices changed into a library, originals included."),
        Line::default(),
    ];
    lines.extend(screen.form.lines(screen.editing));
    if screen.editing {
        lines.push(Line::from(REMEMBERED_HINT.fg(Color::DarkGray)));
    }
    if screen.from_start && screen.editing {
        lines.push(Line::from("This sync starts over from the first change."));
    }
    if let Some(reason) = &screen.invalid {
        lines.push(Line::from(reason.clone().fg(Color::Red)));
    }
    lines.push(Line::default());
    match screen.run() {
        None => lines.push(Line::from("Not synced yet in this session.")),
        Some(Loadable::Loading) => lines.push(Line::from("Syncing…".fg(Color::DarkGray))),
        Some(Loadable::Ready(summary)) => lines.extend(summary_lines(summary)),
        Some(Loadable::Failed(reason)) => {
            lines.push(Line::from("The sync did not finish.".fg(Color::Red)));
            lines.push(Line::from(reason.clone()));
        }
    }
    lines.push(Line::default());
    lines.push(Line::from(
        "Scriptable: `capsule sync --library PATH --json` (`--force` to start over)."
            .fg(Color::DarkGray),
    ));
    let block = Block::default().borders(Borders::ALL).title(title);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

#[cfg(test)]
mod tests;
