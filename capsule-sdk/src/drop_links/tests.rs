//! Tests for the upload-link client, against the shared in-process mock server
//! ([`crate::testmock`]).

use std::sync::{Arc, Mutex};

use capsule_core::crypto::keys::{DekKeypair, MasterKey, SealedSecretKind};
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::drop::PassphraseVerifier;
use capsule_i18n::error_codes;
use uuid::Uuid;

use super::*;
use crate::auth::{AuthClient, PersistedSession};
use crate::testmock::{MockRequest, MockResponse, MockServer};

const FAST: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

fn link(passphrase: Option<&str>) -> UploadLink {
    let link_id = UploadLinkId([0xA5; 16]);
    let drop_key = DekKeypair::generate();
    UploadLink {
        link_id,
        drop_pubkey: drop_key.public_bytes(),
        sealed_drop_key: SealedSecret::seal(
            &MasterKey::generate(),
            SealedSecretKind::DropKey,
            Uuid::from_bytes(link_id.0),
            drop_key.to_seed_bytes().as_slice(),
        ),
        caps: LinkCaps {
            max_file_count: Some(3),
            ..LinkCaps::default()
        },
        passphrase: passphrase.map(|text| PassphraseVerifier::derive(text, FAST).unwrap()),
    }
}

/// A mock that records every request and answers with `respond`, and a client over it.
async fn recording<F>(respond: F) -> (MockServer, DropLinkClient, Arc<Mutex<Vec<MockRequest>>>)
where
    F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
{
    let seen: Arc<Mutex<Vec<MockRequest>>> = Arc::default();
    let sink = seen.clone();
    let server = MockServer::start(move |req| {
        sink.lock().unwrap().push(req.clone());
        respond(req)
    })
    .await;
    let session = AuthClient::new(&server.base_url())
        .unwrap()
        .resume(PersistedSession {
            access_token: "test-access".to_owned().into(),
            refresh_token: "test-refresh".to_owned().into(),
            access_expires_at_unix: jiff::Timestamp::now().as_second() + 3_600,
        })
        .unwrap();
    let client = DropLinkClient::new(session, &server.base_url()).unwrap();
    (server, client, seen)
}

fn problem(status: u16, reason: &str, code: &str) -> MockResponse {
    let mut response =
        MockResponse::new(status, reason).header("Content-Type", "application/problem+json");
    response.body = format!(
        r#"{{"type":"about:blank","title":{reason:?},"status":{status},"detail":"refused","code":{code:?}}}"#
    )
    .into_bytes();
    response
}

#[tokio::test]
async fn provisioning_sends_the_sealed_key_and_nothing_only_a_guest_needs() {
    let link = link(Some("open sesame"));
    let id = link.link_id.to_hex();
    let (_server, client, seen) = recording(move |_| {
        MockResponse::new(201, "Created").json_body(format!(r#"{{"opaque_id":"{id}"}}"#))
    })
    .await;
    client.provision(&link).await.unwrap();

    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(
        (request.method.as_str(), request.path.as_str()),
        ("POST", "/v1/drops/links")
    );
    assert_eq!(request.header("authorization"), Some("Bearer test-access"));
    let body = String::from_utf8(request.body.clone()).unwrap();
    let gate = link.passphrase.as_ref().unwrap();
    assert!(body.contains(&BASE64.encode(link.sealed_drop_key.to_bytes())));
    assert!(body.contains(&BASE64.encode(gate.verifier)));
    // The fragment is the public half and the salt; neither is the server's to know.
    let fragment = link.fragment();
    let (key, _) = fragment.split_once('~').unwrap();
    assert!(!body.contains(key), "{body}");
    assert!(!body.contains(&BASE64.encode(&link.drop_pubkey)), "{body}");
    assert!(!body.contains(&BASE64.encode(gate.salt)), "{body}");
}

#[tokio::test]
async fn a_confirmation_of_another_link_is_not_success() {
    let (_server, client, _) = recording(|_| {
        MockResponse::new(201, "Created")
            .json_body(format!(r#"{{"opaque_id":"{}"}}"#, "0".repeat(32)))
    })
    .await;
    let error = client.provision(&link(None)).await.unwrap_err();
    assert!(matches!(error, DropLinkError::BadAnswer(_)), "{error:?}");
}

#[tokio::test]
async fn a_listed_link_carries_what_restores_it() {
    let link = link(None);
    let record = serde_json::json!({ "links": [{
        "opaque_id": link.link_id.to_hex(),
        "crypto_suite_id": CRYPTO_SUITE_ID,
        "created_at": "2026-01-01T00:00:00Z",
        "max_file_count": 3,
        "single_use": false,
        "has_passphrase": false,
        "used_bytes": 7,
        "used_files": 1,
        "sealed_drop_key": BASE64.encode(link.sealed_drop_key.to_bytes()),
    }]})
    .to_string();
    let (_server, client, seen) =
        recording(move |_| MockResponse::new(200, "OK").json_body(record.clone())).await;
    let links = client.list().await.unwrap();
    assert_eq!(seen.lock().unwrap()[0].path, "/v1/drops/links");
    assert_eq!(
        links,
        [ProvisionedLink {
            link: link.link_id,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            revoked_at: None,
            caps: link.caps,
            has_passphrase: false,
            used_bytes: 7,
            used_files: 1,
            sealed_drop_key: ListedDropKey::Sealed(link.sealed_drop_key),
        }]
    );
}

/// A key this build cannot read, such as one sealed for a recipient a later version adds, says
/// nothing about the other links, or about the id its own link is revoked by.
#[tokio::test]
async fn a_listed_key_that_does_not_decode_hides_no_link() {
    let good = link(None).sealed_drop_key;
    let record = |id: u8, key: Option<String>| {
        serde_json::json!({
            "opaque_id": format!("{id:02x}").repeat(16),
            "crypto_suite_id": CRYPTO_SUITE_ID,
            "created_at": "2026-01-01T00:00:00Z",
            "single_use": false,
            "has_passphrase": false,
            "used_bytes": 0,
            "used_files": 0,
            "sealed_drop_key": key,
        })
    };
    let body = serde_json::json!({ "links": [
        record(1, Some(BASE64.encode(b"not a record"))),
        record(2, Some("not base64!".to_owned())),
        record(3, None),
        record(4, Some(BASE64.encode(good.to_bytes()))),
    ]})
    .to_string();
    let (_server, client, _) =
        recording(move |_| MockResponse::new(200, "OK").json_body(body.clone())).await;
    let links = client.list().await.expect("every link is listed");
    let listed: Vec<_> = links
        .into_iter()
        .map(|listed| (listed.link, listed.sealed_drop_key))
        .collect();
    assert_eq!(
        listed,
        [
            (UploadLinkId([1; 16]), ListedDropKey::Unreadable),
            (UploadLinkId([2; 16]), ListedDropKey::Unreadable),
            (UploadLinkId([3; 16]), ListedDropKey::Absent),
            (UploadLinkId([4; 16]), ListedDropKey::Sealed(good)),
        ]
    );
}

#[tokio::test]
async fn a_revoke_names_the_link_and_a_refusal_keeps_its_code() {
    let (_server, client, seen) = recording(|_| MockResponse::new(204, "No Content")).await;
    client.revoke(UploadLinkId([0xA5; 16])).await.unwrap();
    {
        let requests = seen.lock().unwrap();
        assert_eq!(requests[0].method, "DELETE");
        assert_eq!(
            requests[0].path,
            format!("/v1/drops/links/{}", "a5".repeat(16))
        );
    }

    let (_server, client, _) =
        recording(|_| problem(503, "Service Unavailable", error_codes::DROP_UNAVAILABLE)).await;
    let error = client.revoke(UploadLinkId([0xA5; 16])).await.unwrap_err();
    assert!(
        matches!(error, DropLinkError::Refused { status: 503, .. }),
        "{error:?}"
    );
    assert_eq!(error.error_code(), Some(error_codes::DROP_UNAVAILABLE));
}

#[test]
fn the_url_puts_the_drop_key_in_the_fragment() {
    let link = link(Some("open sesame"));
    let url = upload_url("https://capsule.example.com/", &link);
    let (path, fragment) = url.split_once('#').unwrap();
    assert_eq!(
        path,
        format!("https://capsule.example.com/u/{}", "a5".repeat(16))
    );
    assert_eq!(fragment, link.fragment());
}
