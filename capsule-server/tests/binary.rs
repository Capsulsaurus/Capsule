//! The `capsule-server` binary, driven as a process (issue #401).
//!
//! # Why a subprocess when everything else here is in-process
//!
//! Every other case in this suite drives a built `Service` through
//! `kynos::test::TestClient` — no socket, no port, nothing to flake — and that is the right
//! shape for asserting what the server *decides*. It cannot assert anything about the
//! **binary**, and the binary is what this issue delivers. Four properties only a process has:
//!
//! - it **binds**, and on `--listen 127.0.0.1:0` it says which port it got, so a caller that
//!   asked the operating system to choose one can find it;
//! - it **drains on SIGTERM and exits 0**, which is the contract an orchestrator's termination
//!   window is written against;
//! - it **refuses to start** on a bad configuration, with a non-zero code and every fault named
//!   once — the aggregate report exists for an operator reading a crash loop's logs;
//! - and a real client reaches it over TCP. The client is `capsule-sdk`'s, generated from the
//!   committed `openapi.json`, which makes this the round trip `tests/sdk_client.rs` proves for
//!   the router proved for the *binary*: the document, the generated client, the socket and the
//!   composition root all agreeing at once.
//!
//! # Sending the signal
//!
//! `kill -TERM` through a subprocess rather than `libc::kill`. `libc` is not a dependency of
//! this crate and adding one so a test can send a signal would be a dependency in the binary's
//! own tree; `Child::kill` is `SIGKILL`, which is the one signal that proves nothing about a
//! graceful drain. The signal cases are `#[cfg(unix)]`; Windows's console-event equivalent is
//! not something a test can raise in a child process.

#![cfg(unix)]

use std::io::{BufRead as _, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_server::auth::SessionTokens;
use capsule_server::store::SystemClock;

/// A PKCS#8 v1 Ed25519 key, base64.
///
/// The retired deployment's own `.env.example` value, and it signs nothing anywhere: no
/// deployment ever used it. A committed key rather than a generated one because these cases
/// assert the **published** key is the one the tokens verify under, which needs a key both
/// sides can name.
const EXAMPLE_DER: &str = "MC4CAQAwBQYDK2VwBCIEIN6eTvXEL7xMZWHY8rTk7VbQSGSuRkle5MVfiiYUStLF";

/// A 64-byte attestation seed, base64.
///
/// A durable deployment has to supply its own — it is deliberately not derived from
/// `JWT_ED25519_DER`, because a receipt that verified under the operational key would let
/// anything holding that key manufacture custody evidence.
const EXAMPLE_SEED: &str =
    "CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQ==";

/// A 32-byte account secret key, base64. Not derived either: rotating the token key would strand
/// every sealed second-factor secret.
const EXAMPLE_ACCOUNT_KEY: &str = "CAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAg=";

/// The address the operating system will pick a port under.
const EPHEMERAL: &str = "127.0.0.1:0";

/// How long to wait for a spawned server to say where it is listening.
///
/// Generous: a debug-build first run pays for `Credentials::new`'s Argon2id decoy hash before it
/// binds, and a loaded CI machine can take a while over it. A timeout here fails the test with
/// the child's own output rather than hanging the suite.
const BIND_TIMEOUT: Duration = Duration::from_secs(60);

/// How long to wait for a signalled server to exit.
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// A `capsule-server` invocation with a clean environment.
///
/// Every setting this binary reads is removed before anything is set, because the test runner's
/// own environment is not this test's to trust: a developer with `DATABASE_URL` exported would
/// otherwise see a different server from CI.
fn server(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_capsule-server"));
    for key in [
        "BLOB_ROOT",
        "BLOB_RESERVE",
        "QUOTA_HARD_LIMIT",
        "QUOTA_SOFT_LIMIT",
        "QUOTA_GRACE_DAYS",
        "CLOCK_ACKNOWLEDGE_RECORDED",
        "CLOCK_ACKNOWLEDGE_PURGE",
        "UPLOAD_DIR",
        "DATABASE_URL",
        // Retired (ADR-0015), but still read for the warning that it is ignored: a developer's
        // leftover export would otherwise put that warning into cases that assert it is absent.
        "VALKEY_URL",
        "JWT_ED25519_DER",
        "SYNC_CURSOR_MAC_KEY",
        "ATTESTATION_KEY_SEED",
        "ATTESTATION_KEY_NEXT_SEED",
        "ATTESTATION_KEY_HISTORY",
        "ACCOUNT_SECRET_KEY",
        "SERVER_HOST",
        "SERVER_PORT",
        "SERVER_DOMAIN",
        "API_BASE_URL",
        "CAPSULE_PROFILE",
        "PROTOCOL_MIN",
        "PROTOCOL_MAX",
        "GC_GRACE_WINDOW_HOURS",
        "SHUTDOWN_TIMEOUT_SECONDS",
        "MAX_CONNECTIONS",
        "HEADER_READ_TIMEOUT_SECONDS",
        "CHUNK_STALL_TIMEOUT_SECONDS",
        "CHUNK_MIN_RATE_BYTES_PER_SECOND",
        "CHUNK_READ_TIMEOUT_SECONDS",
        "LOG_FORMAT",
        "TRUSTED_PROXY_HOPS",
        "TRUSTED_PROXIES",
        "TRUSTED_PROXY_HEADER",
    ] {
        command.env_remove(key);
    }
    // Errors and the bind line only. A debug-build default of `debug` would put a few hundred
    // lines of module chatter into the failure output of every case here.
    command.env("RUST_LOG", "warn");
    command.args(args);
    command
}

/// Run `args` to completion and return `(exit code, stdout, stderr)`.
fn run(command: &mut Command) -> (Option<i32>, String, String) {
    let output = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("the binary runs");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// A running server, and the base URL it answers on.
struct Serving {
    child: Child,
    base_url: String,
}

impl Serving {
    /// Spawn `serve --memory` on an ephemeral port and wait for it to say where it landed.
    fn spawn(blob_root: &std::path::Path) -> Self {
        Self::spawn_with(blob_root, &["--memory"], &[])
    }

    /// Spawn `serve` on an ephemeral port with `flags` and `environment` on top of the signing
    /// key, and wait for it to say where it landed.
    fn spawn_with(
        blob_root: &std::path::Path,
        flags: &[&str],
        environment: &[(&str, &str)],
    ) -> Self {
        let root = blob_root.display().to_string();
        let mut args = vec!["serve", "--listen", EPHEMERAL, "--blob-root", &root];
        args.extend_from_slice(flags);
        let mut command = server(&args);
        command.env("JWT_ED25519_DER", EXAMPLE_DER);
        for (key, value) in environment {
            command.env(key, value);
        }
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("the binary spawns");

        let stdout = child.stdout.take().expect("stdout is piped");
        let mut lines = BufReader::new(stdout).lines();
        let deadline = Instant::now() + BIND_TIMEOUT;
        // A blocking read on the child's pipe. The runtime this test is on has nothing else to
        // do until the address arrives, and the child is a separate process.
        let address = loop {
            assert!(
                Instant::now() < deadline,
                "the server did not report a bound address within {BIND_TIMEOUT:?}"
            );
            let line = lines
                .next()
                .expect("the server closed stdout without reporting an address")
                .expect("the line is readable");
            if let Some(address) = line.strip_prefix("listening on ") {
                break address.to_owned();
            }
        };

        Self {
            child,
            base_url: address,
        }
    }

    /// Ask it to stop the way an orchestrator does, and return its exit code.
    fn terminate(mut self) -> Option<i32> {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("kill runs");
        assert!(status.success(), "the signal was delivered");

        let deadline = Instant::now() + EXIT_TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("the child is waitable") {
                return status.code();
            }
            assert!(
                Instant::now() < deadline,
                "the server did not exit within {EXIT_TIMEOUT:?} of SIGTERM"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        // A case that panicked before `terminate` must not leave a listener behind for the next
        // one. `SIGKILL` is right here: the assertion has already failed and a drain would only
        // delay the report.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn it_binds_serves_the_generated_client_and_drains_on_sigterm() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let serving = Serving::spawn(root.path());

    // The generated client, over reqwest, over TCP, against the binary. Nothing in this call is
    // hand-written: the path, the response shape and the decoding all come from the committed
    // `openapi.json`.
    let client = capsule_sdk::rest::Client::new(&serving.base_url).expect("a base url");
    let published = client
        .server_info()
        .await
        .expect("the record is served")
        .into_inner();

    // The signing key it publishes is derived from the configured private key, so an operator
    // cannot publish one the tokens do not verify under.
    let expected = SessionTokens::from_pkcs8(
        &base64::Engine::decode(&base64::engine::general_purpose::STANDARD, EXAMPLE_DER)
            .expect("the example key is base64"),
        Arc::new(SystemClock),
    )
    .expect("the example key parses")
    .public_key()
    .to_vec();
    assert_eq!(
        published.signing_key,
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &expected)
    );
    // The published login endpoint is one this server actually serves, which is the property
    // `api_base_url` exists to keep: it is composed from the configuration, not pasted.
    assert!(
        published.auth.login.ends_with("/v1/auth/login"),
        "{}",
        published.auth.login
    );

    assert_eq!(
        serving.terminate(),
        Some(0),
        "a drained shutdown is a successful one"
    );
}

/// One process owns a blob root: a second `serve` and a `rebuild --apply` are refused while it
/// runs, the passes that may run beside it are not, and a stopped server lets go.
#[test]
fn a_blob_root_has_one_serving_process() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let serving = Serving::spawn(root.path());

    let path = root.path().display().to_string();
    let mut second = server(&[
        "serve",
        "--listen",
        EPHEMERAL,
        "--blob-root",
        &path,
        "--memory",
    ]);
    let (code, stdout, stderr) = run(second.env("JWT_ED25519_DER", EXAMPLE_DER));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(!stdout.contains("listening on"), "it never binds");
    assert!(
        stderr.contains("another capsule-server process"),
        "{stderr}"
    );

    let (code, _, stderr) = run(&mut operator("rebuild", root.path(), &["--apply"]));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("another capsule-server process"),
        "{stderr}"
    );
    for (beside, extra) in [
        ("rebuild", &[][..]),
        ("gc", &["--apply"][..]),
        ("purge", &[][..]),
        ("scrub", &[][..]),
    ] {
        let (code, _, stderr) = run(&mut operator(beside, root.path(), extra));
        assert_eq!(code, Some(0), "{beside}: {stderr}");
    }

    assert_eq!(serving.terminate(), Some(0));
    let (code, _, stderr) = run(&mut operator("rebuild", root.path(), &["--apply"]));
    assert_eq!(code, Some(0), "a stopped server lets go: {stderr}");
}

#[tokio::test]
async fn an_account_registers_and_signs_in_against_the_running_binary() {
    // The whole reason the development profile ships a real account adapter rather than a
    // fail-closed stub: `mise run serve-memory` is a server a client can be pointed at.
    let root = tempfile::tempdir().expect("a scratch directory");
    let serving = Serving::spawn(root.path());

    let auth = capsule_sdk::auth::AuthClient::new(&format!("{}/v1/auth", serving.base_url))
        .expect("a base url");
    auth.register(
        "somebody@example.test",
        "correct horse battery staple",
        &crate::proof(),
    )
    .await
    .expect("registration succeeds");
    let signed_in = auth
        .login("somebody@example.test", "correct horse battery staple")
        .await
        .expect("the account signs in")
        .into_session();
    assert!(
        signed_in.is_ok(),
        "a fresh account has no second factor to answer"
    );

    // And the credential is actually checked — this is not the permissive double.
    let refused = auth
        .login("somebody@example.test", "the wrong password entirely")
        .await;
    assert!(refused.is_err(), "a wrong password is refused");

    assert_eq!(serving.terminate(), Some(0));
}

#[tokio::test]
async fn serve_resolves_client_addresses_through_the_configured_proxy_trust() {
    // `serve` builds its router with the configured `TRUSTED_PROXY_HOPS` (#704). Every request
    // here arrives from 127.0.0.1, so if that wiring were dropped the server would trust nobody,
    // every request would share the loopback bucket, and the last request below would be
    // refused with the rest.
    const SHARE_SOURCE_BUDGET: u32 = 120;

    let root = tempfile::tempdir().expect("a scratch directory");
    let serving = Serving::spawn_with(root.path(), &["--memory"], &[("TRUSTED_PROXY_HOPS", "1")]);
    let http = reqwest::Client::new();
    let probe = |tag: u32, forwarded_for: &'static str| {
        let request = http
            .get(format!("{}/s/{tag:032x}", serving.base_url))
            .header("accept", "application/json")
            .header("x-forwarded-for", forwarded_for);
        async move { request.send().await.expect("the server answers").status() }
    };

    // One client behind the proxy spends its whole budget on links that do not exist...
    for tag in 0..SHARE_SOURCE_BUDGET {
        assert_eq!(
            probe(tag, "203.0.113.9").await,
            reqwest::StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        probe(SHARE_SOURCE_BUDGET, "203.0.113.9").await,
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "the client that spent its budget is refused"
    );
    // ...and a second client behind the same proxy is a different source.
    assert_eq!(
        probe(SHARE_SOURCE_BUDGET + 1, "198.51.100.7").await,
        reqwest::StatusCode::NOT_FOUND,
        "the proxy's forwarded address is the source, not the socket peer"
    );

    assert_eq!(serving.terminate(), Some(0));
}

#[test]
fn serving_without_a_database_and_without_the_memory_profile_refuses_by_name() {
    // `store/mod.rs` documents this refusal, and only a boot path can enforce it, so it is pinned
    // here against the real binary. PostgreSQL is the durable profile's only backend (ADR-0015),
    // so `DATABASE_URL` is the one backend setting a durable serve can be missing.
    let root = tempfile::tempdir().expect("a scratch directory");
    let (code, _, stderr) = run(server(&[
        "serve",
        "--listen",
        EPHEMERAL,
        "--blob-root",
        &root.path().display().to_string(),
    ])
    .env("JWT_ED25519_DER", EXAMPLE_DER));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("DATABASE_URL"), "{stderr}");
    assert!(
        !stderr.contains("VALKEY_URL"),
        "Valkey is retired, so it is never named as missing: {stderr}"
    );
}

#[test]
fn the_environment_cannot_select_the_memory_profile() {
    // Only `--memory` does (#521). The retired `CAPSULE_PROFILE=memory` is ignored, with a
    // warning, so this is the durable serve above and is refused for the database it lacks.
    let root = tempfile::tempdir().expect("a scratch directory");
    let (code, _, stderr) = run(server(&[
        "serve",
        "--listen",
        EPHEMERAL,
        "--blob-root",
        &root.path().display().to_string(),
    ])
    .env("JWT_ED25519_DER", EXAMPLE_DER)
    .env("CAPSULE_PROFILE", "memory"));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("DATABASE_URL"), "{stderr}");
    assert!(
        stderr.contains("CAPSULE_PROFILE is no longer read"),
        "{stderr}"
    );
}

#[test]
fn a_leftover_valkey_url_does_not_stand_in_for_the_database() {
    // The other half of the same property. A deployment upgraded from before ADR-0015 may still
    // export `VALKEY_URL`; it is read by nothing but a warning. It must not satisfy the durable
    // profile in place of `DATABASE_URL` — falling back to the in-memory adapters is the one
    // thing that must never happen — and it is never reported as a missing setting. Since #520
    // the database demand is `Config::load`'s, so this is a configuration refusal and exits 2.
    let root = tempfile::tempdir().expect("a scratch directory");
    let (code, stdout, stderr) = run(server(&[
        "serve",
        "--listen",
        EPHEMERAL,
        "--blob-root",
        &root.path().display().to_string(),
    ])
    .env("JWT_ED25519_DER", EXAMPLE_DER)
    .env("ATTESTATION_KEY_SEED", EXAMPLE_SEED)
    .env("ACCOUNT_SECRET_KEY", EXAMPLE_ACCOUNT_KEY)
    .env("VALKEY_URL", "redis://127.0.0.1:1"));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("DATABASE_URL is required and is not set"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("VALKEY_URL is required"),
        "a retired setting is never demanded: {stderr}"
    );
    // A refusal names the variable, never the address, which carries the password.
    assert!(
        !stderr.contains("127.0.0.1:1"),
        "never the address: {stderr}"
    );
    // It refused rather than coming up: `serve` prints the address it bound to on stdout, and a
    // silent fallback to the in-memory adapters would look exactly like a successful start.
    assert!(
        stdout.trim().is_empty(),
        "a refused boot must not have bound a listener: {stdout}"
    );
}

#[test]
fn a_durable_serve_is_refused_without_an_attestation_seed_of_its_own() {
    // The attestation key must be distinct from the token signer — `attestation/mod.rs` requires
    // it so that holding the operational key does not let anything manufacture custody evidence.
    // Deriving the seed from `JWT_ED25519_DER` under a different HKDF label is not a separation:
    // anyone with the token key recomputes it. So a real deployment is made to say what its
    // attestation identity is, and only `--memory` keeps the derivation.
    let root = tempfile::tempdir().expect("a scratch directory");
    let (code, _, stderr) = run(server(&[
        "serve",
        "--listen",
        EPHEMERAL,
        "--blob-root",
        &root.path().display().to_string(),
    ])
    .env("JWT_ED25519_DER", EXAMPLE_DER)
    .env("DATABASE_URL", "postgres://capsule@127.0.0.1:1/capsule"));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("ATTESTATION_KEY_SEED"), "{stderr}");
    assert!(stderr.contains("ACCOUNT_SECRET_KEY"), "{stderr}");
}

#[test]
fn the_memory_profile_still_needs_only_one_key() {
    // The other side of the same decision: a development server derives its attestation seed, so
    // `serve --memory` comes up on one variable rather than two. Asserted through `gc`'s sibling
    // path — a full `serve` is covered by the socket case above — by checking that the config
    // layer raises no seed fault for `--memory`.
    let root = tempfile::tempdir().expect("a scratch directory");
    let (code, _, stderr) =
        run(server(&["serve", "--memory", "--listen", EPHEMERAL])
            .env("JWT_ED25519_DER", EXAMPLE_DER));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("BLOB_ROOT"), "{stderr}");
    assert!(
        !stderr.contains("ATTESTATION_KEY_SEED"),
        "the development profile derives it, so naming it would send a developer looking for a \
         variable it does not want: {stderr}"
    );
    let _ = root;
}

#[test]
fn every_missing_setting_is_named_in_one_message() {
    // An operator reading a crash loop's logs learns about both at once rather than restarting
    // the process to discover the second.
    let (code, _, stderr) = run(&mut server(&["serve", "--memory", "--listen", EPHEMERAL]));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("BLOB_ROOT"), "{stderr}");
    assert!(stderr.contains("JWT_ED25519_DER"), "{stderr}");
}

#[test]
fn a_config_file_is_refused_with_what_to_do_instead() {
    let (code, _, stderr) = run(&mut server(&[
        "--config",
        "/etc/capsule/server.toml",
        "gen-openapi",
        "--check",
    ]));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("not supported yet"), "{stderr}");
    assert!(stderr.contains("environment"), "{stderr}");
}

#[test]
fn the_committed_openapi_document_is_reproduced_byte_for_byte() {
    // The gate `mise run openapi-check-kynos` runs, asserted here too so a change to the
    // subcommand's own plumbing cannot quietly stop checking anything. `CARGO_MANIFEST_DIR` is
    // `capsule-server/`, and the default output path is relative to the repo root.
    let committed = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("openapi.json");
    let (code, stdout, stderr) = run(&mut server(&[
        "gen-openapi",
        &committed.display().to_string(),
        "--check",
    ]));
    assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("up to date"), "{stdout}");
}
// ===========================================================================================
// The operator commands
// ===========================================================================================

/// A blob root holding one file under `blobs/`, shaped the way the store shards them.
///
/// `blobs/aa/aa/<64 a's>.bin`: the two shard segments are the address's own first four hex
/// characters and the suffix is `ContentAddress::file_name`'s, because a file the enumeration
/// walk cannot turn back into an address is *debris* rather than a blob — which would be a
/// different finding from the one each case here is about.
///
/// Written directly rather than uploaded, because the point is a store the *index* knows
/// nothing about: in the `--memory` profile the index is empty on every invocation, so every
/// blob on disk is genuinely unreferenced and both the collector and the scrub have something
/// true to say about it.
fn seeded_root() -> (tempfile::TempDir, String) {
    let root = tempfile::tempdir().expect("a scratch directory");
    let address = "a".repeat(64);
    let shard = root.path().join("blobs").join("aa").join("aa");
    std::fs::create_dir_all(&shard).expect("the shard is created");
    std::fs::write(
        shard.join(format!("{address}.bin")),
        b"unreferenced ciphertext",
    )
    .expect("the blob is written");
    (root, address)
}

/// The path a seeded blob occupies, for asserting it is still there.
fn seeded_blob(root: &std::path::Path, address: &str) -> std::path::PathBuf {
    root.join("blobs")
        .join("aa")
        .join("aa")
        .join(format!("{address}.bin"))
}

/// An operator command over `root`, in the development profile.
fn operator(subcommand: &str, root: &std::path::Path, extra: &[&str]) -> Command {
    let mut args = vec![subcommand, "--memory", "--blob-root"];
    let root = root.display().to_string();
    args.push(&root);
    args.extend_from_slice(extra);
    let mut command = server(&args);
    command.env_remove("JWT_ED25519_DER");
    command
}

#[test]
fn a_collection_dry_run_names_the_unreferenced_blob_and_changes_nothing() {
    let (root, address) = seeded_root();
    let blob = seeded_blob(root.path(), &address);

    let (code, stdout, stderr) = run(&mut operator("gc", root.path(), &[]));
    assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("dry run"), "{stdout}");
    assert!(stdout.contains("marked (1)"), "{stdout}");
    assert!(stdout.contains(&address), "{stdout}");
    assert!(blob.is_file(), "a dry run does not touch the store");
}

#[test]
fn an_applied_collection_pass_marks_rather_than_sweeps_on_its_first_look() {
    // Two passes by design: a blob that reaches zero references is marked, and swept only on a
    // later pass once the grace window has passed. In this profile the mark store does not
    // survive the process, so a fresh invocation can only ever mark — which is stated in
    // `boot`'s docs and asserted here rather than left as a surprise. The cross-invocation
    // sweep is the durable profile's, and `postgres_conformance` below drives it across real
    // processes; `gc`'s own unit tests prove the mark-then-sweep sequence in process.
    let (root, address) = seeded_root();
    let blob = seeded_blob(root.path(), &address);

    let (code, stdout, stderr) = run(&mut operator("gc", root.path(), &["--apply"]));
    assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("applied"), "{stdout}");
    assert!(stdout.contains("marked (1)"), "{stdout}");
    assert!(!stdout.contains("swept"), "{stdout}");
    assert!(
        blob.is_file(),
        "nothing has waited out its grace window yet"
    );
}

#[test]
fn a_collection_pass_over_an_empty_store_has_nothing_to_do() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let (code, stdout, stderr) = run(&mut operator("gc", root.path(), &[]));
    assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("nothing to do"), "{stdout}");
    // Every in-memory start says so at `WARN`, the level this suite's `RUST_LOG` keeps (#521).
    assert!(
        stderr.contains("running on the in-memory adapters"),
        "{stderr}"
    );
}

#[test]
fn a_retention_purge_runs_and_reports_an_empty_pass() {
    // The index is empty in this profile, so there is no tombstone to purge. What is asserted
    // is that the command runs, reports, and does not invent work.
    let root = tempfile::tempdir().expect("a scratch directory");
    let (code, stdout, stderr) = run(&mut operator("purge", root.path(), &[]));
    assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("retention purge"), "{stdout}");
    assert!(stdout.contains("nothing to do"), "{stdout}");
}

#[test]
fn a_scrub_exits_non_zero_on_a_finding_and_mutates_nothing() {
    // `design/filesystem/maintenance.md`: it "exits non-zero, and mutates nothing".
    let (root, address) = seeded_root();
    let blob = seeded_blob(root.path(), &address);
    let before = std::fs::read(&blob).expect("the blob is readable");

    let (code, stdout, stderr) = run(&mut operator("scrub", root.path(), &[]));
    assert_eq!(code, Some(1), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("orphan (1)"), "{stdout}");
    assert!(stdout.contains(&address), "{stdout}");
    assert_eq!(
        std::fs::read(&blob).expect("the blob is still readable"),
        before,
        "the store is byte-identical afterwards"
    );
}

#[test]
fn a_scrub_over_a_clean_store_exits_zero() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let (code, stdout, stderr) = run(&mut operator("scrub", root.path(), &[]));
    assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("agree"), "{stdout}");
}

#[test]
fn a_deep_scrub_re_hashes_the_bytes_it_reads() {
    // The bit-rot check. The seeded file's name is not its own hash, so a deep pass finds the
    // mismatch a structural one cannot see — and reports how many bytes it read.
    let (root, _) = seeded_root();
    let (code, stdout, stderr) = run(&mut operator("scrub", root.path(), &["--deep"]));
    assert_eq!(code, Some(1), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("byte_mismatch"), "{stdout}");
    assert!(!stdout.contains("0 bytes hashed"), "{stdout}");
}

/// `doctor --json` over `root`: its exit status and its one document.
fn doctor(root: &std::path::Path, extra: &[&str]) -> (Option<i32>, serde_json::Value) {
    let (code, stdout, stderr) = run(operator("doctor", root, extra).arg("--json"));
    let document = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("one document, not {error}: {stdout}{stderr}"));
    (code, document)
}

/// Every file under `root`, with its bytes.
fn everything_in(
    root: &std::path::Path,
) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    let mut directories = vec![root.to_owned()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(&directory).expect("a readable directory") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                directories.push(path);
            } else {
                let bytes = std::fs::read(&path).expect("a readable file");
                found.insert(path, bytes);
            }
        }
    }
    found
}

#[test]
fn the_doctor_exits_by_what_it_found_and_changes_nothing() {
    let (root, _) = seeded_root();
    let (code, stdout, stderr) = run(&mut operator("doctor", root.path(), &[]));
    assert_eq!(code, Some(2), "not a whole store: {stdout}{stderr}");
    assert!(stderr.contains("BLOB_ROOT"), "{stderr}");
    assert!(
        !root.path().join("incoming").exists(),
        "nothing was created"
    );

    // What the server's first start leaves.
    run(&mut operator("scrub", root.path(), &[]));
    let before = everything_in(root.path());

    // Only an orphan, which the collector takes: nobody has to act.
    let (code, report) = doctor(root.path(), &[]);
    assert_eq!(code, Some(0), "{report:#}");
    assert_eq!(report["schema"], 1);
    assert_eq!(report["complete"], true);
    assert_eq!(report["findings"][0]["code"], "orphan");
    assert_eq!(report["findings"][0]["class"], "self_heals");

    // Nothing worse was found, but not every blob was read.
    let (code, report) = doctor(root.path(), &["--deep", "--budget", "1"]);
    assert_eq!(code, Some(3), "{report:#}");
    assert_eq!(report["complete"], false);
    assert_eq!(report["checks"][3]["name"], "store");
    assert_eq!(report["checks"][3]["status"], "cut_short");

    // The seeded blob's bytes are not its name's.
    let (code, report) = doctor(root.path(), &["--deep"]);
    assert_eq!(code, Some(1), "{report:#}");
    let counts = report["counts"].as_array().expect("the counts");
    assert!(
        counts
            .iter()
            .any(|count| count["code"] == "byte_mismatch" && count["count"] == 1),
        "{report:#}"
    );
    assert_eq!(everything_in(root.path()), before);

    let (code, _, stderr) = run(&mut operator("doctor", root.path(), &["--budget", "1"]));
    assert_eq!(code, Some(2), "{stderr}");
}

#[test]
fn a_database_that_does_not_answer_is_the_doctors_finding() {
    let root = tempfile::tempdir().expect("a scratch directory");
    run(&mut operator("scrub", root.path(), &[]));
    let root = root.path().display().to_string();
    let mut command = server(&["doctor", "--json", "--blob-root", &root]);
    command.env(
        "DATABASE_URL",
        "postgres://capsule:not-to-be-shown@127.0.0.1:1/capsule",
    );
    let (code, stdout, stderr) = run(&mut command);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("one document");
    assert_eq!(report["findings"][0]["code"], "database_unreachable");
    assert_eq!(report["complete"], false);
    assert!(!stdout.contains("not-to-be-shown"), "{stdout}");
}

#[test]
fn a_rebuild_is_a_dry_run_by_default_and_says_so() {
    // Over a root with no owner ledgers there is nothing to replay; the posture line is what an
    // operator reads before trusting the rest.
    let root = tempfile::tempdir().expect("a scratch directory");
    let (code, stdout, stderr) = run(&mut operator("rebuild", root.path(), &[]));
    assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("index rebuild (dry run"), "{stdout}");
    assert!(stdout.contains("no owner ledgers"), "{stdout}");
}

/// `quota <act> <user>` over `root`, in the development profile.
fn quota_act(act: &str, user: &str, root: &std::path::Path) -> Command {
    let root = root.display().to_string();
    let mut command = server(&["quota", act, user, "--memory", "--blob-root", &root]);
    command.env_remove("JWT_ED25519_DER");
    command
}

#[test]
fn an_operator_suspends_and_unsuspends_an_accounts_quota() {
    // In this profile the ledger does not outlive the process, so each invocation starts from an
    // account that is not suspended: suspending changes it, and lifting a suspension finds none.
    // The durable ledger keeps it across processes, which `quota::postgres` asserts.
    let root = tempfile::tempdir().expect("a scratch directory");

    let (code, stdout, stderr) = run(&mut quota_act("suspend", "user-1", root.path()));
    assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout.trim(), "quota suspended: user-1");
    assert!(
        !stderr.contains("JWT_ED25519_DER"),
        "an operator's quota act needs no key material: {stderr}"
    );

    let (code, stdout, stderr) = run(&mut quota_act("unsuspend", "user-1", root.path()));
    assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout.trim(), "quota was not suspended: user-1");
}

#[test]
fn an_operator_sets_and_clears_an_accounts_own_limit() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let (code, stdout, stderr) = run(&mut operator_act(
        &["quota", "set-limit", "user-1", "--hard", "2GiB"],
        root.path(),
    ));
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stdout.trim(),
        "quota limit set: user-1 has a limit of its own: 2147483648 bytes; it stores 0 bytes"
    );
    let (code, stdout, stderr) = run(&mut operator_act(
        &["quota", "clear-limit", "user-1"],
        root.path(),
    ));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("the deployment's limit: none"), "{stdout}");

    for wrong in [
        &["--hard", "2GB"][..],
        &["--hard", "1GiB", "--soft", "2GiB"],
    ] {
        let mut args = vec!["quota", "set-limit", "user-1"];
        args.extend_from_slice(wrong);
        let (code, _, stderr) = run(&mut operator_act(&args, root.path()));
        assert_ne!(code, Some(0), "{wrong:?}: {stderr}");
    }
}

/// `<args…>` over `root`, in the development profile, holding no key material.
fn operator_act(args: &[&str], root: &std::path::Path) -> Command {
    let root = root.display().to_string();
    let mut argv = args.to_vec();
    argv.extend(["--memory", "--blob-root", &root]);
    let mut command = server(&argv);
    command.env_remove("JWT_ED25519_DER");
    command
}

#[test]
fn an_operator_pins_blocks_unblocks_and_shows_a_peer() {
    // Each invocation is its own process on the in-memory adapters, so each starts from a peer
    // nobody recorded; the durable peer store keeps them across processes, which
    // `federation::postgres` asserts. What this pins is the command surface: the parse, the
    // assembly without key material, and the line each act prints.
    let root = tempfile::tempdir().expect("a scratch directory");
    let key = base64::engine::general_purpose::STANDARD.encode(
        capsule_core::crypto::keys::HybridSigningKey::from_seed_bytes(&[7; 32], &[8; 32])
            .verifying_key()
            .to_bytes(),
    );
    for (args, expected) in [
        (
            vec!["peer", "pin", "Other.Test.", &key],
            "peer key pinned: other.test",
        ),
        (
            vec!["peer", "block", "other.test", "--note", "spam"],
            "peer blocked: other.test (0 live grants revoked)",
        ),
        (
            vec!["peer", "unblock", "other.test"],
            "peer was not blocked: other.test",
        ),
        (
            vec!["peer", "show", "other.test"],
            "peer not recorded: other.test",
        ),
    ] {
        let (code, stdout, stderr) = run(&mut operator_act(&args, root.path()));
        assert_eq!(
            code,
            Some(0),
            "{args:?}: stdout: {stdout}\nstderr: {stderr}"
        );
        assert_eq!(stdout.trim(), expected, "{args:?}");
        assert!(
            !stderr.contains("JWT_ED25519_DER"),
            "{args:?}: an operator's peer act needs no key material: {stderr}"
        );
    }
}

#[test]
fn a_malformed_peer_or_key_is_refused_before_anything_is_written() {
    let root = tempfile::tempdir().expect("a scratch directory");
    for args in [
        vec![
            "peer",
            "pin",
            "https://other.test",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        ],
        vec!["peer", "pin", "other.test", "not-a-key"],
        vec!["peer", "block", "other.test:443"],
    ] {
        let (code, stdout, stderr) = run(&mut operator_act(&args, root.path()));
        assert_ne!(code, Some(0), "{args:?}: {stdout}");
        assert!(stdout.is_empty(), "{args:?}: {stdout}");
        assert!(
            stderr.contains("host name") || stderr.contains("signing key"),
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn an_operators_account_act_names_one_account_and_fails_when_refused() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let identity = ["--issuer", "https://idp.test", "--subject", "sub-1"];

    let mut args = vec!["account", "link", "--email", "nobody@example.test"];
    args.extend(identity);
    let (code, stdout, stderr) = run(&mut operator_act(&args, root.path()));
    assert_eq!(code, Some(1), "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout.trim(), "no account: nobody@example.test");
    assert!(
        !stderr.contains("ACCOUNT_SECRET_KEY") && !stderr.contains("JWT_ED25519_DER"),
        "an operator's account act needs no key material: {stderr}"
    );

    for selectors in [vec![], vec!["--user", "u", "--email", "e@example.test"]] {
        let mut args = vec!["account", "link"];
        args.extend(selectors);
        args.extend(identity);
        let (code, stdout, _) = run(&mut operator_act(&args, root.path()));
        assert_eq!(code, Some(2), "{args:?}");
        assert!(stdout.is_empty(), "{args:?}: {stdout}");
    }

    let rewrite = [
        "account",
        "rewrite-issuer",
        "--from",
        "https://a.test",
        "--to",
        "https://b.test",
    ];
    let everybody = ["account", "revoke-sessions", "--all", "--apply"];
    for (args, expected) in [
        (&rewrite[..], "no account is linked at https://a.test"),
        (&everybody[..], "no live session"),
    ] {
        let (code, stdout, stderr) = run(&mut operator_act(args, root.path()));
        assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
        assert_eq!(stdout.trim(), expected);
    }

    let remove = ["account", "remove-second-factor", "--user", "nobody"];
    let (code, stdout, _) = run(&mut operator_act(&remove, root.path()));
    assert_eq!(code, Some(1), "{stdout}");
    assert_eq!(stdout.trim(), "no account: nobody");
}

#[test]
fn an_operator_reads_the_moderation_queue() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let (code, stdout, stderr) = run(&mut operator_act(&["moderation", "reports"], root.path()));
    assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout.trim(), "federated reports (0 on file)");
}

/// An act on nothing is refused and says so, and one that is only shown needs no key. What an act on
/// something does is `moderation::administration`'s to assert.
#[test]
fn an_operator_is_told_when_there_is_nothing_to_act_on() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let address = "0".repeat(64);
    let acts: [(&[&str], i32, &str); 5] = [
        (
            &["moderation", "suspend", "--user", "nobody"],
            1,
            "no account: nobody",
        ),
        (&["moderation", "hold", "nothing"], 1, "no asset: nothing"),
        (
            &["moderation", "release", "nothing"],
            1,
            "no asset: nothing",
        ),
        (
            &["moderation", "holders", &address],
            0,
            "assets with these bytes: 0",
        ),
        (&["moderation", "holders", "not-a-hash"], 1, ""),
    ];
    for (args, expected, line) in acts {
        let (code, stdout, stderr) = run(&mut operator_act(args, root.path()));
        assert_eq!(code, Some(expected), "{args:?}: {stdout}\n{stderr}");
        assert_eq!(stdout.trim(), line, "{args:?}");
    }
}

#[test]
fn a_quota_act_without_memory_is_told_about_the_database() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let (code, _, stderr) = run(&mut server(&[
        "quota",
        "suspend",
        "user-1",
        "--blob-root",
        &root.path().display().to_string(),
    ]));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("DATABASE_URL"), "{stderr}");
}

#[test]
fn the_operator_commands_need_no_key_material() {
    // A maintenance host that had to hold the production token-signing key to sweep a directory
    // would be a reason to put the key on a maintenance host. `operator` removes it, so every
    // case above already asserts this — this one says so on purpose.
    let root = tempfile::tempdir().expect("a scratch directory");
    for subcommand in ["gc", "purge", "scrub", "rebuild"] {
        let (code, stdout, stderr) = run(&mut operator(subcommand, root.path(), &[]));
        assert_eq!(code, Some(0), "{subcommand}: {stdout}{stderr}");
        assert!(
            !stderr.contains("JWT_ED25519_DER"),
            "{subcommand}: {stderr}"
        );
    }
}

#[test]
fn an_operator_command_without_memory_is_told_about_the_database_first() {
    // Without `--memory` these commands run on the durable stores, and the first one they read
    // is the index. An operator who set no backend variable at all is told about the database in
    // a configuration refusal (#520). It is the only backend there is since ADR-0015, so the
    // retired `VALKEY_URL` is never named.
    let root = tempfile::tempdir().expect("a scratch directory");
    for subcommand in ["gc", "purge", "scrub", "rebuild"] {
        let (code, _, stderr) = run(&mut server(&[
            subcommand,
            "--blob-root",
            &root.path().display().to_string(),
        ]));
        assert_eq!(code, Some(2), "{subcommand}: {stderr}");
        assert!(stderr.contains("DATABASE_URL"), "{subcommand}: {stderr}");
        assert!(!stderr.contains("VALKEY_URL"), "{subcommand}: {stderr}");
    }
}

/// The settings `capsule-server/.env.example` ships **uncommented**, as an env-file reader sees
/// them.
///
/// Parsed rather than duplicated, so the assertions below are about the file an operator
/// actually copies. Comments and blank lines are dropped and the rest is split on the first `=`
/// — which is all `podman --env-file`, compose's `env_file:` and systemd's `EnvironmentFile=`
/// do. None of them expands anything.
fn shipped_template() -> Vec<(String, String)> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".env.example");
    let text = std::fs::read_to_string(&path).expect("the template ships with the crate");
    let settings: Vec<(String, String)> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
        .collect();
    assert!(
        !settings.is_empty(),
        "the template has no uncommented settings at all, so the parse below proves nothing"
    );
    settings
}

#[test]
fn the_template_ships_no_value_a_literal_env_file_reader_would_store_verbatim() {
    // The defect this guards, in its general form. A placeholder shaped like a shell expression
    // — `$(CHANGE_ME)`, `${FOO}`, a backtick — is replaced by nothing when the file is read by
    // anything that is not a shell: the *literal characters* become the value. Sourced by bash it
    // is worse than useless in the other direction, because it executes.
    //
    // Every secret in the template is therefore commented out, and every uncommented value is
    // plain text.
    for (key, value) in shipped_template() {
        assert!(
            !value.contains('$') && !value.contains('`'),
            "{key} ships uncommented with a shell expression as its value ({value}): an env-file \
             reader stores it verbatim, and bash executes it"
        );
    }
}

#[test]
fn a_maintenance_command_runs_on_the_template_as_shipped() {
    // `Demands::Maintenance` promises `gc`/`purge`/`scrub` need no key material. That promise is
    // only worth anything if the file an operator copies does not hand them a broken one: an
    // uncommented `ATTESTATION_KEY_SEED` placeholder is *present but malformed*, which is a
    // `ConfigFault::Invalid` rather than an absence, and no `Demands` arm can excuse it.
    let template = shipped_template();
    assert!(
        !template.iter().any(|(key, _)| key == "ATTESTATION_KEY_SEED"
            || key == "ACCOUNT_SECRET_KEY"
            || key == "JWT_ED25519_DER"),
        "every key must ship commented out: {template:?}"
    );

    let root = tempfile::tempdir().expect("a scratch directory");
    let mut command = server(&[
        "scrub",
        "--memory",
        // The one thing not taken from the template: a test must not write into the tree the
        // template's own `BLOB_ROOT` points at. The flag outranks the environment either way.
        "--blob-root",
        &root.path().display().to_string(),
    ]);
    for (key, value) in template {
        command.env(key, value);
    }
    let (code, stdout, stderr) = run(&mut command);
    assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !stderr.contains("ATTESTATION_KEY_SEED"),
        "a maintenance command must not be stopped by key material: {stderr}"
    );
}

#[test]
fn an_operator_command_without_a_blob_root_refuses_by_name() {
    let (code, _, stderr) = run(&mut server(&["scrub", "--memory"]));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("BLOB_ROOT"), "{stderr}");
}

/// The durable profile, as processes: a real Postgres — the durable profile's only backend
/// (ADR-0015) — and a server that is killed rather than drained.
///
/// Named `postgres_conformance` so `.config/nextest.toml` runs it in the one-thread `containers`
/// group, and gated on `CAPSULE_TEST_POSTGRES=1`. Without it every case here prints why it
/// skipped and passes, so `mise run test-rust` still needs no container runtime.
mod postgres_conformance {
    use std::process::Stdio;

    use capsule_test_postgres::{DATABASE, GATE, PostgresContainer, Request};
    use server_migration::MigratorTrait as _;

    use super::{
        EXAMPLE_ACCOUNT_KEY, EXAMPLE_SEED, Serving, run, seeded_blob, seeded_root, server,
    };

    /// A migrated Postgres, held for the length of a case.
    struct Backends {
        database_url: String,
        _postgres: PostgresContainer,
    }

    impl Backends {
        /// The settings a durable process needs on top of its blob root and signing key.
        fn environment(&self) -> [(&str, &str); 4] {
            [
                ("DATABASE_URL", self.database_url.as_str()),
                ("ATTESTATION_KEY_SEED", EXAMPLE_SEED),
                ("QUOTA_HARD_LIMIT", "unlimited"),
                ("ACCOUNT_SECRET_KEY", EXAMPLE_ACCOUNT_KEY),
            ]
        }
    }

    /// A migrated Postgres, or `None` — logged — unless the tier is admitted.
    async fn backends(case: &str) -> Option<Backends> {
        if std::env::var(GATE).ok().as_deref() != Some("1") {
            eprintln!(
                "skipping {case}: the durable process tier needs {GATE}=1 with a reachable \
                 container runtime"
            );
            return None;
        }
        let postgres = capsule_test_postgres::start(&Request::from_env())
            .await
            .unwrap_or_else(|error| panic!("the Postgres container starts: {error}"));
        let database_url = postgres.url(DATABASE);
        let connection = capsule_server::postgres::connect(&database_url)
            .await
            .expect("the container accepts a connection");
        // What an operator runs before the first `serve`: the server refuses an unmigrated
        // schema rather than migrating it itself.
        server_migration::Migrator::up(&connection, None)
            .await
            .expect("the schema applies");
        drop(connection);

        Some(Backends {
            database_url,
            _postgres: postgres,
        })
    }

    #[tokio::test]
    async fn the_doctor_is_satisfied_once_every_job_has_run() {
        let Some(backends) = backends("the doctor's job ages").await else {
            return;
        };
        let root = tempfile::tempdir().expect("a scratch directory");
        let path = root.path().display().to_string();
        let durable = |args: &[&str]| {
            let mut command = server(args);
            command.args(["--blob-root", &path]);
            command.envs(backends.environment());
            run(&mut command)
        };
        let (code, stdout, stderr) = durable(&["scrub"]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        let (code, stdout, stderr) = durable(&["doctor"]);
        assert_eq!(code, Some(1), "{stdout}{stderr}");
        assert!(stdout.contains("job_overdue (3, A)"), "{stdout}");

        // A dry run is not the job.
        durable(&["gc"]);
        assert_eq!(durable(&["doctor"]).0, Some(1));
        for job in [
            &["gc", "--apply"][..],
            &["purge", "--apply"][..],
            &["scrub", "--deep"][..],
        ] {
            let (code, stdout, stderr) = durable(job);
            assert_eq!(code, Some(0), "{job:?}: {stdout}{stderr}");
        }
        let (code, stdout, stderr) = durable(&["doctor"]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
    }

    /// The clock is moved by moving what the last purge recorded of it, as this host's own clock is
    /// not the test's to set.
    #[tokio::test]
    async fn a_purge_refuses_a_clock_that_jumped_since_the_last_one() {
        use sea_orm::{ConnectionTrait as _, DbBackend, Statement};

        let Some(backends) = backends("the purge clock").await else {
            return;
        };
        let root = tempfile::tempdir().expect("a scratch directory");
        let path = root.path().display().to_string();
        let purge = |acknowledged: Option<&str>| {
            let mut command = server(&["purge", "--apply", "--blob-root", &path]);
            command.envs(backends.environment());
            if let Some(acknowledged) = acknowledged {
                command.env("CLOCK_ACKNOWLEDGE_PURGE", acknowledged);
            }
            run(&mut command)
        };
        let connection = capsule_server::postgres::connect(&backends.database_url)
            .await
            .expect("the container accepts a connection");
        let execute = async |statement: &str| {
            connection
                .execute_raw(Statement::from_string(DbBackend::Postgres, statement))
                .await
                .expect("the statement runs")
        };

        let (code, stdout, stderr) = purge(None);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        assert!(stderr.contains("no earlier purge"), "{stderr}");
        let (code, stdout, stderr) = purge(None);
        assert_eq!(code, Some(0), "both clocks moved alike: {stdout}{stderr}");

        execute("UPDATE purge_clock SET wall_at = 1700000000000000").await;
        let (code, stdout, stderr) = purge(Some("2023-11-14T22:13:21Z"));
        assert_eq!(code, Some(1), "{stdout}{stderr}");
        assert!(stdout.is_empty(), "{stdout}");
        assert!(
            stderr.contains("CLOCK_ACKNOWLEDGE_PURGE=2023-11-14T22:13:20Z"),
            "{stderr}"
        );

        let (code, stdout, stderr) = purge(Some("2023-11-14T22:13:20Z"));
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        let (code, stdout, stderr) = purge(None);
        assert_eq!(code, Some(0), "the clock agrees again: {stdout}{stderr}");

        execute("UPDATE purge_clock SET wall_at = 1700000000000000, boot_id = 'another'").await;
        let (code, stdout, stderr) = purge(None);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        assert!(stderr.contains("booted since the last purge"), "{stderr}");
    }

    /// `gc --apply` in the durable profile, with no grace window, over `root`.
    fn durable_gc(root: &std::path::Path, backends: &Backends) -> (Option<i32>, String, String) {
        let root = root.display().to_string();
        let mut command = server(&[
            "gc",
            "--apply",
            "--grace-window-hours",
            "0",
            "--blob-root",
            &root,
        ]);
        for (key, value) in backends.environment() {
            command.env(key, value);
        }
        run(command.stdin(Stdio::null()))
    }

    /// **E2E case 11, the process tier.** A server killed outright loses nothing it committed,
    /// and the orphan a crashed finalization leaves is reclaimed across processes.
    ///
    /// `tests/upload.rs` proves the in-process half: a crash between the blob rename and the
    /// index commit leaves bytes at their content address that nothing references, and the
    /// collector marks them. What only processes can show is the rest of that story:
    ///
    /// 1. a `serve` that is `SIGKILL`ed — no drain, no shutdown hook — has still kept the account
    ///    it registered, because the next process over the same Postgres signs it in;
    /// 2. the orphan (seeded onto disk the way the crash leaves it: bytes, no row) is **marked**
    ///    by one `gc` process and is still on disk afterwards;
    /// 3. and is **swept** by the next `gc` process, which only a durable mark store makes
    ///    possible — the `--memory` profile's fresh process can only ever mark.
    #[tokio::test]
    async fn a_killed_server_loses_nothing_and_a_later_gc_sweeps_what_an_earlier_one_marked() {
        let Some(backends) = backends("E2E case 11 across processes").await else {
            return;
        };
        let (root, address) = seeded_root();
        let blob = seeded_blob(root.path(), &address);
        let environment = backends.environment();

        // 1. A durable server, and an account in it.
        let serving = Serving::spawn_with(root.path(), &[], &environment);
        let auth = capsule_sdk::auth::AuthClient::new(&format!("{}/v1/auth", serving.base_url))
            .expect("a base url");
        auth.register(
            "somebody@example.test",
            "correct horse battery staple",
            &crate::proof(),
        )
        .await
        .expect("registration succeeds");
        // `Drop` is `SIGKILL`: the process gets no chance to flush or drain anything.
        drop(serving);

        let serving = Serving::spawn_with(root.path(), &[], &environment);
        let auth = capsule_sdk::auth::AuthClient::new(&format!("{}/v1/auth", serving.base_url))
            .expect("a base url");
        let signed_in = auth
            .login("somebody@example.test", "correct horse battery staple")
            .await
            .expect("the account a killed process registered signs in to the next one");
        assert!(signed_in.into_session().is_ok());
        assert_eq!(serving.terminate(), Some(0));

        // 2. The first pass marks the orphan and leaves it.
        let (code, stdout, stderr) = durable_gc(root.path(), &backends);
        assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
        assert!(stdout.contains("marked (1)"), "{stdout}");
        assert!(!stdout.contains("swept ("), "{stdout}");
        assert!(blob.is_file(), "a first look never sweeps");

        // 3. A later process sweeps it, because the mark outlived the process that wrote it.
        let (code, stdout, stderr) = durable_gc(root.path(), &backends);
        assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
        assert!(stdout.contains("swept (1)"), "{stdout}");
        assert!(stdout.contains(&address), "{stdout}");
        assert!(!blob.exists(), "the orphan is reclaimed");
    }
}

/// `healthcheck` against `address`, as a container runtime runs it: environment only, no keys.
fn healthcheck(address: std::net::SocketAddr) -> (Option<i32>, String, String) {
    run(server(&["healthcheck"])
        .env("SERVER_HOST", address.ip().to_string())
        .env("SERVER_PORT", address.port().to_string()))
}

#[test]
fn healthcheck_exits_zero_against_a_live_server_and_one_once_it_is_gone() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let serving = Serving::spawn(root.path());
    let address: std::net::SocketAddr = serving
        .base_url
        .strip_prefix("http://")
        .expect("a plain HTTP base")
        .parse()
        .expect("an address");

    assert_eq!(healthcheck(address).0, Some(0));
    // The assembled readiness, on the in-memory arm: the blob root alone.
    let ready = tokio::runtime::Runtime::new()
        .expect("a runtime")
        .block_on(reqwest::get(format!("{}/readyz", serving.base_url)))
        .expect("an answer");
    assert_eq!(ready.status(), reqwest::StatusCode::OK);
    // The image binds every interface; the check then goes through loopback.
    let unspecified = std::net::SocketAddr::new([0, 0, 0, 0].into(), address.port());
    assert_eq!(healthcheck(unspecified).0, Some(0));

    assert_eq!(serving.terminate(), Some(0));
    assert_eq!(healthcheck(address).0, Some(1));
}

#[test]
fn healthcheck_exits_one_when_the_listener_accepts_and_never_answers() {
    let hung = std::net::TcpListener::bind(EPHEMERAL).expect("a listener");
    let started = Instant::now();
    let (code, _, stderr) = healthcheck(hung.local_addr().expect("bound"));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("did not answer"), "{stderr}");
    assert!(started.elapsed() < Duration::from_secs(20), "bounded");
}

#[test]
fn sigterm_before_the_listener_binds_stops_cleanly() {
    // A database that accepts the connection and never speaks holds boot open, so the signal
    // lands before anything is bound.
    let database = std::net::TcpListener::bind(EPHEMERAL).expect("a listener");
    let root = tempfile::tempdir().expect("a scratch directory");
    let mut child = server(&["serve", "--listen", EPHEMERAL])
        .env("BLOB_ROOT", root.path())
        .env(
            "DATABASE_URL",
            format!(
                "postgres://nobody@{}/nothing",
                database.local_addr().expect("bound")
            ),
        )
        .env("JWT_ED25519_DER", EXAMPLE_DER)
        .env("ATTESTATION_KEY_SEED", EXAMPLE_SEED)
        .env("QUOTA_HARD_LIMIT", "unlimited")
        .env("ACCOUNT_SECRET_KEY", EXAMPLE_ACCOUNT_KEY)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("the binary spawns");
    // Boot has reached the database, which it does only after the stop listener is installed.
    let _held = database.accept().expect("boot connects to the database");

    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("kill runs");
    assert!(status.success(), "the signal was delivered");
    let deadline = Instant::now() + Duration::from_secs(5);
    let code = loop {
        if let Some(status) = child.try_wait().expect("waitable") {
            break status.code();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("a stop during boot was not honoured");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(code, Some(0));
}

/// A server holding one request open, whose stderr is captured at `RUST_LOG=debug`.
///
/// The request's body never arrives, so the drain cannot finish and only the timeout or a second
/// signal ends it.
fn serving_one_stuck_request(
    root: &std::path::Path,
    shutdown_seconds: &str,
) -> (Child, std::net::TcpStream) {
    use std::io::Write as _;

    let mut child = server(&["serve", "--listen", EPHEMERAL, "--memory"])
        .env("BLOB_ROOT", root)
        .env("JWT_ED25519_DER", EXAMPLE_DER)
        .env("SHUTDOWN_TIMEOUT_SECONDS", shutdown_seconds)
        .env("RUST_LOG", "capsule_server=debug")
        .stdout(Stdio::piped())
        .stderr(Stdio::from(
            std::fs::File::create(root.join("stderr")).expect("a log file"),
        ))
        .spawn()
        .expect("the binary spawns");
    let address = BufReader::new(child.stdout.take().expect("piped"))
        .lines()
        .map(|line| line.expect("readable"))
        .find_map(|line| line.strip_prefix("listening on http://").map(str::to_owned))
        .expect("the server reports its address");
    let mut stuck = std::net::TcpStream::connect(&address).expect("connects");
    write!(
        stuck,
        "POST /v1/auth/login HTTP/1.1\r\nHost: {address}\r\nX-Capsule-Protocol: {}\r\n\
         Content-Type: application/json\r\nContent-Length: 10\r\n\r\n{{",
        capsule_server::upload::policy::DEFAULT_PROTOCOL_MAX
    )
    .expect("the request head is sent");
    // Received, so the drain has it to wait for.
    let deadline = Instant::now() + BIND_TIMEOUT;
    while !logged(root, "request received") {
        assert!(Instant::now() < deadline, "the request was never received");
        std::thread::sleep(Duration::from_millis(25));
    }
    (child, stuck)
}

/// Whether the captured stderr mentions `text`.
fn logged(root: &std::path::Path, text: &str) -> bool {
    std::fs::read_to_string(root.join("stderr"))
        .expect("the log is readable")
        .contains(text)
}

/// Send `child` a `SIGTERM`.
fn sigterm(child: &Child) {
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("kill runs");
    assert!(status.success(), "the signal was delivered");
}

#[test]
fn a_drain_that_times_out_still_waits_for_activity_writes_and_exits_non_zero() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let (mut child, _stuck) = serving_one_stuck_request(root.path(), "1");
    sigterm(&child);
    let status = child.wait().expect("waitable");
    assert_eq!(status.code(), Some(1), "an unfinished drain is a failure");
    assert!(
        logged(root.path(), "waiting for detached account activity writes"),
        "the activity drain was skipped"
    );
}

#[test]
fn a_second_signal_does_not_wait_for_the_drain() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let (mut child, _stuck) = serving_one_stuck_request(root.path(), "600");
    sigterm(&child);
    // Two signals at once may be delivered as one, so the second waits for the first to count.
    std::thread::sleep(Duration::from_millis(500));
    assert!(child.try_wait().expect("waitable").is_none(), "draining");
    sigterm(&child);
    let deadline = Instant::now() + EXIT_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().expect("waitable") {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("a second signal did not stop the server");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(status.code(), Some(1), "an unfinished drain is a failure");
}

/// A rotation from end to end: the printed history is what `serve` accepts under the new seed, and
/// refuses under the old one.
#[test]
fn a_rotated_attestation_key_boots_with_the_history_the_command_printed() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let [old, new] = [[1u8; 64], [2u8; 64]].map(|seed| BASE64.encode(seed));
    let (code, document, stderr) = run(server(&["rotate-attestation-key"])
        .env("SERVER_DOMAIN", "capsule.example")
        .env("ATTESTATION_KEY_SEED", &old)
        .env("ATTESTATION_KEY_NEXT_SEED", &new));
    assert_eq!(code, Some(0), "{stderr}");
    let history = root.path().join("keys.json");
    std::fs::write(&history, document).expect("the history is written");

    let again = |seed: &str| {
        run(server(&["rotate-attestation-key"])
            .env("SERVER_DOMAIN", "capsule.example")
            .env("ATTESTATION_KEY_HISTORY", &history)
            .env("ATTESTATION_KEY_SEED", seed)
            .env("ATTESTATION_KEY_NEXT_SEED", BASE64.encode([3u8; 64])))
    };
    let (code, longer, stderr) = again(&new);
    assert_eq!(code, Some(0), "{stderr}");
    let longer: serde_json::Value = serde_json::from_str(&longer).expect("one JSON document");
    assert_eq!(longer["keys"].as_array().map(Vec::len), Some(3));

    let (code, _, stderr) = again(&old);
    assert_ne!(code, Some(0));
    assert!(stderr.contains("ATTESTATION_KEY_HISTORY"), "{stderr}");
}

#[test]
fn rotating_an_attestation_key_names_every_setting_it_lacks() {
    let (code, _, stderr) = run(&mut server(&["rotate-attestation-key"]));
    assert_eq!(code, Some(2));
    for key in [
        "SERVER_DOMAIN",
        "ATTESTATION_KEY_SEED",
        "ATTESTATION_KEY_NEXT_SEED",
    ] {
        assert!(stderr.contains(key), "{key} is not in {stderr}");
    }
}

/// The proof a server on its default domain registers `somebody@example.test` with.
fn proof() -> capsule_core::crypto::registration::RegistrationProof {
    let key = capsule_core::crypto::keys::HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    capsule_core::crypto::registration::RegistrationProof::sign(
        &key,
        "localhost",
        "somebody@example.test",
    )
}
