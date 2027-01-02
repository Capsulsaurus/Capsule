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
    let mut terminal = Terminal::new(TestBackend::new(80, 17)).expect("test terminal");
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
        library: None,
    }
}

/// Open the form and submit it for `library`.
fn submit(screen: &mut SyncScreen, library: &str, from_start: bool) -> Vec<Effect> {
    screen.update(SyncAction::Edit { from_start });
    screen.form.set(LIBRARY, library);
    screen.form.set(PASSPHRASE, "pw");
    screen.on_form_key(FormKey::Submit, &[])
}

#[test]
fn the_form_asks_for_one_sync_of_its_library() {
    let mut screen = SyncScreen::default();
    assert_eq!(screen.run(), None);
    assert_eq!(
        submit(&mut screen, "/lib", true),
        vec![Effect::Sync(SyncEffect::Run(SyncRequest {
            library: PathBuf::from("/lib"),
            passphrase: Secret::new("pw"),
            from_start: true,
        }))]
    );
    assert_eq!(screen.run(), Some(&Loadable::Loading));
    assert!(screen.form.secret(PASSPHRASE).is_empty(), "not kept");
    // Pressed again while the first drains: the form does not open for a second sync.
    screen.update(SyncAction::Edit { from_start: false });
    assert!(!screen.is_editing());
}

#[test]
fn a_form_needs_a_library_and_not_its_passphrase() {
    let mut screen = SyncScreen::default();
    screen.update(SyncAction::Edit { from_start: false });
    assert!(screen.on_form_key(FormKey::Submit, &[]).is_empty());
    assert_eq!(screen.invalid(), Some("Enter the library."));
    assert_eq!(screen.run(), None);
    screen.form.set(LIBRARY, "/lib");
    assert_eq!(
        screen.on_form_key(FormKey::Submit, &[]),
        [Effect::Sync(SyncEffect::Run(SyncRequest {
            library: PathBuf::from("/lib"),
            passphrase: Secret::default(),
            from_start: false,
        }))]
    );
}

/// The workspace has no lock, so no two screens may write one library at a time, whichever of them
/// began.
#[test]
fn a_sync_and_a_push_of_one_library_refuse_each_other() {
    let typed = |state: &mut AppState, text: &str| {
        for c in text.chars() {
            state.update(Action::Form(FormKey::Char(c)));
        }
        state.update(Action::Form(FormKey::Next));
        for c in "pw".chars() {
            state.update(Action::Form(FormKey::Char(c)));
        }
        state.update(Action::Form(FormKey::Submit))
    };
    let edit_push = Action::Push(crate::tui::push::PushAction::Edit);
    let edit_sync = Action::Sync(SyncAction::Edit { from_start: false });

    let mut state = on_sync();
    state.update(edit_sync.clone());
    assert_eq!(typed(&mut state, "/lib").len(), 1);
    state.update(Action::Open(Screen::Push));
    state.update(edit_push.clone());
    assert!(typed(&mut state, "/lib").is_empty());
    let notice = state.push().notice().expect("a notice");
    assert!(notice.contains("A sync of this library"), "{notice}");

    let mut state = on_sync();
    state.update(Action::Open(Screen::Push));
    state.update(edit_push);
    assert!(!typed(&mut state, "/lib").is_empty());
    state.update(Action::Back);
    state.update(edit_sync);
    assert!(typed(&mut state, "/lib").is_empty());
    let reason = state.sync().invalid().expect("a reason");
    assert!(reason.contains("A push to this library"), "{reason}");
}

#[test]
fn finished_keeps_the_outcome_and_a_new_run_can_start() {
    let mut screen = SyncScreen::default();
    submit(&mut screen, "/lib", false);
    assert!(
        screen
            .update(SyncAction::Finished(Ok(summary(3, false))))
            .is_empty()
    );
    assert_eq!(screen.run(), Some(&Loadable::Ready(summary(3, false))));
    screen.update(SyncAction::Finished(Err("no".to_owned())));
    assert_eq!(screen.run(), Some(&Loadable::Failed("no".to_owned())));
    assert_eq!(submit(&mut screen, "/lib", false).len(), 1);
}

#[test]
fn a_failed_effect_reports_the_run_failing() {
    let request = SyncRequest {
        library: PathBuf::from("/lib"),
        passphrase: Secret::new("pw"),
        from_start: false,
    };
    assert_eq!(
        SyncEffect::Run(request).failed("panicked".to_owned()),
        SyncAction::Finished(Err("panicked".to_owned()))
    );
}

/// What came into the library is said, and what did not is listed up to a bound.
#[test]
fn what_the_library_took_in_and_what_it_did_not_is_surfaced() {
    let left_out = |reason| crate::syncapply::NotApplied {
        asset: "asset".to_owned(),
        reason,
        code: None,
        detail: "why".to_owned(),
    };
    let synced = SyncSummary {
        library: Some(Box::new(crate::syncapply::LibrarySync {
            applied: 4,
            originals: 3,
            waiting: vec![left_out("awaiting_original"); NOT_APPLIED_SHOWN + 2],
            failed: vec![left_out("fetch")],
            ..Default::default()
        })),
        ..summary(1, false)
    };
    let text = summary_lines(&synced)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let count = |part: &str| text.iter().filter(|line| line.contains(part)).count();
    assert_eq!(count("4 photo(s) brought up to date, 3 original(s)"), 1);
    assert_eq!(count("awaiting_original"), NOT_APPLIED_SHOWN);
    assert_eq!(count("and 2 more"), 1);
    assert_eq!(count("  asset  fetch  why"), 1);
    assert_eq!(count("could not be brought into the library"), 1);
}

#[test]
fn sync_before_the_first_run() {
    insta::assert_snapshot!(draw(&on_sync()));
}

#[test]
fn sync_while_running() {
    let mut state = on_sync();
    state.update(Action::Sync(SyncAction::Edit { from_start: false }));
    assert!(draw(&state).contains(REMEMBERED_HINT));
    for key in [FormKey::Char('l'), FormKey::Next, FormKey::Char('p')] {
        state.update(Action::Form(key));
    }
    state.update(Action::Form(FormKey::Submit));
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
