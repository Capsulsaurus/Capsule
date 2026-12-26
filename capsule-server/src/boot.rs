//! [`assemble`] — the one composition root, and the only place adapters are chosen.
//!
//! # Why this is a library module and not `main`
//!
//! Until this change the only composition root in the tree was `tests/support/mod.rs`, which
//! assembles seventeen module contexts out of test doubles. Nothing assembled the server. A
//! composition root that lives in `main` is a composition root nothing tests: "the router
//! builds", "every port has an adapter" and "the published signing key is the one the tokens
//! verify under" are all properties of *this function*, and they are asserted below rather than
//! discovered on a deployment.
//!
//! # The seam
//!
//! Selection is a two-arm `match` on [`Backends`] and not a trait. The `Arc<dyn Port>` fields in
//! [`Modules`] already **are** the abstraction; a second one over the top would abstract the
//! composition root from itself. Each arm fills one `Ports` value and one `Stores` value, and
//! `compose` builds the application out of them identically, so the two profiles cannot drift
//! into serving different applications.
//!
//! The [`Backends::Durable`] arm has one backend (ADR-0015). `open_durable_database` demands
//! `DATABASE_URL`, opens the pool, and refuses to continue against a database whose schema is not
//! the one this binary was built for — naming the command that fixes it, never the URL. Every
//! durable port is then on that pool: the records a restart must not lose, and the expiring
//! state — sessions, upload sessions, the ceremonies, the counters and the pull schedule — each
//! in its own table with its own expiry.
//!
//! OIDC is no exception: the pending ceremonies and the federated accounts are both rows on the
//! same database, so a durable boot that configures `OIDC_ISSUER` holds no state a restart, or a
//! callback landing on another replica, would lose.
//!
//! The two per-chunk upload budgets are the one exception to "every port on the pool": they are
//! counted in this process ([`SplitCounters`]), because a chunk is only ever written by the
//! process that owns its stage and those budgets bound throughput rather than a secret.
//!
//! No `DATABASE_URL`, and no `--memory`, is a configuration fault ([`Config::load`]). Nothing
//! here ever silently becomes an in-memory server.
//!
//! # What the memory profile is, precisely
//!
//! Every deterministic in-crate adapter, over a **real** [`FilesystemBlobStore`] and a real
//! [`SystemClock`]. Two consequences worth stating because an operator will meet both:
//!
//! - **The blobs survive a restart and the index does not.** That is not a bug to route around,
//!   it is the shape of a profile whose durable half is exactly the one adapter that has been
//!   written. It also makes the profile useful to `scrub`, which compares those two halves and
//!   will honestly report every blob as an orphan.
//! - **The collector's marks do not survive either.** [`crate::gc::collect`] marks a blob on one
//!   pass and sweeps it on a later pass once the grace window has passed, so a fresh `--memory`
//!   process can only ever mark. The durable profile keeps the marks in Postgres beside the index,
//!   which is what lets `gc` run as one process per pass.

use std::sync::Arc;

use jiff::Timestamp;
use sea_orm::DatabaseConnection;

use crate::activity::{ActivityContext, ActivityStore, InMemoryActivity, PostgresActivity};
use crate::album::authority::ProvisionedAuthority;
use crate::album::postgres::PostgresAlbums;
use crate::album::{AlbumContext, AlbumStore};
use crate::app::{App, Modules};
use crate::attestation::postgres::PostgresReceipts;
use crate::attestation::rotation::{self, KeyHistory};
use crate::attestation::{
    AttestationContext, InMemoryReceipts, LocalAttestationKey, PublishedKey, ReceiptLog,
};
use crate::auth::administration::AdministrationCollaborators;
use crate::auth::oidc::{
    FederatedAccounts, HttpIdentityProvider, IdentityProvider, OidcCollaborators, OidcContext,
    OidcSettings,
};
use crate::auth::totp::SecondFactorRemoval;
use crate::auth::totp::postgres::{PostgresSecondFactorRemoval, PostgresTotp};
use crate::auth::{
    AccountAdministration, AccountDirectory, AccountIds, AccountKey, AccountLinks, AccountProfiles,
    AccountRegistry, AuthCollaborators, AuthContext, Credentials, InMemoryAccountIds,
    InMemoryAccountStores, InMemoryAccounts, InMemoryTotp, OperationalKey, PasswordChange,
    PostgresAccountIds, PostgresAccountLinks, PostgresAccounts, SessionTokens, TotpCodes,
    TotpContext, TotpStore,
};
use crate::blob::FilesystemBlobStore;
use crate::config::{Backends, Config};
use crate::counter::postgres::PostgresCounters;
use crate::counter::split::SplitCounters;
use crate::counter::{CounterContext, CounterStore, InMemoryCounters};
use crate::directory::postgres::PostgresDeviceDirectory;
use crate::directory::{DeviceDirectoryContext, DeviceDirectoryStore};
use crate::discovery::revocation::RevocationList;
use crate::discovery::{DiscoveryContext, ProtocolWindow, ServerInfo};
use crate::drop::postgres::PostgresDrops;
use crate::drop::{DropContext, DropStore, InMemoryDrops};
use crate::enrollment::EnrollmentContext;
use crate::escrow::postgres::PostgresEscrow;
use crate::escrow::{EscrowContext, EscrowStore, InMemoryEscrow};
use crate::federation::hints::sender::{HintSender, HintSenderParts};
use crate::federation::postgres::{PostgresCapabilities, PostgresPeers};
use crate::federation::pull::postgres::PostgresPullJobs;
use crate::federation::pull::pulled::postgres::{PeerBudgetCharge, PostgresPulledAlbums};
use crate::federation::pull::pulled::{PeerCachingBudget, PulledAlbumReads};
use crate::federation::pull::remote::PeerBackends;
use crate::federation::pull::{
    InMemoryPullJobs, InMemoryPulledAlbums, PullJobs, PullWorker, PullWorkerParts, PulledAlbums,
    RemotePuller, RemotePullerParts, SystemJitter,
};
use crate::federation::rejected_hashes::postgres::PostgresRejectedHashes;
use crate::federation::rejected_hashes::{
    InMemoryRejectedHashes, RejectedHashBounds, RejectedHashes,
};
use crate::federation::subscriptions::postgres::PostgresSubscriptions;
use crate::federation::{
    CapabilityCodec, CapabilityStore, FederationCollaborators, FederationContext,
    InMemoryCapabilities, InMemoryPeers, InMemorySubscriptions, PeerAdministration, PeerId,
    PeerStore, SubscriptionJobs, SubscriptionStore,
};
use crate::gc::memory::InMemoryCollection;
use crate::gc::postgres::PostgresCollection;
use crate::gc::purge_clock::postgres::PostgresPurgeReadings;
use crate::gc::purge_clock::{InMemoryPurgeReadings, PurgeReadings, SystemBootClock};
use crate::gc::{
    ClaimedBlobs, CollectionContext, CollectionStore, HeldBlobs, PurgeClock, References,
};
use crate::health::{BlobRootReady, DatabaseReady, HealthContext, ReadinessCheck};
use crate::index::AssetIndex;
use crate::index::authority::InMemoryFacts;
use crate::index::memory::InMemoryAssetIndex;
use crate::index::postgres::PostgresAssetIndex;
use crate::jobs::postgres::PostgresJobRuns;
use crate::jobs::{InMemoryJobRuns, JobRuns};
use crate::ledger::rebuild::RebuildContext;
use crate::ledger::replay::LedgerKeys;
use crate::ledger::{AnchoredLedger, FilesystemLedger};
use crate::membership::{MembershipContext, MembershipStore, PostgresMembership};
use crate::moderation::postgres::PostgresModeration;
use crate::moderation::{ModerationAdministration, ModerationContext, ModerationStore};
use crate::quota::{InMemoryQuota, PostgresQuota, QuotaContext, QuotaLimits, QuotaStore};
use crate::scrub::ScrubContext;
use crate::scrub::position::postgres::PostgresScrubPositions;
use crate::scrub::position::{InMemoryScrubPositions, ScrubPositions};
use crate::serve::ServeContext;
use crate::share::postgres::PostgresShares;
use crate::share::{InMemoryShares, ShareContext, ShareStore};
use crate::store::memory::{
    InMemoryAuthState, InMemoryChallenges, InMemoryChannels, InMemoryCohorts, InMemoryEnrollments,
    InMemoryOidcAuthorizations, InMemoryOidcDevices, InMemoryUploadSessions,
};
use crate::store::postgres::PostgresStores;
use crate::store::sweep::{ExpirySweeper, SWEEP_TICK};
use crate::store::{
    AuthStateStore, ChallengeStore, ChannelStore, Clock, CohortStore, EnrollmentStore,
    OidcAuthorizationStore, OidcDeviceStore, PostgresCohorts, SystemClock, UploadSessionStore,
};
use crate::sync::{CursorCodec, SyncContext};
use crate::upload::hand_off::postgres::PostgresHandOffs;
use crate::upload::hand_off::{HandOffStore, InMemoryHandOffs};
use crate::upload::reservation::{ReservationSweep, UploadHousekeeping};
use crate::upload::{UploadContext, UploadPolicy};
use crate::verify::VerifyContext;

/// Why a process could not be assembled.
///
/// Every variant is a **startup** failure. There is deliberately no variant for a degraded boot:
/// a server that came up with one port missing would answer some requests and 500 on others,
/// which is harder to diagnose than a process that refused to start and said why.
#[derive(Debug, thiserror::Error)]
pub enum BootError {
    /// The configuration itself is not usable.
    #[error(transparent)]
    Configuration(#[from] crate::config::ConfigError),
    /// A setting [`Config::load`] treats as optional is required by this path.
    ///
    /// The backstop behind [`crate::config::Demands`], which is the aggregating front door an
    /// operator reads. This variant fires only when the two disagree — a subcommand asking for
    /// more than it declared — which is a programming error rather than a deployment one, and
    /// failing loudly beats an `expect`.
    #[error("{key} is required to assemble this server and is not set")]
    Missing {
        /// The setting.
        key: &'static str,
    },
    /// The blob root could not be opened.
    ///
    /// Refused rather than deferred: a store that cannot be created now is a store every upload
    /// will fail against at write time, and a server that accepts bytes it cannot keep is worse
    /// than one that does not start.
    #[error("the blob store at {root} could not be opened: {detail}")]
    BlobRoot {
        /// The path that was tried.
        root: String,
        /// The filesystem's own description.
        detail: String,
    },
    /// `ATTESTATION_KEY_HISTORY` names a history this server cannot publish.
    #[error("ATTESTATION_KEY_HISTORY is not usable: {detail}")]
    AttestationKeyHistory {
        /// What is wrong with it.
        detail: String,
    },
    /// The token-signing key could not be read.
    #[error("the server's token-signing key could not be loaded: {detail}")]
    SigningKey {
        /// What was wrong with it. Never the key.
        detail: String,
    },
    /// The credential verifier could not be built.
    #[error("the credential verifier could not be built: {detail}")]
    Credentials {
        /// The algorithm's own description.
        detail: String,
    },
    /// The durable backend could not be opened, or is not the schema this binary expects.
    ///
    /// Never carries the connection URL: a `DATABASE_URL` holds a password, and a startup error
    /// is the most-copied line in any incident channel.
    #[error("the durable backend could not be opened: {detail}")]
    Database {
        /// The driver's own description, or which migration is missing. Never the URL.
        detail: String,
    },
    /// The relying party's outbound HTTP client could not be built — including a CA bundle
    /// (`OIDC_CA_BUNDLE`) that could not be read or holds no certificate.
    #[error("the OIDC relying party's HTTP client could not be built: {detail}")]
    OidcClient {
        /// What went wrong; names the bundle's path, never its contents.
        detail: String,
    },
    /// The egress pull worker's HTTP client could not be built, or a peer's private CA
    /// (`FEDERATION_PEER_CA_BUNDLES`) could not be read. Only a federating deployment builds one.
    #[error("the federation pull's HTTP client could not be built: {detail}")]
    EgressClient {
        /// What reqwest reported.
        detail: String,
    },
    /// The router's own types do not describe a buildable server.
    ///
    /// Unreachable in practice — the conformance suite builds the same router on every test run
    /// — and kept because the alternative is an `expect` in the composition root.
    #[error("the router could not be built: {detail}")]
    Router {
        /// Kynos's own description.
        detail: String,
    },
}

/// The operator workers' collaborators, and the quota ledger the operator suspends through.
///
/// Assembled **without demanding any key material**, which is what makes `config`'s claim that
/// `gc`/`purge`/`scrub` need none structural rather than a promise: there is no token-signing
/// key in scope here to accidentally require. A maintenance host that had to hold the
/// production token-signing key to sweep a directory would be a reason to put the key on a
/// maintenance host. The key-derived values here come from `ATTESTATION_KEY_SEED` only when the
/// host was given one: its **public** half, which the scrub verifies owner ledgers under
/// (`ledger_keys`), and its signing half, held only by the collector to append the purge entries
/// an applied retention purge must ledger (`purge_attestation`, #767). Without the seed,
/// `purge --apply` refuses, `gc` collects no blob once a ledger is signed, and everything else
/// runs.
///
/// None of them has a wire surface, so none is reachable through the router — which is why
/// they are a separate assembly rather than fields on [`App`].
#[derive(Debug)]
pub struct Maintenance {
    /// The collector's collaborators (`gc`, `purge`).
    pub collection: CollectionContext,
    /// The integrity scrub's collaborators (`scrub`).
    pub scrub: ScrubContext,
    /// When each scheduled job last succeeded: written by the jobs, judged by `doctor`.
    pub jobs: Arc<dyn JobRuns>,
    /// The index rebuild's collaborators (`rebuild`): the same index, blobs, owner ledgers and
    /// quota ledger the server writes.
    pub rebuild: RebuildContext,
    /// The quota ledger, for the operator's suspension (`quota suspend`, `quota unsuspend`).
    ///
    /// The same ledger the server charges. Its limits are the unlimited default because a
    /// suspension reads none: it is set by an operator, not reached by bytes.
    pub quota: QuotaContext,
    /// The operator's acts on the peer list (`peer pin`, `peer block`, `peer unblock`,
    /// `peer show`), over the peer and capability stores the server reads (#476).
    pub peers: PeerAdministration,
    /// The operator's moderation acts (`moderation …`), over the stores the server reads. An
    /// applied one is signed, so it needs `ATTESTATION_KEY_SEED`; reading and dry runs do not.
    pub moderation: ModerationAdministration,
    /// The operator's acts on accounts (`account …`), over the accounts the server signs in.
    pub accounts: AccountAdministration,
}

/// A server, ready to serve.
///
/// Carries [`Maintenance`] as well, over the **same** stores: one index, one blob store and one
/// mark store behind all three, which is what makes "upload it, then let the collector see it" a
/// property of the server rather than of three disconnected assemblies.
#[derive(Debug)]
pub struct Assembled {
    /// The application context every operation resolves its dependencies from.
    pub app: App,
    /// The egress pull worker, over the same subscriptions, peers and counters as the
    /// application. `Some` exactly when the deployment federates (`FEDERATION_ENABLED` and
    /// `FEDERATION_URL`); nothing runs it until [`Assembled::spawn_pull_worker`] does.
    pub pull_worker: Option<Arc<PullWorker>>,
    /// What tells peers that an album they hold a grant on has news, on the same terms as
    /// `pull_worker`; nothing runs it until [`Assembled::spawn_hint_sender`] does.
    pub hint_sender: Option<Arc<HintSender>>,
    /// The sweeper that reclaims expired state rows. `Some` on the durable arm only: the
    /// in-memory adapters purge as they go.
    pub expiry: Option<Arc<ExpirySweeper>>,
    /// The operator workers, over the same stores.
    pub maintenance: Maintenance,
}

impl Assembled {
    /// Build the service the listener drives.
    ///
    /// # Errors
    ///
    /// Returns [`BootError::Router`] if the router's types do not describe a buildable server.
    pub fn service(&self) -> Result<kynos::router::service::Service<App>, BootError> {
        crate::service(self.app.clone()).map_err(|error| BootError::Router {
            detail: error.to_string(),
        })
    }

    /// Start the egress pull worker's loop, when the deployment federates.
    ///
    /// One round every [`PULL_TICK`], the first straight away. A round visits every job and
    /// runs only the due ones, so the tick bounds how late a due job starts, not how often a
    /// peer is pulled: that is [`PULL_INTERVAL`](crate::federation::pull::PULL_INTERVAL) and the
    /// back-off. Rounds never overlap, because the next waits for the last; a round that
    /// overruns the tick delays the next rather than bunching them. The task is detached, like
    /// the stranded-claim recovery: a pull cut off by the process stopping commits nothing it
    /// had not committed, because every page is one transaction, and its lease lapses to the
    /// next process.
    ///
    /// `None` when the deployment does not federate: nothing is pulled.
    pub fn spawn_pull_worker(&self) -> Option<tokio::task::JoinHandle<()>> {
        let Some(worker) = self.pull_worker.clone() else {
            tracing::info!("this deployment does not federate; the pull worker does not run");
            return None;
        };
        tracing::info!(
            holder = worker.holder(),
            tick_secs = PULL_TICK.as_secs(),
            "starting the egress pull worker"
        );
        Some(tokio::spawn(async move {
            let mut ticks = tokio::time::interval(PULL_TICK);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                let report = worker.tick().await;
                tracing::debug!(jobs = report.outcomes.len(), "a pull round returned");
            }
        }))
    }

    /// Start the hint sender's loop, when the deployment federates: one round every
    /// [`PULL_TICK`], so an album's news leaves this server within half a minute of landing.
    ///
    /// Its own task rather than a step of the pull worker's, because a slow pull must not delay
    /// what this server says about its own albums.
    pub fn spawn_hint_sender(&self) -> Option<tokio::task::JoinHandle<()>> {
        let sender = self.hint_sender.clone()?;
        tracing::info!(tick_secs = PULL_TICK.as_secs(), "starting the hint sender");
        Some(tokio::spawn(async move {
            let mut ticks = tokio::time::interval(PULL_TICK);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                sender.round().await;
            }
        }))
    }

    /// Start the upload sessions' upkeep ([`Upkeep`](crate::upload::upkeep::Upkeep)): one pass
    /// every [`UPKEEP_TICK`](crate::upload::upkeep::UPKEEP_TICK), the first a tick after boot,
    /// which has just run its own scrub.
    pub fn spawn_upload_upkeep(&self) -> tokio::task::JoinHandle<()> {
        use kynos::di::Provides as _;

        use crate::upload::upkeep::{UPKEEP_TICK, Upkeep};

        let mut upkeep = Upkeep::new(self.app.provide(), self.app.provide(), self.app.provide());
        tracing::info!(
            tick_secs = UPKEEP_TICK.as_secs(),
            "starting the upload upkeep"
        );
        tokio::spawn(async move {
            let mut ticks =
                tokio::time::interval_at(tokio::time::Instant::now() + UPKEEP_TICK, UPKEEP_TICK);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                upkeep.pass().await;
            }
        })
    }

    /// Start the expiry sweeper's loop, on the durable arm.
    ///
    /// One sweep every [`SWEEP_TICK`], the first straight away. Detached and harmless to stop
    /// mid-sweep: every batch is its own statement, and a row the sweeper did not reach is one
    /// every read already treats as absent. A sweep that fails is logged and retried on the next
    /// tick; it never stops the server.
    pub fn spawn_expiry_sweeper(&self) -> Option<tokio::task::JoinHandle<()>> {
        let sweeper = self.expiry.clone()?;
        tracing::info!(
            tick_secs = SWEEP_TICK.as_secs(),
            "starting the expiry sweeper"
        );
        Some(tokio::spawn(async move {
            let mut ticks = tokio::time::interval(SWEEP_TICK);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                if let Err(error) = sweeper.sweep().await {
                    tracing::warn!(%error, "an expiry sweep failed; the next tick retries");
                }
            }
        }))
    }
}

/// How often the pull worker's loop runs a round.
///
/// Thirty seconds: half the [`HINT_FLOOR`](crate::federation::pull::HINT_FLOOR), so a job a
/// hint brought forward starts within half a minute of becoming due, and a round over jobs that
/// are not due costs one schedule read each.
pub const PULL_TICK: std::time::Duration = std::time::Duration::from_secs(30);

/// What the pull worker is assembled over, beside the configuration and the signing key.
struct PullCollaborators {
    jobs: Arc<dyn PullJobs>,
    subscriptions: Arc<dyn SubscriptionStore>,
    peers: Arc<dyn PeerStore>,
    pulled: Arc<dyn PulledAlbums>,
    rejected: Arc<dyn RejectedHashes>,
    counters: CounterContext,
    clock: Arc<dyn Clock>,
    policy: UploadPolicy,
    capabilities: Arc<dyn CapabilityStore>,
    albums: Arc<dyn AlbumStore>,
    index: Arc<dyn AssetIndex>,
}

/// The production pull worker, [`SubscriptionJobs`] as its source and a [`RemotePuller`] over
/// the egress client, signing every presentation with `der`; and the [`HintSender`], which
/// reaches the same peers over the same client under the same key.
///
/// `der` is `JWT_ED25519_DER`, the key `server-info` publishes and peers pin: a request
/// signature verifies under the pinned key of the server a capability's `sub` names, so it is
/// the same key the capability codec signs under.
fn pull_worker(
    config: &Config,
    der: &[u8],
    parts: PullCollaborators,
) -> Result<(PullWorker, HintSender), BootError> {
    let signer =
        Arc::new(
            OperationalKey::from_pkcs8(der).map_err(|error| BootError::SigningKey {
                detail: error.to_string(),
            })?,
        );
    let egress = |detail: String| BootError::EgressClient { detail };
    let anchors = config
        .peer_ca_bundles
        .iter()
        .map(|(peer, path)| {
            let roots = ca_bundle("FEDERATION_PEER_CA_BUNDLES", path).map_err(egress)?;
            tracing::info!(%peer, bundle = %path.display(), roots = roots.len(), "trusting additional roots for one peer");
            Ok((peer.clone(), roots))
        })
        .collect::<Result<_, BootError>>()?;
    let backends = PeerBackends::egress(&anchors).map_err(|error| egress(error.to_string()))?;
    let hints = HintSender::new(HintSenderParts {
        capabilities: parts.capabilities,
        albums: parts.albums,
        index: parts.index,
        signer: signer.clone(),
        backends: backends.clone(),
        clock: parts.clock.clone(),
        server_id: PeerId::new(&config.server_domain),
    });
    let puller = RemotePuller::new(RemotePullerParts {
        subscriptions: parts.subscriptions.clone(),
        peers: parts.peers.clone(),
        pulled: parts.pulled,
        rejected: parts.rejected,
        signer,
        backends,
        clock: parts.clock.clone(),
        policy: parts.policy,
        server_id: PeerId::new(&config.server_domain),
    });
    let worker = PullWorker::new(PullWorkerParts {
        jobs: parts.jobs,
        source: Arc::new(SubscriptionJobs::new(
            parts.subscriptions,
            parts.clock.clone(),
        )),
        puller: Arc::new(puller),
        peers: parts.peers,
        counters: parts.counters,
        clock: parts.clock,
        jitter: Arc::new(SystemJitter::new()),
    });
    tracing::info!(holder = worker.holder(), "assembled the egress pull worker");
    Ok((worker, hints))
}

/// Assemble a server from `config`.
///
/// # Errors
///
/// Returns [`BootError`] for any of the startup failures above. Nothing is left half-built: the
/// blob root is the only side effect, and it is idempotent.
pub async fn assemble(config: &Config) -> Result<Assembled, BootError> {
    assemble_on(config, Arc::new(SystemClock)).await
}

/// [`assemble`] on `clock` rather than the system clock.
///
/// The seam exists for the tests: a property that depends on time passing — a session
/// expiring — is asserted by moving a [`crate::store::memory::ManualClock`] rather than by
/// sleeping across the window on a loaded machine (#784). Production reaches it only through
/// [`assemble`], with the [`SystemClock`].
async fn assemble_on(config: &Config, clock: Arc<dyn Clock>) -> Result<Assembled, BootError> {
    let base = base(config, clock).await?;
    match config.backends {
        Backends::Memory => {
            warn_in_memory();
            let receipts = Arc::new(InMemoryReceipts::new());
            let facts = InMemoryFacts::default();
            let stores = base.in_memory(receipts.clone(), facts.clone());
            let ports = memory_ports(config, &stores.clock, receipts, facts)?;
            compose(config, stores, ports, "the in-memory adapters")
        }
        Backends::Durable => {
            // `DATABASE_URL` is demanded and the pool opened first — a schema that is not the one
            // this binary was built for refuses here. Only then is any module assembled, and
            // every port it is assembled from is on that one pool.
            let connection = open_durable_database(config).await?;
            let state = state_stores(config, &connection, &base.clock);
            let stores = base.durable(&connection, &state);
            let account_key = account_key(config)?;
            seal_second_factors(&connection, &account_key).await?;
            let ports = durable_ports(&stores.clock, &connection, &state, account_key)?;
            compose(config, stores, ports, "the Postgres adapters")
        }
    }
}

/// The keys derived from `ACCOUNT_SECRET_KEY`.
fn account_key(config: &Config) -> Result<Arc<AccountKey>, BootError> {
    let master = config.account_secret_key.ok_or(BootError::Missing {
        key: "ACCOUNT_SECRET_KEY",
    })?;
    Ok(Arc::new(AccountKey::new(&master)))
}

/// Seal the second-factor secrets an earlier server stored as text, before anything reads one.
///
/// A secret this key does not open is an account whose owner cannot sign in, and every such
/// account is the same mistake: the wrong `ACCOUNT_SECRET_KEY`. It is an `ERROR` and not a
/// refusal, because everybody else can.
async fn seal_second_factors(
    connection: &DatabaseConnection,
    key: &Arc<AccountKey>,
) -> Result<(), BootError> {
    let report = PostgresTotp::new(connection.clone(), key.clone())
        .seal_legacy()
        .await
        .map_err(|error| BootError::Database {
            detail: error.to_string(),
        })?;
    if report.sealed > 0 {
        tracing::info!(
            sealed = report.sealed,
            "sealed second-factor secrets held as text"
        );
    }
    if report.unopenable > 0 {
        tracing::error!(
            accounts = report.unopenable,
            "second-factor secrets do not open under ACCOUNT_SECRET_KEY; those accounts cannot \
             finish a sign-in until the key they were sealed under is restored"
        );
    }
    Ok(())
}

/// Say, at `WARN` and on every start, that this process runs on the in-memory adapters.
///
/// `--memory` is a development act and never a deployment profile, so a process that comes up on
/// it says so loudly enough to be seen under a production log filter: everything it holds apart
/// from the blob bytes is gone when it exits (#521).
fn warn_in_memory() {
    tracing::warn!(
        backends = "memory",
        "running on the in-memory adapters (--memory): a development profile, never a \
         deployment; all state but the blob bytes is lost when this process exits"
    );
}

/// Open the durable pool and refuse a schema this binary was not built for.
///
/// The check is **not** a migration. `capsule-server` does not link the migrator (it is a
/// dev-dependency only), because a server that migrated on start would run the migration once
/// per replica during a rolling deploy.
/// What it does instead is read `seaql_migrations` and refuse, naming the command an operator has
/// to run.
///
/// `DATABASE_URL` is demanded by [`crate::config::Demands`] for every durable subcommand, so an
/// operator is refused with the configuration exit code and every missing variable at once; the
/// demand here is the [`BootError::Missing`] backstop behind it.
async fn open_durable_database(config: &Config) -> Result<sea_orm::DatabaseConnection, BootError> {
    let database_url = config.database_url.as_ref().ok_or(BootError::Missing {
        key: "DATABASE_URL",
    })?;
    let connection = crate::postgres::connect(database_url)
        .await
        .map_err(|error| BootError::Database {
            detail: error.to_string(),
        })?;
    crate::postgres::assert_schema_current(&connection)
        .await
        .map_err(|error| BootError::Database {
            detail: error.to_string(),
        })?;
    tracing::info!("the durable database is open and its schema is current");
    Ok(connection)
}

/// Assemble only what `gc`, `purge` and `scrub` read.
///
/// # Errors
///
/// Returns [`BootError`] for the blob root or a durable backend that cannot be opened. It cannot
/// fail for want of key material, because it demands none: an `ATTESTATION_KEY_SEED` the host holds
/// is used, and one it lacks only leaves `purge --apply` and the collection of blobs refusing. An
/// `ATTESTATION_KEY_HISTORY` it is given does have to verify.
pub async fn assemble_maintenance(config: &Config) -> Result<Maintenance, BootError> {
    let base = base(config, Arc::new(SystemClock)).await?;
    let (stores, account_stores, adapters) = match config.backends {
        Backends::Memory => {
            warn_in_memory();
            let account_stores = AccountStores::in_memory(config, &base.clock)?;
            // A log of its own: the maintenance workers neither finalize nor serve receipts.
            (
                base.in_memory(Arc::new(InMemoryReceipts::new()), InMemoryFacts::default()),
                account_stores,
                "the in-memory adapters",
            )
        }
        // The same probe as `serve`'s durable arm — and the same stores, so a `gc` pass reads
        // the index the server writes and the marks the previous pass left. That last part is
        // the reason the arm exists: the collector marks a blob on one pass and sweeps it on a
        // later one, so a mark store that forgets is a collector that can only ever mark. The
        // scrub reads the same upload-session table the server writes, so an in-flight upload
        // is never reported as an orphan.
        Backends::Durable => {
            let connection = open_durable_database(config).await?;
            let state = state_stores(config, &connection, &base.clock);
            (
                base.durable(&connection, &state),
                AccountStores::durable(&connection, &state),
                "the Postgres adapters",
            )
        }
    };
    let purge_signer = purge_attestation(config, &stores);
    let ledgers_purges = purge_signer.is_some();
    let maintenance = stores.maintenance(
        config.grace_window,
        ledger_keys(config)?,
        purge_signer,
        account_stores,
    );
    tracing::info!(
        blob_root = %stores.root.display(),
        grace_window = %config.grace_window,
        ledgers_purges,
        adapters,
        "assembled the operator workers"
    );
    Ok(maintenance)
}

/// The expiring-state stores on the durable pool: sessions, upload sessions and the ceremonies,
/// on the composition root's clock and the configured session lifetimes.
fn state_stores(
    config: &Config,
    connection: &DatabaseConnection,
    clock: &Arc<dyn Clock>,
) -> PostgresStores {
    PostgresStores::new(
        connection.clone(),
        clock.clone(),
        config.session_ttl,
        config.session_hard_cap,
    )
}

/// The trust anchors in the PEM bundle at `path`, which the variable `key` names, read once at
/// boot.
///
/// Refused rather than deferred, like the blob root: a bundle that cannot be read now is a
/// server every request will fail against at handshake time, with a less legible error. An
/// empty bundle is refused too — an operator who named a file meant it to hold something.
fn ca_bundle(key: &str, path: &std::path::Path) -> Result<Vec<reqwest::Certificate>, String> {
    let shown = path.display();
    let pem = std::fs::read(path)
        .map_err(|error| format!("{key} `{shown}` could not be read: {error}"))?;
    let roots = reqwest::Certificate::from_pem_bundle(&pem)
        .map_err(|error| format!("{key} `{shown}` is not a PEM certificate bundle: {error}"))?;
    if roots.is_empty() {
        return Err(format!("{key} `{shown}` holds no certificate"));
    }
    Ok(roots)
}

/// The trust anchors `OIDC_CA_BUNDLE` names.
fn oidc_roots(path: &std::path::Path) -> Result<Vec<reqwest::Certificate>, BootError> {
    let roots =
        ca_bundle("OIDC_CA_BUNDLE", path).map_err(|detail| BootError::OidcClient { detail })?;
    tracing::info!(bundle = %path.display(), roots = roots.len(), "trusting additional roots for the identity provider");
    Ok(roots)
}

/// The stores every subcommand shares.
///
/// A struct rather than six locals because [`assemble`] and [`assemble_maintenance`] must build
/// the *same* stores: two functions each opening their own index is two servers that disagree
/// about what is in it. The fields are ports rather than adapters, so the two backend arms fill
/// one shape and everything downstream of it is shared.
#[derive(Debug)]
struct Stores {
    root: std::path::PathBuf,
    clock: Arc<dyn Clock>,
    blobs: Arc<FilesystemBlobStore>,
    /// The owner ledgers under the blob root, on both backends.
    ledger: Arc<FilesystemLedger>,
    index: Arc<dyn AssetIndex>,
    /// The receipt log the index issues into: read by the application, compared with the ledgers by
    /// the scrub, and filled again by the rebuild.
    receipts: Arc<dyn ReceiptLog>,
    uploads: Arc<dyn UploadSessionStore>,
    marks: Arc<dyn CollectionStore>,
    /// Both clocks as the last retention purge read them.
    purge_readings: Arc<dyn PurgeReadings>,
    /// Where the deep scrub stopped.
    positions: Arc<dyn ScrubPositions>,
    /// When each scheduled job last succeeded.
    jobs: Arc<dyn JobRuns>,
    quotas: Arc<dyn QuotaStore>,
    /// The share links: read by the application, and by the collector, which must not sweep a
    /// blob a live link serves (#653). Here rather than in [`Ports`] so both are one store.
    shares: Arc<dyn ShareStore>,
    /// The upload links and the drops waiting for review: read by the application, and by the
    /// collector, which must not sweep a drop nobody has looked at (#1366).
    drops: Arc<dyn DropStore>,
    /// The capability store, which **is** the revocation list `revoked-jti` serves: one object,
    /// handed to discovery as the list, to federation as the store, and to the operator's peer
    /// commands as what a block cascades over (#476). Here so all three are one store.
    capabilities: Arc<dyn CapabilityStore>,
    /// The peers: read by federation at every boundary and written by `capsule-server peer …`.
    peers: Arc<dyn PeerStore>,
    /// The local album subscriptions: written by subscription intake, and the egress pull
    /// worker's job source (#1035).
    subscriptions: Arc<dyn SubscriptionStore>,
    /// What the egress pull worker wrote: each pulled album's position, heads and metadata
    /// blobs (#1124). Here rather than in [`Ports`] because the durable adapter keeps its blobs
    /// in [`Stores::blobs`].
    pulled: Arc<dyn PulledAlbums>,
    /// The same store as [`Self::pulled`], as the claims the collector and the scrub count as
    /// references (#1141): a pulled metadata blob has no asset row, so a collector not handed
    /// these would sweep it from [`Stores::blobs`] once the grace window passed.
    held: Arc<dyn HeldBlobs>,
    /// The same store as [`Self::pulled`], as what a subscriber's client reads of an album
    /// pulled for it (#1160): the subscription routes read it, never the worker.
    reads: Arc<dyn PulledAlbumReads>,
    /// The bounded soft-fail table the pull worker remembers each refused stale revival in
    /// (#1157): durable, so Postgres on the durable arm.
    rejected: Arc<dyn RejectedHashes>,
    /// The moderation store: written by report intake, read by `capsule-server moderation …`.
    moderation: Arc<dyn ModerationStore>,
    /// The account activity log: durable, so Postgres on the durable arm (design/activity-log.md).
    /// Written by the application and swept by `gc` (#1112). Here so both are one store.
    activity: Arc<dyn ActivityStore>,
    /// The expired-state sweeper: run by `serve` on a tick and by every applied `gc` pass.
    /// `None` on the in-memory arm, whose adapters purge as they go.
    expiry: Option<Arc<ExpirySweeper>>,
    /// The deployment's default limits, which every worker and the application charge under.
    quota_limits: QuotaLimits,
}

impl Stores {
    /// The operator workers over these stores.
    ///
    /// `purge_signer` is what an applied retention purge appends its ledger entries through
    /// (#767); `None` leaves `purge --apply` refusing rather than purging unrecorded.
    fn maintenance(
        &self,
        grace_window: jiff::SignedDuration,
        keys: LedgerKeys,
        purge_signer: Option<AttestationContext>,
        accounts: AccountStores,
    ) -> Maintenance {
        // One value for the collector and the scrub, so a blob the collector keeps is not one the
        // scrub reports as an orphan (#653, #1141, #1366).
        let references = References::new(
            self.index.clone(),
            self.uploads.clone(),
            self.drops.clone(),
            self.shares.clone(),
        )
        .with_held_blobs(self.held.clone());
        let mut collection = CollectionContext::new(
            references.clone(),
            self.blobs.clone(),
            self.marks.clone(),
            self.quotas.clone(),
            self.clock.clone(),
            grace_window,
        )
        // An applied `gc` pass is the server's periodic housekeeping: it deletes expired state
        // rows (the same sweep `serve` runs on a tick, so a deployment whose server is down still
        // reclaims them), then releases the quota reservations of sessions that expired without
        // their bytes (#1059): expiry has no other observer. Re-charged under the limits the
        // application charges under.
        .with_progress_sweep(Arc::new(
            UploadHousekeeping::new(
                self.uploads.clone(),
                ReservationSweep::new(
                    self.quotas.clone(),
                    self.blobs.clone(),
                    self.uploads.clone(),
                    self.quota_limits,
                ),
            )
            .with_expiry_sweep(self.expiry.clone()),
        ))
        // An account that stopped recording keeps its expired activity rows until a sweep
        // deletes them, so `gc --apply` does (#1112).
        .with_activity_sweep(self.activity.clone())
        // A rebuild restores nothing past a break in a ledger, so what looks like an orphan then
        // may be a healthy blob.
        .with_ledger(self.ledger.clone(), keys.clone())
        // A purge is irreparable, so a clock that jumped since the last one stops it (#1739).
        .with_purge_clock(PurgeClock::new(
            self.purge_readings.clone(),
            Arc::new(SystemBootClock),
        ));
        let act_signer = purge_signer.as_ref().map(AttestationContext::shared_signer);
        if let Some(attestation) = purge_signer.clone() {
            collection = collection.with_attestation(attestation);
        }
        Maintenance {
            accounts: AccountAdministration::new(AdministrationCollaborators {
                links: accounts.links,
                sessions: accounts.sessions,
                second_factors: accounts.second_factors,
                activity: ActivityContext::new(self.activity.clone(), self.clock.clone()),
                clock: self.clock.clone(),
            }),
            collection,
            // Check 6 reads the owner ledgers under the same blob root the server appends to.
            scrub: ScrubContext::new(
                references,
                self.blobs.clone(),
                self.clock.clone(),
                self.positions.clone(),
            )
            .with_ledger(self.ledger.clone(), keys.clone())
            .with_receipts(self.receipts.clone(), purge_signer)
            // Check 8 audits the same quota ledger the rebuild's reconcile repairs (#1183).
            .with_quotas(self.quotas.clone()),
            jobs: self.jobs.clone(),
            rebuild: RebuildContext::new(
                self.index.clone(),
                self.blobs.clone(),
                self.ledger.clone(),
                self.quotas.clone(),
                keys,
                self.clock.clone(),
            )
            .with_receipts(self.receipts.clone())
            .with_moderation(self.moderation.clone()),
            quota: QuotaContext::new(self.quotas.clone(), self.clock.clone(), self.quota_limits),
            peers: PeerAdministration::new(
                self.peers.clone(),
                self.capabilities.clone(),
                self.clock.clone(),
            ),
            moderation: ModerationAdministration::new(
                self.moderation.clone(),
                self.index.clone(),
                act_signer,
                self.clock.clone(),
            ),
        }
    }
}

/// The attestation key the host was given, if it was given one.
fn attestation_key(config: &Config) -> Option<LocalAttestationKey> {
    config.attestation_key_seed.map(|seed| {
        LocalAttestationKey::new(
            config.server_domain.clone(),
            capsule_core::crypto::keys::HybridSigningKey::from_seed64(&seed),
        )
    })
}

/// Every attestation key this server has signed with: what `ATTESTATION_KEY_HISTORY` holds, or
/// else the one key the host was given.
///
/// A deployment that has never rotated publishes one key, active since the epoch: the seed has
/// never *not* been its key. A history is refused unless it ends in the key the seed makes.
///
/// # Errors
///
/// [`BootError::AttestationKeyHistory`] for a history that cannot be published.
fn key_history(config: &Config) -> Result<Option<KeyHistory>, BootError> {
    let key = attestation_key(config);
    let active = key.as_ref().map(LocalAttestationKey::verifying_key);
    let history = match (&config.attestation_key_history, &key) {
        (Some(path), _) => KeyHistory::read(path, &config.server_domain, active.as_ref()).map(Some),
        (None, Some(key)) => KeyHistory::checked(
            &config.server_domain,
            vec![PublishedKey::first(key, Timestamp::UNIX_EPOCH)],
            active.as_ref(),
        )
        .map(Some),
        (None, None) => Ok(None),
    };
    history.map_err(|error| BootError::AttestationKeyHistory {
        detail: error.to_string(),
    })
}

/// The history `rotate-attestation-key` prints: this server's, with the key
/// `ATTESTATION_KEY_NEXT_SEED` makes signed in by the current one from `active_from`, or now.
///
/// # Errors
///
/// [`BootError::Missing`] without both seeds, and [`BootError::AttestationKeyHistory`] when the
/// present history cannot be extended.
pub fn rotate_attestation_key(
    config: &Config,
    active_from: Option<Timestamp>,
) -> Result<String, BootError> {
    use capsule_core::crypto::keys::HybridSigningKey;

    let seed = config.attestation_key_seed.ok_or(BootError::Missing {
        key: "ATTESTATION_KEY_SEED",
    })?;
    let next = config.attestation_key_next_seed.ok_or(BootError::Missing {
        key: "ATTESTATION_KEY_NEXT_SEED",
    })?;
    let history = key_history(config)?
        .ok_or(BootError::Missing {
            key: "ATTESTATION_KEY_SEED",
        })?
        .succeeded_by(
            &config.server_domain,
            &HybridSigningKey::from_seed64(&seed),
            &HybridSigningKey::from_seed64(&next).verifying_key(),
            active_from.unwrap_or_else(|| SystemClock.now()),
        )
        .map_err(|error| BootError::AttestationKeyHistory {
            detail: error.to_string(),
        })?;
    Ok(serde_json::to_string_pretty(&rotation::document(
        &config.server_domain,
        &history.into_keys(),
    ))
    .expect("a key history serializes"))
}

/// The published attestation keys the operator workers verify owner ledgers under.
///
/// Public halves only: a signing key is built to compute one and dropped, so the maintenance
/// assembly still holds nothing that signs. A host given neither a seed nor a history verifies
/// ledger links and positions only, and its scrub report says so.
fn ledger_keys(config: &Config) -> Result<LedgerKeys, BootError> {
    Ok(key_history(config)?
        .map(KeyHistory::into_keys)
        .map_or_else(LedgerKeys::default, LedgerKeys::new))
}

/// The attestation context an applied retention purge signs its owner-ledger entries with
/// (#767), when the host was given `ATTESTATION_KEY_SEED`.
///
/// The one place the maintenance assembly keeps a signing half, and only to append to the same
/// ledgers under the blob root the server appends to: a purge's entries, and the receipts a scrub
/// finds missing from them (#1602). A host given no seed
/// gets `None`, and its `purge --apply` refuses rather than purging what no ledger records;
/// `rebuild` and a dry-run purge sign nothing.
fn purge_attestation(config: &Config, stores: &Stores) -> Option<AttestationContext> {
    let key = attestation_key(config)?;
    Some(
        AttestationContext::new(
            stores.receipts.clone(),
            Arc::new(key),
            Timestamp::UNIX_EPOCH,
        )
        // Through the anchor, as the server's own producers append (#757): a purge entry moves
        // the owner's recorded head like any other, and a ledger cut below its anchor refuses
        // the purge rather than extending the cut chain.
        .with_ledger(Arc::new(AnchoredLedger::new(
            stores.ledger.clone(),
            stores.index.clone(),
        ))),
    )
}

/// The half of [`Stores`] that is the same on both arms: the blob root and the clock.
#[derive(Debug)]
struct Base {
    root: std::path::PathBuf,
    clock: Arc<dyn Clock>,
    blobs: Arc<FilesystemBlobStore>,
    ledger: Arc<FilesystemLedger>,
    /// What an account may hold when no operator set limits of its own.
    quota_limits: QuotaLimits,
    /// What one source peer's pulled albums may hold for one local account.
    pulled_budget: PeerCachingBudget,
    /// How much the rejected-hash table holds, and for how long.
    rejected_bounds: RejectedHashBounds,
}

impl Base {
    /// The shared stores on the deterministic in-crate adapters.
    ///
    /// The index appends finalization's custody receipts to `receipts` under its own lock
    /// (#693), so the attestation context must be built over the same log; and it decides a
    /// write's authority on `facts`, so the routes must be built over the same stores.
    fn in_memory(self, receipts: Arc<InMemoryReceipts>, facts: InMemoryFacts) -> Stores {
        let subscriptions = Arc::new(InMemorySubscriptions::new());
        let pulled = Arc::new(
            InMemoryPulledAlbums::new().with_budget(subscriptions.clone(), self.pulled_budget),
        );
        let index: Arc<dyn AssetIndex> = Arc::new(
            InMemoryAssetIndex::with_receipts(receipts.clone())
                .with_authority(Arc::new(facts.clone())),
        );
        facts.moderation.hold_in(&index);
        Stores {
            receipts: receipts.clone(),
            index,
            uploads: Arc::new(InMemoryUploadSessions::with_default_ttl(self.clock.clone())),
            marks: Arc::new(InMemoryCollection::new()),
            purge_readings: Arc::new(InMemoryPurgeReadings::default()),
            positions: Arc::new(InMemoryScrubPositions::default()),
            jobs: Arc::new(InMemoryJobRuns::default()),
            // Over the same pulled albums the pull worker writes, so `quota_used` counts what a
            // pull holds for an account as the durable ledger's usage statement does.
            quotas: Arc::new(InMemoryQuota::new().with_pulled(pulled.clone())),
            shares: Arc::new(InMemoryShares::new()),
            drops: Arc::new(InMemoryDrops::new()),
            capabilities: Arc::new(InMemoryCapabilities::new(self.clock.clone())),
            peers: Arc::new(InMemoryPeers::new()),
            pulled: pulled.clone(),
            held: pulled.clone(),
            reads: pulled,
            subscriptions,
            rejected: Arc::new(InMemoryRejectedHashes::new(self.rejected_bounds)),
            moderation: facts.moderation.clone(),
            activity: Arc::new(InMemoryActivity::new()),
            expiry: None,
            root: self.root,
            clock: self.clock,
            blobs: self.blobs,
            ledger: self.ledger,
            quota_limits: self.quota_limits,
        }
    }

    /// The shared stores on Postgres, the upload sessions among them.
    fn durable(self, connection: &DatabaseConnection, state: &PostgresStores) -> Stores {
        let pulled = Arc::new(
            PostgresPulledAlbums::new(connection.clone(), self.blobs.clone())
                .with_charge(Arc::new(PeerBudgetCharge::new(self.pulled_budget))),
        );
        Stores {
            receipts: Arc::new(PostgresReceipts::new(connection.clone())),
            index: Arc::new(PostgresAssetIndex::new(connection.clone())),
            uploads: state.uploads(),
            marks: Arc::new(PostgresCollection::new(connection.clone())),
            purge_readings: Arc::new(PostgresPurgeReadings::new(connection.clone())),
            positions: Arc::new(PostgresScrubPositions::new(connection.clone())),
            jobs: Arc::new(PostgresJobRuns::new(connection.clone())),
            quotas: Arc::new(PostgresQuota::new(connection.clone())),
            shares: Arc::new(PostgresShares::new(connection.clone())),
            drops: Arc::new(PostgresDrops::new(connection.clone())),
            capabilities: Arc::new(PostgresCapabilities::new(
                connection.clone(),
                self.clock.clone(),
            )),
            peers: Arc::new(PostgresPeers::new(connection.clone())),
            subscriptions: Arc::new(PostgresSubscriptions::new(connection.clone())),
            pulled: pulled.clone(),
            held: pulled.clone(),
            reads: pulled,
            rejected: Arc::new(PostgresRejectedHashes::new(
                connection.clone(),
                self.rejected_bounds,
            )),
            moderation: Arc::new(PostgresModeration::new(connection.clone())),
            activity: Arc::new(PostgresActivity::new(connection.clone())),
            expiry: Some(Arc::new(ExpirySweeper::new(
                connection.clone(),
                self.clock.clone(),
            ))),
            root: self.root,
            clock: self.clock,
            blobs: self.blobs,
            ledger: self.ledger,
            quota_limits: self.quota_limits,
        }
    }
}

/// Open the blob root.
///
/// The blob root is the one thing on this path that touches the filesystem, and it is refused
/// rather than deferred: a store that cannot be created now is a store every upload will fail
/// against at write time, and a server that accepts bytes it cannot keep is worse than one that
/// does not start.
async fn base(config: &Config, clock: Arc<dyn Clock>) -> Result<Base, BootError> {
    let root = config
        .blob_root
        .clone()
        .ok_or(BootError::Missing { key: "BLOB_ROOT" })?;
    let blobs = Arc::new(
        FilesystemBlobStore::open(&root)
            .await
            .map_err(|error| BootError::BlobRoot {
                root: root.display().to_string(),
                detail: error.to_string(),
            })?
            .keeping_free(config.blob_reserve),
    );
    if let Err(error) = crate::blob::BlobStore::admits_writes(blobs.as_ref()).await {
        tracing::warn!(%error, root = %root.display(), "the blob root takes no new uploads");
    }
    let faults = blobs.faults();
    // The owner ledger lives under the blob root, beside the blobs it accounts for, on both
    // backends: it is what makes the index rebuildable, so a deployment without it would be one
    // whose backup of `BLOB_ROOT` is not enough. Refused like the blob root itself.
    let ledger = Arc::new(
        FilesystemLedger::open(&root)
            .await
            .map_err(|error| BootError::BlobRoot {
                root: root.display().to_string(),
                detail: error.to_string(),
            })?
            .sharing(faults),
    );
    let quota_limits = config.quota_limits;
    let pulled_budget =
        PeerCachingBudget::of_hard_limit(quota_limits.hard_limit, config.peer_budget_percent);
    tracing::debug!(
        percent = config.peer_budget_percent,
        bytes = pulled_budget.limit(),
        "the per-peer caching budget on pulled albums"
    );
    let rejected_bounds = config.rejected_hash_bounds;
    tracing::debug!(
        capacity = rejected_bounds.capacity(),
        ttl_hours = rejected_bounds.ttl().as_hours(),
        "the bounds of the federation rejected-hash table"
    );
    Ok(Base {
        root,
        clock,
        blobs,
        ledger,
        quota_limits,
        pulled_budget,
        rejected_bounds,
    })
}

/// The five account ports, which every adapter family implements on one object.
///
/// One object is the point (#460): the federated accounts are rows of the same table as the
/// password accounts, so the OIDC `409` and the federated profile are answered from the rows the
/// password ports read. Built from one `Arc`, the five cannot be wired to two stores.
#[derive(Debug, Clone)]
struct AccountPorts {
    accounts: Arc<dyn AccountDirectory>,
    registry: Arc<dyn AccountRegistry>,
    profiles: Arc<dyn AccountProfiles>,
    passwords: Arc<dyn PasswordChange>,
    federated: Arc<dyn FederatedAccounts>,
}

impl AccountPorts {
    /// All five, out of one store.
    fn of<A>(store: Arc<A>) -> Self
    where
        A: AccountDirectory
            + AccountRegistry
            + AccountProfiles
            + PasswordChange
            + FederatedAccounts
            + 'static,
    {
        Self {
            accounts: store.clone(),
            registry: store.clone(),
            profiles: store.clone(),
            passwords: store.clone(),
            federated: store,
        }
    }
}

/// The stores the operator's account acts write, beyond [`Stores`].
#[derive(Debug)]
struct AccountStores {
    links: Arc<dyn AccountLinks>,
    sessions: Arc<dyn AuthStateStore>,
    second_factors: Arc<dyn SecondFactorRemoval>,
}

impl AccountStores {
    /// Over the pool alone: a maintenance host holds neither a password verifier nor the
    /// account key.
    fn durable(connection: &DatabaseConnection, state: &PostgresStores) -> Self {
        Self {
            links: Arc::new(PostgresAccountLinks::new(connection.clone())),
            sessions: state.auth(),
            second_factors: Arc::new(PostgresSecondFactorRemoval::new(connection.clone())),
        }
    }

    /// Empty ones, for a command run over the development profile.
    fn in_memory(config: &Config, clock: &Arc<dyn Clock>) -> Result<Self, BootError> {
        Ok(Self {
            links: in_memory_accounts()?,
            sessions: Arc::new(InMemoryAuthState::new(clock.clone(), config.session_ttl)),
            second_factors: Arc::new(InMemoryTotp::new()),
        })
    }
}

/// Every application port beyond [`Stores`], chosen by one backend arm.
///
/// The two arms differ **only** in what they put here; [`compose`] builds the seventeen module
/// contexts out of it identically. That is what makes "the durable profile serves the same
/// application as the memory profile" a property of one function rather than of two copies.
#[derive(Debug)]
struct Ports {
    accounts: AccountPorts,
    account_ids: Arc<dyn AccountIds>,
    account_stores: AccountStores,
    sessions: Arc<dyn AuthStateStore>,
    challenges: Arc<dyn ChallengeStore>,
    cohorts: Arc<dyn CohortStore>,
    totp: Arc<dyn TotpStore>,
    albums: Arc<dyn AlbumStore>,
    members: Arc<dyn MembershipStore>,
    directories: Arc<dyn DeviceDirectoryStore>,
    receipts: Arc<dyn ReceiptLog>,
    escrow: Arc<dyn EscrowStore>,
    hand_offs: Arc<dyn HandOffStore>,
    enrollments: Arc<dyn EnrollmentStore>,
    channels: Arc<dyn ChannelStore>,
    counters: Arc<dyn CounterStore>,
    /// The egress pull worker's schedule, leases and circuits: expiring state on the durable
    /// pool (#964). Built on both arms whether or not the deployment federates, and read only
    /// when it does.
    pull_jobs: Arc<dyn PullJobs>,
    /// The pending OIDC ceremonies. Built on both arms whether or not `OIDC_ISSUER` is set, and
    /// read only when it is.
    oidc_authorizations: Arc<dyn OidcAuthorizationStore>,
    /// The pending OIDC device authorizations (issue #635), on the same terms.
    oidc_devices: Arc<dyn OidcDeviceStore>,
    /// What must hold for the server to be ready, beyond the blob root both arms have.
    readiness: Vec<Arc<dyn ReadinessCheck>>,
}

/// The credential verifier, built once.
///
/// Building it costs an Argon2id hash (the timing-equalized miss's decoy), and that is a startup
/// cost rather than a per-request one.
fn credentials() -> Result<Credentials, BootError> {
    Credentials::new().map_err(|error| BootError::Credentials {
        detail: error.to_string(),
    })
}

/// The development profile's accounts.
fn in_memory_accounts() -> Result<Arc<InMemoryAccounts>, BootError> {
    Ok(Arc::new(InMemoryAccounts::new(credentials()?)))
}

/// The development profile's ports: every deterministic in-crate adapter.
///
/// `receipts` is the log the in-memory index appends to, so the receipt route reads what
/// finalization wrote; `facts` are the stores it decides a write's authority on, so what the
/// routes write is what it reads.
fn memory_ports(
    config: &Config,
    clock: &Arc<dyn Clock>,
    receipts: Arc<InMemoryReceipts>,
    facts: InMemoryFacts,
) -> Result<Ports, BootError> {
    let accounts = in_memory_accounts()?;
    let sessions = Arc::new(
        InMemoryAuthState::new(clock.clone(), config.session_ttl)
            .with_hard_cap(config.session_hard_cap),
    );
    let totp = Arc::new(InMemoryTotp::new());
    let escrow = Arc::new(InMemoryEscrow::new());
    Ok(Ports {
        accounts: AccountPorts::of(accounts.clone()),
        account_ids: Arc::new(InMemoryAccountIds::new(InMemoryAccountStores {
            accounts: accounts.clone(),
            sessions: sessions.clone(),
            totp: totp.clone(),
            directories: facts.directories.clone(),
            escrows: escrow.clone(),
        })),
        account_stores: AccountStores {
            links: accounts,
            sessions: sessions.clone(),
            second_factors: totp.clone(),
        },
        sessions,
        challenges: Arc::new(InMemoryChallenges::with_default_ttl(clock.clone())),
        cohorts: Arc::new(InMemoryCohorts::new()),
        totp,
        albums: facts.albums,
        members: facts.members,
        directories: facts.directories,
        receipts,
        escrow,
        hand_offs: Arc::new(InMemoryHandOffs::default()),
        enrollments: Arc::new(InMemoryEnrollments::with_default_ttl(clock.clone())),
        channels: Arc::new(InMemoryChannels::with_default_ttl(clock.clone())),
        counters: Arc::new(InMemoryCounters::new()),
        pull_jobs: Arc::new(InMemoryPullJobs::new()),
        oidc_authorizations: Arc::new(InMemoryOidcAuthorizations::with_default_ttl(clock.clone())),
        oidc_devices: Arc::new(InMemoryOidcDevices::with_default_ttl(clock.clone())),
        readiness: Vec::new(),
    })
}

/// The durable profile's ports, every one on the Postgres pool (ADR-0015).
///
/// The one exception is the per-chunk throughput budgets, which [`SplitCounters`] counts in this
/// process; every other counter, the replay nonces among them, is the shared Postgres count.
fn durable_ports(
    clock: &Arc<dyn Clock>,
    connection: &DatabaseConnection,
    state: &PostgresStores,
    account_key: Arc<AccountKey>,
) -> Result<Ports, BootError> {
    let db = || connection.clone();
    Ok(Ports {
        accounts: AccountPorts::of(Arc::new(PostgresAccounts::new(
            db(),
            credentials()?,
            clock.clone(),
        ))),
        account_ids: Arc::new(PostgresAccountIds::new(db(), account_key.clone())),
        account_stores: AccountStores::durable(connection, state),
        sessions: state.auth(),
        challenges: state.challenges(),
        cohorts: Arc::new(PostgresCohorts::new(db())),
        totp: Arc::new(PostgresTotp::new(db(), account_key)),
        albums: Arc::new(PostgresAlbums::new(db())),
        members: Arc::new(PostgresMembership::new(db())),
        directories: Arc::new(PostgresDeviceDirectory::new(db())),
        receipts: Arc::new(PostgresReceipts::new(db())),
        escrow: Arc::new(PostgresEscrow::new(db())),
        hand_offs: Arc::new(PostgresHandOffs::new(db())),
        enrollments: state.enrollments(),
        channels: state.channels(),
        counters: Arc::new(SplitCounters::new(
            Arc::new(InMemoryCounters::new()),
            Arc::new(PostgresCounters::new(db())),
        )),
        pull_jobs: Arc::new(PostgresPullJobs::new(db())),
        oidc_authorizations: state.oidc_authorizations(),
        oidc_devices: state.oidc_devices(),
        readiness: vec![Arc::new(DatabaseReady::new(db()))],
    })
}

/// Build the application out of `stores` and `ports`, whichever arm chose them.
///
/// `adapters` names the family for the one log line an operator reads at boot.
#[allow(
    clippy::too_many_lines,
    reason = "seventeen module contexts, named once each; splitting it would hide the shape"
)]
fn compose(
    config: &Config,
    stores: Stores,
    ports: Ports,
    adapters: &'static str,
) -> Result<Assembled, BootError> {
    let der = config.signing_key_der.as_ref().ok_or(BootError::Missing {
        key: "JWT_ED25519_DER",
    })?;
    let cursor_key = config.sync_cursor_mac_key.ok_or(BootError::Missing {
        key: "SYNC_CURSOR_MAC_KEY",
    })?;
    let seed = config.attestation_key_seed.ok_or(BootError::Missing {
        key: "ATTESTATION_KEY_SEED",
    })?;

    // Cloned rather than moved: `stores` is handed to `Stores::maintenance` at the end, so the
    // application and the two operator workers are built over the *same* stores. Every clone
    // here is an `Arc` refcount bump.
    let root = stores.root.clone();
    let ledger = stores.ledger.clone();
    let clock = stores.clock.clone();
    // A write of the application takes an address from the collector before it names it (#1367).
    let blobs: Arc<dyn crate::blob::BlobStore> = Arc::new(ClaimedBlobs::new(
        stores.blobs.clone(),
        stores.marks.clone(),
    ));
    let index = stores.index.clone();
    let uploads = stores.uploads.clone();
    let marks = stores.marks.clone();
    let quotas = stores.quotas.clone();
    // One context, so the upload module restores a reservation under the same limits the quota module charges.
    let quota = QuotaContext::new(quotas.clone(), clock.clone(), stores.quota_limits);
    let shares = stores.shares.clone();
    let drops = stores.drops.clone();
    let issued = stores.capabilities.clone();
    let peers = stores.peers.clone();
    let subscriptions = stores.subscriptions.clone();
    let pulled_reads = stores.reads.clone();
    let moderation = stores.moderation.clone();
    let activity = stores.activity.clone();

    // The signer is built from the private key alone and derives its own public half, which is
    // what lets `ServerInfo` below publish the key tokens actually verify under rather than one
    // an operator pasted beside it.
    let tokens = Arc::new(
        SessionTokens::from_pkcs8(der.expose(), clock.clone()).map_err(|error| {
            BootError::SigningKey {
                detail: error.detail,
            }
        })?,
    );

    let Ports {
        accounts,
        account_ids,
        sessions,
        challenges,
        cohorts,
        totp,
        albums,
        members,
        directories,
        receipts,
        escrow,
        hand_offs,
        enrollments,
        channels,
        counters,
        pull_jobs,
        oidc_authorizations,
        oidc_devices,
        mut readiness,
        account_stores,
    } = ports;
    readiness.push(Arc::new(BlobRootReady::new(root.clone())));
    // One context for the request budgets and the pull worker's per-peer budgets: one store.
    let counters = CounterContext::new(counters, clock.clone());
    // The window the operator configured, not the crate default: this policy is what the
    // handshake enforces and what every response advertises (`negotiation`), and the discovery
    // record below publishes the same two values. One window, three readers — and the pull
    // worker, which re-applies this server's own write rules to what it pulls.
    let policy = UploadPolicy::default()
        .with_protocol_window(config.protocol_min.clone(), config.protocol_max.clone())
        .with_min_client_build(config.min_client_build.clone())
        // The chunk-body read pace (#717, #1041), fixed for the life of the process.
        .with_chunk_pace(Arc::new(config.chunk_pace));
    let (pull_worker, hint_sender) = if config.federation_endpoint().is_some() {
        let (worker, hints) = pull_worker(
            config,
            der.expose(),
            PullCollaborators {
                jobs: pull_jobs,
                subscriptions: subscriptions.clone(),
                peers: peers.clone(),
                pulled: stores.pulled.clone(),
                rejected: stores.rejected.clone(),
                counters: counters.clone(),
                clock: clock.clone(),
                policy: policy.clone(),
                capabilities: issued.clone(),
                albums: albums.clone(),
                index: index.clone(),
            },
        )?;
        (Some(Arc::new(worker)), Some(Arc::new(hints)))
    } else {
        tracing::debug!("this deployment does not federate; no pull worker is assembled");
        (None, None)
    };
    // The production write authority, not a permissive double: it reads the
    // album's own pin and the account's published device directory, so invariants 6 and 7 mean
    // what they say even in the development profile.
    let authority = Arc::new(ProvisionedAuthority::new(
        albums.clone(),
        directories.clone(),
        members.clone(),
        clock.clone(),
    ));
    // Distinct from the token signer, as the design requires: a receipt that verified under the
    // operational key would let anything holding that key manufacture custody evidence.
    //
    // Which is why a durable deployment has to **supply** `ATTESTATION_KEY_SEED` rather than
    // have it derived (`config`, the key-material section). A different HKDF `info` over the
    // same input is not a separation at all — anyone holding `JWT_ED25519_DER` recomputes it —
    // and it read as one, which is worse than no comment. The derivation survives only under
    // `Backends::Memory`, where the server is a development act whose state is discarded.
    let attestation_key = Arc::new(LocalAttestationKey::new(
        config.server_domain.clone(),
        capsule_core::crypto::keys::HybridSigningKey::from_seed64(&seed),
    ));

    // The capability codec signs with the **same** key: a peer verifies a capability against
    // the key `server-info` publishes, and that key is read out of the session signer. Built
    // from the same bytes rather than handed the signer, so the two stay one key by
    // construction; `tests::the_capability_codec_signs_under_the_published_key` asserts it.
    let capabilities = Arc::new(
        CapabilityCodec::from_pkcs8(der.expose(), config.server_domain.clone(), clock.clone())
            .map_err(|error| BootError::SigningKey {
                detail: error.detail,
            })?,
    );

    let mut server_info = ServerInfo::new(
        config.server_domain.clone(),
        config.api_base_url.clone(),
        ProtocolWindow {
            min: config.protocol_min.clone(),
            max: config.protocol_max.clone(),
        },
        tokens.public_key().to_vec(),
    );
    if config.oidc.is_some() {
        // Endpoints only; the issuer and client id stay the server's.
        server_info = server_info.with_oidc();
    }
    // Configuration refuses the switch without an issuer, so a record that says "no passwords"
    // always also publishes where the identity provider is.
    if config.password_auth_disabled {
        tracing::info!("password sign-in is disabled; accounts sign in through the OIDC provider");
        server_info = server_info.without_passwords();
    }
    // Published only when the deployment federates (#509): a `FEDERATION_URL` without
    // `FEDERATION_ENABLED` is an endpoint nothing behind it would answer.
    if let Some(url) = config.federation_endpoint() {
        server_info = server_info.with_federation(url.to_owned());
    } else if config.federation_url.is_some() {
        tracing::warn!(
            "FEDERATION_URL is set but FEDERATION_ENABLED is not; this server does not federate \
             and publishes no federation endpoint"
        );
    }
    let server_info = Arc::new(server_info);
    // The same object as `issued`, seen through the port discovery publishes it under.
    let revocations: Arc<dyn RevocationList> = issued.clone();

    // The relying party, or the null object. Discovery is lazy: nothing here reaches the
    // provider, so an identity provider that is down does not stop a server from serving local
    // auth.
    let oidc = match &config.oidc {
        Some(oidc) => {
            let roots = match &oidc.ca_bundle {
                Some(path) => oidc_roots(path)?,
                None => Vec::new(),
            };
            let http = HttpIdentityProvider::http_client(&roots).map_err(|error| {
                BootError::OidcClient {
                    detail: error.to_string(),
                }
            })?;
            let provider: Arc<dyn IdentityProvider> = Arc::new(HttpIdentityProvider::new(
                OidcSettings {
                    issuer: oidc.issuer.clone(),
                    client_id: oidc.client_id.clone(),
                    client_secret: oidc.client_secret.clone(),
                    redirects: oidc.redirects.clone(),
                },
                http,
                clock.clone(),
            ));
            tracing::info!(issuer = %oidc.issuer, "the OIDC relying party is configured");
            OidcContext::new(OidcCollaborators {
                provider,
                authorizations: oidc_authorizations,
                devices: oidc_devices,
                accounts: accounts.federated.clone(),
                clock: clock.clone(),
            })
        }
        None => OidcContext::disabled(clock.clone()),
    };

    // One context for the application and the purge worker, so a purge signs under the key the
    // server's receipts name and appends to the ledgers the server's writes append to (#767).
    let attestation =
        AttestationContext::new(receipts.clone(), attestation_key, Timestamp::UNIX_EPOCH)
            .with_history(key_history(config)?.ok_or(BootError::Missing {
                key: "ATTESTATION_KEY_SEED",
            })?)
            // Every producer appends through the anchor, so each owner's head is recorded in the
            // index the rebuild and the scrub verify the ledger against (#757).
            .with_ledger(Arc::new(AnchoredLedger::new(ledger, index.clone())));

    let upload = UploadContext::new(
        uploads.clone(),
        blobs.clone(),
        index.clone(),
        authority.clone(),
        quota.clone(),
        drops.clone(),
        clock.clone(),
        policy,
    )
    .with_hand_offs(hand_offs);
    let app = App::new(Modules {
        auth: AuthContext::new(AuthCollaborators {
            sessions,
            accounts: accounts.accounts,
            registry: accounts.registry,
            account_ids,
            profiles: accounts.profiles,
            passwords: accounts.passwords,
            challenges,
            cohorts,
            tokens: tokens.clone(),
            account_key: account_key(config)?,
            clock: clock.clone(),
        })
        // The same switch the discovery record above publishes, read from the same field.
        .with_password_setting(Arc::new(config.password_auth_disabled)),
        totp: TotpContext::new(
            totp,
            // The issuer is what an authenticator app shows beside the code, so it is this
            // deployment's own name rather than a constant every deployment shares.
            Arc::new(TotpCodes::new(config.server_domain.clone())),
        ),
        oidc,
        upload: upload.clone(),
        sync: SyncContext::new(
            index.clone(),
            blobs.clone(),
            Arc::new(CursorCodec::new(&cursor_key)),
            albums.clone(),
            members.clone(),
        ),
        serve: ServeContext::new(
            index.clone(),
            blobs.clone(),
            marks.clone(),
            uploads.clone(),
            crate::serve::membership_reads(members.clone()),
            clock.clone(),
        ),
        verify: VerifyContext::new(index.clone(), blobs.clone(), marks.clone(), clock.clone()),
        directories: DeviceDirectoryContext::new(directories.clone(), clock.clone()),
        albums: AlbumContext::new(albums.clone(), clock.clone()),
        membership: MembershipContext::new(members, clock.clone()),
        quota,
        attestation: attestation.clone(),
        discovery: DiscoveryContext::new(server_info, revocations),
        escrow: EscrowContext::new(escrow, clock.clone()),
        federation: {
            let federation = FederationContext::new(FederationCollaborators {
                codec: capabilities,
                capabilities: issued,
                peers,
                subscriptions,
                pulled: pulled_reads,
                clock: clock.clone(),
                enabled: Arc::new(config.federation_endpoint().is_some()),
            });
            // A verified pull hint reaches the worker that runs the job it names, the same one
            // `spawn_pull_worker` starts. No worker, no receiver: the route answers the same.
            match &pull_worker {
                Some(worker) => federation.with_hints(worker.clone()),
                None => federation,
            }
        },
        enrollment: EnrollmentContext::new(enrollments, channels, clock.clone()),
        moderation: ModerationContext::new(moderation),
        share: ShareContext::new(shares, blobs.clone(), clock.clone())
            .with_served_budgets(config.share_served),
        drops: DropContext::new(drops, upload),
        counters,
        activity: ActivityContext::new(activity, clock.clone()),
        health: HealthContext::new(readiness),
    });

    tracing::info!(
        blob_root = %root.display(),
        server_id = %config.server_domain,
        protocol_min = %config.protocol_min,
        protocol_max = %config.protocol_max,
        federation = config.federation_endpoint().is_some(),
        adapters,
        "assembled a server"
    );

    Ok(Assembled {
        app,
        pull_worker,
        hint_sender,
        expiry: stores.expiry.clone(),
        // The same stores, so "upload it, then let the collector see it" is a property of the
        // server rather than of two disconnected assemblies.
        maintenance: stores.maintenance(
            config.grace_window,
            ledger_keys(config)?,
            Some(attestation),
            account_stores,
        ),
    })
}

#[cfg(test)]
pub(crate) mod tests;
