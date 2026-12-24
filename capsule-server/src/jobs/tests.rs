use super::{InMemoryJobRuns, conformance};

#[tokio::test]
async fn the_memory_runs_conform() {
    conformance::the_latest_success_of_each_job_is_kept(&InMemoryJobRuns::default()).await;
}
