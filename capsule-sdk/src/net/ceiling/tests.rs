//! Every answer is cut at its operation's cap, by what it decodes to.

use std::io::Write as _;
use std::sync::Mutex;

use super::*;
use crate::testmock::{MockResponse, MockServer};

/// `len` spaces, gzipped: about a thousandth of what it decodes to, and insignificant in JSON.
fn bomb(len: usize) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    let piece = vec![b' '; 1024 * 1024];
    let mut left = len;
    while left > 0 {
        let now = left.min(piece.len());
        encoder.write_all(&piece[..now]).unwrap();
        left -= now;
    }
    encoder.finish().unwrap()
}

fn gzipped(status: u16, content_type: &str, body: Vec<u8>) -> MockResponse {
    MockResponse::new(status, "Answer")
        .header("Content-Type", content_type)
        .header("Content-Encoding", "gzip")
        .raw_body(body)
}

fn client(server: &MockServer) -> rest::Client {
    rest::Client::with_backend(
        crate::net::backend(crate::net::http_client().unwrap()),
        &server.base_url(),
    )
    .unwrap()
    .with_bearer(secrecy::SecretString::from("t"))
}

fn protocol() -> rest::GetQuotaParamsRequired {
    rest::GetQuotaParamsRequired {
        x_capsule_protocol: crate::net::negotiation::PROTOCOL_VERSION.into(),
    }
}

/// A body of a few kilobytes that decodes past the cap is cut, and is a malformed answer: neither
/// a transport failure nor worth the same request again. A refusal is cut too, for the layers that
/// collect one whole.
#[tokio::test]
async fn a_small_body_that_decodes_past_the_cap_is_cut() {
    let body = bomb(RECORD_BYTES + 1);
    assert!(body.len() < 16 * 1024, "small on the wire: {}", body.len());
    let answer = body.clone();
    let server = MockServer::start(move |_| gzipped(200, "application/json", answer.clone())).await;
    let error = client(&server).get_quota(protocol()).await.unwrap_err();
    assert!(is_over(&error), "{error:?}");
    assert!(matches!(error, rest::Error::Protocol(_)), "{error:?}");
    assert!(!error.is_transient());

    let server = MockServer::start(move |_| gzipped(503, "application/json", body.clone())).await;
    let mut request = http::Request::new(rest::HttpBody::empty());
    *request.uri_mut() = server.base_url().parse().unwrap();
    let refusal = crate::net::backend(crate::net::http_client().unwrap())
        .execute(request)
        .await
        .unwrap();
    assert_eq!(refusal.status(), 503);
    let error = refusal.into_body().collect().await.unwrap_err();
    assert!(is_over(&error), "{error:?}");
}

/// A body at the cap is read, so the cap refuses nothing it allows.
#[tokio::test]
async fn a_body_at_the_cap_is_read() {
    let body = bomb(RECORD_BYTES);
    let server = MockServer::start(move |_| gzipped(200, "application/json", body.clone())).await;
    let error = client(&server).get_quota(protocol()).await.unwrap_err();
    assert!(matches!(error, rest::Error::Decode { .. }), "{error:?}");
}

/// A blob is handed on in pieces its caller counts, so an original larger than any cap passes.
#[tokio::test]
async fn a_streamed_blob_is_not_cut_here() {
    let len = 3 * RECORD_BYTES;
    let server = MockServer::start(move |_| {
        MockResponse::new(200, "OK")
            .header("Content-Type", "application/octet-stream")
            .raw_body(vec![7; len])
    })
    .await;
    let mut body = client(&server)
        .get_blob_stream(
            "aa".repeat(32),
            rest::GetBlobParams::from(rest::GetBlobParamsRequired {
                x_capsule_protocol: crate::net::negotiation::PROTOCOL_VERSION.into(),
            }),
        )
        .await
        .unwrap()
        .into_inner()
        .into_body();
    let mut read = 0;
    while let Some(piece) = body.next().await {
        read += piece.unwrap().len();
    }
    assert_eq!(read, len);
}

/// Every operation has a cap except the two that stream a blob, and one nobody listed has the
/// smaller.
#[test]
fn only_a_streamed_blob_has_no_cap_here() {
    assert_eq!(of(Some(&ops::GET_BLOB)), None);
    assert_eq!(of(Some(&ops::SHARE_BLOB)), None);
    assert_eq!(of(Some(&ops::SYNC_FEED)), Some(LIST_BYTES));
    assert_eq!(of(Some(&ops::LOGIN_USER)), Some(RECORD_BYTES));
    assert_eq!(of(None), Some(RECORD_BYTES));
}

/// The client offers zstd and gzip for an answer it reads whole, and neither for a range, whose
/// offsets name unencoded bytes.
#[tokio::test]
async fn both_codings_are_offered_except_for_a_range() {
    let offered = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&offered);
    let server = MockServer::start(move |request| {
        seen.lock()
            .unwrap()
            .push(request.header("accept-encoding").map(str::to_owned));
        MockResponse::api_error(404, "Not Found", "error.blob.not_found", "no")
    })
    .await;
    let client = client(&server);
    let _ = client.get_quota(protocol()).await;
    let _ = client
        .get_blob_stream(
            "aa".repeat(32),
            rest::GetBlobParams {
                range: Some("bytes=0-9".into()),
                ..rest::GetBlobParams::from(rest::GetBlobParamsRequired {
                    x_capsule_protocol: crate::net::negotiation::PROTOCOL_VERSION.into(),
                })
            },
        )
        .await;
    let offered = offered.lock().unwrap().clone();
    let whole = offered[0].as_deref().unwrap();
    let mut codings: Vec<_> = whole.split(',').map(str::trim).collect();
    codings.sort_unstable();
    assert_eq!(codings, ["gzip", "zstd"]);
    assert_eq!(offered[1].as_deref(), Some("identity"));
}

/// A feed page past the cap is asked for again with fewer entries, so a page of large manifests
/// cannot stop the feed, and one entry that is itself too long is refused without a retry.
#[tokio::test]
async fn a_feed_page_past_the_cap_is_asked_for_shorter() {
    use crate::sync::{SyncConsumer, SyncCursor};

    let body = bomb(LIST_BYTES + 1);
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&sizes);
    let server = MockServer::start(move |request| {
        let size: u32 = request
            .query
            .split('&')
            .find_map(|pair| pair.strip_prefix("page_size="))
            .unwrap()
            .parse()
            .unwrap();
        seen.lock().unwrap().push(size);
        if size > 2 {
            gzipped(200, "application/json", body.clone())
        } else {
            MockResponse::new(200, "OK")
                .json_body(r#"{"entries":[],"next_cursor":"c1","has_more":false}"#)
        }
    })
    .await;
    let consumer = SyncConsumer::with_static_token(&server.base_url(), "t").unwrap();
    consumer.pull(&SyncCursor::start(), 8).await.unwrap();
    assert_eq!(*sizes.lock().unwrap(), [8, 4, 2]);

    let body = bomb(LIST_BYTES + 1);
    let asked = Arc::new(Mutex::new(0));
    let seen = Arc::clone(&asked);
    let server = MockServer::start(move |_| {
        *seen.lock().unwrap() += 1;
        gzipped(200, "application/json", body.clone())
    })
    .await;
    let consumer = SyncConsumer::with_static_token(&server.base_url(), "t").unwrap();
    consumer.pull(&SyncCursor::start(), 1).await.unwrap_err();
    assert_eq!(*asked.lock().unwrap(), 1);
}
