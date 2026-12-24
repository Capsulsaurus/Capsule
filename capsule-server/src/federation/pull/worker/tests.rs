use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use jiff::SignedDuration;

use super::*;
use crate::counter::{Backoff, Budget, CounterStore, InMemoryCounters, budgets};
use crate::federation::conformance::peer_key;
use crate::federation::pull::{BACKOFF_FLOOR, InMemoryPullJobs, PULL_INTERVAL};
use crate::federation::{InMemoryPeers, PeerId};
use crate::store::memory::ManualClock;
use crate::store::{AlbumId, StoreError};

/// Jitter that always draws the top of its bound, so every interval is its ceiling.
#[derive(Debug)]
struct Highest;

impl Jitter for Highest {
    fn below(&self, bound: u64) -> u64 {
        bound.saturating_sub(1)
    }
}

/// Jitter that always draws zero, so a failed job is due again at once.
#[derive(Debug)]
struct Lowest;

impl Jitter for Lowest {
    fn below(&self, _bound: u64) -> u64 {
        0
    }
}

/// The in-memory counters, with the CPU budget's charges, or its reads once it has been charged,
/// failing on demand. Every other key passes through untouched.
#[derive(Debug, Default)]
struct Faulty {
    inner: InMemoryCounters,
    fail_cpu_charges: AtomicBool,
    fail_cpu_peeks_after_charge: AtomicBool,
    cpu_charged: AtomicBool,
}

impl Faulty {
    fn unavailable<'a>() -> StoreFuture<'a, Verdict> {
        Box::pin(async {
            Err(StoreError::Unavailable {
                store: "counter",
                detail: "a scripted outage".to_owned(),
            })
        })
    }
}

impl CounterStore for Faulty {
    fn charge<'a>(
        &'a self,
        key: &'a CounterKey,
        units: u32,
        budget: Budget,
        at: Timestamp,
    ) -> StoreFuture<'a, Verdict> {
        if matches!(key, CounterKey::PeerPullCpu(_)) {
            if self.fail_cpu_charges.load(Ordering::SeqCst) {
                return Self::unavailable();
            }
            self.cpu_charged.store(true, Ordering::SeqCst);
        }
        self.inner.charge(key, units, budget, at)
    }

    fn back_off<'a>(
        &'a self,
        key: &'a CounterKey,
        backoff: Backoff,
        at: Timestamp,
    ) -> StoreFuture<'a, Verdict> {
        self.inner.back_off(key, backoff, at)
    }

    fn peek<'a>(
        &'a self,
        key: &'a CounterKey,
        budget: Budget,
        at: Timestamp,
    ) -> StoreFuture<'a, Verdict> {
        if matches!(key, CounterKey::PeerPullCpu(_))
            && self.fail_cpu_peeks_after_charge.load(Ordering::SeqCst)
            && self.cpu_charged.load(Ordering::SeqCst)
        {
            return Self::unavailable();
        }
        self.inner.peek(key, budget, at)
    }

    fn reset<'a>(&'a self, key: &'a CounterKey) -> StoreFuture<'a, ()> {
        self.inner.reset(key)
    }

    fn refund<'a>(&'a self, charged: &'a crate::counter::Charged) -> StoreFuture<'a, bool> {
        self.inner.refund(charged)
    }
}

/// A [`Puller`] that answers a scripted sequence of reports and records every call.
#[derive(Debug, Default)]
struct Scripted {
    reports: Mutex<VecDeque<PullReport>>,
    calls: Mutex<Vec<(JobKey, PeerTier)>>,
}

impl Scripted {
    fn then(&self, report: PullReport) -> &Self {
        self.reports.lock().expect("lock").push_back(report);
        self
    }

    fn calls(&self) -> Vec<(JobKey, PeerTier)> {
        self.calls.lock().expect("lock").clone()
    }
}

impl Puller for Scripted {
    fn pull<'a>(
        &'a self,
        job: &'a JobKey,
        tier: PeerTier,
    ) -> Pin<Box<dyn Future<Output = PullReport> + Send + 'a>> {
        self.calls.lock().expect("lock").push((job.clone(), tier));
        let report = self
            .reports
            .lock()
            .expect("lock")
            .pop_front()
            .expect("a pull the test scripted");
        Box::pin(async move { report })
    }
}

/// A [`JobSource`] of fixed jobs that keeps every pull's end it was told.
#[derive(Debug)]
struct Listed(Vec<JobKey>, Mutex<Vec<Option<Timestamp>>>);

impl JobSource for Listed {
    fn jobs(&self) -> StoreFuture<'_, Vec<JobKey>> {
        let jobs = self.0.clone();
        Box::pin(async move { Ok(jobs) })
    }

    fn settle<'a>(&'a self, _job: &'a JobKey, failed_at: Option<Timestamp>) -> StoreFuture<'a, ()> {
        self.1.lock().expect("lock").push(failed_at);
        Box::pin(async { Ok(()) })
    }
}

fn ok(validation_ms: u64) -> PullReport {
    PullReport {
        result: Ok(()),
        validation: Duration::from_millis(validation_ms),
    }
}

fn transport() -> PullReport {
    PullReport {
        result: Err(PullFailure::Transport {
            detail: "connection refused".to_owned(),
        }),
        validation: Duration::ZERO,
    }
}

fn malformed() -> PullReport {
    PullReport {
        result: Err(PullFailure::Validation {
            detail: "invariant 3: unknown crypto_suite_id".to_owned(),
        }),
        validation: Duration::from_millis(2),
    }
}

const PEER: &str = "home.test";

struct Rig {
    clock: ManualClock,
    jobs: Arc<InMemoryPullJobs>,
    peers: Arc<InMemoryPeers>,
    counters: Arc<Faulty>,
    puller: Arc<Scripted>,
    source: Arc<Listed>,
    worker: PullWorker,
    job: JobKey,
}

fn start() -> Timestamp {
    Timestamp::from_second(1_800_000_000).expect("an instant")
}

impl Rig {
    fn new() -> Self {
        Self::with_jitter(Arc::new(Highest))
    }

    fn with_jitter(jitter: Arc<dyn Jitter>) -> Self {
        let clock = ManualClock::new(start());
        let shared: Arc<dyn Clock> = Arc::new(clock.clone());
        let jobs = Arc::new(InMemoryPullJobs::new());
        let peers = Arc::new(InMemoryPeers::new());
        let counters = Arc::new(Faulty::default());
        let puller = Arc::new(Scripted::default());
        let job = JobKey::new(PeerId::new(PEER), AlbumId::new("album-1"));
        let source = Arc::new(Listed(vec![job.clone()], Mutex::default()));
        let worker = PullWorker::with_holder(
            PullWorkerParts {
                jobs: jobs.clone(),
                source: source.clone(),
                puller: puller.clone(),
                peers: peers.clone(),
                counters: CounterContext::new(counters.clone(), shared.clone()),
                clock: shared,
                jitter,
            },
            "replica-a",
        );
        Self {
            clock,
            jobs,
            peers,
            counters,
            puller,
            source,
            worker,
            job,
        }
    }

    /// Pin the peer far enough back that it is past probation.
    async fn established(&self) {
        let pinned = start()
            .checked_sub(budgets::PEER_PROBATION + SignedDuration::from_hours(1))
            .expect("an instant");
        self.peers
            .pin(&self.job.peer, peer_key(7), pinned)
            .await
            .expect("pinned");
    }

    fn now(&self) -> Timestamp {
        self.clock.now()
    }

    fn advance_to(&self, at: Timestamp) {
        let by = at.duration_since(self.now());
        if by.is_positive() {
            self.clock.advance(by);
        }
    }

    async fn round(&self) -> JobOutcome {
        let report = self.worker.tick().await;
        assert_eq!(report.outcomes.len(), 1);
        report.outcomes[0].1.clone()
    }
}

fn plus(at: Timestamp, span: SignedDuration) -> Timestamp {
    at.checked_add(span).expect("an instant")
}

#[tokio::test]
async fn a_due_job_is_pulled_and_rescheduled_on_the_jittered_interval() {
    let rig = Rig::new();
    rig.established().await;
    rig.puller.then(ok(5));
    let interval_ceiling = SignedDuration::from_mins(18);
    assert_eq!(
        rig.round().await,
        JobOutcome::Pulled {
            next: plus(start(), interval_ceiling)
        }
    );
    assert_eq!(
        rig.puller.calls(),
        vec![(rig.job.clone(), PeerTier::Established)]
    );
    assert_eq!(rig.round().await, JobOutcome::NotDue, "not due again yet");

    rig.advance_to(plus(start(), interval_ceiling));
    rig.puller.then(ok(5));
    assert!(matches!(rig.round().await, JobOutcome::Pulled { .. }));
    assert!(interval_ceiling > PULL_INTERVAL);
}

#[tokio::test]
async fn a_job_another_replica_holds_is_not_pulled() {
    let rig = Rig::new();
    let claimed = rig
        .jobs
        .claim(
            &rig.job,
            "replica-b",
            start(),
            crate::federation::pull::PULL_LEASE,
        )
        .await
        .expect("claimed");
    assert!(claimed.is_some());
    assert_eq!(rig.round().await, JobOutcome::NotDue);
    assert!(rig.puller.calls().is_empty());
}

#[tokio::test]
async fn a_blocked_peers_job_does_not_run() {
    let rig = Rig::new();
    rig.peers
        .block(&rig.job.peer, start(), None)
        .await
        .expect("blocked");
    assert_eq!(rig.round().await, JobOutcome::PeerBlocked);
    assert!(rig.puller.calls().is_empty());
}

#[tokio::test]
async fn an_unknown_peer_is_pulled_on_probation() {
    let rig = Rig::new();
    rig.puller.then(ok(1));
    assert!(matches!(rig.round().await, JobOutcome::Pulled { .. }));
    assert_eq!(rig.puller.calls()[0].1, PeerTier::Probation);
}

fn over_budget() -> PullReport {
    PullReport {
        result: Err(PullFailure::OverBudget {
            detail: "a member's caching budget on the peer".to_owned(),
        }),
        validation: Duration::ZERO,
    }
}

#[tokio::test]
async fn a_page_past_a_caching_budget_defers_the_job_and_costs_the_peer_nothing() {
    let rig = Rig::new();
    let interval_ceiling = SignedDuration::from_mins(18);
    // One real failure first, so the deferral is seen to leave the count alone.
    rig.puller.then(transport());
    let failed_at = rig.now();
    assert!(matches!(
        rig.round().await,
        JobOutcome::Failed { failures: 1, .. }
    ));
    rig.advance_to(plus(failed_at, backoff(1)));

    for _ in 0..3 {
        rig.puller.then(over_budget());
        let at = rig.now();
        assert_eq!(
            rig.round().await,
            JobOutcome::Deferred {
                until: plus(at, interval_ceiling)
            },
            "deferred on the pull interval, never backed off"
        );
        rig.advance_to(plus(at, interval_ceiling));
    }
    let errors = CounterKey::PeerPullErrors(PEER.to_owned());
    assert_eq!(
        rig.counters
            .peek(&errors, budgets::PEER_PULL_ERRORS_PROBATION, rig.now())
            .await
            .expect("peeked"),
        Verdict::Admitted {
            remaining: budgets::PEER_PULL_ERRORS_PROBATION.limit
        },
        "the peer did nothing wrong"
    );
    assert_eq!(
        rig.jobs
            .circuit(&rig.job.peer, rig.now())
            .await
            .expect("read"),
        None
    );

    // The failure count the deferrals left alone still drives the next real failure.
    rig.puller.then(transport());
    let at = rig.now();
    assert_eq!(
        rig.round().await,
        JobOutcome::Failed {
            kind: "transport",
            failures: 2,
            next: plus(at, backoff(2)),
            circuit: None,
        }
    );
}

#[tokio::test]
async fn a_transport_failure_backs_off_and_spends_no_error_budget() {
    let rig = Rig::new();
    for failures in 1..=4_u32 {
        rig.puller.then(transport());
        let at = rig.now();
        assert_eq!(
            rig.round().await,
            JobOutcome::Failed {
                kind: "transport",
                failures,
                next: plus(at, backoff(failures)),
                circuit: None,
            }
        );
        rig.advance_to(plus(at, backoff(failures)));
    }
    let errors = CounterKey::PeerPullErrors(PEER.to_owned());
    assert_eq!(
        rig.counters
            .peek(&errors, budgets::PEER_PULL_ERRORS_PROBATION, rig.now())
            .await
            .expect("peeked"),
        Verdict::Admitted {
            remaining: budgets::PEER_PULL_ERRORS_PROBATION.limit
        },
        "an unreachable peer is backed off, not distrusted"
    );

    rig.puller.then(ok(1));
    assert!(matches!(rig.round().await, JobOutcome::Pulled { .. }));
    let state = rig
        .jobs
        .claim(
            &rig.job,
            "probe",
            plus(rig.now(), BACKOFF_CAP_PROBE),
            PULL_LEASE,
        )
        .await
        .expect("claimed")
        .expect("due by then");
    assert_eq!(state.failures, 0, "a success clears the run of failures");
}

/// Far enough ahead that any job is due.
const BACKOFF_CAP_PROBE: SignedDuration = SignedDuration::from_hours(7);

#[tokio::test]
async fn validation_failures_spend_the_error_budget_and_open_the_circuit() {
    let rig = Rig::new();
    let limit = budgets::PEER_PULL_ERRORS_PROBATION.limit;
    for failures in 1..limit {
        rig.puller.then(malformed());
        let at = rig.now();
        assert!(
            matches!(
                rig.round().await,
                JobOutcome::Failed {
                    kind: "validation",
                    circuit: None,
                    ..
                }
            ),
            "failure {failures} is inside the budget"
        );
        rig.advance_to(plus(at, backoff(failures)));
    }

    rig.puller.then(malformed());
    let at = rig.now();
    let open_until = plus(at, backoff(limit));
    assert_eq!(
        rig.round().await,
        JobOutcome::Failed {
            kind: "validation",
            failures: limit,
            next: open_until,
            circuit: Some(open_until),
        },
        "the failure that spends the budget opens the circuit for its back-off"
    );

    rig.advance_to(plus(at, SignedDuration::from_secs(1)));
    assert_eq!(
        rig.round().await,
        JobOutcome::CircuitOpen { until: open_until }
    );
    assert_eq!(
        rig.worker.run_job(&rig.job).await,
        JobOutcome::CircuitOpen { until: open_until },
        "none of the peer's jobs runs"
    );
    assert_eq!(rig.puller.calls().len() as u32, limit);
}

#[tokio::test]
async fn a_spent_cpu_budget_queues_the_job_without_failing_it() {
    let rig = Rig::new();
    let cpu = CounterKey::PeerPullCpu(PEER.to_owned());
    let budget = budgets::PEER_PULL_CPU_MILLIS_PROBATION;
    rig.counters
        .charge(&cpu, budget.limit, budget, start())
        .await
        .expect("charged");
    let window_end = plus(start(), budget.window);
    assert_eq!(
        rig.round().await,
        JobOutcome::Deferred { until: window_end }
    );
    assert!(rig.puller.calls().is_empty(), "nothing was pulled");
    assert_eq!(
        rig.round().await,
        JobOutcome::NotDue,
        "queued to the window's end"
    );

    rig.advance_to(window_end);
    rig.puller.then(ok(1));
    assert!(matches!(rig.round().await, JobOutcome::Pulled { .. }));
}

#[tokio::test]
async fn validation_time_is_metered_and_a_pull_that_spends_it_waits_out_the_window() {
    let rig = Rig::new();
    let budget = budgets::PEER_PULL_CPU_MILLIS_PROBATION;
    rig.puller.then(ok(u64::from(budget.limit)));
    assert_eq!(
        rig.round().await,
        JobOutcome::Pulled {
            next: plus(start(), budget.window)
        },
        "the next pull waits for the window to turn, not just the interval"
    );
    let cpu = CounterKey::PeerPullCpu(PEER.to_owned());
    assert!(
        !rig.counters
            .peek(&cpu, budget, start())
            .await
            .expect("peeked")
            .admits()
    );
}

#[tokio::test]
async fn a_sub_millisecond_validation_still_costs_a_millisecond() {
    let rig = Rig::new();
    rig.puller.then(PullReport {
        result: Ok(()),
        validation: Duration::from_micros(10),
    });
    rig.round().await;
    let cpu = CounterKey::PeerPullCpu(PEER.to_owned());
    let budget = budgets::PEER_PULL_CPU_MILLIS_PROBATION;
    assert_eq!(
        rig.counters
            .peek(&cpu, budget, start())
            .await
            .expect("peeked"),
        Verdict::Admitted {
            remaining: budget.limit - 1
        }
    );
}

#[tokio::test]
async fn a_pull_that_overruns_a_partly_used_cpu_window_spends_the_rest_of_it() {
    let rig = Rig::new();
    let cpu = CounterKey::PeerPullCpu(PEER.to_owned());
    let budget = budgets::PEER_PULL_CPU_MILLIS_PROBATION;
    rig.counters
        .charge(&cpu, budget.limit / 2, budget, start())
        .await
        .expect("charged");
    let window_end = plus(start(), budget.window);

    rig.puller.then(ok(u64::from(budget.limit)));
    assert_eq!(
        rig.round().await,
        JobOutcome::Pulled { next: window_end },
        "the overrunning pull waits out the window"
    );
    assert!(
        !rig.counters
            .peek(&cpu, budget, start())
            .await
            .expect("peeked")
            .admits(),
        "the overrun spent what was left of the window"
    );

    let sibling = JobKey::new(PeerId::new(PEER), AlbumId::new("album-2"));
    assert_eq!(
        rig.worker.run_job(&sibling).await,
        JobOutcome::Deferred { until: window_end },
        "the peer's other jobs read the budget as spent"
    );
    assert_eq!(rig.puller.calls().len(), 1, "the sibling was not pulled");
}

#[tokio::test]
async fn a_cpu_charge_the_counter_cannot_answer_defers_the_job() {
    let rig = Rig::with_jitter(Arc::new(Lowest));
    rig.counters.fail_cpu_charges.store(true, Ordering::SeqCst);
    rig.puller.then(malformed());
    assert_eq!(
        rig.round().await,
        JobOutcome::Failed {
            kind: "validation",
            failures: 1,
            next: plus(start(), BACKOFF_FLOOR),
            circuit: None,
        },
        "a failed charge is a refusal: the job waits as a failed pre-pull read would make it"
    );
}

#[tokio::test]
async fn a_spent_cpu_budget_the_counter_cannot_read_back_defers_the_job() {
    let rig = Rig::with_jitter(Arc::new(Lowest));
    rig.counters
        .fail_cpu_peeks_after_charge
        .store(true, Ordering::SeqCst);
    let budget = budgets::PEER_PULL_CPU_MILLIS_PROBATION;
    rig.puller.then(PullReport {
        validation: Duration::from_millis(u64::from(budget.limit)),
        ..malformed()
    });
    assert_eq!(
        rig.round().await,
        JobOutcome::Failed {
            kind: "validation",
            failures: 1,
            next: plus(start(), BACKOFF_FLOOR),
            circuit: None,
        },
        "the window's end could not be read, so the job is deferred rather than due at once"
    );
}

#[tokio::test]
async fn a_hint_brings_an_established_peers_pull_earlier_but_not_inside_a_minute() {
    let rig = Rig::new();
    rig.established().await;
    rig.puller.then(ok(1));
    rig.round().await;

    rig.advance_to(plus(start(), SignedDuration::from_secs(5)));
    assert_eq!(
        rig.worker.hint(&rig.job).await,
        HintOutcome::Moved(plus(start(), HINT_FLOOR))
    );
    assert_eq!(rig.worker.hint(&rig.job).await, HintOutcome::Unchanged);
    rig.advance_to(plus(start(), HINT_FLOOR));
    rig.puller.then(ok(1));
    assert!(matches!(rig.round().await, JobOutcome::Pulled { .. }));
}

#[tokio::test]
async fn a_hint_never_shortens_a_failing_jobs_back_off() {
    let rig = Rig::new();
    rig.established().await;
    let mut failed_at = rig.now();
    let mut next = failed_at;
    for _ in 0..4 {
        rig.advance_to(next);
        failed_at = rig.now();
        rig.puller.then(transport());
        let JobOutcome::Failed { next: due, .. } = rig.round().await else {
            panic!("a transport failure fails the pull");
        };
        next = due;
    }
    assert!(
        next > plus(failed_at, HINT_FLOOR),
        "the back-off is past the floor"
    );

    rig.advance_to(plus(failed_at, HINT_FLOOR));
    assert_eq!(
        rig.worker.hint(&rig.job).await,
        HintOutcome::Unchanged,
        "the failing peer cannot hint its job out of back-off"
    );
    assert_eq!(
        rig.jobs
            .claim(&rig.job, "probe", rig.now(), PULL_LEASE)
            .await
            .expect("claim answered"),
        None,
        "the job is still not due"
    );
}

#[tokio::test]
async fn a_hint_naming_a_job_this_server_does_not_hold_changes_nothing() {
    // What the hint route hands over for an album nobody here subscribes to, or another
    // server's album: the answer is the one an already-due job gets, and no job moves.
    let rig = Rig::new();
    rig.established().await;
    rig.puller.then(ok(1));
    rig.round().await;
    rig.advance_to(plus(start(), HINT_FLOOR));

    let stranger = JobKey::new(rig.job.peer.clone(), AlbumId::new("album-nobody-pulls"));
    assert_eq!(rig.worker.hint(&stranger).await, HintOutcome::Unchanged);
    let elsewhere = JobKey::new(PeerId::new("third.test"), rig.job.album.clone());
    assert_eq!(rig.worker.hint(&elsewhere).await, HintOutcome::Ignored);
    assert_eq!(
        rig.round().await,
        JobOutcome::NotDue,
        "the job this server does hold kept its schedule"
    );
    assert_eq!(
        rig.puller.calls().len(),
        1,
        "and nothing was pulled for the hint"
    );
}

#[tokio::test]
async fn a_hint_from_a_peer_on_probation_is_ignored() {
    let rig = Rig::new();
    rig.peers
        .pin(&rig.job.peer, peer_key(7), start())
        .await
        .expect("pinned");
    rig.puller.then(ok(1));
    rig.round().await;
    assert_eq!(rig.worker.hint(&rig.job).await, HintOutcome::Ignored);
    assert_eq!(rig.round().await, JobOutcome::NotDue);
}

#[tokio::test]
async fn a_hint_from_a_blocked_peer_is_ignored() {
    let rig = Rig::new();
    rig.established().await;
    rig.peers
        .block(&rig.job.peer, start(), None)
        .await
        .expect("blocked");
    assert_eq!(rig.worker.hint(&rig.job).await, HintOutcome::Ignored);
}

#[test]
fn the_deadline_is_half_the_lease() {
    assert_eq!(
        SignedDuration::try_from(PULL_DEADLINE).expect("a span") * 2,
        PULL_LEASE
    );
    assert!(BACKOFF_FLOOR < PULL_LEASE);
}

#[tokio::test]
async fn a_pull_that_failed_or_succeeded_is_settled_and_a_deferred_one_is_not() {
    let rig = Rig::with_jitter(Arc::new(Lowest));
    let at = rig.now();
    for report in [transport(), malformed(), over_budget(), ok(1)] {
        rig.puller.then(report);
        rig.round().await;
        rig.clock.advance(PULL_INTERVAL);
    }
    assert_eq!(
        *rig.source.1.lock().expect("lock"),
        [
            Some(at),
            Some(at.checked_add(PULL_INTERVAL).expect("an instant")),
            None
        ],
        "a caching budget is not the peer failing"
    );
}
