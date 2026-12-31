#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use reqwest::header::{HeaderMap, HeaderValue};

use super::*;
use crate::events::TransferEvents;
use crate::net::MonotonicClock;
use crate::net::admission::AdmissionPolicy;
use crate::net::path::{PathMonitor, PathSample};
use crate::upload::queue::LaneWindows;

/// A clock that stands still, so that what is left of a deadline is what the sample said.
struct StoppedClock;

impl MonotonicClock for StoppedClock {
    fn now_millis(&self) -> u64 {
        0
    }
}

fn of(sample: PathSample, transfers: TransferTally) -> DiagnosticsSnapshot {
    let path = PathMonitor::new(sample, LaneWindows::default()).with_clock(StoppedClock);
    let admission = Admission::new(Arc::new(path), AdmissionPolicy::default());
    snapshot(&admission, transfers)
}

/// The page says what admission holds and why, so a stuck upload explains itself.
#[test]
fn a_metered_path_names_what_waits() {
    let metered = of(
        PathSample {
            cost: PathCost::Metered,
            execution: Execution::Background {
                deadline: Duration::from_secs(90),
            },
            ..PathSample::desktop()
        },
        TransferTally::default(),
    );
    assert_eq!(metered.admission.waiting, ["preview", "original"]);
    assert_eq!(metered.admission.hold, Some("cost"));
    assert_eq!(metered.path.background_deadline_ms, Some(90_000));
    let text = metered.to_text();
    assert!(
        text.contains("  Waiting: preview, original (cost)\n"),
        "{text}"
    );

    let free = of(PathSample::desktop(), TransferTally::default());
    assert_eq!(free.admission.waiting, <[&str; 0]>::default());
    assert_eq!(free.admission.hold, None);
}

/// Each server that answered is there with its window, and one whose window this build is outside
/// says so.
#[test]
fn each_server_that_answered_shows_its_window() {
    let url = Url::parse("https://diagnostics.invalid/v1/upload").unwrap();
    let mut headers = HeaderMap::new();
    for (name, value) in [
        (negotiation::PROTOCOL_MIN_HEADER, "2999-01-01"),
        (negotiation::PROTOCOL_MAX_HEADER, "2999-12-31"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    negotiation::observe(&url, &headers);
    let snapshot = of(PathSample::desktop(), TransferTally::default());
    negotiation::forget(&url);
    let server = snapshot
        .servers
        .iter()
        .find(|server| server.origin == "https://diagnostics.invalid")
        .unwrap();
    assert_eq!(server.protocol_min.as_deref(), Some("2999-01-01"));
    assert_eq!(server.outside, Some("protocol_below_window"));
}

/// Counts and bytes, and nothing that names a blob, a session or an asset.
#[test]
fn a_tally_counts_and_names_nothing() {
    let events = TransferEvents::channel(1);
    let chunk = |offset| TransferEvent::ChunkSent {
        blob: "blob-address".into(),
        session_id: "session-id".into(),
        offset,
        len: 10,
    };
    events.emit(|| chunk(0));
    events.emit(|| TransferEvent::ChunkRetried {
        blob: "blob-address".into(),
        session_id: "session-id".into(),
        offset: 0,
        len: 10,
        reason: RetryReason::TransportReset { wait_ms: 5 },
    });
    events.emit(|| chunk(0));
    events.emit(|| TransferEvent::IntegrityRejected {
        blob: "blob-address".into(),
        size: 10,
    });
    let snapshot = of(PathSample::desktop(), events.tally());
    let sent = snapshot.transfers;
    assert_eq!((sent.chunks_sent, sent.bytes_sent), (2, 20));
    assert_eq!(sent.chunk_retries.transport, 1);
    assert_eq!(sent.integrity_rejections, 1);
    let all = format!(
        "{}{}",
        snapshot.to_text(),
        serde_json::to_string(&snapshot).unwrap()
    );
    assert!(!all.contains("blob-address") && !all.contains("session-id"));
}
