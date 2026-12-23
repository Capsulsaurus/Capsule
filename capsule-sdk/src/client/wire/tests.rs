//! What a watched call reports when the answer is not the declared one.

use std::path::Path;
use std::time::Duration;

use super::*;
use crate::testmock::{MockResponse, MockServer};

fn caller(server: &MockServer) -> Caller {
    Caller::with_token(
        crate::net::http_client().unwrap(),
        &server.base_url(),
        "t".into(),
    )
}

async fn quota(caller: &Caller, pace: Option<Pace>) -> Result<String, Failed> {
    caller
        .call_paced(pace, |client| async move {
            client
                .get_quota(rest::GetQuotaParamsRequired {
                    x_capsule_protocol: negotiation::PROTOCOL_VERSION.into(),
                })
                .await
        })
        .await
        .map(|answer| format!("{:?}", answer.into_inner()))
}

/// An operation carries its own path, so whatever surface address a client was built with is
/// reduced to the root it hangs off.
#[test]
fn a_surface_address_is_reduced_to_the_api_root() {
    for (base, root) in [
        ("https://h.test", "https://h.test"),
        ("https://h.test/", "https://h.test"),
        ("https://h.test/v1", "https://h.test"),
        ("https://h.test/v1/upload/", "https://h.test"),
        ("https://h.test/capsule/v1/albums", "https://h.test/capsule"),
        ("https://h.test/v10", "https://h.test/v10"),
    ] {
        assert_eq!(root_of(base), root, "{base}");
    }
}

/// `Retry-After` is read in its delta-seconds form; an HTTP date leaves the client's own backoff.
#[test]
fn a_named_wait_is_read_in_seconds() {
    let mut refusal = Refusal {
        status: 503,
        headers: http::HeaderMap::new(),
        body: Bytes::new(),
    };
    assert_eq!(refusal.retry_after(), None);
    for (value, wait) in [("30", Some(30)), ("Wed, 21 Oct 2015 07:28:00 GMT", None)] {
        refusal
            .headers
            .insert(http::header::RETRY_AFTER, value.parse().unwrap());
        assert_eq!(refusal.retry_after(), wait, "{value}");
    }
}

/// A refusal from something in front of the server, which no contract describes, keeps its
/// status, headers and text; a coded one keeps its code under any status.
#[tokio::test]
async fn a_refusal_is_read_as_it_arrived_whoever_sent_it() {
    let proxy = MockServer::start(|_| {
        let mut answer = MockResponse::new(502, "Bad Gateway").header("Retry-After", "7");
        answer.body = b"<html>upstream</html>".to_vec();
        answer
    })
    .await;
    let Err(Failed::Refused(refusal)) = quota(&caller(&proxy), None).await else {
        panic!("a 502 is a refusal");
    };
    assert_eq!(refusal.status, 502);
    assert_eq!(refusal.code(), None);
    assert_eq!(refusal.detail(), "<html>upstream</html>");
    assert_eq!(refusal.retry_after(), Some(7));

    let coded =
        MockServer::start(|_| MockResponse::api_error(418, "Teapot", "error.test.odd", "odd"))
            .await;
    let Err(Failed::Refused(refusal)) = quota(&caller(&coded), None).await else {
        panic!("a coded 418 is a refusal");
    };
    assert_eq!(refusal.code().as_deref(), Some("error.test.odd"));
}

/// A success the contract does not describe is the server's fault, not the network's.
#[tokio::test]
async fn an_unreadable_success_is_malformed() {
    let server = MockServer::start(|_| MockResponse::new(200, "OK").json_body("[]")).await;
    let answer = quota(&caller(&server), None).await;
    assert!(matches!(answer, Err(Failed::Malformed(_))), "{answer:?}");
}

/// A server that reads the request and never answers is cut at the response-wait bound, counted
/// from the request and not from the call: a wait before it (a refresh) costs it nothing.
#[tokio::test]
async fn a_silent_server_is_cut_at_the_response_wait() {
    let wait = Duration::from_millis(80);
    let pace = Pace {
        bounds: RequestBounds::new(Duration::from_secs(30), wait),
        progress: ExchangeProgress::waiting(),
    };
    let silent = MockServer::start(|_| MockResponse::hold_open()).await;
    let answer = quota(&caller(&silent), Some(pace.clone())).await;
    assert!(
        matches!(answer, Err(Failed::Cut(RequestCut::NoResponse))),
        "{answer:?}"
    );

    // The same progress, already older than the bound.
    let prompt =
        MockServer::start(|_| MockResponse::new(200, "OK").json_body(r#"{"state":"ok","used":0}"#))
            .await;
    quota(&caller(&prompt), Some(pace)).await.unwrap();
}

/// Every request to a Capsule server is a generated operation: outside the transport itself (`net`),
/// no module of this crate names the HTTP library, so none can build one. `places.rs` fetches a place-name mirror,
/// which is not a Capsule server and has no contract here.
#[test]
fn only_the_transport_names_the_http_library() {
    fn walk(dir: &Path, root: &Path, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, root, found);
                continue;
            }
            let name = path.strip_prefix(root).unwrap().display().to_string();
            let exempt = ["net.rs", "places.rs", "testmock.rs"].contains(&&*name)
                || name.starts_with("net/")
                || name.contains("tests");
            if path.extension().is_none_or(|kind| kind != "rs") || exempt {
                continue;
            }
            for (at, line) in std::fs::read_to_string(&path).unwrap().lines().enumerate() {
                let code = line.trim_start();
                if !code.starts_with("//") && code.contains("reqwest") {
                    found.push(format!("{name}:{}: {line}", at + 1));
                }
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = Vec::new();
    walk(&root, &root, &mut found);
    assert!(
        found.is_empty(),
        "call the generated operation instead:\n{}",
        found.join("\n")
    );
}

/// A session signed in at `signed_in`, holding a live access token.
fn session_at(signed_in: &str) -> Session {
    crate::auth::AuthClient::new(signed_in)
        .unwrap()
        .resume(crate::auth::PersistedSession {
            access_token: "access-1".into(),
            refresh_token: "refresh-1".into(),
            access_expires_at_unix: jiff::Timestamp::now().as_second() + 3600,
        })
        .unwrap()
}

/// A session's call is sent on a client for the server it names: one behind a CA of its own
/// answers although the session signed in at another server, whose client does not trust it.
#[tokio::test]
async fn a_sessions_call_is_sent_on_its_servers_own_client() {
    let sign_in = MockServer::start(|_| MockResponse::new(404, "Not Found")).await;
    let server =
        MockServer::start(|_| MockResponse::new(200, "OK").json_body(r#"{"state":"ok","used":0}"#))
            .await;
    let front = crate::testmock::TlsFront::start(&server, || true).await;
    let session = session_at(&sign_in.base_url());

    quota(&Caller::with_session(session.clone(), &front.origin), None)
        .await
        .unwrap();

    // Moved for its own server, the session still reaches the other on that one's client.
    let moved = session.with_http_client(
        &sign_in.base_url(),
        crate::net::trust::http_client_for(&sign_in.base_url()).unwrap(),
    );
    quota(&Caller::with_session(moved, &front.origin), None)
        .await
        .unwrap();
}

/// Only the code that refuses the token is refreshed and replayed. A `401` with another code, or
/// from something that knows no codes, is the call's own answer: the operation ran once, and the
/// refresh token was not spent.
#[tokio::test]
async fn a_401_that_does_not_refuse_the_token_is_not_replayed() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for (body, code) in [
        (
            r#"{"code":"error.auth.reauthentication_required","status":401}"#,
            Some("error.auth.reauthentication_required"),
        ),
        ("<html>sign in to the network</html>", None),
    ] {
        let (calls, refreshes) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let server = MockServer::start({
            let (calls, refreshes) = (calls.clone(), refreshes.clone());
            move |req| {
                if req.path == "/v1/auth/refresh" {
                    refreshes.fetch_add(1, Ordering::SeqCst);
                } else {
                    calls.fetch_add(1, Ordering::SeqCst);
                }
                MockResponse::new(401, "Unauthorized").json_body(body)
            }
        })
        .await;
        let caller = Caller::with_session(session_at(&server.base_url()), &server.base_url());

        let Err(Failed::Refused(refusal)) = quota(&caller, None).await else {
            panic!("the operation's own refusal comes back: {body}");
        };

        assert_eq!(refusal.status, 401);
        assert_eq!(refusal.code().as_deref(), code);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{body}");
        assert_eq!(refreshes.load(Ordering::SeqCst), 0, "{body}");
    }
}
