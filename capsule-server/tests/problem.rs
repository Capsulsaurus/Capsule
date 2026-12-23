//! Every rejection carries an `error.*` code, including the ones Capsule does not write, and the
//! document says so.
//!
//! Two halves make one contract. The interceptor fills in the member on a framework-rendered
//! problem; the OpenAPI document describes it. Either alone leaves the
//! i18n contract half-built: a code nothing declares is one a generated client cannot reach, and
//! a declaration nothing honours is a lie.
//!
//! The document half is asserted in `src/openapi/tests.rs`, over the emitted document. This file
//! is the wire half — the statuses the *framework* renders, driven over HTTP, because the one
//! thing a document test cannot tell you is whether the server actually sends what it promised.

mod support;

use kynos::http::StatusCode;
use serde_json::json;
use support::Fixture;

/// The `code` an RFC 9457 body publishes.
fn code_of(body: &serde_json::Value) -> &str {
    body.get("code")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("<no code member>")
}

#[tokio::test]
async fn the_frameworks_own_rejections_carry_a_code() {
    // Every one of these is rendered by a type Capsule does not own and cannot add a field to:
    // Kynos's `AuthRejection`, its body-size interceptor, and its `Path` and `Json` extractors.
    // Without a code each would reach a user as untranslatable English.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let pair = fixture.login().await;

    // 401 — no credential at all.
    let unauthenticated: serde_json::Value = fixture
        .client
        .get("/v1/quota")
        .header("accept", "application/problem+json")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED)
        .json();
    assert_eq!(code_of(&unauthenticated), "error.request.unauthenticated");

    // 403 — a valid credential of the wrong kind.
    let forbidden: serde_json::Value = fixture
        .client
        .get("/v1/quota")
        .header("accept", "application/problem+json")
        .header("authorization", &format!("Bearer {}", pair.refresh_token))
        .send()
        .await
        .assert_status(StatusCode::FORBIDDEN)
        .json();
    assert_eq!(code_of(&forbidden), "error.request.forbidden");

    // 400 — a path segment the extractor cannot decode. `%FF` is not valid UTF-8.
    let malformed: serde_json::Value = fixture
        .client
        .get("/v1/blob/%FF")
        .header("accept", "application/problem+json")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST)
        .json();
    assert_eq!(code_of(&malformed), "error.request.malformed");

    // 415 — a body in a media type the operation does not accept.
    let unsupported: serde_json::Value = fixture
        .client
        .post("/v1/auth/login")
        .header("accept", "application/problem+json")
        .body("text/plain", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        .json();
    assert_eq!(
        code_of(&unsupported),
        "error.request.unsupported_media_type"
    );

    // 422 — the right media type, the wrong shape.
    let unprocessable: serde_json::Value = fixture
        .client
        .post("/v1/auth/login")
        .header("accept", "application/problem+json")
        .json(&json!({ "email": 42 }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY)
        .json();
    assert_eq!(code_of(&unprocessable), "error.request.unprocessable");

    fixture.client.assert_conformance();
}

/// **A write forwarded as TLS early data is `425`; a read in early data and a write outside it
/// pass** (design/networking.md, HTTP Transport; RFC 8470 §5.1).
#[tokio::test]
async fn a_write_in_early_data_is_too_early_and_nothing_else_is() {
    let fixture = Fixture::working();
    let bad_login = json!({ "email": support::EMAIL, "password": "wrong" });

    // A gated write and an exempt one alike: the rule is per method, not per group.
    for path in ["/v1/auth/login", "/v1/auth/logout"] {
        let response = fixture
            .client
            .post(path)
            .header("accept", "application/problem+json")
            .header("early-data", "1")
            .json(&bad_login)
            .send()
            .await;
        response.assert_status(StatusCode::TOO_EARLY);
        assert!(
            response.header("x-capsule-protocol-min").is_some(),
            "{path}: the refusal carries the protocol window"
        );
        let body: serde_json::Value = response.json();
        assert_eq!(code_of(&body), "error.request.too_early", "{path}");
    }

    // The same write outside early data reaches its handler.
    let refused: serde_json::Value = fixture
        .client
        .post("/v1/auth/login")
        .header("accept", "application/problem+json")
        .json(&bad_login)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED)
        .json();
    assert_eq!(code_of(&refused), "error.auth.invalid_credentials");

    // A read in early data is let through to its own answer.
    let read: serde_json::Value = fixture
        .client
        .get("/v1/quota")
        .header("accept", "application/problem+json")
        .header("early-data", "1")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED)
        .json();
    assert_eq!(code_of(&read), "error.request.unauthenticated");

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_capsule_rejections_own_code_is_never_replaced() {
    // The property that keeps the interceptor from being able to do damage. A coarse
    // `error.request.*` code overwriting a specific catalog code would replace a diagnosis with
    // a shrug, and it would do it silently — so the interceptor only ever fills a gap.
    let fixture = Fixture::working();

    let invalid: serde_json::Value = fixture
        .client
        .post("/v1/auth/login")
        .header("accept", "application/problem+json")
        .json(&json!({ "email": support::EMAIL, "password": "wrong" }))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED)
        .json();
    assert_eq!(
        code_of(&invalid),
        "error.auth.invalid_credentials",
        "a 401 the handler decided keeps the handler's code, not the framework's"
    );

    fixture.client.assert_conformance();
}

#[tokio::test]
async fn coding_a_problem_does_not_disturb_anything_else_about_it() {
    // The interceptor rewrites a body. This is the case that says it rewrites *only* the body,
    // and only by adding one member: the status, the media type and every other field survive.
    let fixture = Fixture::working();

    let response = fixture
        .client
        .get("/v1/quota")
        .header("accept", "application/problem+json")
        .send()
        .await;
    response.assert_status(StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.header("content-type"),
        Some("application/problem+json"),
        "the media type is untouched, which is what keeps the body's meaning the same"
    );
    assert!(
        response.header("www-authenticate").is_some(),
        "the challenge the operation declares as required is still sent — the reason this is an \
         interceptor and not a second 401 beside the framework's"
    );

    let problem: serde_json::Value = response.json();
    assert_eq!(problem["status"], 401);
    assert_eq!(problem["title"], "Unauthorized");
    assert_eq!(
        problem["detail"], "authentication is required",
        "the English detail stays English, which is the other half of the i18n contract"
    );
    assert_eq!(code_of(&problem), "error.request.unauthenticated");
}

#[tokio::test]
async fn a_body_that_is_not_a_problem_is_never_read() {
    // The guard that keeps ciphertext off the interceptor's path. A `200` is checked by
    // content-type before its body is taken, so a ranged blob delivery is never buffered — and
    // this is the case that fails if the check is ever moved after the take.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;

    let response = fixture
        .client
        .get("/v1/quota")
        .header("accept", "application/json")
        .header("authorization", &bearer)
        .send()
        .await;
    response.assert_status(StatusCode::OK);
    let body: serde_json::Value = response.json();
    assert!(
        body.get("code").is_none(),
        "a successful response is not a problem and must not grow a problem's member"
    );
}

/// H6: a panicking handler answers `500` with a code, the protocol window and the request id,
/// says nothing of the panic, and leaves the server serving.
#[tokio::test]
async fn a_panicking_handler_answers_500_and_the_server_goes_on() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = uuid::Uuid::now_v7();
    let cancel = || {
        fixture
            .client
            .delete(&format!("/v1/upload/{id}"))
            .header("accept", "application/problem+json")
            .header("authorization", &bearer)
            .header("x-capsule-protocol", support::PROTOCOL_VERSION)
            .send()
    };

    fixture.uploads.panic_on_read(true);
    let answered = cancel().await;
    answered.assert_status(StatusCode::INTERNAL_SERVER_ERROR);
    for header in ["x-request-id", "x-capsule-protocol-max"] {
        assert!(answered.header(header).is_some(), "{header} is missing");
    }
    let body: serde_json::Value = answered.json();
    assert_eq!(code_of(&body), "error.request.failed");
    assert!(body["request_id"].is_string());
    assert!(
        !body.to_string().contains("on purpose"),
        "the panic stays in the log: {body}"
    );

    fixture.uploads.panic_on_read(false);
    cancel().await.assert_status(StatusCode::NOT_FOUND);
}
