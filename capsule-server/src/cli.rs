//! The `capsule-server` command line: one binary, several subcommands.
//!
//! # One binary and not four
//!
//! The Salvo tree shipped `capsule-gc`, `capsule-scrub`, `capsule-keygen` and `gen_openapi` as
//! separate `[[bin]]`s. Four executables would each need their own copy of the configuration
//! loader and the adapter seam — which is the duplication [`crate::boot`] exists to prevent —
//! and `design/filesystem/maintenance.md` calls the scrub "an operator-invoked command,
//! schedulable as a job" rather than a distinct executable. `capsule-cli` already sets the
//! one-binary-many-subcommands precedent.
//!
//! # Why the bodies live here and not in `main`
//!
//! `main.rs` installs error reporting and dispatches; everything a subcommand actually does is
//! in this module, in the library. That is what lets `tests/binary.rs` assert against the same
//! code the binary runs, and it is the shape `capsule-cli/src/main.rs` already has.
//!
//! # stdout is a data channel
//!
//! Every log line goes to **stderr**. `gen-openapi` writes a path to stdout and the operator
//! commands write a report there, and a subscriber sharing that stream is how a pipeline ends up
//! parsing a log line. `capsule-cli/tests/cull_round_trip.rs` has to set `RUST_LOG=off` to keep
//! stdout parseable, which is the failure mode being avoided here.

mod account;
mod doctor;
mod probe;
mod stop;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use color_eyre::eyre::{Context as _, Result, bail, eyre};
use kynos::server::shutdown::Shutdown;
use kynos::server::{BoundServer, Server};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt as log_fmt};

pub use self::account::AccountAction;
use crate::boot::{self, Assembled, Maintenance};
use crate::config::{Config, Demands, Environment, LogFormat, Overrides, ProcessEnvironment};
use crate::federation::{
    BlockOutcome, Blocked, PeerId, PeerRecord, PeerTier, PinOutcome, UnblockOutcome,
    parse_signing_key,
};
use crate::gc::quarantine::PruneReport;
use crate::gc::{AcceptedBreak, CollectionReport, Mode, PurgeReport};
use crate::jobs::Job;
use crate::ledger::ChainFault;
use crate::ledger::rebuild::RebuildReport;
use crate::ledger::rebuild::sizes::{Resized, SizeRepairReport, ZeroSized};
use crate::moderation::FederatedReport;
use crate::scrub::{Depth, ScrubReport};
use crate::store::UserId;

/// The exit code a configuration refusal produces.
///
/// Two, and distinct from [`EXIT_FINDINGS`] on purpose: a wrapper script has to be able to tell
/// "you configured this wrongly" from "the store is not clean", and both being `1` would make a
/// misconfigured cron job look like a corrupted store. It is also the code clap itself uses for
/// a usage error, so the two kinds of "the invocation was wrong" agree.
pub const EXIT_MISCONFIGURED: u8 = 2;

/// The exit code a read-only check produces when it found something.
///
/// One. `design/filesystem/maintenance.md` requires that the scrub "exits non-zero, and mutates
/// nothing", which is what makes it usable as a monitoring probe.
pub const EXIT_FINDINGS: u8 = 1;

/// How many tombstoned assets one `purge` pass considers.
///
/// A bound rather than a policy: the pass walks the index and a retention sweep on a large
/// deployment should be a job that finishes, not one that holds a read for an hour. An operator
/// who wants more runs it again.
const DEFAULT_PURGE_LIMIT: usize = 1_000;

/// How many bytes one `scrub --deep` pass will read when no budget is given.
///
/// One gibibyte. `Depth::Deep` carries a budget precisely because re-hashing every blob is
/// heavy I/O by definition, and "a scrub that saturates the disk is a scrub an operator turns
/// off". A truncated pass says so in its report, so the default cannot silently pass a store it
/// did not finish looking at.
const DEFAULT_SCRUB_BUDGET: u64 = 1024 * 1024 * 1024;

/// The Capsule server.
#[derive(Debug, Parser)]
#[command(name = "capsule-server", author, version, about, long_about = None)]
pub struct Cli {
    /// Read settings from a configuration file.
    ///
    /// Reserved and **not implemented**: every setting is read from the environment. The flag
    /// exists so the refusal is a sentence rather than clap's "unexpected argument".
    #[arg(long, value_name = "PATH", global = true)]
    pub config: Option<PathBuf>,

    /// What to do.
    #[command(subcommand)]
    pub command: Command,
}

/// Where a subcommand's state lives.
///
/// Flattened into every subcommand that touches a store rather than declared once on [`Cli`],
/// because `gen-openapi` touches none and a global `--blob-root` would advertise otherwise.
#[derive(Debug, Args)]
pub struct BackendArgs {
    /// The filesystem tree ciphertext blobs are written to (`BLOB_ROOT`).
    #[arg(long, value_name = "PATH")]
    pub blob_root: Option<PathBuf>,

    /// Run on the in-memory adapters instead of Postgres.
    ///
    /// A development profile, and an explicit act: a deployment that merely forgot `DATABASE_URL`
    /// must fail closed rather than come up holding state it loses on the next restart.
    #[arg(long)]
    pub memory: bool,
}

/// The things this binary does.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Accept requests until a termination signal, then drain.
    Serve {
        /// The address to bind (`SERVER_HOST`/`SERVER_PORT`, default `0.0.0.0:3000`).
        ///
        /// Port `0` asks the operating system to choose one, and the chosen address is written
        /// to stdout — see `serve`.
        #[arg(long, value_name = "HOST:PORT")]
        listen: Option<SocketAddr>,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Sweep blobs nothing references any more, and account activity past retention.
    ///
    /// Two passes, by design: a blob that reaches zero references is *marked*, and a later pass
    /// sweeps it once the grace window has passed and the count is still zero. That is what
    /// gives an in-flight finalization retry time to re-reference it. Every pass also deletes
    /// the account activity events older than the 90-day retention window, which an account
    /// that stopped recording would otherwise keep; a dry run counts them.
    ///
    /// No blob is marked or swept while an owner ledger does not verify, because a rebuild may
    /// have left healthy blobs without a row. Checking a signed ledger takes
    /// `ATTESTATION_KEY_SEED`. The report names the ledgers, and the pass exits non-zero. A break
    /// that no backup and no other build repairs is accepted, for that ledger alone, with
    /// `--accept-ledger-break`.
    Gc {
        /// Carry it out. Without this nothing is marked, unmarked, swept or deleted.
        ///
        /// Dry run is the default for the two subcommands that write, because the first thing an
        /// operator does with a collector is find out what it thinks.
        #[arg(long)]
        apply: bool,

        /// How long a blob must sit at zero references before it may be swept
        /// (`GC_GRACE_WINDOW_HOURS`, default 24).
        #[arg(long, value_name = "HOURS")]
        grace_window_hours: Option<u64>,

        /// Collect although this owner's ledger verifies only through its first N entries.
        ///
        /// The report prints the value to pass. What the ledger recorded after entry N and the
        /// index does not hold is given up: no rebuild restores those photos, and their blobs are
        /// deleted. Restore the ledger from a backup if there is one. Repeat the flag for each
        /// ledger, and on each run: nothing stores it, and a ledger that breaks elsewhere withholds
        /// the collection again.
        #[arg(long, value_name = "OWNER@N")]
        accept_ledger_break: Vec<AcceptedBreak>,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Drop the blob references of tombstoned assets whose retention window has passed.
    ///
    /// The tombstone itself stays: a client that has not synced since the delete still has to
    /// learn about it, and removing the row would make the deletion invisible rather than final.
    Purge {
        /// Carry it out. Without this nothing is dropped.
        #[arg(long)]
        apply: bool,

        /// How many tombstoned assets to consider in this pass.
        #[arg(long, value_name = "N", default_value_t = DEFAULT_PURGE_LIMIT)]
        limit: usize,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// List what the quarantine holds, and delete it with `--apply`.
    ///
    /// A quarantined blob failed its check, but nothing proves its bytes worthless, so the server
    /// deletes one by itself only 30 days after a client uploaded the address again (`gc` does).
    /// Read the list first: `lost` marks an address an asset still names and nobody has restored.
    Quarantine {
        /// Delete what is listed. Without it nothing is touched.
        #[arg(long)]
        apply: bool,

        /// Only blobs quarantined at least this many days ago.
        #[arg(long, value_name = "DAYS", default_value_t = 0)]
        older_than_days: u32,

        /// Which stores to read, and where the blobs are.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Say what is wrong with this server, who has to act on it and what to run. Changes nothing.
    ///
    /// Checks the database, the clock, the free space, the index against the store, the owner
    /// ledgers and the age of the scheduled jobs. Exits 0 when nothing needs anybody, 1 on a
    /// finding, 2 when the configuration is refused, and 3 when nothing was found but a check could
    /// not run or was cut short.
    Doctor {
        /// Also re-hash blobs, from the first one until the budget is spent.
        #[arg(long)]
        deep: bool,

        /// The most bytes `--deep` reads. A store larger than it is reported as cut short.
        #[arg(long, value_name = "BYTES", requires = "deep")]
        budget: Option<u64>,

        /// Print one JSON document on stdout.
        #[arg(long)]
        json: bool,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Compare the index against the store and report every disagreement.
    ///
    /// Exits non-zero on a non-empty report, which is what makes it usable as a monitoring probe.
    /// It changes one thing: a blob that is damaged or gone is recorded as lost, and damaged bytes
    /// are quarantined, so that a client uploads them again.
    Scrub {
        /// Also re-hash every blob's bytes: the bit-rot check.
        #[arg(long)]
        deep: bool,

        /// The most bytes a deep pass will read. Blobs past it are left for the next run.
        #[arg(long, value_name = "BYTES", default_value_t = DEFAULT_SCRUB_BUDGET)]
        budget: u64,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Rebuild the asset index from the owner ledgers and the blobs.
    ///
    /// Dry run by default: reports the rows it would restore, the rows that disagree with the
    /// index, and the owners whose sequence it cannot prove, and writes nothing. With `--apply`
    /// it restores the rows the index lacks (never overwriting one it holds) with the sequence
    /// numbers the ledger proved, recomputes their quota attribution, quarantines manifests that
    /// fail structural validation, and moves an owner whose sequence it cannot prove to a new
    /// sync epoch. Exits non-zero when it found something an operator must look at.
    ///
    /// Each owner ledger is verified against the head the index recorded for it. A ledger that
    /// lost its tail is re-anchored by `--apply`; one holding another entry where the recorded
    /// head was (a rewrite) keeps its anchor, and the server refuses that owner's writes, until
    /// an operator who has read the report adds `--accept-rewrites`.
    Rebuild {
        /// Carry it out. Without this nothing is written.
        #[arg(long)]
        apply: bool,

        /// With `--apply`, also re-anchor an owner whose ledger the recorded head caught
        /// rewritten, accepting the ledger as it stands so the server writes to it again.
        #[arg(long, requires = "apply")]
        accept_rewrites: bool,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Record the real size of every blob reference the index holds at size 0.
    ///
    /// Lifecycle ops once re-pointed an asset's manifest, metadata and replaced original at size
    /// 0, which the sync feed then served. Dry run by default: reports each reference it would
    /// repair from the length the blob store holds it at, and writes nothing. With `--apply` it
    /// records those sizes, changing only a reference still at size 0 with the same address.
    /// A reference whose blob is missing or empty is reported and kept as it is, and the pass
    /// exits non-zero for it. Running it again finds nothing to repair.
    RepairSizes {
        /// Carry it out. Without this nothing is written.
        #[arg(long)]
        apply: bool,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Suspend an account's storage quota, or lift the suspension.
    ///
    /// An administrative or billing act (design/quota.md): while suspended, the account's growth
    /// writes are refused with `error.quota.suspended`, and its reads, deletes and restores are
    /// not. Distinct from a moderation suspension, which removes the ability to write at all.
    Quota {
        /// Which act.
        #[command(subcommand)]
        action: QuotaAction,
    },

    /// Pin, block, unblock or show a federated peer server.
    ///
    /// Peer keys are operator-pinned (design/federation/index.md): a peer's capability presentations
    /// and its federated reports verify only against a key pinned here. Blocking refuses every
    /// federated request from the peer and revokes and publishes every live grant it holds.
    Peer {
        /// Which act.
        #[command(subcommand)]
        action: PeerAction,
    },

    /// Link an account to a provider identity, end its sessions, or remove a lost second factor.
    ///
    /// Dry run by default. No act here touches a key, a device or any data, and each applied one
    /// is recorded in the account's activity log, where its owner sees it.
    Account {
        /// Which act.
        #[command(subcommand)]
        action: AccountAction,
    },

    /// Read the moderation queue.
    Moderation {
        /// Which read.
        #[command(subcommand)]
        action: ModerationCommand,
    },

    /// Sign a new attestation key in, and print the history that publishes both.
    ///
    /// Reads the current key from `ATTESTATION_KEY_SEED` and the new one from
    /// `ATTESTATION_KEY_NEXT_SEED`, and the present history from `ATTESTATION_KEY_HISTORY` when
    /// there is one. Writes one JSON document to stdout and changes nothing. Store it, point
    /// `ATTESTATION_KEY_HISTORY` at it, and restart with the new seed as `ATTESTATION_KEY_SEED`.
    /// Clients that pinned the old key then follow to the new one by themselves.
    RotateAttestationKey {
        /// When the new key begins to sign, RFC 3339. Defaults to now.
        #[arg(long, value_name = "TIME")]
        active_from: Option<jiff::Timestamp>,
    },

    /// Ask the server on this host whether it is alive, and exit 0 if it is.
    ///
    /// A `GET /livez` to `SERVER_HOST:SERVER_PORT`, for a container health check: the image has
    /// no shell and no HTTP client. It checks nothing else, so a database outage does not get a
    /// healthy process restarted; `GET /readyz` is the check that includes the stores. Needs no
    /// key and no store.
    Healthcheck,

    /// Emit the OpenAPI 3.2 document the SDK's client is generated from.
    ///
    /// Needs no database, no key material, no disk and no network: the router is
    /// built purely to describe it, which is what lets `--check` run in the Rust check gate.
    GenOpenapi {
        /// Output path for the document, relative to the repo root.
        #[arg(value_name = "FILE", default_value = "capsule-server/openapi.json")]
        output: PathBuf,

        /// Verify the committed document is up to date instead of writing it (CI drift gate).
        #[arg(long)]
        check: bool,
    },
}

/// The quota acts an operator performs.
#[derive(Debug, Subcommand)]
pub enum QuotaAction {
    /// Suspend an account's quota. Suspending a suspended account keeps the first instant.
    Suspend {
        /// The account, by its user id.
        #[arg(value_name = "USER_ID")]
        user: String,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Hold an account to limits of its own, in place of the deployment's. Setting them again
    /// replaces all of them.
    SetLimit {
        /// The account, by its user id.
        #[arg(value_name = "USER_ID")]
        user: String,

        /// The most it may store: bytes, or a whole number of MiB, GiB or TiB, or `unlimited`.
        #[arg(long, value_name = "SIZE", value_parser = crate::config::limit_of)]
        hard: u64,

        /// Where it is warned. Defaults to 80% of the hard limit.
        #[arg(long, value_name = "SIZE", value_parser = crate::config::limit_of)]
        soft: Option<u64>,

        /// How many days past the hard limit it may still change metadata. Defaults to the
        /// deployment's `QUOTA_GRACE_DAYS`.
        #[arg(long, value_name = "N")]
        grace_days: Option<u16>,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Put an account back on the deployment's limits.
    ClearLimit {
        /// The account, by its user id.
        #[arg(value_name = "USER_ID")]
        user: String,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Lift an account's quota suspension.
    Unsuspend {
        /// The account, by its user id.
        #[arg(value_name = "USER_ID")]
        user: String,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },
}

impl QuotaAction {
    /// Where state lives, whichever act.
    fn backend(&self) -> &BackendArgs {
        match self {
            Self::Suspend { backend, .. }
            | Self::Unsuspend { backend, .. }
            | Self::SetLimit { backend, .. }
            | Self::ClearLimit { backend, .. } => backend,
        }
    }
}

/// The operator's acts on one federated peer (#476).
#[derive(Debug, Subcommand)]
pub enum PeerAction {
    /// Pin a peer's operational signing key, replacing any key already pinned.
    Pin {
        /// The peer's origin, as its own `server-info` names it (`other.example`).
        #[arg(value_name = "ORIGIN")]
        peer: String,

        /// The peer's `signing_key`, exactly as its `/.well-known/capsule/server-info` publishes
        /// it: Ed25519 ‖ ML-DSA-65, base64. Read it out of band; pinning is the decision
        /// to trust it.
        #[arg(value_name = "SIGNING_KEY")]
        key: String,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Refuse every federated request from a peer, and revoke and publish its live grants.
    ///
    /// Repeating it is safe and finishes a revocation a failed run left part-way.
    Block {
        /// The peer's origin.
        #[arg(value_name = "ORIGIN")]
        peer: String,

        /// A note for the operator's record of why.
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Lift a block. The pinned key is kept; revoked grants stay revoked.
    Unblock {
        /// The peer's origin.
        #[arg(value_name = "ORIGIN")]
        peer: String,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Show what this server knows about a peer.
    Show {
        /// The peer's origin.
        #[arg(value_name = "ORIGIN")]
        peer: String,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },
}

impl PeerAction {
    /// Where state lives, whichever act.
    fn backend(&self) -> &BackendArgs {
        match self {
            Self::Pin { backend, .. }
            | Self::Block { backend, .. }
            | Self::Unblock { backend, .. }
            | Self::Show { backend, .. } => backend,
        }
    }

    /// The peer the act names, as typed.
    fn peer(&self) -> &str {
        match self {
            Self::Pin { peer, .. }
            | Self::Block { peer, .. }
            | Self::Unblock { peer, .. }
            | Self::Show { peer, .. } => peer,
        }
    }
}

/// The operator's reads of the moderation queue (#476).
#[derive(Debug, Subcommand)]
pub enum ModerationCommand {
    /// List every federated report on file, oldest first.
    Reports {
        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },
}

impl ModerationCommand {
    /// Where state lives.
    fn backend(&self) -> &BackendArgs {
        match self {
            Self::Reports { backend } => backend,
        }
    }
}

impl Command {
    /// What this subcommand needs from the configuration.
    fn demands(&self) -> Demands {
        match self {
            Self::Serve { .. } => Demands::Serve,
            // No key material is demanded. A maintenance host that had to hold the production
            // token-signing key to sweep a directory would be a reason to put the key there.
            // `purge --apply` alone uses `ATTESTATION_KEY_SEED` when set, to ledger each purge,
            // and refuses without it (#767).
            Self::Gc { .. }
            | Self::Purge { .. }
            | Self::Quarantine { .. }
            | Self::Scrub { .. }
            | Self::Doctor { .. }
            | Self::Rebuild { .. }
            | Self::RepairSizes { .. }
            | Self::Quota { .. }
            | Self::Peer { .. }
            | Self::Account { .. }
            | Self::Moderation { .. } => Demands::Maintenance,
            Self::RotateAttestationKey { .. } => Demands::Rotation,
            Self::Healthcheck | Self::GenOpenapi { .. } => Demands::Nothing,
        }
    }

    /// What this subcommand overrides on the command line.
    fn overrides(&self, config_file: Option<PathBuf>) -> Overrides {
        let mut overrides = Overrides {
            config_file,
            ..Overrides::default()
        };
        match self {
            Self::Serve { listen, backend } => {
                overrides.listen = *listen;
                overrides.blob_root.clone_from(&backend.blob_root);
                overrides.memory = backend.memory;
            }
            Self::Gc {
                grace_window_hours,
                backend,
                ..
            } => {
                overrides.grace_window_hours = *grace_window_hours;
                overrides.blob_root.clone_from(&backend.blob_root);
                overrides.memory = backend.memory;
            }
            Self::Purge { backend, .. }
            | Self::Quarantine { backend, .. }
            | Self::Scrub { backend, .. }
            | Self::Doctor { backend, .. }
            | Self::Rebuild { backend, .. }
            | Self::RepairSizes { backend, .. } => {
                overrides.blob_root.clone_from(&backend.blob_root);
                overrides.memory = backend.memory;
            }
            Self::Quota { action } => {
                let backend = action.backend();
                overrides.blob_root.clone_from(&backend.blob_root);
                overrides.memory = backend.memory;
            }
            Self::Peer { action } => {
                let backend = action.backend();
                overrides.blob_root.clone_from(&backend.blob_root);
                overrides.memory = backend.memory;
            }
            Self::Account { action } => {
                let backend = action.backend();
                overrides.blob_root.clone_from(&backend.blob_root);
                overrides.memory = backend.memory;
            }
            Self::Moderation { action } => {
                let backend = action.backend();
                overrides.blob_root.clone_from(&backend.blob_root);
                overrides.memory = backend.memory;
            }
            Self::RotateAttestationKey { .. } | Self::Healthcheck | Self::GenOpenapi { .. } => {}
        }
        overrides
    }
}

/// Parse the command line, install the log stream, and do what was asked.
///
/// # Errors
///
/// Returns whatever the subcommand could not finish. A configuration refusal is **not** an
/// error here — it is [`EXIT_MISCONFIGURED`] with its own report on stderr, because
/// `ConfigError` already renders the full list of faults and an error chain around it would bury
/// them.
pub async fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let environment = ProcessEnvironment;
    let overrides = cli.command.overrides(cli.config.clone());

    install_tracing(&environment, &overrides);

    let config = match Config::load(&environment, &overrides, cli.command.demands()) {
        Ok(config) => config,
        Err(error) => {
            // Straight to stderr rather than through `tracing`: a startup refusal has to be
            // visible whatever `RUST_LOG` says, and this is the one message an operator who
            // mis-typed a variable needs to read.
            eprintln!("capsule-server: {error}");
            return Ok(ExitCode::from(EXIT_MISCONFIGURED));
        }
    };

    match cli.command {
        Command::Serve { .. } => serve(&config).await,
        Command::Gc {
            apply,
            accept_ledger_break,
            ..
        } => collect(&config, mode(apply), accept_ledger_break).await,
        Command::Purge { apply, limit, .. } => purge(&config, mode(apply), limit).await,
        Command::Quarantine {
            apply,
            older_than_days,
            ..
        } => quarantine(&config, mode(apply), older_than_days).await,
        Command::Scrub { deep, budget, .. } => {
            let depth = if deep {
                Depth::Deep { budget }
            } else {
                Depth::Structural
            };
            scrub(&config, depth).await
        }
        Command::Doctor {
            deep, budget, json, ..
        } => doctor::run(&config, deep, budget, json).await,
        Command::Rebuild {
            apply,
            accept_rewrites,
            ..
        } => rebuild(&config, mode(apply), accept_rewrites).await,
        Command::RepairSizes { apply, .. } => repair_sizes(&config, mode(apply)).await,
        Command::Quota { action } => quota(&config, &action).await,
        Command::Peer { action } => peer(&config, &action).await,
        Command::Account { action } => account(&config, &action).await,
        Command::Moderation { action } => moderation(&config, &action).await,
        Command::RotateAttestationKey { active_from } => {
            println!("{}", boot::rotate_attestation_key(&config, active_from)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::Healthcheck => {
            probe::live(probe::target(config.listen)).await?;
            Ok(ExitCode::SUCCESS)
        }
        // The document is a property of the router's types, so the configuration is loaded only
        // to refuse `--config` and is deliberately not logged: `mise run openapi-check-kynos` is
        // a check gate, and a settings dump on its stderr is noise in every CI log that runs it.
        Command::GenOpenapi { output, check } => {
            drop(config);
            gen_openapi(&output, check)
        }
    }
}

/// Assemble the server from `config`, logging what it came up on.
///
/// Shared by every subcommand that needs a store, so the settings dump an operator reads after
/// an incident is written once and says the same thing whichever command produced it.
async fn assemble(config: &Config) -> Result<Assembled> {
    tracing::debug!(?config, "loaded the configuration");
    Ok(boot::assemble(config).await?)
}

/// Assemble only what the operator workers read.
///
/// A separate entry point rather than reaching into [`Assembled`], because `gc`, `purge` and
/// `scrub` need **no token-signing key** and the way to make that true is for the assembly they
/// use to have none in scope — not for it to build a token signer and then not use it. The one
/// signing key it may hold is the attestation key, and only when the host was given
/// `ATTESTATION_KEY_SEED`, for `purge --apply` to ledger its purges (#767).
async fn maintenance(config: &Config) -> Result<Maintenance> {
    tracing::debug!(?config, "loaded the configuration");
    Ok(boot::assemble_maintenance(config).await?)
}

/// Accept requests until a termination signal, then drain.
///
/// # The bound address goes to stdout
///
/// It is logged at `INFO` **and** written to stdout as one `listening on <url>` line. That is
/// not a duplicate: `--listen 127.0.0.1:0` is a request for the operating system to choose a
/// port, and a caller that asked for that has no other way to learn which one it got. Making
/// them parse a log format — which `LOG_FORMAT` can change under them — would be a contract
/// nobody wrote down. Rust's stdout is line-buffered, so the line is readable the moment it is
/// written.
///
/// # No TLS
///
/// `design/networking.md#transport-security` is explicit that ingress, not the application
/// server, terminates TLS, and scopes in-code TLS to the SDK client, LAN peering and server-to-server egress —
/// none of which is this listener. Kynos's `tls` feature stays off, so a certificate cannot be
/// configured by accident.
///
/// # Stopping
///
/// A first signal during boot abandons it: nothing is serving yet, and what a half-finished boot
/// leaves is what a crash there leaves, which the next boot already recovers. Once serving, the
/// first drains and a second stops without waiting.
async fn serve(config: &Config) -> Result<ExitCode> {
    use kynos::di::Provides as _;

    let stop = stop::Stop::listen().context("listening for termination signals")?;
    // Before anything reads a session: recovery takes over every claim it finds, so it must be
    // certain that no other process holds one.
    if let Some(root) = &config.blob_root {
        let lock = crate::blob::RootLock::acquire(root)?;
        lock.probe()?;
        // Held to the end of the process, not of this function: a detached finalization may
        // still be running when it returns.
        std::mem::forget(lock);
    }
    let (assembled, bound) = tokio::select! {
        biased;
        () = stop.clone().requested() => {
            tracing::info!("asked to stop before serving; stopped");
            return Ok(ExitCode::SUCCESS);
        }
        prepared = prepare(config, stop.clone()) => prepared?,
    };

    for address in bound.local_addrs() {
        tracing::info!(%address, "listening");
        println!("listening on http://{address}");
    }

    let served = tokio::select! {
        served = bound.serve() => served.map_err(|error| eyre!("serving: {error}")),
        () = stop.forced() => Err(eyre!("stopped by a second signal before the drain finished")),
    };
    // Whatever the drain came to: the requests it did finish took their activity writes off the
    // response path, and a chunk that outlived the drain is no reason to lose them.
    drain_activity(&assembled.app).await;
    let attestation: crate::attestation::AttestationContext = assembled.app.provide();
    crate::ledger::checkpoint::cover(
        &attestation,
        &crate::store::SystemClock,
        std::time::Duration::ZERO,
    )
    .await;
    served?;
    tracing::info!("drained and stopped");
    Ok(ExitCode::SUCCESS)
}

/// Everything `serve` does before it accepts a request: assemble, recover, bind.
async fn prepare(
    config: &Config,
    stop: stop::Stop,
) -> Result<(Assembled, BoundServer<crate::App>)> {
    use kynos::di::Provides as _;

    if config.quota_limits.hard_limit == crate::quota::QuotaLimits::unlimited().hard_limit {
        tracing::warn!(
            "accounts have no storage limit (QUOTA_HARD_LIMIT): anyone who can register can fill \
             the disk"
        );
    }
    let assembled = assemble(config).await?;
    // Before anything is judged by the clock, the sweeps and the recovery included.
    crate::clock::check_recorded(
        assembled.maintenance.collection.index(),
        assembled.maintenance.quota.clock().now(),
        config.clock_acknowledge_recorded,
    )
    .await?;
    let _clock_watch = crate::clock::spawn_watch(std::sync::Arc::new(crate::store::SystemClock));
    let _checkpoints = crate::ledger::checkpoint::spawn(
        assembled.app.provide(),
        std::sync::Arc::new(crate::store::SystemClock),
    );
    let _receipts_moved = tokio::spawn(crate::attestation::fill::at_boot(
        assembled.app.provide(),
        std::sync::Arc::new(crate::store::SystemClock),
    ));
    // Awaited, and before the recovery: the recovery reads the sessions this pairs with stages.
    scrub_staged_uploads(&assembled.app).await;
    // Before the listener binds, so every claim listed belongs to a process that is gone.
    recover_stranded_claims(&assembled.app).await;
    // Detached, like the recovery: only a federating deployment has a worker to start (#1117).
    let _pull_worker = assembled.spawn_pull_worker();
    let _hint_sender = assembled.spawn_hint_sender();
    // Detached too: only the durable arm has expired rows to reclaim.
    let _expiry_sweeper = assembled.spawn_expiry_sweeper();
    // After the scrub, which assumes nothing discards a session while it runs.
    let _upload_upkeep = assembled.spawn_upload_upkeep();
    // The router is built here rather than through `Assembled::service` because the trusted-proxy
    // policy is a property of the listener's deployment, not of the assembled stores (#704).
    tracing::info!(
        trusted_proxies = %config.trusted_proxies,
        trusted_proxy_header = config.trusted_proxies.header_name(),
        "resolving client addresses"
    );
    let service = crate::service_behind(assembled.app.clone(), &config.trusted_proxies)
        .map_err(|error| eyre!("building the router: {error}"))?;
    let bound = Server::new(service)
        .bind(config.listen)
        // SIGINT and SIGTERM, through the listener installed before boot; `serve` honours a
        // second one.
        .graceful_shutdown(Shutdown::on(stop.requested()))
        .shutdown_timeout(config.shutdown_timeout)
        .max_connections(config.max_connections)
        // The header-read and keep-alive idle bound (#717): explicit rather than Kynos's default,
        // so the number transfer/upload.md's per-connection bound rests on is this deployment's.
        .http1(crate::limits::http1(config.header_read_timeout))
        // The request-body idle bound: explicit too, so Kynos's 30 s default cannot cut a chunk
        // before the configured CHUNK_STALL_TIMEOUT_SECONDS does.
        .request_body_idle_timeout(Some(crate::limits::request_body_idle_timeout(
            config.header_read_timeout,
            config.chunk_pace.stall,
        )))
        .prepare()
        .await
        .map_err(|error| eyre!("binding {}: {error}", config.listen))?;

    Ok((assembled, bound))
}

/// How long a stopping server waits for the activity writes its last requests took off their
/// response path.
const ACTIVITY_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Wait, for at most [`ACTIVITY_DRAIN_TIMEOUT`], for the detached activity writes to land.
///
/// After the listener has drained, so no request can start another. A store that does not answer
/// in time loses those events; each one's write is abandoned and this says so at `error`.
async fn drain_activity(app: &crate::App) {
    use kynos::di::Provides as _;

    let activity: crate::activity::ActivityContext = app.provide();
    tracing::debug!("waiting for detached account activity writes");
    if tokio::time::timeout(ACTIVITY_DRAIN_TIMEOUT, activity.settled())
        .await
        .is_err()
    {
        tracing::error!(
            timeout = ?ACTIVITY_DRAIN_TIMEOUT,
            "detached account activity writes did not land before shutdown; their events are lost"
        );
    }
}

/// Pair every staged upload with its session before anything else reads either
/// ([`crate::upload::scrub::startup`]).
///
/// Awaited rather than detached, unlike the recovery that follows: it must finish before the
/// listener accepts a request, because a request could otherwise create a stage the scrub has
/// not listed a session for, or write to a session it is about to discard.
async fn scrub_staged_uploads(app: &crate::App) {
    use kynos::di::Provides as _;

    let upload: crate::upload::UploadContext = app.provide();
    let drops: crate::drop::DropContext = app.provide();
    crate::upload::scrub::startup(&upload, drops.drops()).await;
}

/// Re-drive the finalization claims a previous process died holding — album finalizations and
/// guest-drop deposits alike, each by its own finisher.
///
/// The claims are listed **here**, before this process has accepted a request and so before it
/// has claimed anything, which is what makes every one of them a claim no live finalizer holds
/// (transfer/upload.md, Finalization and Integrity). Driving them is a background task: a boot
/// does not wait on a hash of every stranded blob before it serves, and a claimed session
/// refuses chunks and cancellation meanwhile, so nothing can race the driver for it.
///
/// The same pass finishes every session a previous process left full and unclaimed — it died
/// between recording the completing chunk and claiming — through the finisher a replayed chunk
/// runs, which claims before it drives, so a client that reaches the session first is not raced.
///
/// A store that cannot list either set is logged and not fatal: the sessions stay in the store,
/// and the next boot lists them again.
async fn recover_stranded_claims(app: &crate::App) {
    use kynos::di::Provides as _;

    let upload: crate::upload::UploadContext = app.provide();
    let attestation: crate::attestation::AttestationContext = app.provide();
    let drops: crate::drop::DropContext = app.provide();
    let stranded = match upload.sessions().claimed().await {
        Ok(stranded) => stranded,
        Err(error) => {
            tracing::error!(
                %error,
                "could not list stranded finalization claims; they wait for the next boot"
            );
            Vec::new()
        }
    };
    tracing::info!(
        stranded = stranded.len(),
        "recovering the finishes a previous process left"
    );
    // Two listings, two finishers each: an album session is a finalization, a guest drop's is a
    // deposit, and each drives only its own. The claims first: they are already exclusive. The
    // full, unclaimed sessions are listed afterwards, in the task, because they need no snapshot
    // taken before the listener binds — each is claimed before it is driven, so a client that
    // reaches one first finishes it and the sweep stands down — and a boot does not wait on a
    // read of every live session before it serves.
    tokio::spawn(async move {
        crate::upload::finalize::recover(&upload, &attestation, stranded.clone()).await;
        crate::drop::deposit::recover(&drops, stranded).await;
        // The sessions the previous process left one step earlier: every byte recorded, the
        // claim never taken. Nothing else finishes one whose client does not replay a chunk.
        let full = match crate::upload::finalize::full_unclaimed(upload.sessions()).await {
            Ok(full) => full,
            Err(error) => {
                tracing::error!(
                    %error,
                    "could not list full, unclaimed sessions; they wait for their client or the next boot"
                );
                return;
            }
        };
        crate::upload::finalize::finish_unclaimed(&upload, &attestation, full.clone()).await;
        crate::drop::deposit::finish_unclaimed(&drops, full).await;
    });
}

/// Install the log stream, on stderr.
///
/// The format is read best-effort — [`Demands::Nothing`] never fails on a missing setting, and a
/// malformed one falls back to the build profile's default — because the configuration error
/// this cannot read has to be *reported*, and reporting it needs a subscriber.
fn install_tracing(environment: &dyn Environment, overrides: &Overrides) {
    let format = Config::load(environment, overrides, Demands::Nothing).map_or_else(
        |_| {
            if cfg!(debug_assertions) {
                LogFormat::Pretty
            } else {
                LogFormat::Json
            }
        },
        |config| config.log_format,
    );

    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| {
            if cfg!(debug_assertions) {
                EnvFilter::try_new("debug")
            } else {
                EnvFilter::try_new("info")
            }
        })
        .expect("built-in log filter directives are valid");

    let registry = tracing_subscriber::registry().with(filter);
    match format {
        LogFormat::Json => registry
            .with(
                log_fmt::layer()
                    .json()
                    .flatten_event(true)
                    .with_writer(std::io::stderr),
            )
            .init(),
        LogFormat::Pretty => registry
            .with(
                log_fmt::layer()
                    .pretty()
                    .with_file(true)
                    .with_line_number(true)
                    .with_writer(std::io::stderr),
            )
            .init(),
    }
}

/// Whether `--apply` was passed.
///
/// A free function rather than a `From<bool>` on [`Mode`]: the boolean is a command-line flag,
/// and a blanket conversion would let any `bool` in the crate become a write mode.
fn mode(apply: bool) -> Mode {
    if apply { Mode::Apply } else { Mode::DryRun }
}

/// Sweep blobs nothing references any more.
///
/// # What an interrupted pass leaves, and what the operator is told
///
/// `gc::collect` returns `Result<CollectionReport, StoreError>`, so a pass that fails part-way
/// returns **no report at all** — the work it did before the failure is not recoverable from
/// here, and stdout stays empty. What the operator sees is the store error on stderr and a
/// non-zero exit; what they have to do to find out how far it got is read the `INFO` lines the
/// collector logs as it marks and sweeps.
///
/// That is a real gap and it is the library's to close: the report would have to come back
/// alongside the error (`Result<(CollectionReport, Option<StoreError>), _>` or equivalent), and
/// `gc/mod.rs` is not this change's to edit. The state left behind is safe either way, by the
/// module's own argument — a mark is reversible, and a sweep only ever removed a blob confirmed
/// unreferenced twice — so re-running the pass is the correct response to one that stopped.
///
/// Exits [`EXIT_FINDINGS`] when an owner ledger that does not verify withheld the collection.
async fn collect(config: &Config, mode: Mode, accepted: Vec<AcceptedBreak>) -> Result<ExitCode> {
    let maintenance = maintenance(config).await?;
    let collection = maintenance.collection.clone().accepting(accepted);
    let report = crate::gc::collect(&collection, mode)
        .await
        .map_err(|error| eyre!("the collection pass could not finish: {error}"))?;
    if mode == Mode::Apply && report.withheld.is_empty() {
        succeeded(&maintenance, Job::Collection).await;
    }
    print!("{}", render_collection(&report, mode));
    Ok(if report.withheld.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(EXIT_FINDINGS)
    })
}

/// Drop the blob references of tombstoned assets past their retention window.
///
/// An interrupted pass reports nothing, for the reason [`collect`] records. An applied pass
/// needs `ATTESTATION_KEY_SEED`, because every purge is appended to the owner ledger before it
/// is applied (#767), and exits non-zero when the ledger could not take an entry: those assets
/// were left unpurged, and that is a fault for an operator rather than a quiet pass.
async fn purge(config: &Config, mode: Mode, limit: usize) -> Result<ExitCode> {
    let maintenance = maintenance(config).await?;
    let report = crate::gc::purge_expired(&maintenance.collection, mode, limit)
        .await
        .map_err(|error| eyre!("the retention purge could not finish: {error}"))?;
    if mode == Mode::Apply && report.unrecorded.is_empty() {
        succeeded(&maintenance, Job::Purge).await;
    }
    print!("{}", render_purge(&report, mode));
    if report.unrecorded.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

/// List the quarantine, or delete what is listed.
async fn quarantine(config: &Config, mode: Mode, older_than_days: u32) -> Result<ExitCode> {
    let maintenance = maintenance(config).await?;
    let older_than = jiff::SignedDuration::from_hours(i64::from(older_than_days) * 24);
    let report = crate::gc::quarantine::prune(&maintenance.collection, older_than, mode)
        .await
        .map_err(|error| eyre!("the quarantine could not be read or pruned: {error}"))?;
    print!("{}", Rendered(&report, mode));
    Ok(ExitCode::SUCCESS)
}

/// Compare the index against the store.
///
/// Exits [`EXIT_FINDINGS`] on a non-empty report, which `design/filesystem/maintenance.md`
/// requires of it — and a **truncated** deep pass is not clean even with no findings, because it
/// did not finish looking. `ScrubReport::is_clean` already draws that distinction; this only has
/// to honour it.
async fn scrub(config: &Config, depth: Depth) -> Result<ExitCode> {
    let maintenance = maintenance(config).await?;
    let report = crate::scrub::scrub(&maintenance.scrub, depth)
        .await
        .map_err(|error| eyre!("the integrity scrub could not finish: {error}"))?;
    // It ran, whatever it found: `doctor` reports the findings themselves.
    succeeded(&maintenance, Job::Scrub).await;
    print!("{}", render_scrub(&report));
    Ok(if report.is_clean() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(EXIT_FINDINGS)
    })
}

/// Put on record that `job` succeeded now, for `doctor` to judge its age. The job did its work
/// whether or not that is recorded, so a failure is logged.
async fn succeeded(maintenance: &Maintenance, job: Job) {
    if let Err(error) = maintenance
        .jobs
        .succeeded(job, jiff::Timestamp::now())
        .await
    {
        tracing::error!(%error, job = job.as_str(), "the job's success was not recorded");
    }
}

/// Rebuild the asset index from the owner ledgers and the blobs (#697).
///
/// Exits [`EXIT_FINDINGS`] when the report holds a fault — a broken ledger, a row that disagrees
/// with the index, a dangling entry, a quarantined manifest — and zero when the only news is rows
/// to restore or drifted pulled quota totals to rebuild (#1183), which is what a rebuild is for.
async fn rebuild(config: &Config, mode: Mode, accept_rewrites: bool) -> Result<ExitCode> {
    // An applied rebuild rewrites the index under any server that is running, so it takes the
    // server's own lock. A dry run only reads.
    let _lock = match &config.blob_root {
        Some(root) if mode == Mode::Apply => Some(crate::blob::RootLock::acquire(root)?),
        _ => None,
    };
    let maintenance = maintenance(config).await?;
    let context = if accept_rewrites {
        maintenance.rebuild.accepting_rewrites()
    } else {
        maintenance.rebuild
    };
    let report = crate::ledger::rebuild::rebuild(&context, mode)
        .await
        .map_err(|error| eyre!("the index rebuild could not finish: {error}"))?;
    print!("{}", render_rebuild(&report, mode));
    Ok(if report.has_faults() {
        ExitCode::from(EXIT_FINDINGS)
    } else {
        ExitCode::SUCCESS
    })
}

/// Record the real size of every blob reference the index holds at size `0` (#1128).
///
/// Exits [`EXIT_FINDINGS`] when a reference could not be repaired — its blob is missing or empty
/// — and zero otherwise, including when there was nothing to repair.
async fn repair_sizes(config: &Config, mode: Mode) -> Result<ExitCode> {
    let maintenance = maintenance(config).await?;
    let report = crate::ledger::rebuild::sizes::repair_sizes(&maintenance.rebuild, mode)
        .await
        .map_err(|error| eyre!("the size repair could not finish: {error}"))?;
    print!("{}", render_size_repair(&report, mode));
    Ok(if report.has_findings() {
        ExitCode::from(EXIT_FINDINGS)
    } else {
        ExitCode::SUCCESS
    })
}

/// Give `user` limits of its own, or the deployment's with `None`, and answer what it stores.
async fn limit_account(
    quota: &crate::quota::QuotaContext,
    user: &str,
    own: Option<crate::quota::QuotaLimits>,
) -> Result<u64> {
    let user = UserId::new(user);
    let ledger = quota.quotas();
    ledger
        .set_limits(&user, own, quota.limits(), quota.clock().now())
        .await
        .map_err(|error| eyre!("the quota ledger could not set {user}'s limits: {error}"))?;
    tracing::info!(%user, limits = ?own, "an operator changed an account's quota limits");
    Ok(ledger
        .usage(&user)
        .await
        .map_err(|error| eyre!("the quota ledger could not read {user}: {error}"))?
        .used)
}

/// A limit, as an operator reads it.
fn limit_text(limit: u64) -> String {
    if limit == crate::quota::QuotaLimits::unlimited().hard_limit {
        "none".to_owned()
    } else {
        format!("{limit} bytes")
    }
}

/// Suspend an account's quota, lift the suspension (#705), or set the account's own limits (#1466).
///
/// Exits zero whether or not the act changed anything, and says which on stdout: suspending a
/// suspended account and lifting a suspension that is not there are both the state the operator
/// asked for, so neither is a failure a wrapper script should retry.
async fn quota(config: &Config, action: &QuotaAction) -> Result<ExitCode> {
    let maintenance = maintenance(config).await?;
    let ledger = maintenance.quota.quotas();
    let report = match action {
        QuotaAction::Suspend { user, .. } => {
            let user = UserId::new(user.as_str());
            let at = maintenance.quota.clock().now();
            let changed = ledger
                .suspend(&user, at)
                .await
                .map_err(|error| eyre!("the quota ledger could not suspend {user}: {error}"))?;
            if changed {
                tracing::info!(%user, %at, "an operator suspended an account's quota");
                format!("quota suspended: {user}")
            } else {
                tracing::info!(%user, "an operator suspended an already-suspended account's quota");
                let since = ledger
                    .usage(&user)
                    .await
                    .map_err(|error| eyre!("the quota ledger could not read {user}: {error}"))?
                    .suspended_since
                    .map_or_else(String::new, |since| format!(" (since {since})"));
                format!("quota already suspended: {user}{since}")
            }
        }
        QuotaAction::Unsuspend { user, .. } => {
            let user = UserId::new(user.as_str());
            let changed = ledger
                .unsuspend(&user)
                .await
                .map_err(|error| eyre!("the quota ledger could not unsuspend {user}: {error}"))?;
            if changed {
                tracing::info!(%user, "an operator lifted an account's quota suspension");
                format!("quota suspension lifted: {user}")
            } else {
                tracing::info!(%user, "an operator unsuspended an account whose quota was not suspended");
                format!("quota was not suspended: {user}")
            }
        }
        QuotaAction::SetLimit {
            user,
            hard,
            soft,
            grace_days,
            ..
        } => {
            let soft = soft.unwrap_or_else(|| crate::config::soft_limit_of(*hard));
            if soft > *hard {
                return Err(eyre!(
                    "--soft is larger than --hard, so it would never warn"
                ));
            }
            let grace = grace_days.map_or(maintenance.quota.limits().grace_window, |days| {
                jiff::SignedDuration::from_hours(24 * i64::from(days))
            });
            let own = crate::quota::QuotaLimits::new(soft, *hard, grace);
            let used = limit_account(&maintenance.quota, user, Some(own)).await?;
            format!(
                "quota limit set: {user} has a limit of its own: {}; it stores {used} bytes",
                limit_text(*hard)
            )
        }
        QuotaAction::ClearLimit { user, .. } => {
            let used = limit_account(&maintenance.quota, user, None).await?;
            format!(
                "quota limit cleared: {user} is on the deployment's limit: {}; it stores {used} bytes",
                limit_text(maintenance.quota.limits().hard_limit)
            )
        }
    };
    println!("{report}");
    Ok(ExitCode::SUCCESS)
}

/// Act on an account (#1714, #1440, #1715).
///
/// Exits non-zero when the act was refused with nothing written: a script that links accounts
/// must not read a collision as success.
async fn account(config: &Config, action: &AccountAction) -> Result<ExitCode> {
    let maintenance = maintenance(config).await?;
    let outcome = account::perform(&maintenance.accounts, action).await?;
    print!("{}", outcome.report);
    Ok(if outcome.refused {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// Pin, block, unblock or show a federated peer (#476).
///
/// Exits zero whether or not the act changed anything, and says which on stdout, for the reason
/// [`quota`] does. A malformed origin or key is refused before anything is assembled, so a typo
/// never reaches the store.
async fn peer(config: &Config, action: &PeerAction) -> Result<ExitCode> {
    let peer =
        PeerId::parse(action.peer()).map_err(|error| eyre!("`{}`: {error}", action.peer()))?;
    let key = match action {
        PeerAction::Pin { key, .. } => {
            Some(parse_signing_key(key).map_err(|error| eyre!("{error}"))?)
        }
        _ => None,
    };
    let maintenance = maintenance(config).await?;
    let admin = &maintenance.peers;
    let report = match action {
        PeerAction::Pin { .. } => {
            let key = key.ok_or_else(|| eyre!("a pin carries a key"))?;
            let outcome = admin
                .pin(&peer, key)
                .await
                .map_err(|error| eyre!("the peer store could not pin {peer}: {error}"))?;
            render_pin(&peer, outcome)
        }
        PeerAction::Block { note, .. } => {
            let blocked = admin.block(&peer, note.clone()).await.map_err(|error| {
                eyre!(
                    "blocking {peer} could not finish: {error}; if the block was written it \
                         is in force, and running the command again finishes revoking its grants"
                )
            })?;
            render_block(&peer, blocked)
        }
        PeerAction::Unblock { .. } => {
            let outcome = admin
                .unblock(&peer)
                .await
                .map_err(|error| eyre!("the peer store could not unblock {peer}: {error}"))?;
            match outcome {
                UnblockOutcome::Unblocked => format!("peer unblocked: {peer}"),
                UnblockOutcome::NotBlocked => format!("peer was not blocked: {peer}"),
            }
        }
        PeerAction::Show { .. } => {
            let record = admin
                .read(&peer)
                .await
                .map_err(|error| eyre!("the peer store could not read {peer}: {error}"))?;
            render_peer(&peer, record.as_ref(), admin.clock().now()).to_string()
        }
    };
    println!("{}", report.trim_end());
    Ok(ExitCode::SUCCESS)
}

/// What a pin did, in one line.
fn render_pin(peer: &PeerId, outcome: PinOutcome) -> String {
    match outcome {
        PinOutcome::Pinned => format!("peer key pinned: {peer}"),
        PinOutcome::Rotated => format!("peer key replaced: {peer}"),
        PinOutcome::Unchanged => format!("peer key already pinned: {peer}"),
    }
}

/// What a block did, in one line, with the cascade's count.
fn render_block(peer: &PeerId, blocked: Blocked) -> String {
    let posture = match blocked.outcome {
        BlockOutcome::Blocked => "peer blocked",
        BlockOutcome::AlreadyBlocked => "peer already blocked",
    };
    format!(
        "{posture}: {peer} ({} live grants revoked)",
        blocked.revoked
    )
}

/// One peer's record, rendered for a person: key, tier, block.
fn render_peer<'a>(
    peer: &'a PeerId,
    record: Option<&'a PeerRecord>,
    now: jiff::Timestamp,
) -> RenderedPeer<'a> {
    RenderedPeer { peer, record, now }
}

/// [`render_peer`]'s output.
struct RenderedPeer<'a> {
    peer: &'a PeerId,
    record: Option<&'a PeerRecord>,
    now: jiff::Timestamp,
}

impl std::fmt::Display for RenderedPeer<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use base64::Engine as _;

        let Some(record) = self.record else {
            return writeln!(f, "peer not recorded: {}", self.peer);
        };
        writeln!(f, "peer {}", self.peer)?;
        match &record.signing_key {
            Some(key) => writeln!(
                f,
                "  signing key: {}",
                base64::engine::general_purpose::STANDARD.encode(key.to_bytes())
            )?,
            None => writeln!(f, "  signing key: none pinned")?,
        }
        writeln!(f, "  first seen: {}", record.first_seen_at)?;
        writeln!(
            f,
            "  tier: {}",
            PeerTier::of(Some(record), self.now).as_str()
        )?;
        match record.blocked_at {
            Some(at) => {
                writeln!(f, "  blocked since: {at}")?;
                if let Some(note) = &record.note {
                    // Debug-quoted: the note is free text, and a control character in it should
                    // reach the operator's terminal as an escape, not as a command.
                    writeln!(f, "  note: {note:?}")?;
                }
            }
            None => writeln!(f, "  blocked: no")?,
        }
        Ok(())
    }
}

/// Read the moderation queue (#476).
///
/// design/moderation.md names an admin who works the queue and no way for one to authenticate
/// over HTTP; the operator who runs this on the host is that admin, authenticated by holding the
/// deployment's database credentials, exactly as for every other command here.
async fn moderation(config: &Config, action: &ModerationCommand) -> Result<ExitCode> {
    let maintenance = maintenance(config).await?;
    match action {
        ModerationCommand::Reports { .. } => {
            let reports = maintenance
                .moderation
                .pending_reports()
                .await
                .map_err(|error| eyre!("the moderation store could not list reports: {error}"))?;
            tracing::info!(
                reports = reports.len(),
                "an operator read the moderation queue"
            );
            print!("{}", render_reports(&reports));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The federated report queue, rendered for a person, oldest first.
fn render_reports(reports: &[FederatedReport]) -> RenderedReports<'_> {
    RenderedReports(reports)
}

/// [`render_reports`]'s output.
struct RenderedReports<'a>(&'a [FederatedReport]);

impl std::fmt::Display for RenderedReports<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self(reports) = self;
        writeln!(f, "federated reports ({} on file)", reports.len())?;
        for report in *reports {
            writeln!(f, "  report {}", report.report_id)?;
            writeln!(f, "    from: {}", report.reporting_server)?;
            writeln!(f, "    against: {}", report.reported_user)?;
            // Debug-quoted as the reason is: intake only trims and length-caps the asset hash
            // and album id, so each is a peer's string, and a control character in either must
            // reach the operator's terminal as an escape.
            writeln!(
                f,
                "    asset: {:?} in album {:?}",
                report.asset_hash,
                report.album_id.as_str()
            )?;
            writeln!(
                f,
                "    reported at: {} (received {})",
                report.reported_at, report.received_at
            )?;
            if let Some(reason) = &report.reason {
                // Debug-quoted, as a peer note is: the reason is a peer's free text.
                writeln!(f, "    reason: {reason:?}")?;
            }
        }
        Ok(())
    }
}

/// One pass's report, rendered for a person.
///
/// A [`std::fmt::Display`] wrapper rather than a `-> String` helper, so every line is one `writeln!`
/// into the caller's formatter: building the whole report in a `String` first meant an
/// allocation per line and a clippy lint saying so.
struct Rendered<'a, T>(&'a T, Mode);

/// What a dry run prints above its report, so nobody reads one as an action.
fn posture(mode: Mode) -> &'static str {
    match mode {
        Mode::Apply => "applied",
        Mode::DryRun => "dry run — nothing was changed",
    }
}

/// Render a collection pass.
///
/// Every class names its blobs rather than counting them. [`CollectionReport`]'s own docs say
/// why: "a count tells an operator that something happened without telling them what to look
/// at." Empty classes are omitted, so a quiet pass is one short line rather than six zeroes.
fn render_collection(report: &CollectionReport, mode: Mode) -> Rendered<'_, CollectionReport> {
    Rendered(report, mode)
}

impl std::fmt::Display for Rendered<'_, CollectionReport> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self(report, mode) = *self;
        writeln!(f, "garbage collection ({})", posture(mode))?;
        let mut quiet = true;
        if !report.withheld.is_empty() {
            quiet = false;
            writeln!(
                f,
                "  no blob was marked or swept: owner ledgers that do not verify ({})",
                report.withheld.len()
            )?;
            for held in &report.withheld {
                writeln!(f, "    {}: {}", held.owner, held.reason)?;
                if let Some(accept) = held.acceptance() {
                    writeln!(
                        f,
                        "      if no backup of it verifies: --accept-ledger-break {accept}"
                    )?;
                }
            }
        }
        if !report.accepted.is_empty() {
            quiet = false;
            writeln!(f, "  accepted ledger breaks ({})", report.accepted.len())?;
            for held in &report.accepted {
                writeln!(f, "    {}: {}", held.owner, held.reason)?;
            }
        }
        for (class, addresses) in [
            ("marked", &report.marked),
            ("unmarked", &report.unmarked),
            ("swept", &report.swept),
            ("reprieved", &report.reprieved),
            ("dangling", &report.dangling),
            ("quarantined copies of repaired blobs", &report.released),
        ] {
            if addresses.is_empty() {
                continue;
            }
            quiet = false;
            writeln!(f, "  {class} ({})", addresses.len())?;
            for address in addresses {
                writeln!(f, "    {address}")?;
            }
        }
        if !report.credited.is_empty() {
            quiet = false;
            let total: u64 = report.credited.iter().map(|(_, bytes)| *bytes).sum();
            writeln!(
                f,
                "  credited ({} accounts, {total} bytes)",
                report.credited.len()
            )?;
            for (user, bytes) in &report.credited {
                writeln!(f, "    {user} {bytes}")?;
            }
        }
        if report.expired_activity > 0 {
            quiet = false;
            let verb = match mode {
                Mode::Apply => "deleted",
                Mode::DryRun => "would delete",
            };
            writeln!(
                f,
                "  expired activity events ({verb} {})",
                report.expired_activity
            )?;
        }
        if quiet {
            writeln!(f, "  nothing to do")?;
        }
        Ok(())
    }
}

impl std::fmt::Display for Rendered<'_, PruneReport> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self(report, mode) = *self;
        writeln!(f, "quarantine ({})", posture(mode))?;
        let verb = match mode {
            Mode::Apply => "deleted",
            Mode::DryRun => "would delete",
        };
        let bytes: u64 = report.chosen.iter().map(|(blob, _)| blob.size).sum();
        writeln!(f, "  {verb} ({}, {bytes} bytes)", report.chosen.len())?;
        for (blob, standing) in &report.chosen {
            writeln!(
                f,
                "    {} {} bytes, since {}, {}, {}: {}",
                blob.address,
                blob.size,
                blob.reason.at,
                standing.as_str(),
                blob.reason.code,
                blob.reason.detail
            )?;
        }
        if report.younger > 0 {
            writeln!(f, "  too recent ({})", report.younger)?;
        }
        Ok(())
    }
}

/// Render a retention purge.
///
/// `retained` is reported as well as `purged`, because "why has this not gone yet" is exactly
/// the question a dry run is run to answer.
fn render_purge(report: &PurgeReport, mode: Mode) -> Rendered<'_, PurgeReport> {
    Rendered(report, mode)
}

impl std::fmt::Display for Rendered<'_, PurgeReport> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self(report, mode) = *self;
        writeln!(f, "retention purge ({})", posture(mode))?;
        let mut quiet = true;
        for (class, assets) in [
            ("purged", &report.purged),
            ("retained", &report.retained),
            ("skipped", &report.skipped),
            ("unrecorded, kept", &report.unrecorded),
        ] {
            if assets.is_empty() {
                continue;
            }
            quiet = false;
            writeln!(f, "  {class} ({})", assets.len())?;
            for asset in assets {
                writeln!(f, "    {asset}")?;
            }
        }
        if quiet {
            writeln!(f, "  nothing to do")?;
        }
        Ok(())
    }
}

/// Render a size repair pass.
///
/// Every reference is listed with its asset, role and address, so an operator can find the row
/// a missing or empty blob belongs to without a second query.
fn render_size_repair(report: &SizeRepairReport, mode: Mode) -> Rendered<'_, SizeRepairReport> {
    Rendered(report, mode)
}

impl std::fmt::Display for Rendered<'_, SizeRepairReport> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self(report, mode) = *self;
        writeln!(f, "size repair ({})", posture(mode))?;
        let mut quiet = true;
        for (class, resized) in [
            ("repaired", &report.repaired),
            ("moved before repair, left alone", &report.moved),
        ] {
            if resized.is_empty() {
                continue;
            }
            quiet = false;
            writeln!(f, "  {class} ({})", resized.len())?;
            for Resized { reference, size } in resized {
                let ZeroSized {
                    asset,
                    role,
                    address,
                } = reference;
                writeln!(f, "    {asset} {} {address} -> {size} bytes", role.as_str())?;
            }
        }
        for (class, references) in [
            ("blob missing, kept", &report.missing),
            ("blob empty, kept", &report.empty),
        ] {
            if references.is_empty() {
                continue;
            }
            quiet = false;
            writeln!(f, "  {class} ({})", references.len())?;
            for ZeroSized {
                asset,
                role,
                address,
            } in references
            {
                writeln!(f, "    {asset} {} {address}", role.as_str())?;
            }
        }
        if quiet {
            writeln!(f, "  nothing to do")?;
        }
        Ok(())
    }
}

/// Render an index rebuild.
///
/// Rows that agree are counted, not listed: they are the expected answer, and a rebuild beside a
/// healthy backup would otherwise print every asset the server holds.
fn render_rebuild(report: &RebuildReport, mode: Mode) -> Rendered<'_, RebuildReport> {
    Rendered(report, mode)
}

impl std::fmt::Display for Rendered<'_, RebuildReport> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self(report, mode) = *self;
        writeln!(f, "index rebuild ({})", posture(mode))?;
        if report.links_only {
            writeln!(
                f,
                "  owner ledgers: links and positions checked, signatures not (no \
                 ATTESTATION_KEY_SEED on this host)"
            )?;
        }
        for owner in &report.owners {
            writeln!(
                f,
                "  owner {} ({} entries verified, {} rows agree)",
                owner.owner,
                owner.verified,
                owner.agreed.len()
            )?;
            if let Some(fault) = &owner.chain_fault {
                writeln!(f, "    ledger broken: {fault}; replay stopped there")?;
            }
            if let Some(seq) = owner.reanchored {
                writeln!(
                    f,
                    "    ledger re-anchored at entry {seq}; the server writes to it again"
                )?;
            } else if matches!(owner.chain_fault, Some(ChainFault::AnchorMismatch { .. })) {
                writeln!(
                    f,
                    "    the server refuses this owner's writes until an operator accepts the \
                     ledger as it stands: rebuild --apply --accept-rewrites"
                )?;
            }
            if owner.receipts_filed > 0 {
                writeln!(f, "    receipts filed again: {}", owner.receipts_filed)?;
            }
            if !owner.receipts_refused.is_empty() {
                writeln!(
                    f,
                    "    receipts not filed ({})",
                    owner.receipts_refused.len()
                )?;
                for refused in &owner.receipts_refused {
                    writeln!(f, "      entry {}: {}", refused.ledger_seq, refused.reason)?;
                }
            }
            if !owner.unvouched.is_empty() {
                writeln!(
                    f,
                    "    entries no signature vouches for ({})",
                    owner.unvouched.len()
                )?;
                for entry in &owner.unvouched {
                    let done = if entry.applied { "applied" } else { "ignored" };
                    writeln!(
                        f,
                        "      entry {} ({}): {done}",
                        entry.ledger_seq, entry.what
                    )?;
                }
            }
            let restored = match mode {
                Mode::Apply => "restored",
                Mode::DryRun => "would restore",
            };
            for (class, assets) in [
                (restored, &owner.restored),
                ("unprovable sequence", &owner.unprovable),
                ("incomplete bundle", &owner.incomplete),
                ("purged, backup only", &owner.purged),
            ] {
                if assets.is_empty() {
                    continue;
                }
                writeln!(f, "    {class} ({})", assets.len())?;
                for asset in assets {
                    writeln!(f, "      {asset}")?;
                }
            }
            if !owner.differs.is_empty() {
                writeln!(f, "    differs from the index ({})", owner.differs.len())?;
                for difference in &owner.differs {
                    writeln!(
                        f,
                        "      {}: {}",
                        difference.asset,
                        difference.facts.join(", ")
                    )?;
                }
            }
            for (class, pairs) in [
                ("dangling", &owner.dangling),
                ("manifest names another asset", &owner.foreign_manifests),
            ] {
                if pairs.is_empty() {
                    continue;
                }
                writeln!(f, "    {class} ({})", pairs.len())?;
                for (asset, address) in pairs {
                    writeln!(f, "      {asset} {address}")?;
                }
            }
            if !owner.unusable_manifests.is_empty() {
                writeln!(
                    f,
                    "    malformed manifest ({})",
                    owner.unusable_manifests.len()
                )?;
                for (asset, address, fault) in &owner.unusable_manifests {
                    writeln!(f, "      {asset} {address} ({fault})")?;
                }
            }
            if !owner.unverified_manifests.is_empty() {
                writeln!(
                    f,
                    "    device signature not vouched for, not restored ({})",
                    owner.unverified_manifests.len()
                )?;
                for (asset, address, refusal) in &owner.unverified_manifests {
                    writeln!(f, "      {asset} {address} ({refusal})")?;
                }
            }
            if !owner.unusable_directories.is_empty() {
                writeln!(
                    f,
                    "    device directory with no usable copy ({})",
                    owner.unusable_directories.len()
                )?;
                for (seq, fault) in &owner.unusable_directories {
                    writeln!(f, "      ledger entry {seq} ({fault})")?;
                }
            }
            match (owner.epoch, owner.epoch_bump_needed) {
                (Some(epoch), _) => writeln!(f, "    moved to sync epoch {epoch}")?,
                (None, true) => writeln!(f, "    needs a new sync epoch")?,
                (None, false) => {}
            }
        }
        if !report.orphans.is_empty() {
            writeln!(f, "  orphans, left to gc ({})", report.orphans.len())?;
            for address in &report.orphans {
                writeln!(f, "    {address}")?;
            }
        }
        if !report.pulled_drift.is_empty() {
            let rebuilt = match mode {
                Mode::Apply => "rebuilt",
                Mode::DryRun => "would rebuild",
            };
            writeln!(
                f,
                "  pulled quota totals that drifted, {rebuilt} ({})",
                report.pulled_drift.len()
            )?;
            for drift in &report.pulled_drift {
                writeln!(
                    f,
                    "    {}: stored {}, derived {}{}",
                    drift.user,
                    drift.stored,
                    drift.derived,
                    if drift.holdings {
                        ", holdings differ"
                    } else {
                        ""
                    }
                )?;
            }
        }
        if report.owners.is_empty() {
            writeln!(f, "  no owner ledgers under this blob root")?;
        }
        Ok(())
    }
}

/// Render an integrity scrub.
///
/// A scrub has no dry run: all it writes is a receipt a ledger lacks. The mode is carried and
/// ignored.
fn render_scrub(report: &ScrubReport) -> Rendered<'_, ScrubReport> {
    Rendered(report, Mode::DryRun)
}

/// Grouped by the class an operator alerts on, and each finding printed through its **own**
/// `Debug`. Not a hand-written line per variant: every `Finding` variant already carries both
/// sides' evidence, a second rendering would be a second place for the two to disagree, and a
/// variant added later would otherwise render as nothing at all — which is the one failure mode
/// a report must not have.
impl std::fmt::Display for Rendered<'_, ScrubReport> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let report = self.0;
        writeln!(
            f,
            "integrity scrub ({} finding{}, {} bytes hashed{})",
            report.findings.len(),
            if report.findings.len() == 1 { "" } else { "s" },
            report.bytes_hashed,
            if report.budget_exhausted {
                ", the next deep pass goes on from here"
            } else {
                ""
            }
        )?;
        for (class, count) in report.counts() {
            writeln!(f, "  {class} ({count})")?;
            for finding in report
                .findings
                .iter()
                .filter(|finding| finding.class() == class)
            {
                writeln!(f, "    {finding:?}")?;
            }
        }
        if report.ledger_links_only {
            writeln!(
                f,
                "  owner ledgers: links and positions checked, signatures not (no \
                 ATTESTATION_KEY_SEED on this host)"
            )?;
        }
        if report.receipts_ledgered > 0 {
            writeln!(
                f,
                "  {} receipt(s) the owner ledgers lacked were added to them",
                report.receipts_ledgered
            )?;
        }
        let held = &report.quarantine;
        if let Some(oldest) = held.oldest {
            writeln!(
                f,
                "  quarantine: {} blob(s), {} bytes, oldest since {oldest}",
                held.blobs, held.bytes
            )?;
        }
        if report.is_clean() && !report.budget_exhausted {
            writeln!(f, "  the index and the store agree")?;
        }
        Ok(())
    }
}

/// Write, or verify, the committed OpenAPI 3.2 document.
///
/// The drift guard for the rebuild's central claim: that the description is derived from the
/// types and cannot disagree with them. That claim is already enforced *inside* the crate —
/// `assert_conformance` catches a response the document did not predict, and
/// `assert_declared_responses_covered` catches a promise no test produced. Neither helps a
/// **client**: a surface can be ported, the emitted document can change shape, and nothing
/// outside the crate notices until somebody regenerates by hand. This is what makes such a
/// change fail.
fn gen_openapi(output: &PathBuf, check: bool) -> Result<ExitCode> {
    let document =
        crate::openapi().map_err(|e| color_eyre::eyre::eyre!("describing the router: {e}"))?;
    // `to_json` is already pretty-printed; the trailing newline keeps the committed document an
    // ordinary text file rather than a one-line blob in a diff.
    let mut json = document
        .to_json()
        .wrap_err("serializing the OpenAPI document to JSON")?;
    json.push('\n');

    if check {
        let committed = std::fs::read_to_string(output)
            .wrap_err_with(|| format!("cannot read committed document at {}", output.display()))?;
        if committed != json {
            bail!(
                "OpenAPI document at {} is out of sync with the server; run \
                 `mise run openapi-kynos` and commit the result",
                output.display()
            );
        }
        println!("OpenAPI document is up to date: {}", output.display());
    } else {
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)
                .wrap_err_with(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(output, &json).wrap_err_with(|| format!("writing {}", output.display()))?;
        println!("Wrote {}", output.display());
    }

    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests;
