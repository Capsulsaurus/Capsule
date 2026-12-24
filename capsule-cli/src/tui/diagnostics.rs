//! The developer page: what this process is doing, read again every second while it is open.
//!
//! It is not on the home screen; the help screen names its key. The scriptable twin is
//! `capsule diagnostics --json`, over the same [`DiagnosticsSnapshot`]. Closed, it reads nothing.

use std::time::Duration;

use capsule_sdk::diagnostics::DiagnosticsSnapshot;
use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Stylize};
use ratatui::text::{Line, Text};
use ratatui::widgets::{Block, Borders, Row, Table};

use super::state::{Effect, Loadable};

/// How often the open page is read again.
pub const READ_INTERVAL: Duration = Duration::from_secs(1);

/// What the page does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticsAction {
    /// Read the snapshot, when no read is running.
    Read,
    /// [`DiagnosticsEffect::Read`] finished.
    Loaded(Result<Box<DiagnosticsSnapshot>, String>),
}

/// The work the page asks the ports for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticsEffect {
    /// Read the snapshot; answered by [`DiagnosticsAction::Loaded`].
    Read,
}

impl DiagnosticsEffect {
    /// The action reporting this effect failing with `reason`.
    #[must_use]
    pub fn failed(self, reason: String) -> DiagnosticsAction {
        match self {
            Self::Read => DiagnosticsAction::Loaded(Err(reason)),
        }
    }
}

/// The page's state: the last snapshot, and whether a newer one is being read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticsScreen {
    shown: Loadable<Box<DiagnosticsSnapshot>>,
    reading: bool,
}

impl Default for DiagnosticsScreen {
    fn default() -> Self {
        Self {
            shown: Loadable::Loading,
            reading: false,
        }
    }
}

impl DiagnosticsScreen {
    /// Apply `action`; pure, as [`super::state::AppState::update`] is.
    pub fn update(&mut self, action: DiagnosticsAction) -> Vec<Effect> {
        match action {
            DiagnosticsAction::Read if self.reading => Vec::new(),
            DiagnosticsAction::Read => {
                self.reading = true;
                vec![Effect::Diagnostics(DiagnosticsEffect::Read)]
            }
            DiagnosticsAction::Loaded(result) => {
                self.reading = false;
                self.shown = match result {
                    Ok(snapshot) => Loadable::Ready(snapshot),
                    Err(reason) => Loadable::Failed(reason),
                };
                Vec::new()
            }
        }
    }
}

/// Draw the page into `area`.
pub fn render(frame: &mut Frame, area: Rect, screen: &DiagnosticsScreen, title: &'static str) {
    let block = Block::default().borders(Borders::ALL).title(title);
    let snapshot = match &screen.shown {
        Loadable::Ready(snapshot) => snapshot,
        Loadable::Loading => {
            let line = Line::from("Reading…".fg(Color::DarkGray));
            return frame.render_widget(Text::from(line), block.inner(area));
        }
        Loadable::Failed(reason) => {
            let lines = vec![
                Line::from("Nothing to show.".fg(Color::Red)),
                reason.clone().into(),
            ];
            return frame.render_widget(Text::from(lines), block.inner(area));
        }
    };
    let mut section = String::new();
    let rows = snapshot.rows().into_iter().map(|row| {
        let first = row.section != section;
        section.clone_from(&row.section);
        let heading = if first { row.section } else { String::new() };
        Row::new([heading.bold(), row.name.into(), row.value.into()])
    });
    let widths = [
        Constraint::Length(10),
        Constraint::Length(24),
        Constraint::Min(20),
    ];
    frame.render_widget(Table::new(rows, widths).block(block), area);
}

#[cfg(test)]
mod tests;
