//! Which requests may spend the user's data now (design/networking-admission § Admission and
//! Priority).
//!
//! Every request has a [`RequestClass`]. [`Admission`] reads the class, the one
//! [`PathMonitor`] and the user's [`AdmissionPolicy`], and sends the request, holds it, asks the
//! user, or refuses it. It is applied twice:
//!
//! - **A batch** ([`Admission::admit`]) before its first request. Asking happens here only, once
//!   for the whole batch, so the question can name a count and a size. The [`Permit`] it returns
//!   covers the batch's requests on the path generation it was given for.
//! - **Each request**, by `Gate`, the outermost layer of the generated client's transport. A
//!   request whose class needs a permit it does not have never leaves the device. A bulk request
//!   in flight is dropped when the path stops allowing it.
//!
//! A flow names its admission and class with [`Permit::run`] or [`Admission::run`]. A request
//! outside any flow is judged by [`Admission::process`], with its operation's default class.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};

use capsule_library::import::UploadTier;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot};
use tracing::{debug, info, instrument};

use super::ConnectionClass;
use super::path::{Execution, Hold, PathGeneration, PathMonitor, PathSample, TransferPlan};
use crate::rest::{self, ops};
use crate::upload::queue::LaneWindows;

/// What a request is for, which decides what it may cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RequestClass {
    /// A person waits on it: sign-in, a feed page, a control operation.
    Interactive,
    /// The index tier of a transfer: a sealed record or a thumbnail that publishes an asset.
    Index,
    /// A thumbnail in or near view.
    Thumbnail,
    /// A preview in or near view.
    Preview,
    /// An original the user asked for.
    Original,
    /// Something the user may look at later.
    Prefetch,
    /// Checking or repairing many blobs against the server.
    Reconciliation,
    /// Sending previews and originals.
    Backup,
}

impl RequestClass {
    /// Every class, in the order a settings page lists them.
    pub const ALL: [Self; 8] = [
        Self::Interactive,
        Self::Index,
        Self::Thumbnail,
        Self::Preview,
        Self::Original,
        Self::Prefetch,
        Self::Reconciliation,
        Self::Backup,
    ];

    /// The class of sending a blob of `tier`.
    #[must_use]
    pub const fn of_tier(tier: UploadTier) -> Self {
        match tier {
            UploadTier::Index => Self::Index,
            UploadTier::Preview | UploadTier::Original => Self::Backup,
        }
    }

    /// Whether nobody is waiting on it, so it can wait for a better path.
    #[must_use]
    pub const fn is_bulk(self) -> bool {
        matches!(self, Self::Prefetch | Self::Reconciliation | Self::Backup)
    }

    /// The class's stable name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Index => "index",
            Self::Thumbnail => "thumbnail",
            Self::Preview => "preview",
            Self::Original => "original",
            Self::Prefetch => "prefetch",
            Self::Reconciliation => "reconciliation",
            Self::Backup => "backup",
        }
    }
}

/// A path that costs the user something. Only these two have a policy: an unmetered path allows
/// everything, and an adverse or missing one is not about money.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CostClass {
    /// The path is counted or billed.
    Metered,
    /// The system's data saver is on.
    DataSaver,
}

impl CostClass {
    /// Both, in the order a settings page lists them.
    pub const ALL: [Self; 2] = [Self::Metered, Self::DataSaver];

    /// The cost of a path of `class`, when it has one.
    #[must_use]
    pub const fn of(class: ConnectionClass) -> Option<Self> {
        match class {
            ConnectionClass::Metered => Some(Self::Metered),
            ConnectionClass::Constrained => Some(Self::DataSaver),
            ConnectionClass::Unmetered | ConnectionClass::Adverse | ConnectionClass::Offline => {
                None
            }
        }
    }
}

/// What the user lets a class do on a path that costs something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Rule {
    /// Send it.
    Allow,
    /// Ask first.
    Ask,
    /// Hold bulk work, refuse the rest.
    Deny,
}

/// The rule for each class on each cost: the defaults, and what the user changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdmissionPolicy {
    changed: BTreeMap<(CostClass, RequestClass), Rule>,
}

impl AdmissionPolicy {
    /// The rule nobody changed: the table of design/networking-admission.
    #[must_use]
    pub const fn default_rule(cost: CostClass, class: RequestClass) -> Rule {
        match class {
            RequestClass::Interactive | RequestClass::Index | RequestClass::Thumbnail => {
                Rule::Allow
            }
            RequestClass::Preview => match cost {
                CostClass::Metered => Rule::Allow,
                CostClass::DataSaver => Rule::Deny,
            },
            RequestClass::Original => Rule::Ask,
            RequestClass::Prefetch | RequestClass::Reconciliation | RequestClass::Backup => {
                Rule::Deny
            }
        }
    }

    /// The rule for `class` on a path of `cost`.
    #[must_use]
    pub fn rule(&self, cost: CostClass, class: RequestClass) -> Rule {
        self.changed
            .get(&(cost, class))
            .copied()
            .unwrap_or(Self::default_rule(cost, class))
    }

    /// Change the rule for `class` on a path of `cost`. Setting the default forgets the change.
    pub fn set(&mut self, cost: CostClass, class: RequestClass, rule: Rule) {
        if rule == Self::default_rule(cost, class) {
            self.changed.remove(&(cost, class));
        } else {
            self.changed.insert((cost, class), rule);
        }
    }

    /// What the user changed, for a settings file.
    pub fn changes(&self) -> impl Iterator<Item = (CostClass, RequestClass, Rule)> + '_ {
        self.changed
            .iter()
            .map(|((cost, class), rule)| (*cost, *class, *rule))
    }
}

/// Why work is not running now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, thiserror::Error)]
#[serde(rename_all = "kebab-case")]
pub enum HeldReason {
    /// No path.
    #[error("the device is offline")]
    Offline,
    /// The path costs money or the data saver is on, and the policy does not allow this.
    #[error("this connection is metered or saving data")]
    Cost,
    /// The path costs money, and the user has not been asked or said not now.
    #[error("spending data on this connection needs your approval")]
    NeedsApproval,
    /// The link keeps failing.
    #[error("this connection keeps failing")]
    Adverse,
    /// Low power, heat, or a background task about to end.
    #[error("the device is short of power, too warm, or about to suspend the app")]
    Device,
}

/// What admission decided for one class on the current path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Send it.
    Send,
    /// Keep it and try again when the path changes.
    Hold(HeldReason),
    /// Ask the user.
    Ask,
    /// The user said never, for something nobody else can start.
    Refuse,
}

/// What a decision reads.
#[derive(Debug, Clone, Copy)]
struct Situation {
    class: ConnectionClass,
    hold: Option<Hold>,
    background: bool,
    /// The user forced a sync on this path.
    forced: bool,
}

/// Decide for `class`. Pure.
fn decide(class: RequestClass, now: Situation, policy: &AdmissionPolicy) -> Decision {
    if now.class == ConnectionClass::Offline {
        return Decision::Hold(HeldReason::Offline);
    }
    if class.is_bulk() && now.hold.is_some_and(|hold| !hold.yields_to_force_sync()) {
        return Decision::Hold(HeldReason::Device);
    }
    if class.is_bulk() && now.forced {
        return Decision::Send;
    }
    if now.class == ConnectionClass::Adverse {
        return if class.is_bulk() {
            Decision::Hold(HeldReason::Adverse)
        } else {
            Decision::Send
        };
    }
    let Some(cost) = CostClass::of(now.class) else {
        return Decision::Send;
    };
    match policy.rule(cost, class) {
        Rule::Allow => Decision::Send,
        Rule::Ask if now.background => Decision::Hold(HeldReason::NeedsApproval),
        Rule::Ask => Decision::Ask,
        Rule::Deny if class.is_bulk() => Decision::Hold(HeldReason::Cost),
        Rule::Deny => Decision::Refuse,
    }
}

// ─── Operations ──────────────────────────────────────────────────────────────

/// Operations a person waits on, or that carry one small record.
const INTERACTIVE: &[ops::Operation] = &[
    ops::REGISTER_USER,
    ops::LOGIN_USER,
    ops::REVOKE_ALL_CHALLENGE,
    ops::REVOKE_ALL,
    ops::REAUTHENTICATE,
    ops::REVOKE_SESSION,
    ops::REVOKE_ACCOUNT,
    ops::ACCOUNT_REVOCATION,
    ops::CHANGE_ACCOUNT_ID,
    ops::PUBLISH_DEVICE_DIRECTORY,
    ops::FETCH_ESCROW,
    ops::STORE_ESCROW,
    ops::ESCROW_STATUS,
    ops::STORE_ALBUM_KEYS,
    ops::GET_PROFILE,
    ops::UPDATE_PROFILE,
    ops::CHANGE_PASSWORD,
    ops::TOTP_ENROLL,
    ops::TOTP_VERIFY_ENROLLMENT,
    ops::TOTP_DISABLE,
    ops::TOTP_VERIFY_LOGIN,
    ops::BEGIN_OIDC_LOGIN,
    ops::BEGIN_OIDC_REAUTHENTICATION,
    ops::COMPLETE_OIDC_LOGIN,
    ops::BEGIN_OIDC_DEVICE_LOGIN,
    ops::POLL_OIDC_DEVICE_LOGIN,
    ops::ISSUE_ENROLLMENT_CODE,
    ops::REDEEM_ENROLLMENT_CODE,
    ops::DRAIN_ENROLLMENT_CHANNEL,
    ops::RELAY_ENROLLMENT_PAYLOAD,
    ops::CLOSE_ENROLLMENT_CHANNEL,
    ops::PROVISION_ALBUM,
    ops::GET_DEFAULT_ALBUM,
    ops::SET_DEFAULT_ALBUM,
    ops::ALBUM_UPGRADE_PHASE,
    ops::BEGIN_ALBUM_UPGRADE,
    ops::ABORT_ALBUM_UPGRADE,
    ops::PUBLISH_ALBUM_ROSTER,
    ops::CANCEL_UPLOAD,
    ops::REGISTER_HAND_OFF,
    ops::START_HAND_OFF,
    ops::WITHDRAW_HAND_OFF,
    ops::READ_HAND_OFF,
    ops::REVOKE_SHARE,
    ops::LIST_UPLOAD_LINKS,
    ops::PROVISION_LINK,
    ops::REVOKE_LINK,
    ops::ADOPT_DROP,
    ops::DISCARD_DROP,
    ops::ALBUM_LIFECYCLE_OP,
    ops::ISSUE_SHARE,
    ops::ISSUE_CAPABILITY,
    ops::REVOKE_CAPABILITY,
    ops::REFRESH_CAPABILITY,
    ops::SUBMIT_FEDERATED_REPORT,
    ops::SUBMIT_PULL_HINT,
    ops::LIST_SUBSCRIPTIONS,
    ops::SUBSCRIBE_ALBUM,
    ops::UNSUBSCRIBE_ALBUM,
    ops::GET_PULLED_ASSET_METADATA,
    ops::LIST_PULLED_ASSETS,
    ops::FETCH_DEVICE_DIRECTORY,
    ops::GET_QUOTA,
    ops::MODERATION_RECORD,
    ops::LIST_BLOCKS,
    ops::BLOCK_ACCOUNT,
    ops::UNBLOCK_ACCOUNT,
    ops::GET_UPLOAD_RECEIPT,
    ops::LIST_INBOX,
    ops::LIST_ALBUM_KEYS,
    ops::LIST_ACTIVITY,
    ops::LIST_DEVICES,
    ops::LIST_UPLOAD_SESSIONS,
    ops::SYNC_FEED,
    ops::GET_ASSET_RECEIPTS,
    ops::LIVEZ,
    ops::READYZ,
    ops::GET_VERSION,
    ops::ATTESTATION_KEYS,
    ops::SERVER_INFO,
    ops::DEPRECATION_ANNOUNCEMENTS,
    ops::REVOKED_JTI,
    ops::SHARE_METADATA,
    ops::SHARE_WRAPPED_SECRET,
    ops::DROP_STATUS,
    ops::REFRESH_TOKEN,
    ops::LOGOUT,
];

/// Operations that compare or repair what the server holds, many blobs at a time.
const RECONCILIATION: &[ops::Operation] = &[ops::VERIFY_STORAGE, ops::REANNOUNCE_MANIFESTS];

/// Operations that send blob bytes: the index tier raises its own.
const BACKUP: &[ops::Operation] = &[
    ops::CREATE_UPLOAD,
    ops::HEAD_UPLOAD,
    ops::APPEND_CHUNK,
    ops::CREATE_DROP,
    ops::APPEND_DROP_CHUNK,
];

/// Operations that bring blob bytes: what the user is looking at raises its own.
const PREFETCH: &[ops::Operation] = &[
    ops::GET_BLOB,
    ops::GET_BLOB_CHUNK_HASHES,
    ops::SHARE_BLOB,
    ops::GET_DROP_CONTENT,
];

/// The class of `operation` when its caller names none: the most restrictive it serves.
fn default_class(operation: &ops::Operation) -> Option<RequestClass> {
    [
        (INTERACTIVE, RequestClass::Interactive),
        (RECONCILIATION, RequestClass::Reconciliation),
        (BACKUP, RequestClass::Backup),
        (PREFETCH, RequestClass::Prefetch),
    ]
    .into_iter()
    .find_map(|(operations, class)| operations.contains(operation).then_some(class))
}

/// The class a request is judged by, given the one its caller `named`. A request a person waits
/// on, or that keeps the session alive, is its own class inside any transfer: a token refresh
/// dropped with the backup that needed it would lose the login.
fn class_of(operation: Option<&ops::Operation>, named: Option<RequestClass>) -> RequestClass {
    match (operation.and_then(default_class), named) {
        (Some(RequestClass::Interactive), _) => RequestClass::Interactive,
        (_, Some(named)) => named,
        // An operation nobody classed is held to the strictest class; a test finds it first.
        (default, None) => default.unwrap_or(RequestClass::Prefetch),
    }
}

/// What names refused requests of one kind in the waiting list.
fn request_key(class: RequestClass, operation: Option<&ops::Operation>) -> String {
    let operation = operation.map_or("request", |operation| operation.id);
    format!("{}/{operation}", class.name())
}

// ─── Batches ─────────────────────────────────────────────────────────────────

/// One user action, or one unattended batch, about to transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    /// What names the work, so waiting work is listed once however often it is tried.
    pub key: String,
    /// What it is for.
    pub class: RequestClass,
    /// How many files.
    pub count: u64,
    /// About how many bytes.
    pub estimated_bytes: u64,
}

/// A question for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequired {
    /// Names the question to [`Admission::answer`].
    pub id: u64,
    /// The work it is about.
    pub batch: Batch,
    /// What the path costs.
    pub cost: CostClass,
}

/// The user's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// This batch, on this path.
    Once,
    /// This class, whenever the path costs this.
    Always,
    /// Keep it waiting.
    NotNow,
}

/// Work that is not running, shown as waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    /// The work.
    pub batch: Batch,
    /// Why it waits.
    pub reason: HeldReason,
}

/// Why a batch or a request did not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NotAdmitted {
    /// It waits: the same call succeeds once the path or the answer changes.
    #[error("waiting: {0}")]
    Held(HeldReason),
    /// The user's settings refuse this kind of work on this kind of path.
    #[error("your settings do not allow this on a metered or data-saving connection")]
    Refused,
}

/// Leave to run one batch, on one path.
#[derive(Debug, Clone)]
pub struct Permit {
    admission: Arc<Admission>,
    class: RequestClass,
    generation: PathGeneration,
}

impl Permit {
    /// Run `work` with this permit: every request it sends is of the batch's class.
    pub async fn run<F: Future>(&self, work: F) -> F::Output {
        SCOPE
            .scope(
                Scope {
                    admission: Arc::clone(&self.admission),
                    class: Some(self.class),
                    consent: Some(self.generation),
                },
                work,
            )
            .await
    }
}

/// What the current task's requests are for.
#[derive(Debug, Clone)]
struct Scope {
    admission: Arc<Admission>,
    class: Option<RequestClass>,
    consent: Option<PathGeneration>,
}

tokio::task_local! {
    static SCOPE: Scope;
}

/// `work`, as `class`, under whichever admission already applies to it. A caller that knows
/// what a transfer is for says so here.
pub async fn as_class<F: Future>(class: RequestClass, work: F) -> F::Output {
    let mut scope = current_scope();
    scope.class = Some(class);
    SCOPE.scope(scope, work).await
}

fn current_scope() -> Scope {
    SCOPE.try_with(Clone::clone).unwrap_or_else(|_| Scope {
        admission: Arc::clone(Admission::process()),
        class: None,
        consent: None,
    })
}

#[derive(Debug, Default)]
struct State {
    policy: AdmissionPolicy,
    waiting: BTreeMap<String, Waiting>,
    forced: Option<PathGeneration>,
    open: Option<(ApprovalRequired, oneshot::Sender<Answer>)>,
}

/// The policy, the questions and the waiting work of one session, over its one path.
#[derive(Debug)]
pub struct Admission {
    path: Arc<PathMonitor>,
    state: Mutex<State>,
    questions: broadcast::Sender<ApprovalRequired>,
    /// Held while a question is open, so questions queue instead of stacking.
    asking: tokio::sync::Mutex<()>,
    next_question: AtomicU64,
}

/// The questions a slow listener may fall behind by. One is open at a time, so this is ample.
const QUESTION_BACKLOG: usize = 16;

impl Admission {
    /// Admission over `path` under `policy`.
    #[must_use]
    pub fn new(path: Arc<PathMonitor>, policy: AdmissionPolicy) -> Arc<Self> {
        Arc::new(Self {
            path,
            state: Mutex::new(State {
                policy,
                ..State::default()
            }),
            questions: broadcast::Sender::new(QUESTION_BACKLOG),
            asking: tokio::sync::Mutex::new(()),
            next_question: AtomicU64::new(1),
        })
    }

    /// The admission of requests outside any session flow: a desktop process, which may report
    /// an unmetered path without a signal from the system. The command line reports its flags
    /// here.
    #[must_use]
    pub fn process() -> &'static Arc<Self> {
        static PROCESS: OnceLock<Arc<Admission>> = OnceLock::new();
        PROCESS.get_or_init(|| {
            Self::new(
                Arc::new(PathMonitor::new(
                    PathSample::desktop(),
                    LaneWindows::default(),
                )),
                AdmissionPolicy::default(),
            )
        })
    }

    /// The path decisions are made on.
    #[must_use]
    pub fn path(&self) -> &Arc<PathMonitor> {
        &self.path
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock left plain values behind; they stay usable.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The policy now.
    #[must_use]
    pub fn policy(&self) -> AdmissionPolicy {
        self.state().policy.clone()
    }

    /// Replace the policy, as a settings page or a start-up does.
    pub fn set_policy(&self, policy: AdmissionPolicy) {
        self.state().policy = policy;
    }

    /// Whether anybody would see a question.
    #[must_use]
    pub fn is_listening(&self) -> bool {
        self.questions.receiver_count() > 0
    }

    /// The questions raised from now on.
    #[must_use]
    pub fn questions(&self) -> broadcast::Receiver<ApprovalRequired> {
        self.questions.subscribe()
    }

    /// The work that is not running, by key.
    #[must_use]
    pub fn waiting(&self) -> Vec<Waiting> {
        self.state().waiting.values().cloned().collect()
    }

    /// Let every bulk class run on the current path, whatever it costs.
    #[instrument(level = "info", skip(self))]
    pub fn force_sync(&self) {
        let generation = self.path.plan().generation;
        self.state().forced = Some(generation);
        info!(
            generation = generation.0,
            "admission: the user forced a sync"
        );
    }

    /// What happens to a request of `class` now, before any consent for a batch.
    #[must_use]
    pub fn decide(&self, class: RequestClass) -> Decision {
        self.decide_on(class).0
    }

    fn decide_on(&self, class: RequestClass) -> (Decision, TransferPlan) {
        let snapshot = self.path.snapshot();
        let plan = self.path.plan();
        let state = self.state();
        let decision = decide(
            class,
            Situation {
                class: plan.class,
                hold: plan.hold,
                background: matches!(snapshot.sample.execution, Execution::Background { .. }),
                forced: state.forced == Some(plan.generation),
            },
            &state.policy,
        );
        (decision, plan)
    }

    /// The plan a backup runs under now: the path's, with the hold on what it costs or how it
    /// behaves lifted where the user's rule allows a backup or a sync was forced
    /// ([`force_sync`](Self::force_sync)). A push reads this one, never the path's own.
    #[must_use]
    pub fn plan(&self) -> TransferPlan {
        match self.decide_on(RequestClass::Backup) {
            (Decision::Send, plan) => plan.consented(),
            (_, plan) => plan,
        }
    }

    /// List a request that did not leave, or was stopped, as waiting. It names no batch, so it is
    /// listed by its class and operation until such a request is sent.
    fn note_refusal(
        &self,
        class: RequestClass,
        operation: Option<&ops::Operation>,
        refusal: NotAdmitted,
    ) {
        let key = request_key(class, operation);
        info!(
            operation = operation.map(|operation| operation.id),
            class = class.name(),
            %refusal,
            "admission: a request did not leave the device, or was stopped"
        );
        let reason = match refusal {
            NotAdmitted::Held(reason) => reason,
            NotAdmitted::Refused => HeldReason::Cost,
        };
        self.state()
            .waiting
            .entry(key.clone())
            .and_modify(|waiting| {
                waiting.batch.count += 1;
                waiting.reason = reason;
            })
            .or_insert(Waiting {
                batch: Batch {
                    key,
                    class,
                    count: 1,
                    estimated_bytes: 0,
                },
                reason,
            });
    }

    /// Ask to run `batch`, waiting for the user's answer when the policy says to ask and
    /// somebody listens.
    ///
    /// # Errors
    ///
    /// [`NotAdmitted::Held`] when it has to wait, in which case it is listed by
    /// [`waiting`](Self::waiting) until it is admitted or [`forget`](Self::forget)ed, and
    /// [`NotAdmitted::Refused`] when the user's settings refuse it.
    #[instrument(level = "debug", skip(self, batch), fields(class = batch.class.name(), count = batch.count, bytes = batch.estimated_bytes))]
    pub async fn admit(self: &Arc<Self>, batch: Batch) -> Result<Permit, NotAdmitted> {
        let (decision, plan) = self.decide_on(batch.class);
        let decision = if decision == Decision::Ask {
            // One question at a time; what is asked is judged again when its turn comes.
            let _turn = self.asking.lock().await;
            match self.decide_on(batch.class) {
                (Decision::Ask, asked_on) => {
                    return self.ask(batch, asked_on.generation, asked_on.class).await;
                }
                (decision, plan) => {
                    return self.settle(batch, decision, plan.generation);
                }
            }
        } else {
            decision
        };
        self.settle(batch, decision, plan.generation)
    }

    fn settle(
        self: &Arc<Self>,
        batch: Batch,
        decision: Decision,
        generation: PathGeneration,
    ) -> Result<Permit, NotAdmitted> {
        match decision {
            Decision::Send => {
                self.state().waiting.remove(&batch.key);
                debug!(generation = generation.0, "admission: sent");
                Ok(Permit {
                    admission: Arc::clone(self),
                    class: batch.class,
                    generation,
                })
            }
            Decision::Hold(reason) => Err(self.hold(batch, reason)),
            Decision::Ask => Err(self.hold(batch, HeldReason::NeedsApproval)),
            Decision::Refuse => {
                self.state().waiting.remove(&batch.key);
                info!("admission: refused by the user's settings");
                Err(NotAdmitted::Refused)
            }
        }
    }

    fn hold(&self, batch: Batch, reason: HeldReason) -> NotAdmitted {
        info!(
            class = batch.class.name(),
            count = batch.count,
            bytes = batch.estimated_bytes,
            ?reason,
            "admission: held"
        );
        self.state()
            .waiting
            .insert(batch.key.clone(), Waiting { batch, reason });
        NotAdmitted::Held(reason)
    }

    async fn ask(
        self: &Arc<Self>,
        batch: Batch,
        generation: PathGeneration,
        class: ConnectionClass,
    ) -> Result<Permit, NotAdmitted> {
        let Some(cost) = CostClass::of(class) else {
            return self.settle(batch, Decision::Send, generation);
        };
        let question = ApprovalRequired {
            id: self.next_question.fetch_add(1, Ordering::Relaxed),
            batch: batch.clone(),
            cost,
        };
        let (answer, answered) = oneshot::channel();
        self.state().open = Some((question.clone(), answer));
        // Closed however this ends, so an abandoned question cannot be answered later.
        let close = CloseQuestion {
            admission: self,
            id: question.id,
        };
        if self.questions.send(question.clone()).is_err() {
            drop(close);
            return Err(self.hold(batch, HeldReason::NeedsApproval));
        }
        info!(id = question.id, "admission: asked the user");
        let mut plans = self.path.subscribe();
        let answer = tokio::select! {
            answer = answered => answer.unwrap_or(Answer::NotNow),
            // The question named a path that is gone, so an answer to it would mean nothing.
            _ = plans.wait_for(|plan| plan.generation != generation) => Answer::NotNow,
        };
        drop(close);
        info!(id = question.id, ?answer, "admission: answered");
        match answer {
            Answer::NotNow => Err(self.hold(batch, HeldReason::NeedsApproval)),
            Answer::Once => self.settle(batch, Decision::Send, generation),
            Answer::Always => {
                self.state().policy.set(cost, batch.class, Rule::Allow);
                self.settle(batch, Decision::Send, generation)
            }
        }
    }

    /// Answer the open question `id`. `false` when it is no longer open: the path changed, the
    /// work was given up, or it was answered already.
    pub fn answer(&self, id: u64, answer: Answer) -> bool {
        let mut state = self.state();
        if state.open.as_ref().is_none_or(|(open, _)| open.id != id) {
            return false;
        }
        let sender = state.open.take().map(|(_, sender)| sender);
        drop(state);
        sender.is_some_and(|sender| sender.send(answer).is_ok())
    }

    /// Stop listing the work `key` names: its reason is gone.
    pub fn forget(&self, key: &str) {
        self.state().waiting.remove(key);
    }

    /// Run `work` under this admission, each request as its operation's default class unless
    /// [`as_class`] says otherwise.
    pub async fn run<F: Future>(self: &Arc<Self>, work: F) -> F::Output {
        SCOPE
            .scope(
                Scope {
                    admission: Arc::clone(self),
                    class: None,
                    consent: None,
                },
                work,
            )
            .await
    }

    /// Whether a request may be on the wire now.
    fn screen(
        &self,
        class: RequestClass,
        consent: Option<PathGeneration>,
    ) -> Result<(), NotAdmitted> {
        let (decision, plan) = self.decide_on(class);
        match decision {
            Decision::Send => Ok(()),
            // The batch was judged as a whole and this is one of its requests.
            Decision::Ask if consent == Some(plan.generation) => Ok(()),
            Decision::Ask => Err(NotAdmitted::Held(HeldReason::NeedsApproval)),
            Decision::Hold(reason) => Err(NotAdmitted::Held(reason)),
            Decision::Refuse => Err(NotAdmitted::Refused),
        }
    }
}

/// Closes a question when its asker is done with it, answered or not.
struct CloseQuestion<'a> {
    admission: &'a Admission,
    id: u64,
}

impl Drop for CloseQuestion<'_> {
    fn drop(&mut self) {
        let mut state = self.admission.state();
        if state
            .open
            .as_ref()
            .is_some_and(|(open, _)| open.id == self.id)
        {
            state.open = None;
        }
    }
}

// ─── The transport layer ─────────────────────────────────────────────────────

/// The layer every request passes, outermost on the generated client's transport.
#[derive(Debug)]
pub(crate) struct Gate {
    inner: Arc<dyn rest::HttpBackend>,
}

impl Gate {
    pub(crate) fn over(inner: Arc<dyn rest::HttpBackend>) -> Self {
        Self { inner }
    }
}

/// The admission refusal in `error`'s causes, if that is why a request did not run.
#[must_use]
pub fn not_admitted(error: &(dyn std::error::Error + 'static)) -> Option<NotAdmitted> {
    std::iter::successors(Some(error), |error| error.source())
        .find_map(|error| error.downcast_ref::<NotAdmitted>().copied())
}

/// Resolves once a request of `class` may no longer be on the wire, having listed it as waiting.
async fn withdrawn(
    admission: &Admission,
    class: RequestClass,
    operation: Option<ops::Operation>,
    consent: Option<PathGeneration>,
) -> NotAdmitted {
    let mut plans = admission.path.subscribe();
    loop {
        if let Err(refusal) = admission.screen(class, consent) {
            admission.note_refusal(class, operation.as_ref(), refusal);
            return refusal;
        }
        if plans.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

impl rest::HttpBackend for Gate {
    fn execute(&self, request: http::Request<rest::HttpBody>) -> rest::ExecuteFuture<'_> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let operation = request.extensions().get::<ops::Operation>().copied();
            let scope = current_scope();
            let class = class_of(operation.as_ref(), scope.class);
            let Scope {
                admission, consent, ..
            } = scope;
            if let Err(refusal) = admission.screen(class, consent) {
                admission.note_refusal(class, operation.as_ref(), refusal);
                return Err(rest::TransportError::connection(refusal));
            }
            admission.forget(&request_key(class, operation.as_ref()));
            // What costs little is finished once started.
            if !class.is_bulk() && class != RequestClass::Original {
                return inner.execute(request).await;
            }
            let response = tokio::select! {
                response = inner.execute(request) => response?,
                refusal = withdrawn(&admission, class, operation, consent) => {
                    return Err(rest::TransportError::connection(refusal));
                }
            };
            Ok(response.map(|body| watched(body, admission, class, operation, consent)))
        })
    }
}

/// A body that ends with an error as soon as the path stops allowing it.
struct Watched {
    body: rest::HttpBody,
    /// The refusal to come; `None` once it has.
    withdrawn: Option<Pin<Box<dyn Future<Output = NotAdmitted> + Send + Sync>>>,
}

fn watched(
    body: rest::HttpBody,
    admission: Arc<Admission>,
    class: RequestClass,
    operation: Option<ops::Operation>,
    consent: Option<PathGeneration>,
) -> rest::HttpBody {
    rest::HttpBody::wrap(Watched {
        body,
        withdrawn: Some(Box::pin(async move {
            withdrawn(&admission, class, operation, consent).await
        })),
    })
}

impl http_body::Body for Watched {
    type Data = bytes::Bytes;
    type Error = rest::TransportError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let Some(withdrawn) = self.withdrawn.as_mut() else {
            return Poll::Ready(None);
        };
        if let Poll::Ready(refusal) = withdrawn.as_mut().poll(context) {
            info!(%refusal, "admission: a body was dropped");
            // The connection goes with the body, so nothing more is paid for.
            self.body = rest::HttpBody::empty();
            self.withdrawn = None;
            return Poll::Ready(Some(Err(rest::TransportError::interrupted(refusal))));
        }
        Pin::new(&mut self.body).poll_frame(context)
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests;
