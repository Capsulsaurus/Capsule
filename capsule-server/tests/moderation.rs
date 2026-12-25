//! Moderation, end to end.
//!
//! The case that carries the acceptance is
//! `a_suspended_account_is_told_why_and_keeps_every_recovery_path`: design/moderation.md's
//! structural rule is that there are **no silent operations**, and its structural *limit* is
//! that moderation is access-level and never data-level. Both are asserted in one place because
//! a suspension that violated either would still look like it worked.

mod support;

use capsule_server::moderation::{ModerationAction, ModerationEvent, ModerationStore, Standing};
use capsule_server::store::{Clock, UserId};
use jiff::Timestamp;
use kynos::http::StatusCode;
use serde_json::Value;
use support::{Fixture, PROTOCOL_VERSION, checksum, payload, user};

/// Read the caller's own moderation record.
async fn record(fixture: &Fixture, bearer: &str, expect: StatusCode) -> Value {
    fixture
        .client
        .get("/v1/moderation/record")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(expect)
        .json()
}

/// Attempt an upload session.
async fn upload(fixture: &Fixture, bearer: &str, expect: StatusCode) -> kynos::test::TestResponse {
    let bytes = payload(b'a', 4096);
    let response = fixture
        .client
        .post("/v1/upload")
        .header("authorization", bearer)
        .header("x-capsule-protocol", PROTOCOL_VERSION)
        .header("accept", "application/json")
        .json(&support::create_request(&fixture.clock, &bytes, "original"))
        .send()
        .await;
    response.assert_status(expect);
    let _ = checksum(&bytes);
    response
}

/// Suspend the seeded account through the port, the way an operator binary would.
async fn suspend(fixture: &Fixture, reason: Option<&str>) {
    let since = fixture.clock.now();
    fixture
        .moderation
        .apply(
            ModerationEvent {
                user_id: UserId::new(user().as_str()),
                action: ModerationAction::Suspended,
                asset_id: None,
                at: since,
                reason: reason.map(str::to_owned),
            },
            Some(Standing::Suspended { since }),
            fixture.attestation_key.as_ref(),
        )
        .await
        .expect("the moderation store applies");
}

#[tokio::test]
async fn an_active_account_uploads_and_its_record_is_empty() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;

    upload(&fixture, &bearer, StatusCode::CREATED).await;

    let body = record(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(body["standing"], "active");
    assert!(body.get("suspended_since").is_none());
    assert_eq!(body["events"].as_array().expect("events").len(), 0);
}

#[tokio::test]
async fn a_suspended_account_is_told_why_and_keeps_every_recovery_path() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    suspend(&fixture, Some("verified report")).await;

    // Cannot upload, and the refusal is its own code — a client sends a suspended user to a
    // different screen than a quota-exceeded or permission-denied one.
    let problem: Value = upload(&fixture, &bearer, StatusCode::FORBIDDEN)
        .await
        .json();
    assert_eq!(problem["code"], "error.moderation.account_suspended");

    // And is never left to guess why.
    let body = record(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(body["standing"], "suspended");
    assert!(body["suspended_since"].is_string());
    let events = body["events"].as_array().expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["action"], "suspended");
    assert_eq!(events[0]["reason"], "verified report");

    // Access-level, never data-level. Reading the library still works — the user's data is
    // untouched, which is the limit the contract puts on what moderation may do.
    fixture
        .client
        .get("/v1/sync")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::OK);
    fixture
        .client
        .get("/v1/quota")
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_suspended_user_can_still_sign_out_everywhere() {
    // Explicitly in the contract, and the reason is sharp: `revoke_all_sessions` is gated by
    // master-key proof rather than by account standing, and a suspended user whose account may
    // also be compromised needs it most. A suspension that took it away would hand an attacker
    // the account the moment an admin acted.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    suspend(&fixture, None).await;

    fixture
        .client
        .post("/v1/auth/logout/all/challenge")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_reinstatement_restores_writing_and_keeps_the_history() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    suspend(&fixture, Some("mistake")).await;
    upload(&fixture, &bearer, StatusCode::FORBIDDEN).await;

    fixture
        .moderation
        .apply(
            ModerationEvent {
                user_id: UserId::new(user().as_str()),
                action: ModerationAction::Reinstated,
                asset_id: None,
                at: fixture.clock.now(),
                reason: Some("appeal granted".to_owned()),
            },
            Some(Standing::Active),
            fixture.attestation_key.as_ref(),
        )
        .await
        .expect("the moderation store applies");

    upload(&fixture, &bearer, StatusCode::CREATED).await;

    let body = record(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(body["standing"], "active");
    let events = body["events"].as_array().expect("events");
    assert_eq!(
        events.len(),
        2,
        "a reinstatement lifts the suspension and does not erase it"
    );
    assert_eq!(events[1]["action"], "reinstated");
}

/// The record carries each entry in the bytes the server signed, and they verify as one chain under
/// the key it publishes: what a client keeps as evidence.
#[tokio::test]
async fn a_record_is_served_with_its_signed_entries() {
    use base64::Engine as _;
    use capsule_core::crypto::moderation_record::{ModerationEntry, RecordOf, check_record};
    use capsule_server::attestation::ReceiptSigner as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    suspend(&fixture, Some("verified report")).await;
    suspend(&fixture, None).await;

    let body = record(&fixture, &bearer, StatusCode::OK).await;
    let entries: Vec<ModerationEntry> = body["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|event| {
            let entry = event["entry_cbor"].as_str().expect("a signed entry");
            let bytes = base64::engine::general_purpose::STANDARD.decode(entry);
            ModerationEntry::from_canonical_cbor(&bytes.expect("base64")).expect("an entry")
        })
        .collect();
    let account = user();
    let of = RecordOf {
        account: account.as_str(),
        server_id: fixture.attestation_key.server_id(),
        keys: &[fixture.attestation_key.verifying_key()],
    };
    assert_eq!(check_record(of, &[], &entries), Ok(()));
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].core.reason.as_deref(), Some("verified report"));
}

#[tokio::test]
async fn a_takedown_appears_in_the_owners_record_naming_the_asset() {
    // A takedown refuses the bytes; this is the half it owes — the user finds out which asset
    // and when, rather than discovering that a photo silently stopped loading.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    fixture
        .moderation
        .apply(
            ModerationEvent {
                user_id: UserId::new(user().as_str()),
                action: ModerationAction::TakenDown,
                asset_id: Some(capsule_server::store::AssetId::new("asset-9")),
                at: Timestamp::UNIX_EPOCH,
                reason: None,
            },
            None,
            fixture.attestation_key.as_ref(),
        )
        .await
        .expect("the moderation store applies");

    let body = record(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(
        body["standing"], "active",
        "a takedown is about one asset and must not suspend the account"
    );
    let events = body["events"].as_array().expect("events");
    assert_eq!(events[0]["action"], "taken_down");
    assert_eq!(events[0]["asset_id"], "asset-9");
    assert!(
        events[0].get("reason").is_none(),
        "absent is a real answer: a legal hold may come with an obligation not to disclose it"
    );
}

#[tokio::test]
async fn one_accounts_record_is_not_another_s() {
    let fixture = Fixture::working();
    suspend(&fixture, Some("theirs")).await;
    let stranger = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;

    let body = record(&fixture, &stranger, StatusCode::OK).await;
    assert_eq!(body["standing"], "active");
    assert_eq!(body["events"].as_array().expect("events").len(), 0);
}

#[tokio::test]
async fn an_unreachable_moderation_store_refuses_the_upload_rather_than_admitting_it() {
    // Fail closed. A store that cannot answer "is this account suspended" must not be read as
    // "no", or an outage becomes a window in which every suspension is lifted.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    fixture.moderation.set_unavailable(true);

    // The upload surface answers an outage `503` with a retry hint (transfer/upload.md, Hostile
    // Clients); the moderation record's own surface still answers `500`.
    upload(&fixture, &bearer, StatusCode::SERVICE_UNAVAILABLE).await;
    record(&fixture, &bearer, StatusCode::SERVICE_UNAVAILABLE).await;
}

#[tokio::test]
async fn the_moderation_record_requires_a_credential() {
    let fixture = Fixture::working();
    fixture
        .client
        .get("/v1/moderation/record")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

/// POST `body` to `path` as a suspended account.
async fn suspended_post(path: &str, body: Value) -> (StatusCode, Value) {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    suspend(&fixture, None).await;
    let response = fixture
        .client
        .post(path)
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&body)
        .send()
        .await;
    (response.status(), response.json())
}

#[tokio::test]
async fn a_suspended_account_issues_no_share_link() {
    use base64::Engine as _;

    let record = payload(b'm', 64);
    let hash = checksum(&record);
    let (status, body) = suspended_post(
        "/v1/shares",
        serde_json::json!({
            "opaque_id": "abcdef0123456789abcdef0123450001",
            "metadata_hash": hash,
            "serves": [hash],
            "metadata_blob": base64::engine::general_purpose::STANDARD.encode(&record),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "error.moderation.account_suspended");
}

#[tokio::test]
async fn a_suspended_account_provisions_no_drop_link() {
    let (status, body) = suspended_post(
        "/v1/drops/links",
        support::drop_link_request("abcdef0123456789abcdef0123450002"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "error.moderation.account_suspended");
}

#[tokio::test]
async fn a_suspended_account_adopts_no_drop() {
    let envelope =
        support::create_request(&Fixture::working().clock, &payload(b'd', 64), "original");
    let (status, body) = suspended_post(
        "/v1/drops/01937b7c-0000-7000-8000-0000000000dd/adopt",
        serde_json::json!({
            "asset_id": envelope["manifest_envelope"]["file_id"],
            "album_id": envelope["album_id"],
            "hash": envelope["hash"],
            "size": envelope["size"],
            "content_type": envelope["content_type"],
            "crypto_suite_id": envelope["crypto_suite_id"],
            "protocol_version": envelope["protocol_version"],
            "key_mode": "derived",
            "manifest_envelope": envelope["manifest_envelope"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "error.moderation.account_suspended");
}

#[tokio::test]
async fn a_suspended_account_mints_no_capability() {
    let (status, body) = suspended_post(
        &format!("/v1/albums/{}/capabilities", support::album()),
        serde_json::json!({
            "peer": "peer.example",
            "member": "01937b7c-0000-7000-8000-0000000000b0",
            "scope": "read",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "error.moderation.account_suspended");
}

#[tokio::test]
async fn a_suspended_account_publishes_only_rosters_that_grant_nothing() {
    use capsule_server::membership::MemberRole;
    use support::{album, device, identity_header, identity_key, signed_directory_with_device};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let dsk = identity_key();
    fixture
        .client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .header("x-capsule-identity-key", &identity_header(&dsk))
        .body(
            "application/cbor",
            signed_directory_with_device(&dsk, 1, device(), &dsk, "1970-01-01T00:00:00Z"),
        )
        .send()
        .await
        .assert_status(StatusCode::OK);
    fixture
        .client
        .post("/v1/albums")
        .header("authorization", &bearer)
        .json(&serde_json::json!({ "album_id": album().as_str() }))
        .send()
        .await
        .assert_status(StatusCode::CREATED);
    let bob = "01937b7c-0000-7000-8000-0000000000b0";
    let carol = "01937b7c-0000-7000-8000-0000000000c0";
    let (reader, writer) = (MemberRole::Reader, MemberRole::Writer);
    let publish = async |version: u64, members: &[(&str, MemberRole)]| {
        let epoch = u32::try_from(version).expect("a small version");
        let roster = support::signed_roster(&dsk, device(), &album(), version, epoch, members);
        let response = fixture
            .client
            .put(&format!("/v1/albums/{}/roster", album()))
            .header("authorization", &bearer)
            .header("accept", "application/json")
            .json(&serde_json::json!({ "roster_cbor": roster }))
            .send()
            .await;
        (response.status(), response.json::<Value>())
    };
    assert_eq!(
        publish(1, &[(bob, writer), (carol, reader)]).await.0,
        StatusCode::OK
    );
    suspend(&fixture, None).await;

    let dave = "01937b7c-0000-7000-8000-0000000000d0";
    for granting in [
        [(bob, writer), (carol, reader), (dave, reader)].as_slice(),
        // Adding one while removing another still adds.
        &[(dave, reader)],
        // Raising a role grants what the account did not have.
        &[(bob, writer), (carol, writer)],
    ] {
        let (status, body) = publish(2, granting).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "error.moderation.account_suspended");
    }
    // Lowering a role, removing one member, then everyone: access is only withdrawn.
    assert_eq!(
        publish(2, &[(bob, reader), (carol, reader)]).await.0,
        StatusCode::OK
    );
    assert_eq!(publish(3, &[(bob, reader)]).await.0, StatusCode::OK);
    assert_eq!(publish(4, &[]).await.0, StatusCode::OK);
    // A removed member is added back like any other.
    assert_eq!(publish(5, &[(bob, reader)]).await.0, StatusCode::FORBIDDEN);
}

/// A standing that cannot be read admits none of them: an outage lifts no suspension.
#[tokio::test]
async fn an_unreachable_moderation_store_issues_no_share_link() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    fixture.moderation.set_unavailable(true);
    fixture
        .client
        .post("/v1/shares")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&serde_json::json!({
            "opaque_id": "abcdef0123456789abcdef0123450003",
            "metadata_hash": checksum(b"m"),
            "serves": [checksum(b"m")],
            "metadata_blob": "bQ==",
        }))
        .send()
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
}

/// The list is the caller's own, and a block answers the same for an account that does not exist.
#[tokio::test]
async fn a_block_is_listed_to_its_owner_alone_and_tells_nothing_of_the_account() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let nobody = "01937b7c-0000-7000-8000-0000000000b0";
    let other = fixture.other_bearer(nobody).await;
    let send = async |method: &str, path: &str, bearer: &str| {
        let path = format!("/v1/moderation/blocks{path}");
        let request = match method {
            "PUT" => fixture.client.put(&path),
            "DELETE" => fixture.client.delete(&path),
            _ => fixture.client.get(&path),
        };
        let request = request
            .header("authorization", bearer)
            .header("accept", "application/json");
        request.send().await
    };
    let path = format!("/{nobody}");
    for _ in 0..2 {
        let blocked = send("PUT", &path, &bearer).await;
        blocked.assert_status(StatusCode::OK);
    }
    let listed: Value = send("GET", "", &bearer).await.json();
    assert_eq!(listed["blocks"].as_array().expect("a list").len(), 1);
    assert_eq!(listed["blocks"][0]["user_id"], nobody);
    let theirs: Value = send("GET", "", &other).await.json();
    assert_eq!(theirs["blocks"], serde_json::json!([]));

    for _ in 0..2 {
        let lifted = send("DELETE", &path, &bearer).await;
        lifted.assert_status(StatusCode::NO_CONTENT);
    }
    let listed: Value = send("GET", "", &bearer).await.json();
    assert_eq!(listed["blocks"], serde_json::json!([]));
    let malformed = send("PUT", "/not-an-id", &bearer).await;
    malformed.assert_status(StatusCode::BAD_REQUEST);
    let malformed: Value = malformed.json();
    assert_eq!(malformed["code"], "error.request.malformed");
}
