//! What a long command shows while it works, through the real `capsule` binary
//! ([#2125](https://github.com/Capsulsaurus/Capsule/issues/2125)).
#![cfg(unix)]
#![expect(
    clippy::unwrap_used,
    reason = "a failed step names itself by its line, and the test ends there"
)]

mod terminal;

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use self::terminal::{is_readable, terminal};

/// How long a command may take. Less than the runner gives a test, so that a failure says what was on
/// the screen.
const BOUND: Duration = Duration::from_secs(90);

/// What takes the live line away.
const CLEARED: &str = "\r\x1b[2K";

/// A video of nearly nothing but a hole, so it takes no room and some time to read.
const LARGE: u64 = 2 << 30;

/// A home with a new library, and a folder with an empty photo and a large video.
fn home(size: u64) -> TempDir {
    let home = tempfile::tempdir().unwrap();
    let photos = home.path().join("photos");
    std::fs::create_dir(&photos).unwrap();
    std::fs::write(photos.join("empty.jpg"), []).unwrap();
    std::fs::write(photos.join("large.mp4"), b"\0\0\0\x18ftypisom").unwrap();
    let large = File::options().write(true).open(photos.join("large.mp4"));
    large.unwrap().set_len(size).unwrap();
    let library = home.path().join("library");
    let init = ["library", "init", library.to_str().unwrap()];
    let made = capsule(home.path(), &init).output().unwrap();
    assert!(made.status.success(), "{made:?}");
    home
}

fn capsule(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_capsule"));
    command
        .args(args)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "off")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"));
    command
}

fn dry_run(home: &Path, more: &[&str]) -> Command {
    let (photos, library) = (home.join("photos"), home.join("library"));
    let args = [
        "import",
        photos.to_str().unwrap(),
        "--library",
        library.to_str().unwrap(),
        "--dry-run",
    ];
    capsule(home, &[&args, more].concat())
}

/// Run `command` at a terminal of `columns`, and give what was written there. It is interrupted, as by
/// Ctrl-C, once `until` was. With `typed`, standard input gives that and is no terminal.
fn at_a_terminal(
    mut command: Command,
    columns: u16,
    until: Option<&str>,
    typed: Option<&str>,
) -> (String, ExitStatus) {
    let (mut ours, theirs) = terminal();
    let size = libc::winsize {
        ws_row: 24,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `TIOCSWINSZ` reads one `winsize` from the pointer, which outlives the call.
    let set = unsafe { libc::ioctl(ours.as_raw_fd(), libc::TIOCSWINSZ, &raw const size) };
    assert_eq!(set, 0);
    let end = || Stdio::from(theirs.try_clone().unwrap());
    let stdin = typed.map_or_else(end, |_| Stdio::piped());
    command.stdin(stdin).stdout(end()).stderr(end());
    let mut child = command.spawn().unwrap();
    if let (Some(typed), Some(mut stdin)) = (typed, child.stdin.take()) {
        writeln!(stdin, "{typed}").unwrap();
    }
    drop(command);
    drop(theirs);
    let deadline = Instant::now() + BOUND;
    let mut written = Vec::new();
    let mut buffer = [0; 4096];
    let mut until = until;
    loop {
        let text = String::from_utf8_lossy(&written);
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("not done after {BOUND:?}: {text}");
        }
        if until.is_some_and(|until| text.contains(until)) {
            until = None;
            let id = libc::pid_t::try_from(child.id()).unwrap();
            // SAFETY: it only sends a signal, to the child that was not waited for yet.
            assert_eq!(unsafe { libc::kill(id, libc::SIGINT) }, 0);
        }
        if is_readable(&ours) {
            let Ok(read @ 1..) = ours.read(&mut buffer) else {
                break;
            };
            written.extend_from_slice(&buffer[..read]);
        }
    }
    let written = String::from_utf8(written).unwrap();
    assert_eq!(until, None, "it never came: {written}");
    (written, child.wait().unwrap())
}

/// The lines a person sees when all of `written` is on the screen.
fn screen(written: &str) -> Vec<String> {
    let lines = written.split('\n').map(|line| {
        let line = line.rsplit(CLEARED).next().unwrap();
        line.trim_end_matches('\r').to_owned()
    });
    lines.collect()
}

/// Every live line that was drawn.
fn drawn(written: &str) -> Vec<&str> {
    let lines = written.split(CLEARED).skip(1);
    lines
        .map(|line| line.split(['\r', '\n']).next().unwrap())
        .filter(|line| {
            // A line of the report can start with a dash too.
            let what = line.trim_start_matches(['|', '/', '-', '\\']);
            [
                " Listing",
                " Looking",
                " Checking",
                " Reading",
                " Comparing",
                " Importing",
            ]
            .iter()
            .any(|title| what.starts_with(title))
        })
        .collect()
}

#[test]
fn a_dry_run_shows_how_far_it_is_and_leaves_nothing_of_it() {
    let home = home(LARGE);
    let (written, status) = at_a_terminal(dry_run(home.path(), &[]), 100, None, None);
    assert!(status.success(), "{status}: {written}");
    let drawn = drawn(&written);
    let checking = drawn
        .iter()
        .find(|line| line.contains("Checking files [") && line.contains("large.mp4"));
    let checking = checking.unwrap_or_else(|| panic!("{drawn:?}"));
    assert!(checking.contains("of 2 files"), "{checking}");
    assert!(checking.contains("of 2 GiB"), "{checking}");
    let left = screen(&written);
    assert!(
        !left.iter().any(|line| line.contains("Checking files")),
        "{left:?}"
    );
    assert!(
        left.iter()
            .any(|line| line.contains("1 file (2 GiB) would be imported")),
        "{left:?}"
    );
}

/// What is printed in the meantime has lines of its own.
#[test]
fn an_import_goes_on_showing_it_below_what_it_prints() {
    let home = home(40 << 20);
    let (photos, library) = (home.path().join("photos"), home.path().join("library"));
    let args = [
        "import",
        photos.to_str().unwrap(),
        "--library",
        library.to_str().unwrap(),
        "--passphrase-stdin",
    ];
    let import = capsule(home.path(), &args);
    let (written, _) = at_a_terminal(import, 200, None, Some("a passphrase"));
    let importing = drawn(&written);
    let importing = importing.iter().filter(|line| line.contains("Importing ["));
    assert!(importing.count() > 0, "{written}");
    let left = screen(&written);
    assert!(
        !left.iter().any(|line| line.contains("Importing [")),
        "{left:?}"
    );
    let empty = left.iter().filter(|line| line.contains("empty.jpg"));
    let empty: Vec<_> = empty.collect();
    assert!(!empty.is_empty(), "{left:?}");
    assert!(
        empty.iter().all(|line| !line.contains(" files \u{b7} ")),
        "{empty:?}"
    );
}

/// #2157: Ctrl-C also ends the `tee` that an import is piped into. The report is told on the terminal
/// then, and is in a file that is named there.
#[test]
fn the_report_of_an_import_outlives_what_it_is_piped_into() {
    let home = home(0);
    let (photos, library) = (home.path().join("photos"), home.path().join("library"));
    let args = [
        "import",
        photos.to_str().unwrap(),
        "--library",
        library.to_str().unwrap(),
        "--passphrase-stdin",
    ];
    let mut import = capsule(home.path(), &args);
    import
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = import.spawn().unwrap();
    // Nobody reads it from here on.
    drop(child.stdout.take());
    writeln!(child.stdin.take().unwrap(), "a passphrase").unwrap();
    let ended = child.wait_with_output().unwrap();
    let told = String::from_utf8(ended.stderr).unwrap();
    assert_eq!(
        ended.status.code(),
        Some(8),
        "an empty photo is left: {told}"
    );
    let (_, report) = told.split_once("its report follows here.\n").expect(&told);
    assert!(report.contains("Needs attention:"), "{told}");
    let (_, named) = told.split_once("The whole report is in ").expect(&told);
    let file = named.split_once(".report.txt").unwrap().0;
    let kept = std::fs::read_to_string(format!("{file}.report.txt")).unwrap();
    let begins = report.lines().next().unwrap();
    assert!(
        kept.contains(begins) && kept.contains("empty.jpg"),
        "{kept}"
    );
    assert!(kept.contains("Every file:"), "{kept}");
}

#[test]
fn a_narrow_window_gets_lines_that_fit() {
    let home = home(LARGE);
    let (written, status) = at_a_terminal(dry_run(home.path(), &[]), 40, None, None);
    assert!(status.success(), "{status}: {written}");
    let drawn = drawn(&written);
    assert!(!drawn.is_empty(), "{written}");
    for line in drawn {
        assert!(line.chars().count() < 40, "{line}");
    }
}

#[test]
fn an_interrupt_takes_the_line_away() {
    let home = home(LARGE);
    let until = Some("Checking files [");
    let (written, status) = at_a_terminal(dry_run(home.path(), &[]), 100, until, None);
    assert_eq!(status.code(), Some(130), "{written}");
    assert_eq!(screen(&written).last().unwrap(), "", "{written}");
}

/// How many bytes wait in `pipe` for somebody to read them.
fn waiting(pipe: &impl std::os::fd::AsRawFd) -> libc::c_int {
    let mut bytes = 0;
    // SAFETY: `FIONREAD` writes one integer to the pointer, which outlives the call.
    let asked = unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &raw mut bytes) };
    assert_eq!(asked, 0);
    bytes
}

#[test]
fn an_interrupt_ends_a_command_whose_output_nobody_reads() {
    let home = home(0);
    // Their report is larger than a pipe.
    for at in 0..1_500 {
        let photo = home.path().join(format!("photos/{at}.jpg"));
        std::fs::write(photo, at.to_string()).unwrap();
    }
    let mut command = dry_run(home.path(), &["--json"]);
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    let unread = child.stdout.take().unwrap();
    let deadline = Instant::now() + BOUND;
    let mut wait_until = |what: &str, is_so: &mut dyn FnMut(&mut std::process::Child) -> bool| {
        while !is_so(&mut child) {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                panic!("not {what} after {BOUND:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    // It stops growing when the pipe is full, which not every system makes as large.
    let mut before = 0;
    wait_until("held up", &mut |_| {
        let now = waiting(&unread);
        let is_full = now > 0 && now == before;
        before = now;
        is_full
    });
    let mut status = None;
    let mut is_told = false;
    wait_until("ended", &mut |child| {
        if !std::mem::replace(&mut is_told, true) {
            let id = libc::pid_t::try_from(child.id()).unwrap();
            // SAFETY: it only sends a signal, to the child that was not waited for yet.
            assert_eq!(unsafe { libc::kill(id, libc::SIGINT) }, 0);
        }
        status = child.try_wait().unwrap();
        status.is_some()
    });
    assert_eq!(status.unwrap().code(), Some(130));
    drop(unread);
}

#[test]
fn without_a_terminal_nothing_is_drawn_and_events_come_when_asked_for() {
    let home = home(LARGE);
    let plain = dry_run(home.path(), &[]).output().unwrap();
    let said = String::from_utf8(plain.stderr).unwrap();
    assert!(!said.contains('\x1b') && !said.contains('\r'), "{said}");
    assert!(plain.status.success(), "{said}");

    let asked = ["--json", "--progress", "json"];
    let events = dry_run(home.path(), &asked).output().unwrap();
    let report: serde_json::Value = serde_json::from_slice(&events.stdout).unwrap();
    assert!(report.is_object());
    let said = String::from_utf8(events.stderr).unwrap();
    let events: Vec<serde_json::Value> = said
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {said}")))
        .collect();
    let checking = events.iter().find(|event| event["phase"] == "checking");
    let checking = checking.unwrap_or_else(|| panic!("{said}"));
    assert_eq!(checking["total"]["bytes"], LARGE);
}
