//! What every [`JobRuns`] does.

use jiff::Timestamp;

use super::{Job, JobRuns};

/// Each job has its own last success, and an earlier instant does not replace a later one.
///
/// # Panics
///
/// When it does not, or the store cannot answer.
pub async fn the_latest_success_of_each_job_is_kept(runs: &dyn JobRuns) {
    let at = |seconds| Timestamp::from_second(seconds).expect("an instant");
    for job in Job::ALL {
        assert_eq!(runs.last(job).await.expect("read"), None);
    }
    for seconds in [2_000, 1_000] {
        runs.succeeded(Job::Scrub, at(seconds))
            .await
            .expect("record");
    }
    runs.succeeded(Job::Purge, at(500)).await.expect("record");
    assert_eq!(runs.last(Job::Scrub).await.expect("read"), Some(at(2_000)));
    assert_eq!(runs.last(Job::Purge).await.expect("read"), Some(at(500)));
    assert_eq!(runs.last(Job::Collection).await.expect("read"), None);
}
