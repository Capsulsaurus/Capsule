use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::*;

#[test]
fn the_allowance_is_half_of_what_is_available_and_never_less_than_before() {
    const GIB: u64 = 1 << 30;
    assert_eq!(memory::allowance(Some(88 * GIB)), 44 * GIB);
    assert_eq!(memory::allowance(Some(3 * GIB)), 4 * GIB);
    assert_eq!(memory::allowance(None), 4 * GIB);
    // Twenty-four photos of 50 megapixels at once.
    assert!(memory::allowance(Some(88 * GIB)) > 24 * 50_000_000 * 16);
}

#[test]
fn work_beside_others_takes_half() {
    let (all, beside) = (Limits::default(), Limits::beside_others());
    assert!(all.memory >= 4 << 30);
    assert!(beside.memory >= 2 << 30);
    assert_eq!(beside.threads, (all.threads / 2).max(1));
}

#[cfg(target_os = "linux")]
#[test]
fn what_linux_says_of_the_memory_is_read() {
    let meminfo = "MemTotal:       98765432 kB\nMemAvailable:    1024 kB\nBuffers: 1 kB\n";
    assert_eq!(memory::mem_available(meminfo), Some(1024 * 1024));
    assert_eq!(memory::mem_available("MemTotal: 5 kB\n"), None);
    let own = "1:name=systemd:/old\n0::/user.slice/app.scope\n";
    assert_eq!(memory::cgroup_path(own), Some("/user.slice/app.scope"));
    assert_eq!(memory::cgroup_path("1:memory:/old\n"), None);
    assert!(memory::available().is_some_and(|bytes| bytes > 0));
}

const PLENTY: Limits = Limits {
    threads: 4,
    memory: u64::MAX,
    staging: u64::MAX,
};

/// What a job asked of its [`Allowance`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asked {
    Take(u64),
    GiveBack(u64),
}

/// An [`Allowance`] that writes down what is asked of it, and refuses from a given share on.
#[derive(Default)]
pub(crate) struct Recorded {
    asked: RefCell<Vec<Asked>>,
    granted: Option<usize>,
}

impl Recorded {
    /// One that is over after `granted` shares.
    pub(crate) fn granting(granted: usize) -> Self {
        Self {
            granted: Some(granted),
            ..Self::default()
        }
    }

    pub(crate) fn asked(&self) -> Vec<Asked> {
        self.asked.borrow().clone()
    }
}

impl Allowance for Recorded {
    fn take(&self, bytes: u64) -> bool {
        let mut asked = self.asked.borrow_mut();
        let taken = asked.iter().filter(|a| matches!(a, Asked::Take(_))).count();
        asked.push(Asked::Take(bytes));
        self.granted.is_none_or(|granted| taken < granted)
    }

    fn give_back(&self, bytes: u64) {
        self.asked.borrow_mut().push(Asked::GiveBack(bytes));
    }

    fn take_staging(&self, _: u64) -> bool {
        true
    }

    fn is_over(&self) -> bool {
        false
    }
}

#[test]
fn results_come_in_the_order_of_the_jobs() {
    let jobs: Vec<u64> = (0..50).collect();
    let others = AtomicUsize::new(0);
    // The first job ends after three others, so an unordered queue would give those first.
    let work = |job: &u64, _: &dyn Allowance| {
        while *job == 0 && others.load(Ordering::SeqCst) < 3 {
            thread::yield_now();
        }
        others.fetch_add(1, Ordering::SeqCst);
        job * 2
    };
    let taken: Vec<_> = ahead(&jobs, PLENTY, work, |mut results| {
        (0..jobs.len()).map(|job| results.take(job)).collect()
    });
    let expected: Vec<_> = jobs.iter().map(|job| Some(job * 2)).collect();
    assert_eq!(taken, expected);
}

/// Who has other things to do looks first whether there is something to take.
#[test]
fn a_result_is_ready_once_its_job_is_done() {
    let go = Mutex::new(false);
    let gone = Condvar::new();
    let work = |job: &u64, _: &dyn Allowance| {
        let go = go.lock().unwrap();
        drop(gone.wait_while(go, |go| !*go).unwrap());
        *job
    };
    ahead(&[5, 6], PLENTY, work, |mut results| {
        assert!(!results.is_ready(0, Duration::from_millis(1)));
        *go.lock().unwrap() = true;
        gone.notify_all();
        assert!(results.is_ready(0, Duration::MAX));
        assert_eq!(results.take(0), Some(5));
        // One that is over, and one that never was: `take` answers at once.
        assert!(results.is_ready(0, Duration::MAX));
        assert!(results.is_ready(2, Duration::MAX));
        assert_eq!(results.take(1), Some(6));
    });
}

/// The allowance holds for everything but the job in turn, which needs none of it to go on. Each job
/// here needs most of the allowance, and keeps half of that until its result is taken.
#[test]
fn memory_stays_within_the_allowance_and_one_job_more() {
    let (in_use, most) = (AtomicU64::new(0), AtomicU64::new(0));
    let limits = Limits {
        threads: 8,
        memory: 100,
        staging: u64::MAX,
    };
    let jobs = [80_u64; 40];
    ahead(
        &jobs,
        limits,
        |bytes, allowance| {
            assert!(allowance.take(*bytes), "the run goes on to the last job");
            most.fetch_max(
                in_use.fetch_add(*bytes, Ordering::SeqCst) + bytes,
                Ordering::SeqCst,
            );
            thread::yield_now();
            in_use.fetch_sub(bytes / 2, Ordering::SeqCst);
            allowance.give_back(bytes / 2);
        },
        |mut results| {
            for (job, bytes) in jobs.iter().enumerate() {
                assert_eq!(results.take(job), Some(()));
                in_use.fetch_sub(bytes / 2, Ordering::SeqCst);
            }
        },
    );
    // A taken result is subtracted here a moment after its share is given back: one more half.
    let most = most.load(Ordering::SeqCst);
    assert!(most <= 100 + 80 + 40, "{most} in use at once");
}

/// Staging is held to its own allowance, and what a job wrote counts until its result is taken.
#[test]
fn staging_stays_within_its_allowance_and_one_job_more() {
    let (in_use, most) = (AtomicU64::new(0), AtomicU64::new(0));
    let limits = Limits {
        threads: 8,
        memory: 0,
        staging: 100,
    };
    let jobs = [40_u64; 40];
    ahead(
        &jobs,
        limits,
        |bytes, allowance| {
            assert!(
                allowance.take_staging(*bytes),
                "the run goes on to the last job"
            );
            most.fetch_max(
                in_use.fetch_add(*bytes, Ordering::SeqCst) + bytes,
                Ordering::SeqCst,
            );
        },
        |mut results| {
            for (job, bytes) in jobs.iter().enumerate() {
                assert_eq!(results.take(job), Some(()));
                in_use.fetch_sub(*bytes, Ordering::SeqCst);
            }
        },
    );
    // A taken result is subtracted here a moment after its share is given back.
    let most = most.load(Ordering::SeqCst);
    assert!(most <= 100 + 40 + 40, "{most} in staging at once");
}

#[test]
fn only_a_window_of_jobs_is_begun() {
    let begun = AtomicUsize::new(0);
    let limits = Limits {
        threads: 2,
        memory: u64::MAX,
        staging: u64::MAX,
    };
    ahead(
        &[(); 100],
        limits,
        |(), _| {
            begun.fetch_add(1, Ordering::SeqCst);
        },
        |mut results| {
            results.take(0);
            // The one in turn and the three after it.
            while begun.load(Ordering::SeqCst) < 5 {
                thread::yield_now();
            }
        },
    );
    let begun = begun.load(Ordering::SeqCst);
    assert_eq!(begun, 5, "with two threads and one result used");
}

/// A job nobody asks for gives its share back, and a panic costs its own job alone.
#[test]
fn a_job_passed_over_or_panicking_stops_no_other() {
    let jobs: Vec<usize> = (0..20).collect();
    let limits = Limits {
        threads: 3,
        memory: 10,
        staging: u64::MAX,
    };
    let taken: Vec<_> = ahead(
        &jobs,
        limits,
        |job, allowance| {
            assert!(allowance.take(10));
            assert_ne!(*job, 4, "a job that panics");
            *job
        },
        |mut results| {
            let taken = [3, 4, 5, 12, 6, 19, 20].map(|job| results.take(job));
            taken.to_vec()
        },
    );
    assert_eq!(
        taken,
        [Some(3), None, Some(5), Some(12), None, Some(19), None]
    );
}

/// A job under way when the run ends learns of it, and one of a run that goes on does not.
#[test]
fn a_job_under_way_learns_that_the_run_is_over() {
    let (begun, told) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let limits = Limits {
        threads: 2,
        ..PLENTY
    };
    ahead(
        &[0, 1],
        limits,
        |job: &u64, allowance| {
            if *job == 0 {
                assert!(!allowance.is_over());
                return;
            }
            begun.fetch_add(1, Ordering::SeqCst);
            // Ends only because it is told.
            while !allowance.is_over() {
                thread::yield_now();
            }
            told.fetch_add(1, Ordering::SeqCst);
        },
        |mut results| {
            assert_eq!(results.take(0), Some(()));
            while begun.load(Ordering::SeqCst) == 0 {
                thread::yield_now();
            }
            assert_eq!(told.load(Ordering::SeqCst), 0);
        },
    );
    assert_eq!(told.load(Ordering::SeqCst), 1);
}

#[test]
fn a_run_that_is_left_early_ends() {
    let limits = Limits {
        threads: 4,
        memory: 1,
        staging: u64::MAX,
    };
    ahead(
        &[(); 50],
        limits,
        // All but the one in turn wait for memory that never comes free.
        |(), allowance| allowance.take(1),
        |mut results| assert_eq!(results.take(0), Some(true)),
    );
    ahead(
        &[(); 0],
        limits,
        |(), _| (),
        |mut results| {
            assert_eq!(results.take(0), None);
        },
    );
}
