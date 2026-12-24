use std::sync::Arc;

use capsule_sdk::diagnostics::{TransferTally, snapshot};
use capsule_sdk::net::ConnectionClass;
use capsule_sdk::net::admission::{Admission, AdmissionPolicy};
use capsule_sdk::net::path::{PathMonitor, PathSample};
use capsule_sdk::upload::queue::LaneWindows;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::*;
use crate::tui::driver::frame_text;
use crate::tui::state::{Action, AppState, Screen};
use crate::tui::view;

fn metered() -> Box<DiagnosticsSnapshot> {
    let path = PathMonitor::new(
        PathSample::from_class(ConnectionClass::Metered),
        LaneWindows::default(),
    );
    let admission = Admission::new(Arc::new(path), AdmissionPolicy::default());
    Box::new(snapshot(&admission, TransferTally::default()))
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
    // Tall enough for the servers other tests of this process have talked to.
    let draw = |state: &AppState| {
        let mut terminal = Terminal::new(TestBackend::new(80, 400)).expect("test terminal");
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
