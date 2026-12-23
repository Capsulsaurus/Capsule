//! The OIDC relying party, over the real wire.
//!
//! `HttpIdentityProvider` is driven against the in-process mock provider in
//! `support::idp`, which serves discovery JSON, a JWK Set and a form-decoding token endpoint
//! that mints EdDSA-signed ID tokens. No network beyond loopback; no container.

mod support;

use std::sync::Arc;

use capsule_server::auth::oidc::{
    AuthorizationRequest, ClaimRejection, DevicePoll, HttpIdentityProvider, IdentityProvider,
    OidcSettings, ProviderError, Redemption, RedirectPolicy, code_challenge, fresh_nonce,
    fresh_state, fresh_verifier,
};
use capsule_server::store::memory::ManualClock;
use capsule_server::store::{AuthorizationCode, OidcNonce, PkceVerifier};
use jiff::SignedDuration;
use support::idp::{CLIENT_ID, DeviceApproval, Grant, MockIdp, Tamper};

const REDIRECT: &str = "http://127.0.0.1:4242/callback";

/// A clock the test drives, started at the wall clock: the mock provider mints `iat`/`exp` from
/// real time, and a relying party judging them from the epoch would refuse every token as not
/// yet valid.
fn wall_clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(jiff::Timestamp::now()))
}

/// A relying party over `idp`, on a clock the test drives.
fn relying_party(idp: &MockIdp, clock: Arc<ManualClock>) -> HttpIdentityProvider {
    HttpIdentityProvider::new(
        OidcSettings {
            issuer: idp.issuer(),
            client_id: CLIENT_ID.to_owned(),
            client_secret: None,
            redirects: RedirectPolicy::new(None, true),
        },
        HttpIdentityProvider::http_client(&[]).expect("the client builds"),
        clock,
    )
}

/// A relying party over `idp` trusting `roots` beyond the public ones.
fn relying_party_trusting(
    idp: &MockIdp,
    clock: Arc<ManualClock>,
    roots: &[reqwest::Certificate],
) -> HttpIdentityProvider {
    HttpIdentityProvider::new(
        OidcSettings {
            issuer: idp.issuer(),
            client_id: CLIENT_ID.to_owned(),
            client_secret: None,
            redirects: RedirectPolicy::new(None, true),
        },
        HttpIdentityProvider::http_client(roots).expect("the client builds"),
        clock,
    )
}

/// One begun ceremony: what the relying party sent, and what it holds.
struct Ceremony {
    url: reqwest::Url,
    nonce: OidcNonce,
    verifier: PkceVerifier,
}

async fn begin(rp: &HttpIdentityProvider) -> Ceremony {
    begin_as(rp, false).await
}

async fn begin_as(rp: &HttpIdentityProvider, reauthenticate: bool) -> Ceremony {
    let state = fresh_state();
    let nonce = fresh_nonce();
    let verifier = fresh_verifier();
    let challenge = code_challenge(&verifier);
    let url = rp
        .authorization_url(&AuthorizationRequest {
            redirect_uri: REDIRECT,
            state: &state,
            nonce: &nonce,
            code_challenge: &challenge,
            reauthenticate,
        })
        .await
        .expect("the provider answers");
    Ceremony {
        url: reqwest::Url::parse(&url).expect("a URL"),
        nonce,
        verifier,
    }
}

fn query(url: &reqwest::Url, name: &str) -> String {
    url.query_pairs().find(|(k, _)| k == name).map_or_else(
        || panic!("the authorization URL carries {name}"),
        |(_, v)| v.into_owned(),
    )
}

/// A grant the provider will mint a conforming token for, from what the ceremony sent it.
fn grant_for(ceremony: &Ceremony, tamper: Tamper) -> Grant {
    Grant {
        code_challenge: query(&ceremony.url, "code_challenge"),
        nonce: query(&ceremony.url, "nonce"),
        redirect_uri: query(&ceremony.url, "redirect_uri"),
        subject: "subject-1".to_owned(),
        email: Some("somebody@example.test".to_owned()),
        tamper,
    }
}

async fn redeem(
    rp: &HttpIdentityProvider,
    ceremony: &Ceremony,
    code: &str,
) -> Result<capsule_server::auth::oidc::VerifiedIdentity, ProviderError> {
    let code = AuthorizationCode::new(code);
    rp.redeem(&Redemption {
        code: &code,
        verifier: &ceremony.verifier,
        redirect_uri: REDIRECT,
        nonce: &ceremony.nonce,
    })
    .await
}

#[tokio::test]
async fn the_authorization_url_carries_the_whole_request_and_discovery_is_fetched_once() {
    let idp = MockIdp::start().await;
    let rp = relying_party(&idp, wall_clock());

    let first = begin(&rp).await;
    assert_eq!(first.url.path(), "/idp/authorize");
    assert_eq!(query(&first.url, "response_type"), "code");
    assert_eq!(query(&first.url, "client_id"), CLIENT_ID);
    assert_eq!(query(&first.url, "redirect_uri"), REDIRECT);
    assert_eq!(query(&first.url, "scope"), "openid email");
    assert_eq!(query(&first.url, "code_challenge_method"), "S256");
    assert_eq!(
        query(&first.url, "code_challenge"),
        code_challenge(&first.verifier)
    );
    assert_eq!(query(&first.url, "nonce"), first.nonce.as_str());
    assert!(!query(&first.url, "state").is_empty());
    // `max_age` is what makes `auth_time` a required claim of the token (OIDC Core §3.1.2.1). An
    // ordinary sign-in names one no cookie outlives, so nobody is asked again for signing in.
    let ordinary: u64 = query(&first.url, "max_age").parse().expect("seconds");
    assert!(ordinary > 24 * 3600, "{ordinary}");

    let second = begin_as(&rp, true).await;
    assert_eq!(
        query(&second.url, "max_age"),
        "0",
        "a re-authentication asks whatever the provider's cookie says"
    );
    assert_eq!(
        idp.discovery_hits(),
        1,
        "the discovery document is cached across ceremonies"
    );
}

#[tokio::test]
async fn a_redirect_the_policy_refuses_costs_no_round_trip() {
    let idp = MockIdp::start().await;
    let rp = relying_party(&idp, wall_clock());
    let state = fresh_state();
    let nonce = fresh_nonce();
    let error = rp
        .authorization_url(&AuthorizationRequest {
            redirect_uri: "https://evil.example.test/cb",
            state: &state,
            nonce: &nonce,
            code_challenge: "x",
            reauthenticate: false,
        })
        .await
        .expect_err("refused");
    assert!(
        matches!(error, ProviderError::RedirectRefused { .. }),
        "{error:?}"
    );
    assert_eq!(idp.discovery_hits(), 0);
}

#[tokio::test]
async fn a_provider_that_is_down_is_unavailable_not_a_refusal() {
    let idp = MockIdp::start().await;
    idp.set_discovery_down(true);
    let rp = relying_party(&idp, wall_clock());
    let state = fresh_state();
    let nonce = fresh_nonce();
    let error = rp
        .authorization_url(&AuthorizationRequest {
            redirect_uri: REDIRECT,
            state: &state,
            nonce: &nonce,
            code_challenge: "x",
            reauthenticate: false,
        })
        .await
        .expect_err("unavailable");
    assert!(
        matches!(error, ProviderError::Unavailable { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_conforming_exchange_yields_the_identity_over_a_real_form_post() {
    let idp = MockIdp::start().await;
    let rp = relying_party(&idp, wall_clock());
    let ceremony = begin(&rp).await;
    let code = idp.grant(grant_for(&ceremony, Tamper::None));

    let identity = redeem(&rp, &ceremony, &code).await.expect("verifies");
    assert_eq!(identity.issuer, idp.issuer());
    assert_eq!(identity.subject, "subject-1");
    assert_eq!(identity.email.as_deref(), Some("somebody@example.test"));
    assert!(identity.email_verified);
    let said = identity.auth_time.expect("the token carries auth_time");
    let age = jiff::Timestamp::now().as_second() - said.as_second();
    assert!(
        (support::idp::AUTHENTICATED_AGO..support::idp::AUTHENTICATED_AGO + 60).contains(&age),
        "{age}"
    );
    assert_eq!(idp.token_hits(), 1);
    assert_eq!(idp.jwks_hits(), 1, "the key set is fetched on first use");

    // A second ceremony: the key set is reused, and the provider's single-use code is spent.
    let again = begin(&rp).await;
    let code = idp.grant(grant_for(&again, Tamper::None));
    redeem(&rp, &again, &code).await.expect("verifies");
    assert_eq!(idp.jwks_hits(), 1, "a known kid needs no refetch");
    let replay = redeem(&rp, &again, &code).await.expect_err("spent");
    assert!(
        matches!(replay, ProviderError::ExchangeRefused { .. }),
        "{replay:?}"
    );
}

#[tokio::test]
async fn a_wrong_verifier_is_refused_at_the_token_endpoint() {
    let idp = MockIdp::start().await;
    let rp = relying_party(&idp, wall_clock());
    let ceremony = begin(&rp).await;
    let code = idp.grant(grant_for(&ceremony, Tamper::None));

    // The relying party redeems with a verifier from *another* ceremony: the S256 challenge the
    // provider holds does not match, and the exchange — not the token — is what fails.
    let other = Ceremony {
        url: ceremony.url.clone(),
        nonce: ceremony.nonce.clone(),
        verifier: fresh_verifier(),
    };
    let error = redeem(&rp, &other, &code).await.expect_err("refused");
    match error {
        ProviderError::ExchangeRefused { detail } => assert!(detail.contains("PKCE"), "{detail}"),
        other => panic!("expected an exchange refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn a_rotated_key_is_fetched_once_and_then_trusted() {
    let idp = MockIdp::start().await;
    let clock = wall_clock();
    let rp = relying_party(&idp, clock.clone());

    let first = begin(&rp).await;
    let code = idp.grant(grant_for(&first, Tamper::None));
    redeem(&rp, &first, &code).await.expect("verifies under k1");
    assert_eq!(idp.jwks_hits(), 1);

    // A rotation happens minutes after the last fetch, not inside the refetch floor.
    clock.advance(SignedDuration::from_secs(61));
    idp.rotate("k2");
    let second = begin(&rp).await;
    let code = idp.grant(grant_for(&second, Tamper::None));
    redeem(&rp, &second, &code)
        .await
        .expect("an unknown kid triggers one refetch, and then verifies");
    assert_eq!(idp.jwks_hits(), 2);

    let third = begin(&rp).await;
    let code = idp.grant(grant_for(&third, Tamper::None));
    redeem(&rp, &third, &code).await.expect("k2 is now known");
    assert_eq!(idp.jwks_hits(), 2, "no refetch for a key already cached");
}

#[tokio::test]
async fn an_unpublished_key_is_refetched_once_refused_and_then_floored() {
    let idp = MockIdp::start().await;
    let clock = wall_clock();
    let rp = relying_party(&idp, clock.clone());

    let warm = begin(&rp).await;
    let code = idp.grant(grant_for(&warm, Tamper::None));
    redeem(&rp, &warm, &code).await.expect("verifies");
    assert_eq!(idp.jwks_hits(), 1);
    clock.advance(SignedDuration::from_secs(61));

    // A token signed by a key the provider never published: one refetch, still unknown, refused.
    let forged = begin(&rp).await;
    let code = idp.grant(grant_for(&forged, Tamper::UnpublishedKey));
    let error = redeem(&rp, &forged, &code).await.expect_err("refused");
    assert!(
        matches!(
            error,
            ProviderError::TokenRejected(ClaimRejection::UnknownKey { .. })
        ),
        "{error:?}"
    );
    assert_eq!(idp.jwks_hits(), 2);

    // Inside the floor, a second forged kid is refused **without** another fetch.
    let forged = begin(&rp).await;
    let code = idp.grant(grant_for(&forged, Tamper::UnpublishedKey));
    let error = redeem(&rp, &forged, &code).await.expect_err("refused");
    assert!(
        matches!(
            error,
            ProviderError::TokenRejected(ClaimRejection::UnknownKey { .. })
        ),
        "{error:?}"
    );
    assert_eq!(idp.jwks_hits(), 2, "the floor held");

    // Past the floor, the evidence is honoured again.
    clock.advance(SignedDuration::from_secs(61));
    let forged = begin(&rp).await;
    let code = idp.grant(grant_for(&forged, Tamper::UnpublishedKey));
    let _ = redeem(&rp, &forged, &code).await.expect_err("refused");
    assert_eq!(idp.jwks_hits(), 3);
}

#[tokio::test]
async fn every_tampered_token_is_refused_with_its_own_reason() {
    let idp = MockIdp::start().await;
    let rp = relying_party(&idp, wall_clock());

    idp.publish_oct_key("k-oct");

    /// Whether a rejection is the one a tamper should produce.
    type Expected = fn(&ClaimRejection) -> bool;
    let cases: [(Tamper, Expected); 7] = [
        (Tamper::BadSignature, |r| {
            matches!(r, ClaimRejection::Signature)
        }),
        (Tamper::OctKey, |r| {
            matches!(r, ClaimRejection::UnusableKey { .. })
        }),
        (
            Tamper::Issuer("https://somebody-else.test".to_owned()),
            |r| matches!(r, ClaimRejection::Issuer { .. }),
        ),
        (Tamper::Audience("another-client".to_owned()), |r| {
            matches!(r, ClaimRejection::Audience)
        }),
        (Tamper::Expired, |r| {
            matches!(r, ClaimRejection::Expired { .. })
        }),
        (
            Tamper::Nonce("a-nonce-from-another-ceremony".to_owned()),
            |r| matches!(r, ClaimRejection::Nonce),
        ),
        (Tamper::AlgNone, |r| {
            matches!(
                r,
                ClaimRejection::Malformed { .. } | ClaimRejection::AlgorithmRefused { .. }
            )
        }),
    ];
    for (tamper, expected) in cases {
        let ceremony = begin(&rp).await;
        let code = idp.grant(grant_for(&ceremony, tamper.clone()));
        match redeem(&rp, &ceremony, &code).await {
            Err(ProviderError::TokenRejected(reason)) => {
                assert!(expected(&reason), "{tamper:?} was refused as {reason:?}");
            }
            other => panic!("{tamper:?} was not refused as a token rejection: {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_provider_behind_a_private_ca_is_reached_only_with_its_bundle() {
    // The enterprise case `OIDC_CA_BUNDLE` exists for: the provider's certificate chains to a
    // CA no public root store knows.
    let idp = MockIdp::start_tls().await;
    assert!(idp.issuer().starts_with("https://127.0.0.1:"));

    // Without the bundle the handshake fails, and it fails as the provider being unreachable —
    // not as a token or exchange refusal.
    let untrusting = relying_party(&idp, wall_clock());
    let state = fresh_state();
    let nonce = fresh_nonce();
    let error = untrusting
        .authorization_url(&AuthorizationRequest {
            redirect_uri: REDIRECT,
            state: &state,
            nonce: &nonce,
            code_challenge: "x",
            reauthenticate: false,
        })
        .await
        .expect_err("refused at the handshake");
    assert!(
        matches!(error, ProviderError::Unavailable { .. }),
        "{error:?}"
    );
    assert_eq!(idp.discovery_hits(), 0, "nothing reached the provider");

    // With it, the whole handshake round-trips over TLS.
    let roots = reqwest::Certificate::from_pem_bundle(idp.ca_pem().as_bytes()).expect("a bundle");
    assert_eq!(roots.len(), 1);
    let trusting = relying_party_trusting(&idp, wall_clock(), &roots);
    let ceremony = begin(&trusting).await;
    let code = idp.grant(grant_for(&ceremony, Tamper::None));
    let identity = redeem(&trusting, &ceremony, &code)
        .await
        .expect("verifies over TLS");
    assert_eq!(identity.subject, "subject-1");
}

#[tokio::test]
async fn a_key_set_older_than_an_hour_is_read_again_without_evidence() {
    // A revoked key never produces the unknown-kid evidence; the ceiling is what retires it.
    let idp = MockIdp::start().await;
    let clock = wall_clock();
    let rp = relying_party(&idp, clock.clone());

    let first = begin(&rp).await;
    let code = idp.grant(grant_for(&first, Tamper::None));
    redeem(&rp, &first, &code).await.expect("verifies");
    assert_eq!(idp.jwks_hits(), 1);

    clock.advance(SignedDuration::from_mins(59));
    let second = begin(&rp).await;
    let code = idp.grant(grant_for(&second, Tamper::None));
    redeem(&rp, &second, &code).await.expect("verifies");
    assert_eq!(idp.jwks_hits(), 1, "inside the ceiling the set is trusted");

    clock.advance(SignedDuration::from_mins(2));
    let third = begin(&rp).await;
    let code = idp.grant(grant_for(&third, Tamper::None));
    redeem(&rp, &third, &code).await.expect("verifies");
    assert_eq!(idp.jwks_hits(), 2, "past the ceiling it is read again");
}

#[tokio::test]
async fn a_nonce_from_another_ceremony_is_refused_even_when_the_provider_echoes_it() {
    // The provider echoes whatever nonce the authorization request carried; here the relying
    // party redeems with a *different* pending record's nonce, which is what a code stolen from
    // one ceremony and replayed into another looks like from the callback.
    let idp = MockIdp::start().await;
    let rp = relying_party(&idp, wall_clock());
    let ceremony = begin(&rp).await;
    let code = idp.grant(grant_for(&ceremony, Tamper::None));
    let other = Ceremony {
        url: ceremony.url.clone(),
        nonce: fresh_nonce(),
        verifier: ceremony.verifier.clone(),
    };
    let error = redeem(&rp, &other, &code).await.expect_err("refused");
    assert!(
        matches!(error, ProviderError::TokenRejected(ClaimRejection::Nonce)),
        "{error:?}"
    );
}

// ===========================================================================================
// The device authorization grant (RFC 8628, issue #635), over the real wire
// ===========================================================================================

/// A conforming device approval for `subject-1`.
fn approval(tamper: Tamper) -> DeviceApproval {
    DeviceApproval {
        subject: "subject-1".to_owned(),
        email: Some("somebody@example.test".to_owned()),
        tamper,
    }
}

#[tokio::test]
async fn a_device_code_is_requested_with_the_client_and_the_scopes() {
    let idp = MockIdp::start().await;
    let rp = relying_party(&idp, wall_clock());

    let device = rp
        .begin_device()
        .await
        .expect("the provider offers the grant");
    assert!(device.device_code.as_str().starts_with("device-"));
    assert!(device.user_code.starts_with("USER-"));
    assert_eq!(device.verification_uri, format!("{}/device", idp.issuer()));
    assert_eq!(
        device.verification_uri_complete,
        Some(format!(
            "{}/device?user_code={}",
            idp.issuer(),
            device.user_code
        ))
    );
    assert_eq!(device.expires_in, SignedDuration::from_secs(600));
    assert_eq!(device.interval, SignedDuration::from_secs(5));
    assert_eq!(idp.device_hits(), 1);

    idp.set_device_interval(None);
    assert_eq!(
        rp.begin_device().await.expect("offered").interval,
        capsule_server::store::DEVICE_POLL_FLOOR,
        "no interval is RFC 8628 §3.2's five seconds"
    );
}

#[tokio::test]
async fn a_provider_without_the_grant_is_a_typed_refusal_that_costs_no_request() {
    let idp = MockIdp::start().await;
    idp.set_device_offered(false);
    let rp = relying_party(&idp, wall_clock());
    let error = rp.begin_device().await.expect_err("not offered");
    assert!(
        matches!(error, ProviderError::DeviceUnsupported { .. }),
        "{error:?}"
    );
    assert_eq!(
        idp.device_hits(),
        0,
        "nothing was asked of an absent endpoint"
    );

    // An endpoint that refuses this client is the same refusal: configuration, not an outage.
    let idp = MockIdp::start().await;
    let rp = relying_party(&idp, wall_clock());
    for error_member in ["unauthorized_client", "unsupported_grant_type"] {
        idp.set_device_refusal(Some((400, error_member)));
        match rp.begin_device().await.expect_err("refused") {
            ProviderError::DeviceUnsupported { detail } => {
                assert!(detail.contains(error_member), "{detail}");
            }
            other => panic!("expected {error_member} to be unsupported, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn any_other_device_endpoint_refusal_is_an_outage_not_an_unsupported_grant() {
    let idp = MockIdp::start().await;
    let rp = relying_party(&idp, wall_clock());
    // A throttle, a malformed request, a bad client credential, or a 4xx with no `error` member
    // is the provider failing this one request: none says it never runs the grant for us.
    for (status, error_member) in [
        (429, ""),
        (429, "slow_down"),
        (400, "invalid_request"),
        (401, "invalid_client"),
        (400, "invalid_scope"),
        (403, ""),
    ] {
        idp.set_device_refusal(Some((status, error_member)));
        let error = rp.begin_device().await.expect_err("refused");
        assert!(
            matches!(error, ProviderError::Unavailable { .. }),
            "{status} {error_member:?} should be an outage, got {error:?}"
        );
    }
}

#[tokio::test]
async fn every_device_poll_answer_maps_to_its_own_outcome() {
    let idp = MockIdp::start().await;
    let rp = relying_party(&idp, wall_clock());
    let device = rp.begin_device().await.expect("offered");
    let code = &device.device_code;

    assert_eq!(rp.poll_device(code).await, Ok(DevicePoll::Pending));
    idp.slow_down_device(code.as_str());
    assert_eq!(rp.poll_device(code).await, Ok(DevicePoll::SlowDown));
    assert_eq!(
        rp.poll_device(code).await,
        Ok(DevicePoll::Pending),
        "a slow_down is answered once"
    );
    idp.approve_device(code.as_str(), approval(Tamper::None));
    match rp.poll_device(code).await.expect("approved") {
        DevicePoll::Verified(identity) => {
            assert_eq!(identity.issuer, idp.issuer());
            assert_eq!(identity.subject, "subject-1");
            assert_eq!(identity.email.as_deref(), Some("somebody@example.test"));
        }
        other => panic!("expected an identity, got {other:?}"),
    }
    let spent = rp.poll_device(code).await.expect_err("spent");
    assert!(
        matches!(spent, ProviderError::ExchangeRefused { .. }),
        "a collected device code is spent at the provider: {spent:?}"
    );

    let denied = rp.begin_device().await.expect("offered");
    idp.deny_device(denied.device_code.as_str());
    assert_eq!(
        rp.poll_device(&denied.device_code).await,
        Ok(DevicePoll::Denied)
    );
    let expired = rp.begin_device().await.expect("offered");
    idp.expire_device(expired.device_code.as_str());
    assert_eq!(
        rp.poll_device(&expired.device_code).await,
        Ok(DevicePoll::Expired)
    );
}

#[tokio::test]
async fn a_device_token_is_verified_by_every_check_but_carries_no_nonce() {
    let idp = MockIdp::start().await;
    let rp = relying_party(&idp, wall_clock());

    // A token carrying a nonce was minted for an authorization request, not this grant.
    let device = rp.begin_device().await.expect("offered");
    idp.approve_device(
        device.device_code.as_str(),
        approval(Tamper::Nonce("a-nonce-from-somewhere".to_owned())),
    );
    assert_eq!(
        rp.poll_device(&device.device_code).await,
        Err(ProviderError::TokenRejected(ClaimRejection::Nonce))
    );

    for (tamper, expected) in [
        (
            Tamper::Audience("someone-else".to_owned()),
            ClaimRejection::Audience,
        ),
        (
            Tamper::Issuer("https://somebody-else.test".to_owned()),
            ClaimRejection::Issuer {
                found: "https://somebody-else.test".to_owned(),
            },
        ),
    ] {
        let device = rp.begin_device().await.expect("offered");
        idp.approve_device(device.device_code.as_str(), approval(tamper));
        assert_eq!(
            rp.poll_device(&device.device_code).await,
            Err(ProviderError::TokenRejected(expected))
        );
    }
    let device = rp.begin_device().await.expect("offered");
    idp.approve_device(device.device_code.as_str(), approval(Tamper::BadSignature));
    assert!(matches!(
        rp.poll_device(&device.device_code).await,
        Err(ProviderError::TokenRejected(_))
    ));
}

// ===========================================================================================
// The routes, over the fixture
// ===========================================================================================

use capsule_server::auth::oidc::VerifiedIdentity;
use capsule_server::counter::{CounterKey, CounterStore as _, Verdict, budgets};
use capsule_server::routes::auth::TokenResponse;
use capsule_server::store::{AuthStateStore, Clock as _, OIDC_AUTHORIZATION_TTL};
use kynos::http::StatusCode;
use serde_json::{Value, json};
use support::{Fixture, GOOD_CODE};

/// The `error.*` code an RFC 9457 problem body publishes as its `code` extension member.
fn code_of(body: &Value) -> &str {
    body.get("code")
        .and_then(Value::as_str)
        .unwrap_or("<no code member>")
}

/// Begin a ceremony through the route and return its body.
async fn authorize(fixture: &Fixture, redirect_uri: &str) -> Value {
    fixture.refill_sources().await;
    fixture
        .client
        .post("/v1/auth/oidc/authorize")
        .header("accept", "application/json")
        .json(&support::oidc_authorize_body(redirect_uri))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json()
}

/// Present `state` and `code` to the callback, with the advisory fields a client may add.
///
/// The suite client's binding is presented unless `body` names a `binding_verifier` of its own,
/// so a test of the binding says what it presents and every other test reads as before.
async fn callback(fixture: &Fixture, mut body: Value) -> kynos::test::TestResponse {
    if let Some(fields) = body.as_object_mut() {
        fields
            .entry("binding_verifier")
            .or_insert_with(|| json!(support::OIDC_BINDING));
    }
    fixture
        .client
        .post("/v1/auth/oidc/callback")
        .header("accept", "application/json")
        .json(&body)
        .send()
        .await
}

#[tokio::test]
async fn a_begun_ceremony_publishes_the_url_the_state_and_its_deadline() {
    let fixture = Fixture::working();
    let body = authorize(&fixture, REDIRECT).await;

    let state = body["state"].as_str().expect("a state");
    assert!(!state.is_empty());
    let url = body["authorization_url"].as_str().expect("a URL");
    assert!(url.contains(state), "the URL carries the state: {url}");
    assert_eq!(
        body["expires_by"],
        u64::try_from((fixture.clock.now() + OIDC_AUTHORIZATION_TTL).as_second())
            .expect("positive"),
        "the deadline is the store's TTL from now, absolute"
    );

    // The double saw exactly one request, carrying the admitted redirect and an S256 challenge.
    let requests = fixture.idp.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].redirect_uri, REDIRECT);
    assert_eq!(requests[0].state, state);
    assert_eq!(requests[0].code_challenge.len(), 43);
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_callback_opens_a_session_exactly_as_a_password_login_does() {
    let fixture = Fixture::working();
    let begun = authorize(&fixture, REDIRECT).await;

    let body: TokenResponse = callback(
        &fixture,
        json!({
            "state": begun["state"],
            "code": GOOD_CODE,
            "cohort_hash": "a-physical-phone",
            "device_id": "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e6f",
        }),
    )
    .await
    .assert_status(StatusCode::OK)
    .json();
    assert_eq!(body.token_type, "Bearer");

    // The token names a session the store holds, with the advisory provenance recorded.
    let verified = fixture
        .tokens
        .verify(&body.access_token, capsule_server::auth::TokenKind::Access)
        .expect("the server's own signer reads it");
    let open = fixture
        .sessions
        .sessions_for_user(&verified.user)
        .await
        .expect("store answers");
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].cohort_hash.as_deref(), Some("a-physical-phone"));
    assert!(open[0].device_id.is_some());

    // A second sign-in for the same `(issuer, subject)` is the **same** account.
    let again = authorize(&fixture, REDIRECT).await;
    let second: TokenResponse = callback(
        &fixture,
        json!({ "state": again["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::OK)
    .json();
    let second = fixture
        .tokens
        .verify(
            &second.access_token,
            capsule_server::auth::TokenKind::Access,
        )
        .expect("verifies");
    assert_eq!(second.user, verified.user);
    // The first sign-in created the account, so its log opens with the registration; the
    // second linked the same account and records only its sign-in.
    assert_eq!(
        fixture.activity_kinds(&verified.user).await,
        [
            capsule_server::activity::ActivityKind::SignInOidc,
            capsule_server::activity::ActivityKind::SignInOidc,
            capsule_server::activity::ActivityKind::AccountRegistered
        ]
    );

    // And the pair refreshes, which is the acceptance test's "immediately usable".
    fixture
        .client
        .post("/v1/auth/refresh")
        .header("accept", "application/json")
        .json(&json!({ "refresh_token": body.refresh_token }))
        .send()
        .await
        .assert_status(StatusCode::OK);
    fixture.client.assert_conformance();
}

// -------------------------------------------------------------------------------------------
// Freshness (issue #1540): what a provider sign-in proves, and how a session proves it again.
// -------------------------------------------------------------------------------------------

/// Sign in through the double and return the pair.
async fn sign_in(fixture: &Fixture) -> TokenResponse {
    let begun = authorize(fixture, REDIRECT).await;
    callback(
        fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::OK)
    .json()
}

/// Ask for an enrollment code: the freshness gate, as a client meets it.
async fn enroll(fixture: &Fixture, access_token: &str, expect: StatusCode) {
    fixture
        .client
        .post("/v1/auth/devices/enroll")
        .header("authorization", &format!("Bearer {access_token}"))
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(expect);
}

/// Begin a re-authentication and present its callback.
async fn reauthenticate(fixture: &Fixture, access_token: &str) -> kynos::test::TestResponse {
    let begun = begin_reauthentication(fixture, access_token).await;
    callback(
        fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
}

async fn begin_reauthentication(fixture: &Fixture, access_token: &str) -> Value {
    fixture
        .client
        .post("/v1/auth/oidc/reauthenticate")
        .header("authorization", &format!("Bearer {access_token}"))
        .header("accept", "application/json")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json()
}

#[tokio::test]
async fn a_provider_sign_in_is_fresh_only_when_the_token_proves_it() {
    let fixture = Fixture::working();
    let now = fixture.clock.now();

    // The provider answered from a cookie, and says so.
    fixture
        .idp
        .set_auth_time(Some(now - SignedDuration::from_hours(3)));
    let stale = sign_in(&fixture).await;
    enroll(&fixture, &stale.access_token, StatusCode::FORBIDDEN).await;

    // The provider says nothing: never taken for the callback's own instant.
    fixture.idp.set_auth_time(None);
    let silent = sign_in(&fixture).await;
    enroll(&fixture, &silent.access_token, StatusCode::FORBIDDEN).await;
    let sessions: Value = fixture
        .client
        .get("/v1/auth/devices")
        .header("authorization", &format!("Bearer {}", silent.access_token))
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let current = sessions["sessions"]
        .as_array()
        .expect("sessions")
        .iter()
        .find(|session| session["current"] == json!(true))
        .expect("this one");
    assert!(
        current.get("authenticated_at").is_none(),
        "no instant is shown where none is known: {current}"
    );

    // The person typed a password at the provider a moment ago.
    fixture
        .idp
        .set_auth_time(Some(now - SignedDuration::from_secs(20)));
    let proved = sign_in(&fixture).await;
    enroll(&fixture, &proved.access_token, StatusCode::OK).await;
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_auth_time_from_the_future_is_no_older_than_now() {
    // A provider clock that runs ahead must not buy a session a window longer than the policy's.
    let fixture = Fixture::working();
    fixture
        .idp
        .set_auth_time(Some(fixture.clock.now() + SignedDuration::from_hours(5)));
    let signed = sign_in(&fixture).await;
    fixture.clock.advance(SignedDuration::from_mins(6));
    enroll(&fixture, &signed.access_token, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn reauthenticating_refreshes_the_session_that_asked_and_opens_nothing() {
    let fixture = Fixture::working();
    let signed = sign_in(&fixture).await;
    enroll(&fixture, &signed.access_token, StatusCode::FORBIDDEN).await;

    let begun = begin_reauthentication(&fixture, &signed.access_token).await;
    assert!(
        fixture.idp.requests().last().expect("asked").reauthenticate,
        "the provider is told to ask the person again"
    );
    // The access token turns over while the person is at the provider.
    let rotated: TokenResponse = fixture
        .client
        .post("/v1/auth/refresh")
        .header("accept", "application/json")
        .json(&json!({ "refresh_token": signed.refresh_token }))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    fixture.idp.set_auth_time(Some(fixture.clock.now()));
    callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::NO_CONTENT);

    enroll(&fixture, &rotated.access_token, StatusCode::OK).await;
    let user = fixture
        .tokens
        .verify(
            &rotated.access_token,
            capsule_server::auth::TokenKind::Access,
        )
        .expect("verifies")
        .user;
    assert_eq!(
        fixture
            .sessions
            .sessions_for_user(&user)
            .await
            .expect("store answers")
            .len(),
        1,
        "a re-authentication opens no session"
    );
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_reauthentication_that_proves_nothing_changes_nothing() {
    let fixture = Fixture::working();
    let signed = sign_in(&fixture).await;
    let now = fixture.clock.now();

    // A provider that ignored `max_age=0`, whether it says so or not.
    for auth_time in [None, Some(now - SignedDuration::from_hours(1))] {
        fixture.idp.set_auth_time(auth_time);
        let refused: Value = reauthenticate(&fixture, &signed.access_token)
            .await
            .assert_status(StatusCode::FORBIDDEN)
            .json();
        assert_eq!(code_of(&refused), "error.auth.oidc_not_reauthenticated");
    }

    // Somebody else at the same provider, holding this session's token: a fresh credential, and
    // not this account's.
    fixture.idp.set_identity(VerifiedIdentity {
        issuer: "https://idp.test".to_owned(),
        subject: "the-thief".to_owned(),
        email: Some("thief@example.test".to_owned()),
        email_verified: true,
        auth_time: Some(now),
    });
    let refused: Value = reauthenticate(&fixture, &signed.access_token)
        .await
        .assert_status(StatusCode::FORBIDDEN)
        .json();
    assert_eq!(code_of(&refused), "error.auth.oidc_not_reauthenticated");

    enroll(&fixture, &signed.access_token, StatusCode::FORBIDDEN).await;
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_reauthentication_outlived_by_its_session_opens_nothing() {
    let fixture = Fixture::working();
    let signed = sign_in(&fixture).await;
    let begun = begin_reauthentication(&fixture, &signed.access_token).await;
    fixture
        .client
        .post("/v1/auth/logout")
        .header("authorization", &format!("Bearer {}", signed.access_token))
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture.idp.set_auth_time(Some(fixture.clock.now()));
    let refused: Value = callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();
    assert_eq!(code_of(&refused), "error.auth.oidc_state_invalid");
}

#[tokio::test]
async fn a_second_factor_does_not_make_an_old_provider_sign_in_fresh() {
    let fixture = Fixture::working();
    fixture.idp.set_auth_time(Some(fixture.clock.now()));
    let first = sign_in(&fixture).await;
    let user = fixture
        .tokens
        .verify(&first.access_token, capsule_server::auth::TokenKind::Access)
        .expect("verifies")
        .user;
    let bearer = format!("Bearer {}", first.access_token);
    fixture
        .client
        .post("/v1/auth/totp/enroll")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);
    fixture
        .client
        .post("/v1/auth/totp/verify-enrollment")
        .header("authorization", &bearer)
        .json(&json!({ "totp_code": support::totp_code(&fixture, &user) }))
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    for (auth_time, expect) in [
        (None, StatusCode::FORBIDDEN),
        (Some(SignedDuration::from_hours(1)), StatusCode::FORBIDDEN),
        (Some(SignedDuration::ZERO), StatusCode::OK),
    ] {
        fixture.clock.advance(SignedDuration::from_mins(1));
        fixture
            .idp
            .set_auth_time(auth_time.map(|ago| fixture.clock.now() - ago));
        let begun = authorize(&fixture, REDIRECT).await;
        let challenge: Value = callback(
            &fixture,
            json!({ "state": begun["state"], "code": GOOD_CODE }),
        )
        .await
        .assert_status(StatusCode::ACCEPTED)
        .json();
        let signed: TokenResponse = fixture
            .client
            .post("/v1/auth/login/verify-totp")
            .header("accept", "application/json")
            .json(&json!({
                "mfa_token": challenge["mfa_token"],
                "totp_code": support::totp_code(&fixture, &user),
            }))
            .send()
            .await
            .assert_status(StatusCode::OK)
            .json();
        enroll(&fixture, &signed.access_token, expect).await;
    }
}

#[tokio::test]
async fn a_replayed_state_is_refused_and_so_is_an_expired_one() {
    let fixture = Fixture::working();
    let begun = authorize(&fixture, REDIRECT).await;
    callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::OK);

    let replayed: Value = callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();
    assert_eq!(code_of(&replayed), "error.auth.oidc_state_invalid");

    let stale = authorize(&fixture, REDIRECT).await;
    fixture.clock.advance(OIDC_AUTHORIZATION_TTL);
    let expired: Value = callback(
        &fixture,
        json!({ "state": stale["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();
    assert_eq!(code_of(&expired), "error.auth.oidc_state_invalid");

    let unknown: Value = callback(
        &fixture,
        json!({ "state": "never-issued", "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();
    assert_eq!(code_of(&unknown), "error.auth.oidc_state_invalid");
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_failed_callback_burns_the_state_too() {
    // A ceremony that survived a failed callback would be one an attacker could retry a stolen
    // code against; the state is consumed whatever the provider says next.
    let fixture = Fixture::working();
    let begun = authorize(&fixture, REDIRECT).await;
    let refused: Value = callback(
        &fixture,
        json!({ "state": begun["state"], "code": "not-the-code" }),
    )
    .await
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();
    assert_eq!(code_of(&refused), "error.auth.oidc_exchange_failed");

    let retried: Value = callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();
    assert_eq!(code_of(&retried), "error.auth.oidc_state_invalid");
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_refused_token_is_one_code_on_the_wire() {
    let fixture = Fixture::working();
    fixture.idp.set_token_rejected(true);
    let begun = authorize(&fixture, REDIRECT).await;
    let body: Value = callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();
    assert_eq!(code_of(&body), "error.auth.oidc_token_invalid");
    fixture.client.assert_conformance();
}

/// #1714: a password account is not lost when the server moves to provider-only sign-in.
#[tokio::test]
async fn an_operators_link_lets_a_password_account_sign_in_through_the_provider() {
    use capsule_server::activity::{ActivityKind, ActivityStore};
    use capsule_server::auth::administration::{AccountSelector, LinkReport, ProviderIdentity};
    use capsule_server::gc::Mode;

    let fixture = Fixture::working();
    fixture.passwords.set_disabled(true);
    fixture.idp.set_identity(VerifiedIdentity {
        issuer: "https://idp.test".to_owned(),
        subject: "the-same-person".to_owned(),
        email: Some(support::EMAIL.to_owned()),
        email_verified: true,
        auth_time: None,
    });
    let begun = authorize(&fixture, REDIRECT).await;
    callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::CONFLICT);

    let operator = fixture.operator();
    let identity = ProviderIdentity {
        issuer: "https://idp.test".to_owned(),
        subject: "the-same-person".to_owned(),
    };
    let account = AccountSelector::Email(support::EMAIL.to_owned());
    assert_eq!(
        operator
            .link(&account, &identity, Mode::Apply)
            .await
            .expect("the store answers"),
        LinkReport::Linked {
            user: support::user(),
            replaced: None
        }
    );

    let begun = authorize(&fixture, REDIRECT).await;
    callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::OK);
    let sessions = fixture
        .sessions
        .sessions_for_user(&support::user())
        .await
        .expect("store answers");
    assert_eq!(sessions.len(), 1, "it signed in to the original account");
    let log = fixture
        .activity
        .recent(&support::user(), jiff::Timestamp::UNIX_EPOCH, 10)
        .await
        .expect("the log answers");
    assert!(
        log.iter()
            .any(|event| event.kind == ActivityKind::IdentityLinked),
        "the owner sees the link: {log:?}"
    );
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_address_another_account_holds_is_refused_never_linked() {
    let fixture = Fixture::working();
    // The seeded password account's address, asserted by a provider identity.
    fixture.idp.set_identity(VerifiedIdentity {
        issuer: "https://idp.test".to_owned(),
        subject: "impersonator".to_owned(),
        email: Some(support::EMAIL.to_owned()),
        email_verified: true,
        auth_time: None,
    });
    let begun = authorize(&fixture, REDIRECT).await;
    let body: Value = callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::CONFLICT)
    .json();
    assert_eq!(code_of(&body), "error.auth.oidc_address_taken");

    // The password account's sessions are untouched: nothing was linked and nothing opened.
    let open = fixture
        .sessions
        .sessions_for_user(&support::user())
        .await
        .expect("store answers");
    assert!(open.is_empty());

    // The same address asserted **unverified** is not a claim on anything: the identity gets
    // an account of its own rather than a refusal, so an unverified sign-up at the provider
    // cannot hold the address's owner out.
    fixture.idp.set_identity(VerifiedIdentity {
        issuer: "https://idp.test".to_owned(),
        subject: "unverified-claimant".to_owned(),
        email: Some(support::EMAIL.to_owned()),
        email_verified: false,
        auth_time: None,
    });
    let begun = authorize(&fixture, REDIRECT).await;
    callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::OK);
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_confirmed_second_factor_turns_the_callback_into_a_challenge() {
    let fixture = Fixture::working();
    // Sign in once so the federated account exists, then enroll a factor on it. Enrolling needs
    // a credential the provider dated.
    fixture.idp.set_auth_time(Some(fixture.clock.now()));
    let begun = authorize(&fixture, REDIRECT).await;
    let first: TokenResponse = callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::OK)
    .json();
    let user = fixture
        .tokens
        .verify(&first.access_token, capsule_server::auth::TokenKind::Access)
        .expect("verifies")
        .user;
    let bearer = format!("Bearer {}", first.access_token);
    fixture
        .client
        .post("/v1/auth/totp/enroll")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);
    fixture
        .client
        .post("/v1/auth/totp/verify-enrollment")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({ "totp_code": support::totp_code(&fixture, &user) }))
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // The next federated sign-in is a `202`, exactly as a password sign-in would be.
    let again = authorize(&fixture, REDIRECT).await;
    let challenge: Value = callback(
        &fixture,
        json!({ "state": again["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::ACCEPTED)
    .json();
    assert!(challenge["mfa_token"].is_string());
    assert!(
        challenge.get("access_token").is_none(),
        "no session was opened"
    );

    // And the same completing request finishes it, with the cohort landing on the session.
    fixture.clock.advance(SignedDuration::from_secs(
        i64::try_from(capsule_server::auth::totp::STEP_SECONDS).expect("fits"),
    ));
    fixture
        .client
        .post("/v1/auth/login/verify-totp")
        .header("accept", "application/json")
        .json(&json!({
            "mfa_token": challenge["mfa_token"],
            "totp_code": support::totp_code(&fixture, &user),
            "cohort_hash": "the-phone",
        }))
        .send()
        .await
        .assert_status(StatusCode::OK);
    let open = fixture
        .sessions
        .sessions_for_user(&user)
        .await
        .expect("store answers");
    assert!(
        open.iter()
            .any(|s| s.cohort_hash.as_deref() == Some("the-phone"))
    );
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_redirect_the_policy_refuses_is_a_400_and_writes_nothing() {
    let fixture = Fixture::working();
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/authorize")
        .header("accept", "application/json")
        .json(&support::oidc_authorize_body(
            "https://evil.example.test/cb",
        ))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST)
        .json();
    assert_eq!(code_of(&body), "error.auth.oidc_redirect_invalid");
    assert!(fixture.idp.requests().is_empty());
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_unconfigured_deployment_answers_404_and_publishes_no_endpoints() {
    let fixture = Fixture::working();
    fixture.idp.set_configured(false);
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/authorize")
        .header("accept", "application/json")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND)
        .json();
    assert_eq!(code_of(&body), "error.auth.oidc_not_configured");

    // A callback on such a deployment finds no ceremony, and says so with the one code.
    let body: Value = callback(&fixture, json!({ "state": "anything", "code": GOOD_CODE }))
        .await
        .assert_status(StatusCode::UNAUTHORIZED)
        .json();
    assert_eq!(code_of(&body), "error.auth.oidc_state_invalid");
    fixture.client.assert_conformance();

    // The record, built without `with_oidc`, publishes `null`.
    let info = capsule_server::discovery::ServerInfo::new(
        "capsule.test",
        "https://capsule.test/v1",
        capsule_server::discovery::ProtocolWindow {
            min: "2026-01-01".to_owned(),
            max: "2026-01-01".to_owned(),
        },
        Vec::new(),
    );
    assert!(info.auth().oidc.is_none());
}

#[tokio::test]
async fn the_published_oidc_endpoints_are_the_ones_the_server_serves() {
    let fixture = Fixture::working();
    let record: Value = fixture
        .client
        .raw()
        .get("/.well-known/capsule/server-info")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let authorize_url = record["auth"]["oidc"]["authorize"]
        .as_str()
        .expect("published")
        .to_owned();
    let callback_url = record["auth"]["oidc"]["callback"]
        .as_str()
        .expect("published")
        .to_owned();
    assert_eq!(authorize_url, "https://capsule.test/v1/auth/oidc/authorize");
    assert_eq!(callback_url, "https://capsule.test/v1/auth/oidc/callback");

    let path = authorize_url
        .strip_prefix("https://capsule.test")
        .expect("under the base");
    let begun: Value = fixture
        .client
        .post(path)
        .header("accept", "application/json")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let path = callback_url
        .strip_prefix("https://capsule.test")
        .expect("under the base");
    fixture
        .client
        .post(path)
        .header("accept", "application/json")
        .json(&support::oidc_callback_body(&begun["state"], GOOD_CODE))
        .send()
        .await
        .assert_status(StatusCode::OK);
    fixture.client.assert_conformance();
}

/// Issue #517: a `state` and `code` carried to a client that did not begin the ceremony are
/// refused, and the refusal burns the ceremony, so the rightful client cannot be raced either.
///
/// The login-CSRF this closes: an attacker begins a ceremony, signs in at the provider as
/// themselves, and gets a victim's client to post the attacker's `state` and `code`. The victim's
/// client presents *its own* binding — never the attacker's — so the callback refuses it with
/// the code an unknown `state` gets, and the provider is never asked to redeem the code.
#[tokio::test]
async fn a_callback_from_a_client_that_did_not_begin_the_ceremony_is_refused() {
    let fixture = Fixture::working();
    let begun = authorize(&fixture, REDIRECT).await;

    for presented in [
        json!("the-victim-clients-own-binding-secret-000000"),
        json!(""),
        // The hash is public — it rode the authorize. Presenting it is not presenting the secret.
        json!(support::oidc_binding_challenge()),
    ] {
        let begun = authorize(&fixture, REDIRECT).await;
        let body: Value = callback(
            &fixture,
            json!({ "state": begun["state"], "code": GOOD_CODE, "binding_verifier": presented }),
        )
        .await
        .assert_status(StatusCode::UNAUTHORIZED)
        .json();
        assert_eq!(
            code_of(&body),
            "error.auth.oidc_state_invalid",
            "{presented}"
        );

        // Burned: the rightful binding finds nothing afterwards.
        let retried: Value = callback(
            &fixture,
            json!({ "state": begun["state"], "code": GOOD_CODE }),
        )
        .await
        .assert_status(StatusCode::UNAUTHORIZED)
        .json();
        assert_eq!(code_of(&retried), "error.auth.oidc_state_invalid");
    }
    assert_eq!(
        fixture.idp.redemptions(),
        0,
        "no unbound callback reached the provider, so none could open a session"
    );

    // The rightful client still completes its own ceremony.
    callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::OK);
    fixture.client.assert_conformance();
}

/// A `binding_challenge` that is not an S256 hash is refused before anything is charged or kept.
#[tokio::test]
async fn an_authorize_without_a_well_formed_binding_is_a_400_and_writes_nothing() {
    let fixture = Fixture::working();
    for challenge in [
        String::new(),
        "too-short".to_owned(),
        "A".repeat(44),
        format!("{}=", "A".repeat(42)),
        format!("{}+", "A".repeat(42)),
    ] {
        let body: Value = fixture
            .client
            .post("/v1/auth/oidc/authorize")
            .header("accept", "application/json")
            .json(&json!({ "redirect_uri": REDIRECT, "binding_challenge": challenge }))
            .send()
            .await
            .assert_status(StatusCode::BAD_REQUEST)
            .json();
        assert_eq!(code_of(&body), "error.request.malformed", "{challenge:?}");
    }
    // Missing altogether is the extractor's `422`.
    fixture
        .client
        .post("/v1/auth/oidc/authorize")
        .header("accept", "application/json")
        .json(&json!({ "redirect_uri": REDIRECT }))
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        fixture.idp.requests().is_empty(),
        "the provider was never asked"
    );
    assert_eq!(fixture.counters.len(), 0, "no budget was charged");
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn beginning_ceremonies_is_budgeted_per_redirect_host_and_bounded_by_the_store() {
    let fixture = Fixture::working();
    // The budget: sixty a minute per host, then 429 with the auth catalog's retry code.
    for _ in 0..60 {
        authorize(&fixture, REDIRECT).await;
    }
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/authorize")
        .header("accept", "application/json")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS)
        .json();
    assert_eq!(code_of(&body), "error.auth.rate_limited");
    // Another host is another bucket.
    authorize(&fixture, "http://[::1]:4242/callback").await;
    // And the window passes.
    fixture.clock.advance(SignedDuration::from_mins(1));
    authorize(&fixture, REDIRECT).await;

    // The store's ceiling: a 503 with the retryable code, and nothing is asked of the provider
    // that the store then cannot keep.
    fixture.oidc_authorizations.set_full(true);
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/authorize")
        .header("accept", "application/json")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE)
        .json();
    assert_eq!(
        code_of(&body),
        "error.auth.oidc_at_capacity",
        "at capacity is its own code: a client switching on the code, as api-surfaces.md \
         requires, must be able to tell a short retry from an outage"
    );
    fixture.oidc_authorizations.set_full(false);
    fixture.client.assert_conformance();
}

/// A refused redirect must not be able to mint a counter key.
///
/// The authorize's budget is keyed on the redirect URI's host, and the redirect URI is
/// caller-supplied. If the key were charged before the policy validated the URI, an
/// unauthenticated caller looping this route with a fresh host each time would get a `400` every
/// time — nothing written to the ceremony store, decision 17 satisfied — while permanently adding
/// one row per request to the counter store, which never purges and is shared with the login and
/// second-factor limiters. So: many distinct invalid hosts, and afterwards exactly one key.
#[tokio::test]
async fn a_refused_redirect_cannot_mint_a_counter_key_and_is_still_throttled() {
    let fixture = Fixture::working();
    assert_eq!(
        fixture.counters.len(),
        0,
        "the fixture starts with no counter windows"
    );

    // Sixty distinct hosts, none of them admitted: sixty `400`s, and the refusal budget is
    // exactly spent.
    for index in 0..60 {
        fixture.refill_sources().await;
        let body: Value = fixture
            .client
            .post("/v1/auth/oidc/authorize")
            .header("accept", "application/json")
            .json(&support::oidc_authorize_body(&format!(
                "https://{index}.attacker.example/cb"
            )))
            .send()
            .await
            .assert_status(StatusCode::BAD_REQUEST)
            .json();
        assert_eq!(code_of(&body), "error.auth.oidc_redirect_invalid");
    }

    assert_eq!(
        fixture.counters.len(),
        2,
        "sixty caller-chosen hosts must share one bucket beside their source's, not mint sixty"
    );

    fixture.refill_sources().await;
    // And the refusals are throttled rather than free: the sixty-first is `429`, on a host
    // nothing has ever seen before.
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/authorize")
        .header("accept", "application/json")
        .json(&support::oidc_authorize_body(
            "https://fresh.attacker.example/cb",
        ))
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS)
        .json();
    assert_eq!(code_of(&body), "error.auth.rate_limited");
    assert_eq!(fixture.counters.len(), 2, "the 429 minted nothing either");

    // The admitted path is a different bucket and is unaffected by the spent refusal budget:
    // a flood of invalid redirects must not deny sign-in to the clients the policy admits.
    authorize(&fixture, REDIRECT).await;
    assert_eq!(
        fixture.counters.len(),
        3,
        "the admitted host is its own bucket"
    );
    fixture.client.assert_conformance();
}

/// A URI that is not a URL at all is refused and buckets with the other refusals.
#[tokio::test]
async fn a_redirect_that_is_not_a_url_mints_no_key_of_its_own() {
    let fixture = Fixture::working();
    for candidate in [
        "not a url",
        "",
        "   ",
        "javascript:alert(1)",
        "/relative/cb",
    ] {
        let body: Value = fixture
            .client
            .post("/v1/auth/oidc/authorize")
            .header("accept", "application/json")
            .json(&support::oidc_authorize_body(candidate))
            .send()
            .await
            .assert_status(StatusCode::BAD_REQUEST)
            .json();
        assert_eq!(code_of(&body), "error.auth.oidc_redirect_invalid");
    }
    assert_eq!(fixture.counters.len(), 2, "the source's and the refusals'");
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_provider_or_store_outage_is_a_500_with_the_code_that_names_it() {
    let fixture = Fixture::working();

    fixture.idp.set_unavailable(true);
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/authorize")
        .header("accept", "application/json")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE)
        .json();
    assert_eq!(code_of(&body), "error.auth.oidc_unavailable");
    fixture.idp.set_unavailable(false);

    fixture.oidc_authorizations.set_unavailable(true);
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/authorize")
        .header("accept", "application/json")
        .json(&support::oidc_authorize_body(REDIRECT))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE)
        .json();
    assert_eq!(code_of(&body), "error.auth.unavailable");
    let body: Value = callback(&fixture, json!({ "state": "x", "code": GOOD_CODE }))
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE)
        .json();
    assert_eq!(code_of(&body), "error.auth.unavailable");
    fixture.oidc_authorizations.set_unavailable(false);

    let begun = authorize(&fixture, REDIRECT).await;
    fixture.idp.set_unavailable(true);
    let body: Value = callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::SERVICE_UNAVAILABLE)
    .json();
    assert_eq!(code_of(&body), "error.auth.oidc_unavailable");
    fixture.idp.set_unavailable(false);
    fixture.client.assert_conformance();
}

// ===========================================================================================
// The routes, over the real adapter and the mock provider
// ===========================================================================================

#[tokio::test]
async fn the_whole_handshake_round_trips_over_the_wire() {
    let idp = MockIdp::start().await;
    let provider = Arc::new(relying_party(&idp, wall_clock()));
    let fixture = Fixture::with_identity_provider(provider);

    let begun = authorize(&fixture, REDIRECT).await;
    let url =
        reqwest::Url::parse(begun["authorization_url"].as_str().expect("a URL")).expect("parses");
    // The provider's redirect carries the code; the client posts it with the state.
    let code = idp.grant(Grant {
        code_challenge: query(&url, "code_challenge"),
        nonce: query(&url, "nonce"),
        redirect_uri: query(&url, "redirect_uri"),
        subject: "wire-subject".to_owned(),
        email: Some("wire@example.test".to_owned()),
        tamper: Tamper::None,
    });
    let body: TokenResponse = callback(&fixture, json!({ "state": begun["state"], "code": code }))
        .await
        .assert_status(StatusCode::OK)
        .json();
    assert!(!body.access_token.is_empty());
    assert_eq!(idp.token_hits(), 1);

    // Tampered tokens through the route: each is the one wire code.
    for tamper in [
        Tamper::Issuer("https://somebody-else.test".to_owned()),
        Tamper::Audience("another-client".to_owned()),
        Tamper::Expired,
        Tamper::Nonce("another-nonce".to_owned()),
        Tamper::AlgNone,
    ] {
        let begun = authorize(&fixture, REDIRECT).await;
        let url = reqwest::Url::parse(begun["authorization_url"].as_str().expect("a URL"))
            .expect("parses");
        let code = idp.grant(Grant {
            code_challenge: query(&url, "code_challenge"),
            nonce: query(&url, "nonce"),
            redirect_uri: query(&url, "redirect_uri"),
            subject: "wire-subject".to_owned(),
            email: None,
            tamper: tamper.clone(),
        });
        let body: Value = callback(&fixture, json!({ "state": begun["state"], "code": code }))
            .await
            .assert_status(StatusCode::UNAUTHORIZED)
            .json();
        assert_eq!(
            code_of(&body),
            "error.auth.oidc_token_invalid",
            "{tamper:?}"
        );
    }
    fixture.client.assert_conformance();
}

// ===========================================================================================
// The device routes (RFC 8628, issue #635), over the fixture
// ===========================================================================================

use capsule_server::store::OIDC_DEVICE_TTL;
use support::DeviceAnswer;

/// One interval: the double issues every device authorization at the five-second floor.
const INTERVAL: SignedDuration = SignedDuration::from_secs(5);

/// Begin a device sign-in through the route and return its body.
async fn device_begin(fixture: &Fixture) -> Value {
    fixture.refill_sources().await;
    fixture
        .client
        .post("/v1/auth/oidc/device")
        .header("accept", "application/json")
        .json(&support::oidc_device_body())
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json()
}

/// Poll `handle` with the suite client's binding, unless `body` names its own.
async fn device_poll(fixture: &Fixture, mut body: Value) -> kynos::test::TestResponse {
    if let Some(fields) = body.as_object_mut() {
        fields
            .entry("binding_verifier")
            .or_insert_with(|| json!(support::OIDC_BINDING));
    }
    fixture
        .client
        .post("/v1/auth/oidc/device/poll")
        .header("accept", "application/json")
        .json(&body)
        .send()
        .await
}

/// Poll `handle` and return the problem code it answered with `status`.
async fn device_poll_code(fixture: &Fixture, handle: &Value, status: StatusCode) -> String {
    let body: Value = device_poll(fixture, json!({ "handle": handle }))
        .await
        .assert_status(status)
        .json();
    code_of(&body).to_owned()
}

#[tokio::test]
async fn a_begun_device_sign_in_publishes_what_to_show_and_never_the_device_code() {
    let fixture = Fixture::working();
    let begun = device_begin(&fixture).await;
    assert_eq!(begun["user_code"], support::DEVICE_USER_CODE);
    assert_eq!(begun["verification_uri"], "https://idp.test/device");
    assert_eq!(
        begun["verification_uri_complete"],
        format!(
            "https://idp.test/device?user_code={}",
            support::DEVICE_USER_CODE
        )
    );
    assert_eq!(begun["interval"], 5);
    // The provider's ten minutes are sooner than the server's fifteen.
    assert_eq!(
        begun["expires_by"],
        u64::try_from((fixture.clock.now() + SignedDuration::from_mins(10)).as_second())
            .expect("after the epoch")
    );
    let handle = begun["handle"].as_str().expect("a handle");
    assert!(handle.len() >= 22, "128 bits, base64url: {handle}");
    assert!(
        !begun.to_string().contains("device-code-"),
        "the provider's device code never leaves the server: {begun}"
    );

    // A provider that would honour its code longer than the server holds the ceremony is
    // capped at the server's lifetime.
    fixture
        .idp
        .set_device_expires_in(SignedDuration::from_mins(30));
    let capped = device_begin(&fixture).await;
    assert_eq!(
        capped["expires_by"],
        u64::try_from((fixture.clock.now() + OIDC_DEVICE_TTL).as_second())
            .expect("after the epoch")
    );
    assert_ne!(
        capped["handle"], begun["handle"],
        "a fresh handle each time"
    );
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_device_poll_waits_its_interval_and_too_soon_never_reaches_the_provider() {
    let fixture = Fixture::working();
    let begun = device_begin(&fixture).await;

    // Before one interval has passed since the begin: slowed, and the provider is not asked.
    assert_eq!(
        device_poll_code(&fixture, &begun["handle"], StatusCode::TOO_MANY_REQUESTS).await,
        "error.auth.oidc_device_slow_down"
    );
    assert!(fixture.idp.device_polls().is_empty());

    // The slow-down raised the interval by five seconds: the old interval is too soon again.
    fixture.clock.advance(INTERVAL);
    assert_eq!(
        device_poll_code(&fixture, &begun["handle"], StatusCode::TOO_MANY_REQUESTS).await,
        "error.auth.oidc_device_slow_down"
    );
    assert!(fixture.idp.device_polls().is_empty());

    // Honouring the raised interval (5 + 5 + 5) reaches the provider, with the device code
    // the server holds.
    fixture.clock.advance(INTERVAL * 3);
    assert_eq!(
        device_poll_code(&fixture, &begun["handle"], StatusCode::BAD_REQUEST).await,
        "error.auth.oidc_device_pending"
    );
    assert_eq!(fixture.idp.device_polls(), vec!["device-code-0".to_owned()]);
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_provider_slow_down_raises_the_interval_the_server_enforces() {
    let fixture = Fixture::working();
    let begun = device_begin(&fixture).await;
    fixture.idp.set_device_answer(DeviceAnswer::SlowDown);
    fixture.clock.advance(INTERVAL);
    assert_eq!(
        device_poll_code(&fixture, &begun["handle"], StatusCode::TOO_MANY_REQUESTS).await,
        "error.auth.oidc_device_slow_down"
    );
    assert_eq!(fixture.idp.device_polls().len(), 1);

    // The provider's slow_down is the server's too: the old interval no longer reaches it.
    fixture.idp.set_device_answer(DeviceAnswer::Pending);
    fixture.clock.advance(INTERVAL);
    device_poll_code(&fixture, &begun["handle"], StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(fixture.idp.device_polls().len(), 1);
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_approved_device_sign_in_opens_one_session_and_ends_the_ceremony() {
    let fixture = Fixture::working();
    let begun = device_begin(&fixture).await;
    fixture.clock.advance(INTERVAL);
    device_poll_code(&fixture, &begun["handle"], StatusCode::BAD_REQUEST).await;

    fixture.idp.set_device_answer(DeviceAnswer::Approved);
    fixture.clock.advance(INTERVAL);
    let signed: TokenResponse = device_poll(
        &fixture,
        json!({ "handle": begun["handle"], "cohort_hash": "c".repeat(64) }),
    )
    .await
    .assert_status(StatusCode::OK)
    .json();
    let user = fixture
        .tokens
        .verify(
            &signed.access_token,
            capsule_server::auth::TokenKind::Access,
        )
        .expect("the server's own signer reads it")
        .user;
    let sessions = fixture
        .sessions
        .sessions_for_user(&user)
        .await
        .expect("the store answers");
    assert_eq!(sessions.len(), 1, "one federated session");
    assert_eq!(
        sessions[0].cohort_hash.as_deref(),
        Some("c".repeat(64).as_str())
    );

    // The ceremony is over: polling it again finds nothing, and asks the provider nothing.
    fixture.clock.advance(INTERVAL);
    let polled = fixture.idp.device_polls().len();
    assert_eq!(
        device_poll_code(&fixture, &begun["handle"], StatusCode::UNAUTHORIZED).await,
        "error.auth.oidc_device_expired"
    );
    assert_eq!(fixture.idp.device_polls().len(), polled);

    // The same identity through the device door is the same account as through the callback.
    let begun = authorize(&fixture, REDIRECT).await;
    let again: TokenResponse = callback(
        &fixture,
        json!({ "state": begun["state"], "code": GOOD_CODE }),
    )
    .await
    .assert_status(StatusCode::OK)
    .json();
    assert_eq!(
        fixture
            .tokens
            .verify(&again.access_token, capsule_server::auth::TokenKind::Access)
            .expect("reads")
            .user,
        user
    );
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn every_terminal_device_answer_is_its_own_code_and_ends_the_ceremony() {
    let fixture = Fixture::working();
    for (answer, status, code) in [
        (
            DeviceAnswer::Denied,
            StatusCode::UNAUTHORIZED,
            "error.auth.oidc_device_denied",
        ),
        (
            DeviceAnswer::Expired,
            StatusCode::UNAUTHORIZED,
            "error.auth.oidc_device_expired",
        ),
        (
            DeviceAnswer::ExchangeRefused,
            StatusCode::UNAUTHORIZED,
            "error.auth.oidc_exchange_failed",
        ),
        (
            DeviceAnswer::TokenRejected,
            StatusCode::UNAUTHORIZED,
            "error.auth.oidc_token_invalid",
        ),
    ] {
        let begun = device_begin(&fixture).await;
        fixture.idp.set_device_answer(answer);
        fixture.clock.advance(INTERVAL);
        assert_eq!(
            device_poll_code(&fixture, &begun["handle"], status).await,
            code,
            "{answer:?}"
        );
        fixture.idp.set_device_answer(DeviceAnswer::Approved);
        fixture.clock.advance(INTERVAL);
        assert_eq!(
            device_poll_code(&fixture, &begun["handle"], StatusCode::UNAUTHORIZED).await,
            "error.auth.oidc_device_expired",
            "{answer:?} ended the ceremony: a later approval cannot be collected"
        );
        fixture.idp.set_device_answer(DeviceAnswer::Pending);
    }
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_device_poll_from_a_client_that_did_not_begin_it_is_refused_and_ends_it() {
    let fixture = Fixture::working();
    let begun = device_begin(&fixture).await;
    fixture.idp.set_device_answer(DeviceAnswer::Approved);
    fixture.clock.advance(INTERVAL);
    let body: Value = device_poll(
        &fixture,
        json!({ "handle": begun["handle"], "binding_verifier": "another-clients-secret" }),
    )
    .await
    .assert_status(StatusCode::UNAUTHORIZED)
    .json();
    assert_eq!(
        code_of(&body),
        "error.auth.oidc_device_expired",
        "a mismatched binding is answered as an unknown handle is"
    );
    assert!(
        fixture.idp.device_polls().is_empty(),
        "the provider is asked nothing on another client's behalf"
    );
    fixture.clock.advance(INTERVAL);
    assert_eq!(
        device_poll_code(&fixture, &begun["handle"], StatusCode::UNAUTHORIZED).await,
        "error.auth.oidc_device_expired",
        "the ceremony is burned, so the approval is never collected"
    );

    assert_eq!(
        device_poll_code(&fixture, &json!("never-issued"), StatusCode::UNAUTHORIZED).await,
        "error.auth.oidc_device_expired"
    );
    // Past the server's own lifetime, even a provider still willing to issue cannot be asked.
    let stale = device_begin(&fixture).await;
    fixture.clock.advance(OIDC_DEVICE_TTL);
    let polled = fixture.idp.device_polls().len();
    assert_eq!(
        device_poll_code(&fixture, &stale["handle"], StatusCode::UNAUTHORIZED).await,
        "error.auth.oidc_device_expired",
        "past the server's lifetime"
    );
    assert_eq!(fixture.idp.device_polls().len(), polled);
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn a_device_identity_asserting_a_held_address_is_refused_never_linked() {
    let fixture = Fixture::working();
    fixture.idp.set_identity(VerifiedIdentity {
        issuer: "https://idp.test".to_owned(),
        subject: "impersonator".to_owned(),
        email: Some(support::EMAIL.to_owned()),
        email_verified: true,
        auth_time: None,
    });
    fixture.idp.set_device_answer(DeviceAnswer::Approved);
    let begun = device_begin(&fixture).await;
    fixture.clock.advance(INTERVAL);
    assert_eq!(
        device_poll_code(&fixture, &begun["handle"], StatusCode::CONFLICT).await,
        "error.auth.oidc_address_taken"
    );
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn beginning_a_device_sign_in_is_bounded_and_refuses_what_it_cannot_offer() {
    let fixture = Fixture::working();

    // The binding's shape first: nothing charged, nothing asked, nothing written.
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/device")
        .json(&json!({ "binding_challenge": "short" }))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST)
        .json();
    assert_eq!(code_of(&body), "error.request.malformed");

    // No provider, and a provider without the grant: two codes, one status.
    fixture.idp.set_configured(false);
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/device")
        .json(&support::oidc_device_body())
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND)
        .json();
    assert_eq!(code_of(&body), "error.auth.oidc_not_configured");
    fixture.idp.set_configured(true);
    fixture.idp.set_device_offered(false);
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/device")
        .json(&support::oidc_device_body())
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND)
        .json();
    assert_eq!(code_of(&body), "error.auth.oidc_device_unsupported");
    fixture.idp.set_device_offered(true);

    // The provider down, and the store down: the code names which.
    fixture.idp.set_unavailable(true);
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/device")
        .json(&support::oidc_device_body())
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE)
        .json();
    assert_eq!(code_of(&body), "error.auth.oidc_unavailable");
    fixture.idp.set_unavailable(false);
    fixture.oidc_devices.set_unavailable(true);
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/device")
        .json(&support::oidc_device_body())
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE)
        .json();
    assert_eq!(code_of(&body), "error.auth.unavailable");
    fixture.oidc_devices.set_unavailable(false);

    // The store's ceiling.
    fixture.oidc_devices.set_full(true);
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/device")
        .json(&support::oidc_device_body())
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE)
        .json();
    assert_eq!(code_of(&body), "error.auth.oidc_at_capacity");
    fixture.oidc_devices.set_full(false);

    // The deployment-wide budget: sixty a minute, every begin charged whatever it answered.
    let mut charged = 5; // the refusals above that reached the limiter: all but the malformed one
    while charged < 60 {
        device_begin(&fixture).await;
        charged += 1;
    }
    let body: Value = fixture
        .client
        .post("/v1/auth/oidc/device")
        .json(&support::oidc_device_body())
        .send()
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS)
        .json();
    assert_eq!(code_of(&body), "error.auth.rate_limited");
    fixture.clock.advance(SignedDuration::from_mins(1));
    device_begin(&fixture).await;
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn an_unreachable_provider_leaves_the_device_ceremony_to_be_polled_again() {
    let fixture = Fixture::working();
    let begun = device_begin(&fixture).await;
    fixture.idp.set_unavailable(true);
    fixture.clock.advance(INTERVAL);
    assert_eq!(
        device_poll_code(&fixture, &begun["handle"], StatusCode::SERVICE_UNAVAILABLE).await,
        "error.auth.oidc_unavailable"
    );
    fixture.idp.set_unavailable(false);
    fixture.idp.set_device_answer(DeviceAnswer::Approved);
    fixture.clock.advance(INTERVAL);
    device_poll(&fixture, json!({ "handle": begun["handle"] }))
        .await
        .assert_status(StatusCode::OK);

    // A store that cannot answer the claim is a 500 with the store's code.
    let begun = device_begin(&fixture).await;
    fixture.oidc_devices.set_unavailable(true);
    fixture.clock.advance(INTERVAL);
    assert_eq!(
        device_poll_code(&fixture, &begun["handle"], StatusCode::SERVICE_UNAVAILABLE).await,
        "error.auth.unavailable"
    );
    fixture.oidc_devices.set_unavailable(false);
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn the_device_grant_round_trips_over_the_wire() {
    let idp = MockIdp::start().await;
    let provider = Arc::new(relying_party(&idp, wall_clock()));
    let fixture = Fixture::with_identity_provider(provider);

    let begun = device_begin(&fixture).await;
    assert!(
        begun["user_code"]
            .as_str()
            .is_some_and(|code| code.starts_with("USER-")),
        "{begun}"
    );
    fixture.clock.advance(INTERVAL);
    assert_eq!(
        device_poll_code(&fixture, &begun["handle"], StatusCode::BAD_REQUEST).await,
        "error.auth.oidc_device_pending"
    );
    // The person approves on their other device; the provider learns the code from the page.
    let device_code = format!(
        "device-{}",
        begun["user_code"]
            .as_str()
            .and_then(|code| code.strip_prefix("USER-"))
            .expect("the mock numbers its codes")
    );
    idp.approve_device(
        &device_code,
        DeviceApproval {
            subject: "device-wire-subject".to_owned(),
            email: Some("device-wire@example.test".to_owned()),
            tamper: Tamper::None,
        },
    );
    fixture.clock.advance(INTERVAL);
    let signed: TokenResponse = device_poll(&fixture, json!({ "handle": begun["handle"] }))
        .await
        .assert_status(StatusCode::OK)
        .json();
    assert!(!signed.access_token.is_empty());

    // A token carrying a nonce is refused through the route as the one wire code.
    let begun = device_begin(&fixture).await;
    let device_code = format!(
        "device-{}",
        begun["user_code"]
            .as_str()
            .and_then(|code| code.strip_prefix("USER-"))
            .expect("numbered")
    );
    idp.approve_device(
        &device_code,
        DeviceApproval {
            subject: "device-wire-subject".to_owned(),
            email: None,
            tamper: Tamper::Nonce("a-nonce".to_owned()),
        },
    );
    fixture.clock.advance(INTERVAL);
    assert_eq!(
        device_poll_code(&fixture, &begun["handle"], StatusCode::UNAUTHORIZED).await,
        "error.auth.oidc_token_invalid"
    );
    fixture.client.assert_conformance();
}

#[tokio::test]
async fn beginning_and_calling_back_are_budgeted_per_source() {
    let fixture = Fixture::working();
    let post = |path: &'static str, body: Value, peer: &'static str| {
        fixture
            .client
            .post(path)
            .peer(peer.parse().expect("an address"))
            .json(&body)
            .send()
    };
    let (greedy, other) = ("203.0.113.9:4242", "198.51.100.7:4242");

    // Both flows and every redirect spend one budget, admitted or not.
    let limit = budgets::OIDC_BEGIN_SOURCE.limit;
    for _ in 0..limit - 2 {
        post(
            "/v1/auth/oidc/authorize",
            support::oidc_authorize_body(REDIRECT),
            greedy,
        )
        .await
        .assert_status(StatusCode::OK);
    }
    let foreign = support::oidc_authorize_body("https://attacker.example/cb");
    post("/v1/auth/oidc/authorize", foreign, greedy)
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    post("/v1/auth/oidc/device", support::oidc_device_body(), greedy)
        .await
        .assert_status(StatusCode::OK);
    for (path, body) in [
        (
            "/v1/auth/oidc/authorize",
            support::oidc_authorize_body(REDIRECT),
        ),
        ("/v1/auth/oidc/device", support::oidc_device_body()),
    ] {
        let refused = post(path, body.clone(), greedy).await;
        refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
        assert!(refused.header("retry-after").is_some(), "{path}");
        assert_eq!(code_of(&refused.json()), "error.auth.rate_limited");
        // What was refused spent nothing of the bucket everybody shares.
        post(path, body, other).await.assert_status(StatusCode::OK);
    }
    let shared = CounterKey::OidcAuthorize("127.0.0.1".to_owned());
    let left = fixture
        .counters
        .peek(&shared, budgets::OIDC_AUTHORIZE, fixture.now())
        .await
        .expect("the in-memory counters answer");
    assert_eq!(
        left,
        Verdict::Admitted {
            remaining: budgets::OIDC_AUTHORIZE.limit - (limit - 2) - 1
        }
    );

    // The callback, whether or not the `state` is one.
    let stray = || support::oidc_callback_body(&json!("never-issued"), support::GOOD_CODE);
    for _ in 0..budgets::OIDC_CALLBACK_SOURCE.limit {
        post("/v1/auth/oidc/callback", stray(), greedy)
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }
    post("/v1/auth/oidc/callback", stray(), greedy)
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    post("/v1/auth/oidc/callback", stray(), other)
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}
