//! The auth surface, driven end to end over HTTP.
//!
//! Every case ends in `assert_conformance()`, which is the assertion that the response the
//! server just sent is one its own description predicts. The other direction — every response
//! the description promises has been produced by *some* test — is
//! `every_declared_response_is_exercised` in `conformance.rs`, and it is why the unhappy paths
//! below are as thorough as the happy ones: a 429 nothing produces is exactly a declared-but-
//! unreachable status, the defect pointing the other way.
//!
//! Nothing here needs a container. The session store is the deterministic in-memory
//! adapter, the account directory is a double, and the token signer is the **real** one over a
//! generated key — so a 401 in this file is a token that genuinely does not verify.

mod support;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_server::activity::{ActivityKind, ActivityStore as _};
use capsule_server::auth::{ACCESS_TOKEN_TTL, TokenKind};
use capsule_server::counter::budgets;
use capsule_server::routes::auth::TokenResponse;
use capsule_server::store::{AuthStateStore, Clock, LineageId, SessionId};
use jiff::SignedDuration;
use kynos::http::StatusCode;
use serde_json::{Value, json};
use support::{EMAIL, Fixture, PASSWORD, SESSION_HARD_CAP, SESSION_TTL, user};

/// Post a JSON body to `path`, as a well-formed client would.
macro_rules! post_json {
    ($client:expr, $path:literal, $body:expr) => {
        $client
            .post($path)
            .header("accept", "application/json")
            .json(&$body)
            .send()
            .await
    };
}

/// The `error.*` code an RFC 9457 problem body publishes as its `code` extension member.
fn code_of(body: &serde_json::Value) -> &str {
    body.get("code")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("<no code member>")
}

// ===========================================================================================
// POST /v1/auth/login
// ===========================================================================================

#[tokio::test]
async fn login_issues_a_pair_and_opens_the_session_it_names() {
    let fixture = Fixture::working();

    let body: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::OK)
    .json();

    assert_eq!(body.token_type, "Bearer");
    assert_eq!(
        body.expires_by,
        u64::try_from((fixture.clock.now() + ACCESS_TOKEN_TTL).as_second()).expect("positive"),
        "`expires_by` is the absolute instant the access token dies, which is what the SDK reads"
    );

    // The token names a session, and the session exists — asserted against the store the server
    // wrote to rather than by reading the response body a second time.
    let verified = fixture
        .tokens
        .verify(&body.access_token, TokenKind::Access)
        .expect("the server's own signer reads the token it just minted");
    assert_eq!(verified.user, user());

    let open = fixture
        .sessions
        .sessions_for_user(&user())
        .await
        .expect("store answers");
    assert_eq!(open.len(), 1, "one login opens exactly one session");
    assert_eq!(open[0].session_id, verified.session);
    assert_eq!(open[0].created_at, fixture.clock.now());
    assert_eq!(open[0].last_active_at, fixture.clock.now());

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn the_refresh_token_never_outlives_the_session_it_names() {
    // The two lifetimes are one fact: the route issues against `AuthStateStore::expires_at`, so
    // a deployment cannot configure a refresh token that verifies past its own session record.
    let fixture = Fixture::working();

    let body: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::OK)
    .json();

    fixture
        .clock
        .advance(SESSION_TTL - SignedDuration::from_secs(1));
    assert!(
        fixture
            .tokens
            .verify(&body.refresh_token, TokenKind::Refresh)
            .is_ok(),
        "a second before the session expires the refresh token is still live"
    );

    fixture.clock.advance(SignedDuration::from_secs(2));
    assert!(
        fixture
            .tokens
            .verify(&body.refresh_token, TokenKind::Refresh)
            .is_err(),
        "and it dies with the record, not after it"
    );

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn login_records_the_advisory_provenance_a_client_volunteered() {
    let fixture = Fixture::working();
    let device = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e6f";

    post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({
            "email": EMAIL,
            "password": PASSWORD,
            "cohort_hash": "  a-physical-phone  ",
            "device_id": device,
        })
    )
    .assert_status(StatusCode::OK);

    let open = fixture
        .sessions
        .sessions_for_user(&user())
        .await
        .expect("store answers");
    assert_eq!(open[0].cohort_hash.as_deref(), Some("a-physical-phone"));
    assert_eq!(
        open[0].device_id.map(|id| id.to_string()).as_deref(),
        Some(device),
        "the device id is parsed once, above the port, and stored as a `Uuid`"
    );

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_unusable_advisory_field_is_dropped_rather_than_refusing_the_sign_in() {
    // Neither field gates anything, so failing a sign-in over one would let
    // legibility metadata take down a security operation.
    let fixture = Fixture::working();

    post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({
            "email": EMAIL,
            "password": PASSWORD,
            "cohort_hash": "x".repeat(129),
            "device_id": "definitely-not-a-uuid",
        })
    )
    .assert_status(StatusCode::OK);

    let open = fixture
        .sessions
        .sessions_for_user(&user())
        .await
        .expect("store answers");
    assert_eq!(open[0].cohort_hash, None);
    assert_eq!(open[0].device_id, None);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_wrong_password_and_an_unknown_account_are_the_same_answer() {
    // The Salvo service went to the trouble of verifying a dummy hash so the two paths took the
    // same time. Here they are the same *variant* — `Authentication::Refused` — and the account
    // a wrong password names goes only to that account's activity log, written off the response
    // path (design/activity-log.md), so the answer below cannot tell them apart.
    let fixture = Fixture::working();

    let mut wrong: serde_json::Value = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": "not the password" })
    )
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();

    let mut unknown: serde_json::Value = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": "nobody@example.test", "password": PASSWORD })
    )
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();

    // Every problem names its own request, so the two ids differ by construction and say
    // nothing about the account. Everything else must be identical.
    for body in [&mut wrong, &mut unknown] {
        body.as_object_mut()
            .expect("a problem is an object")
            .remove(capsule_server::problem::REQUEST_ID_MEMBER)
            .expect("and names its request");
    }
    assert_eq!(
        wrong, unknown,
        "the endpoint must not be an enumeration oracle"
    );
    assert_eq!(code_of(&wrong), "error.auth.invalid_credentials");

    assert!(
        fixture
            .sessions
            .sessions_for_user(&user())
            .await
            .expect("store answers")
            .is_empty(),
        "a refused sign-in opens nothing"
    );

    fixture.client.assert_conformance();
}

/// Sign in from `address`, presenting `device_token` if there is one.
async fn login_from(
    fixture: &Fixture,
    address: &str,
    email: &str,
    password: &str,
    device_token: Option<&str>,
) -> kynos::test::TestResponse {
    let mut body = json!({ "email": email, "password": password });
    if let Some(token) = device_token {
        body["device_token"] = json!(token);
    }
    fixture
        .client
        .post("/v1/auth/login")
        .header("accept", "application/json")
        .peer(std::net::SocketAddr::new(
            address.parse().expect("a test address"),
            40_000,
        ))
        .json(&body)
        .send()
        .await
}

#[tokio::test]
async fn failures_make_the_next_sign_in_wait_and_never_lock_the_account() {
    let fixture = Fixture::working();
    fixture.slow_address(EMAIL).await;

    let refused = login_from(&fixture, "203.0.113.9", EMAIL, PASSWORD, None).await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    assert_rate_limited(&refused);

    // The correct password works the moment the wait is over, and ends the run.
    fixture.clock.advance(SignedDuration::from_secs(1));
    login_from(&fixture, "203.0.113.9", EMAIL, PASSWORD, None)
        .await
        .assert_status(StatusCode::OK);
    fixture.slow_address(EMAIL).await;

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_unknown_address_is_slowed_exactly_like_a_known_one() {
    let fixture = Fixture::working();
    let mut answers = Vec::new();
    for email in [EMAIL, "nobody@example.test"] {
        fixture.slow_address(email).await;
        let refused = login_from(&fixture, "203.0.113.9", email, "a guess", None).await;
        refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
        let mut body: serde_json::Value = refused.json();
        body.as_object_mut()
            .expect("a problem is an object")
            .remove(capsule_server::problem::REQUEST_ID_MEMBER);
        answers.push(body);
    }
    assert_eq!(
        answers[0], answers[1],
        "a wait must not say an account exists"
    );
}

#[tokio::test]
async fn a_device_that_has_signed_in_before_gets_in_while_strangers_are_slowed() {
    let fixture = Fixture::working();
    let token = login(&fixture)
        .await
        .device_token
        .expect("a password sign-in returns a device token");
    fixture.slow_address(EMAIL).await;

    login_from(&fixture, "203.0.113.9", EMAIL, PASSWORD, None)
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    login_from(&fixture, "203.0.113.9", EMAIL, PASSWORD, Some(&token))
        .await
        .assert_status(StatusCode::OK);

    // Bound to its address: at another one it is worth nothing.
    fixture.slow_address("nobody@example.test").await;
    login_from(
        &fixture,
        "203.0.113.9",
        "nobody@example.test",
        "a guess",
        Some(&token),
    )
    .await
    .assert_status(StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn sign_ins_are_limited_per_source_whatever_address_they_try() {
    let fixture = Fixture::working();
    for n in 0..capsule_server::counter::budgets::SIGN_IN_SOURCE.limit {
        login_from(
            &fixture,
            "203.0.113.7",
            &format!("sweep-{n}@example.test"),
            "a guess",
            None,
        )
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    }
    let refused = login_from(&fixture, "203.0.113.7", EMAIL, PASSWORD, None).await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    assert_rate_limited(&refused);
    login_from(&fixture, "203.0.113.8", EMAIL, PASSWORD, None)
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_strangers_failures_do_not_stop_an_owner_proving_a_password_again() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    fixture.slow_address(EMAIL).await;
    let reauthenticate = |password: &'static str| {
        fixture
            .client
            .post("/v1/auth/reauthenticate")
            .header("authorization", &bearer)
            .header("accept", "application/json")
            .json(&json!({ "password": password }))
            .send()
    };
    reauthenticate(PASSWORD).await.assert_status(StatusCode::OK);

    for _ in 0..capsule_server::counter::budgets::SESSION_REAUTH.limit {
        reauthenticate("a guess")
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }
    let refused = reauthenticate(PASSWORD).await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    assert_rate_limited(&refused);
}

#[tokio::test]
async fn an_outage_is_not_counted_as_a_wrong_password() {
    let fixture = Fixture::working();
    let pair = login(&fixture).await;
    let bearer = format!("Bearer {}", pair.access_token);
    let token = pair.device_token.expect("a sign-in returns a device token");
    let from = |n: u32| format!("203.0.113.{n}");
    // Past each budget: the address's free failures, the device's ten and the session's five.
    fixture.accounts.set_unavailable(true);
    for n in 0..=capsule_server::counter::budgets::SIGN_IN_DEVICE.limit {
        for device_token in [None, Some(token.as_str())] {
            login_from(&fixture, &from(n), EMAIL, PASSWORD, device_token)
                .await
                .assert_status(StatusCode::SERVICE_UNAVAILABLE);
        }
        fixture
            .client
            .post("/v1/auth/reauthenticate")
            .header("authorization", &bearer)
            .header("accept", "application/json")
            .json(&json!({ "password": PASSWORD }))
            .send()
            .await
            .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    }

    fixture.accounts.set_unavailable(false);
    login_from(&fixture, &from(99), EMAIL, "a guess", Some(&token))
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    // And the address still has every free failure it began with.
    fixture.slow_address(EMAIL).await;

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn login_answers_500_when_the_account_directory_cannot_answer() {
    let fixture = Fixture::working();
    fixture.accounts.set_unavailable(true);

    let body: serde_json::Value = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::SERVICE_UNAVAILABLE)
    .json();

    assert_eq!(code_of(&body), "error.auth.unavailable");
    assert!(
        !serde_json::to_string(&body)
            .unwrap_or_default()
            .contains("refuses on purpose"),
        "the backend's own words stay in the log. The Salvo 500 rendered \
         `format!(\"DEBUG: {{:?}}\")` of the underlying error straight to the client in debug \
         builds, in text/plain, on an endpoint whose every other status was JSON"
    );

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn login_answers_500_when_the_session_cannot_be_opened() {
    // The other half of login's 500: the credentials were fine and the *store* could not take
    // the session. A caller cannot tell the two apart, and should not have to.
    let fixture = Fixture::working();
    fixture.sessions.set_unavailable(true);

    post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::SERVICE_UNAVAILABLE);

    fixture.client.assert_conformance();
}

// ===========================================================================================
// POST /v1/auth/refresh
// ===========================================================================================

#[tokio::test]
async fn refresh_rotates_the_session_and_closes_the_one_it_was_given() {
    let fixture = Fixture::working();

    let first: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::OK)
    .json();
    let original = fixture
        .tokens
        .verify(&first.refresh_token, TokenKind::Refresh)
        .expect("the pair verifies")
        .session;

    let second: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/refresh",
        json!({ "refresh_token": first.refresh_token })
    )
    .assert_status(StatusCode::OK)
    .json();
    let rotated = fixture
        .tokens
        .verify(&second.refresh_token, TokenKind::Refresh)
        .expect("the new pair verifies")
        .session;

    assert_ne!(original, rotated, "a refresh mints a new session id");
    assert!(
        fixture
            .sessions
            .read_session(&original)
            .await
            .expect("store answers")
            .is_none(),
        "the presented session is closed, which is what makes a refresh token single-use"
    );

    // One session, not two — and the count is the store's, so a record left behind would show
    // up here rather than being invisible the way the Salvo per-user index made it.
    let open = fixture
        .sessions
        .sessions_for_user(&user())
        .await
        .expect("store answers");
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].session_id, rotated);

    fixture.client.assert_conformance();
}

/// Log in and return the pair.
async fn login(fixture: &Fixture) -> TokenResponse {
    post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::OK)
    .json()
}

/// Refresh `pair` and return its successor.
async fn refresh(fixture: &Fixture, pair: &TokenResponse) -> TokenResponse {
    post_json!(
        fixture.client,
        "/v1/auth/refresh",
        json!({ "refresh_token": pair.refresh_token })
    )
    .assert_status(StatusCode::OK)
    .json()
}

#[tokio::test]
async fn each_refresh_slides_the_inactivity_window() {
    // The phone that is used now and then: every refresh buys a whole new window, so a session
    // refreshed inside each window outlives any single one of them.
    let fixture = Fixture::working();
    let just_inside = SESSION_TTL - SignedDuration::from_secs(1);
    let signed_in_at = fixture.clock.now();

    let mut pair = login(&fixture).await;
    for _ in 0..3 {
        fixture.clock.advance(just_inside);
        pair = refresh(&fixture, &pair).await;
    }
    assert!(
        fixture.clock.now().duration_since(signed_in_at) > SESSION_TTL * 2,
        "the lineage has outlived two windows"
    );

    // And idleness still ends it: one whole window without an issuance.
    fixture.clock.advance(SESSION_TTL);
    post_json!(
        fixture.client,
        "/v1/auth/refresh",
        json!({ "refresh_token": pair.refresh_token })
    )
    .assert_status(StatusCode::UNAUTHORIZED);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn the_hard_cap_survives_rotation() {
    // The session refreshed every day: rotation carries the sign-in instant forward, so the
    // lineage still ends at the cap however recently it refreshed.
    let fixture = Fixture::working();
    let signed_in_at = fixture.clock.now();
    let cap_at = signed_in_at + SESSION_HARD_CAP;
    let day = SignedDuration::from_hours(24);

    let mut pair = login(&fixture).await;
    while fixture.clock.now() + day < cap_at {
        fixture.clock.advance(day);
        pair = refresh(&fixture, &pair).await;
    }

    let open = fixture
        .sessions
        .sessions_for_user(&user())
        .await
        .expect("store answers");
    assert_eq!(open.len(), 1, "one lineage, however many rotations");
    assert_eq!(
        open[0].signed_in_at, signed_in_at,
        "a refresh carries the sign-in instant forward, it never resets it"
    );
    assert!(
        fixture.clock.now() + SESSION_TTL > cap_at,
        "the last rotation's sliding window would run past the cap"
    );

    // The last pair was minted with only what is left of the cap, not a whole window.
    fixture
        .clock
        .advance(cap_at.duration_since(fixture.clock.now()) - SignedDuration::from_secs(1));
    assert!(
        fixture
            .tokens
            .verify(&pair.refresh_token, TokenKind::Refresh)
            .is_ok(),
        "a second before the cap the refresh token is live"
    );
    fixture.clock.advance(SignedDuration::from_secs(2));
    assert!(
        fixture
            .tokens
            .verify(&pair.refresh_token, TokenKind::Refresh)
            .is_err(),
        "past the cap the refresh token dies with its lineage"
    );
    assert!(
        fixture
            .sessions
            .sessions_for_user(&user())
            .await
            .expect("store answers")
            .is_empty(),
        "and so does the session record, inside its sliding window"
    );
    let body: serde_json::Value = post_json!(
        fixture.client,
        "/v1/auth/refresh",
        json!({ "refresh_token": pair.refresh_token })
    )
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();
    assert_eq!(code_of(&body), "error.auth.session_expired");

    // A fresh sign-in starts a fresh lineage.
    let again = login(&fixture).await;
    refresh(&fixture, &again).await;

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_lowered_sliding_window_ends_an_idle_session_at_its_next_refresh() {
    // A restart under a smaller `SESSION_TTL_DAYS`: the record was stored under the old window
    // and is still held, but the session has been idle longer than the new one allows.
    let fixture = Fixture::working();
    let day = SignedDuration::from_hours(24);

    let idle = login(&fixture).await;
    fixture.clock.advance(day * 3);
    let recent = login(&fixture).await;
    fixture.clock.advance(day);
    fixture.sessions.lower_lifetimes(day * 2, SESSION_HARD_CAP);

    let body: serde_json::Value = post_json!(
        fixture.client,
        "/v1/auth/refresh",
        json!({ "refresh_token": idle.refresh_token })
    )
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();
    assert_eq!(
        code_of(&body),
        "error.auth.session_expired",
        "four idle days are past the lowered two-day window, though inside the old seven"
    );

    // One idle day is inside the new window, so that session rotates as before.
    refresh(&fixture, &recent).await;

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_lowered_hard_cap_ends_a_lineage_past_it_rather_than_rotating_it() {
    // A restart under a smaller `SESSION_HARD_CAP_DAYS`: the lineage is refreshed daily and so
    // still live under the old cap, but already older than the new one. Rotating it would
    // answer 200 with a successor that expired before it was opened.
    let fixture = Fixture::working();
    let day = SignedDuration::from_hours(24);

    let mut pair = login(&fixture).await;
    for _ in 0..10 {
        fixture.clock.advance(day);
        pair = refresh(&fixture, &pair).await;
    }
    fixture.sessions.lower_lifetimes(day * 2, day * 5);
    fixture.clock.advance(SignedDuration::from_hours(1));

    let body: serde_json::Value = post_json!(
        fixture.client,
        "/v1/auth/refresh",
        json!({ "refresh_token": pair.refresh_token })
    )
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();
    assert_eq!(
        code_of(&body),
        "error.auth.session_expired",
        "a lineage ten days old is past the lowered five-day cap however recently it refreshed"
    );

    fixture.client.assert_conformance();
}

/// Present `token` to the refresh route.
async fn present_refresh(fixture: &Fixture, token: &str) -> kynos::test::TestResponse {
    post_json!(
        fixture.client,
        "/v1/auth/refresh",
        json!({ "refresh_token": token })
    )
}

/// The account's events of `kind`, each with its subject.
async fn subjects_of(fixture: &Fixture, kind: ActivityKind) -> Vec<Option<String>> {
    fixture.activity_settled().await;
    fixture
        .activity
        .recent(&user(), jiff::Timestamp::MIN, 1_000)
        .await
        .expect("the in-memory log reads")
        .into_iter()
        .filter(|event| event.kind == kind)
        .map(|event| event.subject)
        .collect()
}

#[tokio::test]
async fn a_replayed_refresh_token_ends_its_lineage_and_no_other() {
    let fixture = Fixture::working();
    let first = login(&fixture).await;
    let elsewhere = login(&fixture).await;
    let stolen: TokenResponse = present_refresh(&fixture, &first.refresh_token)
        .await
        .assert_status(StatusCode::OK)
        .json();
    let live = fixture
        .tokens
        .verify(&stolen.refresh_token, TokenKind::Refresh)
        .expect("verifies")
        .session;

    // Past the retry window, the spent token appearing again means two parties hold it.
    fixture.clock.advance(SignedDuration::from_secs(61));
    let replayed: serde_json::Value = present_refresh(&fixture, &first.refresh_token)
        .await
        .assert_status(StatusCode::UNAUTHORIZED)
        .json();
    assert_eq!(code_of(&replayed), "error.auth.session_expired");

    present_refresh(&fixture, &stolen.refresh_token)
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    assert_eq!(
        subjects_of(&fixture, ActivityKind::LineageRevoked).await,
        [Some(live.as_str().to_owned())],
        "one event for the one session closed"
    );
    present_refresh(&fixture, &elsewhere.refresh_token)
        .await
        .assert_status(StatusCode::OK);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_prompt_retry_of_a_refresh_answers_with_the_same_successor() {
    let fixture = Fixture::working();
    let first = login(&fixture).await;
    let session_of = |pair: &TokenResponse| {
        fixture
            .tokens
            .verify(&pair.refresh_token, TokenKind::Refresh)
            .expect("verifies")
            .session
    };
    let lost: TokenResponse = present_refresh(&fixture, &first.refresh_token)
        .await
        .assert_status(StatusCode::OK)
        .json();

    fixture.clock.advance(SignedDuration::from_secs(60));
    let retried: TokenResponse = present_refresh(&fixture, &first.refresh_token)
        .await
        .assert_status(StatusCode::OK)
        .json();
    assert_eq!(session_of(&retried), session_of(&lost));

    // Once the successor has itself been refreshed the first token is a copy, however soon.
    present_refresh(&fixture, &retried.refresh_token)
        .await
        .assert_status(StatusCode::OK);
    present_refresh(&fixture, &first.refresh_token)
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    assert_eq!(
        subjects_of(&fixture, ActivityKind::LineageRevoked)
            .await
            .len(),
        1
    );
}

#[tokio::test]
async fn a_refresh_that_reads_inside_a_password_change_is_not_a_replay() {
    let fixture = Fixture::working();
    let pair = login(&fixture).await;
    // Long after the sign-in, so the retry window excuses nothing.
    fixture.clock.advance(SignedDuration::from_mins(10));

    fixture.sessions.miss_next_read();
    let refreshed: TokenResponse = present_refresh(&fixture, &pair.refresh_token)
        .await
        .assert_status(StatusCode::OK)
        .json();
    assert!(
        subjects_of(&fixture, ActivityKind::LineageRevoked)
            .await
            .is_empty(),
        "the token was never spent"
    );

    // It is spent now, like any other.
    let session = |token: &str| {
        fixture
            .tokens
            .verify(token, TokenKind::Refresh)
            .expect("verifies")
            .session
    };
    assert_ne!(
        session(&refreshed.refresh_token),
        session(&pair.refresh_token)
    );
    fixture.clock.advance(SignedDuration::from_secs(61));
    present_refresh(&fixture, &pair.refresh_token)
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_refresh_token_of_a_signed_out_lineage_is_only_refused() {
    let fixture = Fixture::working();
    let first = login(&fixture).await;
    fixture
        .client
        .post("/v1/auth/logout")
        .header("authorization", &format!("Bearer {}", first.access_token))
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    present_refresh(&fixture, &first.refresh_token)
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    assert!(
        subjects_of(&fixture, ActivityKind::LineageRevoked)
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn rotation_carries_the_session_provenance_across() {
    // Without this, the devices listing would lose track of a physical device every time its
    // tokens turned over — the device grouping, and the `(device_id, session_id)`
    // pair the support bundle carries, both decay to nothing.
    let fixture = Fixture::working();
    let device = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e6f";

    let first: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({
            "email": EMAIL,
            "password": PASSWORD,
            "cohort_hash": "a-physical-phone",
            "device_id": device,
        })
    )
    .assert_status(StatusCode::OK)
    .json();

    post_json!(
        fixture.client,
        "/v1/auth/refresh",
        json!({ "refresh_token": first.refresh_token })
    )
    .assert_status(StatusCode::OK);

    let open = fixture
        .sessions
        .sessions_for_user(&user())
        .await
        .expect("store answers");
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].cohort_hash.as_deref(), Some("a-physical-phone"));
    assert_eq!(
        open[0].device_id.map(|id| id.to_string()).as_deref(),
        Some(device)
    );

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_access_token_cannot_rotate_a_session() {
    // The live Salvo defect: `refresh_token` decoded the token and never inspected its scopes,
    // so a 15-minute access token bought a fresh 7-day pair. Here the kind is an argument to
    // `verify`, so the check is not something a handler can omit.
    let fixture = Fixture::working();

    let pair: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::OK)
    .json();

    let refused: serde_json::Value = post_json!(
        fixture.client,
        "/v1/auth/refresh",
        json!({ "refresh_token": pair.access_token })
    )
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();
    assert_eq!(code_of(&refused), "error.auth.session_expired");

    let open = fixture
        .sessions
        .sessions_for_user(&user())
        .await
        .expect("store answers");
    assert_eq!(open.len(), 1, "and nothing was rotated");

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn refresh_refuses_an_expired_token_a_forgery_and_an_unknown_session_alike() {
    let fixture = Fixture::working();

    let pair: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::OK)
    .json();

    // A token this server never signed.
    let stranger = support::signer(fixture.clock.clone());
    let forged = stranger
        .issue(
            &user(),
            &SessionId::new("whatever"),
            &LineageId::new("l"),
            SESSION_TTL,
        )
        .expect("the stranger signs");

    // A correctly signed token naming a session the store does not hold.
    let orphan = fixture
        .tokens
        .issue(
            &user(),
            &SessionId::new("never-opened"),
            &LineageId::new("l"),
            SESSION_TTL,
        )
        .expect("the server's signer signs");

    for candidate in [forged.refresh_token, orphan.refresh_token] {
        let body: serde_json::Value = post_json!(
            fixture.client,
            "/v1/auth/refresh",
            json!({ "refresh_token": candidate })
        )
        .assert_status(StatusCode::UNAUTHORIZED)
        .json();
        assert_eq!(code_of(&body), "error.auth.session_expired");
    }

    // And an expired one, walked over deterministically rather than slept through.
    fixture
        .clock
        .advance(SESSION_TTL + SignedDuration::from_secs(1));
    post_json!(
        fixture.client,
        "/v1/auth/refresh",
        json!({ "refresh_token": pair.refresh_token })
    )
    .assert_status(StatusCode::UNAUTHORIZED);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn refresh_refuses_a_token_whose_subject_does_not_own_the_session() {
    // Unreachable while the signing key is the server's alone, which is exactly why it is worth
    // a cheap check: the day it *is* reachable, it is a session takeover.
    let fixture = Fixture::working();

    let pair: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::OK)
    .json();
    let session = fixture
        .tokens
        .verify(&pair.refresh_token, TokenKind::Refresh)
        .expect("verifies")
        .session;

    // A genuine token, signed by this server, naming somebody else's live session.
    let impostor = fixture
        .tokens
        .issue(
            &capsule_server::store::UserId::new("somebody-else"),
            &session,
            &LineageId::new("l"),
            SESSION_TTL,
        )
        .expect("the server's signer signs");

    post_json!(
        fixture.client,
        "/v1/auth/refresh",
        json!({ "refresh_token": impostor.refresh_token })
    )
    .assert_status(StatusCode::UNAUTHORIZED);

    assert!(
        fixture
            .sessions
            .read_session(&session)
            .await
            .expect("store answers")
            .is_some(),
        "and the refusal did not close the session it failed to claim"
    );

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn refresh_answers_500_when_the_session_store_cannot_answer() {
    let fixture = Fixture::working();
    let pair = fixture.login().await;
    fixture.sessions.set_unavailable(true);

    let body: serde_json::Value = post_json!(
        fixture.client,
        "/v1/auth/refresh",
        json!({ "refresh_token": pair.refresh_token })
    )
    .assert_status(StatusCode::SERVICE_UNAVAILABLE)
    .json();
    assert_eq!(code_of(&body), "error.auth.unavailable");

    fixture.client.assert_conformance();
}

// ===========================================================================================
// POST /v1/auth/logout
// ===========================================================================================

#[tokio::test]
async fn logout_closes_the_session_the_credential_names() {
    let fixture = Fixture::working();

    let pair: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::OK)
    .json();

    fixture
        .client
        .post("/v1/auth/logout")
        .header("authorization", &format!("Bearer {}", pair.access_token))
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    assert!(
        fixture
            .sessions
            .sessions_for_user(&user())
            .await
            .expect("store answers")
            .is_empty(),
        "the session is gone from the record set and from the user's listing at once"
    );

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_second_logout_is_refused_because_the_first_one_worked() {
    // This case used to assert 204 twice, on the reasoning that "there is no longer a session"
    // is what the caller asked for either way. The bearer scheme now checks the session ledger,
    // and that change in the answer is the point: the credential the second attempt presents
    // names a session the ledger no longer holds, so it is refused at the door and the handler
    // is never entered.
    //
    // The client is not worse off. It asked for the session to end; the 401 is proof that it
    // did, and it is the same 401 every other operation would now give that token. What would
    // be worse is the old answer — a 204 from a credential that is dead everywhere else, which
    // is precisely the fifteen-minute window the ledger check closes, observed on the one
    // operation whose job is to close it.
    let fixture = Fixture::working();

    let pair: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::OK)
    .json();

    fixture
        .client
        .post("/v1/auth/logout")
        .header("authorization", &format!("Bearer {}", pair.access_token))
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    fixture
        .client
        .post("/v1/auth/logout")
        .header("authorization", &format!("Bearer {}", pair.access_token))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn logout_without_a_usable_credential_is_401_and_says_what_to_send() {
    let fixture = Fixture::working();

    // Absent, wrongly framed, and present-but-unreadable are all 401 — a client that sent a
    // broken token is not an anonymous client.
    let attempts: [Option<&str>; 4] = [
        None,
        Some("Basic aGk6dGhlcmU="),
        Some("Bearer"),
        Some("Bearer not-a-token"),
    ];

    for attempt in attempts {
        let mut request = fixture.client.post("/v1/auth/logout");
        if let Some(header) = attempt {
            request = request.header("authorization", header);
        }
        request
            .send()
            .await
            .assert_status(StatusCode::UNAUTHORIZED)
            // Declared as a *required* response header, and sent, because the scheme supplies
            // one string to both the wire and the document.
            .assert_header("www-authenticate", "Bearer");
    }

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_expired_access_token_is_401() {
    let fixture = Fixture::working();

    let pair: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::OK)
    .json();

    fixture
        .clock
        .advance(ACCESS_TOKEN_TTL + SignedDuration::from_secs(1));

    fixture
        .client
        .post("/v1/auth/logout")
        .header("authorization", &format!("Bearer {}", pair.access_token))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_refresh_token_is_a_valid_credential_and_an_insufficient_one() {
    // 403, not 401. Salvo answered 401 with `"Invalid scopes. Expected [AccessToken], got
    // [RefreshToken]"`, which tells a client to re-authenticate when what it actually did was
    // present the wrong one of two tokens it already holds.
    let fixture = Fixture::working();

    let pair: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::OK)
    .json();

    fixture
        .client
        .post("/v1/auth/logout")
        .header("authorization", &format!("Bearer {}", pair.refresh_token))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN);

    assert_eq!(
        fixture
            .sessions
            .sessions_for_user(&user())
            .await
            .expect("store answers")
            .len(),
        1,
        "and the session it named was not closed"
    );

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn logout_answers_500_when_the_session_store_cannot_answer() {
    // Reached *past* authentication, and that phrase is load-bearing: the bearer
    // scheme reads the session ledger, so a store that fails *everything* refuses this request
    // at the door with a 401 and the handler's own 500 becomes unreachable. The partial outage
    // is the one this answer was written for — the read succeeds, the close does not.
    let fixture = Fixture::working();
    let pair = fixture.login().await;
    fixture.sessions.set_unavailable_after_authentication(true);

    let body: serde_json::Value = fixture
        .client
        .post("/v1/auth/logout")
        .header("authorization", &format!("Bearer {}", pair.access_token))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE)
        .json();
    assert_eq!(code_of(&body), "error.auth.unavailable");

    fixture.client.assert_conformance();
}

// ===========================================================================================
// An out-of-window client can still keep and close its session (#527)
// ===========================================================================================

/// A protocol date older than any window this server will ever accept.
const ANCIENT_PROTOCOL: &str = "2000-01-01";

/// The window this server advertises, on `response`, so a client is still told to upgrade.
fn assert_window(response: &kynos::test::TestResponse) {
    use capsule_server::upload::policy::{DEFAULT_PROTOCOL_MAX, DEFAULT_PROTOCOL_MIN};
    response.assert_header("x-capsule-protocol-min", DEFAULT_PROTOCOL_MIN);
    response.assert_header("x-capsule-protocol-max", DEFAULT_PROTOCOL_MAX);
}

#[tokio::test]
async fn an_out_of_window_client_can_still_refresh_its_session() {
    // Reads are admitted at any protocol date, and the refresh is what keeps a read's access
    // token alive. A `426` here would sign the client out of reads it is still allowed — and a
    // web client that answers a failed refresh by sending its user to sign in again would loop.
    let fixture = Fixture::working();
    let pair = fixture.login().await;

    let rotated = fixture
        .client
        .post("/v1/auth/refresh")
        .header("x-capsule-protocol", ANCIENT_PROTOCOL)
        .header("accept", "application/json")
        .json(&json!({ "refresh_token": pair.refresh_token }))
        .send()
        .await;
    rotated.assert_status(StatusCode::OK);
    assert_window(&rotated);
    let rotated: TokenResponse = rotated.json();
    fixture
        .tokens
        .verify(&rotated.refresh_token, TokenKind::Refresh)
        .expect("the rotated pair verifies");

    // Exempt means the handshake is not read at all: a request carrying none is admitted too.
    let unasserted = fixture
        .client
        .raw()
        .post("/v1/auth/refresh")
        .header("accept", "application/json")
        .json(&json!({ "refresh_token": rotated.refresh_token }))
        .send()
        .await;
    unasserted.assert_status(StatusCode::OK);
    assert_window(&unasserted);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_out_of_window_client_can_still_close_its_session() {
    // A `426` here would leave open a session its holder asked to close.
    let fixture = Fixture::working();
    let pair = fixture.login().await;

    let closed = fixture
        .client
        .post("/v1/auth/logout")
        .header("x-capsule-protocol", ANCIENT_PROTOCOL)
        .header("authorization", &format!("Bearer {}", pair.access_token))
        .send()
        .await;
    closed.assert_status(StatusCode::NO_CONTENT);
    assert_window(&closed);
    assert!(
        fixture
            .sessions
            .sessions_for_user(&user())
            .await
            .expect("store answers")
            .is_empty(),
        "the out-of-window logout closed the session"
    );

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_out_of_window_client_is_still_refused_a_new_session() {
    // The exemption is session upkeep only: opening a session stays behind the gate, so the
    // out-of-window client is told to upgrade before it signs in again.
    let fixture = Fixture::working();

    let refused = fixture
        .client
        .post("/v1/auth/login")
        .header("x-capsule-protocol", ANCIENT_PROTOCOL)
        .json(&json!({ "email": EMAIL, "password": PASSWORD }))
        .send()
        .await;
    refused.assert_status(StatusCode::UPGRADE_REQUIRED);
    assert_window(&refused);
    let body: serde_json::Value = refused.json();
    assert_eq!(code_of(&body), "error.protocol.version_unsupported");

    fixture.client.assert_conformance();
}

// ===========================================================================================
// Body rejections, which the `Json` extractor declares on both operations that take one
// ===========================================================================================

#[tokio::test]
async fn a_malformed_body_is_400_on_every_operation_that_takes_one() {
    let fixture = Fixture::working();

    for path in ["/v1/auth/login", "/v1/auth/refresh"] {
        fixture
            .client
            .post(path)
            .body("application/json", "{ this is not json")
            .send()
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_body_of_the_wrong_shape_is_422_on_every_operation_that_takes_one() {
    let fixture = Fixture::working();

    // Well-formed JSON, wrong document: a bug in the client's model rather than its serializer,
    // which is the distinction 400 and 422 draw.
    fixture
        .client
        .post("/v1/auth/login")
        .json(&json!({ "email": EMAIL }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

    fixture
        .client
        .post("/v1/auth/refresh")
        .json(&json!({ "refresh_token": 42 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_body_in_the_wrong_media_type_is_415_on_every_operation_that_takes_one() {
    let fixture = Fixture::working();

    for path in ["/v1/auth/login", "/v1/auth/refresh"] {
        fixture
            .client
            .post(path)
            .body("text/plain", "{}")
            .send()
            .await
            .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    fixture.client.assert_conformance();
}

// ===========================================================================================
// The session ledger on the request path
// ===========================================================================================

/// The `last_active_at` the devices listing publishes for the caller's own session.
async fn current_last_active(fixture: &Fixture, bearer: &str) -> String {
    let ledger: serde_json::Value = fixture
        .client
        .get("/v1/auth/devices")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    ledger["sessions"]
        .as_array()
        .expect("a sessions array")
        .iter()
        .find(|session| session["current"] == json!(true))
        .expect("the caller's own session")["last_active_at"]
        .as_str()
        .expect("a timestamp")
        .to_owned()
}

#[tokio::test]
async fn an_access_token_dies_with_its_session_and_not_with_its_deadline() {
    // The bearer scheme checks the session ledger as well as a signature and a deadline, so
    // closing a session kills every access token minted against it rather than leaving them
    // usable for the rest of their fifteen minutes.
    let fixture = Fixture::working();
    let pair = fixture.login().await;
    let bearer = format!("Bearer {}", pair.access_token);

    fixture
        .client
        .get("/v1/quota")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::OK);

    fixture
        .client
        .post("/v1/auth/logout")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // The token itself is still perfectly valid — same signature, same issuer, and its deadline
    // is a quarter of an hour away. It is refused because the session it names is gone.
    assert!(
        fixture.clock.now() < pair_deadline(&fixture),
        "the token has not expired, so a refusal here can only be the ledger's"
    );
    fixture
        .client
        .get("/v1/quota")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    fixture.client.assert_conformance();
}

/// When the access token minted at the current instant would expire.
fn pair_deadline(fixture: &Fixture) -> jiff::Timestamp {
    fixture
        .clock
        .now()
        .checked_add(ACCESS_TOKEN_TTL)
        .expect("a representable deadline")
}

#[tokio::test]
async fn an_empty_credential_is_refused_before_the_handler() {
    // The account directory is down, so a request the handler saw would be a `503`.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    fixture.accounts.set_unavailable(true);
    for (path, body) in [
        ("/v1/auth/login", json!({ "email": EMAIL, "password": "" })),
        (
            "/v1/auth/login",
            json!({ "email": "", "password": PASSWORD }),
        ),
        ("/v1/auth/refresh", json!({ "refresh_token": "" })),
        ("/v1/auth/reauthenticate", json!({ "password": "" })),
        (
            "/v1/auth/password",
            json!({ "current_password": "", "new_password": "long enough to be admitted" }),
        ),
        (
            "/v1/auth/login/verify-totp",
            json!({ "mfa_token": "", "totp_code": "000000" }),
        ),
        ("/v1/auth/totp/disable", json!({ "totp_code": "" })),
    ] {
        let problem: serde_json::Value = fixture
            .client
            .post(path)
            .header("authorization", &bearer)
            .json(&body)
            .send()
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY)
            .json();
        assert_eq!(code_of(&problem), "error.request.unprocessable", "{path}");
    }
}

#[tokio::test]
async fn an_unreadable_session_ledger_refuses_rather_than_admits() {
    // Fail closed. The alternative is an authentication bypass that an attacker triggers by
    // loading the store — the ledger would stop being consulted at exactly the moment somebody
    // wanted it not to be. And never as a `401`, which would tell a client its good session is
    // over.
    let fixture = Fixture::working();
    let pair = fixture.login().await;
    let bearer = format!("Bearer {}", pair.access_token);

    fixture.sessions.set_unavailable(true);
    let refused = fixture
        .client
        .get("/v1/quota")
        .header("authorization", &bearer)
        .send()
        .await;
    refused.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    refused.assert_header("retry-after", "30");
    let problem: serde_json::Value = refused.json();
    assert_eq!(code_of(&problem), "error.request.unavailable");

    let refused = fixture
        .client
        .post("/v1/auth/refresh")
        .header("accept", "application/json")
        .json(&json!({ "refresh_token": pair.refresh_token }))
        .send()
        .await;
    refused.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    refused.assert_header("retry-after", "30");
    let problem: serde_json::Value = refused.json();
    assert_eq!(code_of(&problem), "error.auth.unavailable");

    // And it recovers on its own the moment the store does.
    fixture.sessions.set_unavailable(false);
    fixture
        .client
        .get("/v1/quota")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::OK);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn activity_moves_the_listing_and_is_coalesced_to_one_write_a_minute() {
    // Without a request path calling `touch_session`, this field would be the sign-in time
    // forever while the listing called it "last used"; the bearer scheme must drive it.
    //
    // It moves now, and it is deliberately *coarse*: at most one write per minute per session,
    // because a touch on every request is a store write on every request. The staleness that
    // buys is asserted here rather than left to be discovered, since it is the visible half of
    // the trade.
    let fixture = Fixture::working();
    let signed_in_at = fixture.clock.now();
    let bearer = fixture.bearer().await;

    assert_eq!(
        current_last_active(&fixture, &bearer).await,
        signed_in_at.to_string(),
        "a fresh session's activity is its sign-in"
    );

    // Thirty seconds of traffic writes nothing: inside the coalescing window.
    fixture.clock.advance(SignedDuration::from_secs(30));
    fixture
        .client
        .get("/v1/quota")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::OK);
    assert_eq!(
        current_last_active(&fixture, &bearer).await,
        signed_in_at.to_string(),
        "a busy session inside the window is indistinguishable from an idle one, which is what \
         being coalesced means"
    );

    // Past the window, the next request writes it forward.
    fixture.clock.advance(SignedDuration::from_secs(31));
    let active_at = fixture.clock.now();
    fixture
        .client
        .get("/v1/quota")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::OK);
    assert_eq!(
        current_last_active(&fixture, &bearer).await,
        active_at.to_string(),
        "the listing shows when the session was last used"
    );

    // And activity is not a lifetime extension. Only a token issuance slides the window, so a
    // session that has been touched every minute without refreshing is still closed on
    // schedule — sliding on traffic would be a caller-supplied TTL, which the store port does
    // not take, wearing activity as a disguise.
    fixture.clock.advance(SESSION_TTL);
    fixture
        .client
        .get("/v1/quota")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    fixture.client.assert_conformance();
}

// ===========================================================================================
// Registration
// ===========================================================================================

#[tokio::test]
async fn registering_creates_an_account_and_signs_it_in() {
    // The operation the rebuilt server did not have. Without it a fresh deployment has no first
    // user, and the plan's own acceptance round trip — register, init, import, push, sync, list —
    // cannot start.
    let fixture = Fixture::working();

    let pair: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/register",
        support::registration("new@example.test", "correct horse battery staple")
    )
    .assert_status(StatusCode::OK)
    .json();

    // Signed in, not merely created: the alternative is a `201` and a client that immediately
    // posts the same credentials to `/login` for one more chance to fail.
    let verified = fixture
        .tokens
        .verify(&pair.access_token, TokenKind::Access)
        .expect("the pair the registration issued verifies");
    let open = fixture
        .sessions
        .sessions_for_user(&verified.user)
        .await
        .expect("the store answers");
    assert_eq!(open.len(), 1, "registration opened exactly one session");
    assert_eq!(
        fixture.activity_kinds(&verified.user).await,
        [capsule_server::activity::ActivityKind::AccountRegistered]
    );
    assert_eq!(
        open[0].authenticated_at,
        fixture.clock.now(),
        "registering *is* a credential presentation, so a freshness gate has something real to \
         measure from"
    );

    // And the credentials work, which is the property that makes the account real rather than a
    // row somebody wrote.
    let again: TokenResponse = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": "new@example.test", "password": "correct horse battery staple" })
    )
    .assert_status(StatusCode::OK)
    .json();
    assert_ne!(
        again.access_token, pair.access_token,
        "a second sign-in is a second session"
    );

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_taken_address_is_refused_and_writes_nothing() {
    let fixture = Fixture::working();
    let body = support::registration(EMAIL, "correct horse battery staple");

    let problem: serde_json::Value = post_json!(fixture.client, "/v1/auth/register", body)
        .assert_status(StatusCode::CONFLICT)
        .json();
    assert_eq!(code_of(&problem), "error.auth.user_already_exists");

    // The seeded account's own password is untouched — a refused registration must not be a way
    // to overwrite somebody's credentials.
    post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::OK);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_password_under_the_floor_is_refused_before_anything_is_written() {
    // A length floor and no composition rule. The password authenticates a *session* — the
    // master key never derives from it — so this is ordinary sign-in security, and composition
    // rules measurably push people towards shorter, more guessable passwords.
    let fixture = Fixture::working();

    for (name, body) in [
        (
            "a password under the floor",
            support::registration("short@example.test", "elevenchar"),
        ),
        (
            "an address that is not one",
            support::registration("  ", "correct horse battery staple"),
        ),
    ] {
        let problem: serde_json::Value = post_json!(fixture.client, "/v1/auth/register", body)
            .assert_status(StatusCode::BAD_REQUEST)
            .json();
        assert_eq!(
            code_of(&problem),
            "error.auth.registration_invalid",
            "{name}"
        );
    }

    // Nothing was created, so the address is still free.
    post_json!(
        fixture.client,
        "/v1/auth/register",
        support::registration("short@example.test", "correct horse battery staple")
    )
    .assert_status(StatusCode::OK);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn registration_answers_500_when_the_registry_cannot_answer() {
    let fixture = Fixture::working();
    fixture.accounts.set_unavailable(true);

    let problem: serde_json::Value = post_json!(
        fixture.client,
        "/v1/auth/register",
        support::registration("outage@example.test", "correct horse battery staple")
    )
    .assert_status(StatusCode::SERVICE_UNAVAILABLE)
    .json();
    assert_eq!(code_of(&problem), "error.auth.unavailable");

    fixture.client.assert_conformance();
}

/// The key is proven before the account exists: one that signed for another address, for another
/// server, or not at all, creates nothing and leaves the address free.
#[tokio::test]
async fn a_registration_without_a_valid_proof_creates_nothing() {
    use capsule_core::crypto::registration::RegistrationProof;
    use capsule_server::auth::AccountDirectory as _;

    let fixture = Fixture::working();
    let email = "unproven@example.test";
    let good = support::registration(email, "correct horse battery staple");
    let key = support::registration_key();
    let with = |field: &str, value: serde_json::Value| {
        let mut body = good.clone();
        body[field] = value;
        body
    };
    let proof = |server: &str, address: &str| {
        BASE64
            .encode(
                RegistrationProof::sign(&key, server, address)
                    .signature
                    .to_bytes(),
            )
            .into()
    };
    let other = capsule_core::crypto::keys::HybridSigningKey::from_seed_bytes(&[8; 32], &[9; 32]);
    for (name, body) in [
        (
            "another server",
            with("identity_proof", proof("other.example", email)),
        ),
        (
            "another address",
            with(
                "identity_proof",
                proof(support::SERVER_ORIGIN, "else@example.test"),
            ),
        ),
        (
            "another key",
            with(
                "identity_key",
                BASE64.encode(other.verifying_key().to_bytes()).into(),
            ),
        ),
        ("not base64", with("identity_proof", "!".into())),
        ("not a key", with("identity_key", "AAAA".into())),
    ] {
        let problem: serde_json::Value = post_json!(fixture.client, "/v1/auth/register", body)
            .assert_status(StatusCode::BAD_REQUEST)
            .json();
        assert_eq!(
            code_of(&problem),
            "error.auth.registration_proof_invalid",
            "{name}"
        );
        let held = fixture
            .accounts
            .account_at(email)
            .await
            .expect("it answers");
        assert_eq!(held, None, "{name}");
    }

    post_json!(fixture.client, "/v1/auth/register", good).assert_status(StatusCode::OK);
    let user = fixture
        .accounts
        .account_at(email)
        .await
        .expect("it answers")
        .expect("the address is held");
    let anchored = capsule_server::auth::AccountRegistry::registered_key(&*fixture.accounts, &user)
        .await
        .expect("it answers");
    assert_eq!(anchored, Some(key.verifying_key().to_bytes()));

    fixture.client.assert_conformance();
}

/// One registration attempt from `peer`, as the router sees the connection.
async fn register_from(fixture: &Fixture, peer: &str, email: &str) -> kynos::test::TestResponse {
    fixture
        .client
        .post("/v1/auth/register")
        .header("accept", "application/json")
        .peer(std::net::SocketAddr::new(
            peer.parse().expect("a test address"),
            40_000,
        ))
        .json(&support::registration(
            email,
            "correct horse battery staple",
        ))
        .send()
        .await
}

/// A `429` names its wait twice, as `retry_after` in the body and as `Retry-After`, and both are
/// the same seconds.
fn assert_rate_limited(response: &kynos::test::TestResponse) {
    assert_told_to_wait(response, "error.auth.rate_limited");
}

/// A `429` carrying `code`, whose `retry_after` member and `Retry-After` header name one wait.
fn assert_told_to_wait(response: &kynos::test::TestResponse, code: &str) {
    let body = response.json::<serde_json::Value>();
    assert_eq!(code_of(&body), code);
    let member = body["retry_after"].as_u64().expect("a wait names itself");
    let header = response
        .header("retry-after")
        .expect("and repeats it on Retry-After")
        .parse::<u64>()
        .expect("in delta-seconds");
    assert!(header > 0, "a wait is never zero seconds from now");
    assert_eq!(header, member, "the header and the member name one wait");
}

#[tokio::test]
async fn registration_is_rate_limited_per_source_address() {
    // The oracle `409` is bounded by the source, not by the address being probed: a sweep across
    // many addresses from one source spends one budget (#1001).
    let fixture = Fixture::working();
    let limit = capsule_server::counter::budgets::REGISTRATION_SOURCE.limit;

    for n in 0..limit {
        // A taken address spends the budget exactly as a fresh one does: probing is not free.
        let email = if n == 0 {
            EMAIL.to_owned()
        } else {
            format!("sweep-{n}@example.test")
        };
        let response = register_from(&fixture, "203.0.113.7", &email).await;
        assert_ne!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "attempt {n} is inside the budget"
        );
    }

    let refused = register_from(&fixture, "203.0.113.7", "one-more@example.test").await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    assert_rate_limited(&refused);

    // Nothing was created by the refused attempt, so the address is still free from elsewhere —
    // and another source has a budget of its own.
    register_from(&fixture, "203.0.113.8", "one-more@example.test")
        .await
        .assert_status(StatusCode::OK);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_ipv6_source_is_limited_per_slash_64() {
    // One host owns a whole /64, so rotating the interface id must not mint a fresh budget.
    let fixture = Fixture::working();
    let limit = capsule_server::counter::budgets::REGISTRATION_SOURCE.limit;

    for n in 0..limit {
        register_from(
            &fixture,
            &format!("2001:db8:1:2::{:x}", n + 1),
            &format!("v6-{n}@example.test"),
        )
        .await
        .assert_status(StatusCode::OK);
    }
    let refused = register_from(&fixture, "2001:db8:1:2::ffff", "v6-more@example.test").await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    assert_rate_limited(&refused);

    // The neighbouring /64 is another source.
    register_from(&fixture, "2001:db8:1:3::1", "v6-more@example.test")
        .await
        .assert_status(StatusCode::OK);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_full_registration_limiter_is_a_429_and_not_an_outage() {
    // A saturated partition is the limiter working as designed: the caller is told to wait, not
    // that the server is broken. Its code is its own, not a spent budget's (#1020).
    let fixture = Fixture::with_counter_ceiling(1);

    register_from(&fixture, "203.0.113.7", "first@example.test")
        .await
        .assert_status(StatusCode::OK);
    let refused = register_from(&fixture, "203.0.113.8", "second@example.test").await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    assert_told_to_wait(&refused, "error.auth.registration_at_capacity");

    fixture.client.assert_conformance();
}

// ===========================================================================================
// PASSWORD_AUTH_DISABLED (#1004)
// ===========================================================================================

#[tokio::test]
async fn an_oidc_only_server_refuses_registration_and_creates_nothing() {
    let fixture = Fixture::without_passwords();
    let body = support::registration("new@example.test", "correct horse battery staple");

    let problem: serde_json::Value = post_json!(fixture.client, "/v1/auth/register", body)
        .assert_status(StatusCode::FORBIDDEN)
        .json();
    assert_eq!(code_of(&problem), "error.auth.password_disabled");

    // Nothing was written: with passwords accepted again, the same address is still free.
    fixture.passwords.set_disabled(false);
    post_json!(fixture.client, "/v1/auth/register", body).assert_status(StatusCode::OK);

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_oidc_only_server_refuses_an_existing_account_its_correct_password() {
    // Every local account is refused, including one created before the switch: there is no
    // break-glass account.
    let fixture = Fixture::without_passwords();

    let problem: serde_json::Value = post_json!(
        fixture.client,
        "/v1/auth/login",
        json!({ "email": EMAIL, "password": PASSWORD })
    )
    .assert_status(StatusCode::FORBIDDEN)
    .json();
    assert_eq!(code_of(&problem), "error.auth.password_disabled");

    let open = fixture
        .sessions
        .sessions_for_user(&user())
        .await
        .expect("store answers");
    assert!(open.is_empty(), "a refused sign-in opens no session");

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_oidc_only_server_refuses_before_the_account_directory_is_asked() {
    // The directory is down, and the answer is still the switch's rather than an outage: the
    // refusal comes before any password reaches a directory, so no Argon2 runs and no account's
    // existence is disclosed.
    let fixture = Fixture::without_passwords();
    fixture.accounts.set_unavailable(true);

    for body in [
        json!({ "email": EMAIL, "password": PASSWORD }),
        json!({ "email": "nobody@example.test", "password": "wrong" }),
    ] {
        let problem: serde_json::Value = post_json!(fixture.client, "/v1/auth/login", body)
            .assert_status(StatusCode::FORBIDDEN)
            .json();
        assert_eq!(code_of(&problem), "error.auth.password_disabled");
    }
    let problem: serde_json::Value = post_json!(
        fixture.client,
        "/v1/auth/register",
        support::registration("x", "short")
    )
    .assert_status(StatusCode::FORBIDDEN)
    .json();
    assert_eq!(
        code_of(&problem),
        "error.auth.password_disabled",
        "refused before the body is validated, so a malformed one learns nothing either"
    );

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_oidc_only_server_refuses_a_password_reauthentication() {
    // A session opened while passwords were accepted cannot present one afterwards.
    let fixture = Fixture::working();
    let pair = login(&fixture).await;
    fixture.passwords.set_disabled(true);

    let problem: serde_json::Value = fixture
        .client
        .post("/v1/auth/reauthenticate")
        .header("accept", "application/json")
        .header("authorization", &format!("Bearer {}", pair.access_token))
        .json(&json!({ "password": PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN)
        .json();
    assert_eq!(code_of(&problem), "error.auth.password_disabled");

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn server_info_says_whether_passwords_are_accepted() {
    for (fixture, disabled) in [
        (Fixture::working(), false),
        (Fixture::without_passwords(), true),
    ] {
        let record: serde_json::Value = fixture
            .client
            .get("/.well-known/capsule/server-info")
            .header("accept", "application/json")
            .send()
            .await
            .assert_status(StatusCode::OK)
            .json();
        assert_eq!(record["auth"]["password_disabled"], json!(disabled));
        // The login endpoint is still published: the route exists, and says why it refuses.
        assert!(record["auth"]["login"].is_string());
        // An OIDC-only record always names where to sign in instead.
        assert!(record["auth"]["oidc"]["authorize"].is_string());

        fixture.client.assert_conformance();
    }
}

#[tokio::test]
async fn refreshes_are_budgeted_per_lineage() {
    let fixture = Fixture::working();
    let mut pair = login(&fixture).await;
    let other = login(&fixture).await;
    for _ in 0..budgets::REFRESH_LINEAGE.limit {
        pair = present_refresh(&fixture, &pair.refresh_token)
            .await
            .assert_status(StatusCode::OK)
            .json();
    }
    let refused = present_refresh(&fixture, &pair.refresh_token).await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    assert!(refused.header("retry-after").is_some());
    assert_eq!(refused.json::<Value>()["code"], "error.auth.rate_limited");

    // Another sign-in of the same account keeps its own, and the refused one lost nothing: its
    // token still works once the window is over.
    present_refresh(&fixture, &other.refresh_token)
        .await
        .assert_status(StatusCode::OK);
    fixture.clock.advance(budgets::REFRESH_LINEAGE.window);
    present_refresh(&fixture, &pair.refresh_token)
        .await
        .assert_status(StatusCode::OK);
}
