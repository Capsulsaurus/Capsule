//! `capsule-server doctor`: every cheap check in one report, which changes nothing (#1384).
//!
//! The checks are the ones other commands make, run read-only: the scrub, the collector's look at
//! the owner ledgers, the clock against what was recorded, the free-space reserve and the age of
//! the scheduled jobs. What each finding is called, who acts on it and what they run is
//! [`capsule_core::doctor`]'s table, which `capsule doctor` reads too
//! (SSoT: `design/server/storage/failure-matrix.md`).

use capsule_core::doctor::{Code, Found, Report};
use jiff::{SignedDuration, Timestamp};

use crate::blob::BlobError;
use crate::boot::Maintenance;
use crate::clock::ClockError;
use crate::gc::WithheldReason;
use crate::jobs::Job;
use crate::ledger::ChainFault;
use crate::postgres::PostgresError;
use crate::scrub::{Depth, Finding};
use crate::store::StoreError;

/// The checks that need the stores, in the order they run.
const STORE_CHECKS: [&str; 5] = ["clock", "space", "store", "ledgers", "jobs"];

/// How long a round of the deep scrub may take before some blob goes unread for too long.
const DEEP_ROUND: SignedDuration = SignedDuration::from_hours(30 * 24);

/// The row of the table a scrub's finding is, and what the doctor says of it.
///
/// Without a fallback: a new [`Finding`] does not compile until it has a row.
#[must_use]
pub fn found(finding: &Finding) -> Found {
    match finding {
        Finding::DanglingReference {
            asset,
            role,
            address,
        } => Found::new(
            Code::DanglingReference,
            asset,
            format!("its {role:?} blob {address} is not stored"),
        ),
        Finding::Orphan { address } => Found::new(Code::Orphan, address, "nothing refers to it"),
        Finding::ByteMismatch { address, found } => Found::new(
            Code::ByteMismatch,
            address,
            format!("its bytes hash to {found}"),
        ),
        Finding::BlobUnreadable { address, detail } => {
            tracing::warn!(%address, %detail, "doctor: a blob could not be read");
            Found::new(
                Code::BlobUnreadable,
                address,
                "it could not be read; the log says why",
            )
        }
        Finding::BlobLost { address, since } => {
            Found::new(Code::BlobLost, address, format!("lost since {since}"))
        }
        Finding::ChainHeadUnresolvable { asset, provenance } => Found::new(
            Code::ChainHeadUnresolvable,
            asset,
            provenance.as_ref().map_or_else(
                || "it names no provenance blob".to_owned(),
                |address| format!("its provenance blob {address} is not stored"),
            ),
        ),
        Finding::Debris { path } => {
            // The name may be a person's. Where it is says enough to go and look.
            let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
            Found::new(
                Code::Debris,
                format!("{directory}/"),
                "a file here is not a blob",
            )
        }
        Finding::Quarantined { address, code } => {
            Found::new(Code::Quarantined, address, format!("held for {code}"))
        }
        Finding::ManifestUnreadable { asset, address } => Found::new(
            Code::ManifestUnreadable,
            asset,
            format!("its record {address} does not decode"),
        ),
        Finding::ChainBroken {
            asset,
            broken_at,
            expected_prior,
        } => Found::new(
            Code::ChainBroken,
            asset,
            expected_prior.as_ref().map_or_else(
                || format!("the record {broken_at} names no predecessor"),
                |prior| format!("the record {broken_at} follows {prior}, which is not held"),
            ),
        ),
        Finding::MirroredFactMismatch { asset, fact, .. } => Found::new(
            Code::MirroredFactMismatch,
            asset,
            format!("the index and the signed record disagree on {fact}"),
        ),
        Finding::LedgerBroken {
            owner,
            verified,
            fault,
        } => {
            let code = match fault {
                ChainFault::BehindAnchor { .. } => Code::LedgerBehindAnchor,
                ChainFault::AnchorMismatch { .. } => Code::LedgerAnchorMismatch,
                _ => Code::LedgerBroken,
            };
            Found::new(
                code,
                owner,
                format!("{verified} entries verify, then {fault}"),
            )
        }
        Finding::LedgerEntryUnindexed {
            owner,
            ledger_seq,
            asset,
        } => Found::new(
            Code::LedgerEntryUnindexed,
            asset,
            format!("entry {ledger_seq} of the ledger of {owner} has no row"),
        ),
        Finding::ReceiptLost {
            owner,
            receipt_seq,
            asset,
        } => Found::new(
            Code::ReceiptLost,
            asset,
            format!("receipt {receipt_seq} of {owner} is not held"),
        ),
        Finding::ReceiptUnledgered {
            owner,
            receipt_seq,
            asset,
        } => Found::new(
            Code::ReceiptUnledgered,
            asset,
            format!("receipt {receipt_seq} of {owner} is not in the ledger yet"),
        ),
        Finding::ReceiptChainBroken { owner, receipt_seq } => Found::new(
            Code::ReceiptChainBroken,
            owner,
            format!("receipt {receipt_seq} does not follow the one before it"),
        ),
        Finding::StaleStage { upload } => {
            Found::new(Code::StaleStage, upload, "its upload session is gone")
        }
        Finding::PulledQuotaDrift {
            user,
            stored,
            derived,
            holdings,
        } => Found::new(
            Code::PulledQuotaDrift,
            user,
            format!("stored {stored}, derived {derived}, holdings differ: {holdings}"),
        ),
    }
}

/// Which finding a database that cannot be used is.
fn database_fault(error: &PostgresError) -> Code {
    match error {
        PostgresError::Connect { .. } => Code::DatabaseUnreachable,
        PostgresError::Schema { .. } => Code::SchemaBehind,
        PostgresError::SchemaDrift { .. } => Code::SchemaDrift,
    }
}

/// The report of a server whose database cannot be used, so that nothing else was looked at.
#[must_use]
pub fn without_a_database(error: &PostgresError) -> Report {
    let mut report = Report::default();
    // Its own text can hold a host, a user or a path; the operator's log is the place for those.
    tracing::error!(%error, "doctor: the database cannot be used");
    let fault = Found::new(
        database_fault(error),
        "PostgreSQL",
        "the server cannot use it; the log says why",
    );
    report.could_not_run("database", "it cannot be used", [fault]);
    for check in STORE_CHECKS {
        report.could_not_run(check, "it needs the database", []);
    }
    report
}

/// Run every check of `maintenance` at `now`, writing nothing. With `budget`, also re-hash blobs
/// from the first one until that many bytes are read.
///
/// `durable` is whether the state outlives this process. Without it there is no database to speak
/// of and no job on record.
#[tracing::instrument(skip(maintenance))]
pub async fn examine(
    maintenance: &Maintenance,
    durable: bool,
    budget: Option<u64>,
    now: Timestamp,
) -> Report {
    let mut report = Report::default();
    if durable {
        report.completed("database", []);
    } else {
        report.not_applicable("database", "this server keeps its state in memory");
    }

    let scrub = maintenance.scrub.clone().read_only();
    match crate::clock::check_recorded(scrub.index(), now, None).await {
        Ok(()) => report.completed("clock", []),
        Err(ClockError::Behind { now, recorded, .. }) => report.completed(
            "clock",
            [Found::new(
                Code::ClockRegressed,
                "the clock",
                format!("it says {now}, and {recorded} is already recorded"),
            )],
        ),
        Err(ClockError::Index(error)) => stopped(&mut report, "clock", &error),
    }

    match scrub.blobs().admits_writes().await {
        Ok(()) => report.completed("space", []),
        Err(BlobError::StorageFull { .. }) => report.completed(
            "space",
            [Found::new(
                Code::StorageFull,
                "the blob root",
                "less space is free than the reserve, so uploads are refused",
            )],
        ),
        Err(error) => {
            tracing::error!(%error, "doctor: the free space was not read");
            report.could_not_run("space", "the blob store did not answer", []);
        }
    }

    let depth = budget.map_or(Depth::Structural, |budget| Depth::Deep { budget });
    match crate::scrub::scrub(&scrub, depth).await {
        Ok(pass) => {
            let findings = pass.findings.iter().map(found);
            if pass.budget_exhausted {
                let reason = format!(
                    "the budget was spent after {} bytes; give a larger --budget to read more",
                    pass.bytes_hashed
                );
                report.cut_short("store", reason, findings);
            } else {
                report.completed("store", findings);
            }
        }
        Err(error) => stopped(&mut report, "store", &error),
    }

    match crate::gc::unverified_ledgers(&maintenance.collection).await {
        // A broken ledger is the scrub's finding. What it does not say is that a sound one cannot
        // be told from a forged one here.
        Ok(withheld) => report.completed(
            "ledgers",
            withheld
                .iter()
                .filter(|withheld| withheld.reason == WithheldReason::Unchecked)
                .map(|withheld| {
                    Found::new(
                        Code::GcWithheld,
                        &withheld.owner,
                        withheld.reason.to_string(),
                    )
                }),
        ),
        Err(error) => stopped(&mut report, "ledgers", &error),
    }

    if durable {
        match overdue(maintenance, now).await {
            Ok(found) => report.completed("jobs", found),
            Err(error) => stopped(&mut report, "jobs", &error),
        }
    } else {
        report.not_applicable("jobs", "no job is on record in memory");
    }
    report
}

/// A check whose store did not answer.
fn stopped(report: &mut Report, check: &'static str, error: &StoreError) {
    tracing::error!(%error, check, "doctor: a check could not run");
    report.could_not_run(check, "a store did not answer; the log says why", []);
}

/// Every scheduled job that has not succeeded in time, and a deep scrub that is behind.
async fn overdue(maintenance: &Maintenance, now: Timestamp) -> Result<Vec<Found>, StoreError> {
    let mut found = Vec::new();
    let mut judge = |command: &str, last: Option<Timestamp>, limit: SignedDuration, never| {
        let evidence = match last {
            Some(last) if now.duration_since(last) <= limit => return,
            Some(last) => format!("last at {last}, and at most {} h apart", limit.as_hours()),
            None => never,
        };
        found.push(Found::new(Code::JobOverdue, command, evidence));
    };
    for job in Job::ALL {
        let last = maintenance.jobs.last(job).await?;
        judge(
            job.command(),
            last,
            job.may_be_away(),
            "no success is on record".to_owned(),
        );
    }
    let round = maintenance.scrub.positions().read().await?;
    judge(
        "capsule-server scrub --deep",
        round.map(|position| position.round_started),
        DEEP_ROUND,
        "no blob was ever read again".to_owned(),
    );
    Ok(found)
}

#[cfg(test)]
mod tests;
