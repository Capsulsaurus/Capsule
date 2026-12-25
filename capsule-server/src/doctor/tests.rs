//! The doctor over an assembled server in memory.

use std::collections::BTreeMap;

use capsule_core::doctor::Verdict;

use super::*;
use crate::config::{Config, Demands, Overrides};
use crate::scrub::position::DeepPosition;

async fn maintenance(root: &std::path::Path) -> Maintenance {
    let environment: BTreeMap<String, String> =
        BTreeMap::from([("BLOB_ROOT".to_owned(), root.display().to_string())]);
    let overrides = Overrides {
        memory: true,
        ..Overrides::default()
    };
    let config = Config::load(&environment, &overrides, Demands::Maintenance)
        .expect("a maintenance configuration");
    crate::boot::assemble_maintenance(&config)
        .await
        .expect("it assembles")
}

/// What a pass of every scheduled job leaves at `now`.
async fn every_job_ran(maintenance: &Maintenance, now: Timestamp) {
    for job in Job::ALL {
        maintenance.jobs.succeeded(job, now).await.expect("record");
    }
    let position = DeepPosition {
        after: None,
        round_started: now,
    };
    let positions = maintenance.scrub.positions();
    positions.save(position).await.expect("save");
}

#[tokio::test]
async fn a_job_that_stopped_running_is_a_finding_and_no_other_is() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let maintenance = maintenance(root.path()).await;
    let now: Timestamp = "2026-01-01T00:00:00Z".parse().expect("a timestamp");

    let report = examine(&maintenance, true, None, now).await;
    assert_eq!(report.count(Code::JobOverdue), 4, "none ever ran: {report}");
    assert_eq!(report.verdict(), Verdict::Findings);

    every_job_ran(&maintenance, now).await;
    let report = examine(&maintenance, true, None, now).await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report}");

    let later = now + SignedDuration::from_hours(49);
    let report = examine(&maintenance, true, None, later).await;
    assert_eq!(report.count(Code::JobOverdue), 1, "{report}");
    assert!(report.to_string().contains("capsule-server scrub: last at"));

    let month = now + SignedDuration::from_hours(31 * 24);
    let report = examine(&maintenance, true, None, month).await;
    assert_eq!(report.count(Code::JobOverdue), 4, "{report}");
}

#[test]
fn a_ledger_cut_behind_its_anchor_has_a_row_of_its_own() {
    let broken = |fault| {
        found(&Finding::LedgerBroken {
            owner: crate::store::OwnerId::new("somebody"),
            verified: 3,
            fault,
        })
        .code
    };
    let behind = ChainFault::BehindAnchor {
        found: 3,
        anchored: 5,
    };
    assert_eq!(broken(behind), Code::LedgerBehindAnchor);
    let rewritten = ChainFault::AnchorMismatch { seq: 3 };
    assert_eq!(broken(rewritten), Code::LedgerAnchorMismatch);
    let edited = ChainFault::BadSignature { seq: 3 };
    assert_eq!(broken(edited), Code::LedgerBroken);
}

#[test]
fn debris_is_placed_and_not_named() {
    let debris = found(&Finding::Debris {
        path: "blobs/aa/Our wedding.jpg".to_owned(),
    });
    assert_eq!(debris.subject, "blobs/aa/");
    assert!(!format!("{debris:?}").contains("wedding"));
}

#[test]
fn an_unusable_database_is_one_finding_and_every_other_check_is_named() {
    let error = PostgresError::Schema {
        detail: "one is missing".to_owned(),
    };
    let report = without_a_database(&error);
    assert_eq!(report.count(Code::SchemaBehind), 1);
    assert_eq!(report.verdict(), Verdict::Findings);
    assert!(!report.is_complete());
}
