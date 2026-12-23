//! The repository's own gate scripts, run on small inputs that must pass and must fail.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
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

const SIGNATURES: &str = ".github/cla/signatures.md";

/// A stand-in for `gh api` that answers from files named after the endpoint, and fails for one it
/// has no file for, as `gh` does when GitHub does not answer.
const FAKE_GH: &str = r#"#!/usr/bin/env bash
set -euo pipefail
shift
filter=. endpoint=
while [ $# -gt 0 ]; do
    case "$1" in
        --paginate) ;;
        --jq) filter=$2; shift ;;
        -H) shift ;;
        *) endpoint=$1 ;;
    esac
    shift
done
file="$ANSWERS/$(printf '%s' "${endpoint%%\?*}" | tr '/' '_')"
[ -f "$file" ] || { echo "no answer for $endpoint" >&2; exit 1; }
if [ "$filter" = . ]; then cat "$file"; else jq -r "$filter" "$file"; fi
"#;

/// GitHub as `scripts/cla-check.sh` sees it: pull request 7, by `octocat`.
struct Github(tempfile::TempDir);

impl Github {
    fn new(author: &str) -> Self {
        let github = Self(tempfile::tempdir().expect("the test sets this up"));
        let gh = github.0.path().join("gh");
        fs::write(&gh, FAKE_GH).expect("the test sets this up");
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).expect("the test sets this up");
        github.answer(
            "pulls/7",
            &serde_json::json!({
                "user": {"login": author},
                "base": {"repo": {"default_branch": "master"}},
            }),
        );
        github.answer("commits", &serde_json::json!([]));
        github.answer(
            "pulls/7/files",
            &serde_json::json!([{"filename": "src/lib.rs"}]),
        );
        github
    }

    fn write(&self, endpoint: &str, text: &str) {
        let name = format!("repos_o_r_{}", endpoint.replace('/', "_"));
        fs::write(self.0.path().join(name), text).expect("the test sets this up");
    }

    fn answer(&self, endpoint: &str, value: &serde_json::Value) {
        self.write(endpoint, &value.to_string());
    }

    /// `commit` is on the default branch, whose signature file reads `text`.
    fn merged(&self, commit: &serde_json::Value, text: &str) {
        self.answer("commits", &serde_json::json!([{"sha": "c1"}]));
        self.answer("commits/c1", commit);
        self.write(&format!("contents/{SIGNATURES}"), text);
    }

    /// The pull request holds `commit` and changes the signature file by `patch`.
    fn proposed(&self, commit: &serde_json::Value, patch: &str) {
        self.answer(
            "pulls/7/files",
            &serde_json::json!([{"filename": SIGNATURES, "patch": patch}]),
        );
        self.answer("pulls/7/commits", &serde_json::json!([{"sha": "c1"}]));
        self.answer("commits/c1", commit);
    }

    fn check(&self) -> (Option<i32>, String) {
        let path = format!(
            "{}:{}",
            self.0.path().display(),
            std::env::var("PATH").expect("the test sets this up")
        );
        let output = Command::new(root().join("scripts/cla-check.sh"))
            .args(["o/r", "7"])
            .env("PATH", path)
            .env("ANSWERS", self.0.path())
            .output()
            .expect("the test sets this up");
        (output.status.code(), stderr(&output))
    }
}

const LINE: &str = "- octocat agrees to CLA.md, 2026-01-31";
const PATCH: &str = "@@ -1,2 +1,3 @@\n ## Signatures\n \n+- octocat agrees to CLA.md, 2026-01-31";

/// The commit that signs, as GitHub describes it.
fn signature() -> serde_json::Value {
    serde_json::json!({
        "author": {"login": "Octocat"},
        "parents": [{"sha": "p"}],
        "commit": {
            "message": "docs(cla): I agree to the Capsule CLA, 2026-01-31\n\nbody",
            "verification": {"verified": true},
        },
        "files": [{"filename": SIGNATURES, "patch": PATCH}],
    })
}

/// [`signature`] with the value at `pointer` replaced.
fn signature_but(pointer: &str, value: serde_json::Value) -> serde_json::Value {
    let mut commit = signature();
    *commit
        .pointer_mut(pointer)
        .expect("the pointer names a field") = value;
    commit
}

/// Every way a commit can fall short of a signature.
fn not_signatures() -> Vec<(&'static str, serde_json::Value)> {
    vec![
        (
            "someone else's commit",
            signature_but("/author/login", "mallory".into()),
        ),
        (
            "an unverified commit",
            signature_but("/commit/verification/verified", false.into()),
        ),
        (
            "a message that does not agree",
            signature_but("/commit/message", "docs(cla): add myself".into()),
        ),
        (
            "a message with another date",
            signature_but(
                "/commit/message",
                "docs(cla): I agree to the Capsule CLA, 2026-02-01".into(),
            ),
        ),
        (
            "a commit that changes more",
            signature_but(
                "/files",
                serde_json::json!([{"filename": SIGNATURES, "patch": PATCH}, {"filename": "x"}]),
            ),
        ),
        (
            "a commit that removes a line",
            signature_but(
                "/files/0/patch",
                format!("{PATCH}\n-- hubot agrees to CLA.md, 2026-01-01").into(),
            ),
        ),
        (
            "a commit that signs for someone else too",
            signature_but(
                "/files/0/patch",
                format!("{PATCH}\n+- hubot agrees to CLA.md, 2026-01-31").into(),
            ),
        ),
    ]
}

#[test]
fn an_unsigned_author_is_refused_and_told_how_to_sign() {
    let (code, message) = Github::new("octocat").check();
    assert_eq!(code, Some(1));
    assert!(message.contains("signatures.md"), "{message}");
}

#[test]
fn the_owner_and_the_bots_need_no_signature() {
    for author in ["justin13888", "dependabot[bot]", "github-actions[bot]"] {
        assert_eq!(Github::new(author).check().0, Some(0), "{author}");
    }
}

#[test]
fn a_signature_on_the_default_branch_passes_any_pull_request() {
    let github = Github::new("octocat");
    github.merged(&signature(), &format!("## Signatures\n\n{LINE}\n"));
    assert_eq!(github.check().0, Some(0));

    github.merged(
        &signature(),
        "## Signatures\n\n- xoctocat agrees to CLA.md, 2026-01-31\n",
    );
    assert_eq!(github.check().0, Some(1), "the line was removed");

    for (what, commit) in not_signatures() {
        github.merged(&commit, &format!("{LINE}\n"));
        assert_eq!(github.check().0, Some(1), "{what}");
    }
}

#[test]
fn the_signature_itself_is_the_one_unsigned_pull_request_that_passes() {
    let github = Github::new("octocat");
    github.proposed(&signature(), PATCH);
    assert_eq!(github.check().0, Some(0));

    let rewrites_last_line = "@@ -1 +1,2 @@\n-- hubot agrees to CLA.md, 2026-01-01\n\\ No newline at end of file\n+- hubot agrees to CLA.md, 2026-01-01\n+- octocat agrees to CLA.md, 2026-01-31";
    github.proposed(
        &signature_but("/files/0/patch", rewrites_last_line.into()),
        rewrites_last_line,
    );
    assert_eq!(github.check().0, Some(0), "the last line had no newline");

    github.proposed(
        &signature(),
        &format!("{PATCH}\n-- hubot agrees to CLA.md, 2026-01-01"),
    );
    assert_eq!(github.check().0, Some(1), "another commit removed a line");

    for (what, commit) in not_signatures() {
        github.proposed(&commit, PATCH);
        assert_eq!(github.check().0, Some(1), "{what}");
    }
}

#[test]
fn an_unanswered_question_is_never_a_pass() {
    let github = Github::new("octocat");
    fs::remove_file(github.0.path().join("repos_o_r_commits")).expect("the test sets this up");
    assert_eq!(github.check().0, Some(2));

    let github = Github::new("octocat");
    github.answer("commits", &serde_json::json!([{"sha": "gone"}]));
    github.write(&format!("contents/{SIGNATURES}"), LINE);
    assert_eq!(github.check().0, Some(2));
}
