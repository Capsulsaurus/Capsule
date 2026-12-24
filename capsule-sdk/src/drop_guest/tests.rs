//! Tests for the guest's side of an upload link, against the shared in-process mock server.

use std::io::Cursor;
use std::sync::{Arc, Mutex};

use capsule_core::crypto::keys::DekKeypair;
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::drop::seal_drop;
use serde_json::json;

use super::*;
use crate::testmock::{MockRequest, MockResponse, MockServer};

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
    let guest = DropGuest::new(&link, None).expect("a client");
    let size = sealed.ciphertext.len() as u64;
    let outcome = guest
        .send(
            &sealed.descriptor,
            size,
            &mut Cursor::new(sealed.ciphertext),
        )
        .await;
    let seen = seen.lock().expect("the log").clone();
    (seen, outcome)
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
