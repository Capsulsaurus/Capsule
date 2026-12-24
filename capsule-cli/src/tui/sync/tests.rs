//! Sync screen tests: the reducer runs one sync at a time and keeps its outcome, and each state
//! draws the right frame.

use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::*;
use crate::tui::driver::frame_text;
use crate::tui::state::{Action, AppState, Screen, SessionSummary};
use crate::tui::view;

fn on_sync() -> AppState {
    let (mut state, _) = AppState::init();
    state.update(Action::SessionLoaded(Ok(SessionSummary::SignedIn {
        access_token_fresh: true,
    })));
    state.update(Action::Open(Screen::Sync));
    state
}

fn draw(state: &AppState) -> String {
    let mut terminal = Terminal::new(TestBackend::new(80, 14)).expect("test terminal");
    terminal
        .draw(|frame| view::render(frame, state))
        .expect("draw on a test backend");
    frame_text(terminal.backend().buffer())
}

fn summary(applied: usize, resynced: bool) -> SyncSummary {
    SyncSummary {
        applied,
        albums: 2,
        pages: 1,
        dry_run: false,
        recovery: None,
        resynced,
        held: Vec::new(),
        unverified: Vec::new(),
    }
}

#[test]
fn run_marks_loading_and_asks_for_one_sync() {
    let mut screen = SyncScreen::default();
    assert_eq!(screen.run(), None);
    assert_eq!(
        screen.update(SyncAction::Run { from_start: true }),
        vec![Effect::Sync(SyncEffect::Run { from_start: true })]
    );
    assert_eq!(screen.run(), Some(&Loadable::Loading));
    // Pressed again while the first drains: no second sync.
    assert!(
        screen
            .update(SyncAction::Run { from_start: false })
            .is_empty()
    );
}

#[test]
fn finished_keeps_the_outcome_and_a_new_run_can_start() {
    let mut screen = SyncScreen::default();
    screen.update(SyncAction::Run { from_start: false });
    assert!(
        screen
            .update(SyncAction::Finished(Ok(summary(3, false))))
            .is_empty()
    );
    assert_eq!(screen.run(), Some(&Loadable::Ready(summary(3, false))));
    screen.update(SyncAction::Finished(Err("no".to_owned())));
    assert_eq!(screen.run(), Some(&Loadable::Failed("no".to_owned())));
    assert_eq!(
        screen.update(SyncAction::Run { from_start: false }).len(),
        1
    );
}

#[test]
fn a_failed_effect_reports_the_run_failing() {
    assert_eq!(
        SyncEffect::Run { from_start: false }.failed("panicked".to_owned()),
        SyncAction::Finished(Err("panicked".to_owned()))
    );
}

#[test]
fn sync_before_the_first_run() {
    insta::assert_snapshot!(draw(&on_sync()));
}

#[test]
fn sync_while_running() {
    let mut state = on_sync();
    state.update(Action::Sync(SyncAction::Run { from_start: false }));
    insta::assert_snapshot!(draw(&state));
}

#[test]
fn sync_up_to_date() {
    let mut state = on_sync();
    state.update(Action::Sync(SyncAction::Finished(Ok(summary(0, false)))));
    assert!(draw(&state).contains("Already up to date."));
}

#[test]
fn sync_applied_after_a_rebuilt_index() {
    let mut state = on_sync();
    state.update(Action::Sync(SyncAction::Finished(Ok(summary(7, true)))));
    insta::assert_snapshot!(draw(&state));
}

#[test]
fn sync_failed() {
    let mut state = on_sync();
    state.update(Action::Sync(SyncAction::Finished(Err(
        "Not authenticated. Run 'capsule auth login' first.".to_owned(),
    ))));
    insta::assert_snapshot!(draw(&state));
}

/// What a resync kept against the server is said, with the command that gives it back.
#[test]
fn what_a_resync_kept_is_surfaced() {
    let kept = SyncSummary {
        held: vec!["asset".to_owned()],
        ..summary(0, true)
    };
    let text: Vec<String> = summary_lines(&kept)
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
    assert!(
        text.iter()
            .any(|line| line.contains("1 asset(s) is behind")),
        "{text:?}"
    );
    assert!(
        text.iter()
            .any(|line| line.contains("capsule sync reannounce"))
    );
}

/// Assets nothing verified are said, with the command that verifies them.
#[test]
fn what_did_not_verify_is_surfaced() {
    let held = SyncSummary {
        unverified: vec![crate::syncstore::Unverified::new(
            b"asset",
            &crate::syncverify::Hold::no_library(),
        )],
        ..summary(0, false)
    };
    let text: Vec<String> = summary_lines(&held)
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
    assert!(
        text.iter()
            .any(|line| line.contains("1 synced asset(s)")
                && line.contains("capsule sync --library")),
        "{text:?}"
    );
}

/// A person who syncs in the TUI hears of a change to the recovery backup, in the CLI's words.
#[test]
fn a_change_to_the_recovery_backup_is_shown() {
    use crate::remote::{RecoveryChange, RecoveryReport};
    let shown = |change, change_effective_in| {
        let summary = SyncSummary {
            recovery: Some(RecoveryReport {
                backup: None,
                change,
                change_effective_in,
                keys_unfinished: false,
                checks: None,
            }),
            ..summary(0, false)
        };
        summary_lines(&summary)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(shown(None, None), "Already up to date.");
    assert!(shown(Some(RecoveryChange::Replaced), None).contains("was replaced"));
    assert!(shown(Some(RecoveryChange::RolledBack), None).contains("older recovery backup"));
    assert!(shown(Some(RecoveryChange::Removed), None).contains("no longer has"));
    let waiting = shown(None, Some(7 * 86_400));
    assert!(waiting.contains("in 7 days"), "{waiting}");
    assert!(waiting.contains("--cancel"), "{waiting}");
}
