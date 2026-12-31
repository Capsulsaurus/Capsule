use std::process::{Command, ExitCode};

use super::*;

/// Set for the process that crashes, to how it does.
const HOW: &str = "CAPSULE_TEST_CRASH";

/// The process that [`crashed`] starts. By itself it does nothing.
#[test]
fn crashes() {
    let Ok(how) = std::env::var(HOW) else {
        return;
    };
    install().unwrap();
    let ending = guard(|| {
        let caption = String::from("\u{e9} private");
        let fault = || caption[1..].len();
        if how == "whole" {
            fault();
        }
        let _ = catch_unwind(AssertUnwindSafe(fault));
        Ending {
            json: false,
            failure: None,
        }
    });
    let failed = ending.failure.is_some();
    assert_eq!(ending.report() == ExitCode::SUCCESS, !failed);
    std::process::exit(i32::from(failed));
}

/// The status and stderr of a process that panics.
fn crashed(how: &str, backtrace: &str) -> (Option<i32>, String) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash::tests::crashes", "--nocapture"])
        .env(HOW, how)
        .env("NO_COLOR", "1")
        .env("RUST_BACKTRACE", backtrace)
        .output()
        .unwrap();
    (out.status.code(), String::from_utf8(out.stderr).unwrap())
}

#[test]
fn a_crash_is_one_sentence_without_the_text_of_the_panic() {
    let (status, stderr) = crashed("whole", "0");
    assert_eq!(status, Some(1), "{stderr}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(
        stderr.starts_with("Error: Capsule stopped because of a fault of its own, in "),
        "{stderr}"
    );
    assert!(stderr.contains("crash/tests.rs:"), "{stderr}");
}

#[test]
fn a_panic_that_was_caught_is_told_at_the_end_of_the_run() {
    let (status, stderr) = crashed("caught", "0");
    assert_eq!(status, Some(0), "{stderr}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.contains("and went on."), "{stderr}");
}

#[tokio::test]
async fn a_task_that_panicked_is_told_without_its_text() {
    let caption = String::from("private");
    let task = tokio::spawn(async move { panic!("{caption}") });
    let error = task.await.unwrap_err();
    assert!(error.to_string().contains("private"), "{error}");
    assert!(!of_task(&error).contains("private"));
}

#[test]
fn the_report_of_a_panic_is_printed_when_it_is_asked_for() {
    let (_, stderr) = crashed("whole", "1");
    assert!(stderr.contains("panicked"), "{stderr}");
    let last = stderr.lines().last().unwrap();
    assert!(last.starts_with("Error: Capsule stopped"), "{stderr}");
}
