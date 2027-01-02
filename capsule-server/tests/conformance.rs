//! Conformance: every response the server sends is one its description predicts, and every
//! response the description predicts is one some test has actually produced.
//!
//! These two assertions are opposites and both are needed. Together they are the executable
//! form of the failure this rebuild exists to remove: the Salvo surface had **thirteen response
//! variants that rendered a status the published schema never declared** —
//! login could answer `423` and `429`, and the Salvo document (once committed as
//! `capsule-sdk/openapi.json`, since deleted) mentioned neither, so the
//! generated client had no case to map them to. That gap was invisible because it lived between
//! two hand-written impls, one rendering and one registering, with nothing comparing them.
//!
//! Here there is one declaration. `assert_conformance` fails if a response escapes that the
//! document did not predict; `assert_declared_responses_covered` fails if the document promises
//! a response no test has produced, which is the direction line coverage cannot see.
//!
//! Run with `cargo nextest run -p capsule-server`.

mod support;

use capsule_server::blob::BlobStore;
use capsule_server::counter::{CounterKey, budgets};
use capsule_server::index::AssetIndex;
use capsule_server::routes::auth::TokenResponse;
use capsule_server::routes::version::VersionResponse;
use kynos::http::StatusCode;
use kynos::test::TestClient;
use serde_json::json;
use support::{EMAIL, Fixture, PASSWORD, PROTOCOL_VERSION, checksum, create_request, payload};

/// A `Content-Length` no operation will accept.
/// The roster member every federated grant in the walk is minted for.
const FEDERATED_MEMBER: &str = "01937b7c-0000-7000-8000-0000000000b0";

fn oversized() -> u64 {
    capsule_server::limits::MAX_REQUEST_BODY_BYTES + 1
}

/// The peer the walk's federated report is filed by.
///
/// Not `other.test`, the peer the walk pulls as: that one has its request key pinned before the
/// report section runs, and the report section's first answer is the `403` of a peer nobody
/// pinned.
const REPORTING_PEER: &str = "reporter.test";

/// The home server the walk's pull hints come from.
const HOME_PEER: &str = "home.test";

/// A bearer for the peer `other.test`, over a capability this server minted and recorded for
/// an album nobody provisioned — enough to reach the route's admission and nothing past it.
///
/// Pins the peer's request key, so a presentation signed with `support::request_signature`
/// reaches the route.
async fn federated_peer(fixture: &Fixture) -> String {
    use capsule_server::federation::{
        CapabilityRecord, CapabilityStore as _, MintRequest, PeerId, Scope,
    };
    use capsule_server::store::{AlbumId, UserId};

    support::pin_request_key(fixture, "other.test").await;

    let album = AlbumId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eff");
    let minted = fixture
        .codec
        .mint(&MintRequest {
            peer: PeerId::new("other.test"),
            album: album.clone(),
            scope: Scope::Read,
            min_protocol_version: PROTOCOL_VERSION.to_owned(),
            ttl: jiff::SignedDuration::from_hours(1),
        })
        .expect("it mints");
    fixture
        .revocations
        .issue(CapabilityRecord {
            jti: minted.grant.jti.clone(),
            album_id: album,
            peer_id: PeerId::new("other.test"),
            member: UserId::new("01937b7c-0000-7000-8000-0000000000b0"),
            scope: Scope::Read,
            granted_epoch: 1,
            min_protocol_version: PROTOCOL_VERSION.to_owned(),
            issued_at: minted.grant.issued_at,
            expires_at: minted.grant.expires_at,
            not_after: minted.grant.expires_at,
            revoked_at: None,
            refreshed_to: None,
        })
        .await
        .expect("the store records");
    format!("Bearer {}", minted.token)
}

/// `GET /v1/version` answers the shape `capsule status` reads.
///
/// The literal `capsule-api` is asserted, not derived from the crate name: this crate is
/// `capsule-server` only until the Salvo tree retires and the rename happens, and a client
/// probing for reachability must not see the server's identity change underneath it because an
/// internal directory moved.
#[tokio::test]
async fn version_reports_the_server_identity() {
    let client =
        TestClient::new(capsule_server::service(Fixture::working_app()).expect("router builds"));

    let body: VersionResponse = client
        .get("/v1/version")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();

    assert_eq!(
        body.name, "capsule-api",
        "wire identity is a client contract"
    );
    assert_eq!(
        body.version,
        env!("CARGO_PKG_VERSION"),
        "version tracks the crate"
    );

    // Nothing was sent that the description did not predict.
    client.assert_conformance();
}

/// Everything the description promises has actually been produced by a test.
///
/// This is the assertion that catches a status rendered but never declared the moment it is
/// introduced, and it is the reason the auth port deleted a status rather than documenting it:
/// the Salvo login can answer `429`, the counter port that backs rate limiting does not exist
/// (the session store carries no counters), and a `429` declared here would fail this test on
/// the first run. A gap the suite reports beats a promise the server cannot keep.
///
/// It walks **every** operation in one client, because the recorder is per-client and a status
/// produced against a second server would not count. So the whole surface — eighteen responses
/// across four operations at the time of writing — is driven here in order, and the two
/// collaborators are broken for one request each and repaired, which is what
/// [`support::SwitchableSessions`] and the directory's switch exist for.
///
/// The walk runs on a thread of its own with [`WALK_STACK_BYTES`] of stack, on the
/// current-thread runtime `#[tokio::test]` would build. Its `poll` is one frame holding every
/// section's locals, and an unoptimized build lays them out side by side: under Kynos 0.6 that
/// frame passed the test harness's default 2 MiB stack and aborted the process. Boxing the
/// future moves its state to the heap but not that frame, so the stack is what has to grow.
#[test]
fn every_declared_response_is_exercised() {
    std::thread::Builder::new()
        .name("every-declared-response".to_owned())
        .stack_size(WALK_STACK_BYTES)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a test runtime")
                .block_on(walk_every_declared_response());
        })
        .expect("the walk's thread starts")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

/// The walk's stack: four times what it measured needing (between 2 and 4 MiB, unoptimized).
const WALK_STACK_BYTES: usize = 16 * 1024 * 1024;

/// The walk [`every_declared_response_is_exercised`] drives.
async fn walk_every_declared_response() {
    // Finite-but-large limits rather than `Fixture::working`'s unlimited ones: the drop path's
    // `403` is a *quota* refusal, and an unlimited ledger can never produce one. A hundred and
    // twenty-eight mebibytes is orders of magnitude above everything this walk uploads, so it
    // changes no other answer — and one deliberately enormous declared size reaches it.
    let fixture = Fixture::with_quota(capsule_server::quota::QuotaLimits::new(
        64 * 1024 * 1024,
        128 * 1024 * 1024,
        jiff::SignedDuration::from_hours(24),
    ));
    let client = &fixture.client;

    // ── GET /v1/version → 200 ──────────────────────────────────────────────────────────────
    client
        .get("/v1/version")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);

    // ── GET /livez → 200, GET /readyz → 503, 200 ───────────────────────────────────────────
    client
        .get("/livez")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);
    fixture.readiness.set_unready(true);
    let unready = client
        .get("/readyz")
        .header("accept", "application/json")
        .send()
        .await;
    unready.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    let body: serde_json::Value = unready.json();
    assert_eq!(body["code"], "error.storage.unavailable", "{body}");
    assert!(
        !body.to_string().contains("switchable"),
        "a stranger is not told which check failed: {body}"
    );
    fixture.readiness.set_unready(false);
    tokio::time::sleep(capsule_server::health::CACHE_FOR).await;
    client
        .get("/readyz")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);

    // 413 is declared on *every* operation, because every group carries a body-size cap — the
    // exempt sixteen in a group holding nothing else — and a Kynos interceptor's declaration is its
    // type (#478). So every operation produces one here, sent the cheapest way the
    // limit can be reached: a `Content-Length` over every group's cap, refused before a byte of
    // the body is read.
    for (method, path) in [
        ("GET", "/livez"),
        ("GET", "/readyz"),
        ("GET", "/v1/version"),
        ("POST", "/v1/auth/register"),
        ("POST", "/v1/auth/login"),
        ("POST", "/v1/auth/refresh"),
        ("POST", "/v1/auth/logout"),
        ("POST", "/v1/upload"),
        ("PATCH", "/v1/upload/anything"),
        ("HEAD", "/v1/upload/anything"),
        ("DELETE", "/v1/upload/anything"),
        ("GET", "/v1/sync"),
        ("GET", "/v1/blob/deadbeef"),
        ("GET", "/v1/blob/deadbeef/chunk-hashes"),
        ("POST", "/v1/storage/verify"),
        ("POST", "/v1/sync/reannounce"),
        ("POST", "/v1/auth/devices/directory"),
        ("GET", "/v1/auth/devices/directory/anyone"),
        ("POST", "/v1/auth/account/revocation"),
        ("POST", "/v1/albums/anything/ops"),
        ("POST", "/v1/albums"),
        ("GET", "/v1/albums/default"),
        ("PUT", "/v1/albums/default"),
        ("POST", "/v1/albums/anything/upgrade"),
        ("GET", "/v1/albums/anything/upgrade"),
        ("DELETE", "/v1/albums/anything/upgrade"),
        ("PUT", "/v1/albums/anything/roster"),
        ("POST", "/v1/albums/anything/capabilities"),
        ("DELETE", "/v1/albums/anything/capabilities/anything"),
        ("POST", "/v1/federation/capabilities/refresh"),
        ("POST", "/v1/federation/reports"),
        ("POST", "/v1/federation/hints"),
        ("POST", "/v1/federation/subscriptions"),
        ("GET", "/v1/federation/subscriptions"),
        ("DELETE", "/v1/federation/subscriptions/anything/anything"),
        (
            "GET",
            "/v1/federation/subscriptions/anything/anything/assets",
        ),
        (
            "GET",
            "/v1/federation/subscriptions/anything/anything/assets/anything/metadata",
        ),
        ("GET", "/v1/quota"),
        ("GET", "/v1/upload/sessions"),
        ("GET", "/v1/assets/anything/receipts"),
        ("GET", "/v1/upload/anything/receipt"),
        ("GET", "/.well-known/capsule/attestation-keys"),
        ("GET", "/.well-known/capsule/server-info"),
        ("GET", "/.well-known/capsule/deprecation"),
        ("GET", "/.well-known/capsule/revoked-jti"),
        ("GET", "/.well-known/capsule/account-revocations/anyone"),
        ("POST", "/v1/auth/logout/all/challenge"),
        ("POST", "/v1/auth/logout/all"),
        ("PUT", "/v1/auth/escrow"),
        ("GET", "/v1/auth/escrow"),
        ("GET", "/v1/auth/escrow/status"),
        ("PUT", "/v1/auth/escrow/albums/anything"),
        ("GET", "/v1/auth/escrow/albums"),
        ("GET", "/v1/auth/profile"),
        ("PATCH", "/v1/auth/profile"),
        ("POST", "/v1/auth/account-id"),
        ("POST", "/v1/auth/password"),
        ("POST", "/v1/auth/totp/enroll"),
        ("POST", "/v1/auth/totp/verify-enrollment"),
        ("POST", "/v1/auth/totp/disable"),
        ("POST", "/v1/auth/login/verify-totp"),
        ("GET", "/v1/auth/devices"),
        ("DELETE", "/v1/auth/devices/anything"),
        ("POST", "/v1/auth/reauthenticate"),
        ("POST", "/v1/auth/oidc/reauthenticate"),
        ("POST", "/v1/auth/devices/enroll"),
        ("POST", "/v1/auth/devices/enroll/redeem"),
        ("POST", "/v1/auth/devices/enroll/channel/anything"),
        ("GET", "/v1/auth/devices/enroll/channel/anything"),
        ("DELETE", "/v1/auth/devices/enroll/channel/anything"),
        ("GET", "/v1/moderation/record"),
        ("GET", "/v1/moderation/blocks"),
        ("PUT", "/v1/moderation/blocks/anything"),
        ("DELETE", "/v1/moderation/blocks/anything"),
        ("GET", "/v1/auth/activity"),
        ("POST", "/v1/shares"),
        ("GET", "/v1/shares"),
        ("DELETE", "/v1/shares/anything"),
        ("GET", "/s/anything"),
        ("GET", "/s/anything/wrapped-secret"),
        ("GET", "/s/anything/blob/deadbeef"),
        ("PUT", "/v1/upload/hand-offs/anything"),
        ("GET", "/v1/upload/hand-offs/anything"),
        ("POST", "/v1/upload/hand-offs/anything/start"),
        ("POST", "/v1/upload/hand-offs/anything/withdraw"),
        ("POST", "/v1/drops/links"),
        ("GET", "/v1/drops/links"),
        ("DELETE", "/v1/drops/links/anything"),
        ("POST", "/d/anything"),
        ("PATCH", "/d/anything/anything"),
        ("GET", "/d/anything/anything"),
        ("GET", "/v1/drops"),
        ("GET", "/v1/drops/anything/content"),
        ("POST", "/v1/drops/anything/adopt"),
        ("DELETE", "/v1/drops/anything"),
        ("POST", "/v1/auth/oidc/authorize"),
        ("POST", "/v1/auth/oidc/callback"),
        ("POST", "/v1/auth/oidc/device"),
        ("POST", "/v1/auth/oidc/device/poll"),
    ] {
        let request = match method {
            "GET" => client.get(path),
            "PUT" => client.put(path),
            "PATCH" => client.patch(path),
            "HEAD" => client.head(path),
            "DELETE" => client.delete(path),
            _ => client.post(path),
        };
        let refused = request
            .header("content-length", &oversized().to_string())
            .body("application/json", "{}")
            .send()
            .await;
        refused.assert_status(StatusCode::PAYLOAD_TOO_LARGE);
        // The body-size limit sits inside the advertising interceptor, so even the refusal
        // that reads no byte of the request leaves with the window on it.
        for name in [
            "x-capsule-protocol-min",
            "x-capsule-protocol-max",
            "x-capsule-min-client-build",
        ] {
            assert!(
                refused.header(name).is_some(),
                "{method} {path}: a 413 left without {name}"
            );
        }
    }

    // 400 is declared on every gated operation and 426 on every gated write, because the two
    // protocol gates are mounted on the groups that hold them and a Kynos interceptor's
    // declaration is its type. So every gated operation produces what its gate answers here,
    // before anything else is read: a write an ancient protocol date, and every operation one
    // that is not a date at all.
    let document = capsule_server::openapi().expect("router describes itself");
    let document = serde_json::to_value(&document).expect("a document serializes");
    for (method, template, operation) in operations(&document) {
        if declares_header(&operation, "X-Capsule-Protocol").is_none() {
            continue;
        }
        let verb = kynos::http::Method::from_bytes(method.as_bytes()).expect("a method");
        if !is_read(&method) {
            client
                .method(verb.clone(), &concrete(&template))
                .header("x-capsule-protocol", "2000-01-01")
                .send()
                .await
                .assert_status(StatusCode::UPGRADE_REQUIRED);
        }
        client
            .method(verb, &concrete(&template))
            .header("x-capsule-protocol", "yesterday")
            .send()
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }

    // 425 is declared on every write, gated or exempt, because every group of writes opens with
    // the early-data refusal. So every write that declares it produces it here, refused before
    // anything else is read (design/networking.md, HTTP Transport).
    for (method, template, operation) in operations(&document) {
        if operation.pointer("/responses/425").is_none() {
            continue;
        }
        let verb = kynos::http::Method::from_bytes(method.as_bytes()).expect("a method");
        client
            .method(verb, &concrete(&template))
            .header("early-data", "1")
            .send()
            .await
            .assert_status(StatusCode::TOO_EARLY);
    }

    // 406 is declared on every operation whose answer is compressed, for a request that takes no
    // coding the server has and refuses the answer as it is.
    for (method, template, operation) in operations(&document) {
        if operation.pointer("/responses/406").is_none() {
            continue;
        }
        let verb = kynos::http::Method::from_bytes(method.as_bytes()).expect("a method");
        let refused = client
            .method(verb, &concrete(&template))
            .header("accept-encoding", "*;q=0")
            .send()
            .await;
        refused.assert_status(StatusCode::NOT_ACCEPTABLE);
        let body: serde_json::Value = refused.json();
        assert_eq!(body["code"], "error.request.not_acceptable", "{body}");
    }

    // A valid handshake and no credential: the bearer scheme's 401, carrying the window like
    // every other refusal — the gate admitted the request and authentication refused it, in
    // that order.
    let unauthenticated = client.get("/v1/quota").send().await;
    unauthenticated.assert_status(StatusCode::UNAUTHORIZED);
    for name in [
        "x-capsule-protocol-min",
        "x-capsule-protocol-max",
        "x-capsule-min-client-build",
    ] {
        assert!(
            unauthenticated.header(name).is_some(),
            "a 401 left without {name}"
        );
    }

    // ── POST /v1/auth/register ─────────────────────────────────────────────────────────────
    // 415 and 422 are the `Json` extractor's; 400 is the surface's own floor; 409 is the taken
    // address, which is the one disclosure this operation makes on purpose.
    client
        .post("/v1/auth/register")
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post("/v1/auth/register")
        .json(&json!({ "email": 42, "password": "correct horse battery staple" }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    client
        .post("/v1/auth/register")
        .json(&support::registration("walk@example.test", "short"))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    fixture.accounts.set_unavailable(true);
    client
        .post("/v1/auth/register")
        .json(&support::registration("walk@example.test", PASSWORD))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.accounts.set_unavailable(false);
    client
        .post("/v1/auth/register")
        .header("accept", "application/json")
        .json(&support::registration("walk@example.test", PASSWORD))
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .post("/v1/auth/register")
        .json(&support::registration("walk@example.test", PASSWORD))
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);
    // 429: a source whose registration budget is spent (#1001). Its own address, so the walk's
    // other registrations keep their source's budget.
    fixture
        .spend_budget(
            &capsule_server::counter::CounterKey::RegistrationSource("203.0.113.77".to_owned()),
            capsule_server::counter::budgets::REGISTRATION_SOURCE,
        )
        .await;
    client
        .post("/v1/auth/register")
        .peer(std::net::SocketAddr::new(
            std::net::Ipv4Addr::new(203, 0, 113, 77).into(),
            40_000,
        ))
        .json(&support::registration("throttled@example.test", PASSWORD))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    // 403: the deployment refuses passwords (#1004), and so does login below.
    fixture.passwords.set_disabled(true);
    client
        .post("/v1/auth/register")
        .json(&support::registration("oidc-only@example.test", PASSWORD))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .post("/v1/auth/login")
        .json(&json!({ "email": EMAIL, "password": PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    fixture.passwords.set_disabled(false);

    // ── POST /v1/auth/login ────────────────────────────────────────────────────────────────
    // 400, 415, 422 are the `Json` extractor's, declared on every operation that takes a body.
    client
        .post("/v1/auth/login")
        .body("application/json", "{ not json")
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .post("/v1/auth/login")
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post("/v1/auth/login")
        .json(&json!({ "email": EMAIL }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

    // 401: the credentials did not match.
    client
        .post("/v1/auth/login")
        .json(&json!({ "email": EMAIL, "password": "wrong" }))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    // 429: the source has presented too many passwords.
    let source = CounterKey::SignInSource("unknown".to_owned());
    fixture.spend_budget(&source, budgets::SIGN_IN_SOURCE).await;
    client
        .post("/v1/auth/login")
        .json(&json!({ "email": EMAIL, "password": PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture.refill(&source).await;
    fixture.accounts.insert(EMAIL, PASSWORD, &support::user());

    // 500: a collaborator could not answer.
    fixture.accounts.set_unavailable(true);
    client
        .post("/v1/auth/login")
        .json(&json!({ "email": EMAIL, "password": PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.accounts.set_unavailable(false);

    // 200.
    let pair: TokenResponse = client
        .post("/v1/auth/login")
        .header("accept", "application/json")
        .json(&json!({ "email": EMAIL, "password": PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();

    // ── POST /v1/auth/refresh ──────────────────────────────────────────────────────────────
    client
        .post("/v1/auth/refresh")
        .body("application/json", "{ not json")
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .post("/v1/auth/refresh")
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post("/v1/auth/refresh")
        .json(&json!({ "refresh_token": 42 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    client
        .post("/v1/auth/refresh")
        .json(&json!({ "refresh_token": "not-a-token" }))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    fixture.sessions.set_unavailable(true);
    client
        .post("/v1/auth/refresh")
        .json(&json!({ "refresh_token": pair.refresh_token }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.sessions.set_unavailable(false);

    let rotated: TokenResponse = client
        .post("/v1/auth/refresh")
        .header("accept", "application/json")
        .json(&json!({ "refresh_token": pair.refresh_token }))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();

    // ── POST /v1/auth/logout ───────────────────────────────────────────────────────────────
    // 401 with the `WWW-Authenticate` challenge the operation declares as required — a header
    // `assert_conformance` checks was actually sent.
    client
        .post("/v1/auth/logout")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    // 403: a live refresh token is a valid credential and an insufficient one.
    client
        .post("/v1/auth/logout")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    fixture.sessions.set_unavailable_after_authentication(true);
    client
        .post("/v1/auth/logout")
        .header("authorization", &format!("Bearer {}", rotated.access_token))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.sessions.set_unavailable_after_authentication(false);

    client
        .post("/v1/auth/logout")
        .header("authorization", &format!("Bearer {}", rotated.access_token))
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // ── The upload surface ─────────────────────────────────────────────────────────────────
    // One session is opened and driven through every answer the four operations can give. The
    // order is load-bearing: a `409` on `DELETE` needs a session mid-finalization, and a `200`
    // on `POST` needs one already open for the same bytes.
    //
    // A fresh sign-in, because the walk just logged the previous one out. A token
    // does not outlive the session it names, so the rest of this walk cannot ride
    // `rotated.access_token` past its own logout and has to sign in again.
    let signed_in: TokenResponse = client
        .post("/v1/auth/login")
        .header("accept", "application/json")
        .json(&json!({ "email": EMAIL, "password": PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let bearer = format!("Bearer {}", signed_in.access_token);
    let first = payload(b'a', 4096);
    let second = payload(b'b', 4096);
    let whole: Vec<u8> = first.iter().chain(second.iter()).copied().collect();

    // POST 201, then PATCH 204 against it.
    let opened: serde_json::Value = client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let id = opened["id"].as_str().expect("a session id").to_owned();
    let session = format!("/v1/upload/{id}");

    client
        .patch(&session)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&first))
        .body("application/octet-stream", first.clone())
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // POST 200: the active session for the same `(owner, hash, album)` tuple.
    client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await
        .assert_status(StatusCode::OK);

    // POST 400 / 415 / 422 / 426 / 401 / 403 / 500. The 400 is the gate's: no handshake at all.
    client
        .raw()
        .post("/v1/upload")
        .header("authorization", &bearer)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&json!({ "size": "not a number" }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", "2020-01-01")
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await
        .assert_status(StatusCode::UPGRADE_REQUIRED);
    client
        .post("/v1/upload")
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    // 403: an album the authority does not hold — the fixture seeds exactly one.
    let mut elsewhere = create_request(&fixture.clock, &whole, "original");
    elsewhere["album_id"] = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eff".into();
    elsewhere["manifest_envelope"]["album_id"] = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eff".into();
    client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&elsewhere)
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // HEAD 200 / 400 / 401 / 403 / 404.
    client
        .head(&session)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .raw()
        .head(&session)
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .head(&session)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    // Another account's session is the same 404 as one nobody opened ("foreign is unknown",
    // transfer/upload.md); the 403 is the bearer scheme's, for a credential that is not an
    // access token.
    let stranger = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;
    client
        .head(&session)
        .header("authorization", &stranger)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .head(&session)
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .head("/v1/upload/nobody-opened-this")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    // A read is admitted at any protocol date (threat-model/validation.md): the client pinned
    // to a version this server no longer accepts for writes can still ask where it got to.
    client
        .head(&session)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", "2020-01-01")
        .send()
        .await
        .assert_status(StatusCode::OK);

    // PATCH 400 / 401 / 403 / 404 / 409 / 415 / 426.
    client
        .patch(&session)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-checksum", &checksum(&second))
        .body("application/octet-stream", second.clone())
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .patch(&session)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .body("application/octet-stream", second.clone())
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .patch(&session)
        .header("authorization", &stranger)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "4096")
        .header("x-capsule-checksum", &checksum(&second))
        .body("application/octet-stream", second.clone())
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .patch(&session)
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "4096")
        .header("x-capsule-checksum", &checksum(&second))
        .body("application/octet-stream", second.clone())
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .patch("/v1/upload/nobody-opened-this")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&second))
        .body("application/octet-stream", second.clone())
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .patch(&session)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        // Partly committed: the first 4 KiB already landed, so the range is a conflict.
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&whole))
        .body("application/octet-stream", whole.clone())
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);
    client
        .patch(&session)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "4096")
        .header("x-capsule-checksum", &checksum(&second))
        .json(&json!({ "not": "bytes" }))
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    // 408: the chunk body was cut (#717, #1041). An in-process body is always whole, so the
    // stall bound is switched to zero, which cuts before the first byte.
    fixture.chunk_pace.cut_every_chunk();
    client
        .patch(&session)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "4096")
        .header("x-capsule-checksum", &checksum(&second))
        .body("application/octet-stream", second.clone())
        .send()
        .await
        .assert_status(StatusCode::REQUEST_TIMEOUT);
    fixture.chunk_pace.reset();
    client
        .patch(&session)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", "2020-01-01")
        .header("x-capsule-offset", "4096")
        .header("x-capsule-checksum", &checksum(&second))
        .body("application/octet-stream", second.clone())
        .send()
        .await
        .assert_status(StatusCode::UPGRADE_REQUIRED);

    // DELETE 401 / 403 / 404 / 426, then 204 on the session itself.
    client
        .delete(&session)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .delete(&session)
        .header("authorization", &stranger)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .delete(&session)
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .delete("/v1/upload/nobody-opened-this")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .delete(&session)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", "2020-01-01")
        .send()
        .await
        .assert_status(StatusCode::UPGRADE_REQUIRED);
    client
        .raw()
        .delete(&session)
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // DELETE 409: finalization is not interruptible. A second session, claimed and left there.
    let finalizing: serde_json::Value = client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &second, "metadata"))
        .send()
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let claimed = finalizing["id"].as_str().expect("a session id").to_owned();
    fixture.uploads.claim_for_test(&claimed).await;
    client
        .delete(&format!("/v1/upload/{claimed}"))
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);

    // DELETE 204 on the first session, which is still open.
    client
        .delete(&session)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // POST 409: the owner already holds these bytes. Needs a blob that actually
    // finalized, so one small session is opened and completed in a single chunk first — which
    // is also the only place in this test where the index's durable half runs end to end.
    let held = payload(b'c', 4096);
    let completing: serde_json::Value = client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &held, "derivative"))
        .send()
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let completing = completing["id"].as_str().expect("a session id").to_owned();
    client
        .patch(&format!("/v1/upload/{completing}"))
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&held))
        .body("application/octet-stream", held.clone())
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &held, "derivative"))
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);

    // The four 503s: one collaborator, broken for four requests and repaired.
    fixture.uploads.set_unavailable(true);
    client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .head(&session)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .patch(&session)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&first))
        .body("application/octet-stream", first.clone())
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .delete(&session)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.uploads.set_unavailable(false);

    // POST and PATCH 507: the disk is full. Nothing is kept, so neither leaves a session or a
    // byte behind.
    let full = payload(b'd', 4096);
    fixture.blobs.fill_disk_on_next_begin();
    client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &full, "derivative"))
        .send()
        .await
        .assert_status(StatusCode::INSUFFICIENT_STORAGE);
    let filling: serde_json::Value = client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &full, "derivative"))
        .send()
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let filling = format!(
        "/v1/upload/{}",
        filling["id"].as_str().expect("a session id")
    );
    fixture.blobs.fill_disk_on_next_append();
    client
        .patch(&filling)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&full))
        .body("application/octet-stream", full.clone())
        .send()
        .await
        .assert_status(StatusCode::INSUFFICIENT_STORAGE);

    // PATCH 500: the one state the server cannot explain — a chunk it acknowledged is not on
    // disk, so the stage is shorter than the session's counter.
    let partial = payload(b'e', 4096);
    let rest = payload(b'f', 4096);
    let both: Vec<u8> = partial.iter().chain(rest.iter()).copied().collect();
    let diverging: serde_json::Value = client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &both, "derivative"))
        .send()
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let diverging = format!(
        "/v1/upload/{}",
        diverging["id"].as_str().expect("a session id")
    );
    fixture.blobs.swallow_next_append();
    client
        .patch(&diverging)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&partial))
        .body("application/octet-stream", partial.clone())
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    client
        .patch(&diverging)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "4096")
        .header("x-capsule-checksum", &checksum(&rest))
        .body("application/octet-stream", rest.clone())
        .send()
        .await
        .assert_status(StatusCode::INTERNAL_SERVER_ERROR);

    // POST and PATCH 429: an account whose budgets are spent. A second account, so the seeded
    // one's budgets stay whole for the rest of the walk.
    let throttled_user = "01937b7c-0000-7000-8000-0000000000fe";
    let throttled = fixture.other_bearer(throttled_user).await;
    fixture
        .spend_budget(
            &capsule_server::counter::CounterKey::UploadSessions(
                capsule_server::store::UserId::new(throttled_user),
            ),
            capsule_server::counter::budgets::UPLOAD_SESSIONS,
        )
        .await;
    client
        .post("/v1/upload")
        .header("authorization", &throttled)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&create_request(&fixture.clock, &whole, "original"))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture
        .spend_budget(
            &capsule_server::counter::CounterKey::UploadChunks(capsule_server::store::UserId::new(
                throttled_user,
            )),
            capsule_server::counter::budgets::UPLOAD_CHUNKS,
        )
        .await;
    client
        .patch(&session)
        .header("authorization", &throttled)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&first))
        .body("application/octet-stream", first.clone())
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);

    // ── GET /v1/sync ───────────────────────────────────────────────────────────────────────
    // 401 first: the framework's, with the `WWW-Authenticate` challenge the operation declares.
    client
        .get("/v1/sync")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    // 403: a refresh token is a valid credential and an insufficient one. Declared by the
    // `Auth<AccessToken>` scheme rather than by this surface — which is the point of the
    // covered-check: the framework declared a status the handler never thinks about, and the
    // assertion made someone establish that it is reachable.
    client
        .get("/v1/sync")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // 403: an album page the caller may not read — here an album nobody provisioned,
    // which is one answer with not-a-member and removed.
    client
        .get("/v1/sync?album_id=018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eff")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // 400: the one cursor rejection. Malformed and foreign are deliberately the same answer.
    client
        .get("/v1/sync?cursor=not-a-cursor")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 500: the index could not answer.
    fixture.index.set_unavailable(true);
    client
        .get("/v1/sync")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.index.set_unavailable(false);

    // 429: a federated peer over its events budget (invariant 21). The budget is spent
    // through the counter port and the last hit is the route's; the capability is minted and
    // recorded exactly as the mint route records one.
    let peer_bearer = federated_peer(&fixture).await;
    use capsule_server::counter::CounterStore as _;
    use capsule_server::store::Clock as _;
    for _ in 0..capsule_server::counter::budgets::PEER_REQUESTS.limit {
        fixture
            .counters
            .hit(
                &capsule_server::counter::CounterKey::PeerRequests("other.test".to_owned()),
                capsule_server::counter::budgets::PEER_REQUESTS,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers");
    }
    client
        .get("/v1/sync?album_id=018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eff")
        .header("authorization", &peer_bearer)
        .header(
            "x-capsule-request-signature",
            &support::request_signature(&fixture, "GET", "/v1/sync", &peer_bearer),
        )
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture
        .counters
        .reset(&capsule_server::counter::CounterKey::PeerRequests(
            "other.test".to_owned(),
        ))
        .await
        .expect("the counter answers");

    // 200, on an empty library: a client with nothing to sync still gets a cursor.
    let cursor = client
        .get("/v1/sync")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json::<serde_json::Value>()["next_cursor"]
        .as_str()
        .expect("a cursor")
        .to_owned();

    // 409: that cursor, after a rebuild moved the library to a new sync epoch (#697).
    fixture
        .index
        .bump_sync_epoch(&support::owner())
        .await
        .expect("the index bumps");
    client
        .get(&format!("/v1/sync?cursor={cursor}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);

    // ── GET /v1/blob/{hash} and its chunk hashes ────────────────────────────────────────────────────────────────
    // 401 and 403 are the scheme's, exactly as on the feed.
    for of in ["", "/chunk-hashes"] {
        client
            .get(&format!("/v1/blob/deadbeef{of}"))
            .send()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }
    for of in ["", "/chunk-hashes"] {
        client
            .get(&format!("/v1/blob/deadbeef{of}"))
            .header(
                "authorization",
                &format!("Bearer {}", rotated.refresh_token),
            )
            .send()
            .await
            .assert_status(StatusCode::FORBIDDEN);
    }

    // 400 is the `Path` extractor's, and it took a probe to establish that anything reaches it:
    // a `String` path parameter accepts every segment that *is* a string, so the only way in is
    // a segment that is not one. `%FF` is not valid UTF-8, so the request is refused before the
    // route runs. Reachable, therefore declared — the same question asked of the framework's
    // own rejection rather than only of the handler's.
    client
        .get("/v1/blob/%FF")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // A blob to serve, put in through the ports rather than through an upload: this test is
    // about which statuses exist, and `tests/blob.rs` is where the serving behaviour lives.
    let ciphertext = support::described("original", 0, &payload(b'z', 8192));
    let address = capsule_server::blob::ContentAddress::parse(&checksum(&ciphertext))
        .expect("a content address");
    fixture
        .blobs
        .put(&address, &ciphertext)
        .await
        .expect("the store accepts");
    let asset = capsule_server::store::AssetId::new("conformance-served");
    fixture
        .index
        .reserve(capsule_server::index::PendingAsset {
            created_by: capsule_server::store::UserId::new(support::owner().as_str()),
            asset_id: asset.clone(),
            owner_id: support::owner(),
            album_id: support::album(),
            protocol_version: PROTOCOL_VERSION.to_owned(),
            crypto_suite_id: 1,
            created_at: jiff::Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index reserves");
    for (role, at) in [
        (capsule_server::store::BlobRole::Provenance, &address),
        (capsule_server::store::BlobRole::Metadata, &address),
    ] {
        fixture
            .index
            .record_blob(
                &asset,
                capsule_server::index::BlobRecord {
                    manifest_sha256: (role == capsule_server::store::BlobRole::Provenance).then(
                        || {
                            capsule_core::crypto::hash::Hash32::from_hex(at.as_str())
                                .expect("a digest")
                        },
                    ),
                    role,
                    address: at.clone(),
                    size: ciphertext.len() as u64,
                    named: None,
                    amk_version: None,
                    finalized_at: jiff::Timestamp::UNIX_EPOCH,
                },
            )
            .await
            .expect("the index records");
    }

    // 403: a former member of the album. The stranger account above was on the
    // roster at version 1 and is not at version 2, so the server holds a revoked row for it —
    // the one fact the `403` may be rendered from. Applied through the store: the roster route
    // and its verification are `tests/roster.rs`'s, and this walk is about which statuses exist.
    {
        use capsule_server::membership::{MemberRole, MembershipStore as _, RosterRecord};
        let roster = |version: u64| RosterRecord {
            album_id: support::album(),
            roster_version: version,
            amk_epoch: version,
            attested_by_device: support::device(),
            received_at: jiff::Timestamp::UNIX_EPOCH,
            document: format!("walk-v{version}").into_bytes(),
        };
        let former = capsule_server::store::UserId::new("01937b7c-0000-7000-8000-0000000000ff");
        fixture
            .members
            .apply_roster(roster(1), vec![(former, MemberRole::Reader)])
            .await
            .expect("the store applies");
        fixture
            .members
            .apply_roster(roster(2), vec![])
            .await
            .expect("the store applies");
    }
    for of in ["", "/chunk-hashes"] {
        client
            .get(&format!("/v1/blob/{address}{of}"))
            .header("authorization", &stranger)
            .send()
            .await
            .assert_status(StatusCode::FORBIDDEN);
    }

    // 404: a well-formed address nothing references.
    for of in ["", "/chunk-hashes"] {
        client
            .get(&format!(
                "/v1/blob/{}{of}",
                checksum(b"nothing holds these")
            ))
            .header("authorization", &bearer)
            .send()
            .await
            .assert_status(StatusCode::NOT_FOUND);
    }

    // 409: nothing references the address *yet*, because the caller's own upload of exactly
    // those bytes is still in flight. Transient, and the only account-scoped answer
    // this route gives.
    let coming = payload(b'y', 4096);
    let promised = checksum(&coming);
    let in_flight = fixture.open_session(&coming, "original", &bearer).await;
    for of in ["", "/chunk-hashes"] {
        client
            .get(&format!("/v1/blob/{promised}{of}"))
            .header("authorization", &bearer)
            .send()
            .await
            .assert_status(StatusCode::CONFLICT);
    }
    client
        .delete(&format!("/v1/upload/{in_flight}"))
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // 200, 206 and 304 all come from one `Delivery`, which is why they are declared together.
    for of in ["", "/chunk-hashes"] {
        client
            .get(&format!("/v1/blob/{address}{of}"))
            .header("authorization", &bearer)
            .send()
            .await
            .assert_status(StatusCode::OK);
    }
    for of in ["", "/chunk-hashes"] {
        client
            .get(&format!("/v1/blob/{address}{of}"))
            .header("authorization", &bearer)
            .header("range", "bytes=0-31")
            .send()
            .await
            .assert_status(StatusCode::PARTIAL_CONTENT);
    }
    for of in ["", "/chunk-hashes"] {
        client
            .get(&format!("/v1/blob/{address}{of}"))
            .header("authorization", &bearer)
            .header(
                "if-none-match",
                &format!("\"{address}{}\"", of.replace('/', "-")),
            )
            .send()
            .await
            .assert_status(StatusCode::NOT_MODIFIED);
    }
    // 412 and 416 come from the same `Delivery`: a precondition naming another representation,
    // and a range that starts past the last byte.
    for of in ["", "/chunk-hashes"] {
        client
            .get(&format!("/v1/blob/{address}{of}"))
            .header("authorization", &bearer)
            .header("if-match", "\"some-other-representation\"")
            .send()
            .await
            .assert_status(StatusCode::PRECONDITION_FAILED);
    }
    for of in ["", "/chunk-hashes"] {
        let unsatisfiable = client
            .get(&format!("/v1/blob/{address}{of}"))
            .header("authorization", &bearer)
            .header("range", "bytes=1000000000-")
            .send()
            .await;
        unsatisfiable.assert_status(StatusCode::RANGE_NOT_SATISFIABLE);
        let body: serde_json::Value = unsatisfiable.json();
        assert_eq!(
            body["code"], "error.request.range_not_satisfiable",
            "{body}"
        );
    }

    // 500: the index could not answer, which must never look like a missing blob.
    fixture.index.set_unavailable(true);
    for of in ["", "/chunk-hashes"] {
        client
            .get(&format!("/v1/blob/{address}{of}"))
            .header("authorization", &bearer)
            .send()
            .await
            .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    }
    fixture.index.set_unavailable(false);

    // 429: a federated peer over its events budget (invariant 21), the same admission
    // the feed charges — refused before the index is touched, which is why the address it names
    // does not have to exist.
    for _ in 0..capsule_server::counter::budgets::PEER_REQUESTS.limit {
        fixture
            .counters
            .hit(
                &capsule_server::counter::CounterKey::PeerRequests("other.test".to_owned()),
                capsule_server::counter::budgets::PEER_REQUESTS,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers");
    }
    for of in ["", "/chunk-hashes"] {
        client
            .get(&format!("/v1/blob/{address}{of}"))
            .header("authorization", &peer_bearer)
            .header(
                "x-capsule-request-signature",
                &support::request_signature(
                    &fixture,
                    "GET",
                    &format!("/v1/blob/{address}{of}"),
                    &peer_bearer,
                ),
            )
            .send()
            .await
            .assert_status(StatusCode::TOO_MANY_REQUESTS);
    }
    fixture
        .counters
        .reset(&capsule_server::counter::CounterKey::PeerRequests(
            "other.test".to_owned(),
        ))
        .await
        .expect("the counter answers");

    // 410 last, because it is the one that consumes the asset. A trashed asset serves on to its
    // readers until its retention window closes (#1192), so the walk moves it to trash with a
    // signed `delete` whose window is a second long, then moves the injected clock past it (by
    // seconds, so the walk's bearer stays live): the `410` is a deleted asset whose restore the
    // server would now refuse.
    {
        use capsule_server::index::{LifecycleOp, OpAction, OpBlob, OpOutcome};
        let row = fixture
            .index
            .read(&asset)
            .await
            .expect("the index reads")
            .expect("the row exists");
        let record = b"signed-delete-of-conformance-served";
        let provenance = capsule_server::blob::ContentAddress::parse(&checksum(record))
            .expect("a content address");
        fixture
            .blobs
            .put(&provenance, record)
            .await
            .expect("the store accepts");
        let window = jiff::SignedDuration::from_secs(1);
        let outcome = fixture
            .index
            .apply_op(LifecycleOp {
                terms: capsule_server::index::DeleteTerms::by_owner(&row.owner_id),
                asset_id: asset.clone(),
                owner_id: row.owner_id.clone(),
                album_id: row.album_id.clone(),
                action: OpAction::Delete,
                manifest_hash: capsule_core::crypto::hash::hash_bytes(record),
                prior_provenance_hash: row.chain_head,
                amk_version: 1,
                provenance: OpBlob {
                    address: provenance,
                    size: record.len() as u64,
                },
                metadata: None,
                original: None,
                releases: None,
                retention_until: Some(fixture.clock.now() + window),
                at: fixture.clock.now(),
            })
            .await
            .expect("the index applies");
        assert!(
            matches!(outcome, OpOutcome::Applied { .. }),
            "the delete applies: {outcome:?}"
        );
        fixture
            .clock
            .advance(window + jiff::SignedDuration::from_secs(1));
    }
    for of in ["", "/chunk-hashes"] {
        client
            .get(&format!("/v1/blob/{address}{of}"))
            .header("authorization", &bearer)
            .send()
            .await
            .assert_status(StatusCode::GONE);
    }

    // ── A deployment that does not federate (#509) ─────────────────────────────────────────
    // Off is the default, and every federation operation declares the `404` it answers then.
    // Switched off for these requests and back on, so the one server this walk drives
    // produces that `404` beside every federated `200`. No credential and no body: the gate
    // answers before either is read, which is the property `tests/federation.rs` asserts.
    fixture.federation.set_enabled(false);
    for (method, path) in [
        (
            kynos::http::Method::POST,
            "/v1/albums/anything/capabilities".to_owned(),
        ),
        (
            kynos::http::Method::DELETE,
            "/v1/albums/anything/capabilities/anything".to_owned(),
        ),
        (
            kynos::http::Method::POST,
            "/v1/federation/capabilities/refresh".to_owned(),
        ),
        (
            kynos::http::Method::POST,
            "/v1/federation/reports".to_owned(),
        ),
        (kynos::http::Method::POST, "/v1/federation/hints".to_owned()),
        (
            kynos::http::Method::POST,
            "/v1/federation/subscriptions".to_owned(),
        ),
        (
            kynos::http::Method::GET,
            "/v1/federation/subscriptions".to_owned(),
        ),
        (
            kynos::http::Method::DELETE,
            "/v1/federation/subscriptions/anything/anything".to_owned(),
        ),
        (
            kynos::http::Method::GET,
            "/v1/federation/subscriptions/anything/anything/assets".to_owned(),
        ),
        (
            kynos::http::Method::GET,
            "/v1/federation/subscriptions/anything/anything/assets/anything/metadata".to_owned(),
        ),
    ] {
        let refused = client
            .method(method.clone(), &path)
            .header("accept", "application/json")
            .send()
            .await;
        refused.assert_status(StatusCode::NOT_FOUND);
        let refused: serde_json::Value = refused.json();
        assert_eq!(
            refused["code"], "error.federation.not_configured",
            "{method} {path}"
        );
    }
    fixture.federation.set_enabled(true);

    // ── The federation capability lifecycle ───────────────────────────────────────
    // A member on the album's roster to mint for, applied through the store: the roster route
    // and its verification are `tests/roster.rs`'s, and this walk is about which statuses exist.
    {
        use capsule_server::membership::{MemberRole, MembershipStore as _, RosterRecord};
        fixture
            .members
            .apply_roster(
                RosterRecord {
                    album_id: support::album(),
                    roster_version: 3,
                    amk_epoch: 3,
                    attested_by_device: support::device(),
                    received_at: jiff::Timestamp::UNIX_EPOCH,
                    document: b"walk-v3".to_vec(),
                },
                vec![(
                    capsule_server::store::UserId::new(FEDERATED_MEMBER),
                    MemberRole::Reader,
                )],
            )
            .await
            .expect("the store applies");
    }
    // The album itself, bound to the caller: the walk's fixture seeds the *index* with the
    // album's assets but provisions no album row, and a capability is minted over an album the
    // caller owns.
    client
        .post("/v1/albums")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({ "album_id": support::album().as_str() }))
        .send()
        .await
        .assert_status(StatusCode::CREATED);
    let caps = format!("/v1/albums/{}/capabilities", support::album());
    let mint = |body: serde_json::Value| {
        client
            .post(&caps)
            .header("authorization", &bearer)
            .header("x-capsule-protocol", PROTOCOL_VERSION)
            .json(&body)
    };
    // Renewable, because the refresh operation below has to be reachable: a grant nobody made
    // renewable answers `403` on its first refresh, which is the default and is asserted in
    // `tests/federation.rs` rather than here.
    let request = json!({
        "peer": "other.test",
        "member": FEDERATED_MEMBER,
        "scope": "read",
        "renewable_for": 7 * 24 * 3600,
    });

    // 401 and 403 are the scheme's, as everywhere.
    client
        .post(&caps)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&request)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .post(&caps)
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&request)
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // 415 and 422 are the `Json` extractor's; 400 is the surface's own floor.
    client
        .post(&caps)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    mint(json!({ "peer": "other.test", "member": FEDERATED_MEMBER, "scope": "everything" }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    mint(json!({ "peer": "  ", "member": FEDERATED_MEMBER, "scope": "read" }))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 404: an album that is not the caller's, answered as not-found.
    client
        .post("/v1/albums/018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eff/capabilities")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .json(&request)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);

    // 409: a member the roster does not carry.
    mint(json!({
        "peer": "other.test",
        "member": "01937b7c-0000-7000-8000-0000000000cc",
        "scope": "read",
    }))
    .send()
    .await
    .assert_status(StatusCode::CONFLICT);

    // 429: the account's mint budget is spent — charged before any store is read.
    let mints = capsule_server::counter::CounterKey::CapabilityMints(support::user());
    for _ in 0..capsule_server::counter::budgets::CAPABILITY_MINTS.limit {
        fixture
            .counters
            .hit(
                &mints,
                capsule_server::counter::budgets::CAPABILITY_MINTS,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers");
    }
    mint(request.clone())
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture
        .counters
        .reset(&mints)
        .await
        .expect("the counter answers");

    // 500: the album store could not answer, which must never look like "not your album".
    fixture.albums.set_unavailable(true);
    mint(request.clone())
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.albums.set_unavailable(false);

    // 201: the grant itself.
    let minted: serde_json::Value = mint(request.clone())
        .send()
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let capability = format!(
        "Bearer {}",
        minted["token"].as_str().expect("a minted token")
    );

    // ── POST /v1/federation/capabilities/refresh ───────────────────────────────────────────
    // Signed as the peer signs: a session bearer ignores the header, and a capability needs it.
    let refresh = |credential: &str| {
        let path = "/v1/federation/capabilities/refresh";
        client
            .post(path)
            .header("authorization", credential)
            .header(
                "x-capsule-request-signature",
                &support::request_signature(&fixture, "POST", path, credential),
            )
            .header("x-capsule-protocol", PROTOCOL_VERSION)
    };
    refresh(&bearer)
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .post("/v1/federation/capabilities/refresh")
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    // 500: the store answers `find` — so the credential is admitted — and refuses the write.
    // A store that could not be read at all would be refused in the authenticator, which can
    // render only a `401`, so this is the one seam the coded `500` is reachable through.
    fixture.revocations.set_writes_unavailable(true);
    refresh(&capability)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.revocations.set_writes_unavailable(false);

    let refreshed: serde_json::Value = refresh(&capability)
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let successor = format!(
        "Bearer {}",
        refreshed["token"].as_str().expect("a successor token")
    );
    let successor_jti = refreshed["jti"].as_str().expect("a jti").to_owned();

    // 429: the peer over its events budget.
    for _ in 0..capsule_server::counter::budgets::PEER_REQUESTS.limit {
        fixture
            .counters
            .hit(
                &capsule_server::counter::CounterKey::PeerRequests("other.test".to_owned()),
                capsule_server::counter::budgets::PEER_REQUESTS,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers");
    }
    refresh(&successor)
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture
        .counters
        .reset(&capsule_server::counter::CounterKey::PeerRequests(
            "other.test".to_owned(),
        ))
        .await
        .expect("the counter answers");

    // 409: the member the grant was minted for has left the roster, so no successor will ever
    // be usable. Applied through the store, as the roster above was.
    {
        use capsule_server::membership::{MembershipStore as _, RosterRecord};
        fixture
            .members
            .apply_roster(
                RosterRecord {
                    album_id: support::album(),
                    roster_version: 4,
                    amk_epoch: 4,
                    attested_by_device: support::device(),
                    received_at: jiff::Timestamp::UNIX_EPOCH,
                    document: b"walk-v4".to_vec(),
                },
                vec![],
            )
            .await
            .expect("the store applies");
    }
    refresh(&successor)
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);

    // ── DELETE /v1/albums/{album_id}/capabilities/{jti} ────────────────────────────────────
    let revoke = format!("{caps}/{successor_jti}");
    client
        .delete(&revoke)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .delete(&revoke)
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .delete(&format!(
            "/v1/albums/018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eff/capabilities/{successor_jti}"
        ))
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    fixture.albums.set_unavailable(true);
    client
        .delete(&revoke)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.albums.set_unavailable(false);
    client
        .delete(&revoke)
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // ── POST /v1/federation/reports ──────────────────────────────────────────────
    // The report carries its own signature and no bearer, so the peer must be *pinned* before
    // anything it says can be verified: a peer nobody pinned is `403`, which is also what a
    // pinned peer with no key gets.
    // Reported against the account the fixture actually seeded: intake refuses a `reported_user`
    // this server does not host, because these operators could not act on it.
    let reported = support::user().as_str().to_owned();
    let (peer_signer, peer_public) = support::peer_keypair();
    let report = |body: serde_json::Value| {
        client
            .post("/v1/federation/reports")
            .header("x-capsule-protocol", PROTOCOL_VERSION)
            .json(&body)
    };
    let signed = |reason: Option<&str>| {
        support::signed_report(
            &peer_signer,
            REPORTING_PEER,
            &reported,
            &checksum(b"reported bytes"),
            &support::album(),
            reason,
            support::REPORTED_AT,
        )
    };
    report(signed(Some("csam")))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // 415 and 422 are the `Json` extractor's; 400 is the surface's own floor, decided before
    // any store is touched — which is why it answers even while the peer is unknown.
    client
        .post("/v1/federation/reports")
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    report(json!({ "reporting_server": 42 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    let mut malformed = signed(None);
    malformed["reported_at"] = json!("yesterday");
    report(malformed)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    {
        use capsule_server::federation::PeerStore as _;
        fixture
            .peers
            .pin(
                &capsule_server::federation::PeerId::new(REPORTING_PEER),
                peer_public,
                fixture.clock.now(),
            )
            .await
            .expect("the operator pins");
    }

    // 401: signed by a key that is not the pinned one.
    let (impostor, _) = support::peer_keypair();
    report(support::signed_report(
        &impostor,
        REPORTING_PEER,
        &reported,
        &checksum(b"reported bytes"),
        &support::album(),
        None,
        support::REPORTED_AT,
    ))
    .send()
    .await
    .assert_status(StatusCode::UNAUTHORIZED);

    // 202: filed for an operator to read.
    report(signed(Some("csam")))
        .send()
        .await
        .assert_status(StatusCode::ACCEPTED);

    // 500: the moderation store could not answer, so nothing was filed.
    fixture.moderation.set_unavailable(true);
    report(signed(Some("csam")))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.moderation.set_unavailable(false);

    // 429: this peer has said enough about this account for one hour.
    for _ in 0..capsule_server::counter::budgets::FEDERATED_REPORTS.limit {
        fixture
            .counters
            .hit(
                &capsule_server::counter::CounterKey::FederatedReports(format!(
                    "{REPORTING_PEER}:{reported}"
                )),
                capsule_server::counter::budgets::FEDERATED_REPORTS,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers");
    }
    report(signed(Some("csam")))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);

    // ── POST /v1/federation/hints ────────────────────────────────────────────────
    // Signed like a report, so the same walk: 415 and 422 are the extractor's, 400 the surface's
    // floor, 403 a home server nobody pinned, 401 a key that is not the pinned one, 202 a hint
    // received, 500 a receiver whose store could not answer, 429 a spent hint budget.
    let hint = |body: serde_json::Value| {
        client
            .post("/v1/federation/hints")
            .header("x-capsule-protocol", PROTOCOL_VERSION)
            .json(&body)
    };
    let (home_signer, home_public) = support::peer_keypair();
    let signed_hint =
        || support::signed_hint(&home_signer, HOME_PEER, "album", support::REPORTED_AT);
    client
        .post("/v1/federation/hints")
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    hint(json!({ "home_server": 42 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    let mut malformed = signed_hint();
    malformed["sent_at"] = json!("yesterday");
    hint(malformed)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    hint(signed_hint())
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    {
        use capsule_server::federation::PeerStore as _;
        fixture
            .peers
            .pin(
                &capsule_server::federation::PeerId::new(HOME_PEER),
                home_public,
                fixture.clock.now(),
            )
            .await
            .expect("the operator pins");
    }
    let (impostor, _) = support::peer_keypair();
    hint(support::signed_hint(
        &impostor,
        HOME_PEER,
        "album",
        support::REPORTED_AT,
    ))
    .send()
    .await
    .assert_status(StatusCode::UNAUTHORIZED);
    hint(signed_hint())
        .send()
        .await
        .assert_status(StatusCode::ACCEPTED);
    fixture
        .hints
        .answer(capsule_server::federation::pull::HintOutcome::Unavailable);
    hint(signed_hint())
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture
        .hints
        .answer(capsule_server::federation::pull::HintOutcome::Unchanged);
    for _ in 0..capsule_server::counter::budgets::FEDERATED_HINTS.limit {
        fixture
            .counters
            .hit(
                &capsule_server::counter::CounterKey::FederatedHints(HOME_PEER.to_owned()),
                capsule_server::counter::budgets::FEDERATED_HINTS,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers");
    }
    hint(signed_hint())
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);

    // ── POST /v1/storage/verify ────────────────────────────────────────────────────────────
    // 401 and 403 are the scheme's; 415 and 422 are the `Json` extractor's, declared on every
    // operation that takes a body.
    client
        .post("/v1/storage/verify")
        .json(&json!({ "assets": [] }))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .post("/v1/storage/verify")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .json(&json!({ "assets": [] }))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .post("/v1/storage/verify")
        .header("authorization", &bearer)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post("/v1/storage/verify")
        .header("authorization", &bearer)
        .json(&json!({ "assets": 42 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

    // 400: a well-formed body that is not a well-formed question.
    client
        .post("/v1/storage/verify")
        .header("authorization", &bearer)
        .json(&json!({ "assets": [] }))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 500: the index could not answer, which must never read as a durability finding.
    fixture.index.set_unavailable(true);
    client
        .post("/v1/storage/verify")
        .header("authorization", &bearer)
        .json(&json!({
            "assets": [{ "asset_id": "anything", "blob_hashes": [checksum(b"anything")] }],
        }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.index.set_unavailable(false);

    // 200: a verdict, even for an asset that does not exist — "not durable" is an answer, and
    // refusing would make it indistinguishable from "could not check".
    client
        .post("/v1/storage/verify")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({
            "assets": [{ "asset_id": "anything", "blob_hashes": [checksum(b"anything")] }],
        }))
        .send()
        .await
        .assert_status(StatusCode::OK);

    // 429: a signed verdict past the account's deep budget is refused whole.
    let signed = json!({
        "assets": [{ "asset_id": "anything", "blob_hashes": [checksum(b"anything")] }],
        "attestation_nonce": "ab".repeat(32),
    });
    fixture
        .spend_units(
            &CounterKey::DeepVerify(support::user()),
            budgets::DEEP_VERIFY_KIBIBYTES.limit,
            budgets::DEEP_VERIFY_KIBIBYTES,
        )
        .await;
    client
        .post("/v1/storage/verify")
        .header("authorization", &bearer)
        .json(&signed)
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);

    // ── POST /v1/sync/reannounce (#781) ────────────────────────────────────────────────────
    // 401 and 403 are the scheme's; 415 and 422 are the `Json` extractor's.
    client
        .post("/v1/sync/reannounce")
        .json(&json!({ "manifests": [] }))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .post("/v1/sync/reannounce")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .json(&json!({ "manifests": [] }))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .post("/v1/sync/reannounce")
        .header("authorization", &bearer)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post("/v1/sync/reannounce")
        .header("authorization", &bearer)
        .json(&json!({ "manifests": 42 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

    // 400: no manifests is not a question.
    client
        .post("/v1/sync/reannounce")
        .header("authorization", &bearer)
        .json(&json!({ "manifests": [] }))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 500: a manifest that reaches the write authority, which could not answer.
    let reannounced = support::signed_create(
        &fixture.clock,
        uuid::Uuid::parse_str("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5ea1").expect("a uuid"),
        b"reannounce-original",
        b"reannounce-metadata",
    );
    let reannounce_body = json!({
        "manifests": [base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &reannounced)],
    });
    fixture.authority.set_unavailable(true);
    client
        .post("/v1/sync/reannounce")
        .header("authorization", &bearer)
        .json(&reannounce_body)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.authority.set_unavailable(false);

    // 200: an answer per manifest, here that the store lacks what it names.
    client
        .post("/v1/sync/reannounce")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&reannounce_body)
        .send()
        .await
        .assert_status(StatusCode::OK);

    // ── /v1/auth/devices/directory ─────────────────────────────────────────────────────────
    // One identity key for the whole block: the account is anchored to the first key it
    // publishes under, so a fresh key per request would make every publish after the
    // first a 403 for the wrong reason.
    let account_ik = support::identity_key();
    let anchor = support::identity_header(&account_ik);
    let directory = support::signed_directory_by(&account_ik, 1);

    // 401 and 403 on both operations.
    client
        .post("/v1/auth/devices/directory")
        .header("x-capsule-identity-key", &anchor)
        .body("application/cbor", directory.clone())
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .get("/v1/auth/devices/directory/anyone")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .post("/v1/auth/devices/directory")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .header("x-capsule-identity-key", &anchor)
        .body("application/cbor", directory.clone())
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .get("/v1/auth/devices/directory/anyone")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // 415: the body is not CBOR. The `422` Kynos's own body rejection would also have declared
    // is gone, because `OpaqueBody` replaces the rejection with one a raw-bytes body can
    // actually produce — see `capsule_server::body`.
    client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .header("x-capsule-identity-key", &anchor)
        .body("application/json", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // 400 on publish: CBOR that is not a directory. 400 on fetch is the `Path` extractor's,
    // reached the only way a `String` path parameter can be: a segment that is not a string.
    client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .header("x-capsule-identity-key", &anchor)
        .body("application/cbor", "not a directory")
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .get("/v1/auth/devices/directory/%FF")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 404: nobody has published for this account yet.
    client
        .get(&format!("/v1/auth/devices/directory/{}", support::user()))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);

    // 500 on both: the store cannot answer.
    fixture.directories.set_unavailable(true);
    client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .header("x-capsule-identity-key", &anchor)
        .body("application/cbor", directory.clone())
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .get(&format!("/v1/auth/devices/directory/{}", support::user()))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.directories.set_unavailable(false);

    // 200 on publish, then 200 on fetch, then 409 on a version that does not advance.
    client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .header("x-capsule-identity-key", &anchor)
        .body("application/cbor", directory.clone())
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .get(&format!("/v1/auth/devices/directory/{}", support::user()))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .header("x-capsule-identity-key", &anchor)
        .body(
            "application/cbor",
            support::signed_directory_by(&account_ik, 1),
        )
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);

    // 403 on publish, the *other* way: the document is well-formed and correctly signed, but by
    // a key that is not this anchored account's. Distinct from the credential 403
    // above, which is the framework's.
    let impostor = support::identity_key();
    client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .header(
            "x-capsule-identity-key",
            &support::identity_header(&impostor),
        )
        .body(
            "application/cbor",
            support::signed_directory_by(&impostor, 9),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // ── POST /v1/albums/{album_id}/ops ─────────────────────────────────────────────────────
    // The asset every arm below acts on, published through the ports.
    let provenance = payload(b'p', 64);
    let created = checksum(&provenance);
    let provenance_address =
        capsule_server::blob::ContentAddress::parse(&created).expect("a content address");
    fixture
        .blobs
        .put(&provenance_address, &provenance)
        .await
        .expect("the store accepts");
    let asset = capsule_server::store::AssetId::new(support::OPS_ASSET);
    fixture
        .index
        .reserve(capsule_server::index::PendingAsset {
            created_by: capsule_server::store::UserId::new(support::owner().as_str()),
            asset_id: asset.clone(),
            owner_id: support::owner(),
            album_id: support::album(),
            protocol_version: PROTOCOL_VERSION.to_owned(),
            crypto_suite_id: capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            created_at: jiff::Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index reserves");
    for (role, at) in [
        (
            capsule_server::store::BlobRole::Provenance,
            provenance_address.clone(),
        ),
        (
            capsule_server::store::BlobRole::Metadata,
            capsule_server::blob::ContentAddress::parse(&checksum(b"ops-metadata"))
                .expect("a content address"),
        ),
    ] {
        fixture
            .index
            .record_blob(
                &asset,
                capsule_server::index::BlobRecord {
                    // The chain head, which the first lifecycle op has to name.
                    manifest_sha256: (role == capsule_server::store::BlobRole::Provenance).then(
                        || {
                            capsule_core::crypto::hash::Hash32::from_hex(at.as_str())
                                .expect("a digest")
                        },
                    ),
                    role,
                    address: at,
                    size: 64,
                    named: None,
                    amk_version: None,
                    finalized_at: jiff::Timestamp::UNIX_EPOCH,
                },
            )
            .await
            .expect("the index records");
    }
    let ops_path = format!("/v1/albums/{}/ops", support::album());

    // 401 and 403 (no capability on an album this caller does not hold).
    client
        .post(&ops_path)
        .json(&support::op_bundle(
            &fixture.clock,
            "delete",
            "c1",
            Some(&created),
        ))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    let elsewhere = support::second_album();
    let mut unwritable = support::op_bundle(&fixture.clock, "delete", "c1", Some(&created));
    unwritable["manifest_envelope"]["album_id"] = json!(elsewhere.as_str());
    client
        .post(&format!("/v1/albums/{elsewhere}/ops"))
        .header("authorization", &bearer)
        .json(&unwritable)
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // 415 and 422 are the `Json` extractor's; 400 is a manifest that fails the battery.
    client
        .post(&ops_path)
        .header("authorization", &bearer)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post(&ops_path)
        .header("authorization", &bearer)
        .json(&json!({ "manifest_envelope": 42 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    client
        .post(&ops_path)
        .header("authorization", &bearer)
        .json(&support::op_bundle(
            &fixture.clock,
            "create",
            "c1",
            Some(&created),
        ))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 426: a protocol version outside the accepted window.
    let mut ancient = support::op_bundle(&fixture.clock, "delete", "c1", Some(&created));
    ancient["manifest_envelope"]["protocol_version"] = json!("1999-01-01");
    client
        .post(&ops_path)
        .header("authorization", &bearer)
        .json(&ancient)
        .send()
        .await
        .assert_status(StatusCode::UPGRADE_REQUIRED);

    // 500: the index could not answer.
    fixture.index.set_unavailable(true);
    client
        .post(&ops_path)
        .header("authorization", &bearer)
        .json(&support::op_bundle(
            &fixture.clock,
            "delete",
            "c1",
            Some(&created),
        ))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.index.set_unavailable(false);

    // 200, then 409 for a manifest that no longer chains.
    client
        .post(&ops_path)
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&support::op_bundle(
            &fixture.clock,
            "delete",
            "c1",
            Some(&created),
        ))
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .post(&ops_path)
        .header("authorization", &bearer)
        .json(&support::op_bundle(
            &fixture.clock,
            "trash-restore",
            "c2",
            Some(&created),
        ))
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);

    // ── POST /v1/albums ────────────────────────────────────────────────────────────────────
    const DERIVED: &str = "0198f3c2-9c4a-7b3d-8f21-4d7c9a1b2e35";

    client
        .post("/v1/albums")
        .json(&json!({ "album_id": DERIVED }))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .post("/v1/albums")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .json(&json!({ "album_id": DERIVED }))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // 415 and 422 are the `Json` extractor's — the second reachable because the body is
    // strict, so an album *name* is a refusal rather than a silently-dropped field.
    client
        .post("/v1/albums")
        .header("authorization", &bearer)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post("/v1/albums")
        .header("authorization", &bearer)
        .json(&json!({ "album_id": DERIVED, "name": "Holidays" }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

    // 400: not a canonical UUID.
    client
        .post("/v1/albums")
        .header("authorization", &bearer)
        .json(&json!({ "album_id": "not-a-uuid" }))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 500: the store could not answer.
    fixture.albums.set_unavailable(true);
    client
        .post("/v1/albums")
        .header("authorization", &bearer)
        .json(&json!({ "album_id": DERIVED }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.albums.set_unavailable(false);

    // 201 then 200: idempotent by contract.
    client
        .post("/v1/albums")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({ "album_id": DERIVED }))
        .send()
        .await
        .assert_status(StatusCode::CREATED);
    client
        .post("/v1/albums")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({ "album_id": DERIVED }))
        .send()
        .await
        .assert_status(StatusCode::OK);

    Box::pin(default_album_block(
        client,
        &fixture,
        &bearer,
        &rotated.refresh_token,
        DERIVED,
    ))
    .await;

    // ── The album-upgrade ceremony ───────────────────────────────────────────────
    // Boxed like the drops block, and for the same reason: this walk drives every operation on
    // one client, and the generator holding all of it overflowed the test thread's stack once
    // the surface passed forty operations.
    Box::pin(upgrade_block(
        client,
        &fixture,
        &bearer,
        &rotated.refresh_token,
        DERIVED,
        &account_ik,
    ))
    .await;

    // ── PUT /v1/albums/{album_id}/roster ─────────────────────────────────────────
    Box::pin(roster_block(
        client,
        &fixture,
        &bearer,
        &rotated.refresh_token,
        DERIVED,
        &account_ik,
    ))
    .await;

    // ── GET /v1/quota ──────────────────────────────────────────────────────────────────────
    client
        .get("/v1/quota")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .get("/v1/quota")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    fixture.quotas.set_unavailable(true);
    client
        .get("/v1/quota")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.quotas.set_unavailable(false);
    client
        .get("/v1/quota")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);

    // ── GET /v1/upload/{id}/receipt ────────────────────────────────────────────────────────
    client
        .get("/v1/upload/anything/receipt")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .get("/v1/upload/anything/receipt")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    // 400 is the `Path` extractor's, reached the only way a `String` parameter allows.
    client
        .get("/v1/upload/%FF/receipt")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .get("/v1/upload/no-such-session/receipt")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    fixture.uploads.set_unavailable(true);
    client
        .get("/v1/upload/anything/receipt")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.uploads.set_unavailable(false);

    // 409 then 200: a session mid-transfer has no receipt yet, and a finalized one does.
    let receipt_bytes = payload(b'r', 8192);
    let opened: serde_json::Value = client
        .post("/v1/upload")
        .header("authorization", &bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("accept", "application/json")
        .json(&create_request(&fixture.clock, &receipt_bytes, "original"))
        .send()
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let receipt_session = opened["id"].as_str().expect("a session id").to_owned();
    client
        .get(&format!("/v1/upload/{receipt_session}/receipt"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);
    for offset in [0_usize, 4096] {
        client
            .patch(&format!("/v1/upload/{receipt_session}"))
            .header("authorization", &bearer)
            .header("x-capsule-protocol", PROTOCOL_VERSION)
            .header("x-capsule-offset", &offset.to_string())
            .header(
                "x-capsule-checksum",
                &checksum(&receipt_bytes[offset..offset + 4096]),
            )
            .body(
                "application/octet-stream",
                receipt_bytes[offset..offset + 4096].to_vec(),
            )
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }
    client
        .get(&format!("/v1/upload/{receipt_session}/receipt"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::OK);

    // ── GET /.well-known/capsule/attestation-keys ──────────────────────────────────────────
    // The one operation with no credential, deliberately: a client pinning the key that checks
    // the server's own liability must not need the server's permission to fetch it. So there is
    // no 401 to cover here, and its absence from the declared set is the assertion.
    client
        .get("/.well-known/capsule/attestation-keys")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);

    // ── The rest of the `.well-known/capsule` registry ───────────────────────────
    // Public for the same reason, so again there is no 401 in any of these declared sets and
    // again the absence is the assertion.
    for path in [
        "/.well-known/capsule/server-info",
        "/.well-known/capsule/deprecation",
        "/.well-known/capsule/revoked-jti",
    ] {
        client
            .get(path)
            .header("accept", "application/json")
            .send()
            .await
            .assert_status(StatusCode::OK);
    }

    // The revocation list's 503, which is a claim rather than a formality: the endpoint refuses
    // to serve an empty list on a storage failure, because an empty list is the strongest
    // statement it can make and a peer's fail-closed rule would believe it.
    fixture.revocations.set_unavailable(true);
    client
        .get("/.well-known/capsule/revoked-jti")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.revocations.set_unavailable(false);

    // ── Re-authentication and the cross-device add ────────────────────────────────
    // Before the ledger block, because a re-authentication is what reopens the freshness window
    // the enrollment gate reads.
    //
    // A fresh sign-in first: `bearer`'s own session was closed by the logout block above, and
    // re-authentication is the one operation here that needs a *live session record* rather
    // than a merely valid token — it moves a field on one. The bearer scheme distinguishes the two.
    let enrolling: capsule_server::routes::auth::TokenResponse = client
        .post("/v1/auth/login")
        .header("accept", "application/json")
        .json(&serde_json::json!({ "email": support::EMAIL, "password": support::PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let bearer = format!("Bearer {}", enrolling.access_token);

    client
        .post("/v1/auth/reauthenticate")
        .json(&serde_json::json!({ "password": support::PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .post("/v1/auth/reauthenticate")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .json(&serde_json::json!({ "password": support::PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .post("/v1/auth/reauthenticate")
        .header("authorization", &bearer)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post("/v1/auth/reauthenticate")
        .header("authorization", &bearer)
        .body("application/json", "{ not json")
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .post("/v1/auth/reauthenticate")
        .header("authorization", &bearer)
        .json(&serde_json::json!({ "password": 7 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

    // 429: the source has presented too many passwords. Refilled around the one request, so
    // nothing after this block inherits the state.
    let source = CounterKey::SignInSource("unknown".to_owned());
    fixture.spend_budget(&source, budgets::SIGN_IN_SOURCE).await;
    client
        .post("/v1/auth/reauthenticate")
        .header("authorization", &bearer)
        .json(&serde_json::json!({ "password": support::PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture.refill(&source).await;

    fixture.accounts.set_unavailable(true);
    client
        .post("/v1/auth/reauthenticate")
        .header("authorization", &bearer)
        .json(&serde_json::json!({ "password": support::PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.accounts.set_unavailable(false);

    client
        .post("/v1/auth/reauthenticate")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&serde_json::json!({ "password": support::PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::OK);

    // Enrollment: 401 and 500 first, then the 403 the freshness gate produces, then a 200 with
    // the window reopened.
    client
        .post("/v1/auth/devices/enroll")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .post("/v1/auth/devices/enroll")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    // The 500 comes from the *enrollment* store, not the session store. The
    // freshness gate reads `authenticated_at` off the credential the bearer scheme already
    // verified, so this operation no longer touches the session store at all — and a walk that
    // kept reaching for it would be exercising a path the handler does not have.
    fixture.enrollments.set_unavailable(true);
    client
        .post("/v1/auth/devices/enroll")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.enrollments.set_unavailable(false);

    let enrolled: serde_json::Value = client
        .post("/v1/auth/devices/enroll")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let code = enrolled["code"].as_str().expect("a code").to_owned();

    // Redeem: the body rejections, the 404, the 500, then the 200 that opens the channel.
    client
        .post("/v1/auth/devices/enroll/redeem")
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post("/v1/auth/devices/enroll/redeem")
        .body("application/json", "{ not json")
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .post("/v1/auth/devices/enroll/redeem")
        .json(&serde_json::json!({ "code": 7 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    client
        .post("/v1/auth/devices/enroll/redeem")
        .json(&serde_json::json!({ "code": "never issued" }))
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);

    let opened: serde_json::Value = client
        .post("/v1/auth/devices/enroll/redeem")
        .header("accept", "application/json")
        .json(&serde_json::json!({ "code": code }))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let channel = opened["channel_id"].as_str().expect("a channel").to_owned();
    let relay_path = format!("/v1/auth/devices/enroll/channel/{channel}");

    // 429 on the relay, both ways: the channel's own budget.
    let channel_key = CounterKey::EnrollmentRelay(channel.clone());
    fixture
        .spend_budget(&channel_key, budgets::ENROLLMENT_RELAY)
        .await;
    client
        .post(&relay_path)
        .json(&json!({ "direction": "to_enrollee", "payload": "x" }))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    client
        .get(&format!("{relay_path}?direction=to_enrollee"))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture.refill(&channel_key).await;

    // The relay's own answers.
    client
        .post(&relay_path)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post(&relay_path)
        .body("application/json", "{ not json")
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .post(&relay_path)
        .json(&serde_json::json!({ "direction": 7, "payload": "x" }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    client
        .post("/v1/auth/devices/enroll/channel/no-such-channel")
        .json(&serde_json::json!({ "direction": "to_enrollee", "payload": "x" }))
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .post(&relay_path)
        .json(&serde_json::json!({ "direction": "to_enrollee", "payload": "x" }))
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // The drain: a bad direction, a missing channel, a 400 from the `Path` extractor, then 200.
    client
        .get(&format!("{relay_path}?direction=sideways"))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .get("/v1/auth/devices/enroll/channel/no-such-channel?direction=to_enrollee")
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .get(&format!("{relay_path}?direction=to_enrollee"))
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);

    // The close: unauthenticated, insufficient, a 400 from the `Path` extractor, a 404 for a
    // channel that is not this account's, then the 204.
    client
        .delete(&relay_path)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .delete(&relay_path)
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .delete("/v1/auth/devices/enroll/channel/%FF")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .delete("/v1/auth/devices/enroll/channel/no-such-channel")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .delete(&relay_path)
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // The two extractor `400`s the relay and drain paths still owe, reached the only way a
    // `String` path parameter can be.
    client
        .post("/v1/auth/devices/enroll/channel/%FF")
        .json(&serde_json::json!({ "direction": "to_enrollee", "payload": "x" }))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .get("/v1/auth/devices/enroll/channel/%FF?direction=to_enrollee")
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 500 on all three relay operations: the channel store cannot answer.
    fixture.channels.set_unavailable(true);
    client
        .post(&relay_path)
        .json(&serde_json::json!({ "direction": "to_enrollee", "payload": "x" }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .get(&format!("{relay_path}?direction=to_enrollee"))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .delete(&relay_path)
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.channels.set_unavailable(false);

    // 429 on redeem: the budget of the source it came from, and then with that refilled, the
    // fallback spelling's deployment-wide one (issue #528). Eight digits, because only a guess
    // shaped like the fallback is charged to that bucket.
    let source = CounterKey::EnrollmentRedeemSource(
        capsule_server::client_addr::ClientAddr::new(None).source_key(),
    );
    fixture.refill(&source).await;
    fixture
        .spend_budget(
            &CounterKey::EnrollmentRedemption(
                capsule_server::counter::EnrollmentSpelling::Fallback,
            ),
            budgets::ENROLLMENT_REDEMPTION,
        )
        .await;
    client
        .post("/v1/auth/devices/enroll/redeem")
        .json(&serde_json::json!({ "code": "99999999" }))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);

    // 500 on redeem: the enrollment store cannot answer.
    fixture.enrollments.set_unavailable(true);
    client
        .post("/v1/auth/devices/enroll/redeem")
        .json(&serde_json::json!({ "code": "anything" }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.enrollments.set_unavailable(false);

    // ── The session ledger ───────────────────────────────────────────────
    // Before the escrow block, and before the global sign-out at the end, because a revoke
    // closes sessions the rest of the walk is using.
    client
        .get("/v1/auth/devices")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .delete("/v1/auth/devices/anything")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .get("/v1/auth/devices")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .delete("/v1/auth/devices/anything")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // 404: no live session of this account has that id. 400 is the `Path` extractor's, reached
    // the only way a `String` path parameter can be — a segment that is not a string.
    client
        .delete("/v1/auth/devices/01937b7c-0000-7000-8000-00000000dead")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .delete("/v1/auth/devices/%FF")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // A second sign-in, so there is a session this walk is not riding. It is opened *before*
    // the failure cases because the `DELETE`'s own 500 needs a target that really
    // exists: the handler reads the session, finds it, and then fails on the close. A target
    // that does not exist answers 404 and never reaches the store operation the 500 is about.
    let extra: capsule_server::routes::auth::TokenResponse = client
        .post("/v1/auth/login")
        .header("accept", "application/json")
        .json(&serde_json::json!({ "email": support::EMAIL, "password": support::PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let _ = &extra;
    let ledger: serde_json::Value = client
        .get("/v1/auth/devices")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let spare = ledger["sessions"]
        .as_array()
        .expect("a sessions array")
        .iter()
        .find(|s| s["current"] == serde_json::json!(false))
        .expect("the second sign-in is a spare session")["session_id"]
        .as_str()
        .expect("a session id")
        .to_owned();

    // 500 from each collaborator the listing reads, and from the close the revoke makes.
    fixture.sessions.set_unavailable_after_authentication(true);
    client
        .get("/v1/auth/devices")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .delete(&format!("/v1/auth/devices/{spare}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.sessions.set_unavailable_after_authentication(false);
    fixture.cohorts.set_unavailable(true);
    client
        .get("/v1/auth/devices")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.cohorts.set_unavailable(false);

    // And the 204 that ends it for real.
    client
        .delete(&format!("/v1/auth/devices/{spare}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // ── Guest drops ───────────────────────────────────────────────────────────────
    // In its own future, boxed: this walk drives every operation on one client — the recorder
    // is per-client — and inlining every block into one `async fn` overflowed the test thread's
    // stack once the surface passed forty operations. `Box::pin` moves each block's state to
    // the heap, which is the fix for a *generator* that is too large rather than for recursion.
    Box::pin(drops_block(
        client,
        &fixture,
        &bearer,
        &rotated.refresh_token,
    ))
    .await;

    // ── Share links ───────────────────────────────────────────────────────────────
    // The public path is walked last among the reads, because a revoked link is one of the
    // answers and revoking it ends the only live link this block makes.
    client
        .post("/v1/shares")
        .json(&serde_json::json!({ "opaque_id": "x", "metadata_hash": "y", "serves": [] }))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .delete("/v1/shares/anything")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .get("/v1/shares")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .get("/v1/shares")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .post("/v1/shares")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .json(&serde_json::json!({ "opaque_id": "x", "metadata_hash": "y", "serves": [] }))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .delete("/v1/shares/anything")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // The issue body's rejections.
    client
        .post("/v1/shares")
        .header("authorization", &bearer)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post("/v1/shares")
        .header("authorization", &bearer)
        .body("application/json", "{ not json")
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .post("/v1/shares")
        .header("authorization", &bearer)
        .json(&serde_json::json!({ "opaque_id": 7, "metadata_hash": "y", "serves": [] }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

    // A real link.
    let share_metadata = payload(b's', 64);
    let share_address =
        capsule_server::blob::ContentAddress::parse(&checksum(&share_metadata)).expect("address");
    let share_id = "abcdef0123456789abcdef0123456789";
    client
        .post("/v1/shares")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&serde_json::json!({
            "opaque_id": share_id,
            "metadata_hash": share_address.as_str(),
            "serves": [share_address.as_str()],
            "metadata_blob": base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                &share_metadata,
            ),
            "wrapped_secret": "AAAA",
        }))
        .send()
        .await
        .assert_status(StatusCode::CREATED);

    // The public path: 200 on all three, then the `Path` extractor's 400, then the one 404.
    client
        .get(&format!("/s/{share_id}"))
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .get(&format!("/s/{share_id}/wrapped-secret"))
        .send()
        .await
        .assert_status(StatusCode::OK);
    let served = client
        .get(&format!("/s/{share_id}/blob/{share_address}"))
        .send()
        .await;
    served.assert_status(StatusCode::OK);
    let share_etag = served.header("etag").expect("an etag").to_owned();

    // 206 from a range, and 304 from the validator this surface hands out.
    client
        .get(&format!("/s/{share_id}/blob/{share_address}"))
        .header("range", "bytes=0-15")
        .send()
        .await
        .assert_status(StatusCode::PARTIAL_CONTENT);
    client
        .get(&format!("/s/{share_id}/blob/{share_address}"))
        .header("if-none-match", &share_etag)
        .send()
        .await
        .assert_status(StatusCode::NOT_MODIFIED);
    // 412 from a precondition naming another representation, 416 from a range past the end.
    client
        .get(&format!("/s/{share_id}/blob/{share_address}"))
        .header("if-match", "\"some-other-representation\"")
        .send()
        .await
        .assert_status(StatusCode::PRECONDITION_FAILED);
    client
        .get(&format!("/s/{share_id}/blob/{share_address}"))
        .header("range", "bytes=1000000000-")
        .send()
        .await
        .assert_status(StatusCode::RANGE_NOT_SATISFIABLE);

    for path in [
        "/s/%FF".to_owned(),
        "/s/%FF/wrapped-secret".to_owned(),
        format!("/s/%FF/blob/{share_address}"),
    ] {
        client
            .get(&path)
            .send()
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }
    client
        .delete("/v1/shares/%FF")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 429 on all three public operations: the per-link budget, spent against an id
    // that does not exist so the live link this block made is untouched.
    let probed = "abcdef0123456789abcdef01234567dd";
    for _ in 0..60 {
        client.get(&format!("/s/{probed}")).send().await;
    }
    for path in [
        format!("/s/{probed}"),
        format!("/s/{probed}/wrapped-secret"),
        format!("/s/{probed}/blob/{share_address}"),
    ] {
        client
            .get(&path)
            .send()
            .await
            .assert_status(StatusCode::TOO_MANY_REQUESTS);
    }

    // The owner's list, and a page nobody returned.
    client
        .get("/v1/shares")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .get("/v1/shares?after=x")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 500 on every share operation: the store cannot answer.
    fixture.shares.set_unavailable(true);
    client
        .get("/v1/shares")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .post("/v1/shares")
        .header("authorization", &bearer)
        .json(&serde_json::json!({
            "opaque_id": share_id,
            "metadata_hash": share_address.as_str(),
            "serves": [share_address.as_str()],
            "metadata_blob": base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                &share_metadata,
            ),
        }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .delete(&format!("/v1/shares/{share_id}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    for path in [
        format!("/s/{share_id}"),
        format!("/s/{share_id}/wrapped-secret"),
        format!("/s/{share_id}/blob/{share_address}"),
    ] {
        client
            .get(&path)
            .send()
            .await
            .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    }
    fixture.shares.set_unavailable(false);

    // 204 on revoke, and then the one 404 the public path gives for everything.
    client
        .delete(&format!("/v1/shares/{share_id}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    for path in [
        format!("/s/{share_id}"),
        format!("/s/{share_id}/wrapped-secret"),
        format!("/s/{share_id}/blob/{share_address}"),
    ] {
        client
            .get(&path)
            .send()
            .await
            .assert_status(StatusCode::NOT_FOUND);
    }

    // ── The moderation record ─────────────────────────────────────────────────────
    client
        .get("/v1/moderation/record")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .get("/v1/moderation/record")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    fixture.moderation.set_unavailable(true);
    client
        .get("/v1/moderation/record")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.moderation.set_unavailable(false);
    client
        .get("/v1/moderation/record")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);

    Box::pin(user_blocks_block(
        client,
        &fixture,
        &bearer,
        &rotated.refresh_token,
    ))
    .await;

    // ── The account activity log ─────────────────────────────────────────────────
    client
        .get("/v1/auth/activity")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .get("/v1/auth/activity")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    fixture.activity.set_unavailable(true);
    let problem: serde_json::Value = client
        .get("/v1/auth/activity")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE)
        .json();
    assert_eq!(problem["code"], "error.auth.unavailable");
    fixture.activity.set_unavailable(false);
    client
        .get("/v1/auth/activity?limit=5")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);

    // ── Federation subscriptions ─────────────────────────────────────────────────
    // A member posts the capability an album's home server minted for this server. The home
    // server is staged as a codec of its own, whose key is pinned partway through so the
    // walk produces the unknown peer's `403` first.
    {
        use capsule_server::federation::{CapabilityCodec, MintRequest, PeerId, PeerStore as _};
        const HOME: &str = "home.subscribed.test";
        const SUBSCRIBED_ALBUM: &str = "01937b7c-0000-7000-8000-00000000c0de";
        let der = ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
            .expect("the platform generates a key");
        let home = CapabilityCodec::from_pkcs8(der.as_ref(), HOME, fixture.clock.clone())
            .expect("a fresh key parses");
        let invite = home
            .mint(&MintRequest {
                peer: PeerId::new(support::SERVER_ORIGIN),
                album: capsule_server::store::AlbumId::new(SUBSCRIBED_ALBUM),
                scope: capsule_server::federation::Scope::Read,
                min_protocol_version: PROTOCOL_VERSION.to_owned(),
                ttl: jiff::SignedDuration::from_hours(6),
            })
            .expect("it mints")
            .token;
        let subscription = json!({ "issuer": HOME, "token": invite });
        let refresh_bearer = format!("Bearer {}", rotated.refresh_token);

        client
            .post("/v1/federation/subscriptions")
            .json(&subscription)
            .send()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        client
            .post("/v1/federation/subscriptions")
            .header("authorization", &refresh_bearer)
            .json(&subscription)
            .send()
            .await
            .assert_status(StatusCode::FORBIDDEN);
        client
            .post("/v1/federation/subscriptions")
            .header("authorization", &bearer)
            .body("text/plain", "{}")
            .send()
            .await
            .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        client
            .post("/v1/federation/subscriptions")
            .header("authorization", &bearer)
            .json(&json!({ "issuer": 42 }))
            .send()
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        client
            .post("/v1/federation/subscriptions")
            .header("authorization", &bearer)
            .json(&json!({ "issuer": "https://home.subscribed.test/", "token": "t" }))
            .send()
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        // 403: nobody pinned the home server's key, so nothing it signed can be verified.
        client
            .post("/v1/federation/subscriptions")
            .header("authorization", &bearer)
            .json(&subscription)
            .send()
            .await
            .assert_status(StatusCode::FORBIDDEN);
        let key = home.verifying_key();
        fixture
            .peers
            .pin(&PeerId::new(HOME), key, fixture.clock.now())
            .await
            .expect("the operator pins");
        fixture.subscriptions.set_unavailable(true);
        client
            .post("/v1/federation/subscriptions")
            .header("authorization", &bearer)
            .json(&subscription)
            .send()
            .await
            .assert_status(StatusCode::SERVICE_UNAVAILABLE);
        fixture.subscriptions.set_unavailable(false);
        client
            .post("/v1/federation/subscriptions")
            .header("authorization", &bearer)
            .header("accept", "application/json")
            .json(&subscription)
            .send()
            .await
            .assert_status(StatusCode::CREATED);
        client
            .post("/v1/federation/subscriptions")
            .header("authorization", &bearer)
            .header("accept", "application/json")
            .json(&subscription)
            .send()
            .await
            .assert_status(StatusCode::OK);

        client
            .get("/v1/federation/subscriptions")
            .send()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        client
            .get("/v1/federation/subscriptions")
            .header("authorization", &refresh_bearer)
            .send()
            .await
            .assert_status(StatusCode::FORBIDDEN);
        fixture.subscriptions.set_unavailable(true);
        client
            .get("/v1/federation/subscriptions")
            .header("authorization", &bearer)
            .send()
            .await
            .assert_status(StatusCode::SERVICE_UNAVAILABLE);
        fixture.subscriptions.set_unavailable(false);
        let listed: serde_json::Value = client
            .get("/v1/federation/subscriptions")
            .header("authorization", &bearer)
            .header("accept", "application/json")
            .send()
            .await
            .assert_status(StatusCode::OK)
            .json();
        assert_eq!(listed["subscriptions"][0]["album_id"], SUBSCRIBED_ALBUM);

        // What was pulled for the subscription: 401, 403, 500 a subscription store that could
        // not answer, 404 an album the caller does not subscribe to, then 200 — the listing of
        // an album nothing was pulled for yet, and the metadata blob of an asset a page
        // committed.
        {
            use capsule_core::crypto::hash::hash_bytes;
            use capsule_server::federation::pull::PulledAlbums as _;
            use capsule_server::federation::pull::pulled::{
                AcceptedEntry, Change, PulledAlbum, ValidatedPage,
            };

            let assets = format!("/v1/federation/subscriptions/{HOME}/{SUBSCRIBED_ALBUM}/assets");
            let metadata = format!("{assets}/pulled-asset/metadata");
            let foreign = format!("/v1/federation/subscriptions/{HOME}/not-subscribed/assets");
            for path in [&assets, &metadata] {
                client
                    .get(path)
                    .send()
                    .await
                    .assert_status(StatusCode::UNAUTHORIZED);
                client
                    .get(path)
                    .header("authorization", &refresh_bearer)
                    .send()
                    .await
                    .assert_status(StatusCode::FORBIDDEN);
                fixture.subscriptions.set_unavailable(true);
                client
                    .get(path)
                    .header("authorization", &bearer)
                    .send()
                    .await
                    .assert_status(StatusCode::SERVICE_UNAVAILABLE);
                fixture.subscriptions.set_unavailable(false);
            }
            for path in [foreign.clone(), format!("{foreign}/pulled-asset/metadata")] {
                client
                    .get(&path)
                    .header("authorization", &bearer)
                    .header("accept", "application/json")
                    .send()
                    .await
                    .assert_status(StatusCode::NOT_FOUND);
            }
            client
                .get(&assets)
                .header("authorization", &bearer)
                .header("accept", "application/json")
                .send()
                .await
                .assert_status(StatusCode::OK);

            let sealed = b"a sealed metadata blob".to_vec();
            let committed = fixture
                .pulled
                .commit(
                    &capsule_server::federation::pull::JobKey::new(
                        PeerId::new(HOME),
                        capsule_server::store::AlbumId::new(SUBSCRIBED_ALBUM),
                    ),
                    None,
                    ValidatedPage {
                        entries: vec![AcceptedEntry {
                            asset_id: "pulled-asset".to_owned(),
                            sync_seq: 1,
                            change: Change::Created,
                            changed_at: fixture.now(),
                            manifest: Some(b"a record".to_vec()),
                            head: Some(hash_bytes(b"a record")),
                            metadata_blob: Some(hash_bytes(&sealed)),
                            blobs: Vec::new(),
                            derivative_manifests: Vec::new(),
                            original_held: true,
                            purged: false,
                        }],
                        metadata_blobs: [(hash_bytes(&sealed), sealed.clone())].into(),
                        state: PulledAlbum {
                            cursor: Some("c1".to_owned()),
                            high_water: Some(1),
                            ..PulledAlbum::default()
                        },
                    },
                )
                .await
                .expect("the store commits");
            assert_eq!(
                committed,
                capsule_server::federation::pull::pulled::Committed::Written
            );
            let served = client
                .get(&metadata)
                .header("authorization", &bearer)
                .header("accept", "application/octet-stream")
                .send()
                .await;
            served.assert_status(StatusCode::OK);
            assert_eq!(served.bytes().as_ref(), sealed.as_slice());
        }

        let unsubscribe = format!("/v1/federation/subscriptions/{HOME}/{SUBSCRIBED_ALBUM}");
        client
            .delete(&unsubscribe)
            .send()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        client
            .delete(&unsubscribe)
            .header("authorization", &refresh_bearer)
            .send()
            .await
            .assert_status(StatusCode::FORBIDDEN);
        fixture.subscriptions.set_unavailable(true);
        client
            .delete(&unsubscribe)
            .header("authorization", &bearer)
            .send()
            .await
            .assert_status(StatusCode::SERVICE_UNAVAILABLE);
        fixture.subscriptions.set_unavailable(false);
        client
            .delete(&unsubscribe)
            .header("authorization", &bearer)
            .send()
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }

    // ── The master-key escrow ────────────────────────────────────────────────────
    // The account's directory again, now with the device that signs its album keys.
    let mut owner = support::owner_keys::Owner::seeded();
    owner.identity = account_ik.clone();
    owner.publish(&fixture, 50, false).await;
    escrow_block(client, &fixture, &owner, &bearer, &rotated.refresh_token).await;

    // ── Taking the id of a library that began offline (#1720) ──────────────────────────────
    account_id_block(client, &fixture).await;

    // ── Ending an account whose keys were stolen (#1584) ──────────────────────────────────
    revocation_block(client, &fixture).await;

    // ── The album key escrows beside it (#741) ─────────────────────────────────────────────
    album_keys_block(client, &fixture, &owner, &bearer, &rotated.refresh_token).await;

    // ── The profile surface ──────────────────────────────────────────────────────
    profile_block(client, &fixture).await;

    // ── The second factor ────────────────────────────────────────────────────────
    totp_block(client, &fixture).await;

    // ── Upload hand-offs (#1481) ───────────────────────────────────────────────────────────
    Box::pin(hand_offs_block(
        client,
        &fixture,
        &bearer,
        &rotated.refresh_token,
    ))
    .await;

    // ── The per-account and per-source budgets of sign-in (#1542) ──────────────────────────
    account_budgets_block(client, &fixture, &bearer, &rotated.refresh_token).await;

    // ── Signing in through an identity provider ───────────────────────────────────
    oidc_block(client, &fixture).await;

    // ── Signing in without a browser: the device grant (issue #635) ────────────────────────
    oidc_device_block(client, &fixture).await;

    // ── The resumption listing and the durable custody chain ───────────
    // Both are plain authenticated reads over stores this walk has already filled, so they sit
    // here rather than in a block of their own.
    for (method, path) in [
        ("GET", "/v1/upload/sessions"),
        ("GET", "/v1/assets/anything/receipts"),
    ] {
        client
            .get(path)
            .send()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        client
            .get(path)
            .header(
                "authorization",
                &format!("Bearer {}", rotated.refresh_token),
            )
            .send()
            .await
            .assert_status(StatusCode::FORBIDDEN);
        let _ = method;
    }

    // 200 on both: the listing over whatever this walk left in flight, and the chain of the
    // asset it uploaded.
    client
        .get("/v1/upload/sessions")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .get(&format!("/v1/assets/{}/receipts", support::OPS_ASSET))
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);

    // 400 twice, and they are different faults: a `status` this server has no such state for,
    // and a path segment that is not UTF-8 at all.
    client
        .get("/v1/upload/sessions?status=complete")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .get("/v1/assets/%FF/receipts")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 404: an asset id that names nothing.
    client
        .get("/v1/assets/018f3f1e-0000-7000-8000-0000000c0ffe/receipts")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);

    // 500 from each one's own collaborator.
    fixture.uploads.set_unavailable(true);
    client
        .get("/v1/upload/sessions")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.uploads.set_unavailable(false);
    fixture.index.set_unavailable(true);
    client
        .get(&format!("/v1/assets/{}/receipts", support::OPS_ASSET))
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.index.set_unavailable(false);

    // ── A body that stalls (Kynos 0.6) ───────────────────────────────────────────
    stalled_bodies_block(client, &bearer).await;

    // ── The global sign-out ceremony ─────────────────────────────────────────────
    // Last, because a successful revoke closes every session this walk has been using. The
    // directory block above anchored the account to `account_ik`, which is the key the proof
    // has to be made under — that dependency is the ceremony, not test order.
    client
        .post("/v1/auth/logout/all/challenge")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .post("/v1/auth/logout/all/challenge")
        .header(
            "authorization",
            &format!("Bearer {}", rotated.refresh_token),
        )
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    fixture.challenges.set_unavailable(true);
    client
        .post("/v1/auth/logout/all/challenge")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.challenges.set_unavailable(false);

    let issued: serde_json::Value = client
        .post("/v1/auth/logout/all/challenge")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let challenge = issued["challenge"]
        .as_str()
        .expect("a challenge")
        .to_owned();

    // The revoke's body rejections: 415 for the wrong media type, 400 for JSON that does not
    // parse, 422 for JSON that parses and is not this request.
    client
        .post("/v1/auth/logout/all")
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post("/v1/auth/logout/all")
        .body("application/json", "{ not json")
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .post("/v1/auth/logout/all")
        .json(&serde_json::json!({ "challenge": 7 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

    // 401: a proof that does not verify. Burns a challenge, so this one is asked for on its own.
    let doomed: serde_json::Value = client
        .post("/v1/auth/logout/all/challenge")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    client
        .post("/v1/auth/logout/all")
        .json(&serde_json::json!({
            "challenge": doomed["challenge"],
            "proof": support::revoke_proof(&support::identity_key(), "not this challenge"),
        }))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    // 500: the challenge store cannot answer. The proof decodes first, so this reaches the
    // store rather than stopping at the body.
    fixture.challenges.set_unavailable(true);
    client
        .post("/v1/auth/logout/all")
        .json(&serde_json::json!({
            "challenge": challenge,
            "proof": support::revoke_proof(&account_ik, &challenge),
        }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.challenges.set_unavailable(false);

    // 200: the whole ceremony, against the directory the block above anchored.
    let final_challenge: serde_json::Value = client
        .post("/v1/auth/logout/all/challenge")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let final_challenge = final_challenge["challenge"].as_str().expect("a challenge");
    client
        .post("/v1/auth/logout/all")
        .header("accept", "application/json")
        .json(&serde_json::json!({
            "challenge": final_challenge,
            "proof": support::revoke_proof(&account_ik, final_challenge),
        }))
        .send()
        .await
        .assert_status(StatusCode::OK);

    // Nothing escaped the description on the way through, and nothing the description promises
    // was left unproduced.
    client.assert_conformance();
    client.assert_declared_responses_covered();
}

/// 408 is declared on every operation that reads a JSON body, because Kynos 0.6's body
/// extractors answer a body that stops arriving part-way with it (`BodyRejection::Stalled`).
/// So every such operation produces one here, from a body declared one octet long that never
/// arrives, and the coded-problem interceptor codes it `error.request.timeout`.
///
/// The two chunk routes declare a 408 of their own, `error.upload.chunk_timeout`, from
/// [`capsule_server::upload`]'s paced read over an octet-stream body; the upload walk produces
/// those, so they are left out by the media type they read.
async fn stalled_bodies_block(client: &support::Client, bearer: &str) {
    let document = capsule_server::openapi().expect("router describes itself");
    let document = serde_json::to_value(&document).expect("a document serializes");
    let mut stalled = 0_usize;
    for (method, template, operation) in operations(&document) {
        if operation.pointer("/responses/408").is_none()
            || operation
                .pointer("/requestBody/content/application~1json")
                .is_none()
        {
            continue;
        }
        let verb = kynos::http::Method::from_bytes(method.as_bytes()).expect("a method");
        let problem: serde_json::Value = client
            .method(verb, &concrete(&template))
            .header("authorization", bearer)
            .stalled_body("application/json")
            .send()
            .await
            .assert_status(StatusCode::REQUEST_TIMEOUT)
            .json();
        assert_eq!(
            problem["code"], "error.request.timeout",
            "{method} {template}: a stalled body's 408 carries the generic timeout code"
        );
        stalled += 1;
    }
    assert!(stalled > 20, "only {stalled} operations read a JSON body");
}

// ===========================================================================================
// The protocol handshake census (issue #404)
// ===========================================================================================

/// The three response headers the design puts on **every** response.
const WINDOW_HEADERS: [&str; 3] = [
    "X-Capsule-Protocol-Min",
    "X-Capsule-Protocol-Max",
    "X-Capsule-Min-Client-Build",
];

/// The three request headers the gate reads.
const HANDSHAKE_HEADERS: [&str; 3] = [
    "X-Capsule-Protocol",
    "X-Capsule-Crypto-Suite",
    "X-Capsule-Sidecar-Schema",
];

/// The operations the design exempts from the gate; every other operation is gated.
///
/// **Pinned on purpose.** The gate is a Kynos `Group` in `lib.rs::router`, so an operation
/// leaves it by a mount call moving — and a mount call moving must fail this test, because a
/// route outside the group silently drops a fail-closed rule. Asserted **never** to declare the
/// handshake: `/v1/version` is the reachability probe a
/// client hits before it knows the window; the `/.well-known/capsule/*` records are public
/// discovery; the `/s/{opaque_id}*` reads must answer an indistinguishable `404`
/// (share-links.md), which a `426` would turn into a probing oracle; the `/d/{opaque_id}*`
/// guest deposits and status probe have their protocol pinned at link issuance (web-upload.md); refreshing and
/// closing a session are upkeep an out-of-window client must still reach, since its reads are
/// admitted at any protocol date (#527).
const EXEMPT: &[(&str, &str)] = &[
    ("GET", "/livez"),
    ("GET", "/readyz"),
    ("GET", "/v1/version"),
    ("GET", "/.well-known/capsule/attestation-keys"),
    ("GET", "/.well-known/capsule/server-info"),
    ("GET", "/.well-known/capsule/deprecation"),
    ("GET", "/.well-known/capsule/revoked-jti"),
    ("GET", "/.well-known/capsule/account-revocations/{user_id}"),
    ("GET", "/s/{opaque_id}"),
    ("GET", "/s/{opaque_id}/wrapped-secret"),
    ("GET", "/s/{opaque_id}/blob/{hash}"),
    ("POST", "/d/{opaque_id}"),
    ("PATCH", "/d/{opaque_id}/{upload_id}"),
    ("GET", "/d/{opaque_id}/{upload_id}"),
    ("POST", "/v1/auth/refresh"),
    ("POST", "/v1/auth/logout"),
];

/// The HTTP methods a path item may carry, as the document spells them.
const METHODS: [&str; 9] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace", "query",
];

/// Every `(METHOD, template, operation)` in the emitted document.
fn operations(document: &serde_json::Value) -> Vec<(String, String, serde_json::Value)> {
    let mut found = Vec::new();
    for (path, item) in document["paths"].as_object().expect("paths") {
        for (method, operation) in item.as_object().expect("a path item") {
            if METHODS.contains(&method.as_str()) {
                found.push((method.to_uppercase(), path.clone(), operation.clone()));
            }
        }
    }
    assert!(!found.is_empty(), "the document describes no operation");
    found
}

/// A template with every `{variable}` replaced by a placeholder, so it can be requested.
fn concrete(template: &str) -> String {
    let mut path = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        path.push_str(&rest[..open]);
        path.push_str("anything");
        let close = rest[open..].find('}').expect("a balanced template") + open;
        rest = &rest[close + 1..];
    }
    path.push_str(rest);
    path
}

/// Whether `operation` declares a header parameter called `name`.
fn declares_header(operation: &serde_json::Value, name: &str) -> Option<serde_json::Value> {
    operation["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|parameter| {
            parameter["in"] == "header"
                && parameter["name"]
                    .as_str()
                    .is_some_and(|declared| declared.eq_ignore_ascii_case(name))
        })
        .cloned()
}

/// Every response of every operation declares the three window headers, required.
///
/// Over the emitted document rather than per route, because the property is the router's: the
/// advertising interceptor is mounted once, and Kynos describes an interceptor's headers on
/// success responses only, so the walk in `capsule_server::openapi` is what puts them on the
/// `426` a client needs them on most. This is the test that fails if either half goes missing.
#[test]
fn every_response_of_every_operation_declares_the_protocol_window() {
    let document = capsule_server::openapi().expect("router describes itself");
    let json = serde_json::to_value(&document).expect("a document serializes");

    let mut responses = 0_usize;
    for (method, path, operation) in operations(&json) {
        for (status, response) in operation["responses"].as_object().expect("responses") {
            for name in WINDOW_HEADERS {
                let header = &response["headers"][name];
                assert!(
                    header.is_object(),
                    "{method} {path} -> {status} does not declare {name}"
                );
                assert_eq!(
                    header["required"], true,
                    "{method} {path} -> {status} declares {name} as optional"
                );
            }
            responses += 1;
        }
    }
    assert!(responses > 100, "only {responses} responses were walked");
}

/// The names of the component schemas `schema` refers to, itself and at any depth.
fn referenced(schema: &serde_json::Value, schemas: &serde_json::Value, found: &mut Vec<String>) {
    match schema {
        serde_json::Value::Object(fields) => {
            if let Some(name) = fields.get("$ref").and_then(|r| r.as_str()) {
                let name = name.rsplit('/').next().expect("a component").to_owned();
                if !found.contains(&name) {
                    found.push(name.clone());
                    referenced(&schemas[&name], schemas, found);
                }
            }
            for value in fields.values() {
                referenced(value, schemas, found);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                referenced(item, schemas, found);
            }
        }
        _ => {}
    }
}

/// E1: every object a client can send in a JSON body refuses a field it does not declare, at any
/// depth. A server that ignored one would answer as if it had done what was asked.
#[test]
fn every_request_body_refuses_an_undeclared_field() {
    let document = capsule_server::openapi().expect("router describes itself");
    let json = serde_json::to_value(&document).expect("a document serializes");
    let schemas = &json["components"]["schemas"];

    let mut names = Vec::new();
    for (_, _, operation) in operations(&json) {
        referenced(
            &operation["requestBody"]["content"]["application/json"],
            schemas,
            &mut names,
        );
    }
    names.retain(|name| schemas[name]["properties"].is_object());
    assert!(names.len() > 30, "only {} bodies were found", names.len());
    let open: Vec<_> = names
        .iter()
        .filter(|name| schemas[name]["additionalProperties"] != false)
        .collect();
    assert!(open.is_empty(), "these accept an unknown field: {open:?}");
}

/// Whether `method` is one the design holds to the handshake's grammar only.
///
/// "Reads of any past version succeed" (threat-model/validation.md, Fail-Closed Rules): a
/// `GET` or `HEAD` with a grammatical `X-Capsule-Protocol` outside the window is admitted, and
/// only a write is refused with `426`.
fn is_read(method: &str) -> bool {
    method == "GET" || method == "HEAD"
}

/// Whether `(method, template)` is one the design exempts from the gate.
fn is_exempt(method: &str, template: &str) -> bool {
    EXEMPT
        .iter()
        .any(|(exempt_method, exempt_path)| *exempt_method == method && *exempt_path == template)
}

/// The operations declaring the handshake are exactly the ones outside [`EXEMPT`].
#[test]
fn the_handshake_is_declared_on_every_operation_but_the_exempt_sixteen() {
    let document = capsule_server::openapi().expect("router describes itself");
    let json = serde_json::to_value(&document).expect("a document serializes");

    let mut gated: Vec<(String, String)> = Vec::new();
    for (method, path, operation) in operations(&json) {
        let declared: Vec<&str> = HANDSHAKE_HEADERS
            .into_iter()
            .filter(|name| declares_header(&operation, name).is_some())
            .collect();
        if declared.is_empty() {
            continue;
        }
        assert_eq!(
            declared, HANDSHAKE_HEADERS,
            "{method} {path} declares part of the handshake, which no interceptor does"
        );
        let protocol = declares_header(&operation, "X-Capsule-Protocol").expect("declared");
        assert_eq!(
            protocol["required"], true,
            "{method} {path} declares X-Capsule-Protocol as optional and refuses without it"
        );
        assert!(
            operation["responses"]["400"].is_object(),
            "{method} {path} is gated and does not declare the gate's 400"
        );
        if is_read(&method) {
            assert!(
                !operation["responses"]["426"].is_object(),
                "{method} {path} is a read, admitted at any protocol date, and declares a 426 \
                 it never renders"
            );
        } else {
            assert!(
                operation["responses"]["426"].is_object(),
                "{method} {path} is a write and does not declare the gate's 426"
            );
        }
        gated.push((method, path));
    }
    gated.sort();

    let all: Vec<(String, String)> = operations(&json)
        .into_iter()
        .map(|(method, path, _)| (method, path))
        .collect();
    let mut expected: Vec<(String, String)> = all
        .iter()
        .filter(|(method, path)| !is_exempt(method, path))
        .cloned()
        .collect();
    expected.sort();
    assert_eq!(
        gated, expected,
        "the gated set is not \"everything but EXEMPT\"; `lib.rs::router` and this pin change \
         together"
    );
    assert_eq!(EXEMPT.len(), 16, "the design names sixteen exemptions");

    for (method, path) in EXEMPT {
        assert!(
            all.contains(&((*method).to_owned(), (*path).to_owned())),
            "{method} {path} is named exempt and is not in the document"
        );
        assert!(
            !gated.contains(&((*method).to_owned(), (*path).to_owned())),
            "{method} {path} is exempt by design and is gated"
        );
    }
}

/// On the wire: every operation answers with the window, and the gated ones refuse on it.
///
/// Driven by the document rather than a list, so an operation added tomorrow is walked
/// tomorrow. Path variables are filled with a placeholder; the gate runs before the path,
/// the credential or the body is looked at, so a `426` needs none of them to be right — and
/// an exempt operation answering anything *but* `426` to an ancient protocol is the exemption
/// observed rather than assumed.
#[tokio::test]
async fn the_protocol_window_rides_every_response_on_the_wire() {
    use capsule_server::upload::policy::{
        DEFAULT_MIN_CLIENT_BUILD, DEFAULT_PROTOCOL_MAX, DEFAULT_PROTOCOL_MIN,
    };

    let fixture = Fixture::working();
    let document = capsule_server::openapi().expect("router describes itself");
    let json = serde_json::to_value(&document).expect("a document serializes");

    let mut walked = 0_usize;
    for (method, template, operation) in operations(&json) {
        let path = concrete(&template);
        let gated = declares_header(&operation, "X-Capsule-Protocol").is_some();
        let verb = kynos::http::Method::from_bytes(method.as_bytes()).expect("a method");

        // Ancient, and therefore outside any window this server will ever accept.
        let ancient = fixture
            .client
            .method(verb.clone(), &path)
            .header("x-capsule-protocol", "2000-01-01")
            .send()
            .await;
        for (name, expected) in [
            ("x-capsule-protocol-min", DEFAULT_PROTOCOL_MIN),
            ("x-capsule-protocol-max", DEFAULT_PROTOCOL_MAX),
            ("x-capsule-min-client-build", DEFAULT_MIN_CLIENT_BUILD),
        ] {
            assert_eq!(
                ancient.header(name),
                Some(expected),
                "{method} {template} answered {} without {name}",
                ancient.status()
            );
        }

        if !gated || is_read(&method) {
            // Not gated, or a read: an ancient protocol date is never a 426 here. What the
            // operation answers instead is its own business (a 401 with no credential, most
            // often), and it carries the window either way.
            assert_ne!(
                ancient.status(),
                StatusCode::UPGRADE_REQUIRED,
                "{method} {template} refused a read on the protocol; reads of any version succeed"
            );
        } else {
            ancient.assert_status(StatusCode::UPGRADE_REQUIRED);
            let body: serde_json::Value = ancient.json();
            assert_eq!(
                body["code"], "error.protocol.version_unsupported",
                "{method} {template}: {body}"
            );
        }
        if !gated {
            walked += 1;
            continue;
        }

        // Each malformed spelling is the gate's coded 400, and each leaves with the window.
        for (name, value) in [
            ("x-capsule-protocol", "yesterday"),
            ("x-capsule-crypto-suite", "9999"),
            ("x-capsule-crypto-suite", "one"),
            ("x-capsule-sidecar-schema", "9"),
        ] {
            let refused = fixture
                .client
                .method(verb.clone(), &path)
                .header(name, value)
                .send()
                .await;
            refused.assert_status(StatusCode::BAD_REQUEST);
            refused.assert_header("x-capsule-protocol-min", DEFAULT_PROTOCOL_MIN);
            if method != "HEAD" {
                let body: serde_json::Value = refused.json();
                assert_eq!(
                    body["code"], "error.request.malformed",
                    "{method} {template} with {name}: {value}: {body}"
                );
            }
        }
        fixture
            .client
            .raw()
            .method(verb, &path)
            .send()
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        walked += 1;
    }
    assert_eq!(walked, operations(&json).len());
}

/// An unreachable database is one answer on the whole surface: `503` with `Retry-After`, never a
/// bare `500` and never a `401` (#1439, #1699).
///
/// Every operation a session guards is asked while the ledger cannot be read. The operations no
/// session guards have their own stores broken one at a time by
/// `every_declared_response_is_exercised`, so for them the document is the table: what still
/// declares a `500` is a session whose bytes are gone, which no wait repairs.
#[tokio::test]
async fn an_unreachable_store_is_503_with_retry_after_on_every_route() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    fixture.sessions.set_unavailable(true);

    let json: serde_json::Value =
        serde_json::to_value(capsule_server::openapi().expect("router describes itself"))
            .expect("a document serializes");
    let mut guarded = 0;
    let mut internal = Vec::new();
    for (method, template, operation) in operations(&json) {
        let responses = &operation["responses"];
        if responses.get("500").is_some() {
            internal.push(format!("{method} {template}"));
        }
        if !operation["security"].as_array().is_some_and(|schemes| {
            schemes.iter().all(|scheme| scheme.get("bearer").is_some()) && !schemes.is_empty()
        }) {
            continue;
        }
        let path = concrete(&template);
        let verb = kynos::http::Method::from_bytes(method.as_bytes()).expect("a method");
        let refused = fixture
            .client
            .method(verb, &path)
            .header("authorization", &bearer)
            .send()
            .await;
        assert_eq!(
            refused.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {template}"
        );
        refused.assert_header("retry-after", "30");
        guarded += 1;
    }
    assert!(
        guarded > 40,
        "only {guarded} guarded operations were walked"
    );
    assert_eq!(
        internal,
        ["PATCH /d/{opaque_id}/{upload_id}", "PATCH /v1/upload/{id}",]
    );
}

/// A request no operation answers carries the window too (issue #621).
///
/// The census above walks the operations the document describes, so it never reaches the
/// router's own fallbacks: an unrouted `404`, and the `405` for a path that exists under another
/// method. `Negotiation` is the root router's interceptor, which Kynos runs around those as well,
/// and `CodedProblems` beside it gives each its catalog code rather than the unmapped fallback.
#[tokio::test]
async fn an_unrouted_404_and_405_carry_the_protocol_window() {
    use capsule_server::upload::policy::{
        DEFAULT_MIN_CLIENT_BUILD, DEFAULT_PROTOCOL_MAX, DEFAULT_PROTOCOL_MIN,
    };

    let fixture = Fixture::working();
    for (method, path, status, code) in [
        (
            kynos::http::Method::GET,
            "/v1/no-such-route",
            StatusCode::NOT_FOUND,
            "error.request.not_found",
        ),
        (
            // `/v1/version` is mounted for `GET` only, and `DELETE` is a method other
            // operations answer, so this is a `405` rather than a `501`.
            kynos::http::Method::DELETE,
            "/v1/version",
            StatusCode::METHOD_NOT_ALLOWED,
            "error.request.method_not_allowed",
        ),
    ] {
        let response = fixture.client.method(method.clone(), path).send().await;
        response.assert_status(status);
        for (name, expected) in [
            ("x-capsule-protocol-min", DEFAULT_PROTOCOL_MIN),
            ("x-capsule-protocol-max", DEFAULT_PROTOCOL_MAX),
            ("x-capsule-min-client-build", DEFAULT_MIN_CLIENT_BUILD),
        ] {
            assert_eq!(
                response.header(name),
                Some(expected),
                "{method} {path} answered {status} without {name}"
            );
        }
        let body: serde_json::Value = response.json();
        assert_eq!(body["code"], code, "{method} {path}: {body}");
    }
}

/// One gated route per module, held to the handshake before anything else is read (issue #404).
///
/// The wire census above walks every operation; this is the same fact at reading size, in the
/// shape `api-surfaces.md` asks for — "drive every fail-closed handshake rule through
/// representative routes in each module and assert the same headers, status, and `error.*`
/// code". No credential, no body, no real path variable: the gate answers first. A write with an
/// ancient protocol date is `426`; a read with the same date is admitted and answers whatever it
/// answers — a `401` here, since nothing is signed in — with the window on it; every gated
/// operation without the header is the gate's `400`.
#[tokio::test]
async fn a_representative_route_per_module_holds_the_handshake_before_anything_else() {
    use capsule_server::upload::policy::{DEFAULT_PROTOCOL_MAX, DEFAULT_PROTOCOL_MIN};

    let fixture = Fixture::working();
    for (method, path) in [
        ("POST", "/v1/auth/login"),
        ("GET", "/v1/auth/profile"),
        ("POST", "/v1/auth/totp/enroll"),
        ("GET", "/v1/auth/devices"),
        ("POST", "/v1/auth/devices/directory"),
        ("PUT", "/v1/auth/escrow"),
        ("POST", "/v1/auth/devices/enroll"),
        ("POST", "/v1/albums"),
        ("POST", "/v1/albums/anything/upgrade"),
        ("GET", "/v1/quota"),
        ("GET", "/v1/moderation/record"),
        ("POST", "/v1/upload"),
        ("GET", "/v1/upload/sessions"),
        ("GET", "/v1/upload/anything/receipt"),
        ("POST", "/v1/albums/anything/ops"),
        ("GET", "/v1/sync"),
        ("GET", "/v1/blob/deadbeef"),
        ("GET", "/v1/blob/deadbeef/chunk-hashes"),
        ("POST", "/v1/storage/verify"),
        ("GET", "/v1/assets/anything/receipts"),
        ("POST", "/v1/shares"),
        ("GET", "/v1/shares"),
        ("POST", "/v1/drops/links"),
    ] {
        let verb = kynos::http::Method::from_bytes(method.as_bytes()).expect("a method");

        // Outside the window.
        let ancient = fixture
            .client
            .method(verb.clone(), path)
            .header("x-capsule-protocol", "2000-01-01")
            .send()
            .await;
        ancient.assert_header("x-capsule-protocol-min", DEFAULT_PROTOCOL_MIN);
        ancient.assert_header("x-capsule-protocol-max", DEFAULT_PROTOCOL_MAX);
        ancient.assert_header("x-capsule-min-client-build", "0.0.0");
        if is_read(method) {
            ancient.assert_status(StatusCode::UNAUTHORIZED);
        } else {
            ancient.assert_status(StatusCode::UPGRADE_REQUIRED);
            let body: serde_json::Value = ancient.json();
            assert_eq!(
                body["code"], "error.protocol.version_unsupported",
                "{method} {path}: {body}"
            );
        }

        // Absent: the gate's 400, still carrying the window.
        let missing = fixture.client.raw().method(verb, path).send().await;
        missing.assert_status(StatusCode::BAD_REQUEST);
        missing.assert_header("x-capsule-protocol-min", DEFAULT_PROTOCOL_MIN);
        let body: serde_json::Value = missing.json();
        assert_eq!(
            body["code"], "error.request.malformed",
            "{method} {path}: {body}"
        );
    }
}

/// One `bearer` component, and every secured operation names it.
///
/// The two read primitives accept a session token *or* a federation capability through a second
/// scheme type registered under the same component name. What that must not do is split the
/// carriage in the document: the generated SDK attaches its credential by this one key, so the
/// component set stays one entry with the session scheme's description and every operation's
/// `security` is the same requirement it was before the capability arm existed.
#[test]
fn the_bearer_scheme_is_one_component_and_every_secured_operation_names_it() {
    let document = capsule_server::openapi().expect("router describes itself");
    let document = serde_json::to_value(&document).expect("a document serializes");
    let schemes = document["components"]["securitySchemes"]
        .as_object()
        .expect("security schemes are an object");
    assert_eq!(schemes.keys().collect::<Vec<_>>(), ["bearer"]);
    assert_eq!(
        schemes["bearer"],
        json!({
            "type": "http",
            "scheme": "bearer",
            "bearerFormat": "JWT",
            "description": "A Capsule bearer credential: a short-lived access token, issued by \
                            `POST /v1/auth/login` and rotated by `POST /v1/auth/refresh`, or, on \
                            the federation pull reads, a federation capability.",
        })
    );
    let mut secured = 0;
    for (method, template, operation) in operations(&document) {
        if let Some(security) = operation.get("security") {
            assert_eq!(security, &json!([{ "bearer": [] }]), "{method} {template}");
            secured += 1;
        }
    }
    assert!(
        secured > 40,
        "the secured surface did not describe: {secured}"
    );
    for template in [
        "/v1/sync",
        "/v1/blob/{hash}",
        "/v1/blob/{hash}/chunk-hashes",
    ] {
        assert_eq!(
            document["paths"][template]["get"]["security"],
            json!([{ "bearer": [] }]),
            "{template} keeps the one requirement"
        );
    }
}

/// The router builds and describes itself.
///
/// `openapi()` is the only path from this code to a description — there is no document to
/// hand-edit — so a failure here means the types cannot be described, which is a design fault
/// rather than a documentation one.
#[test]
fn the_router_emits_a_document() {
    let document = capsule_server::openapi().expect("router describes itself");
    let json = document.to_json().expect("document serializes");

    assert!(
        json.contains("/v1/version"),
        "the emitted document must carry the operation the server serves"
    );
}

/// No album-shaped schema carries a plaintext title.
///
/// The Salvo schema had `albums.name` and `albums.description` as plaintext Postgres columns —
/// a residue of the pre-key-free design, and on a key-free server a privacy defect rather than
/// dead weight. This port simply never declared them, which is the cheapest possible
/// resolution and also the easiest to undo by accident: somebody adds a convenience field to
/// an album response and the server is holding user content again.
///
/// So the guard is on the **emitted document**, not on a Rust struct. It walks every schema
/// whose name mentions an album and asserts none of them has a `name` or `description`
/// property. `VersionResponse` legitimately has a `name` — the server's own package name — and
/// is exactly why this is scoped to album schemas rather than banning the word.
#[test]
fn no_album_schema_carries_a_plaintext_title() {
    let document = capsule_server::openapi().expect("router describes itself");
    let json: serde_json::Value =
        serde_json::from_str(&document.to_json().expect("document serializes"))
            .expect("the document is JSON");

    let schemas = json["components"]["schemas"]
        .as_object()
        .expect("the document declares schemas");

    let mut checked = 0;
    for (name, schema) in schemas {
        if !name.to_lowercase().contains("album") {
            continue;
        }
        checked += 1;
        let Some(properties) = schema["properties"].as_object() else {
            continue;
        };
        for forbidden in ["name", "description", "album_name", "album_description"] {
            assert!(
                !properties.contains_key(forbidden),
                "{name} declares `{forbidden}`: album titles are user content and belong in the \
                 encrypted sidecar, not on a key-free server"
            );
        }
    }
    assert!(
        checked > 0,
        "the guard checked nothing; the album schemas must have been renamed out from under it"
    );
}

/// The emitted document declares OpenAPI 3.2.
///
/// 3.2 is a project-level requirement, not a preference: spargen consumes this document to
/// generate the typed client, and 3.2 is what lets a stream and a binary body be *described*
/// rather than hand-parsed. A silent drop to the `openapi31` default would not fail any other
/// test here — the paths and schemas would still be right — so the version is asserted on its
/// own. It is a one-word difference in a feature list that changes what the client can express.
#[test]
fn the_document_declares_openapi_32() {
    let document = capsule_server::openapi().expect("router describes itself");
    let json = document.to_json().expect("document serializes");

    let parsed: serde_json::Value = serde_json::from_str(&json).expect("document is JSON");
    let version = parsed
        .get("openapi")
        .and_then(serde_json::Value::as_str)
        .expect("every OpenAPI document declares its version");

    assert!(
        version.starts_with("3.2"),
        "expected an OpenAPI 3.2 document, got {version:?} — check the `openapi32` feature"
    );
}

/// Every declared answer of ending an account and of the public record of it, on an account of its
/// own.
async fn revocation_block(client: &support::Client, fixture: &Fixture) {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use capsule_core::crypto::account_revocation::RevocationCore;

    const PATH: &str = "/v1/auth/account/revocation";
    let id = "01937b7c-0000-7000-8000-0000000000fd";
    let owner = support::owner_keys::Owner::of(&capsule_server::store::UserId::new(id));
    owner.publish(fixture, 1, false).await;
    let bearer = fixture.other_bearer(id).await;
    let certificate = RevocationCore {
        user_id: owner.id,
        revoked_at: "2026-01-02T00:00:00Z".to_owned(),
    }
    .sign(&owner.identity);
    let certificate = STANDARD
        .encode(capsule_core::cbor::to_canonical_vec(&certificate).expect("a certificate encodes"));
    let signed = serde_json::json!({ "certificate": certificate });
    let revoke = |bearer: Option<&str>, body: &serde_json::Value| {
        let mut request = client.post(PATH).header("accept", "application/json");
        if let Some(bearer) = bearer {
            request = request.header("authorization", bearer);
        }
        request.json(body).send()
    };
    let record = |id: &str| {
        client
            .get(&format!("/.well-known/capsule/account-revocations/{id}"))
            .header("accept", "application/json")
            .send()
    };

    revoke(None, &signed)
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .post(PATH)
        .header("authorization", &bearer)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    revoke(Some(&bearer), &serde_json::json!({}))
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    revoke(Some(&bearer), &serde_json::json!({ "certificate": "%%" }))
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    let another = support::owner_keys::Owner::seeded();
    let forged = RevocationCore {
        user_id: owner.id,
        revoked_at: "2026-01-02T00:00:00Z".to_owned(),
    }
    .sign(&another.identity);
    let forged = STANDARD
        .encode(capsule_core::cbor::to_canonical_vec(&forged).expect("a certificate encodes"));
    revoke(Some(&bearer), &serde_json::json!({ "certificate": forged }))
        .await
        .assert_status(StatusCode::FORBIDDEN);
    record(id).await.assert_status(StatusCode::NOT_FOUND);
    record("%FF").await.assert_status(StatusCode::BAD_REQUEST);

    fixture.directories.set_unavailable(true);
    revoke(Some(&bearer), &signed)
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    record(id)
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.directories.set_unavailable(false);

    revoke(Some(&bearer), &signed)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    record(id).await.assert_status(StatusCode::OK);
    client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .header(
            "x-capsule-identity-key",
            &support::identity_header(&owner.identity),
        )
        .body(
            "application/cbor",
            owner.directory(2, false, None, Vec::new()),
        )
        .send()
        .await
        .assert_status(StatusCode::GONE);
}

/// Every declared answer of `POST /v1/auth/account-id`, on an account of its own.
async fn account_id_block(client: &support::Client, fixture: &Fixture) {
    const PATH: &str = "/v1/auth/account-id";
    let post = |bearer: Option<String>, body: serde_json::Value| {
        let mut request = client.post(PATH).header("accept", "application/json");
        if let Some(bearer) = bearer {
            request = request.header("authorization", &format!("Bearer {bearer}"));
        }
        request.json(&body).send()
    };
    let tokens: serde_json::Value = client
        .post("/v1/auth/register")
        .header("accept", "application/json")
        .json(&support::registration("moves@example.test", PASSWORD))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let access = tokens["access_token"].as_str().expect("a token").to_owned();
    let refresh = tokens["refresh_token"]
        .as_str()
        .expect("a token")
        .to_owned();
    let profile: serde_json::Value = client
        .get("/v1/auth/profile")
        .header("authorization", &format!("Bearer {access}"))
        .send()
        .await
        .json();
    let from: uuid::Uuid = profile["user_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .expect("an id");
    let to = uuid::Uuid::now_v7();
    let good = support::account_id_change(from, to);

    post(None, good.clone())
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    post(Some(refresh), good.clone())
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .post(PATH)
        .header("authorization", &format!("Bearer {access}"))
        .body("application/json", "{")
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .post(PATH)
        .header("authorization", &format!("Bearer {access}"))
        .body("text/plain", "x")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    post(Some(access.clone()), serde_json::json!({ "account_id": 1 }))
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    let unproven: serde_json::Value = post(
        Some(access.clone()),
        support::account_id_change(uuid::Uuid::now_v7(), to),
    )
    .await
    .assert_status(StatusCode::BAD_REQUEST)
    .json();
    assert_eq!(unproven["code"], "error.auth.registration_proof_invalid");
    fixture.escrows.set_unavailable(true);
    post(Some(access.clone()), good.clone())
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.escrows.set_unavailable(false);
    let used: serde_json::Value = post(
        Some(access.clone()),
        support::account_id_change(
            from,
            uuid::Uuid::parse_str(support::user().as_str()).expect("the seeded id"),
        ),
    )
    .await
    .assert_status(StatusCode::CONFLICT)
    .json();
    assert_eq!(used["code"], "error.auth.account_id_used");
    post(Some(access), good).await.assert_status(StatusCode::OK);
}

/// Every declared answer of `PUT`/`GET /v1/auth/escrow` and of its status: the `404` before
/// anything is stored, which is why the order matters.
async fn escrow_block(
    client: &support::Client,
    fixture: &Fixture,
    owner: &support::owner_keys::Owner,
    bearer: &str,
    refresh_token: &str,
) {
    const PATH: &str = "/v1/auth/escrow";
    const STATUS: &str = "/v1/auth/escrow/status";
    let refresh = format!("Bearer {refresh_token}");
    let secret = owner.secret("the walk's");
    let first = owner.root(1, 1, &secret, None);
    let store = async |bearer: Option<&str>, media: &str, body: Vec<u8>, expect| {
        let mut request = client.put(PATH).header("accept", "application/json");
        if let Some(bearer) = bearer {
            request = request.header("authorization", bearer);
        }
        request.body(media, body).send().await.assert_status(expect);
    };
    let read = async |bearer: Option<&str>, expect| {
        for path in [PATH, STATUS] {
            let mut request = client.get(path);
            if let Some(bearer) = bearer {
                request = request.header("authorization", bearer);
            }
            request.send().await.assert_status(expect);
        }
    };
    let octets = "application/octet-stream";

    store(None, octets, first.clone(), StatusCode::UNAUTHORIZED).await;
    store(Some(&refresh), octets, first.clone(), StatusCode::FORBIDDEN).await;
    read(None, StatusCode::UNAUTHORIZED).await;
    read(Some(&refresh), StatusCode::FORBIDDEN).await;
    let bearer = Some(bearer);
    let json = "application/json";
    store(
        bearer,
        json,
        b"{}".to_vec(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
    )
    .await;
    store(bearer, octets, Vec::new(), StatusCode::BAD_REQUEST).await;
    read(bearer, StatusCode::NOT_FOUND).await;
    let ahead = owner.root(u64::MAX, 1, &secret, None);
    store(bearer, octets, ahead, StatusCode::CONFLICT).await;
    let forged = support::owner_keys::Owner::seeded().root(1, 1, &secret, None);
    store(bearer, octets, forged, StatusCode::FORBIDDEN).await;

    fixture.escrows.set_unavailable(true);
    store(
        bearer,
        octets,
        first.clone(),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    read(bearer, StatusCode::SERVICE_UNAVAILABLE).await;
    fixture.escrows.set_unavailable(false);

    store(bearer, octets, first, StatusCode::OK).await;
    read(bearer, StatusCode::OK).await;
}

/// Every declared answer of `PUT /v1/auth/escrow/albums/{album_id}` and
/// `GET /v1/auth/escrow/albums`, in the escrow block's order.
async fn album_keys_block(
    client: &support::Client,
    fixture: &Fixture,
    owner: &support::owner_keys::Owner,
    bearer: &str,
    refresh_token: &str,
) {
    const ALBUM: &str = "/v1/auth/escrow/albums/0198f3c2-9c4a-7b3d-8f21-4d7c9a1b2e35";
    const LIST: &str = "/v1/auth/escrow/albums";
    let refresh = format!("Bearer {refresh_token}");
    let id = "0198f3c2-9c4a-7b3d-8f21-4d7c9a1b2e35";
    let first = owner.album(id, 1, vec![5; 96]);

    // 401 without a credential; 403 with a refresh token where an access token belongs.
    client
        .put(ALBUM)
        .body("application/octet-stream", vec![5_u8; 96])
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .get(LIST)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .put(ALBUM)
        .header("authorization", &refresh)
        .body("application/octet-stream", vec![5_u8; 96])
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .get(LIST)
        .header("authorization", &refresh)
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // 415: not octet-stream. 400 twice: an empty body, and a path naming no album.
    client
        .put(ALBUM)
        .header("authorization", bearer)
        .body("application/json", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .put(ALBUM)
        .header("authorization", bearer)
        .body("application/octet-stream", Vec::<u8>::new())
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .put("/v1/auth/escrow/albums/not-an-album")
        .header("authorization", bearer)
        .body("application/octet-stream", vec![5_u8; 96])
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 403 for a store no device signed, and 409 for one that is not the next generation.
    let forged = support::owner_keys::Owner::seeded().album(id, 1, vec![5; 96]);
    let ahead = owner.album(id, u64::MAX, vec![5; 96]);
    for (escrow, expect) in [
        (forged, StatusCode::FORBIDDEN),
        (ahead, StatusCode::CONFLICT),
    ] {
        client
            .put(ALBUM)
            .header("authorization", bearer)
            .body("application/octet-stream", escrow)
            .send()
            .await
            .assert_status(expect);
    }

    // 500 on both.
    fixture.escrows.set_unavailable(true);
    client
        .put(ALBUM)
        .header("authorization", bearer)
        .body("application/octet-stream", first.clone())
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .get(LIST)
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.escrows.set_unavailable(false);

    // 200 on both.
    client
        .put(ALBUM)
        .header("authorization", bearer)
        .header("accept", "application/json")
        .body("application/octet-stream", first.clone())
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .get(LIST)
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);

    // 409: the account's album key escrows at their byte bound, filled with ceiling-sized slots
    // under album ids of their own; the next new slot is refused.
    let ceiling = capsule_server::escrow::MAX_ALBUM_KEY_ESCROW_BYTES;
    let sealed = ceiling - (owner.album(id, 1, vec![6; ceiling / 2]).len() - ceiling / 2);
    let fill = capsule_server::escrow::MAX_ALBUM_KEY_ESCROW_TOTAL_BYTES
        / capsule_server::escrow::MAX_ALBUM_KEY_ESCROW_BYTES;
    for n in 0..=fill {
        let id = format!("0198f3c2-0000-7000-8000-{n:012x}");
        let path = format!("/v1/auth/escrow/albums/{id}");
        let response = client
            .put(&path)
            .header("authorization", bearer)
            .header("accept", "application/json")
            .body(
                "application/octet-stream",
                owner.album(&id, 1, vec![6; sealed]),
            )
            .send()
            .await;
        if n < fill - 1 {
            response.assert_status(StatusCode::OK);
        } else if n == fill {
            response.assert_status(StatusCode::CONFLICT);
            let problem: serde_json::Value = response.json();
            assert_eq!(problem["code"], "error.escrow.album_keys_full");
        }
    }
}

/// The second factor's whole walk.
///
/// On an account of its own, for the reason [`profile_block`] uses one: switching a second
/// factor on for the fixture's shared account would make every later `POST /v1/auth/login` in the
/// walk answer `202`.
async fn totp_block(client: &support::Client, fixture: &Fixture) {
    const OWN_EMAIL: &str = "totp-walk@example.test";
    const OWN_PASSWORD: &str = "correct horse battery staple";

    let tokens: serde_json::Value = client
        .post("/v1/auth/register")
        .header("accept", "application/json")
        .json(&support::registration(OWN_EMAIL, OWN_PASSWORD))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let bearer = format!(
        "Bearer {}",
        tokens["access_token"].as_str().expect("an access token")
    );
    let user = capsule_server::store::UserId::new(
        client
            .get("/v1/auth/profile")
            .header("authorization", &bearer)
            .header("accept", "application/json")
            .send()
            .await
            .assert_status(StatusCode::OK)
            .json::<serde_json::Value>()["user_id"]
            .as_str()
            .expect("an account id"),
    );

    // 401 and 403 on the credential itself, on all three authenticated operations.
    for path in [
        "/v1/auth/totp/enroll",
        "/v1/auth/totp/verify-enrollment",
        "/v1/auth/totp/disable",
    ] {
        client
            .post(path)
            .json(&json!({ "totp_code": "000000" }))
            .send()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        client
            .post(path)
            .header(
                "authorization",
                &format!(
                    "Bearer {}",
                    tokens["refresh_token"].as_str().expect("a refresh token")
                ),
            )
            .json(&json!({ "totp_code": "000000" }))
            .send()
            .await
            .assert_status(StatusCode::FORBIDDEN);
    }

    // 409 before anything is enrolled: nothing pending to confirm, nothing active to remove.
    client
        .post("/v1/auth/totp/verify-enrollment")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({ "totp_code": "000000" }))
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);
    client
        .post("/v1/auth/totp/disable")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({ "totp_code": "000000" }))
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);

    // 400, 415 and 422 are all the `Json` extractor's, and they are three different faults: a
    // body that is not JSON at all, a body under the wrong media type, and a body that parses
    // and does not fit the schema.
    for path in [
        "/v1/auth/totp/verify-enrollment",
        "/v1/auth/totp/disable",
        "/v1/auth/login/verify-totp",
    ] {
        client
            .post(path)
            .header("authorization", &bearer)
            .body("application/json", "this is not json")
            .send()
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        client
            .post(path)
            .header("authorization", &bearer)
            .body("text/plain", "{}")
            .send()
            .await
            .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        client
            .post(path)
            .header("authorization", &bearer)
            .json(&json!({ "totp_code": 42 }))
            .send()
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    }

    // 200: an enrollment starts. Then 403 for a wrong confirming code, and 204 for the right one.
    client
        .post("/v1/auth/totp/enroll")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .post("/v1/auth/totp/verify-enrollment")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({ "totp_code": "000000" }))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .post("/v1/auth/totp/verify-enrollment")
        .header("authorization", &bearer)
        .json(&json!({ "totp_code": support::totp_code(fixture, &user) }))
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // 409: enrolling over a confirmed factor.
    client
        .post("/v1/auth/totp/enroll")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);

    // 202: the sign-in that is now half-finished.
    let challenge: serde_json::Value = client
        .post("/v1/auth/login")
        .header("accept", "application/json")
        .json(&json!({ "email": OWN_EMAIL, "password": OWN_PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::ACCEPTED)
        .json();
    let mfa_token = challenge["mfa_token"].as_str().expect("a challenge token");

    // The completing request's own refusals: an unreadable challenge, a wrong code, and the
    // budget. 415 and 422 first, from the extractor.
    client
        .post("/v1/auth/login/verify-totp")
        .header("accept", "application/json")
        .json(&json!({ "mfa_token": "not a token", "totp_code": "000000" }))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    // Five wrong codes exhaust this challenge's budget; the sixth is the 429.
    for _ in 0..5 {
        client
            .post("/v1/auth/login/verify-totp")
            .header("accept", "application/json")
            .json(&json!({ "mfa_token": mfa_token, "totp_code": "000000" }))
            .send()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }
    client
        .post("/v1/auth/login/verify-totp")
        .header("accept", "application/json")
        .json(&json!({ "mfa_token": mfa_token, "totp_code": "000000" }))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);

    // A fresh challenge, a step later so the confirming code is spent and gone, and the 200.
    fixture.clock.advance(jiff::SignedDuration::from_secs(
        i64::try_from(capsule_server::auth::totp::STEP_SECONDS).expect("in range"),
    ));
    let challenge: serde_json::Value = client
        .post("/v1/auth/login")
        .header("accept", "application/json")
        .json(&json!({ "email": OWN_EMAIL, "password": OWN_PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::ACCEPTED)
        .json();
    client
        .post("/v1/auth/login/verify-totp")
        .header("accept", "application/json")
        .json(&json!({
            "mfa_token": challenge["mfa_token"],
            "totp_code": support::totp_code(fixture, &user),
        }))
        .send()
        .await
        .assert_status(StatusCode::OK);

    // 429 on the three a session reaches: the account's hour is spent.
    let codes = CounterKey::SecondFactorAccount(user.clone());
    let enrolments = CounterKey::SecondFactorEnrolment(user.clone());
    let session = fixture
        .tokens
        .verify(
            tokens["access_token"].as_str().expect("an access token"),
            capsule_server::auth::TokenKind::Access,
        )
        .expect("this server minted it")
        .session;
    let ceremony = CounterKey::SecondFactor(session.as_str().to_owned());
    fixture.refill(&codes).await;
    fixture
        .spend_budget(&codes, budgets::SECOND_FACTOR_ACCOUNT)
        .await;
    fixture
        .spend_budget(&enrolments, budgets::SECOND_FACTOR_ENROLMENT)
        .await;
    for path in [
        "/v1/auth/totp/enroll",
        "/v1/auth/totp/verify-enrollment",
        "/v1/auth/totp/disable",
    ] {
        client
            .post(path)
            .header("authorization", &bearer)
            .json(&json!({ "totp_code": "000000" }))
            .send()
            .await
            .assert_status(StatusCode::TOO_MANY_REQUESTS);
    }
    fixture.refill(&ceremony).await;
    fixture.refill(&codes).await;
    fixture.refill(&enrolments).await;

    // 503 on all four, from the one collaborator all four reach.
    fixture.totp.set_unavailable(true);
    client
        .post("/v1/auth/totp/enroll")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    for path in ["/v1/auth/totp/verify-enrollment", "/v1/auth/totp/disable"] {
        client
            .post(path)
            .header("authorization", &bearer)
            .header("accept", "application/json")
            .json(&json!({ "totp_code": "000000" }))
            .send()
            .await
            .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    }
    let outage_challenge: serde_json::Value = client
        .post("/v1/auth/login")
        .header("accept", "application/json")
        .json(&json!({ "email": OWN_EMAIL, "password": OWN_PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE)
        .json();
    assert_eq!(outage_challenge["code"], "error.auth.unavailable");
    fixture.totp.set_unavailable(false);

    // A challenge minted while the store worked, redeemed while it does not: the 500 on the
    // completing request.
    let live: serde_json::Value = client
        .post("/v1/auth/login")
        .header("accept", "application/json")
        .json(&json!({ "email": OWN_EMAIL, "password": OWN_PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::ACCEPTED)
        .json();
    fixture.totp.set_unavailable(true);
    client
        .post("/v1/auth/login/verify-totp")
        .header("accept", "application/json")
        .json(&json!({ "mfa_token": live["mfa_token"], "totp_code": "000000" }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.totp.set_unavailable(false);

    // 403 on a disable with the wrong code, then 204 with the right one — which leaves the walk's
    // shared fixture with no second factor switched on anywhere.
    fixture.clock.advance(jiff::SignedDuration::from_secs(
        i64::try_from(capsule_server::auth::totp::STEP_SECONDS).expect("in range"),
    ));
    client
        .post("/v1/auth/totp/disable")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({ "totp_code": "000000" }))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .post("/v1/auth/totp/disable")
        .header("authorization", &bearer)
        .json(&json!({ "totp_code": support::totp_code(fixture, &user) }))
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
}

/// The profile surface's whole walk.
///
/// On an account of its **own**, registered here rather than the fixture's seeded one. The
/// password change on this surface closes every other session of the account it acts on, so
/// running it against the shared account would sign the rest of the walk out — and the walk
/// would then be testing the bearer scheme instead of the operations it had reached.
async fn profile_block(client: &support::Client, fixture: &Fixture) {
    const OWN_EMAIL: &str = "profile-walk@example.test";
    const OWN_PASSWORD: &str = "correct horse battery staple";
    const OWN_NEW_PASSWORD: &str = "a different correct horse";

    let tokens: serde_json::Value = client
        .post("/v1/auth/register")
        .header("accept", "application/json")
        .json(&support::registration(OWN_EMAIL, OWN_PASSWORD))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let bearer = format!(
        "Bearer {}",
        tokens["access_token"].as_str().expect("an access token")
    );

    // 401 and 403 on the credential itself: absent, and a refresh token where an access token
    // belongs. Both are the framework's, through `Auth`.
    for (method, path) in [
        ("GET", "/v1/auth/profile"),
        ("PATCH", "/v1/auth/profile"),
        ("POST", "/v1/auth/password"),
    ] {
        let unauthenticated = match method {
            "GET" => client.get(path),
            "PATCH" => client.patch(path),
            _ => client.post(path),
        };
        unauthenticated
            .json(&json!({}))
            .send()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        let wrong_kind = match method {
            "GET" => client.get(path),
            "PATCH" => client.patch(path),
            _ => client.post(path),
        };
        wrong_kind
            .header(
                "authorization",
                &format!(
                    "Bearer {}",
                    tokens["refresh_token"].as_str().expect("a refresh token")
                ),
            )
            .json(&json!({}))
            .send()
            .await
            .assert_status(StatusCode::FORBIDDEN);
    }

    // 200 on the read, and on an edit that sets a name.
    client
        .get("/v1/auth/profile")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .patch("/v1/auth/profile")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({ "display_name": "Ada Lovelace" }))
        .send()
        .await
        .assert_status(StatusCode::OK);

    // 415 and 422 are the `Json` extractor's; 400 is the surface's own ceiling.
    client
        .patch("/v1/auth/profile")
        .header("authorization", &bearer)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .patch("/v1/auth/profile")
        .header("authorization", &bearer)
        .json(&json!({ "display_name": 42 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    client
        .patch("/v1/auth/profile")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({
            "display_name": "a".repeat(capsule_server::auth::MAX_DISPLAY_NAME_CHARS + 1),
        }))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 415 and 422 on the change are the `Json` extractor's, exactly as on the edit.
    client
        .post("/v1/auth/password")
        .header("authorization", &bearer)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post("/v1/auth/password")
        .header("authorization", &bearer)
        .json(&json!({ "current_password": 42, "new_password": OWN_NEW_PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

    // The password change's own refusals, cheapest first: the floor, then the wrong current
    // password, then a spent budget.
    client
        .post("/v1/auth/password")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({ "current_password": OWN_PASSWORD, "new_password": "short" }))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .post("/v1/auth/password")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({
            "current_password": "not the password",
            "new_password": OWN_NEW_PASSWORD,
        }))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    let source = CounterKey::SignInSource("unknown".to_owned());
    fixture.spend_budget(&source, budgets::SIGN_IN_SOURCE).await;
    client
        .post("/v1/auth/password")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({
            "current_password": OWN_PASSWORD,
            "new_password": OWN_NEW_PASSWORD,
        }))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture.refill(&source).await;

    // 500 on all three, from the one collaborator all three reach.
    fixture.accounts.set_unavailable(true);
    client
        .get("/v1/auth/profile")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .patch("/v1/auth/profile")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({ "display_name": "Ada" }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .post("/v1/auth/password")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({
            "current_password": OWN_PASSWORD,
            "new_password": OWN_NEW_PASSWORD,
        }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.accounts.set_unavailable(false);

    // 404 on the change, reachable only as a deletion landing between the verification that
    // authorized it and the write that applies it.
    fixture.accounts.forget_after_next_authentication();
    client
        .post("/v1/auth/password")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({
            "current_password": OWN_PASSWORD,
            "new_password": OWN_NEW_PASSWORD,
        }))
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);

    // The account is gone now, so the read and the edit answer 404 too — the same state, from
    // the one credential that outlived it.
    client
        .get("/v1/auth/profile")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .patch("/v1/auth/profile")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({ "display_name": "Ada" }))
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);

    // 204: a change that lands, on a second account of its own — the first one no longer
    // exists, and a rotation needs an account.
    const SECOND_EMAIL: &str = "profile-walk-2@example.test";
    let second: serde_json::Value = client
        .post("/v1/auth/register")
        .header("accept", "application/json")
        .json(&support::registration(SECOND_EMAIL, OWN_PASSWORD))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    client
        .post("/v1/auth/password")
        .header(
            "authorization",
            &format!(
                "Bearer {}",
                second["access_token"].as_str().expect("an access token")
            ),
        )
        .json(&json!({
            "current_password": OWN_PASSWORD,
            "new_password": OWN_NEW_PASSWORD,
        }))
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
}

/// The guest-drop surface's whole walk.
///
/// Extracted so [`every_declared_response_is_exercised`] does not build one generator larger
/// than a thread stack. Same client, so the recorder still sees these.
async fn drops_block(
    client: &support::Client,
    fixture: &Fixture,
    bearer: &str,
    refresh_token: &str,
) {
    let rotated_refresh = refresh_token;
    for (method, path) in [
        ("POST", "/v1/drops/links"),
        ("GET", "/v1/drops/links"),
        ("GET", "/v1/drops"),
        ("GET", "/v1/drops/anything/content"),
        ("POST", "/v1/drops/anything/adopt"),
        ("DELETE", "/v1/drops/anything"),
        ("DELETE", "/v1/drops/links/anything"),
    ] {
        let unauthenticated = match method {
            "GET" => client.get(path),
            "DELETE" => client.delete(path),
            _ => client.post(path),
        };
        unauthenticated
            .json(&serde_json::json!({}))
            .send()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);

        let insufficient = match method {
            "GET" => client.get(path),
            "DELETE" => client.delete(path),
            _ => client.post(path),
        };
        insufficient
            .header("authorization", &format!("Bearer {rotated_refresh}"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .assert_status(StatusCode::FORBIDDEN);
    }

    // The two authenticated bodies' rejections.
    for path in ["/v1/drops/links", "/v1/drops/anything/adopt"] {
        client
            .post(path)
            .header("authorization", bearer)
            .body("text/plain", "{}")
            .send()
            .await
            .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        client
            .post(path)
            .header("authorization", bearer)
            .body("application/json", "{ not json")
            .send()
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        client
            .post(path)
            .header("authorization", bearer)
            .json(&serde_json::json!({ "opaque_id": 7 }))
            .send()
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    }

    // 400 on provisioning: a structured opaque id.
    client
        .post("/v1/drops/links")
        .header("authorization", bearer)
        .json(&support::drop_link_request("too-short"))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // A real link, and a drop through it.
    let drop_link = "abcdef0123456789abcdef01234567aa";
    let mut capped = support::drop_link_request(drop_link);
    capped["max_file_size"] = json!(4096);
    capped["max_file_count"] = json!(2);
    client
        .post("/v1/drops/links")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .json(&capped)
        .send()
        .await
        .assert_status(StatusCode::CREATED);
    client
        .get("/v1/drops/links")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);

    let dropped = payload(b'd', 1024);
    let drop_declaration = support::drop_request(dropped.len() as u64, &checksum(&dropped));

    // The guest path's own rejections, before the successful one.
    client
        .post(&format!("/d/{drop_link}"))
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post(&format!("/d/{drop_link}"))
        .body("application/json", "{ not json")
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .post(&format!("/d/{drop_link}"))
        .json(&serde_json::json!({ "content_type": 7 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    fixture.blobs.set_below_reserve(true);
    client
        .post(&format!("/d/{drop_link}"))
        .json(&drop_declaration)
        .send()
        .await
        .assert_status(StatusCode::INSUFFICIENT_STORAGE);
    fixture.blobs.set_below_reserve(false);
    client
        .post("/d/not-an-opaque-id")
        .json(&drop_declaration)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .post(&format!("/d/{drop_link}"))
        .json(&support::drop_request(99_999, &checksum(&dropped)))
        .send()
        .await
        .assert_status(StatusCode::PAYLOAD_TOO_LARGE);

    let opened: serde_json::Value = client
        .post(&format!("/d/{drop_link}"))
        .header("accept", "application/json")
        .json(&drop_declaration)
        .send()
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let drop_session = opened["upload_id"].as_str().expect("a session").to_owned();
    let chunk_path = format!("/d/{drop_link}/{drop_session}");

    // The chunk path's rejections, then the chunk that lands the drop.
    client
        .patch(&chunk_path)
        .body("application/json", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .patch(&chunk_path)
        .body("application/octet-stream", dropped.clone())
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    // 408: the chunk body was cut (#717, #1041). An in-process body is always whole, so the
    // stall bound is switched to zero, which cuts before the first byte.
    fixture.chunk_pace.cut_every_chunk();
    client
        .patch(&chunk_path)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&dropped))
        .body("application/octet-stream", dropped.clone())
        .send()
        .await
        .assert_status(StatusCode::REQUEST_TIMEOUT);
    fixture.chunk_pace.reset();
    client
        .patch(&chunk_path)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(b"other bytes"))
        .body("application/octet-stream", dropped.clone())
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);
    client
        .patch(&format!("/d/{drop_link}/no-such-session"))
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&dropped))
        .body("application/octet-stream", dropped.clone())
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .patch(&chunk_path)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&dropped))
        .body("application/octet-stream", dropped.clone())
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // The status probe: the session's state, one 404 for a session that is not the link's, the
    // `Path` extractor's 400, and a session store that cannot answer.
    client
        .get(&chunk_path)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .get(&format!("/d/{drop_link}/no-such-session"))
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .get("/d/%FF/anything")
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    fixture.uploads.set_unavailable(true);
    client
        .get(&chunk_path)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.uploads.set_unavailable(false);

    // The inbox, an adoption refused on its merits, and a discard.
    let inbox: serde_json::Value = client
        .get("/v1/drops")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let pending = inbox["drops"].as_array().expect("drops")[0]["drop_id"]
        .as_str()
        .expect("a drop id")
        .to_owned();

    // Its content: every answer one `Delivery` gives, then the one 404.
    let content = format!("/v1/drops/{pending}/content");
    let whole = client
        .get(&content)
        .header("authorization", bearer)
        .send()
        .await;
    whole.assert_status(StatusCode::OK);
    let etag = whole.header("etag").expect("an etag").to_owned();
    for (header, value, status) in [
        ("range", "bytes=0-15", StatusCode::PARTIAL_CONTENT),
        ("if-none-match", etag.as_str(), StatusCode::NOT_MODIFIED),
        ("if-match", "\"another\"", StatusCode::PRECONDITION_FAILED),
        (
            "range",
            "bytes=1000000000-",
            StatusCode::RANGE_NOT_SATISFIABLE,
        ),
    ] {
        client
            .get(&content)
            .header("authorization", bearer)
            .header(header, value)
            .send()
            .await
            .assert_status(status);
    }
    client
        .get("/v1/drops/no-such-drop/content")
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);

    // An adoption's `asset_id` restates the signed `file_id`. A fresh id, since the suite's
    // shared fixture already holds `create_request`'s default under another original.
    let adopted = "018f3f1e-4b7a-7c9d-8e2f-0000000ad0be";
    let mut adopt_envelope =
        create_request(&fixture.clock, &dropped, "original")["manifest_envelope"].clone();
    adopt_envelope["file_id"] = adopted.into();

    client
        .post(&format!("/v1/drops/{pending}/adopt"))
        .header("authorization", bearer)
        .json(&serde_json::json!({
            "album_id": support::album().as_str(),
            "asset_id": adopted,
            "size": dropped.len(),
            "hash": checksum(&dropped),
            "content_type": "image/jpeg",
            "crypto_suite_id": capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            "protocol_version": PROTOCOL_VERSION,
            "key_mode": "smuggled",
            "manifest_envelope": adopt_envelope,
        }))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .post("/v1/drops/no-such-drop/adopt")
        .header("authorization", bearer)
        .json(&serde_json::json!({
            "album_id": support::album().as_str(),
            "asset_id": adopted,
            "size": dropped.len(),
            "hash": checksum(&dropped),
            "content_type": "image/jpeg",
            "crypto_suite_id": capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            "protocol_version": PROTOCOL_VERSION,
            "key_mode": "wrapped",
            "manifest_envelope": adopt_envelope,
        }))
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .post(&format!("/v1/drops/{pending}/adopt"))
        .header("authorization", bearer)
        .header("accept", "application/json")
        .json(&serde_json::json!({
            "album_id": support::album().as_str(),
            "asset_id": adopted,
            "size": dropped.len(),
            "hash": checksum(&dropped),
            "content_type": "image/jpeg",
            "crypto_suite_id": capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            "protocol_version": PROTOCOL_VERSION,
            "key_mode": "wrapped",
            "manifest_envelope": adopt_envelope,
        }))
        .send()
        .await
        .assert_status(StatusCode::OK);

    client
        .delete("/v1/drops/no-such-drop")
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);

    // The `Path` extractor's 400 on every drop path that takes a segment.
    for (method, path) in [
        ("DELETE", "/v1/drops/links/%FF"),
        ("POST", "/d/%FF"),
        ("PATCH", "/d/%FF/anything"),
        ("POST", "/v1/drops/%FF/adopt"),
        ("DELETE", "/v1/drops/%FF"),
        ("GET", "/v1/drops/%FF/content"),
    ] {
        let request = match method {
            "GET" => client.get(path),
            "DELETE" => client.delete(path),
            "PATCH" => client.patch(path),
            _ => client.post(path),
        };
        request
            .header("authorization", bearer)
            .header("x-capsule-offset", "0")
            .header("x-capsule-checksum", &checksum(&dropped))
            .body("application/octet-stream", dropped.clone())
            .send()
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }

    // A second drop, so a discard has something to remove, and a revoked link.
    let second = payload(b'e', 512);
    let opened: serde_json::Value = client
        .post(&format!("/d/{drop_link}"))
        .header("accept", "application/json")
        .json(&support::drop_request(
            second.len() as u64,
            &checksum(&second),
        ))
        .send()
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    client
        .patch(&format!(
            "/d/{drop_link}/{}",
            opened["upload_id"].as_str().expect("a session")
        ))
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&second))
        .body("application/octet-stream", second.clone())
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let inbox: serde_json::Value = client
        .get("/v1/drops")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let discardable = inbox["drops"].as_array().expect("drops")[0]["drop_id"]
        .as_str()
        .expect("a drop id")
        .to_owned();
    client
        .delete(&format!("/v1/drops/{discardable}"))
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // The link is now full (two files), which is the 409 an otherwise-live link gives.
    client
        .post(&format!("/d/{drop_link}"))
        .json(&drop_declaration)
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);

    // 403 on creation: the **link owner's** quota, not the guest's (invariant 29). A second
    // link with no file-size cap, so the refusal is the quota's rather than the cap's.
    let unbounded = "abcdef0123456789abcdef01234567bb";
    client
        .post("/v1/drops/links")
        .header("authorization", bearer)
        .json(&support::drop_link_request(unbounded))
        .send()
        .await
        .assert_status(StatusCode::CREATED);
    client
        .post(&format!("/d/{unbounded}"))
        // Bytes nobody holds: the ones above are the owner's already, and cost nothing.
        .json(&support::drop_request(
            512 * 1024 * 1024,
            &checksum(b"never sent"),
        ))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // Chunk 507: the disk is full under a guest's chunk. And chunk 500: a stage that lost a
    // chunk the server acknowledged, which no resend repairs. Both through the uncapped link.
    let open_unbounded = |bytes: Vec<u8>| async move {
        let opened: serde_json::Value = client
            .post(&format!("/d/{unbounded}"))
            .header("accept", "application/json")
            .json(&support::drop_request(
                bytes.len() as u64,
                &checksum(&bytes),
            ))
            .send()
            .await
            .assert_status(StatusCode::CREATED)
            .json();
        format!(
            "/d/{unbounded}/{}",
            opened["upload_id"].as_str().expect("a session")
        )
    };
    let full = payload(b'f', 4096);
    let filling = open_unbounded(full.clone()).await;
    fixture.blobs.fill_disk_on_next_append();
    client
        .patch(&filling)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&full))
        .body("application/octet-stream", full.clone())
        .send()
        .await
        .assert_status(StatusCode::INSUFFICIENT_STORAGE);
    let first = payload(b'g', 4096);
    let rest = payload(b'h', 4096);
    let both: Vec<u8> = first.iter().chain(rest.iter()).copied().collect();
    let diverging = open_unbounded(both).await;
    fixture.blobs.swallow_next_append();
    client
        .patch(&diverging)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&first))
        .body("application/octet-stream", first.clone())
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    client
        .patch(&diverging)
        .header("x-capsule-offset", "4096")
        .header("x-capsule-checksum", &checksum(&rest))
        .body("application/octet-stream", rest.clone())
        .send()
        .await
        .assert_status(StatusCode::INTERNAL_SERVER_ERROR);

    // 429 on creation: the per-link budget (invariant 31). Against a link that does
    // not exist, so it spends no cap and disturbs nothing else in this walk.
    let hammered = "abcdef0123456789abcdef01234567cc";
    for _ in 0..30 {
        client
            .post(&format!("/d/{hammered}"))
            .json(&drop_declaration)
            .send()
            .await;
    }
    client
        .post(&format!("/d/{hammered}"))
        .json(&drop_declaration)
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);

    // 500 on every drop operation but the chunk, which answers 503 with a wait: the store
    // cannot answer.
    fixture.dropstore.set_unavailable(true);
    client
        .post("/v1/drops/links")
        .header("authorization", bearer)
        .json(&support::drop_link_request(drop_link))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .get("/v1/drops/links")
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .delete(&format!("/v1/drops/links/{drop_link}"))
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .post(&format!("/d/{drop_link}"))
        .json(&drop_declaration)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .patch(&chunk_path)
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&dropped))
        .body("application/octet-stream", dropped.clone())
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .get("/v1/drops/anything/content")
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .get("/v1/drops")
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .post("/v1/drops/anything/adopt")
        .header("authorization", bearer)
        .json(&serde_json::json!({
            "album_id": support::album().as_str(),
            "asset_id": adopted,
            "size": dropped.len(),
            "hash": checksum(&dropped),
            "content_type": "image/jpeg",
            "crypto_suite_id": capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            "protocol_version": PROTOCOL_VERSION,
            "key_mode": "wrapped",
            "manifest_envelope": adopt_envelope,
        }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .delete("/v1/drops/anything")
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.dropstore.set_unavailable(false);

    client
        .delete(&format!("/v1/drops/links/{drop_link}"))
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
}

/// `GET` and `PUT /v1/albums/default`: every status either declares.
async fn default_album_block(
    client: &support::Client,
    fixture: &Fixture,
    bearer: &str,
    refresh: &str,
    album: &str,
) {
    const PATH: &str = "/v1/albums/default";
    let wrong_kind = format!("Bearer {refresh}");
    let body = json!({ "album_id": album });
    for (credential, status) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(wrong_kind.as_str()), StatusCode::FORBIDDEN),
        (Some(bearer), StatusCode::SERVICE_UNAVAILABLE),
        (Some(bearer), StatusCode::OK),
    ] {
        fixture
            .albums
            .set_unavailable(status == StatusCode::SERVICE_UNAVAILABLE);
        for request in [client.put(PATH).json(&body), client.get(PATH)] {
            let request = request.header("accept", "application/json");
            let request = match credential {
                Some(credential) => request.header("authorization", credential),
                None => request,
            };
            request.send().await.assert_status(status);
        }
    }
    let put = || client.put(PATH).header("authorization", bearer);
    put()
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    put()
        .json(&json!({ "album_id": album, "name": "Holidays" }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
}

/// The caller's own blocks: every status the three operations declare.
async fn user_blocks_block(
    client: &support::Client,
    fixture: &Fixture,
    bearer: &str,
    refresh: &str,
) {
    use capsule_server::membership::{MAX_BLOCKS, MembershipStore as _};
    use capsule_server::store::{Clock as _, UserId};

    const LIST: &str = "/v1/moderation/blocks";
    let one = format!("{LIST}/{}", uuid::Uuid::now_v7());
    let wrong_kind = format!("Bearer {refresh}");
    for (credential, status) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(wrong_kind.as_str()), StatusCode::FORBIDDEN),
        (Some(bearer), StatusCode::SERVICE_UNAVAILABLE),
        (Some(bearer), StatusCode::OK),
    ] {
        fixture
            .members
            .set_unavailable(status == StatusCode::SERVICE_UNAVAILABLE);
        let lifted = if status == StatusCode::OK {
            StatusCode::NO_CONTENT
        } else {
            status
        };
        for (request, status) in [
            (client.put(&one), status),
            (client.get(LIST), status),
            (client.delete(&one), lifted),
        ] {
            let request = request.header("accept", "application/json");
            let request = match credential {
                Some(credential) => request.header("authorization", credential),
                None => request,
            };
            request.send().await.assert_status(status);
        }
    }

    // 409: a full list.
    let profile = client
        .get("/v1/auth/profile")
        .header("authorization", bearer)
        .send()
        .await;
    let profile: serde_json::Value = profile.json();
    let caller = UserId::new(profile["user_id"].as_str().expect("the caller's id"));
    for _ in 0..MAX_BLOCKS {
        let somebody = UserId::new(uuid::Uuid::now_v7().to_string());
        fixture
            .members
            .set_block(&caller, &somebody, fixture.clock.now())
            .await
            .expect("the store answers");
    }
    client
        .put(&one)
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);
}

/// Every answer the roster publish can give.
///
/// Its own function for the reason the upgrade block is one: the walk's generator has to fit in
/// the test thread's stack.
async fn roster_block(
    client: &support::Client,
    fixture: &Fixture,
    bearer: &str,
    refresh_token: &str,
    album: &str,
    account_ik: &capsule_core::crypto::keys::HybridSigningKey,
) {
    use capsule_server::membership::MemberRole;

    let path = format!("/v1/albums/{album}/roster");
    let album_id = capsule_server::store::AlbumId::new(album);
    let dsk = support::identity_key();
    let member = "01937b7c-0000-7000-8000-0000000000b0";
    let roster = |version: u64| {
        json!({
            "roster_cbor": support::signed_roster(
                &dsk, support::device(), &album_id, version, 1, &[(member, MemberRole::Writer)],
            )
        })
    };

    // 401 and 403 are the scheme's.
    client
        .put(&path)
        .json(&roster(1))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .put(&path)
        .header("authorization", &format!("Bearer {refresh_token}"))
        .json(&roster(1))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // 415 and 422 are the `Json` extractor's; 400 is the surface's own floor.
    client
        .put(&path)
        .header("authorization", bearer)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .put(&path)
        .header("authorization", bearer)
        .json(&json!({ "roster_cbor": 42 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    client
        .put(&path)
        .header("authorization", bearer)
        .json(&json!({ "roster_cbor": "not base64!" }))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 404: an album nobody provisioned, answered before any attester question.
    let unprovisioned = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eff";
    client
        .put(&format!("/v1/albums/{unprovisioned}/roster"))
        .header("authorization", bearer)
        .json(&json!({
            "roster_cbor": support::signed_roster(
                &dsk,
                support::device(),
                &capsule_server::store::AlbumId::new(unprovisioned),
                1,
                1,
                &[],
            )
        }))
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);

    // 403: the directory the upgrade block published holds another key for this device, so a
    // roster signed by *this* one does not verify — the forged-attester case.
    client
        .put(&path)
        .header("authorization", bearer)
        .json(&roster(1))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // Re-anchor the device on this block's key, one version above the upgrade block's `9`:
    // invariant 23 makes the version strictly monotonic, so this block is coupled to that one
    // and a bump there is a `409` here.
    client
        .post("/v1/auth/devices/directory")
        .header("authorization", bearer)
        .header(
            "x-capsule-identity-key",
            &support::identity_header(account_ik),
        )
        .body(
            "application/cbor",
            support::signed_directory_with_device(
                account_ik,
                10,
                support::device(),
                &dsk,
                "1970-01-01T00:00:00Z",
            ),
        )
        .send()
        .await
        .assert_status(StatusCode::OK);

    // 500 from the membership store.
    fixture.members.set_unavailable(true);
    client
        .put(&path)
        .header("authorization", bearer)
        .json(&roster(1))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.members.set_unavailable(false);

    // 200, then the 409 a roster that does not supersede it gets.
    client
        .put(&path)
        .header("authorization", bearer)
        .header("accept", "application/json")
        .json(&roster(1))
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .put(&path)
        .header("authorization", bearer)
        .json(&roster(0))
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);
}

/// Every answer the three upgrade-ceremony operations can give.
///
/// Its own function so the walk's generator stays inside the test thread's stack; see the drops
/// block for the same note.
async fn upgrade_block(
    client: &support::Client,
    fixture: &Fixture,
    bearer: &str,
    refresh_token: &str,
    album: &str,
    account_ik: &capsule_core::crypto::keys::HybridSigningKey,
) {
    let path = format!("/v1/albums/{album}/upgrade");
    // The account's *own* anchor, not a fresh key: the server pins a directory to the
    // first identity key that published one, so a second key here would be refused as an
    // impostor — which is the check working, in the middle of a walk about something else.
    let dsk = support::identity_key();
    let intent = uuid::Uuid::parse_str("019a0000-0000-7000-8000-0000000000c0").expect("a uuid");
    let signed_for = |album: &str| {
        support::signed_upgrade_intent(
            &dsk,
            support::device(),
            &capsule_server::store::AlbumId::new(album),
            intent,
            "2030-01-01",
            300,
        )
    };
    let signed = || signed_for(album);

    // 401 and 403 are the scheme's, on all three.
    for (method, uri) in [("POST", path.clone()), ("GET", path.clone())] {
        let request = if method == "POST" {
            client.post(&uri).body("application/cbor", signed())
        } else {
            client.get(&uri)
        };
        request.send().await.assert_status(StatusCode::UNAUTHORIZED);
    }
    client
        .delete(&format!("{path}?intent_id={intent}"))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .post(&path)
        .header("authorization", &format!("Bearer {refresh_token}"))
        .body("application/cbor", signed())
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .get(&path)
        .header("authorization", &format!("Bearer {refresh_token}"))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .delete(&format!("{path}?intent_id={intent}"))
        .header("authorization", &format!("Bearer {refresh_token}"))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // 415 and 400 are the body's, and 400 also covers an unreadable intent id.
    client
        .post(&path)
        .header("authorization", bearer)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post(&path)
        .header("authorization", bearer)
        .body("application/cbor", b"not an intent".to_vec())
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    client
        .delete(&format!("{path}?intent_id=not-a-uuid"))
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    // 403: no published directory yet, so nothing can vouch for the proposer.
    client
        .post(&path)
        .header("authorization", bearer)
        .body("application/cbor", signed())
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    client
        .post("/v1/auth/devices/directory")
        .header("authorization", bearer)
        .header(
            "x-capsule-identity-key",
            &support::identity_header(account_ik),
        )
        .body(
            "application/cbor",
            support::signed_directory_with_device(
                account_ik,
                9,
                support::device(),
                &dsk,
                "1970-01-01T00:00:00Z",
            ),
        )
        .send()
        .await
        .assert_status(StatusCode::OK);

    // 500 from each collaborator: the album store, and the sessions the drain count reads.
    fixture.albums.set_unavailable(true);
    client
        .post(&path)
        .header("authorization", bearer)
        .body("application/cbor", signed())
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.albums.set_unavailable(false);
    fixture.uploads.set_unavailable(true);
    client
        .get(&path)
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.uploads.set_unavailable(false);

    // 200 on all three, then the 409 a second ceremony gets.
    client
        .post(&path)
        .header("authorization", bearer)
        .header("accept", "application/json")
        .body("application/cbor", signed())
        .send()
        .await
        .assert_status(StatusCode::OK);
    client
        .get(&path)
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);
    let other = uuid::Uuid::parse_str("019a0000-0000-7000-8000-0000000000c1").expect("a uuid");
    client
        .post(&path)
        .header("authorization", bearer)
        .body(
            "application/cbor",
            support::signed_upgrade_intent(
                &dsk,
                support::device(),
                &capsule_server::store::AlbumId::new(album),
                other,
                "2030-01-01",
                300,
            ),
        )
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);
    client
        .delete(&format!("{path}?intent_id={other}"))
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);
    client
        .delete(&format!("{path}?intent_id={intent}"))
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);

    // 500 on the abort, from the same collaborator.
    fixture.albums.set_unavailable(true);
    client
        .delete(&format!("{path}?intent_id={intent}"))
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.albums.set_unavailable(false);

    // 404 on all three: an album this caller does not hold.
    let stranger = "0198f3c2-9c4a-7b3d-8f21-4d7c9a1b2eff";
    client
        .get(&format!("/v1/albums/{stranger}/upgrade"))
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .post(&format!("/v1/albums/{stranger}/upgrade"))
        .header("authorization", bearer)
        .body("application/cbor", signed_for(stranger))
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    client
        .delete(&format!("/v1/albums/{stranger}/upgrade?intent_id={intent}"))
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);

    // 400 on the phase read is the `Path` extractor's, reached the only way a `String` path
    // parameter can be: a segment that is not valid UTF-8.
    client
        .get("/v1/albums/%FF/upgrade")
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
}

/// Every answer the four hand-off operations can give.
async fn hand_offs_block(
    client: &support::Client,
    fixture: &Fixture,
    bearer: &str,
    refresh_token: &str,
) {
    use capsule_core::crypto::hand_off::{Registration, Signed, Start, Withdrawal};
    use capsule_core::crypto::hash::Hash32;
    use uuid::Uuid;

    let origin = support::device();
    let courier = Uuid::from_u128(0xC0_0E1E);
    fixture.authority.add_device(&support::user(), courier);
    let id = Uuid::now_v7();
    let address = Hash32([7; 32]);
    let register = Signed::new(
        Registration {
            hand_off_id: id,
            asset_id: Uuid::now_v7(),
            origin_device: origin,
            courier_device: courier,
            address,
            members: vec![Hash32([9; 32])],
            start_within_secs: 600,
            liveness_secs: 600,
        },
        &support::device_key(origin),
    )
    .expect("signs")
    .encode();
    let start = Signed::new(
        Start {
            hand_off_id: id,
            courier_device: courier,
            address,
        },
        &support::device_key(courier),
    )
    .expect("signs")
    .encode();
    let withdraw = Signed::new(
        Withdrawal {
            hand_off_id: id,
            origin_device: origin,
        },
        &support::device_key(origin),
    )
    .expect("signs")
    .encode();

    let path = format!("/v1/upload/hand-offs/{id}");
    let writes = [
        (true, path.clone(), &register),
        (false, format!("{path}/start"), &start),
        (false, format!("{path}/withdraw"), &withdraw),
    ];
    let write = |put: bool, path: &str| {
        if put {
            client.put(path)
        } else {
            client.post(path)
        }
    };
    let cbor = "application/cbor";
    client
        .get(&path)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .get(&path)
        .header("authorization", &format!("Bearer {refresh_token}"))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    client
        .get(&path)
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    for (put, path, body) in &writes {
        write(*put, path)
            .body(cbor, (*body).clone())
            .send()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        // Signed by one device and changed to name another is nobody's.
        let mut forged = (*body).clone();
        *forged.last_mut().expect("bytes") ^= 1;
        let refused = write(*put, path)
            .header("authorization", bearer)
            .body(cbor, forged)
            .send()
            .await;
        refused.assert_status(StatusCode::FORBIDDEN);
        write(*put, path)
            .header("authorization", bearer)
            .body("text/plain", "{}")
            .send()
            .await
            .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        write(*put, path)
            .header("authorization", bearer)
            .body(cbor, b"no statement".to_vec())
            .send()
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        fixture.authority.set_unavailable(true);
        write(*put, path)
            .header("authorization", bearer)
            .body(cbor, (*body).clone())
            .send()
            .await
            .assert_status(StatusCode::SERVICE_UNAVAILABLE);
        fixture.authority.set_unavailable(false);
        if !put {
            write(*put, path)
                .header("authorization", bearer)
                .body(cbor, (*body).clone())
                .send()
                .await
                .assert_status(StatusCode::NOT_FOUND);
        }
    }
    fixture.hand_offs.set_full(true);
    client
        .put(&path)
        .header("authorization", bearer)
        .body(cbor, register.clone())
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture.hand_offs.set_full(false);
    for (put, path, body) in &writes {
        write(*put, path)
            .header("authorization", bearer)
            .body(cbor, (*body).clone())
            .send()
            .await
            .assert_status(StatusCode::OK);
        client
            .get(&writes[0].1)
            .header("authorization", bearer)
            .send()
            .await
            .assert_status(StatusCode::OK);
        if *put {
            fixture.authority.set_unavailable(true);
            client
                .get(path)
                .header("authorization", bearer)
                .send()
                .await
                .assert_status(StatusCode::SERVICE_UNAVAILABLE);
            fixture.authority.set_unavailable(false);
        }
    }
    client
        .post(&format!("{path}/start"))
        .header("authorization", bearer)
        .body(cbor, start)
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);

    // A withdrawal of one that was forfeited: its courier was revoked.
    let again = Uuid::now_v7();
    let register = Signed::new(
        Registration {
            hand_off_id: again,
            asset_id: Uuid::now_v7(),
            origin_device: origin,
            courier_device: courier,
            address,
            members: vec![Hash32([9; 32])],
            start_within_secs: 600,
            liveness_secs: 600,
        },
        &support::device_key(origin),
    )
    .expect("signs")
    .encode();
    let withdraw = Signed::new(
        Withdrawal {
            hand_off_id: again,
            origin_device: origin,
        },
        &support::device_key(origin),
    )
    .expect("signs")
    .encode();
    client
        .put(&format!("/v1/upload/hand-offs/{again}"))
        .header("authorization", bearer)
        .body(cbor, register)
        .send()
        .await
        .assert_status(StatusCode::OK);
    fixture.authority.revoke_device(&support::user(), courier);
    client
        .post(&format!("/v1/upload/hand-offs/{again}/withdraw"))
        .header("authorization", bearer)
        .body(cbor, withdraw)
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);
}

/// The `429` of the routes whose budget the walk above does not reach on its own.
async fn account_budgets_block(
    client: &support::Client,
    fixture: &Fixture,
    bearer: &str,
    refresh_token: &str,
) {
    let user = support::user();
    let lineage = fixture
        .tokens
        .verify(refresh_token, capsule_server::auth::TokenKind::Refresh)
        .expect("the server's own signer reads it")
        .lineage
        .expect("a refresh token carries its lineage");
    let source = capsule_server::client_addr::ClientAddr::new(None).source_key();
    let spent = [
        (
            CounterKey::RefreshLineage(lineage.as_str().to_owned()),
            budgets::REFRESH_LINEAGE,
        ),
        (
            CounterKey::SignOutChallenge(user.clone()),
            budgets::SIGN_OUT_CHALLENGE,
        ),
        (
            CounterKey::EnrollmentIssue(user.clone()),
            budgets::ENROLLMENT_ISSUE,
        ),
        (
            CounterKey::RecoveryFetch(user.clone()),
            budgets::RECOVERY_FETCH,
        ),
        (
            CounterKey::OidcCallbackSource(source),
            budgets::OIDC_CALLBACK_SOURCE,
        ),
    ];
    for (key, budget) in &spent {
        fixture.spend_budget(key, *budget).await;
    }
    for path in ["/v1/auth/logout/all/challenge", "/v1/auth/devices/enroll"] {
        client
            .post(path)
            .header("authorization", bearer)
            .send()
            .await
            .assert_status(StatusCode::TOO_MANY_REQUESTS);
    }
    client
        .get("/v1/auth/escrow")
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    client
        .post("/v1/auth/refresh")
        .json(&json!({ "refresh_token": refresh_token }))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    client
        .post("/v1/auth/oidc/callback")
        .json(&support::oidc_callback_body(
            &json!("never-issued"),
            support::GOOD_CODE,
        ))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    for (key, _) in &spent {
        fixture.refill(key).await;
    }
}

/// Every declared response of `POST /v1/auth/oidc/authorize` and `POST /v1/auth/oidc/callback`,
/// driven through the fixture's provider double.
///
/// The 400 and 426 are the gate's and are produced by the document walk above; the 413 by the
/// body-size loop. Everything else is this block's: the extractor's 415/422, the ceremony's own
/// answers, and the two collaborators broken for one request each and repaired.
async fn oidc_block(client: &support::Client, fixture: &Fixture) {
    const REDIRECT: &str = "http://127.0.0.1:4242/callback";

    // 415 and 422 are the `Json` extractor's, on both operations.
    for path in ["/v1/auth/oidc/authorize", "/v1/auth/oidc/callback"] {
        client
            .post(path)
            .body("text/plain", "{}")
            .send()
            .await
            .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        client
            .post(path)
            .json(&json!({ "redirect_uri": 42, "state": 42, "code": 42 }))
            .send()
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    }

    // authorize: 503 (the store at its ceiling), 429 (the redirect host's budget), then 200,
    // 404 (no provider), 500 (the provider), 500 (the ceremony store).
    fixture.oidc_authorizations.set_full(true);
    client
        .post("/v1/auth/oidc/authorize")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.oidc_authorizations.set_full(false);
    fixture
        .spend_budget(
            &CounterKey::OidcAuthorize("[::1]".to_owned()),
            budgets::OIDC_AUTHORIZE,
        )
        .await;
    client
        .post("/v1/auth/oidc/authorize")
        .json(&support::oidc_authorize_body("http://[::1]:4242/budget"))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture.refill_sources().await;
    let begun: serde_json::Value = client
        .post("/v1/auth/oidc/authorize")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    fixture.idp.set_configured(false);
    client
        .post("/v1/auth/oidc/authorize")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    fixture.idp.set_configured(true);
    fixture.idp.set_unavailable(true);
    client
        .post("/v1/auth/oidc/authorize")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.idp.set_unavailable(false);
    fixture.oidc_authorizations.set_unavailable(true);
    client
        .post("/v1/auth/oidc/authorize")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    client
        .post("/v1/auth/oidc/callback")
        .json(&support::oidc_callback_body(
            &begun["state"],
            support::GOOD_CODE,
        ))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.oidc_authorizations.set_unavailable(false);

    // callback: 401 (unknown state), 500 (the provider), 200, then 409 and 202.
    client
        .post("/v1/auth/oidc/callback")
        .json(&support::oidc_callback_body(
            &json!("never-issued"),
            support::GOOD_CODE,
        ))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    fixture.idp.set_unavailable(true);
    client
        .post("/v1/auth/oidc/callback")
        .json(&support::oidc_callback_body(
            &begun["state"],
            support::GOOD_CODE,
        ))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.idp.set_unavailable(false);

    fixture.refill_sources().await;
    let begun: serde_json::Value = client
        .post("/v1/auth/oidc/authorize")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let signed: TokenResponse = client
        .post("/v1/auth/oidc/callback")
        .json(&support::oidc_callback_body(
            &begun["state"],
            support::GOOD_CODE,
        ))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();

    oidc_reauthentication_block(client, fixture, &signed).await;

    // 409: a provider identity asserting the seeded password account's address. Never linked.
    fixture
        .idp
        .set_identity(capsule_server::auth::oidc::VerifiedIdentity {
            issuer: "https://idp.test".to_owned(),
            subject: "impersonator".to_owned(),
            email: Some(EMAIL.to_owned()),
            email_verified: true,
            auth_time: None,
        });
    fixture.refill_sources().await;
    let begun: serde_json::Value = client
        .post("/v1/auth/oidc/authorize")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    client
        .post("/v1/auth/oidc/callback")
        .json(&support::oidc_callback_body(
            &begun["state"],
            support::GOOD_CODE,
        ))
        .send()
        .await
        .assert_status(StatusCode::CONFLICT);
    fixture
        .idp
        .set_identity(capsule_server::auth::oidc::VerifiedIdentity {
            issuer: "https://idp.test".to_owned(),
            subject: "subject-1".to_owned(),
            email: Some("federated@example.test".to_owned()),
            email_verified: true,
            auth_time: None,
        });

    // 202: enroll and confirm a factor on the federated account, then sign in again.
    let user = fixture
        .tokens
        .verify(
            &signed.access_token,
            capsule_server::auth::TokenKind::Access,
        )
        .expect("the server's own signer reads it")
        .user;
    let bearer = format!("Bearer {}", signed.access_token);
    client
        .post("/v1/auth/totp/enroll")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::OK);
    fixture.clock.advance(jiff::SignedDuration::from_secs(
        i64::try_from(capsule_server::auth::totp::STEP_SECONDS).expect("in range"),
    ));
    client
        .post("/v1/auth/totp/verify-enrollment")
        .header("authorization", &bearer)
        .json(&json!({ "totp_code": support::totp_code(fixture, &user) }))
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture.refill_sources().await;
    let begun: serde_json::Value = client
        .post("/v1/auth/oidc/authorize")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    client
        .post("/v1/auth/oidc/callback")
        .json(&support::oidc_callback_body(
            &begun["state"],
            support::GOOD_CODE,
        ))
        .send()
        .await
        .assert_status(StatusCode::ACCEPTED);
}

/// Every declared response of `POST /v1/auth/oidc/reauthenticate`, and the two the callback gives
/// a re-authentication alone.
///
/// The begin's refusals are the sign-in's, from the same function; they are declared here too, so
/// they are produced here too.
async fn oidc_reauthentication_block(
    client: &support::Client,
    fixture: &Fixture,
    signed: &TokenResponse,
) {
    fixture.refill_sources().await;
    const REDIRECT: &str = "http://127.0.0.1:4242/callback";
    let bearer = format!("Bearer {}", signed.access_token);
    let begin = |redirect: &'static str| {
        let bearer = bearer.clone();
        async move {
            client
                .post("/v1/auth/oidc/reauthenticate")
                .header("authorization", &bearer)
                .json(&support::oidc_authorize_body(redirect))
                .send()
                .await
        }
    };

    client
        .post("/v1/auth/oidc/reauthenticate")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    client
        .post("/v1/auth/oidc/reauthenticate")
        .header("authorization", &bearer)
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    client
        .post("/v1/auth/oidc/reauthenticate")
        .header("authorization", &bearer)
        .json(&json!({ "redirect_uri": 42 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    // 403: a refresh token is a valid credential and an insufficient one.
    client
        .post("/v1/auth/oidc/reauthenticate")
        .header("authorization", &format!("Bearer {}", signed.refresh_token))
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);
    begin("https://evil.example.test/cb")
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    fixture.oidc_authorizations.set_full(true);
    begin(REDIRECT)
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.oidc_authorizations.set_full(false);
    // The budget `oidc_block` spent.
    begin("http://[::1]:4242/budget")
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture.idp.set_configured(false);
    begin(REDIRECT).await.assert_status(StatusCode::NOT_FOUND);
    fixture.idp.set_configured(true);
    fixture.idp.set_unavailable(true);
    begin(REDIRECT)
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.idp.set_unavailable(false);

    for (auth_time, expect) in [
        (None, StatusCode::FORBIDDEN),
        (
            Some(capsule_server::store::Clock::now(&*fixture.clock)),
            StatusCode::NO_CONTENT,
        ),
    ] {
        fixture.idp.set_auth_time(auth_time);
        let begun: serde_json::Value = begin(REDIRECT).await.assert_status(StatusCode::OK).json();
        client
            .post("/v1/auth/oidc/callback")
            .json(&support::oidc_callback_body(
                &begun["state"],
                support::GOOD_CODE,
            ))
            .send()
            .await
            .assert_status(expect);
    }
    fixture.idp.set_auth_time(None);
}

/// Every declared response of `POST /v1/auth/oidc/device` and `POST /v1/auth/oidc/device/poll`
/// (issue #635), driven through the fixture's provider double.
///
/// Runs after [`oidc_block`], whose last step confirmed a second factor on the double's
/// `subject-1` — which is what makes the poll's `202` reachable here. The 400 and 426 are also
/// the gate's; the 413 is the body-size loop's.
async fn oidc_device_block(client: &support::Client, fixture: &Fixture) {
    fixture.refill_sources().await;
    use support::DeviceAnswer;

    let interval = jiff::SignedDuration::from_secs(5);
    let begin = || async {
        client
            .post("/v1/auth/oidc/device")
            .json(&support::oidc_device_body())
            .send()
            .await
    };
    let poll = |handle: serde_json::Value| async move {
        client
            .post("/v1/auth/oidc/device/poll")
            .json(&support::oidc_device_poll_body(&handle))
            .send()
            .await
    };

    // 415 and 422 are the `Json` extractor's, on both operations.
    for path in ["/v1/auth/oidc/device", "/v1/auth/oidc/device/poll"] {
        client
            .post(path)
            .body("text/plain", "{}")
            .send()
            .await
            .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        client
            .post(path)
            .json(&json!({ "binding_challenge": 42, "handle": 42 }))
            .send()
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    }

    // begin: 400 (a malformed binding), 404 (no grant), 503 (the store full), 500 (the
    // provider), then 200.
    client
        .post("/v1/auth/oidc/device")
        .json(&json!({ "binding_challenge": "short" }))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    fixture.idp.set_device_offered(false);
    begin().await.assert_status(StatusCode::NOT_FOUND);
    fixture.idp.set_device_offered(true);
    fixture.oidc_devices.set_full(true);
    begin().await.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.oidc_devices.set_full(false);
    fixture.idp.set_unavailable(true);
    begin().await.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.idp.set_unavailable(false);

    // poll: 429 (too soon), 400 (pending), 401 (denied), 500 (the store).
    let begun: serde_json::Value = begin().await.assert_status(StatusCode::OK).json();
    poll(begun["handle"].clone())
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture.clock.advance(interval * 2);
    poll(begun["handle"].clone())
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    fixture.idp.set_device_answer(DeviceAnswer::Denied);
    fixture.clock.advance(interval * 2);
    poll(begun["handle"].clone())
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    fixture.oidc_devices.set_unavailable(true);
    poll(begun["handle"].clone())
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.oidc_devices.set_unavailable(false);

    // 200: an identity with no second factor.
    fixture.idp.set_device_answer(DeviceAnswer::Approved);
    fixture
        .idp
        .set_identity(capsule_server::auth::oidc::VerifiedIdentity {
            issuer: "https://idp.test".to_owned(),
            subject: "device-subject".to_owned(),
            email: Some("device@example.test".to_owned()),
            email_verified: true,
            auth_time: None,
        });
    let begun: serde_json::Value = begin().await.assert_status(StatusCode::OK).json();
    fixture.clock.advance(interval);
    poll(begun["handle"].clone())
        .await
        .assert_status(StatusCode::OK);

    // 409: the seeded password account's address. Never linked.
    fixture
        .idp
        .set_identity(capsule_server::auth::oidc::VerifiedIdentity {
            issuer: "https://idp.test".to_owned(),
            subject: "device-impersonator".to_owned(),
            email: Some(EMAIL.to_owned()),
            email_verified: true,
            auth_time: None,
        });
    let begun: serde_json::Value = begin().await.assert_status(StatusCode::OK).json();
    fixture.clock.advance(interval);
    poll(begun["handle"].clone())
        .await
        .assert_status(StatusCode::CONFLICT);

    // 202: `subject-1`, whose factor `oidc_block` confirmed.
    fixture
        .idp
        .set_identity(capsule_server::auth::oidc::VerifiedIdentity {
            issuer: "https://idp.test".to_owned(),
            subject: "subject-1".to_owned(),
            email: Some("federated@example.test".to_owned()),
            email_verified: true,
            auth_time: None,
        });
    let begun: serde_json::Value = begin().await.assert_status(StatusCode::OK).json();
    fixture.clock.advance(interval);
    poll(begun["handle"].clone())
        .await
        .assert_status(StatusCode::ACCEPTED);
    fixture.idp.set_device_answer(DeviceAnswer::Pending);

    // begin: 429, last, because it spends the deployment-wide budget for the rest of the minute.
    let mut answered = StatusCode::OK;
    for _ in 0..61 {
        answered = begin().await.status();
        if answered == StatusCode::TOO_MANY_REQUESTS {
            break;
        }
    }
    assert_eq!(answered, StatusCode::TOO_MANY_REQUESTS);
}
