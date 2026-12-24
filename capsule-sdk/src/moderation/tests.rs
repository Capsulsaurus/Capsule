use std::collections::BTreeMap;

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::HybridSigningKey;
use capsule_core::crypto::moderation_record::{MODERATION_ENTRY_VERSION, ModerationEntryCore};
use capsule_core::crypto::signed_kind::SignedKind;

use super::*;
use crate::auth::{AuthClient, PersistedSession};
use crate::testmock::{MockResponse, MockServer};

fn client_for(server: &MockServer) -> ModerationClient {
    let auth = AuthClient::new(&server.base_url()).expect("auth client");
    let session = auth
        .resume(PersistedSession {
            access_token: "access-token".into(),
            refresh_token: "refresh-token".into(),
            access_expires_at_unix: jiff::Timestamp::now().as_second() + 3600,
        })
        .expect("resume session");
    ModerationClient::new(session, &server.base_url())
}

async fn answering(status: u16, body: String) -> MockServer {
    MockServer::start(move |_| MockResponse::new(status, "").json_body(body.clone())).await
}

fn entry() -> ModerationEntry {
    let core = ModerationEntryCore {
        version: MODERATION_ENTRY_VERSION.to_owned(),
        server_id: "capsule.example".to_owned(),
        server_key_id: Hash32([1; 32]),
        account: "ada".to_owned(),
        seq: 1,
        prior_entry_hash: None,
        action: "suspended".to_owned(),
        assets: Vec::new(),
        reason: None,
        recorded_at: "2026-12-24T00:00:00Z".to_owned(),
        unknown: BTreeMap::new(),
    };
    let key = HybridSigningKey::from_seed64(&[1; 64]);
    ModerationEntry {
        server_sig: key.sign(SignedKind::ModerationEntry, &core.signing_bytes()),
        core,
    }
}

/// The entries come back as signed, and an action without one is counted rather than dropped.
#[tokio::test]
async fn a_record_is_its_entries_and_a_count_of_what_has_none() {
    let encoded = BASE64.encode(entry().to_canonical_cbor());
    let body = format!(
        r#"{{"standing":"suspended","suspended_since":"2026-12-24T00:00:00Z","events":[
            {{"action":"legal_hold","at":"2025-01-01T00:00:00Z"}},
            {{"action":"suspended","at":"2026-12-24T00:00:00Z","entry_cbor":"{encoded}"}}]}}"#
    );
    let server = answering(200, body).await;
    let record = client_for(&server).record().await.expect("it reads");
    assert_eq!(record.entries, [entry()]);
    assert_eq!(record.unsigned, 1);
    assert_eq!(
        record.suspended_since.as_deref(),
        Some("2026-12-24T00:00:00Z")
    );
}

#[tokio::test]
async fn an_entry_that_does_not_decode_is_a_fault_and_not_an_empty_record() {
    let body = r#"{"standing":"active","events":[
        {"action":"suspended","at":"2026-12-24T00:00:00Z","entry_cbor":"AAAA"}]}"#;
    let server = answering(200, body.to_owned()).await;
    let refused = client_for(&server).record().await;
    assert!(
        matches!(refused, Err(ModerationError::Codec(_))),
        "{refused:?}"
    );
}

/// A refusal keeps its stable code, which is what tells a full list from an outage.
#[tokio::test]
async fn a_refused_block_carries_its_code() {
    let id = Uuid::now_v7();
    let body = format!(r#"{{"user_id":"{id}","since":"2026-12-24T00:00:00Z"}}"#);
    let server = answering(200, body).await;
    let blocked = client_for(&server).block(id).await.expect("it is blocked");
    assert_eq!(blocked.user_id, id);

    let body = r#"{"title":"Block list full","status":409,"detail":"full",
        "code":"error.moderation.block_list_full"}"#;
    let server = answering(409, body.to_owned()).await;
    let refused = client_for(&server).block(id).await;
    let Err(ModerationError::Status { status: 409, code }) = refused else {
        panic!("a full list is refused: {refused:?}")
    };
    assert_eq!(code.as_deref(), Some("error.moderation.block_list_full"));
}
