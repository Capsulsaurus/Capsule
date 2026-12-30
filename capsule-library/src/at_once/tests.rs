use std::sync::Barrier;

use super::*;

#[test]
fn each_job_is_done_once_and_the_results_are_in_order() {
    let jobs: Vec<usize> = (0..1_000).collect();
    for threads in [0, 1, 7, 2_000] {
        let done = at_once(&jobs, threads, |job| job * 2);
        assert_eq!(done, (0..1_000).map(|job| job * 2).collect::<Vec<_>>());
    }
    assert!(at_once(&[] as &[usize], 4, |job| *job).is_empty());
}

/// Each job waits for all others, which ends only when as many as asked for run together.
#[test]
fn as_many_jobs_run_together_as_asked_for() {
    let together = Barrier::new(4);
    at_once(&[(); 4], 4, |()| together.wait());
}
