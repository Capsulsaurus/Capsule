//! **Kill-anywhere** (issue #678): the real `capsule` binary and the real `capsule-server`
//! binary over a fixture corpus, with a process `SIGKILL`ed at a seeded point during a phase
//! and the phase rerun until it converges.
//!
//! The harness covers the whole pipeline — import, push and restore, the CLI or the server as
//! the victim. Every seed runs all three [`PHASES`], and each must converge. Every phase is cut
//! at its seeded point first, whichever process that point kills: a push cut between a
//! finalization's claim and its index write leaves a stranded session the rerun's finalize
//! recovers, and a restore cut mid-fetch is resumed by the rerun.
//!
//! This is **E2E case 11's process-restart variant** — a server killed outright mid-transfer
//! loses nothing it committed and leaves nothing referencing bytes it never stored — and the
//! crash halves of **E2E case 2** (import + upload + finalize, whose in-process half is
//! `case_02_import_upload_finalize.rs`) and **E2E case 6** (restore).
//!
//! # What converges
//!
//! For each seed, a fresh account and library, then for each phase in order: a killed phase
//! runs once with its kill point armed, then reruns unkilled and must exit zero.
//! After each phase:
//!
//! - **every asset durable exactly once** — the library holds one asset per corpus file, the
//!   final `capsule push --json` reports every one verified (durable verdict plus a signed custody
//!   receipt per blob) and none failed, and the server's feed lists exactly the library's assets,
//!   each with its original held;
//! - **no orphaned index rows** — the server's own integrity scrub, run over the same Postgres
//!   and blob root, finds no row without its blob, no chain or ledger fault, and no
//!   mirrored fact out of step. What a crash may legitimately leave — bytes nothing references,
//!   debris under the blob root, a stage with no session — is the collector's to reclaim, and is
//!   counted in the log rather than failed, and nothing else is filtered;
//! - **a byte-equal restore** — the rerun of `capsule restore` reports no failed asset and one
//!   outcome per library asset, and the files in its output directory are the corpus, byte for
//!   byte.
//!
//! A collector with no grace window runs beside every seeded phase (#1366, #1367). Whatever it can
//! take from a finalization shows as a row without its blob, or as a phase that never converges.
//!
//! A kill point is a fraction of the phase (see `capsule_e2e::killpoints`), scaled by how long
//! the same phase took in an unkilled baseline run over the same corpus. A point that lands
//! after the process already exited is logged as such: the rerun must converge either way.
//!
//! # Running it
//!
//! It needs a container runtime for Postgres, so it skips — one line on stderr, and
//! a pass — unless `CAPSULE_TEST_KILL_ANYWHERE=1`. `CAPSULE_KILL_SEED` names the first seed and
//! `CAPSULE_KILL_SEEDS` how many to try; every seed's schedule is printed, so a nightly failure
//! replays with `CAPSULE_KILL_SEED=<seed> CAPSULE_KILL_SEEDS=1`. Rootless podman needs
//! `CAPSULE_TEST_CONTAINER_CLI=podman` and `CAPSULE_TEST_CONTAINER_USERNS=keep-id`, as the
//! server's container tiers do. `CAPSULE_KILL_LOG_DIR` keeps every process's output after the run, and
//! `CAPSULE_E2E_SERVER_LOG` / `CAPSULE_E2E_CLI_LOG` set the processes' `RUST_LOG`.

#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use capsule_e2e::fixtures::synthetic_jpeg_sized;
use capsule_e2e::killpoints::{self, KillPlan, KillPoint, Phase, Victim};
use capsule_e2e::processes::{Binaries, Cli, CliOutput, ServerProcess};
use capsule_e2e::{
    ACCOUNT_SECRET_KEY, ATTESTATION_KEY_SEED, Device, JWT_ED25519_DER, PASSPHRASE, PASSWORD,
    SHIPPED_KDF, auth_base_of, feed_at,
};
use capsule_library::lifecycle::Workspace;
use capsule_sdk::auth::AuthClient;
use capsule_sdk::sync::ChangeKind;
use capsule_server::client_addr::ClientAddr;
use capsule_server::config::{Config, Demands, Overrides};
use capsule_server::counter::postgres::PostgresCounters;
use capsule_server::counter::{CounterKey, CounterStore as _};
use capsule_server::scrub::{self, Depth, Finding};
use capsule_server::{boot, gc};
use capsule_test_postgres::{DATABASE, PostgresContainer, Request};
use server_migration::MigratorTrait as _;
use tempfile::TempDir;
use uuid::Uuid;

/// The phases every run drives, in pipeline order, each asserted to converge.
const PHASES: [Phase; 3] = [Phase::Import, Phase::Push, Phase::Restore];

/// The variable that admits the suite.
const GATE: &str = "CAPSULE_TEST_KILL_ANYWHERE";

/// The variable naming a directory to keep every process's logs in, so a failed run can be
/// read afterwards (CI uploads it). Unset, the logs go to a temp directory.
const LOG_DIR_VAR: &str = "CAPSULE_KILL_LOG_DIR";

/// How long any one `capsule` run may take before the suite fails it. A CLI that outlives this
/// after its server came back is a hang, which is a finding in its own right.
const CLI_BOUND: Duration = Duration::from_secs(180);

/// Scrub findings a crash may legitimately leave behind: the collector's work, not a fault.
const RECLAIMABLE: &[&str] = &["orphan", "debris", "stale_stage"];

/// The fixture corpus: distinct stills, so every file is its own asset. One is past the
/// thumbnail tier's 256-pixel cap, so a real derivative rides the preview tier and a kill can
/// land between tiers; the rest stay small to keep a seed fast.
fn corpus() -> Vec<(String, Vec<u8>)> {
    [(8, 8), (16, 8), (8, 16), (24, 16), (16, 32), (264, 264)]
        .into_iter()
        .map(|(width, height)| {
            (
                format!("still-{width}x{height}.jpg"),
                synthetic_jpeg_sized(width, height),
            )
        })
        .collect()
}

/// A migrated Postgres, held for the length of the test.
struct Backends {
    database_url: String,
    _postgres: PostgresContainer,
}

impl Backends {
    async fn start() -> Self {
        let postgres = capsule_test_postgres::start(&Request::from_env())
            .await
            .unwrap_or_else(|error| panic!("the Postgres container starts: {error}"));
        let database_url = postgres.url(DATABASE);
        let connection = capsule_server::postgres::connect(&database_url)
            .await
            .expect("the container accepts a connection");
        // What an operator runs before the first `serve`.
        server_migration::Migrator::up(&connection, None)
            .await
            .expect("the schema applies");
        drop(connection);

        Self {
            database_url,
            _postgres: postgres,
        }
    }

    /// Clear the loopback source's registration budget, as the operator of this deployment.
    ///
    /// Every run registers a fresh account from `127.0.0.1`, and a soak shard's baseline plus its
    /// seeds outnumber the hourly allowance of
    /// [`REGISTRATION_SOURCE`](capsule_server::counter::budgets::REGISTRATION_SOURCE), so
    /// without this the limiter refuses a seed's account before any kill point is reached
    /// (#1355). The budget is the server's defence against an account sweep, not something this
    /// suite tests: it is reset through the server's own
    /// [`CounterStore`](capsule_server::counter::CounterStore) over the shared Postgres, under
    /// the key the register route charges, and left in force for every other source and budget.
    async fn reopen_registrations(&self) {
        let connection = capsule_server::postgres::connect(&self.database_url)
            .await
            .expect("the container accepts a connection");
        let loopback = ClientAddr::new(Some(IpAddr::V4(Ipv4Addr::LOCALHOST))).source_key();
        PostgresCounters::new(connection)
            .reset(&CounterKey::RegistrationSource(loopback))
            .await
            .expect("the registration budget resets");
    }

    /// What a durable server process reads on top of its blob root.
    fn environment(&self) -> Vec<(String, String)> {
        vec![
            ("DATABASE_URL".to_owned(), self.database_url.clone()),
            ("QUOTA_HARD_LIMIT".to_owned(), "unlimited".to_owned()),
            ("JWT_ED25519_DER".to_owned(), JWT_ED25519_DER.to_owned()),
            (
                "ATTESTATION_KEY_SEED".to_owned(),
                ATTESTATION_KEY_SEED.to_owned(),
            ),
            (
                "ACCOUNT_SECRET_KEY".to_owned(),
                ACCOUNT_SECRET_KEY.to_owned(),
            ),
        ]
    }
}

/// Everything the seeds share: the backends, one blob root, and the server process over them.
struct World {
    binaries: Binaries,
    backends: Backends,
    blob_root: TempDir,
    /// Where every process's stdout and stderr go: [`LOG_DIR_VAR`] when set, so the logs
    /// outlive a failed run, else a temp directory removed with the world.
    logs: PathBuf,
    _logs_temp: Option<TempDir>,
    server: ServerProcess,
}

impl World {
    async fn start() -> Self {
        let binaries = Binaries::build();
        let backends = Backends::start().await;
        let blob_root = tempfile::tempdir().expect("a temp blob root");
        let (logs, logs_temp) = if let Some(dir) = std::env::var_os(LOG_DIR_VAR) {
            let dir = PathBuf::from(dir);
            std::fs::create_dir_all(&dir).expect("the log directory");
            (dir, None)
        } else {
            let temp = tempfile::tempdir().expect("a temp log directory");
            (temp.path().to_owned(), Some(temp))
        };
        let server = ServerProcess::spawn(
            &binaries.server,
            blob_root.path(),
            backends.environment(),
            &logs,
        );
        eprintln!(
            "kill-anywhere: server at {}, logs under {}",
            server.base_url(),
            logs.display()
        );
        Self {
            binaries,
            backends,
            blob_root,
            logs,
            _logs_temp: logs_temp,
            server,
        }
    }

    /// The operator's workers over the same Postgres and blob root the server process writes,
    /// assembled in-process through the composition root the subcommands run.
    async fn maintenance(&self) -> boot::Maintenance {
        let mut env: BTreeMap<String, String> = self.backends.environment().into_iter().collect();
        env.insert(
            "BLOB_ROOT".to_owned(),
            self.blob_root.path().display().to_string(),
        );
        // No window: what keeps a blob is then only what names it (#1366, #1367).
        env.insert("GC_GRACE_WINDOW_HOURS".to_owned(), "0".to_owned());
        let config = Config::load(&env, &Overrides::default(), Demands::Maintenance)
            .expect("the durable maintenance profile loads");
        boot::assemble_maintenance(&config)
            .await
            .expect("the maintenance workers assemble over the durable backends")
    }

    /// Collect without pause until the answer is dropped, beside whatever the phases do.
    async fn collect_throughout(&self) -> Collecting {
        let maintenance = self.maintenance().await;
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let task = tokio::spawn(async move {
            let mut swept = 0;
            while !stopping.load(Ordering::SeqCst) {
                swept += gc::collect(&maintenance.collection, gc::Mode::Apply)
                    .await
                    .expect("a collection pass finishes")
                    .swept
                    .len();
                tokio::task::yield_now().await;
            }
            swept
        });
        Collecting { stop, task }
    }

    /// The server's integrity scrub, `capsule-server scrub`, with the findings typed rather than
    /// parsed out of a report.
    async fn scrub(&self) -> Vec<Finding> {
        let maintenance = self.maintenance().await;
        scrub::scrub(&maintenance.scrub, Depth::Structural)
            .await
            .expect("the scrub finishes")
            .findings
    }
}

/// A collector running beside the pipeline.
struct Collecting {
    stop: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<usize>,
}

impl Collecting {
    /// Stop after the pass under way, answering how many blobs were swept.
    async fn stop(self) -> usize {
        self.stop.store(true, Ordering::SeqCst);
        self.task.await.expect("every collection pass finished")
    }
}

/// One account, its library, its corpus and its CLI: what one seed (or the baseline) works on.
struct Run {
    label: String,
    email: String,
    library: TempDir,
    corpus_dir: TempDir,
    out: TempDir,
    cli: Cli,
}

impl Run {
    /// Register an account, create its library bound to the account with its directory
    /// published and its default album provisioned (the harness's [`Device::register_at`]), put
    /// the corpus on disk, and sign the CLI in with `capsule auth login`.
    ///
    /// The library is created in-process because `capsule auth escrow`, the CLI's way to bind a
    /// library, confirms its secret on an interactive prompt. It is wrapped at the cheapest cost
    /// the shipped binary accepts, and every `capsule` below pays that cost to unlock it.
    async fn provision(world: &World, label: &str) -> Self {
        world.backends.reopen_registrations().await;
        let device = Device::register_at(world.server.base_url(), label, SHIPPED_KDF).await;
        let Device {
            email,
            root: library,
            workspace,
            ..
        } = device;
        drop(workspace);

        let corpus_dir = tempfile::tempdir().expect("a temp corpus directory");
        for (name, bytes) in corpus() {
            std::fs::write(corpus_dir.path().join(name), bytes).expect("the corpus writes");
        }
        let log_dir = world.logs.join(label);
        std::fs::create_dir_all(&log_dir).expect("the run's log directory");
        let mut cli = Cli::new(&world.binaries.cli, world.server.base_url(), &log_dir);
        let _ = cli
            .run(
                &["auth", "login", "--email", &email, "--password-stdin"],
                &format!("{PASSWORD}\n"),
                CLI_BOUND,
            )
            .success();
        Self {
            label: label.to_owned(),
            email,
            library,
            corpus_dir,
            out: tempfile::tempdir().expect("a temp restore directory"),
            cli,
        }
    }

    /// The `capsule` arguments that run `phase` over this run's library.
    fn args(&self, phase: Phase) -> Vec<OsString> {
        let library = self.library.path().as_os_str().to_owned();
        let mut args: Vec<OsString> = match phase {
            Phase::Import => vec![
                "import".into(),
                self.corpus_dir.path().as_os_str().to_owned(),
            ],
            Phase::Push => vec!["push".into(), "--json".into()],
            Phase::Restore => vec![
                "restore".into(),
                "--out".into(),
                self.out.path().as_os_str().to_owned(),
                "--json".into(),
            ],
        };
        args.extend(["--library".into(), library, "--passphrase-stdin".into()]);
        args
    }

    /// Run `phase` to completion, unkilled.
    fn run(&mut self, phase: Phase) -> CliOutput {
        let args = self.args(phase);
        self.cli.run(&args, &passphrase_line(), CLI_BOUND)
    }

    /// Run `phase` with `point` armed: `SIGKILL` its victim once `point.delay(reference)` has
    /// passed, restart the server at once if it was the victim, and let the CLI finish however
    /// it does. What the cut process managed is whatever the rerun finds.
    fn run_killed(&mut self, world: &mut World, point: KillPoint, reference: Duration) {
        let delay = point.delay(reference);
        let args = self.args(point.phase);
        let mut running = self.cli.spawn(&args, &passphrase_line());
        std::thread::sleep(delay.saturating_sub(running.elapsed()));
        let cut = match point.victim {
            Victim::Cli => {
                let cut = running.kill();
                let _ = running.wait(CLI_BOUND);
                cut
            }
            Victim::Server => {
                let cli_running = running.is_running();
                world.server.kill();
                world.server.restart();
                let output = running.wait(CLI_BOUND);
                eprintln!(
                    "  {} under a killed server exited {}",
                    point.phase.name(),
                    output.status
                );
                cli_running
            }
        };
        eprintln!(
            "  {}: SIGKILL {:?} at {}‰ ({delay:?}): {}",
            point.phase.name(),
            point.victim,
            point.permille,
            if cut {
                "cut the phase mid-flight"
            } else {
                "the phase had already finished"
            }
        );
    }

    /// The library as a fresh open sees it.
    fn library_assets(&self) -> BTreeSet<Uuid> {
        let workspace = Workspace::open(self.library.path(), PASSPHRASE, SHIPPED_KDF)
            .expect("the library opens after every kill");
        workspace.asset_ids().into_iter().collect()
    }
}

/// The library passphrase as `--passphrase-stdin` reads it.
fn passphrase_line() -> String {
    format!(
        "{}\n",
        std::str::from_utf8(PASSPHRASE).expect("the fixture passphrase is UTF-8")
    )
}

/// Assert `phase` has converged for `run`, after its unkilled rerun exited zero with `output`.
async fn assert_converged(world: &World, run: &Run, phase: Phase, output: &CliOutput) {
    let corpus = corpus();
    let library = run.library_assets();
    assert_eq!(
        library.len(),
        corpus.len(),
        "{}: one library asset per corpus file, each imported exactly once",
        run.label
    );

    match phase {
        Phase::Import => {}
        Phase::Push => {
            let summary = output.json();
            assert_eq!(
                summary["assets"],
                corpus.len(),
                "{}: {summary:#}",
                run.label
            );
            assert_eq!(
                summary["verified_assets"],
                corpus.len(),
                "{}: every asset reaches verified custody: {summary:#}",
                run.label
            );
            assert_eq!(summary["failed_assets"], 0, "{}: {summary:#}", run.label);

            // The server lists exactly the library's assets, each with its original held.
            let session = AuthClient::new(&auth_base_of(world.server.base_url()))
                .expect("the auth base parses")
                .login(&run.email, PASSWORD)
                .await
                .expect("the account signs in")
                .into_session()
                .expect("no second factor");
            let mut latest: BTreeMap<Uuid, (u64, bool, ChangeKind)> = BTreeMap::new();
            for entry in feed_at(world.server.base_url(), session).await {
                let id = std::str::from_utf8(&entry.asset_id)
                    .ok()
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .expect("a feed entry names its asset by id");
                let newer = latest
                    .get(&id)
                    .is_none_or(|(seq, ..)| *seq < entry.sync_seq);
                if newer {
                    latest.insert(id, (entry.sync_seq, entry.original_held, entry.kind));
                }
            }
            let listed: BTreeSet<Uuid> = latest.keys().copied().collect();
            assert_eq!(
                listed, library,
                "{}: the server indexes exactly the library's assets",
                run.label
            );
            for (id, (_, held, kind)) in &latest {
                assert!(*held, "{}: {id}'s original is held", run.label);
                assert_ne!(*kind, ChangeKind::Deleted, "{}: {id} is live", run.label);
            }

            assert_store_clean(world, &run.label).await;
        }
        Phase::Restore => {
            let summary = output.json();
            assert_eq!(summary["failed"], 0, "{}: {summary:#}", run.label);
            let restored: BTreeSet<Uuid> = summary["outcomes"]
                .as_array()
                .expect("outcomes is a list")
                .iter()
                .map(|outcome| {
                    Uuid::parse_str(outcome["asset_id"].as_str().expect("an asset id"))
                        .expect("a UUID")
                })
                .collect();
            assert_eq!(restored, library, "{}: every asset restores", run.label);

            let mut written = restored_files(run.out.path());
            let mut expected: Vec<Vec<u8>> = corpus.into_iter().map(|(_, bytes)| bytes).collect();
            written.sort();
            expected.sort();
            assert!(
                written == expected,
                "{}: the restored files are the corpus byte for byte ({} written, {} expected)",
                run.label,
                written.len(),
                expected.len()
            );
        }
    }
}

/// Every file `capsule restore` wrote: the output directory minus its staging directory.
fn restored_files(out: &Path) -> Vec<Vec<u8>> {
    std::fs::read_dir(out)
        .expect("the restore directory reads")
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path: &PathBuf| path.is_file())
        .map(|path| std::fs::read(path).expect("a restored file reads"))
        .collect()
}

/// The scrub finds nothing but what a crash may leave for the collector.
async fn assert_store_clean(world: &World, label: &str) {
    let findings = world.scrub().await;
    let mut reclaimable: BTreeMap<&str, usize> = BTreeMap::new();
    let faults: Vec<&Finding> = findings
        .iter()
        .filter(|finding| {
            let class = finding.class();
            let tolerated = RECLAIMABLE.contains(&class);
            if tolerated {
                *reclaimable.entry(class).or_default() += 1;
            }
            !tolerated
        })
        .collect();
    eprintln!("  scrub after {label}: reclaimable {reclaimable:?}");
    assert!(
        faults.is_empty(),
        "{label}: the scrub found index faults: {faults:#?}"
    );
}

/// The unkilled baseline: the pipeline once, converged, timing each phase for the kill points.
async fn baseline(world: &World) -> BTreeMap<Phase, Duration> {
    let mut run = Run::provision(world, "baseline").await;
    let mut reference = BTreeMap::new();
    for phase in PHASES {
        let output = run.run(phase).success();
        eprintln!("baseline {}: {:?}", phase.name(), output.elapsed);
        assert_converged(world, &run, phase, &output).await;
        reference.insert(phase, output.elapsed);
    }
    reference
}

#[tokio::test(flavor = "multi_thread")]
async fn every_seeded_kill_converges_to_durable_once_and_indexed_once() {
    if std::env::var(GATE).ok().as_deref() != Some("1") {
        eprintln!(
            "skipping kill-anywhere: set {GATE}=1 with a container CLI on PATH (`docker`, or \
             name another in CAPSULE_TEST_CONTAINER_CLI) to run it"
        );
        return;
    }
    let seeds = killpoints::seeds_from_env().unwrap_or_else(|error| panic!("{error}"));
    let mut world = World::start().await;
    let reference = baseline(&world).await;

    for seed in seeds {
        let plan = KillPlan::from_seed(seed);
        eprintln!(
            "seed {seed} (replay: {}={seed} {}=1): {:?}",
            killpoints::SEED_VAR,
            killpoints::SEEDS_VAR,
            plan.points
        );
        let mut run = Run::provision(&world, &format!("seed-{seed}")).await;
        for phase in PHASES {
            let collecting = world.collect_throughout().await;
            run.run_killed(&mut world, plan.point(phase), reference[&phase]);
            let output = run.run(phase).success();
            let swept = collecting.stop().await;
            eprintln!("  the collector swept {swept} blobs meanwhile");
            assert_converged(&world, &run, phase, &output).await;
        }
    }
}
