//! Tests for the guest's side of an upload link, against the shared in-process mock server.

use std::io::Cursor;
use std::sync::{Arc, Mutex};

use capsule_core::crypto::keys::DekKeypair;
use capsule_core::drop::seal_drop;
use serde_json::json;

use super::*;
use crate::testmock::{MockRequest, MockResponse, MockServer};

/// A wait a guest was told of, and the code behind it.
type Told = (Duration, Option<String>);

const LINK: UploadLinkId = UploadLinkId([0xA5; 16]);

fn url(root: &str, gate: &str) -> String {
    let key = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(DekKeypair::generate().public_bytes());
    format!("{root}/u/{}#{key}{gate}", LINK.to_hex())
}

#[test]
fn a_link_is_read_whole_or_not_at_all() {
    let whole = url("https://photos.example", "");
    let read = UploadUrl::parse(&whole).expect("a link");
    assert_eq!(read.server(), "https://photos.example");
    assert_eq!(read.link(), LINK);
    assert!(!read.needs_passphrase());
    assert!(!format!("{read:?}").contains("fragment"));

    let gated = url(
        "https://photos.example",
        &format!("~64~1~1~{}", "ab".repeat(32)),
    );
    assert!(UploadUrl::parse(&gated).expect("a link").needs_passphrase());

    for damaged in [
        whole[..whole.len() - 1].to_owned(),
        whole.replace("/u/", "/s/"),
        whole.replace("https", "ftp"),
        whole.split('#').next().expect("a root").to_owned(),
    ] {
        assert!(matches!(
            UploadUrl::parse(&damaged),
            Err(GuestError::NotALink)
        ));
    }
}

/// Send `file` through a server that `respond` plays, and return its requests with the outcome.
async fn send<F>(file: &[u8], respond: F) -> (Vec<MockRequest>, Result<(), GuestError>)
where
    F: Fn(&MockRequest, usize) -> MockResponse + Send + Sync + 'static,
{
    let (seen, outcome, _) = send_timed(file, respond).await;
    (seen, outcome)
}

/// Records the waits instead of making them.
#[derive(Clone, Default)]
struct Waits(Arc<Mutex<Vec<Duration>>>);

impl Sleeper for Waits {
    async fn sleep(&self, wait: Duration) {
        self.0.lock().expect("the waits").push(wait);
    }
}

/// [`send`], and the waits it made between its requests.
async fn send_timed<F>(
    file: &[u8],
    respond: F,
) -> (Vec<MockRequest>, Result<(), GuestError>, Vec<Duration>)
where
    F: Fn(&MockRequest, usize) -> MockResponse + Send + Sync + 'static,
{
    send_announcing(file, respond, Box::new(|_, _| {})).await
}

/// [`send_timed`], telling `notice` of the long waits.
async fn send_announcing<F>(
    file: &[u8],
    respond: F,
    notice: WaitNotice,
) -> (Vec<MockRequest>, Result<(), GuestError>, Vec<Duration>)
where
    F: Fn(&MockRequest, usize) -> MockResponse + Send + Sync + 'static,
{
    let seen: Arc<Mutex<Vec<MockRequest>>> = Arc::default();
    let sink = seen.clone();
    let server = MockServer::start(move |request| {
        let mut seen = sink.lock().expect("the log");
        seen.push(request.clone());
        respond(request, seen.len())
    })
    .await;
    let key = DekKeypair::generate().public_bytes();
    let sealed = seal_drop(file, &key, LINK, "image/jpeg", Some("a.jpg")).expect("it seals");
    let link = UploadUrl::parse(&url(&server.base_url(), "")).expect("a link");
    let waits = Waits::default();
    let DropGuest {
        client,
        link,
        notice,
        ..
    } = DropGuest::new(&link, None)
        .expect("a client")
        .announcing(notice);
    let guest = DropGuest {
        client,
        link,
        verifier: None,
        sleeper: waits.clone(),
        notice,
    };
    let size = sealed.ciphertext.len() as u64;
    let outcome = guest
        .send(
            &sealed.descriptor,
            size,
            &mut Cursor::new(sealed.ciphertext),
        )
        .await;
    let seen = seen.lock().expect("the log").clone();
    let waits = waits.0.lock().expect("the waits").clone();
    (seen, outcome, waits)
}

const OPENED: &str = r#"{"upload_id":"up","suggested_chunk_size":4096}"#;

fn refused(status: u16, code: &str) -> MockResponse {
    let body = json!({
        "type": "about:blank", "title": "refused", "status": status, "code": code,
        "retry_after": 1,
    });
    answer(status, &body.to_string()).header("content-type", "application/problem+json")
}

fn count(seen: &[MockRequest], method: &str) -> usize {
    seen.iter()
        .filter(|request| request.method == method)
        .count()
}

fn answer(status: u16, body: &str) -> MockResponse {
    MockResponse::new(status, "answer").json_body(body)
}

fn status(state: &str, received: usize) -> MockResponse {
    answer(
        200,
        &json!({ "status": state, "received_bytes": received, "total_size": 1_000_000 })
            .to_string(),
    )
}

/// A chunk whose answer a gateway lost is not sent again once the server says it has it, and the
/// file counts as sent only when it is filed.
#[tokio::test]
async fn a_lost_answer_is_asked_about_and_the_file_is_sent_once() {
    let (seen, outcome) = send(b"a photo", |request, nth| {
        match (request.method.as_str(), nth) {
            ("POST", _) => answer(201, r#"{"upload_id":"up","suggested_chunk_size":4096}"#),
            ("PATCH", _) => answer(502, "{}"),
            ("GET", 3) => status("waiting_for_processing", 1_000_000),
            _ => status("completed", 1_000_000),
        }
    })
    .await;
    outcome.expect("the file is filed");
    let methods: Vec<_> = seen.iter().map(|r| r.method.as_str()).collect();
    assert_eq!(methods, ["POST", "PATCH", "GET", "GET"]);
    assert!(seen.iter().all(|r| r.header("authorization").is_none()));
}

#[tokio::test]
async fn a_drop_the_server_would_not_file_is_a_refusal_with_its_code() {
    let (_, outcome) = send(b"a photo", |request, _| match request.method.as_str() {
        "POST" => answer(
            201,
            r#"{"upload_id":"up","suggested_chunk_size":4096}"#,
        ),
        "PATCH" => answer(204, ""),
        _ => answer(
            200,
            r#"{"status":"failed_processing","received_bytes":9,"total_size":9,"error_code":"error.upload.hash_mismatch"}"#,
        ),
    })
    .await;
    let error = outcome.expect_err("the server refused it");
    assert_eq!(error.error_code(), Some("error.upload.hash_mismatch"));
}

/// Every answer the shared classification calls transient is one a chunk is sent again after.
#[tokio::test]
async fn a_chunk_is_sent_again_after_every_retryable_answer() {
    for refusal in [408, 425, 429, 500, 502, 503, 504, 507] {
        let (seen, outcome, waits) = send_timed(b"a photo", move |request, nth| {
            match (request.method.as_str(), nth) {
                ("POST", _) => answer(201, OPENED),
                ("PATCH", 2) => refused(refusal, "error.drop.chunk_unavailable"),
                ("PATCH", _) => answer(204, ""),
                ("GET", 3) => status("uploading", 0),
                _ => status("completed", 1_000_000),
            }
        })
        .await;
        outcome.unwrap_or_else(|error| panic!("{refusal}: {error}"));
        assert_eq!(count(&seen, "PATCH"), 2, "{refusal}");
        assert_eq!(waits.len(), 1, "{refusal}");
    }
}

/// A chunk the server never takes is given up after the class's retries, each spaced by its
/// growing ceiling, and the refusal is what the sender hears.
#[tokio::test]
async fn a_chunk_is_given_up_after_the_classs_retries() {
    let (seen, outcome, waits) =
        send_timed(b"a photo", |request, _| match request.method.as_str() {
            "POST" => answer(201, OPENED),
            "PATCH" => refused(503, "error.drop.chunk_unavailable"),
            _ => status("uploading", 0),
        })
        .await;
    let error = outcome.expect_err("the server never took it");
    assert_eq!(error.error_code(), Some("error.drop.chunk_unavailable"));
    let policy = RetryClass::BulkTransfer.policy();
    assert_eq!(count(&seen, "PATCH"), policy.max_retries as usize + 1);
    assert_eq!(waits.len(), policy.max_retries as usize);
    for (retry, wait) in waits.iter().enumerate() {
        let ceiling = (policy.base_delay * 2_u32.pow(retry as u32)).min(policy.max_delay);
        assert!(*wait <= ceiling, "retry {retry} waited {wait:?}");
    }
}

/// The server's own wait is the least the sender waits, up to the longest one a server is given.
#[tokio::test]
async fn a_chunk_waits_as_long_as_the_server_asks() {
    for (asked, waited) in [("45", 45), ("86400", 300)] {
        let (_, outcome, waits) = send_timed(b"a photo", move |request, nth| {
            match (request.method.as_str(), nth) {
                ("POST", _) => answer(201, OPENED),
                ("PATCH", 2) => {
                    refused(507, "error.drop.storage_full").header("retry-after", asked)
                }
                ("PATCH", _) => answer(204, ""),
                ("GET", 3) => status("uploading", 0),
                _ => status("completed", 1_000_000),
            }
        })
        .await;
        outcome.expect("the second try lands");
        assert_eq!(waits, [Duration::from_secs(waited)]);
    }
}

/// An answer the contract does not declare says how long to wait all the same: a rate limit with a
/// code this build never heard of, and a proxy's own page.
#[tokio::test]
async fn a_chunk_waits_as_long_as_an_undeclared_answer_asks() {
    let page = "<html><body>503 Service Unavailable</body></html>";
    for (code, body) in [(429, ""), (429, page), (503, page), (529, page)] {
        let (seen, outcome, waits) = send_timed(b"a photo", move |request, nth| {
            match (request.method.as_str(), nth) {
                ("POST", _) => answer(201, OPENED),
                ("PATCH", 2) => MockResponse::new(code, "answer")
                    .header("content-type", "text/html")
                    .header("retry-after", "45")
                    .raw_body(body.as_bytes().to_vec()),
                ("PATCH", _) => answer(204, ""),
                ("GET", 3) => status("uploading", 0),
                _ => status("completed", 1_000_000),
            }
        })
        .await;
        outcome.unwrap_or_else(|error| panic!("{code}: {error}"));
        assert_eq!(count(&seen, "PATCH"), 2, "{code}");
        assert_eq!(waits, [Duration::from_secs(45)], "{code} {body}");
    }
}

/// A wait over thirty seconds is told to whoever sends as it begins, with why; a shorter one is
/// not.
#[tokio::test]
async fn a_wait_over_thirty_seconds_is_announced_with_its_reason() {
    for (asked, announced) in [("30", None), ("31", Some(31)), ("86400", Some(300))] {
        let told: Arc<Mutex<Vec<Told>>> = Arc::default();
        let sink = told.clone();
        let (_, outcome, waits) = send_announcing(
            b"a photo",
            move |request, nth| match (request.method.as_str(), nth) {
                ("POST", _) => answer(201, OPENED),
                ("PATCH", 2) => {
                    refused(507, "error.drop.storage_full").header("retry-after", asked)
                }
                ("PATCH", _) => answer(204, ""),
                ("GET", 3) => status("uploading", 0),
                _ => status("completed", 1_000_000),
            },
            Box::new(move |wait, error| {
                let code = error.error_code().map(str::to_owned);
                sink.lock().expect("the notices").push((wait, code));
            }),
        )
        .await;
        outcome.expect("the second try lands");
        assert_eq!(waits.len(), 1, "{asked}");
        let expected: Vec<_> = announced
            .map(|wait| {
                (
                    Duration::from_secs(wait),
                    Some("error.drop.storage_full".to_owned()),
                )
            })
            .into_iter()
            .collect();
        assert_eq!(*told.lock().expect("the notices"), expected, "{asked}");
    }
}

/// A chunk the server is already past is not sent again: the sender goes on from where it is.
#[tokio::test]
async fn an_overlapping_chunk_goes_on_from_the_servers_offset() {
    let (seen, outcome) = send(b"a photo", |request, _| match request.method.as_str() {
        "POST" => answer(201, OPENED),
        "PATCH" => refused(409, "error.drop.chunk_refused"),
        _ => status("completed", 1_000_000),
    })
    .await;
    outcome.expect("the server has it");
    assert_eq!(count(&seen, "PATCH"), 1);
}

/// A refusal that a later request cannot change ends the file at once.
#[tokio::test]
async fn a_final_refusal_of_a_chunk_is_not_retried() {
    let (seen, outcome, waits) =
        send_timed(b"a photo", |request, _| match request.method.as_str() {
            "POST" => answer(201, OPENED),
            _ => refused(400, "error.drop.malformed"),
        })
        .await;
    assert!(matches!(
        outcome,
        Err(GuestError::Refused { status: 400, .. })
    ));
    assert_eq!((count(&seen, "PATCH"), waits.len()), (1, 0));
}

/// A link that is busy is asked again for a moment, and one that asks for a long wait is told to
/// the person at once.
#[tokio::test]
async fn opening_waits_a_moment_and_never_long() {
    let (seen, outcome, waits) = send_timed(b"a photo", |request, nth| {
        match (request.method.as_str(), nth) {
            ("POST", 1) => refused(429, "error.drop.at_capacity").header("retry-after", "2"),
            ("POST", _) => answer(201, OPENED),
            ("PATCH", _) => answer(204, ""),
            _ => status("completed", 1_000_000),
        }
    })
    .await;
    outcome.expect("the second request opens it");
    assert_eq!(count(&seen, "POST"), 2);
    assert_eq!(waits, [Duration::from_secs(2)]);

    let (seen, outcome, waits) = send_timed(b"a photo", |_, _| {
        refused(429, "error.drop.rate_limited").header("retry-after", "3600")
    })
    .await;
    assert!(matches!(
        outcome,
        Err(GuestError::Refused { status: 429, .. })
    ));
    assert_eq!((seen.len(), waits.len()), (1, 0));

    // The gateway may have lost an answer that spent a use of the link.
    let (seen, outcome, _) = send_timed(b"a photo", |_, _| answer(502, "{}")).await;
    assert!(outcome.is_err());
    assert_eq!(seen.len(), 1);
}

/// Every byte is sent and nobody says that the file is kept: the sender is told exactly that,
/// whether the server goes on filing it or stops answering.
#[tokio::test]
async fn a_drop_nobody_confirms_is_unconfirmed() {
    let (_, outcome, waits) = send_timed(b"a photo", |request, _| match request.method.as_str() {
        "POST" => answer(201, OPENED),
        "PATCH" => answer(204, ""),
        _ => status("waiting_for_processing", 1_000_000),
    })
    .await;
    assert!(
        matches!(outcome, Err(GuestError::Unconfirmed)),
        "{outcome:?}"
    );
    let waited: Duration = waits.iter().sum();
    assert!(waited >= Duration::from_mins(30), "{waited:?}");

    let (_, outcome, waits) = send_timed(b"a photo", |request, _| match request.method.as_str() {
        "POST" => answer(201, OPENED),
        "PATCH" => answer(204, ""),
        _ => refused(503, "error.drop.unavailable"),
    })
    .await;
    assert!(
        matches!(outcome, Err(GuestError::Unconfirmed)),
        "{outcome:?}"
    );
    let retries = RetryClass::BulkTransfer.policy().max_retries;
    assert_eq!(waits.len(), retries as usize);
}
