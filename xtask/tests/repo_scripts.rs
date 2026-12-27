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
        "echo ok && cargo build -p x\n",
        "    echo ok; cargo build -p x\n",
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
        "echo \"run cargo build -p x\"\n",
        "true || { echo \"cargo build -p x failed\"; exit 1; }\n",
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

/// Writes `script` as the command `name` in `dir`.
fn executable(dir: &Path, name: &str, script: &str) {
    let path = dir.join(name);
    fs::write(&path, script).expect("the test sets this up");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("the test sets this up");
}

/// Runs `script` with the commands in `fakes` ahead of the real ones, and returns its exit code and
/// what it said. The fakes find their answers in the same directory, as `$ANSWERS`.
fn run_with_fakes(script: &Path, args: &[&str], fakes: &Path) -> (Option<i32>, String) {
    let path = format!(
        "{}:{}",
        fakes.display(),
        std::env::var("PATH").expect("the test sets this up")
    );
    let output = Command::new(script)
        .args(args)
        .current_dir(root())
        .env("PATH", path)
        .env("ANSWERS", fakes)
        .output()
        .expect("the test sets this up");
    (output.status.code(), stderr(&output))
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
        -H | -f) shift ;;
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
        executable(github.0.path(), "gh", FAKE_GH);
        github.answer(
            "pulls/7",
            &serde_json::json!({
                "user": {"login": author},
                "base": {"repo": {"default_branch": "master"}},
            }),
        );
        github.answer("commits", &serde_json::json!([]));
        github.answer("commits/c1/pulls", &serde_json::json!([signing_pull()]));
        github.answer("pulls/7/commits", &serde_json::json!([{"sha": "c1"}]));
        github.answer("issues/7/events", &serde_json::json!([]));
        github.answer("pulls/5/commits", &serde_json::json!([{"sha": "c1"}]));
        github.answer("issues/5/events", &serde_json::json!([{"event": "merged"}]));
        github.signed_by("web-flow", true);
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

    /// The key that signed the commit is `login`'s, or GitHub's own.
    fn signed_by(&self, login: &str, github: bool) {
        self.signature(&serde_json::json!({
            "isValid": true, "wasSignedByGitHub": github, "signer": {"login": login},
        }));
    }

    fn signature(&self, signature: &serde_json::Value) {
        let answer = serde_json::json!({
            "data": {"repository": {"object": {"signature": signature}}},
        });
        fs::write(self.0.path().join("graphql"), answer.to_string())
            .expect("the test sets this up");
    }

    fn forget(&self, endpoint: &str) {
        let name = format!("repos_o_r_{}", endpoint.replace('/', "_"));
        fs::remove_file(self.0.path().join(name)).expect("the test sets this up");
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
        self.answer("commits/c1", commit);
    }

    fn check(&self) -> (Option<i32>, String) {
        run_with_fakes(
            &root().join("scripts/cla-check.sh"),
            &["o/r", "7"],
            self.0.path(),
        )
    }
}

const LINE: &str = "- octocat agrees to CLA.md, 2026-01-31";
const PATCH: &str = "@@ -1,2 +1,3 @@\n ## Signatures\n \n+- octocat agrees to CLA.md, 2026-01-31";

/// The merged pull request that brought the signature, as GitHub lists it for the commit.
fn signing_pull() -> serde_json::Value {
    serde_json::json!({
        "number": 5,
        "user": {"login": "Octocat"},
        "base": {"ref": "master", "repo": {"full_name": "O/r"}},
        "merged_at": "2026-01-31T12:00:00Z",
    })
}

/// The commit that signs, as GitHub describes it when it was made in the web editor.
fn signature() -> serde_json::Value {
    serde_json::json!({
        "author": {"login": "Octocat"},
        "committer": {"login": "web-flow"},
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
            "a commit someone else made and signed in the author's name",
            signature_but("/committer/login", "mallory".into()),
        ),
        (
            "a commit whose committer has no account",
            signature_but("/committer", serde_json::Value::Null),
        ),
        ("someone else's commit that names the author beside them", {
            let mut commit = signature_but("/author/login", "mallory".into());
            commit["commit"]["message"] = "docs(cla): I agree to the Capsule CLA, 2026-01-31\n\n\
                    Co-authored-by: octocat <octocat@users.noreply.github.com>"
                .into();
            commit
        }),
        (
            "a commit whose author has no account",
            signature_but("/author", serde_json::Value::Null),
        ),
        (
            "a merge",
            signature_but("/parents", serde_json::json!([{"sha": "p"}, {"sha": "q"}])),
        ),
        (
            "a rebase, which GitHub does not sign",
            signature_but(
                "/commit/verification",
                serde_json::json!({"verified": false, "reason": "unsigned"}),
            ),
        ),
        (
            "a commit GitHub says nothing about the verification of",
            signature_but("/commit/verification", serde_json::Value::Null),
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
    for author in [
        "justin13888",
        "dependabot[bot]",
        "github-actions[bot]",
        "capsule-release[bot]",
    ] {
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

/// GitHub's key signs a squash as readily as an edit, and names the opener of the pull request as
/// its author, so a commit by `web-flow` counts only through the pull request that brought it.
#[test]
fn a_commit_github_signed_counts_only_through_the_signers_own_pull_request() {
    let merged = || {
        let github = Github::new("octocat");
        github.merged(&signature(), LINE);
        github
    };
    assert_eq!(merged().check().0, Some(0));

    let pull_but = |pointer: &str, value: serde_json::Value| {
        let mut pull = signing_pull();
        *pull
            .pointer_mut(pointer)
            .expect("the pointer names a field") = value;
        serde_json::json!([pull])
    };
    for (what, pulls) in [
        ("no pull request brought it", serde_json::json!([])),
        (
            "a squash made in another repository, brought by someone else",
            pull_but("/user/login", "mallory".into()),
        ),
        (
            "a pull request whose opener is gone",
            pull_but("/user", serde_json::Value::Null),
        ),
        (
            "a pull request in another repository",
            pull_but("/base/repo/full_name", "mallory/r".into()),
        ),
        (
            "a pull request into another branch",
            pull_but("/base/ref", "next".into()),
        ),
        (
            "a pull request its author closed unmerged",
            pull_but("/merged_at", serde_json::Value::Null),
        ),
    ] {
        let github = merged();
        github.answer("commits/c1/pulls", &pulls);
        assert_eq!(github.check().0, Some(1), "{what}");
    }

    let github = merged();
    github.answer("pulls/5/commits", &serde_json::json!([{"sha": "original"}]));
    assert_eq!(github.check().0, Some(1), "a squash made here");
}

/// Someone else may push to the branch of a pull request the signer opened.
#[test]
fn a_commit_github_signed_must_have_been_there_when_the_pull_request_was_opened() {
    let merged = Github::new("octocat");
    merged.merged(&signature(), LINE);
    let proposed = Github::new("octocat");
    proposed.proposed(&signature(), PATCH);

    for (github, number) in [(merged, 5), (proposed, 7)] {
        let commits = format!("pulls/{number}/commits");
        let events = format!("issues/{number}/events");
        github.answer(
            "commits/c0",
            &signature_but("/commit/message", "fix: a typo".into()),
        );
        assert_eq!(github.check().0, Some(0));

        github.answer(&commits, &serde_json::json!([{"sha": "c0"}, {"sha": "c1"}]));
        assert_eq!(github.check().0, Some(1), "{number}: pushed on top");
        github.answer(&commits, &serde_json::json!([{"sha": "c1"}]));

        for event in [
            "head_ref_force_pushed",
            "base_ref_changed",
            "base_ref_force_pushed",
            "automatic_base_change_succeeded",
        ] {
            github.answer(
                &events,
                &serde_json::json!([{"event": event}, {"event": "merged"}]),
            );
            assert_eq!(github.check().0, Some(1), "{number}: {event}");
        }

        github.answer(&events, &serde_json::json!([{"id": 1}]));
        assert_eq!(github.check().0, Some(2), "{number}: an event with no name");
        github.forget(&events);
        assert_eq!(github.check().0, Some(2), "{number}: no events");
        github.forget(&commits);
        assert_eq!(github.check().0, Some(2), "{number}: no commits");
    }
}

/// A signature by the signer's own key is theirs wherever the commit was first made and whoever
/// brought it here.
#[test]
fn a_commit_the_signer_committed_counts_only_when_their_own_key_signed_it() {
    let commit = signature_but("/committer/login", "Octocat".into());
    let merged = Github::new("octocat");
    merged.merged(&commit, LINE);
    merged.answer("commits/c1/pulls", &serde_json::json!([]));
    let proposed = Github::new("octocat");
    proposed.proposed(&commit, PATCH);
    proposed.answer(
        "pulls/7/commits",
        &serde_json::json!([{"sha": "c1"}, {"sha": "c1"}]),
    );

    for github in [merged, proposed] {
        github.signed_by("Octocat", false);
        assert_eq!(github.check().0, Some(0));

        github.signed_by("mallory", false);
        assert_eq!(github.check().0, Some(1), "another account's key");
        github.signed_by("octocat", true);
        assert_eq!(github.check().0, Some(1), "GitHub's key");
        for (what, signature) in [
            ("no signature", serde_json::Value::Null),
            (
                "an invalid one",
                serde_json::json!({"isValid": false, "wasSignedByGitHub": false, "signer": {"login": "octocat"}}),
            ),
            (
                "nobody's key",
                serde_json::json!({"isValid": true, "wasSignedByGitHub": false, "signer": null}),
            ),
            (
                "nothing about GitHub's key",
                serde_json::json!({"isValid": true, "signer": {"login": "octocat"}}),
            ),
        ] {
            github.signature(&signature);
            assert_eq!(github.check().0, Some(1), "{what}");
        }

        fs::remove_file(github.0.path().join("graphql")).expect("the test sets this up");
        assert_eq!(github.check().0, Some(2), "no answer");
    }
}

#[test]
fn an_unanswered_question_is_never_a_pass() {
    let github = Github::new("octocat");
    github.forget("commits");
    assert_eq!(github.check().0, Some(2));

    let github = Github::new("octocat");
    github.merged(&signature(), LINE);
    github.forget("commits/c1/pulls");
    assert_eq!(github.check().0, Some(2));

    let github = Github::new("octocat");
    let mut commit = signature();
    commit
        .as_object_mut()
        .expect("a commit is an object")
        .remove("files");
    github.merged(&commit, LINE);
    assert_eq!(github.check().0, Some(2), "a commit without its files");

    for author in [serde_json::Value::Null, "".into()] {
        let github = Github::new("octocat");
        github.answer(
            "pulls/7",
            &serde_json::json!({
                "user": {"login": author},
                "base": {"repo": {"default_branch": "master"}},
            }),
        );
        assert_eq!(github.check().0, Some(2), "a pull request by nobody");
    }

    let github = Github::new("octocat");
    github.answer("commits", &serde_json::json!([{"sha": "gone"}]));
    github.write(&format!("contents/{SIGNATURES}"), LINE);
    assert_eq!(github.check().0, Some(2));
}

/// A stand-in for `dependable check`, which reports what the test wrote for the ecosystem, and for
/// a Gradle scan the registry, it was asked about.
const FAKE_DEPENDABLE: &str = r#"#!/usr/bin/env bash
set -euo pipefail
while [ $# -gt 0 ]; do
    case "$1" in
        --ecosystem) name=$2; shift ;;
        --config) config=$2; shift ;;
    esac
    shift
done
if [ "$name" = jvm ]; then
    if grep -q dl.google.com "$config"; then name=google; else name=central; fi
fi
cat "$ANSWERS/$name.json"
exit "$(cat "$ANSWERS/$name.status" 2>/dev/null || echo 0)"
"#;

/// A stand-in for `bun audit`, which finds nothing unless the test says it does.
const FAKE_BUN: &str = "#!/usr/bin/env bash\n[ ! -e \"$ANSWERS/bun.fails\" ]\n";

/// The advisory services as `mise-tasks/audit-deps` sees them: everything answered, nothing found.
struct Advisories(tempfile::TempDir);

impl Advisories {
    fn new() -> Self {
        let services = Self(tempfile::tempdir().expect("the test sets this up"));
        executable(services.0.path(), "dependable", FAKE_DEPENDABLE);
        executable(services.0.path(), "bun", FAKE_BUN);
        services.report("npm", 0, &[("react", "OK", &[])]);
        // Each repository knows the library the other does not.
        services.report(
            "central",
            0,
            &[("koin", "OK", &[]), ("androidx", "ERROR", &[])],
        );
        services.report(
            "google",
            0,
            &[("koin", "ERROR", &[]), ("androidx", "OK", &[])],
        );
        services
    }

    /// What a scan prints, one `(package, status, advisories)` for each dependency, and its exit code.
    fn report(&self, scan: &str, status: i32, results: &[(&str, &str, &[&str])]) {
        let results: Vec<_> = results
            .iter()
            .map(|(name, status, advisories)| {
                let advisories: Vec<_> = advisories
                    .iter()
                    .map(|id| serde_json::json!({"id": id}))
                    .collect();
                serde_json::json!({
                    "name": name, "current": "1.0.0", "status": status,
                    "vulnerabilities": advisories,
                })
            })
            .collect();
        let report = serde_json::json!({"summary": {"manifests": 1}, "results": results});
        fs::write(
            self.0.path().join(format!("{scan}.json")),
            report.to_string(),
        )
        .expect("the test sets this up");
        fs::write(
            self.0.path().join(format!("{scan}.status")),
            status.to_string(),
        )
        .expect("the test sets this up");
    }

    fn audit(&self) -> (Option<i32>, String) {
        run_with_fakes(&root().join("mise-tasks/audit-deps"), &[], self.0.path())
    }
}

#[test]
fn an_audit_that_answers_everything_and_finds_nothing_passes() {
    let (code, message) = Advisories::new().audit();
    assert_eq!(code, Some(0), "{message}");
}

#[test]
fn an_advisory_fails_the_audit_wherever_it_is_found() {
    for scan in ["npm", "central", "google"] {
        let services = Advisories::new();
        services.report(scan, 1, &[("left-pad", "VULN", &["GHSA-xxxx"])]);
        let (code, message) = services.audit();
        assert_eq!(code, Some(1), "{scan}: {message}");
        assert!(message.contains("left-pad 1.0.0: GHSA-xxxx"), "{message}");
    }
    let services = Advisories::new();
    fs::write(services.0.path().join("bun.fails"), "").expect("the test sets this up");
    assert_eq!(services.audit().0, Some(1));
}

#[test]
fn an_audit_that_could_not_answer_fails() {
    // The scan did not finish.
    let services = Advisories::new();
    services.report("npm", 2, &[("react", "OK", &[])]);
    assert_eq!(services.audit().0, Some(2));

    // It read no manifest.
    let services = Advisories::new();
    services.report("npm", 0, &[]);
    assert_eq!(services.audit().0, Some(2));

    // No registry knows a package.
    let services = Advisories::new();
    services.report("npm", 0, &[("react", "ERROR", &[])]);
    assert_eq!(services.audit().0, Some(1));

    // Neither Android repository does.
    let services = Advisories::new();
    services.report("google", 0, &[("androidx", "ERROR", &[])]);
    let (code, message) = services.audit();
    assert_eq!(code, Some(1));
    assert!(message.contains("androidx 1.0.0"), "{message}");
}

/// A stand-in for `syft scan`, whose SBOM names the crates in `$ANSWERS/crates`.
const FAKE_SYFT: &str = r#"#!/usr/bin/env bash
set -euo pipefail
out=${!#}
jq -R '{name: .}' "$ANSWERS/crates" | jq -s '{packages: .}' >"${out#spdx-json=}"
"#;

/// The files `release.yml` hands to `scripts/release-assets.sh`.
struct Release(tempfile::TempDir);

impl Release {
    fn new() -> Self {
        let release = Self(tempfile::tempdir().expect("the test sets this up"));
        executable(release.0.path(), "syft", FAKE_SYFT);
        fs::write(release.0.path().join("crates"), "capsule-core\naead\n")
            .expect("the test sets this up");
        fs::create_dir(release.dist()).expect("the test sets this up");
        release
    }

    fn dist(&self) -> PathBuf {
        self.0.path().join("dist")
    }

    /// Adds the archive `name`, holding a directory of its own name with `files`.
    fn archive(&self, name: &str, files: &[&str]) {
        let dir = self.0.path().join(name);
        fs::create_dir(&dir).expect("the test sets this up");
        for file in files {
            fs::write(dir.join(file), file).expect("the test sets this up");
        }
        let status = Command::new("tar")
            .args(["-czf", &format!("dist/{name}.tar.gz"), name])
            .current_dir(self.0.path())
            .status()
            .expect("the test sets this up");
        assert!(status.success());
    }

    fn complete(&self) -> (Option<i32>, String) {
        let dist = self.dist();
        run_with_fakes(
            &root().join("scripts/release-assets.sh"),
            &[dist.to_str().expect("the test sets this up")],
            self.0.path(),
        )
    }
}

#[test]
fn a_release_gets_an_sbom_for_each_binary_archive_and_checksums_for_every_file() {
    let release = Release::new();
    release.archive("capsule-v1", &["capsule", "LICENSE", "NOTICE"]);
    release.archive("capsule-web-v1", &["index.html", "LICENSE", "NOTICE"]);
    fs::write(release.dist().join("capsule-web-v1.sha256"), "").expect("the test sets this up");
    let (code, message) = release.complete();
    assert_eq!(code, Some(0), "{message}");

    let sums =
        fs::read_to_string(release.dist().join("SHA256SUMS")).expect("the test sets this up");
    let named: Vec<_> = sums
        .lines()
        .map(|line| line.split_once("  ").expect("the test sets this up").1)
        .collect();
    assert_eq!(
        named,
        [
            "capsule-v1.spdx.json",
            "capsule-v1.tar.gz",
            "capsule-web-v1.sha256",
            "capsule-web-v1.tar.gz"
        ]
    );
}

#[test]
fn a_release_archive_without_its_licences_or_its_crate_list_is_refused() {
    for missing in ["LICENSE", "NOTICE"] {
        let release = Release::new();
        let files: Vec<_> = ["capsule", "LICENSE", "NOTICE"]
            .into_iter()
            .filter(|file| *file != missing)
            .collect();
        release.archive("capsule-v1", &files);
        let (code, message) = release.complete();
        assert_eq!(code, Some(1));
        assert!(message.contains(&format!("has no {missing}")), "{message}");
    }

    let release = Release::new();
    release.archive("capsule-v1", &["capsule", "LICENSE", "NOTICE"]);
    fs::write(release.0.path().join("crates"), "capsule-v1.tar.gz\n")
        .expect("the test sets this up");
    assert_eq!(release.complete().0, Some(1), "no crate is named");

    let release = Release::new();
    assert_eq!(release.complete().0, Some(1), "no archive at all");
    release.archive("capsule-v1", &["capsule", "LICENSE", "NOTICE"]);
    fs::write(release.dist().join("stray"), "").expect("the test sets this up");
    assert_eq!(release.complete().0, Some(1), "a file nobody expected");
}

/// A stand-in for `curl` that serves the files under `$ANSWERS/site`, `index.html` at `/`, and
/// fails when there is no site.
const FAKE_CURL: &str = r#"#!/usr/bin/env bash
set -euo pipefail
[ -d "$ANSWERS/site" ] || exit 7
while [ $# -gt 1 ]; do
    if [ "$1" = -o ]; then out=$2; fi
    shift
done
path=${1#https://photos.example}
if [ "$path" = / ]; then path=/index.html; fi
if [ -f "$ANSWERS/site$path" ]; then cp "$ANSWERS/site$path" "$out"; printf 200; else : >"$out"; printf 404; fi
"#;

#[test]
fn a_site_passes_only_when_it_serves_the_published_web_client() {
    let dir = tempfile::tempdir().expect("the test sets this up");
    executable(dir.path(), "curl", FAKE_CURL);
    let site = dir.path().join("site");
    fs::create_dir(&site).expect("the test sets this up");
    fs::write(site.join("index.html"), "page").expect("the test sets this up");
    fs::write(site.join("app.js"), "code").expect("the test sets this up");
    let sums = Command::new("sha256sum")
        .args(["app.js", "index.html"])
        .current_dir(&site)
        .output()
        .expect("the test sets this up");
    let manifest = dir.path().join("manifest");
    let text = format!(
        "# built by\n{}",
        String::from_utf8(sums.stdout).expect("the test sets this up")
    );
    fs::write(&manifest, text).expect("the test sets this up");
    let check = |manifest: &Path, pages: &[&str]| {
        let mut args = vec![
            "check",
            manifest.to_str().expect("the test sets this up"),
            "https://photos.example/",
        ];
        args.extend(pages);
        run_with_fakes(&root().join("scripts/web-bundle.sh"), &args, dir.path())
    };
    assert_eq!(check(&manifest, &[]).0, Some(0));

    // A page that is not the client's, though every listed file is.
    fs::write(site.join("share"), "other").expect("the test sets this up");
    let (code, message) = check(&manifest, &["/share"]);
    assert_eq!(code, Some(1));
    assert!(message.contains("differs: /share"), "{message}");

    fs::write(site.join("app.js"), "other code").expect("the test sets this up");
    let (code, message) = check(&manifest, &[]);
    assert_eq!(code, Some(1));
    assert!(message.contains("differs: /app.js"), "{message}");

    fs::remove_file(site.join("app.js")).expect("the test sets this up");
    let (code, message) = check(&manifest, &[]);
    assert_eq!(code, Some(1));
    assert!(message.contains("missing: /app.js"), "{message}");

    let empty = dir.path().join("empty");
    fs::write(&empty, "").expect("the test sets this up");
    assert_eq!(check(&empty, &[]).0, Some(2), "not a manifest");

    fs::remove_dir_all(&site).expect("the test sets this up");
    assert_eq!(check(&manifest, &[]).0, Some(2), "nothing answered");
}
