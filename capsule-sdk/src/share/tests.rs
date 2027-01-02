//! Tests for the share-link client (#622), against the shared in-process mock server
//! ([`crate::testmock`]) replaying the `POST /v1/shares` and `DELETE /v1/shares/{opaque_id}`
//! wire, problem documents included.
//!
//! | Case | Guarantee |
//! | --- | --- |
//! | `the_request_carries_the_publication_and_never_the_fragment` | the body is the publication's fields, and the URL secret never reaches the server |
//! | `a_passphrase_link_sends_its_wrapped_secret_as_base64` | the wrapped scope rides as the bytes `/wrapped-secret` serves back |
//! | `issue_posts_the_body_with_the_bearer` | the generated operation's method, path, credential and handshake |
//! | `a_malformed_refusal_carries_its_code` / `an_unavailable_store_carries_its_code` / `a_forbidden_issue_is_unauthorized` | refusals are switchable by code |
//! | `an_echo_for_another_link_is_refused` | the server cannot confirm a link this client did not send |
//! | `revoke_deletes_the_link` / `a_refused_revoke_carries_its_code` | the revoke path |
//! | `the_list_is_read_page_by_page` / `a_list_that_cannot_be_read_whole_is_refused` | every page is asked for, and a broken one is never a shorter list |
//! | `every_declared_list_refusal_maps_to_its_class` | as for issue and revoke |
//! | `the_url_puts_the_secret_in_the_fragment` | the recipient URL's shape |
//! | `every_declared_issue_refusal_maps_to_its_class` / `every_declared_revoke_refusal_maps_to_its_class` | each documented status lands in its `ShareError` variant with its code |
//! | `a_session_that_cannot_mint_a_bearer_is_unauthorized` | a dead session is an auth failure, and nothing reaches the share routes |
//! | `an_unreachable_server_is_a_transport_failure` | a refused connection is not read as an auth failure |
//! | `an_undeclared_status_is_unexpected` | a status the document does not declare keeps its number |

use std::sync::{Arc, Mutex};

use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::sharing::{
    HiddenAssets, LinkKeys, ScopeKind, ScopeMaterial, ShareLinkId, ShareScope, encapsulate_scope,
    generate_opaque_id, publish_share,
};
use capsule_i18n::error_codes;
use uuid::Uuid;

use super::*;
use crate::auth::{AuthClient, PersistedSession};
use crate::testmock::{MockRequest, MockResponse, MockServer};

fn fast() -> Argon2Params {
    Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    }
}

/// A link over one asset, behind `passphrase` when given, and what publishing it yields.
fn published(passphrase: Option<&str>) -> (ShareLink, SharePublication) {
    let file_id = Uuid::now_v7();
    let material = ScopeMaterial {
        kind: ScopeKind::Asset,
        file_keys: std::collections::BTreeMap::from([(file_id, [0x42; 32].into())]),
    };
    let opaque_id = generate_opaque_id();
    let keys = LinkKeys::generate();
    let wrapped_scope =
        encapsulate_scope(&material, &keys.secret, &opaque_id, passphrase, fast()).unwrap();
    let expires_at = Some("2100-01-01T00:00:00Z".to_owned());
    let asset = capsule_core::sharing::SharedAsset {
        asset_id: file_id,
        content_hash: capsule_core::crypto::hash::hash_bytes(b"ciphertext"),
        content_type: "image/jpeg".to_owned(),
        size: 10,
        key_epoch: 0,
        nonce_prefix: [0x07; capsule_core::crypto::encryption::NONCE_PREFIX_LEN],
        sidecar: None,
    };
    let publication = publish_share(
        &wrapped_scope,
        &keys,
        &opaque_id,
        expires_at.clone(),
        vec![asset],
    )
    .unwrap();
    let link = ShareLink {
        link_id: ShareLinkId(Uuid::now_v7()),
        opaque_id,
        scope: ShareScope::Asset(file_id),
        hidden: HiddenAssets::LeftOut,
        keys,
        wrapped_scope,
        expires_at,
    };
    (link, publication)
}

/// An hour before the link of [`published`] expires, less half a second.
fn an_hour_before_the_expiry() -> jiff::Timestamp {
    "2099-12-31T23:00:00.5Z".parse().unwrap()
}

fn session_for(base: &str) -> Session {
    AuthClient::new(base)
        .unwrap()
        .resume(PersistedSession {
            access_token: "test-access".to_owned().into(),
            refresh_token: "test-refresh".to_owned().into(),
            access_expires_at_unix: crate::testmock::FAR_FUTURE_UNIX,
        })
        .unwrap()
}

/// Start a mock that records every request and answers with `respond`, and a client over it.
async fn recording<F>(respond: F) -> (MockServer, ShareClient, Arc<Mutex<Vec<MockRequest>>>)
where
    F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
{
    let seen: Arc<Mutex<Vec<MockRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let server = MockServer::start(move |req| {
        sink.lock().unwrap().push(req.clone());
        respond(req)
    })
    .await;
    let client = ShareClient::new(session_for(&server.base_url()), &server.base_url()).unwrap();
    (server, client, seen)
}

/// A problem document as the server renders it.
fn problem(status: u16, reason: &str, code: &str) -> MockResponse {
    let mut response =
        MockResponse::new(status, reason).header("Content-Type", "application/problem+json");
    response.body = format!(
        r#"{{"type":"about:blank","title":{reason:?},"status":{status},"detail":"refused","code":{code:?}}}"#
    )
    .into_bytes();
    response
}

/// A session whose access token has expired and whose refresh the server refuses.
fn dead_session_for(base: &str) -> Session {
    AuthClient::new(base)
        .unwrap()
        .resume(PersistedSession {
            access_token: "test-access".to_owned().into(),
            refresh_token: "test-refresh".to_owned().into(),
            access_expires_at_unix: crate::testmock::LONG_PAST_UNIX,
        })
        .unwrap()
}

/// A `401` whose code is not the access-token refusal, so the client neither refreshes nor
/// replays it.
const REFUSED_CREDENTIAL: &str = "error.auth.invalid_credentials";

/// A refusal as the server renders it: a coded problem, or a bare status where `code` is `None`.
fn refusal_response(status: u16, reason: &str, code: Option<&str>) -> MockResponse {
    code.map_or_else(
        || MockResponse::new(status, reason),
        |code| problem(status, reason, code),
    )
}

/// One declared refusal, and the `ShareError` class it must land in.
type RefusalCase = (
    u16,
    &'static str,
    Option<&'static str>,
    fn(&ShareError) -> bool,
);

fn created(opaque_id: &str) -> MockResponse {
    MockResponse::new(201, "Created").json_body(format!(r#"{{"opaque_id":"{opaque_id}"}}"#))
}

#[test]
fn the_request_carries_the_publication_and_never_the_fragment() {
    let (mut link, publication) = published(None);
    let now = an_hour_before_the_expiry();
    let request = issue_request(&link, &publication, now).unwrap();
    assert_eq!(request.opaque_id, link.opaque_id_hex());
    assert_eq!(request.metadata_hash, publication.metadata_hash.to_hex());
    assert_eq!(
        request.serves,
        publication
            .serves
            .iter()
            .map(capsule_core::crypto::hash::Hash32::to_hex)
            .collect::<Vec<_>>()
    );
    assert_eq!(request.serves[0], request.metadata_hash);
    assert_eq!(request.wrapped_secret, rest::Nullable::Absent);
    assert_eq!(request.expires_in, rest::Nullable::Value(3599));
    let record = BASE64.decode(&request.metadata_blob).unwrap();
    assert_eq!(record, publication.metadata_blob);

    let wire = serde_json::to_string(&request).unwrap();
    assert!(
        !wire.contains(&link.fragment_hex()),
        "the fragment secret must never reach the server"
    );

    // An expiry nobody can read is refused, never sent as a link that lives forever.
    link.expires_at = Some("next tuesday".to_owned());
    assert!(matches!(
        issue_request(&link, &publication, now),
        Err(ShareError::BadExpiry(_))
    ));
}

#[test]
fn a_passphrase_link_sends_its_wrapped_secret_as_base64() {
    let (link, publication) = published(Some("hunter2"));
    let request = issue_request(&link, &publication, an_hour_before_the_expiry()).unwrap();
    let sent = BASE64
        .decode(
            request
                .wrapped_secret
                .into_option()
                .expect("a wrapped secret"),
        )
        .unwrap();
    assert_eq!(Some(sent), publication.wrapped_secret);
}

#[tokio::test]
async fn issue_posts_the_body_with_the_bearer() {
    let (link, publication) = published(None);
    let id = link.opaque_id_hex();
    let (_server, client, seen) = recording(move |_| created(&id)).await;
    client.issue(&link, &publication).await.unwrap();

    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/shares");
    assert_eq!(request.header("authorization"), Some("Bearer test-access"));
    assert_eq!(
        request.header("x-capsule-protocol"),
        Some(capsule_core::crypto::primitives::PROTOCOL_VERSION)
    );
    let body: rest::types::IssueShareRequest = serde_json::from_slice(&request.body).unwrap();
    let mut expected = issue_request(&link, &publication, an_hour_before_the_expiry()).unwrap();
    // The client counts the seconds left on its own clock.
    expected.expires_in = body.expires_in;
    assert!(body.expires_in.is_value());
    assert_eq!(body, expected);
}

#[tokio::test]
async fn a_malformed_refusal_carries_its_code() {
    let (link, publication) = published(None);
    let (_server, client, _) =
        recording(|_| problem(400, "Bad Request", error_codes::SHARE_MALFORMED)).await;
    let error = client.issue(&link, &publication).await.unwrap_err();
    assert!(matches!(error, ShareError::Malformed { .. }), "{error:?}");
    assert_eq!(error.error_code(), Some(error_codes::SHARE_MALFORMED));
}

#[tokio::test]
async fn an_unavailable_store_carries_its_code() {
    let (link, publication) = published(None);
    let (_server, client, _) =
        recording(|_| problem(503, "Service Unavailable", error_codes::SHARE_UNAVAILABLE)).await;
    let error = client.issue(&link, &publication).await.unwrap_err();
    assert!(matches!(error, ShareError::Unavailable { .. }), "{error:?}");
    assert_eq!(error.error_code(), Some(error_codes::SHARE_UNAVAILABLE));
}

/// A `408` is a body that stalled on the way in: the same issue re-sent later lands, so it is
/// the transient `Unavailable`, not an unexpected status.
#[tokio::test]
async fn a_stalled_issue_is_unavailable() {
    let (link, publication) = published(None);
    let (_server, client, _) =
        recording(|_| problem(408, "Request Timeout", error_codes::REQUEST_TIMEOUT)).await;
    let error = client.issue(&link, &publication).await.unwrap_err();
    assert!(matches!(error, ShareError::Unavailable { .. }), "{error:?}");
    assert_eq!(error.error_code(), Some(error_codes::REQUEST_TIMEOUT));
}

#[tokio::test]
async fn a_forbidden_issue_is_unauthorized() {
    let (link, publication) = published(None);
    let (_server, client, _) =
        recording(|_| problem(403, "Forbidden", "error.auth.forbidden")).await;
    let error = client.issue(&link, &publication).await.unwrap_err();
    assert!(
        matches!(error, ShareError::Unauthorized { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn an_echo_for_another_link_is_refused() {
    let (link, publication) = published(None);
    let (_server, client, _) = recording(|_| created(&"0".repeat(32))).await;
    let error = client.issue(&link, &publication).await.unwrap_err();
    assert!(matches!(error, ShareError::WrongEcho { .. }), "{error:?}");
}

#[tokio::test]
async fn revoke_deletes_the_link() {
    let (link, _) = published(None);
    let (_server, client, seen) = recording(|_| MockResponse::new(204, "No Content")).await;
    client.revoke(&link.opaque_id_hex()).await.unwrap();

    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "DELETE");
    assert_eq!(
        requests[0].path,
        format!("/v1/shares/{}", link.opaque_id_hex())
    );
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer test-access")
    );
}

#[tokio::test]
async fn a_refused_revoke_carries_its_code() {
    let (_server, client, _) =
        recording(|_| problem(503, "Service Unavailable", error_codes::SHARE_UNAVAILABLE)).await;
    let error = client.revoke(&"a".repeat(32)).await.unwrap_err();
    assert_eq!(error.error_code(), Some(error_codes::SHARE_UNAVAILABLE));
}

#[tokio::test]
async fn every_declared_issue_refusal_maps_to_its_class() {
    let cases: [RefusalCase; 5] = [
        (401, "Unauthorized", Some(REFUSED_CREDENTIAL), |e| {
            matches!(e, ShareError::Unauthorized { .. })
        }),
        (
            415,
            "Unsupported Media Type",
            Some(error_codes::REQUEST_UNSUPPORTED_MEDIA_TYPE),
            |e| matches!(e, ShareError::Malformed { .. }),
        ),
        (
            422,
            "Unprocessable Entity",
            Some(error_codes::REQUEST_UNPROCESSABLE),
            |e| matches!(e, ShareError::Malformed { .. }),
        ),
        (
            426,
            "Upgrade Required",
            Some(error_codes::PROTOCOL_VERSION_UNSUPPORTED),
            |e| matches!(e, ShareError::UpgradeRequired(_)),
        ),
        (
            413,
            "Payload Too Large",
            Some(error_codes::REQUEST_TOO_LARGE),
            |e| matches!(e, ShareError::Unexpected { status: 413, .. }),
        ),
    ];
    for (status, reason, code, expected) in cases {
        let (link, publication) = published(None);
        let (_server, client, seen) =
            recording(move |_| refusal_response(status, reason, code)).await;
        let error = client.issue(&link, &publication).await.unwrap_err();
        assert!(expected(&error), "{status}: {error:?}");
        assert_eq!(error.error_code(), code, "{status}");
        assert_eq!(seen.lock().unwrap().len(), 1, "{status} is not replayed");
    }
}

/// A bodyless `413` — a server from before the contract coded it, or a proxy refusing the body —
/// still lands in the refusal map's `413` class with the transport's code, not as a wire failure.
#[tokio::test]
async fn a_bodyless_413_still_maps_to_its_class() {
    let (link, publication) = published(None);
    let (_server, client, _) =
        recording(|_| refusal_response(413, "Payload Too Large", None)).await;
    let error = client.issue(&link, &publication).await.unwrap_err();
    assert!(
        matches!(error, ShareError::Unexpected { status: 413, .. }),
        "{error:?}"
    );
    assert_eq!(error.error_code(), Some(error_codes::REQUEST_TOO_LARGE));

    let (_server, client, _) =
        recording(|_| refusal_response(413, "Payload Too Large", None)).await;
    let error = client.revoke(&"a".repeat(32)).await.unwrap_err();
    assert!(
        matches!(error, ShareError::Unexpected { status: 413, .. }),
        "{error:?}"
    );
    assert_eq!(error.error_code(), Some(error_codes::REQUEST_TOO_LARGE));
}

#[tokio::test]
async fn every_declared_revoke_refusal_maps_to_its_class() {
    let cases: [RefusalCase; 5] = [
        (
            400,
            "Bad Request",
            Some(error_codes::SHARE_MALFORMED),
            |e| matches!(e, ShareError::Malformed { .. }),
        ),
        (401, "Unauthorized", Some(REFUSED_CREDENTIAL), |e| {
            matches!(e, ShareError::Unauthorized { .. })
        }),
        (
            403,
            "Forbidden",
            Some(error_codes::REQUEST_FORBIDDEN),
            |e| matches!(e, ShareError::Unauthorized { .. }),
        ),
        (
            426,
            "Upgrade Required",
            Some(error_codes::PROTOCOL_VERSION_UNSUPPORTED),
            |e| matches!(e, ShareError::UpgradeRequired(_)),
        ),
        (
            413,
            "Payload Too Large",
            Some(error_codes::REQUEST_TOO_LARGE),
            |e| matches!(e, ShareError::Unexpected { status: 413, .. }),
        ),
    ];
    for (status, reason, code, expected) in cases {
        let (_server, client, seen) =
            recording(move |_| refusal_response(status, reason, code)).await;
        let error = client.revoke(&"a".repeat(32)).await.unwrap_err();
        assert!(expected(&error), "{status}: {error:?}");
        assert_eq!(error.error_code(), code, "{status}");
        assert_eq!(seen.lock().unwrap().len(), 1, "{status} is not replayed");
    }
}

#[tokio::test]
async fn a_session_that_cannot_mint_a_bearer_is_unauthorized() {
    let (link, publication) = published(None);
    let seen: Arc<Mutex<Vec<MockRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    // Every request, the session's refresh included, is refused.
    let server = MockServer::start(move |req| {
        sink.lock().unwrap().push(req.clone());
        problem(401, "Unauthorized", error_codes::REQUEST_UNAUTHENTICATED)
    })
    .await;
    let client =
        ShareClient::new(dead_session_for(&server.base_url()), &server.base_url()).unwrap();

    let error = client.issue(&link, &publication).await.unwrap_err();
    assert!(
        matches!(error, ShareError::Unauthorized { code: None }),
        "a dead session must reach the caller as an auth failure, got {error:?}"
    );
    let error = client.revoke(&link.opaque_id_hex()).await.unwrap_err();
    assert!(
        matches!(error, ShareError::Unauthorized { code: None }),
        "{error:?}"
    );
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .all(|request| !request.path.starts_with("/v1/shares")),
        "nothing reaches the share routes without a bearer"
    );
}

#[tokio::test]
async fn an_unreachable_server_is_a_transport_failure() {
    // Bind, read the port, then drop the listener: the address now refuses connections.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    crate::net::negotiation::forget_addr(listener.local_addr().unwrap());
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let base = format!("http://{addr}");
    // The access token is still valid, so the session never needs the dead origin.
    let client = ShareClient::new(session_for(&base), &base).unwrap();

    let (link, publication) = published(None);
    let error = client.issue(&link, &publication).await.unwrap_err();
    assert!(matches!(error, ShareError::Transport(_)), "{error:?}");
    assert_eq!(error.error_code(), None);
    let error = client.revoke(&link.opaque_id_hex()).await.unwrap_err();
    assert!(matches!(error, ShareError::Transport(_)), "{error:?}");
}

#[tokio::test]
async fn an_undeclared_status_is_unexpected() {
    let (link, publication) = published(None);
    let (_server, client, _) = recording(|_| MockResponse::new(502, "Bad Gateway")).await;
    let error = client.issue(&link, &publication).await.unwrap_err();
    assert!(
        matches!(
            error,
            ShareError::Unexpected {
                status: 502,
                code: None
            }
        ),
        "{error:?}"
    );
    let error = client.revoke(&link.opaque_id_hex()).await.unwrap_err();
    assert!(
        matches!(
            error,
            ShareError::Unexpected {
                status: 502,
                code: None
            }
        ),
        "{error:?}"
    );
}

#[test]
fn the_url_puts_the_secret_in_the_fragment() {
    let (link, _) = published(None);
    let url = share_url("https://capsule.example.com/", &link);
    assert_eq!(
        url,
        format!(
            "https://capsule.example.com/s/{}#{}",
            link.opaque_id_hex(),
            link.fragment_hex()
        )
    );
}

/// The list's `200`, of links given as their opaque id, files and expiry.
fn listing(links: &[(&str, &[Hash32], Option<u64>)], next: Option<&str>) -> MockResponse {
    let links: Vec<_> = links
        .iter()
        .map(|(id, files, expires_in)| {
            let files: Vec<String> = files.iter().map(Hash32::to_hex).collect();
            let mut link = serde_json::json!({
                "opaque_id": id, "files": files, "passphrase_protected": expires_in.is_none(),
            });
            if let Some(seconds) = expires_in {
                link["expires_in"] = (*seconds).into();
            }
            link
        })
        .collect();
    let mut body = serde_json::json!({ "links": links });
    if let Some(next) = next {
        body["next"] = next.into();
    }
    MockResponse::new(200, "OK").json_body(body.to_string())
}

#[tokio::test]
async fn the_list_is_read_page_by_page() {
    let (first, second) = ("1".repeat(32), "2".repeat(32));
    let (one, two) = (Hash32([1; 32]), Hash32([2; 32]));
    let ids = (first.clone(), second.clone());
    let (_server, client, seen) = recording(move |request| {
        if request.query.contains("after=") {
            listing(&[(&ids.1, &[], Some(60))], None)
        } else {
            listing(&[(&ids.0, &[one, two], None)], Some(&ids.0))
        }
    })
    .await;

    let links = client.list().await.unwrap();
    assert_eq!(links.len(), 2);
    assert_eq!(
        links[0],
        ListedShare {
            opaque_id: first.clone(),
            files: vec![one, two],
            is_passphrase_protected: true,
            expires_at: None,
        }
    );
    assert_eq!(links[1].opaque_id, second);
    assert!(links[1].expires_at.is_some());

    let requests = seen.lock().unwrap();
    assert!(requests.iter().all(|request| request.method == "GET"));
    assert!(
        requests
            .iter()
            .all(|request| request.header("authorization") == Some("Bearer test-access"))
    );
    let asked: Vec<(&str, &str)> = requests
        .iter()
        .map(|request| (request.path.as_str(), request.query.as_str()))
        .collect();
    let next = format!("after={first}");
    assert_eq!(asked, [("/v1/shares", ""), ("/v1/shares", &next)]);
}

#[test]
fn a_listed_expiry_is_placed_on_this_devices_clock() {
    let wire = serde_json::from_value(serde_json::json!({
        "opaque_id": "1".repeat(32), "files": [], "passphrase_protected": false, "expires_in": 90,
    }))
    .unwrap();
    let now = "2026-01-01T00:00:00Z".parse().unwrap();
    let listed = ListedShare::read(wire, now).unwrap();
    assert_eq!(listed.expires_at.as_deref(), Some("2026-01-01T00:01:30Z"));
}

/// A list that would be cut short says nothing of the links it lacks, so it is no list.
#[tokio::test]
async fn a_list_that_cannot_be_read_whole_is_refused() {
    let (_server, client, seen) = recording(|_| listing(&[], Some(&"1".repeat(32)))).await;
    let error = client.list().await.unwrap_err();
    assert!(matches!(error, ShareError::Transport(_)), "{error:?}");
    assert_eq!(seen.lock().unwrap().len(), 2, "the same page twice ends it");

    let (_server, client, _) = recording(|_| {
        MockResponse::new(200, "OK").json_body(
            r#"{"links":[{"opaque_id":"a","files":["beef"],"passphrase_protected":false}]}"#,
        )
    })
    .await;
    let error = client.list().await.unwrap_err();
    assert!(matches!(error, ShareError::Transport(_)), "{error:?}");

    // The second page fails.
    let (_server, client, _) = recording(|request| {
        if request.query.contains("after=") {
            problem(503, "Service Unavailable", error_codes::SHARE_UNAVAILABLE)
        } else {
            listing(&[], Some(&"1".repeat(32)))
        }
    })
    .await;
    let error = client.list().await.unwrap_err();
    assert!(matches!(error, ShareError::Unavailable { .. }), "{error:?}");
}

#[tokio::test]
async fn every_declared_list_refusal_maps_to_its_class() {
    let cases: [RefusalCase; 6] = [
        (
            400,
            "Bad Request",
            Some(error_codes::SHARE_MALFORMED),
            |e| matches!(e, ShareError::Malformed { .. }),
        ),
        (401, "Unauthorized", Some(REFUSED_CREDENTIAL), |e| {
            matches!(e, ShareError::Unauthorized { .. })
        }),
        (
            403,
            "Forbidden",
            Some(error_codes::REQUEST_FORBIDDEN),
            |e| matches!(e, ShareError::Unauthorized { .. }),
        ),
        (
            413,
            "Payload Too Large",
            Some(error_codes::REQUEST_TOO_LARGE),
            |e| matches!(e, ShareError::Unexpected { status: 413, .. }),
        ),
        (
            503,
            "Service Unavailable",
            Some(error_codes::SHARE_UNAVAILABLE),
            |e| matches!(e, ShareError::Unavailable { .. }),
        ),
        // A server from before the list: the path is there, and the method is not.
        (405, "Method Not Allowed", None, |e| {
            matches!(e, ShareError::Unexpected { status: 405, .. })
        }),
    ];
    for (status, reason, code, expected) in cases {
        let (_server, client, _) = recording(move |_| refusal_response(status, reason, code)).await;
        let error = client.list().await.unwrap_err();
        assert!(expected(&error), "{status}: {error:?}");
        assert_eq!(error.error_code(), code, "{status}");
    }
}
