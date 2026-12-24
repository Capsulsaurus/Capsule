use capsule_sdk::diagnostics::{TransferTally, snapshot};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::*;
use crate::cache::{PathFlags, path_plan, path_snapshot};
use crate::tui::driver::frame_text;
use crate::tui::state::{Action, AppState, Screen};
use crate::tui::view;

fn metered() -> Box<DiagnosticsSnapshot> {
    let source = capsule_sdk::cache_budget::DesktopConnectionClass::new();
    let flags = PathFlags {
        cost: Some(capsule_sdk::net::path::PathCost::Metered),
        ..PathFlags::default()
    };
    Box::new(snapshot(
        &path_snapshot(&source, flags),
        &path_plan(&source, flags),
        TransferTally::default(),
    ))
}

#[test]
fn one_read_runs_at_a_time_and_the_last_answer_stays_until_the_next() {
    let mut screen = DiagnosticsScreen::default();
    let read = || DiagnosticsAction::Read;
    assert_eq!(screen.update(read()).len(), 1);
    assert_eq!(screen.update(read()), []);
    screen.update(DiagnosticsAction::Loaded(Ok(metered())));
    assert_eq!(screen.update(read()).len(), 1);
    assert_eq!(screen.shown, Loadable::Ready(metered()));
    screen.update(DiagnosticsEffect::Read.failed("no".to_owned()));
    assert_eq!(screen.shown, Loadable::Failed("no".to_owned()));
}

#[test]
fn the_page_names_what_waits_and_the_home_screen_does_not_name_the_page() {
    let draw = |state: &AppState| {
        let mut terminal = Terminal::new(TestBackend::new(80, 40)).expect("test terminal");
        terminal
            .draw(|frame| view::render(frame, state))
            .expect("draw on a test backend");
        frame_text(terminal.backend().buffer())
    };
    let (mut state, _) = AppState::init();
    assert!(!draw(&state).contains("F12"), "the page is hidden");
    state.update(Action::Open(Screen::Diagnostics));
    state.update(Action::Diagnostics(DiagnosticsAction::Loaded(
        Ok(metered()),
    )));
    let page = draw(&state);
    assert!(page.contains("preview, original (cost)"), "{page}");
    assert!(page.contains("Integrity rejections"), "{page}");
}
