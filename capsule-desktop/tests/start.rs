//! The `capsule-desktop` binary on a display that is no screen (`mise run test-desktop`): it starts,
//! and does what its arguments ask. What its log says is what is seen of it from outside.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, ChildStderr, Command, Stdio};

use capsule_app::recent::Recent;
use capsule_desktop::library::{self, Step};
use capsule_library::lifecycle::Workspace;
use tempfile::TempDir;
use uuid::Uuid;

struct Running {
    child: Child,
    /// Where it keeps its log and its list of opened libraries.
    _state: TempDir,
    log: BufReader<ChildStderr>,
}

impl Running {
    fn start(folders: &[&Path]) -> Self {
        Self::start_in(Path::new("."), folders)
    }

    /// As from a terminal that is in the folder `from`.
    fn start_in(from: &Path, folders: &[&Path]) -> Self {
        Self::start_with(TempDir::new().expect("a folder for its log"), from, folders)
    }

    /// [`start_in`](Self::start_in), with what is in `state` already.
    fn start_with(state: TempDir, from: &Path, folders: &[&Path]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_capsule-desktop"))
            .args(folders)
            .current_dir(from)
            // Without a session bus the app never hands its folders to one that already runs.
            .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
            .env("RUST_LOG", "capsule_desktop=debug")
            .env("XDG_STATE_HOME", state.path())
            .env("XDG_DATA_HOME", state.path())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the app is started");
        let log = BufReader::new(child.stderr.take().expect("its log is read"));
        Self {
            child,
            _state: state,
            log,
        }
    }

    /// Read the log up to the line that holds `text`. An app that ended has no such line, and
    /// nextest ends a test that waits for ever.
    fn wait_for(&mut self, text: &str) -> String {
        self.wait_for_after(text, &mut String::new())
    }

    /// [`wait_for`](Self::wait_for), with the lines before that one added to `seen`.
    fn wait_for_after(&mut self, text: &str, seen: &mut String) -> String {
        loop {
            let mut line = String::new();
            let read = self.log.read_line(&mut line).expect("the log is text");
            assert!(read > 0, "the app ended before {text:?}: {seen}");
            if line.contains(text) {
                return line;
            }
            seen.push_str(&line);
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_app_starts_and_shows_a_window() {
    let mut app = Running::start(&[]);
    app.wait_for("window shown");
    assert!(app.child.try_wait().unwrap().is_none(), "it still runs");
}

#[test]
fn each_folder_it_is_given_is_opened_in_a_window() {
    let scratch = [TempDir::new().unwrap(), TempDir::new().unwrap()];
    let mut app = Running::start(&[scratch[0].path(), scratch[1].path()]);
    app.wait_for("window shown");
    app.wait_for("window shown");
    // The folders are looked at together, so either is the first.
    let looked = [
        app.wait_for("a folder was chosen"),
        app.wait_for("a folder was chosen"),
    ];
    for folder in &scratch {
        let path = folder.path().to_str().unwrap();
        let named = looked.iter().any(|line| line.contains(path));
        assert!(named, "{path} is not in {looked:?}");
    }
}

#[test]
fn a_folder_is_looked_for_from_where_the_app_is_started() {
    let scratch = TempDir::new().unwrap();
    let from = scratch.path().canonicalize().unwrap();
    let mut app = Running::start_in(&from, &[Path::new("library")]);
    let chosen = app.wait_for("a folder was chosen");
    let whole = from.join("library");
    assert!(chosen.contains(whole.to_str().unwrap()), "{chosen}");
}

/// The list that the app and the CLI share, in `state`.
fn list_in(state: &TempDir) -> Recent {
    Recent::new(state.path().join("capsulecli/recent-libraries.json"))
}

#[test]
fn the_last_library_is_opened_at_start_where_that_is_chosen() {
    let scratch = TempDir::new().unwrap();
    let last = scratch.path().canonicalize().unwrap().join("Photos");
    drop(library::enter(&last, Step::Create, "correct horse").unwrap());
    let id = Workspace::library_id(&last).unwrap().unwrap();
    let state = TempDir::new().unwrap();
    list_in(&state).note(id, &last);
    list_in(&state).open_last(true).unwrap();
    let mut app = Running::start_with(state, Path::new("."), &[]);
    let opened = app.wait_for("the last library is opened");
    assert!(opened.contains(&id.to_string()), "{opened}");
    assert!(!opened.contains("Photos"), "the folder is not logged");
}

#[test]
fn a_folder_that_is_given_goes_before_the_last_library() {
    let scratch = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    list_in(&state).note(Uuid::now_v7(), &scratch.path().join("last"));
    list_in(&state).open_last(true).unwrap();
    let given = scratch.path().canonicalize().unwrap().join("given");
    let mut app = Running::start_with(state, Path::new("."), &[&given]);
    let mut seen = String::new();
    let chosen = app.wait_for_after("a folder was chosen", &mut seen);
    assert!(chosen.contains(given.to_str().unwrap()), "{chosen}");
    assert!(!seen.contains("the last library is opened"), "{seen}");
}
