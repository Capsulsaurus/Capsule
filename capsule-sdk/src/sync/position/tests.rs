use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::*;
use crate::testmock::{MockResponse, MockServer};

/// A page of one album at `epoch`, listing the entries numbered `seqs`.
fn page(epoch: u64, seqs: &[u64], next: &str, more: bool) -> MockResponse {
    let entries: Vec<_> = seqs
        .iter()
        .map(|seq| {
            serde_json::json!({
                "album_id": "album", "asset_id": format!("asset-{seq}"), "sync_seq": seq,
                "protocol_version": "2026-01-01", "change": "created", "manifest_cbor": "oA==",
                "blobs": [], "derivative_manifests": [], "original_held": true,
                "changed_at": "2026-01-01T00:00:00Z",
            })
        })
        .collect();
    let body = serde_json::json!({
        "entries": entries, "next_cursor": next, "has_more": more, "sync_epoch": epoch,
    });
    MockResponse::new(200, "OK").json_body(body.to_string())
}

fn stale(epoch: u64) -> MockResponse {
    let body = serde_json::json!({
        "type": "about:blank", "title": "Stale", "status": 409,
        "code": "error.sync.cursor_stale", "sync_epoch": epoch,
    });
    MockResponse::new(409, "Conflict").json_body(body.to_string())
}

/// A feed answering each cursor with what `answers` holds for it; the start is the empty cursor.
struct Feed {
    answers: Arc<Mutex<HashMap<String, MockResponse>>>,
    consumer: SyncConsumer,
    _server: MockServer,
}

async fn feed() -> Feed {
    let answers: Arc<Mutex<HashMap<String, MockResponse>>> = Arc::default();
    let served = answers.clone();
    let server = MockServer::start(move |request| {
        let cursor = request
            .query
            .split('&')
            .find_map(|pair| pair.strip_prefix("cursor="))
            .unwrap_or("");
        served.lock().unwrap()[cursor].clone()
    })
    .await;
    Feed {
        consumer: SyncConsumer::with_static_token(&server.base_url(), "token").unwrap(),
        answers,
        _server: server,
    }
}

impl Feed {
    fn at(&self, cursor: &str, answer: MockResponse) {
        self.answers
            .lock()
            .unwrap()
            .insert(cursor.to_owned(), answer);
    }

    /// Pull from the position `kept` encodes, as a client that restarts between pages does.
    async fn pull(&self, kept: &mut Vec<u8>) -> Result<Pulled, SyncError> {
        let mut position = SyncPosition::decode(kept).expect("a position");
        let answer = position.pull(&self.consumer, 10).await;
        let after = position.encode();
        if answer.is_err() {
            assert_eq!(
                SyncPosition::decode(&after).unwrap().encode(),
                SyncPosition::decode(kept).unwrap().encode(),
                "a refused page moves nothing"
            );
        }
        *kept = after;
        answer
    }
}

/// The marks and the epoch outlive the process: a page the client has seen is refused, and so is
/// an epoch that does not rise, whichever way the server says it.
#[tokio::test]
async fn an_older_page_or_epoch_is_refused_after_a_restart() {
    let feed = feed().await;
    feed.at("", page(3, &[1, 2], "c1", true));
    let mut kept = Vec::new();
    assert!(!feed.pull(&mut kept).await.expect("the first page").resync);

    feed.at("c1", page(3, &[2], "c2", false));
    let refused = feed.pull(&mut kept).await;
    assert!(matches!(
        refused,
        Err(SyncError::Rewind { high_water: 2, .. })
    ));
    for older in [page(2, &[9], "c2", false), stale(3), stale(0)] {
        feed.at("c1", older);
        let refused = feed.pull(&mut kept).await;
        assert!(matches!(
            refused,
            Err(SyncError::EpochNotAdvanced { held: 3, .. })
        ));
    }

    feed.at("c1", page(3, &[3], "c2", false));
    assert!(!feed.pull(&mut kept).await.expect("the next page").resync);
}

/// A higher epoch starts the feed over, and every page until its end says it is a resync, over a
/// restart too.
#[tokio::test]
async fn a_higher_epoch_resyncs_from_the_start_to_the_end_of_the_feed() {
    let feed = feed().await;
    feed.at("", page(1, &[8], "c1", false));
    let mut kept = Vec::new();
    feed.pull(&mut kept).await.expect("the first page");

    feed.at("c1", stale(2));
    feed.at("", page(2, &[1], "r1", true));
    feed.at("r1", page(2, &[2], "r2", false));
    feed.at("r2", page(2, &[3], "r3", false));
    for (seq, resync) in [(1, true), (2, true), (3, false)] {
        let pulled = feed.pull(&mut kept).await.expect("a page");
        assert_eq!(pulled.page.entries[0].sync_seq, seq);
        assert_eq!(pulled.resync, resync, "entry {seq}");
    }

    // A server that calls the start stale too is not followed round.
    feed.at("r3", stale(4));
    feed.at("", stale(5));
    let refused = feed.pull(&mut kept).await;
    assert!(matches!(refused, Err(SyncError::StaleCursor { served: 5 })));
}

/// What is not a position is refused, never read as the feed's start.
#[test]
fn bytes_that_are_not_a_position_are_refused() {
    let mut other = capsule_core::cbor::from_slice::<Encoded>(&SyncPosition::default().encode())
        .expect("encodes");
    other.version = POSITION_VERSION + 1;
    let other = capsule_core::cbor::to_canonical_vec(&other).unwrap();
    for bytes in [b"a server cursor".as_slice(), &other] {
        SyncPosition::decode(bytes).expect_err("refused");
    }
}
