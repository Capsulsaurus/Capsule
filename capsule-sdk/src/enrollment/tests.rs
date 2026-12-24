use std::sync::Mutex;

use serde_json::json;

use super::*;
use crate::auth::{AuthClient, PersistedSession};
use crate::testmock::{MockResponse, MockServer};

const POLL: Duration = Duration::from_millis(5);

fn client_for(server: &MockServer) -> EnrollmentClient {
    let auth = AuthClient::new(&server.base_url()).expect("auth client");
    let session = auth
        .resume(PersistedSession {
            access_token: "access-token".into(),
            refresh_token: "refresh-token".into(),
            access_expires_at_unix: jiff::Timestamp::now().as_second() + 3600,
        })
        .expect("resume session");
    EnrollmentClient::new(session, &server.base_url())
        .expect("a client")
        .polling_every(POLL)
}

/// A mock that answers an issue and a redemption, and each drain with the next of `drains`.
async fn relay(drains: Vec<MockResponse>) -> (MockServer, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (sink, drains) = (Arc::clone(&seen), Mutex::new(VecDeque::from(drains)));
    let server = MockServer::start(move |request| {
        let line = format!("{} {}?{}", request.method, request.path, request.query);
        sink.lock().unwrap().push(line);
        let created =
            |body: serde_json::Value| MockResponse::new(200, "OK").json_body(body.to_string());
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/v1/auth/devices/enroll") => created(json!({
                "code": "full-code",
                "text_fallback": "12345678",
                "channel_id": "the-channel",
                "expires_at": "2026-01-01T00:10:00Z",
            })),
            ("POST", "/v1/auth/devices/enroll/redeem") => created(json!({
                "channel_id": "the-channel",
                "expires_at": "2026-01-01T00:10:00Z",
            })),
            ("GET", _) => drains.lock().unwrap().pop_front().expect("an answer left"),
            _ => MockResponse::new(204, "No Content"),
        }
    })
    .await;
    (server, seen)
}

fn not_found() -> MockResponse {
    problem(404, "error.enrollment.channel_not_found")
}

fn problem(status: u16, code: &str) -> MockResponse {
    let body = json!({ "type": "about:blank", "title": "t", "status": status, "code": code });
    let mut response =
        MockResponse::new(status, "Refused").header("Content-Type", "application/problem+json");
    response.body = body.to_string().into_bytes();
    if status == 429 {
        response = response.header("Retry-After", "1");
    }
    response
}

fn payloads(payloads: &[&EnrollmentPayload]) -> MockResponse {
    let encoded: Vec<_> = payloads
        .iter()
        .map(|payload| payload.encode().expect("a payload encodes"))
        .collect();
    MockResponse::new(200, "OK").json_body(json!({ "payloads": encoded }).to_string())
}

/// Until the other device redeems the code there is no channel, and a `404` means wait. The relay
/// may hand over several messages at once, and they come out one by one.
#[tokio::test]
async fn the_issuer_waits_for_the_code_to_be_redeemed_and_reads_messages_in_order() {
    let (first, second) = (EnrollmentPayload::Confirmed, EnrollmentPayload::Done);
    let (server, seen) = relay(vec![
        not_found(),
        problem(429, "error.enrollment.rate_limited"),
        payloads(&[]),
        payloads(&[&first, &second]),
    ])
    .await;
    let mut issued = client_for(&server).issue().await.unwrap();
    assert_eq!(
        (issued.code.as_str(), issued.text_fallback.as_str()),
        ("full-code", "12345678")
    );
    assert_eq!(issued.channel.receive().await.unwrap(), first);
    assert_eq!(issued.channel.receive().await.unwrap(), second);
    issued.channel.close().await;
    let seen = seen.lock().unwrap();
    assert!(
        seen[1].contains("the-channel") && seen[1].contains("to_initiator"),
        "{seen:?}"
    );
    assert!(seen.last().unwrap().starts_with("DELETE"), "{seen:?}");
}

/// Once it answered, a channel that is not found is over, and so is one the other side left.
#[tokio::test]
async fn a_channel_that_is_gone_ends_the_ceremony() {
    for last in [not_found(), payloads(&[&EnrollmentPayload::Stopped])] {
        let (server, _) = relay(vec![last]).await;
        let mut channel = client_for(&server).redeem(" 12345678 ").await.unwrap();
        assert!(matches!(
            channel.receive().await,
            Err(EnrollmentError::Closed)
        ));
    }
}

#[tokio::test]
async fn a_message_that_is_none_and_a_silent_device_are_told_apart() {
    let garbage = MockResponse::new(200, "OK").json_body(json!({ "payloads": ["%%"] }).to_string());
    let (server, _) = relay(vec![garbage, payloads(&[])]).await;
    let mut channel = client_for(&server).redeem("12345678").await.unwrap();
    assert!(matches!(
        channel.receive().await,
        Err(EnrollmentError::Payload(_))
    ));
    channel.deadline = Instant::now();
    assert!(matches!(
        channel.receive().await,
        Err(EnrollmentError::TimedOut)
    ));
}
