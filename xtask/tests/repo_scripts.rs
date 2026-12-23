//! The repository's own gate scripts, run on small inputs that must pass and must fail.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository root")
        .to_path_buf()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// `scripts/locked-cargo-check.sh` over one file holding `text`.
fn locked_check(text: &str) -> Output {
    let dir = tempfile::tempdir().expect("the test sets this up");
    let file = dir.path().join("input");
    fs::write(&file, text).expect("the test sets this up");
    Command::new(root().join("scripts/locked-cargo-check.sh"))
        .arg(&file)
        .output()
        .expect("the test sets this up")
}

#[test]
fn a_cargo_call_without_locked_is_refused() {
    for text in [
        "        run: cargo build -p capsule-cli --release\n",
        "run = \"cargo clippy --workspace\"\n",
        "  \"cargo check --locked\",\n  \"cargo doc --workspace\",\n",
        "cargo +nightly nextest run -p x\n",
        "cargo build --locked -p x && cargo test -p x\n",
        "cargo nextest run -p x \\\n  --no-fail-fast\n",
        "if ! env CC=x cargo check --target y; then\n",
        "cross build -p x\n",
        "commandLine(listOf(\"cargo\", \"ndk\") +\n    listOf(\"build\"))\n",
    ] {
        let output = locked_check(text);
        assert_eq!(output.status.code(), Some(1), "passed: {text}");
        assert!(stderr(&output).contains("without --locked"), "{text}");
    }
}

#[test]
fn a_locked_call_and_text_that_calls_nothing_pass() {
    for text in [
        "cargo build --locked -p x\n",
        "cargo nextest run -p x \\\n  --locked\n",
        "# cargo build -p x\n",
        "cargo +nightly fmt --check\n",
        "cargo fetch --locked\ncargo +nightly fuzz run target\n",
        "description = \"Runs cargo check for every target\"\n",
        "commandLine(listOf(\"cargo\", \"ndk\") +\n    listOf(\"build\", \"--locked\"))\n",
    ] {
        let output = locked_check(text);
        assert!(output.status.success(), "{text}{}", stderr(&output));
    }
}

#[test]
fn every_cargo_call_in_the_repository_is_locked() {
    let output = Command::new(root().join("scripts/locked-cargo-check.sh"))
        .output()
        .expect("the test sets this up");
    assert!(output.status.success(), "{}", stderr(&output));
}
