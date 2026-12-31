//! The acceptance: the `capsule cull` flag → filtered view → reject-sweep loop
//! round-trips on a **reopened** library — and it is reopened by a *different process* each time.
//!
//! Every step below spawns the real `capsule` binary (`CARGO_BIN_EXE_capsule`, the path Cargo
//! hands integration tests of the crate that declares the bin). Nothing is shared between steps
//! but the library directory on disk, so a flag written by one process is only visible to the
//! next because album keys, authorities, and per-asset state are durable and
//! `Workspace::open` restores them. An in-process second `Workspace::open` could not distinguish
//! that from state surviving in a `HashMap`; a process boundary can, which is why this is a
//! subprocess test rather than a unit test — and why it needs no test dependency to be one.
//!
//! The fixture library's account is created with **fast** Argon2id parameters. That is not a
//! shortcut around the CLI's own cost: `pwkdf` records the wrap-time parameters inside the
//! wrapped blob and `unwrap` reads them back, so every `capsule cull` unlock below runs at the
//! recorded cost regardless of the `DeviceTier` the CLI passes for a *first-time* account.

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use capsule_cli::cull::{self, CullError, CullRequest, CullSummary};
use capsule_core::crypto::primitives::Argon2Params;
use capsule_library::lifecycle::{BULK_CAP, CULL_BATCH, Places, Workspace};
use capsule_library::places::Languages;
use uuid::Uuid;

const PASSPHRASE: &str = "cull-round-trip-passphrase";

/// Fast Argon2id for the fixture account; the production tier would dominate this test's runtime
/// four times over (once per spawned process).
const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// A temp directory that removes itself, so the test needs no `tempfile` dev-dependency.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("capsule-cli-scratch-{}", nanoid::nanoid!()));
        std::fs::create_dir_all(&path).expect("create scratch dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Where a run keeps its log: beside `library`, not in the home of who runs the tests.
fn home_of(library: &Path) -> [(&'static str, PathBuf); 2] {
    let home = library.parent().expect("a scratch folder").join("home");
    [("XDG_STATE_HOME", home.join("state")), ("HOME", home)]
}

/// The stdout of one `capsule cull` run against `library`, asserting the process exited 0.
fn cull(library: &Path, args: &[&str]) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_capsule"))
        .arg("cull")
        .arg("--library")
        .arg(library)
        .arg("--passphrase-stdin")
        .args(args)
        // Colour codes would make the stdout assertions brittle; the CLI honours NO_COLOR.
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "off")
        .env("LC_ALL", "en_US.UTF-8")
        .envs(home_of(library))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn capsule cull");
    child
        .stdin
        .as_mut()
        .expect("stdin piped")
        .write_all(format!("{PASSPHRASE}\n").as_bytes())
        .expect("write passphrase");
    let out = child.wait_with_output().expect("wait for capsule cull");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "capsule cull {args:?} failed\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

/// Build a fixture library holding three signed assets and return their ids (sorted).
fn fixture_library(root: &Path) -> Vec<Uuid> {
    fixture_library_of(root, 3).1
}

/// Build a fixture library holding `count` signed assets in one album and return the album and
/// their ids (sorted).
fn fixture_library_of(root: &Path, count: usize) -> (Uuid, Vec<Uuid>) {
    let src = root.join("src");
    std::fs::create_dir_all(&src).expect("create source dir");
    let library = root.join("library");

    let mut ws = Workspace::create_with_params(&library, PASSPHRASE.as_bytes(), FAST_KDF)
        .expect("create fixture workspace");
    let album = ws.create_album("Shoot").expect("create album");

    let mut ids = Vec::new();
    for n in 0..count {
        let file = src.join(format!("frame-{n}.jpg"));
        let mut bytes = b"\xFF\xD8\xFF cull fixture frame ".to_vec();
        bytes.extend(n.to_be_bytes());
        std::fs::write(&file, &bytes).expect("write fixture image");
        ids.push(ws.import_asset(album, &file).expect("import fixture asset"));
    }
    ids.sort();
    (album, ids)
}

/// Flag in one process, read the filtered view back in a second, sweep in a
/// third, and confirm the sweep in a fourth — the whole culling loop over a library that is
/// reopened from disk every single time.
#[test]
fn cull_flag_filter_sweep_loop_round_trips_across_processes() {
    let scratch = ScratchDir::new();
    let ids = fixture_library(scratch.path());
    let library = scratch.path().join("library");
    let (keeper, doomed, undecided) = (ids[0], ids[1], ids[2]);

    // ── Process 1: flag. One keeper, one reject; the third is left untouched. ──
    let flagged = cull(
        &library,
        &[
            "--pick",
            &keeper.to_string(),
            "--reject",
            &doomed.to_string(),
        ],
    );
    assert!(
        flagged.contains("Flagged 1 asset(s) as pick"),
        "stdout:\n{flagged}"
    );
    assert!(
        flagged.contains("Flagged 1 asset(s) as reject"),
        "stdout:\n{flagged}"
    );
    assert!(
        flagged.contains("Cull view: 1 pick, 1 neutral, 1 reject"),
        "stdout:\n{flagged}"
    );

    // ── Process 2: the filtered view. A *fresh* process must see the flags on disk. ──
    let rejects = cull(&library, &["--filter", "reject"]);
    assert!(
        rejects.contains("1 asset(s) flagged reject"),
        "stdout:\n{rejects}"
    );
    assert!(
        rejects.contains(&doomed.to_string()),
        "the rejected asset must survive the process boundary\nstdout:\n{rejects}"
    );
    assert!(
        !rejects.contains(&keeper.to_string()),
        "the filtered view must not leak other flags\nstdout:\n{rejects}"
    );

    let picks = cull(&library, &["--filter", "pick"]);
    assert!(picks.contains(&keeper.to_string()), "stdout:\n{picks}");
    let neutrals = cull(&library, &["--filter", "neutral"]);
    assert!(
        neutrals.contains(&undecided.to_string()),
        "a never-flagged asset reads as neutral\nstdout:\n{neutrals}"
    );

    // ── Process 3: the reject sweep — the loop's only destructive step. ──
    let swept = cull(&library, &["--sweep", "--retain-days", "7"]);
    assert!(
        swept.contains("Swept 1 rejected asset(s) to trash; recoverable for 7 day(s)"),
        "stdout:\n{swept}"
    );

    // ── Process 4: confirm the sweep is durable and did not touch the other two. ──
    let after = cull(&library, &["--filter", "reject"]);
    assert!(
        after.contains("No assets are flagged reject"),
        "a swept asset is trashed, so it leaves the live filtered view\nstdout:\n{after}"
    );
    assert!(
        after.contains("Cull view: 1 pick, 1 neutral, 0 reject"),
        "the sweep must move exactly the rejects\nstdout:\n{after}"
    );

    // Sweeping again finds nothing — the loop is idempotent once the rejects are gone.
    let again = cull(&library, &["--sweep"]);
    assert!(
        again.contains("No rejected assets to sweep"),
        "stdout:\n{again}"
    );
}

/// Flagging an asset the library does not manage is refused, not silently ignored: a review
/// decision that was never recorded must not be reported as success.
#[test]
fn flagging_an_unknown_asset_fails_the_command() {
    let scratch = ScratchDir::new();
    let _ids = fixture_library(scratch.path());
    let library = scratch.path().join("library");

    let stray = Uuid::from_u128(0x0057_13A9);
    let out = Command::new(env!("CARGO_BIN_EXE_capsule"))
        .arg("cull")
        .arg("--library")
        .arg(&library)
        .arg("--passphrase-stdin")
        .arg("--reject")
        .arg(stray.to_string())
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "off")
        .env("LC_ALL", "en_US.UTF-8")
        .envs(home_of(&library))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            child
                .stdin
                .as_mut()
                .expect("stdin piped")
                .write_all(format!("{PASSPHRASE}\n").as_bytes())?;
            child.wait_with_output()
        })
        .expect("run capsule cull");

    assert!(!out.status.success(), "an unknown asset id must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&stray.to_string()),
        "the failure must name the offending asset\nstderr:\n{stderr}"
    );
}

/// Marking an album, killed once a batch is written: a later process finds whole batches and
/// nothing half-written, and the same command does the rest. The number is over what is changed
/// without a confirmation, so both runs also prove that one is asked for.
#[test]
fn a_killed_run_leaves_whole_batches_and_the_same_command_finishes() {
    let scratch = ScratchDir::new();
    let count = BULK_CAP + 3;
    let (album, _) = fixture_library_of(scratch.path(), count);
    let library = scratch.path().join("library");
    let album = album.to_string();
    let mark = ["--album", &album, "--flag", "reject"];
    let confirmed = [&mark[..], &["--confirm-many"]].concat();
    let command = |args: &[&str], log: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_capsule"))
            .arg("cull")
            .arg("--library")
            .arg(&library)
            .arg("--passphrase-stdin")
            .args(args)
            // RUST_LOG brings the log to stderr.
            .arg("--json")
            .env("NO_COLOR", "1")
            .env("RUST_LOG", log)
            .env("LC_ALL", "en_US.UTF-8")
            .envs(home_of(&library))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn capsule cull");
        let mut stdin = child.stdin.take().expect("stdin piped");
        stdin
            .write_all(format!("{PASSPHRASE}\n").as_bytes())
            .expect("write passphrase");
        child
    };

    let unconfirmed = command(&mark, "off").wait_with_output().expect("wait");
    assert_eq!(unconfirmed.status.code(), Some(2));
    let said = String::from_utf8_lossy(&unconfirmed.stderr).into_owned();
    assert!(said.contains("--confirm-many"), "stderr:\n{said}");

    let mut cut = command(&confirmed, "capsule_library=info");
    let stderr = BufReader::new(cut.stderr.take().expect("stderr piped"));
    let batch = stderr
        .lines()
        .map(|line| line.expect("read stderr"))
        .find(|line| line.contains("batch written"));
    assert!(batch.is_some(), "the run told of no batch");
    cut.kill().expect("kill capsule cull");
    let _ = cut.wait().expect("wait for the killed run");

    let view = |args: &[&str]| -> serde_json::Value {
        let out = command(args, "off").wait_with_output().expect("wait");
        assert!(out.status.success(), "{args:?}");
        serde_json::from_slice(&out.stdout).expect("one document")
    };
    let rejects = |document: &serde_json::Value| document["rejects"].as_array().unwrap().len();
    let marked = rejects(&view(&[]));
    assert!(marked >= CULL_BATCH && marked < count, "{marked} marked");
    assert_eq!(marked % CULL_BATCH, 0, "{marked} is not whole batches");

    let rest = view(&confirmed);
    assert_eq!(rest["already"], marked);
    assert_eq!(rest["flagged"], count - marked);
    assert_eq!(rejects(&rest), count);

    // The sweep of as many asks as well, and a dry run of it does not.
    let unconfirmed = command(&["--sweep"], "off")
        .wait_with_output()
        .expect("wait");
    assert_eq!(unconfirmed.status.code(), Some(2));
    let planned = view(&["--sweep", "--dry-run"]);
    assert_eq!(planned["swept"].as_array().unwrap().len(), count);
    let swept = view(&["--sweep", "--confirm-many"]);
    assert_eq!(swept["swept"], planned["swept"]);
}

/// A batch that cannot be written ends the run with what was done before it, for the flags and for
/// the sweep. Once the disk is well again, the same request does the rest.
#[test]
fn a_batch_that_fails_ends_the_run_with_what_was_written() {
    let scratch = ScratchDir::new();
    let count = CULL_BATCH + 2;
    let (_, ids) = fixture_library_of(scratch.path(), count);
    let library = scratch.path().join("library");
    let mut ws = Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
    let last = ids[count - 1];
    let chain = ws
        .original_path(&last)
        .expect("the last photo")
        .with_file_name(format!("{}.provenance.cbor", last.simple()));
    let aside = chain.with_extension("aside");
    // A directory where the file belongs: nothing can be renamed over it.
    let obstruct = || {
        std::fs::rename(&chain, &aside).expect("move the chain aside");
        std::fs::create_dir(&chain).expect("obstruct the chain");
    };
    let clear = || {
        std::fs::remove_dir(&chain).expect("clear the way");
        std::fs::rename(&aside, &chain).expect("put the chain back");
    };
    let languages = Languages::new(["en"]).expect("a language");
    let run = |ws: &mut Workspace, request: &CullRequest| -> Result<CullSummary, CullError> {
        let places = Places {
            finder: &(),
            languages: &languages,
        };
        cull::apply(ws, request, places)
    };
    let cut = |result: Result<CullSummary, CullError>| match result {
        Err(CullError::Cut {
            flagged,
            flags,
            swept,
            ..
        }) => (flagged, flags, swept),
        other => panic!("not cut: {other:?}"),
    };

    let mark = CullRequest {
        reject: ids,
        ..CullRequest::default()
    };
    obstruct();
    assert_eq!(cut(run(&mut ws, &mark)), (CULL_BATCH, count, 0));
    clear();
    let rest = run(&mut ws, &mark).expect("the rest");
    assert_eq!((rest.flagged, rest.already), (2, CULL_BATCH));

    let sweep = CullRequest {
        sweep: true,
        ..CullRequest::default()
    };
    obstruct();
    assert_eq!(cut(run(&mut ws, &sweep)), (0, 0, CULL_BATCH));
    clear();
    assert_eq!(run(&mut ws, &sweep).expect("the rest").swept.len(), 2);
}
