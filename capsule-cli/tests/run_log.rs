//! The log of a run of `capsule`, and that the terminal shows none of it (design/client-logs).
//!
//! Linux only: a scratch folder can stand in for the state directory there, by `XDG_STATE_HOME`.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, reason = "the helpers of a test")]

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use capsule_core::crypto::primitives::Argon2Params;
use capsule_library::lifecycle::Workspace;
use serde_json::Value;
use tempfile::TempDir;

const PASSPHRASE: &str = "run-log-passphrase";

const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// A home with a library of one photo, and a photo beside it.
struct Home {
    dir: TempDir,
    asset: String,
}

impl Home {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let photo = dir.path().join("first.jpg");
        fs::write(&photo, b"\xFF\xD8\xFF\xD9 the first").unwrap();
        fs::create_dir(dir.path().join("more")).unwrap();
        fs::write(
            dir.path().join("more/second.jpg"),
            b"\xFF\xD8\xFF\xD9 the second",
        )
        .unwrap();
        let library = dir.path().join("library");
        let mut ws =
            Workspace::create_with_params(&library, PASSPHRASE.as_bytes(), FAST_KDF).unwrap();
        let album = ws.create_album("Album").unwrap();
        let asset = ws.import_asset(album, &photo).unwrap().to_string();
        Self { dir, asset }
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).to_str().unwrap().to_owned()
    }

    /// Run `capsule` with `args`, and `log` as `RUST_LOG`, with the passphrase on stdin.
    fn run(&self, args: &[&str], log: Option<&str>) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_capsule"));
        command
            .args(args)
            .env("NO_COLOR", "1")
            .env("HOME", self.dir.path())
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("XDG_CACHE_HOME", self.path("cache"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env_remove("RUST_LOG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(log) = log {
            command.env("RUST_LOG", log);
        }
        let mut child = command.spawn().unwrap();
        // A command that reads no passphrase may have ended.
        let _ = writeln!(child.stdin.take().unwrap(), "{PASSPHRASE}");
        child.wait_with_output().unwrap()
    }

    /// The files of the logs, in the order that their runs started.
    fn logs(&self) -> Vec<PathBuf> {
        let Ok(months) = fs::read_dir(self.path("state/capsule/logs/cli")) else {
            return Vec::new();
        };
        let mut found: Vec<_> = months
            .flat_map(|month| fs::read_dir(month.unwrap().path()).unwrap())
            .map(|entry| entry.unwrap().path())
            .collect();
        // The id of a run is in the order of time as well.
        found.sort();
        found
    }

    fn import(&self, log: Option<&str>, more: &[&str]) -> Output {
        let (source, library) = (self.path("more"), self.path("library"));
        let mut args = vec!["import", &source, "--library", &library];
        args.push("--passphrase-stdin");
        args.extend(more);
        self.run(&args, log)
    }
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

fn lines(log: &Path) -> Vec<Value> {
    fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is an object"))
        .collect()
}

/// Whether `shown` has a line of the log: one names the level of the event.
fn has_log(shown: &str) -> bool {
    ["TRACE ", "DEBUG ", "INFO ", "WARN ", "ERROR "]
        .iter()
        .any(|level| shown.contains(level))
}

#[test]
fn a_run_shows_its_output_and_logs_to_a_file_of_its_own() {
    let home = Home::new();
    let out = home.import(None, &[]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert!(!has_log(stdout) && !has_log(stderr), "{stdout}\n{stderr}");
    // Progress and result are apart.
    assert!(stderr.contains("Importing…"), "{stderr}");
    assert!(stderr.contains("second.jpg"), "{stderr}");
    assert!(!stdout.contains("Importing…"), "{stdout}");
    assert!(!stdout.is_empty());

    home.import(None, &[]);
    let logs = home.logs();
    assert_eq!(logs.len(), 2, "one for each run");
    for log in &logs {
        let lines = lines(log);
        let first = &lines[0]["fields"];
        assert_eq!(first["message"], "the run started");
        assert_eq!(first["client"], "cli");
        assert_eq!(first["command"], "import");
        let name = log.file_name().unwrap().to_str().unwrap();
        assert!(name.contains(first["run"].as_str().unwrap()), "{name}");
        let last = &lines.last().unwrap()["fields"];
        assert_eq!(last["message"], "the run ended");
        assert_eq!(last["exit_status"], 0);
    }
}

#[test]
fn verbose_and_rust_log_show_the_log_on_stderr() {
    let home = Home::new();
    let library = home.path("library");
    let info = ["library", "info", &library];
    let shown = |out: &Output| {
        assert!(out.status.success());
        assert!(!has_log(text(&out.stdout)));
        has_log(text(&out.stderr))
    };
    assert!(!shown(&home.run(&info, None)));
    assert!(shown(
        &home.run(&[&info[..], &["--verbose"]].concat(), None)
    ));
    assert!(shown(&home.run(&info, Some("debug"))));
    // What is shown is chosen, and the file holds INFO all the same.
    assert!(!shown(&home.run(&info, Some("off"))));
    assert!(lines(home.logs().last().unwrap()).len() >= 2);
}

#[test]
fn a_failure_names_its_log() {
    let home = Home::new();
    let missing = home.path("missing");

    let out = home.run(&["library", "info", &missing], None);
    assert!(!out.status.success());
    let log = home.logs().pop().unwrap();
    let last = text(&out.stderr).lines().last().unwrap();
    assert_eq!(last, format!("The log of this run is {}", log.display()));
    let logged = lines(&log);
    assert!(
        logged
            .iter()
            .any(|line| line["level"] == "ERROR"
                && line["fields"]["message"] == "the command failed"),
        "{logged:?}"
    );
    assert_eq!(logged.last().unwrap()["fields"]["exit_status"], 1);

    let out = home.run(&["library", "info", &missing, "--json"], None);
    let log = home.logs().pop().unwrap();
    let last: Value = serde_json::from_str(text(&out.stderr).lines().last().unwrap()).unwrap();
    assert_eq!(last["error"]["log"], log.to_str().unwrap());
}

#[test]
fn help_and_a_wrong_command_line_leave_no_log() {
    let home = Home::new();
    home.run(&["--help"], None);
    home.run(&["no-such-command"], None);
    home.run(&["--verbose"], None);
    assert!(home.logs().is_empty());
}

#[test]
fn a_run_that_cannot_log_says_so_once_and_does_its_work() {
    let home = Home::new();
    // A file where the folder would be.
    fs::write(home.path("state"), b"").unwrap();
    let out = home.import(None, &["--json"]);
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        stderr.matches("This run writes no log").count(),
        1,
        "{stderr}"
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["imported"], 1, "{report}");

    // Nor does a failure name one.
    let out = home.run(&["library", "info", &home.path("missing")], None);
    assert!(!text(&out.stderr).contains("The log of this run is"));
}

#[test]
fn a_file_that_stays_behind_is_in_the_report_and_no_warning_is_shown() {
    let home = Home::new();
    fs::write(home.path("more/empty.jpg"), b"").unwrap();
    let out = home.import(None, &[]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    let warned = lines(&home.logs()[0])
        .iter()
        .filter(|line| line["level"] == "WARN")
        .count();
    assert!(warned > 0, "the import warns in its log");
    assert!(!has_log(stdout) && !has_log(stderr), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("empty.jpg (not imported: empty"),
        "{stderr}"
    );
    assert!(stdout.contains("is empty (0 bytes"), "{stdout}");
}

/// Neither the log on stderr nor the word that there is no file may end the process.
#[test]
fn a_closed_stderr_and_no_file_stop_nothing() {
    let home = Home::new();
    fs::write(home.path("state"), b"").unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = Command::new(env!("CARGO_BIN_EXE_capsule"))
        .args(["library", "rebuild", &home.path("library"), "--verbose"])
        .env("HOME", home.dir.path())
        .env("XDG_STATE_HOME", home.path("state"))
        .env("RUST_LOG", "debug")
        .stdout(Stdio::null())
        .stderr(writer)
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
}

/// The events of the log of the last run.
fn last_messages(home: &Home) -> Vec<Value> {
    lines(home.logs().last().unwrap())
}

#[test]
fn the_log_of_an_import_does_not_grow_with_the_files_that_went_well() {
    let count = |files: u8| {
        let home = Home::new();
        for n in 1..files {
            let bytes = [b"\xFF\xD8\xFF\xD9".as_slice(), &[n; 9]].concat();
            fs::write(home.path(&format!("more/{n}.jpg")), bytes).unwrap();
        }
        let out = home.import(None, &["--json"]);
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["imported"], files, "{report}");
        // Each of these files does not decode, which is a WARN of its own.
        let logged = last_messages(&home);
        logged.iter().filter(|line| line["level"] == "INFO").count()
    };
    assert_eq!(count(1), count(30), "an event for each file is DEBUG");
}

#[test]
fn a_file_that_is_not_imported_is_named_in_the_log() {
    let home = Home::new();
    fs::write(home.path("more/empty.jpg"), b"").unwrap();
    fs::copy(home.path("first.jpg"), home.path("more/again.jpg")).unwrap();
    home.import(None, &[]);
    let logged = last_messages(&home);
    let named = |name: &str| {
        logged.iter().any(|line| {
            line["fields"]["path"]
                .as_str()
                .is_some_and(|path| path.ends_with(name))
        })
    };
    assert!(named("empty.jpg"), "{logged:#?}");
}

/// What a person typed is in no log, at any level that this program has.
#[test]
fn no_secret_and_no_caption_is_logged() {
    let home = Home::new();
    let library = home.path("library");
    let all = Some("trace");
    let caption = "A-CAPTION-NOBODY-LOGS";
    let label = "a-label-nobody-logs";
    for args in [
        vec!["edit", "caption", caption, "--asset", &home.asset],
        vec!["label", "add", label, "--asset", &home.asset],
        vec!["search", "query", caption],
        vec!["show", &home.asset],
    ] {
        let args = [&args[..], &["--library", &library, "--passphrase-stdin"]].concat();
        let out = home.run(&args, all);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
    }
    home.import(all, &[]);
    let logs = home.logs();
    assert_eq!(logs.len(), 5);
    for log in logs {
        let logged = fs::read_to_string(&log).unwrap();
        assert!(logged.contains("\"DEBUG\""), "the log is at its fullest");
        for secret in [PASSPHRASE, caption, label] {
            assert!(!logged.contains(secret), "{secret} is in {}", log.display());
        }
    }
}
