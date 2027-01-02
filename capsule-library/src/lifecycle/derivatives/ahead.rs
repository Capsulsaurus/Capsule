//! Work done ahead of its turn on every core, and used in order (SSoT: design/import/pipeline,
//! Execute).
//!
//! Reading and decoding a photo takes most of an import and needs no key and no catalog, so it runs
//! on worker threads. What each gives is taken by the one thread that has the
//! [`Workspace`](crate::lifecycle::Workspace), in the order of the jobs, so what is written does not
//! depend on which worker was fastest.
//!
//! **Memory.** A worker takes its share of one allowance before it allocates, and waits where the
//! allowance is used up. The job whose turn it is never waits, because every other one may be
//! holding a share until that job is done. So the most in use is the allowance and one job more.
//!
//! **Disk.** What a worker writes to staging is held to a second allowance in the same way, until its
//! result is taken.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

mod memory;

pub use memory::available as available_memory;

/// How much work may be under way at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    /// How many threads work.
    pub(crate) threads: usize,
    /// How many bytes the shares of all jobs may come to.
    pub(crate) memory: u64,
    /// The same for what they write to staging.
    pub(crate) staging: u64,
}

impl Default for Limits {
    /// Every core, and half of the memory that is available now, but no less than 4 GiB. A photo of 50
    /// megapixels takes 0.8 GB, so 24 cores need 20 GB of it. On disk 16 GiB, so that a few videos do
    /// not hold up the photos behind them.
    fn default() -> Self {
        let available = memory::available();
        let allowance = memory::allowance(available);
        tracing::info!(
            ?available,
            allowance,
            "ahead: the memory of a run is settled"
        );
        Self {
            threads: thread::available_parallelism().map_or(1, usize::from),
            memory: allowance,
            staging: 16 << 30,
        }
    }
}

impl Limits {
    /// Half of each, for work that somebody uses the computer beside.
    pub(crate) fn beside_others() -> Self {
        let all = Self::default();
        Self {
            threads: (all.threads / 2).max(1),
            memory: all.memory / 2,
            staging: all.staging / 2,
        }
    }
}

/// Bytes of memory, and bytes in staging.
type Shares = [u64; 2];

const MEMORY: usize = 0;
const STAGING: usize = 1;

fn subtract(from: &mut Shares, share: Shares) {
    for (from, share) in from.iter_mut().zip(share) {
        *from -= share;
    }
}

struct State<T> {
    /// The next job no worker has taken.
    unclaimed: usize,
    /// The job that is used next. Every earlier one is over.
    turn: usize,
    /// The sum of every share held.
    in_use: Shares,
    /// What finished jobs gave, with the share each still holds. `None` is a job that panicked.
    done: BTreeMap<usize, (Option<T>, Shares)>,
    stopped: bool,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    changed: Condvar,
    most: Shares,
    /// How many jobs past the one in turn may be begun.
    window: usize,
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State<T>>) -> MutexGuard<'a, State<T>> {
        self.changed
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The next job to work on, once there is room for its result. `None` when there is no more.
    fn claim(&self, jobs: usize) -> Option<usize> {
        let mut state = self.lock();
        while !state.stopped && state.unclaimed < jobs {
            // One that was passed over is not worth starting.
            state.unclaimed = state.unclaimed.max(state.turn);
            if state.unclaimed < jobs && state.unclaimed - state.turn < self.window {
                state.unclaimed += 1;
                return Some(state.unclaimed - 1);
            }
            state = self.wait(state);
        }
        None
    }

    fn finish(&self, job: usize, given: Option<T>, share: Shares) {
        let mut state = self.lock();
        if job < state.turn || state.stopped {
            subtract(&mut state.in_use, share);
        } else {
            state.done.insert(job, (given, share));
        }
        drop(state);
        self.changed.notify_all();
    }
}

/// The memory and the staging a job may use.
pub(crate) trait Allowance {
    /// Wait until `bytes` more may be used, and take them. `false` when the run is over and the job's
    /// result will not be used.
    #[must_use]
    fn take(&self, bytes: u64) -> bool;

    /// Give `bytes` of what was taken back.
    fn give_back(&self, bytes: u64);

    /// [`take`](Self::take) for `bytes` written to staging. They stay taken until the result is.
    #[must_use]
    fn take_staging(&self, bytes: u64) -> bool;

    /// Whether the run is over, so that a job under way is not worth finishing.
    #[must_use]
    fn is_over(&self) -> bool;
}

/// A job that is alone and need not wait.
impl Allowance for () {
    fn take(&self, _: u64) -> bool {
        true
    }

    fn give_back(&self, _: u64) {}

    fn take_staging(&self, _: u64) -> bool {
        true
    }

    fn is_over(&self) -> bool {
        false
    }
}

struct Share<'a, T> {
    shared: &'a Shared<T>,
    job: usize,
    held: Cell<Shares>,
}

impl<T> Share<'_, T> {
    fn take_of(&self, kind: usize, bytes: u64) -> bool {
        let mut state = self.shared.lock();
        while !state.stopped
            && self.job > state.turn
            && state.in_use[kind].saturating_add(bytes) > self.shared.most[kind]
        {
            state = self.shared.wait(state);
        }
        if state.stopped {
            return false;
        }
        state.in_use[kind] += bytes;
        let mut held = self.held.get();
        held[kind] += bytes;
        self.held.set(held);
        true
    }
}

impl<T> Allowance for Share<'_, T> {
    fn take(&self, bytes: u64) -> bool {
        self.take_of(MEMORY, bytes)
    }

    fn give_back(&self, bytes: u64) {
        let mut held = self.held.get();
        let bytes = bytes.min(held[MEMORY]);
        held[MEMORY] -= bytes;
        self.held.set(held);
        self.shared.lock().in_use[MEMORY] -= bytes;
        self.shared.changed.notify_all();
    }

    fn take_staging(&self, bytes: u64) -> bool {
        self.take_of(STAGING, bytes)
    }

    fn is_over(&self) -> bool {
        self.shared.lock().stopped
    }
}

/// The results of the jobs, for the one thread that uses them.
pub(crate) struct Results<'a, T> {
    shared: &'a Shared<T>,
    jobs: usize,
}

impl<T> Results<'_, T> {
    /// Whether [`take`](Self::take) would give what job number `job` made without waiting for it. Waits
    /// for that itself, but no longer than `patience`.
    pub(crate) fn is_ready(&self, job: usize, patience: Duration) -> bool {
        let is_waited_for =
            |state: &mut State<T>| job >= state.turn && !state.done.contains_key(&job);
        if job >= self.jobs {
            return true;
        }
        let waited =
            self.shared
                .changed
                .wait_timeout_while(self.shared.lock(), patience, is_waited_for);
        let (mut state, _) = waited.unwrap_or_else(PoisonError::into_inner);
        !is_waited_for(&mut state)
    }

    /// What job number `job` gave, waiting for it. Every earlier job is given up. `None` for a job
    /// that panicked, was given up or does not exist: the caller does it itself.
    pub(crate) fn take(&mut self, job: usize) -> Option<T> {
        let mut state = self.shared.lock();
        if job < state.turn || job >= self.jobs {
            return None;
        }
        state.turn = job;
        while let Some(passed) = state.done.first_entry().filter(|e| *e.key() < job) {
            let (_, share) = passed.remove();
            subtract(&mut state.in_use, share);
        }
        self.shared.changed.notify_all();
        let (given, share) = loop {
            if let Some(done) = state.done.remove(&job) {
                break done;
            }
            state = self.shared.wait(state);
        };
        subtract(&mut state.in_use, share);
        state.turn = job + 1;
        drop(state);
        self.shared.changed.notify_all();
        given
    }
}

/// However the user of the results ended, a panic included, no worker is left waiting.
impl<T> Drop for Results<'_, T> {
    fn drop(&mut self) {
        self.shared.lock().stopped = true;
        self.shared.changed.notify_all();
    }
}

/// Do `work` for each of `jobs` ahead of time, within `limits`, while `using` takes the results. A
/// job that is under way when `using` returns finds the run over ([`Allowance::is_over`]), and what
/// it gives is dropped.
pub(crate) fn ahead<J: Sync, T: Send, R>(
    jobs: &[J],
    limits: Limits,
    work: impl Fn(&J, &dyn Allowance) -> T + Sync,
    using: impl FnOnce(Results<'_, T>) -> R,
) -> R {
    let threads = limits.threads.clamp(1, jobs.len().max(1));
    let shared = Shared {
        state: Mutex::new(State {
            unclaimed: 0,
            turn: 0,
            in_use: Shares::default(),
            done: BTreeMap::new(),
            stopped: false,
        }),
        changed: Condvar::new(),
        most: [limits.memory, limits.staging],
        window: threads * 2,
    };
    tracing::debug!(
        jobs = jobs.len(),
        threads,
        memory = limits.memory,
        staging = limits.staging,
        "ahead: starting"
    );
    thread::scope(|scope| {
        let results = Results {
            shared: &shared,
            jobs: jobs.len(),
        };
        for _ in 0..threads.min(jobs.len()) {
            scope.spawn(|| {
                while let Some(job) = shared.claim(jobs.len()) {
                    let share = Share {
                        shared: &shared,
                        job,
                        held: Cell::default(),
                    };
                    let given = catch_unwind(AssertUnwindSafe(|| work(&jobs[job], &share)));
                    if given.is_err() {
                        tracing::error!(job, "ahead: a job panicked; it is done again in its turn");
                    }
                    shared.finish(job, given.ok(), share.held.get());
                }
            });
        }
        using(results)
    })
}

#[cfg(test)]
pub(crate) mod tests;
