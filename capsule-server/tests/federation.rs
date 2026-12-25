//! Federation, end to end: a peer server pulls a shared album through
//! the **existing** read primitives with a capability, and the lifecycle around that grant.
//!
//! The peer is stood up as what a peer is here — a holder of a capability this server minted,
//! presenting it on `GET /v1/sync?album_id=` and `GET /v1/blob/{hash}` — rather than as a whole
//! second deployment: every rule under test is a property of the credential and the records
//! behind it. What is asserted against the *stores* is asserted against the stores the server
//! actually read, never against a second reading of the response body.
//!
//! The cases named `E2E case 4` are the server half of the fourth E2E case (the index is in
//! `capsule-e2e/src/lib.rs`); the client
//! half (Bob's client renders) is `capsule-e2e`'s.

mod support;

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::{HybridSigningKey, HybridVerifyingKey};
use capsule_server::activity::ActivityStore as _;
use capsule_server::auth::OperationalKey;
use capsule_server::blob::{BlobStore, ContentAddress};
use capsule_server::counter::{CounterKey, CounterStore as _, budgets};
use capsule_server::federation::scheme::REQUEST_FRESHNESS;
use capsule_server::federation::{
    CapabilityCodec, CapabilityRecord, CapabilityStore as _, MintRequest, PeerAdministration,
    PeerId, PeerStore as _, Scope,
};
use capsule_server::index::{
    AssetIndex, BlobRecord, LifecycleOp, OpAction, OpBlob, OpOutcome, PendingAsset, ServingHold,
};
use capsule_server::membership::{MemberRole, MembershipStore as _, RosterRecord};
use capsule_server::moderation::ModerationStore as _;
use capsule_server::store::{AlbumId, AssetId, BlobRole, Clock as _, UserId};
use capsule_server::sync::CursorScope;
use jiff::{SignedDuration, Timestamp};
use kynos::http::StatusCode;
use serde_json::Value;
use support::{Fixture, PROTOCOL_VERSION, SERVER_ORIGIN, album, owner, second_album};

/// The peer server Bob's account lives on.
const PEER: &str = "other.test";

/// Bob, the member the owner shares with, as the owner lists him on the roster.
const BOB: &str = "01937b7c-0000-7000-8000-0000000000b0";

/// Another member, who is not blocked.
const CAROL: &str = "01937b7c-0000-7000-8000-0000000000c0";

/// A second member, for the cases that need a roster to change without Bob leaving it.
const OTHER_MEMBER: &str = "01937b7c-0000-7000-8000-0000000000c0";

/// Put `bytes` in the blob store at their own address and return it.
async fn store_blob(fixture: &Fixture, bytes: &[u8]) -> ContentAddress {
    let address = ContentAddress::parse(&support::checksum(bytes)).expect("a content address");
    fixture
        .blobs
        .put(&address, bytes)
        .await
        .expect("the in-memory store accepts");
    address
}

/// Record one finalized blob against `asset`.
async fn record(fixture: &Fixture, asset: &AssetId, role: BlobRole, address: &ContentAddress) {
    fixture
        .index
        .record_blob(
            asset,
            BlobRecord {
                role,
                address: address.clone(),
                size: 32,
                manifest_sha256: None,
                named: None,
                amk_version: None,
                finalized_at: Timestamp::UNIX_EPOCH,
            },
        )
        .await
        .expect("the index records");
}

/// Publish `asset` into `into` with a provenance blob behind it; returns the sequence number.
async fn publish_into(fixture: &Fixture, asset: &str, into: &AlbumId) -> u64 {
    let id = AssetId::new(asset);
    fixture
        .index
        .reserve(PendingAsset {
            created_by: capsule_server::store::UserId::new(owner().as_str()),
            asset_id: id.clone(),
            owner_id: owner(),
            album_id: into.clone(),
            protocol_version: PROTOCOL_VERSION.to_owned(),
            crypto_suite_id: 1,
            created_at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index reserves");
    let provenance = store_blob(fixture, format!("manifest-{asset}").as_bytes()).await;
    record(fixture, &id, BlobRole::Provenance, &provenance).await;
    let metadata = store_blob(fixture, format!("metadata-{asset}").as_bytes()).await;
    match fixture
        .index
        .record_blob(
            &id,
            BlobRecord {
                role: BlobRole::Metadata,
                address: metadata,
                size: 32,
                manifest_sha256: None,
                named: None,
                amk_version: None,
                finalized_at: Timestamp::UNIX_EPOCH,
            },
        )
        .await
        .expect("the index records")
    {
        capsule_server::index::BlobOutcome::Recorded {
            minted: Some(seq), ..
        } => seq,
        other => panic!("landing the index tier answered {other:?}"),
    }
}

/// Provision the seeded album to the seeded account.
async fn provision(fixture: &Fixture, bearer: &str) {
    fixture
        .client
        .post("/v1/albums")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .json(&serde_json::json!({ "album_id": album().as_str() }))
        .send()
        .await
        .assert_status(StatusCode::CREATED);
}

/// The seeded album's roster at `version` (and epoch `version`), naming `members`.
async fn roster(fixture: &Fixture, version: u64, members: &[(&str, MemberRole)]) {
    fixture
        .members
        .apply_roster(
            RosterRecord {
                album_id: album(),
                roster_version: version,
                amk_epoch: version,
                attested_by_device: support::device(),
                received_at: Timestamp::UNIX_EPOCH,
                document: format!("federation-test-v{version}").into_bytes(),
            },
            members
                .iter()
                .map(|(user, role)| (UserId::new(*user), *role))
                .collect(),
        )
        .await
        .expect("the store applies");
}

/// A capability this server minted for `peer` over the seeded album, carrying Bob's membership
/// at `granted_epoch`, recorded exactly as the mint route records one.
///
/// Returns the bearer header value and the `jti`.
async fn capability(
    fixture: &Fixture,
    peer: &str,
    scope: Scope,
    granted_epoch: u64,
) -> (String, String) {
    capability_over(
        fixture,
        &fixture.codec,
        peer,
        &album(),
        scope,
        granted_epoch,
    )
    .await
}

/// As [`capability`], over `codec` and `album`, with `peer`'s request key pinned as an operator
/// pins it — the key [`page`], [`fetch`] and [`refresh`] sign with.
async fn capability_over(
    fixture: &Fixture,
    codec: &CapabilityCodec,
    peer: &str,
    album: &AlbumId,
    scope: Scope,
    granted_epoch: u64,
) -> (String, String) {
    support::pin_request_key(fixture, peer).await;
    unpinned_capability(fixture, codec, peer, album, scope, granted_epoch).await
}

/// As [`capability_over`], leaving the peer store as it is.
async fn unpinned_capability(
    fixture: &Fixture,
    codec: &CapabilityCodec,
    peer: &str,
    album: &AlbumId,
    scope: Scope,
    granted_epoch: u64,
) -> (String, String) {
    let minted = codec
        .mint(&MintRequest {
            peer: PeerId::new(peer),
            album: album.clone(),
            scope,
            min_protocol_version: PROTOCOL_VERSION.to_owned(),
            ttl: SignedDuration::from_hours(6),
        })
        .expect("it mints");
    fixture
        .revocations
        .issue(CapabilityRecord {
            jti: minted.grant.jti.clone(),
            album_id: album.clone(),
            peer_id: PeerId::new(peer),
            member: UserId::new(BOB),
            scope,
            granted_epoch,
            min_protocol_version: PROTOCOL_VERSION.to_owned(),
            issued_at: minted.grant.issued_at,
            expires_at: minted.grant.expires_at,
            not_after: minted.grant.expires_at,
            revoked_at: None,
            refreshed_to: None,
        })
        .await
        .expect("the store records");
    (format!("Bearer {}", minted.token), minted.grant.jti)
}

/// A fixture with the album provisioned, Bob on its roster at epoch 1, two assets in the
/// album and one elsewhere; returns the fixture and the album's two sequence numbers.
async fn shared() -> (Fixture, Vec<u64>) {
    shared_on(Fixture::working()).await
}

/// As [`shared`], on `fixture`.
async fn shared_on(fixture: Fixture) -> (Fixture, Vec<u64>) {
    let owner_bearer = fixture.bearer().await;
    provision(&fixture, &owner_bearer).await;
    publish_into(&fixture, "shared-1", &album()).await;
    publish_into(&fixture, "private-1", &second_album()).await;
    publish_into(&fixture, "shared-2", &album()).await;
    roster(&fixture, 1, &[(BOB, MemberRole::Reader)]).await;
    (fixture, vec![1, 2])
}

/// Ask for a page as `bearer`, signed as the peer signs, and return the raw response.
///
/// Every helper signs whatever it presents: a session token ignores the header, so signing it
/// too is the case that proves it does.
async fn page(fixture: &Fixture, bearer: &str, query: &str) -> kynos::test::TestResponse {
    let path = if query.is_empty() {
        "/v1/sync".to_owned()
    } else {
        format!("/v1/sync?{query}")
    };
    let signature = support::request_signature(fixture, "GET", &path, bearer);
    page_signed(fixture, bearer, &path, Some(&signature)).await
}

/// `GET path` as `bearer`, carrying `signature` verbatim, or none.
async fn page_signed(
    fixture: &Fixture,
    bearer: &str,
    path: &str,
    signature: Option<&str>,
) -> kynos::test::TestResponse {
    let request = fixture
        .client
        .get(path)
        .header("authorization", bearer)
        .header("accept", "application/json");
    match signature {
        Some(signature) => request.header(SIGNATURE, signature),
        None => request,
    }
    .send()
    .await
}

/// The request-signature header, as the contract names it.
const SIGNATURE: &str = "x-capsule-request-signature";

/// The seeded album's page query.
fn album_query() -> String {
    format!("album_id={}", album())
}

// ===========================================================================================
// The pull path: the sync feed under a capability
// ===========================================================================================

/// E2E case 4 (server half): a peer holding a capability pulls the album's page.
#[tokio::test]
async fn a_peer_pulls_the_albums_page_with_a_capability() {
    let (fixture, expected) = shared().await;
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;

    let response = page(&fixture, &bearer, &album_query()).await;
    response.assert_status(StatusCode::OK);
    let body: Value = response.json();
    let entries = body["entries"].as_array().expect("an array");
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry["sync_seq"].as_u64().expect("a position"))
            .collect::<Vec<_>>(),
        expected,
        "the album's own sequence, in order"
    );
    assert!(
        entries
            .iter()
            .all(|entry| entry["album_id"] == album().as_str()),
        "nothing from the owner's other albums"
    );
    assert_eq!(body["has_more"], false);

    // The cursor is the peer's own: it decodes for `(peer, album)` and resumes there.
    let cursor = body["next_cursor"].as_str().expect("a cursor").to_owned();
    assert_eq!(
        fixture.cursors.decode(
            &CursorScope::peer(&PeerId::new(PEER), &album()),
            Some(&cursor)
        ),
        Ok(Some(capsule_server::sync::CursorPosition {
            epoch: 0,
            position: expected[1]
        }))
    );
    let resumed = page(
        &fixture,
        &bearer,
        &format!("{}&cursor={cursor}", album_query()),
    )
    .await;
    resumed.assert_status(StatusCode::OK);
    let resumed: Value = resumed.json();
    assert!(resumed["entries"].as_array().expect("an array").is_empty());

    // The peer's cursor is nobody else's: not Bob's own album page, and not another peer's.
    let bob = fixture.other_bearer(BOB).await;
    let crossed = page(
        &fixture,
        &bob,
        &format!("{}&cursor={cursor}", album_query()),
    )
    .await;
    crossed.assert_status(StatusCode::BAD_REQUEST);
    let crossed: Value = crossed.json();
    assert_eq!(crossed["code"], "error.sync.cursor_invalid");
    let (other_peer, _) = capability(&fixture, "third.test", Scope::Read, 1).await;
    let crossed = page(
        &fixture,
        &other_peer,
        &format!("{}&cursor={cursor}", album_query()),
    )
    .await;
    crossed.assert_status(StatusCode::BAD_REQUEST);
    let crossed: Value = crossed.json();
    assert_eq!(crossed["code"], "error.sync.cursor_invalid");
}

#[tokio::test]
async fn a_session_token_on_the_feed_is_unchanged_by_the_capability_arm() {
    // The account arm is the same code path it was: the owner's feed, and Bob's album page.
    let (fixture, expected) = shared().await;
    let owner_bearer = fixture.bearer().await;
    let own = page(&fixture, &owner_bearer, "").await;
    own.assert_status(StatusCode::OK);
    let own: Value = own.json();
    assert_eq!(own["entries"].as_array().expect("an array").len(), 3);

    let bob = fixture.other_bearer(BOB).await;
    let body = page(&fixture, &bob, &album_query()).await;
    body.assert_status(StatusCode::OK);
    let body: Value = body.json();
    assert_eq!(
        body["entries"]
            .as_array()
            .expect("an array")
            .iter()
            .map(|entry| entry["sync_seq"].as_u64().expect("a position"))
            .collect::<Vec<_>>(),
        expected
    );
}

/// Move `asset` to trash with a signed delete chained onto its head, its window still open.
async fn trash(fixture: &Fixture, asset: &AssetId) {
    let delete = b"signed-delete-for-shared-1";
    let provenance = store_blob(fixture, delete).await;
    let chain_head = fixture
        .index
        .read(asset)
        .await
        .expect("the index reads")
        .expect("the row exists")
        .chain_head;
    let outcome = fixture
        .index
        .apply_op(LifecycleOp {
            terms: capsule_server::index::DeleteTerms::by_owner(&owner()),
            asset_id: asset.clone(),
            owner_id: owner(),
            album_id: album(),
            action: OpAction::Delete,
            manifest_hash: Hash32::from_bytes([0xde; 32]),
            prior_provenance_hash: chain_head,
            amk_version: 1,
            provenance: OpBlob {
                address: provenance,
                size: delete.len() as u64,
            },
            metadata: None,
            original: None,
            releases: None,
            retention_until: Some(Timestamp::MAX),
            at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index applies");
    assert!(
        matches!(outcome, OpOutcome::Applied { .. }),
        "the delete applies: {outcome:?}"
    );
}

/// The tombstone named by `asset` on `body`'s page.
fn tombstone<'a>(body: &'a Value, asset: &str) -> &'a Value {
    body["entries"]
        .as_array()
        .expect("an array")
        .iter()
        .find(|entry| entry["asset_id"] == asset && entry["change"] == "deleted")
        .expect("the page carries the tombstone")
}

/// A tombstone names the blobs a restore needs on the owner's own feed only. On the album page,
/// the peer's and a member's alike, it carries its record and no byte reference: a peer's
/// puller binds a delete to no metadata blob, so one on an older server would refuse the page.
#[tokio::test]
async fn a_tombstone_names_restore_blobs_on_the_owners_feed_and_none_on_an_album_page() {
    let (fixture, _) = shared().await;
    let asset = AssetId::new("shared-1");
    let original = store_blob(&fixture, b"original-of-shared-1").await;
    record(&fixture, &asset, BlobRole::Original, &original).await;
    trash(&fixture, &asset).await;

    let owner_bearer = fixture.bearer().await;
    let own = page(&fixture, &owner_bearer, "").await;
    own.assert_status(StatusCode::OK);
    let own: Value = own.json();
    let entry = tombstone(&own, "shared-1");
    assert!(
        entry["metadata_blob"].is_string(),
        "the owner's feed names the live metadata blob a restore needs"
    );
    assert_eq!(
        entry["blobs"],
        serde_json::json!([{ "role": "original", "hash": original.as_str(), "size": 32 }])
    );
    assert_eq!(entry["original_held"], true);

    let (peer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    let bob = fixture.other_bearer(BOB).await;
    for (who, bearer) in [("a peer", &peer), ("a member", &bob)] {
        let body = page(&fixture, bearer, &album_query()).await;
        body.assert_status(StatusCode::OK);
        let body: Value = body.json();
        let entry = tombstone(&body, "shared-1");
        assert!(
            entry["manifest_cbor"].is_string(),
            "{who}: the delete record still rides the tombstone"
        );
        assert!(
            entry["metadata_blob"].is_null(),
            "{who}: an album page's tombstone names no metadata blob"
        );
        assert_eq!(entry["blobs"], serde_json::json!([]), "{who}");
        assert_eq!(entry["original_held"], false, "{who}");
    }
}

#[tokio::test]
async fn a_capability_for_another_album_or_no_album_is_an_audience_mismatch() {
    let (fixture, _) = shared().await;
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;

    // A peer has no "own feed".
    let none = page(&fixture, &bearer, "").await;
    none.assert_status(StatusCode::FORBIDDEN);
    let none: Value = none.json();
    assert_eq!(none["code"], "error.federation.audience_mismatch");

    // And the capability is for one album only, whether or not the other exists.
    let other = page(&fixture, &bearer, &format!("album_id={}", second_album())).await;
    other.assert_status(StatusCode::FORBIDDEN);
    let other: Value = other.json();
    assert_eq!(other["code"], "error.federation.audience_mismatch");
}

#[tokio::test]
async fn a_capability_whose_member_left_the_roster_is_refused_and_a_re_admission_needs_a_fresh_one()
{
    // The epoch is the server-side half of the grant. A member removed and re-admitted at a
    // later epoch gets a fresh membership; the old capability was minted for one that ended.
    let (fixture, _) = shared().await;
    let (old, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    page(&fixture, &old, &album_query())
        .await
        .assert_status(StatusCode::OK);

    roster(&fixture, 2, &[]).await;
    let removed = page(&fixture, &old, &album_query()).await;
    removed.assert_status(StatusCode::FORBIDDEN);
    let removed: Value = removed.json();
    assert_eq!(removed["code"], "error.sync.album_access_denied");

    roster(&fixture, 3, &[(BOB, MemberRole::Reader)]).await;
    let stale = page(&fixture, &old, &album_query()).await;
    stale.assert_status(StatusCode::FORBIDDEN);
    let stale: Value = stale.json();
    assert_eq!(
        stale["code"], "error.sync.album_access_denied",
        "re-admitted at epoch 3, and the grant was for epoch 1"
    );

    let (fresh, _) = capability(&fixture, PEER, Scope::Read, 3).await;
    page(&fixture, &fresh, &album_query())
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_revoked_capability_is_refused_with_its_code_and_appears_on_the_list() {
    let (fixture, _) = shared().await;
    let (bearer, jti) = capability(&fixture, PEER, Scope::Read, 1).await;
    page(&fixture, &bearer, &album_query())
        .await
        .assert_status(StatusCode::OK);

    fixture
        .revocations
        .revoke_issued(&jti, fixture.clock.now())
        .await
        .expect("revokes");

    let refused = page(&fixture, &bearer, &album_query()).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.capability_revoked");
    assert_eq!(
        fixture
            .counters
            .peek(
                &CounterKey::PeerRequests(PEER.to_owned()),
                budgets::PEER_REQUESTS,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers"),
        capsule_server::counter::Verdict::Admitted {
            remaining: budgets::PEER_REQUESTS.limit - 1
        },
        "the admitted page was charged; the revoked presentation was not"
    );

    // And a peer polling the published list sees the same fact.
    let list: Value = fixture
        .client
        .get("/.well-known/capsule/revoked-jti")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    assert!(
        list["revoked"]
            .as_array()
            .expect("an array")
            .iter()
            .any(|token| token["jti"] == jti),
        "{list}"
    );
}

#[tokio::test]
async fn a_blocked_peer_is_refused_before_anything_is_charged() {
    let (fixture, _) = shared().await;
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    fixture
        .peers
        .block(&PeerId::new(PEER), fixture.clock.now(), None)
        .await
        .expect("blocks");

    let refused = page(&fixture, &bearer, &album_query()).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.moderation.server_blocked");
    assert!(
        fixture
            .counters
            .peek(
                &CounterKey::PeerRequests(PEER.to_owned()),
                budgets::PEER_REQUESTS,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers")
            == capsule_server::counter::Verdict::Admitted {
                remaining: budgets::PEER_REQUESTS.limit
            },
        "a blocked peer's request is not charged"
    );

    fixture
        .peers
        .unblock(&PeerId::new(PEER))
        .await
        .expect("unblocks");
    page(&fixture, &bearer, &album_query())
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_peers_budget_is_enforced_and_resets_with_the_window() {
    // Invariant 21. The budget is spent through the counter port directly up to its last hit —
    // ten thousand requests through the router would be a test of the router's speed — and the
    // last two are real requests, so the `429` is the route's.
    let (fixture, _) = shared().await;
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    let key = CounterKey::PeerRequests(PEER.to_owned());
    for _ in 1..budgets::PEER_REQUESTS.limit {
        fixture
            .counters
            .hit(&key, budgets::PEER_REQUESTS, fixture.clock.now())
            .await
            .expect("the counter answers");
    }

    page(&fixture, &bearer, &album_query())
        .await
        .assert_status(StatusCode::OK);
    let refused = page(&fixture, &bearer, &album_query()).await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.rate_budget_exceeded");

    // Another peer is its own boundary.
    let (other, _) = capability(&fixture, "third.test", Scope::Read, 1).await;
    page(&fixture, &other, &album_query())
        .await
        .assert_status(StatusCode::OK);

    fixture.clock.advance(budgets::PEER_REQUESTS.window);
    page(&fixture, &bearer, &album_query())
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_capability_this_server_did_not_issue_is_unauthenticated() {
    let (fixture, _) = shared().await;

    // Another server's key, claiming to be this one.
    let foreign = CapabilityCodec::from_pkcs8(
        &support::signing_key_der(),
        SERVER_ORIGIN,
        fixture.clock.clone(),
    )
    .expect("a key parses");
    let forged = foreign
        .mint(&MintRequest {
            peer: PeerId::new(PEER),
            album: album(),
            scope: Scope::Read,
            min_protocol_version: PROTOCOL_VERSION.to_owned(),
            ttl: SignedDuration::from_hours(1),
        })
        .expect("it mints");
    page(
        &fixture,
        &format!("Bearer {}", forged.token),
        &album_query(),
    )
    .await
    .assert_status(StatusCode::UNAUTHORIZED);

    // This server's key, but a jti the store never recorded: minted and thrown away.
    let unrecorded = fixture
        .codec
        .mint(&MintRequest {
            peer: PeerId::new(PEER),
            album: album(),
            scope: Scope::Read,
            min_protocol_version: PROTOCOL_VERSION.to_owned(),
            ttl: SignedDuration::from_hours(1),
        })
        .expect("it mints");
    page(
        &fixture,
        &format!("Bearer {}", unrecorded.token),
        &album_query(),
    )
    .await
    .assert_status(StatusCode::UNAUTHORIZED);

    // And an expired one, on the clock.
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    fixture.clock.advance(SignedDuration::from_hours(7));
    page(&fixture, &bearer, &album_query())
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_store_that_cannot_answer_a_peer_is_an_outage_never_an_admission() {
    let (fixture, _) = shared().await;
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;

    // The capability store, at the authenticator.
    fixture.revocations.set_unavailable(true);
    page(&fixture, &bearer, &album_query())
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    fixture.revocations.set_unavailable(false);

    // The membership store, at the route.
    fixture.members.set_unavailable(true);
    let refused = page(&fixture, &bearer, &album_query()).await;
    refused.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.sync.unavailable");
    fixture.members.set_unavailable(false);
}

// ===========================================================================================
// The binding: a capability is presented by its peer (#949)
// ===========================================================================================

#[tokio::test]
async fn a_capability_without_its_peers_signature_over_this_request_is_unauthenticated() {
    let (fixture, _) = shared().await;
    // Off the epoch, so an instant before "now" is still a Unix second the header can carry.
    fixture.clock.advance(SignedDuration::from_hours(1));
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    let (sibling, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    let path = format!("/v1/sync?{}", album_query());
    let now = fixture.clock.now();
    let (pair, _) = support::request_keypair();
    let (stranger, _) = support::peer_keypair();
    let past_freshness = REQUEST_FRESHNESS + SignedDuration::from_secs(1);

    let cases = [
        ("absent", None),
        ("malformed", Some("t=0, n=short, s=none".to_owned())),
        (
            "stale",
            Some(support::request_signature_by(
                &pair,
                now - past_freshness,
                "GET",
                &path,
                &bearer,
            )),
        ),
        (
            "pre-signed for later",
            Some(support::request_signature_by(
                &pair,
                now + past_freshness,
                "GET",
                &path,
                &bearer,
            )),
        ),
        (
            "made by another key",
            Some(support::request_signature_by(
                &stranger, now, "GET", &path, &bearer,
            )),
        ),
        (
            "made for another path",
            Some(support::request_signature_by(
                &pair,
                now,
                "GET",
                "/v1/blob/aaaa",
                &bearer,
            )),
        ),
        (
            "made for another method",
            Some(support::request_signature_by(
                &pair, now, "POST", &path, &bearer,
            )),
        ),
        (
            "made for another capability",
            Some(support::request_signature_by(
                &pair, now, "GET", &path, &sibling,
            )),
        ),
    ];
    for (case, signature) in &cases {
        page_signed(&fixture, &bearer, &path, signature.as_deref())
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        assert!(
            fixture
                .counters
                .peek(
                    &CounterKey::PeerRequests(PEER.to_owned()),
                    budgets::PEER_REQUESTS,
                    fixture.clock.now(),
                )
                .await
                .expect("the counter answers")
                .admits(),
            "{case}: the budget is untouched"
        );
    }
    uncharged(
        &fixture,
        &CounterKey::PeerRequests(PEER.to_owned()),
        budgets::PEER_REQUESTS,
    )
    .await;

    // The edges of the window are inside it, and the peer's own signature over this request is
    // the one that is admitted.
    for at in [now - REQUEST_FRESHNESS, now + REQUEST_FRESHNESS, now] {
        let signature = support::request_signature_by(&pair, at, "GET", &path, &bearer);
        page_signed(&fixture, &bearer, &path, Some(&signature))
            .await
            .assert_status(StatusCode::OK);
    }
}

#[tokio::test]
async fn a_signed_request_is_accepted_once_and_a_replay_costs_the_peer_nothing() {
    let (fixture, _) = shared().await;
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    let path = format!("/v1/sync?{}", album_query());
    let signature = support::request_signature(&fixture, "GET", &path, &bearer);

    page_signed(&fixture, &bearer, &path, Some(&signature))
        .await
        .assert_status(StatusCode::OK);
    page_signed(&fixture, &bearer, &path, Some(&signature))
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    // Still a replay a minute later, while the signature is fresh.
    fixture.clock.advance(SignedDuration::from_mins(1));
    page_signed(&fixture, &bearer, &path, Some(&signature))
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    assert_eq!(
        fixture
            .counters
            .peek(
                &CounterKey::PeerRequests(PEER.to_owned()),
                budgets::PEER_REQUESTS,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers"),
        capsule_server::counter::Verdict::Admitted {
            remaining: budgets::PEER_REQUESTS.limit - 1
        },
        "only the first presentation was charged to the peer"
    );

    // The same nonce under another request is the same replay: it is the peer's nonce, not the
    // request's.
    let blob = format!("/v1/blob/{}", support::checksum(b"anything"));
    let nonce = capsule_server::federation::scheme::RequestSignature::parse(&signature)
        .expect("the suite's signature parses")
        .nonce;
    let replayed = resign_with_nonce(&fixture, "GET", &blob, &bearer, &nonce);
    fixture
        .client
        .get(&blob)
        .header("authorization", &bearer)
        .header(SIGNATURE, &replayed)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

/// A signature by the suite's request key over `method path` and `bearer`, now, reusing `nonce`.
fn resign_with_nonce(
    fixture: &Fixture,
    method: &str,
    path: &str,
    bearer: &str,
    nonce: &str,
) -> String {
    use capsule_server::federation::scheme::RequestClaim;

    let token = bearer.strip_prefix("Bearer ").unwrap_or(bearer);
    let claim = RequestClaim::new(method, path, token, fixture.clock.now().as_second(), nonce);
    claim
        .sign(&support::request_keypair().0)
        .expect("a claim encodes")
        .to_header_value()
}

#[tokio::test]
async fn a_peer_with_no_pinned_key_cannot_present_a_capability() {
    let (fixture, _) = shared().await;

    // Never recorded at all.
    let (never, _) = unpinned_capability(
        &fixture,
        &fixture.codec,
        "unpinned.test",
        &album(),
        Scope::Read,
        1,
    )
    .await;
    page(&fixture, &never, &album_query())
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    // Recorded by a block alone, which carries no key.
    fixture
        .peers
        .block(&PeerId::new("blocked.test"), fixture.clock.now(), None)
        .await
        .expect("blocks");
    let (blocked, _) = unpinned_capability(
        &fixture,
        &fixture.codec,
        "blocked.test",
        &album(),
        Scope::Read,
        1,
    )
    .await;
    page(&fixture, &blocked, &album_query())
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    // Pinning the key is what admits it.
    support::pin_request_key(&fixture, "unpinned.test").await;
    page(&fixture, &never, &album_query())
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_request_the_route_refuses_with_a_code_spends_no_nonce() {
    // A blocked peer is told `403` and a peer over budget `429`, each by the route; neither
    // spends the nonce, so the same signed request is admitted once the refusal lifts.
    let (fixture, _) = shared().await;
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    let path = format!("/v1/sync?{}", album_query());

    let signature = support::request_signature(&fixture, "GET", &path, &bearer);
    fixture
        .peers
        .block(&PeerId::new(PEER), fixture.clock.now(), None)
        .await
        .expect("blocks");
    page_signed(&fixture, &bearer, &path, Some(&signature))
        .await
        .assert_status(StatusCode::FORBIDDEN);
    fixture
        .peers
        .unblock(&PeerId::new(PEER))
        .await
        .expect("unblocks");
    page_signed(&fixture, &bearer, &path, Some(&signature))
        .await
        .assert_status(StatusCode::OK);

    let signature = support::request_signature(&fixture, "GET", &path, &bearer);
    let key = CounterKey::PeerRequests(PEER.to_owned());
    for _ in 1..budgets::PEER_REQUESTS.limit {
        fixture
            .counters
            .hit(&key, budgets::PEER_REQUESTS, fixture.clock.now())
            .await
            .expect("the counter answers");
    }
    page_signed(&fixture, &bearer, &path, Some(&signature))
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture
        .counters
        .reset(&key)
        .await
        .expect("the counter resets");
    page_signed(&fixture, &bearer, &path, Some(&signature))
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_full_request_nonce_partition_refuses_closed_never_open() {
    // One window per partition, so the first admitted request fills the nonce partition and a
    // second, honestly signed with a fresh nonce, meets it full.
    let (fixture, _) = shared_on(Fixture::with_counter_ceiling(1)).await;
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    page(&fixture, &bearer, &album_query())
        .await
        .assert_status(StatusCode::OK);

    page(&fixture, &bearer, &album_query())
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);

    // Room returns as the windows lapse, and so does the peer.
    fixture
        .clock
        .advance(budgets::FEDERATED_REQUEST_NONCE.window);
    page(&fixture, &bearer, &album_query())
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_session_token_ignores_the_request_signature_header() {
    let (fixture, _) = shared().await;
    let owner_bearer = fixture.bearer().await;
    for signature in [None, Some("not a signature")] {
        page_signed(&fixture, &owner_bearer, "/v1/sync", signature)
            .await
            .assert_status(StatusCode::OK);
    }
}

#[tokio::test]
async fn the_blob_and_refresh_routes_are_bound_to_the_peer_too() {
    let (fixture, _) = shared().await;
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    let blob = format!("/v1/blob/{}", support::checksum(b"anything"));
    fixture
        .client
        .get(&blob)
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    fixture
        .client
        .post("/v1/federation/capabilities/refresh")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    // A signature over the read does not admit the refresh.
    let read = support::request_signature(&fixture, "GET", &blob, &bearer);
    fixture
        .client
        .post("/v1/federation/capabilities/refresh")
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .header(SIGNATURE, &read)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

// ===========================================================================================
// The pull path: blob bytes under a capability
// ===========================================================================================

/// Fetch `address` as `bearer` and return the raw response.
async fn fetch(
    fixture: &Fixture,
    bearer: &str,
    address: &ContentAddress,
) -> kynos::test::TestResponse {
    let path = format!("/v1/blob/{address}");
    let signature = support::request_signature(fixture, "GET", &path, bearer);
    fixture
        .client
        .get(&path)
        .header("authorization", bearer)
        .header(SIGNATURE, &signature)
        .send()
        .await
}

/// Publish an asset into `into` carrying an original and a derivative, and return their
/// addresses.
///
/// Landed first — a reserved row is not a reference, so its blobs resolve to `404` for
/// everybody — and the two roles recorded onto it after.
async fn two_roles(
    fixture: &Fixture,
    asset: &str,
    into: &AlbumId,
) -> (ContentAddress, ContentAddress) {
    publish_into(fixture, asset, into).await;
    let id = AssetId::new(asset);
    let original = store_blob(fixture, format!("original-{asset}").as_bytes()).await;
    record(fixture, &id, BlobRole::Original, &original).await;
    let derivative = store_blob(fixture, format!("derivative-{asset}").as_bytes()).await;
    record(fixture, &id, BlobRole::Derivative, &derivative).await;
    (original, derivative)
}

/// E2E case 4 (server half): the peer fetches the bytes the page named.
#[tokio::test]
async fn a_peer_fetches_the_albums_blobs_and_a_derivative_only_grant_is_refused_the_original() {
    let (fixture, _) = shared().await;
    let (original, derivative) = two_roles(&fixture, "shared-3", &album()).await;

    // `read` covers both roles, and the bytes are the bytes.
    let (full, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    let served = fetch(&fixture, &full, &original).await;
    served.assert_status(StatusCode::OK);
    assert_eq!(served.bytes().as_ref(), b"original-shared-3");
    fetch(&fixture, &full, &derivative)
        .await
        .assert_status(StatusCode::OK);

    // `read-derivative-only` is refused the original, by the blob's server-visible role and not
    // by anything the peer said it was fetching.
    let (thumbs, _) = capability(&fixture, PEER, Scope::ReadDerivativeOnly, 1).await;
    let refused = fetch(&fixture, &thumbs, &original).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.scope_insufficient");
    fetch(&fixture, &thumbs, &derivative)
        .await
        .assert_status(StatusCode::OK);
}

/// The owner's `peer.served` events, newest first, read past the HTTP surface.
async fn peer_served(fixture: &Fixture) -> Vec<capsule_server::activity::ActivityEvent> {
    fixture.activity_settled().await;
    fixture
        .activity
        .recent(&support::user(), Timestamp::MIN, 1_000)
        .await
        .expect("the in-memory log reads")
        .into_iter()
        .filter(|event| event.kind == capsule_server::activity::ActivityKind::PeerServed)
        .collect()
}

#[tokio::test]
async fn a_peers_fetches_land_in_the_owners_log_once_per_window_naming_the_peer_only() {
    let (fixture, _) = shared().await;
    let (original, derivative) = two_roles(&fixture, "served", &album()).await;

    // The owner's own fetches are not an event about the account.
    let owner_bearer = fixture.bearer().await;
    fetch(&fixture, &owner_bearer, &original)
        .await
        .assert_status(StatusCode::OK);
    assert!(peer_served(&fixture).await.is_empty());

    // A refused fetch serves nothing and records nothing.
    let (thumbs, _) = capability(&fixture, PEER, Scope::ReadDerivativeOnly, 1).await;
    fetch(&fixture, &thumbs, &original)
        .await
        .assert_status(StatusCode::FORBIDDEN);
    assert!(peer_served(&fixture).await.is_empty());

    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    for address in [&original, &derivative, &original] {
        fetch(&fixture, &bearer, address)
            .await
            .assert_status(StatusCode::OK);
    }
    let events = peer_served(&fixture).await;
    assert_eq!(events.len(), 1, "three blobs in one window are one event");
    assert_eq!(events[0].subject.as_deref(), Some(PEER));
    assert_eq!(events[0].session_id, None);
    for address in [&original, &derivative] {
        assert!(
            !format!("{:?}", events[0]).contains(address.as_str()),
            "the event carries no content address"
        );
    }

    // Another peer is its own window, and the next window writes the first again.
    let (other, _) = capability(&fixture, "third.test", Scope::Read, 1).await;
    fetch(&fixture, &other, &original)
        .await
        .assert_status(StatusCode::OK);
    fixture
        .clock
        .advance(capsule_server::activity::DETACHED_COALESCE_WINDOW);
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    fetch(&fixture, &bearer, &original)
        .await
        .assert_status(StatusCode::OK);
    let subjects: Vec<Option<String>> = peer_served(&fixture)
        .await
        .into_iter()
        .map(|event| event.subject)
        .collect();
    assert_eq!(
        subjects,
        [
            Some(PEER.to_owned()),
            Some("third.test".to_owned()),
            Some(PEER.to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_peers_bytes_budget_refuses_a_delivery_that_does_not_fit_and_charges_no_revalidation() {
    // Invariant 21's bytes half (#476). The budget is spent through the counter port up to its
    // last kibibyte, and the refusal is the route's: a blob that does not fit what is left is a
    // `429` in place of its body.
    let (fixture, _) = shared().await;
    let (original, _) = two_roles(&fixture, "shared-bytes", &album()).await;
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    let key = CounterKey::PeerBytes(PEER.to_owned());
    fixture
        .counters
        .charge(
            &key,
            budgets::PEER_KIBIBYTES.limit,
            budgets::PEER_KIBIBYTES,
            fixture.clock.now(),
        )
        .await
        .expect("the counter answers");

    let refused = fetch(&fixture, &bearer, &original).await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.rate_budget_exceeded");

    // A revalidation sends none of the blob, so a spent bytes budget does not refuse it.
    let path = format!("/v1/blob/{original}");
    let signature = support::request_signature(&fixture, "GET", &path, &bearer);
    fixture
        .client
        .get(&path)
        .header("authorization", &bearer)
        .header(SIGNATURE, &signature)
        .header("if-none-match", &format!("\"{original}\""))
        .send()
        .await
        .assert_status(StatusCode::NOT_MODIFIED);

    // Another peer is its own boundary, and the window turning gives the bytes back.
    let (other, _) = capability(&fixture, "third.test", Scope::Read, 1).await;
    fetch(&fixture, &other, &original)
        .await
        .assert_status(StatusCode::OK);
    fixture.clock.advance(budgets::PEER_KIBIBYTES.window);
    fetch(&fixture, &bearer, &original)
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_peer_on_probation_is_held_to_the_smaller_events_budget() {
    // A peer the operator pinned just now is on probation (#476): its events budget is the
    // probation one, spent here through the counter port up to its last hit.
    let (fixture, _) = shared().await;
    let newcomer = "newcomer.test";
    support::pin_request_key_now(&fixture, newcomer).await;
    let (bearer, _) =
        unpinned_capability(&fixture, &fixture.codec, newcomer, &album(), Scope::Read, 1).await;
    let key = CounterKey::PeerRequests(newcomer.to_owned());
    for _ in 1..budgets::PEER_REQUESTS_PROBATION.limit {
        fixture
            .counters
            .hit(&key, budgets::PEER_REQUESTS_PROBATION, fixture.clock.now())
            .await
            .expect("the counter answers");
    }
    page(&fixture, &bearer, &album_query())
        .await
        .assert_status(StatusCode::OK);
    page(&fixture, &bearer, &album_query())
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_probation_peer_refused_for_its_budget_spends_no_nonce() {
    // The authenticator foresees the `429` under the probation budget `admit` charges. Read
    // under the established budget, the spent probation window would look open, the nonce
    // would be spent, and the same signature would be a replay once the window resets.
    let (fixture, _) = shared().await;
    let newcomer = "probation-nonce.test";
    support::pin_request_key_now(&fixture, newcomer).await;
    let (bearer, _) =
        unpinned_capability(&fixture, &fixture.codec, newcomer, &album(), Scope::Read, 1).await;
    let path = format!("/v1/sync?{}", album_query());
    let key = CounterKey::PeerRequests(newcomer.to_owned());
    for _ in 0..budgets::PEER_REQUESTS_PROBATION.limit {
        fixture
            .counters
            .hit(&key, budgets::PEER_REQUESTS_PROBATION, fixture.clock.now())
            .await
            .expect("the counter answers");
    }
    const {
        assert!(
            budgets::PEER_REQUESTS_PROBATION.limit < budgets::PEER_REQUESTS.limit,
            "the established budget must still have room for this case to tell the tiers apart"
        );
    }

    let signature = support::request_signature(&fixture, "GET", &path, &bearer);
    page_signed(&fixture, &bearer, &path, Some(&signature))
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
    fixture
        .counters
        .reset(&key)
        .await
        .expect("the counter resets");
    page_signed(&fixture, &bearer, &path, Some(&signature))
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_capability_for_another_album_gets_the_answer_an_unknown_address_gets() {
    // The disclosure boundary: a `403` would confirm the address is referenced by somebody, so
    // a peer outside the album is told exactly what a stranger naming a random hash is told —
    // byte-identical, headers and body.
    let (fixture, _) = shared().await;
    let (elsewhere, _derivative) = two_roles(&fixture, "private-2", &second_album()).await;
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;

    let refused = fetch(&fixture, &bearer, &elsewhere).await;
    refused.assert_status(StatusCode::NOT_FOUND);
    let refused: Value = refused.json();
    let unknown = fetch(
        &fixture,
        &bearer,
        &ContentAddress::parse(&support::checksum(b"nothing holds these")).expect("an address"),
    )
    .await;
    unknown.assert_status(StatusCode::NOT_FOUND);
    let unknown: Value = unknown.json();
    assert_eq!(
        support::without_request_id(refused),
        support::without_request_id(unknown)
    );
}

#[tokio::test]
async fn a_peer_is_told_a_revoked_grant_apart_from_an_accounts_revoked_membership() {
    // Both are `403`; the codes differ because the actions differ — an account re-syncs its
    // membership, a peer asks its home server for a fresh grant.
    let (fixture, _) = shared().await;
    let (original, _) = two_roles(&fixture, "shared-4", &album()).await;
    let (bearer, jti) = capability(&fixture, PEER, Scope::Read, 1).await;
    fixture
        .revocations
        .revoke_issued(&jti, fixture.clock.now())
        .await
        .expect("revokes");

    let refused = fetch(&fixture, &bearer, &original).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.capability_revoked");

    // And a former member of the same album still gets the account's code.
    let bob = fixture.other_bearer(BOB).await;
    fetch(&fixture, &bob, &original)
        .await
        .assert_status(StatusCode::OK);
    roster(&fixture, 2, &[]).await;
    let former = fetch(&fixture, &bob, &original).await;
    former.assert_status(StatusCode::FORBIDDEN);
    let former: Value = former.json();
    assert_eq!(former["code"], "error.blob.access_revoked");
}

#[tokio::test]
async fn a_peer_is_never_told_about_an_accounts_upload_in_flight() {
    // The transient `409` reports the caller's *own* device still sending the bytes. A peer has
    // no device here, so it gets what an unreferenced address gives and waits for the feed's
    // `original_held` to flip.
    let (fixture, _) = shared().await;
    let owner_bearer = fixture.bearer().await;
    let coming = vec![b'y'; 4096];
    let promised = support::checksum(&coming);
    let address = ContentAddress::parse(&promised).expect("an address");
    fixture
        .open_session(&coming, "original", &owner_bearer)
        .await;

    fetch(&fixture, &owner_bearer, &address)
        .await
        .assert_status(StatusCode::CONFLICT);
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    fetch(&fixture, &bearer, &address)
        .await
        .assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_takedown_answers_a_peer_the_same_410_and_leaves_the_bytes_alone() {
    // The authority is asked first, so the `410` is legible only to a reader entitled to the
    // bytes — and the hold is a serving constraint, never a destruction.
    let (fixture, _) = shared().await;
    let (original, _) = two_roles(&fixture, "shared-5", &album()).await;
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;
    fetch(&fixture, &bearer, &original)
        .await
        .assert_status(StatusCode::OK);

    fixture
        .index
        .set_hold(&AssetId::new("shared-5"), Some(ServingHold::Takedown))
        .await
        .expect("the index holds");
    fetch(&fixture, &bearer, &original)
        .await
        .assert_status(StatusCode::GONE);

    // A peer outside the album still sees nothing, not even the takedown.
    let (other_album, _) = capability_over(
        &fixture,
        &fixture.codec,
        PEER,
        &second_album(),
        Scope::Read,
        1,
    )
    .await;
    fetch(&fixture, &other_album, &original)
        .await
        .assert_status(StatusCode::NOT_FOUND);

    assert_eq!(
        fixture
            .blobs
            .read_at(&original, 0, 64)
            .await
            .expect("the store answers")
            .expect("the bytes are there"),
        b"original-shared-5",
        "a takedown does not touch the ciphertext"
    );
}

#[tokio::test]
async fn a_blocked_peer_and_a_spent_budget_refuse_the_blob_route_too() {
    let (fixture, _) = shared().await;
    let (original, _) = two_roles(&fixture, "shared-6", &album()).await;
    let (bearer, _) = capability(&fixture, PEER, Scope::Read, 1).await;

    fixture
        .peers
        .block(&PeerId::new(PEER), fixture.clock.now(), None)
        .await
        .expect("blocks");
    let blocked = fetch(&fixture, &bearer, &original).await;
    blocked.assert_status(StatusCode::FORBIDDEN);
    let blocked: Value = blocked.json();
    assert_eq!(blocked["code"], "error.moderation.server_blocked");
    fixture
        .peers
        .unblock(&PeerId::new(PEER))
        .await
        .expect("unblocks");

    let key = CounterKey::PeerRequests(PEER.to_owned());
    for _ in 0..budgets::PEER_REQUESTS.limit {
        fixture
            .counters
            .hit(&key, budgets::PEER_REQUESTS, fixture.clock.now())
            .await
            .expect("the counter answers");
    }
    let spent = fetch(&fixture, &bearer, &original).await;
    spent.assert_status(StatusCode::TOO_MANY_REQUESTS);
    let spent: Value = spent.json();
    assert_eq!(spent["code"], "error.federation.rate_budget_exceeded");
}

// ===========================================================================================
// The lifecycle: minting, revoking and refreshing the grant
// ===========================================================================================

/// A fixture whose seeded account is anchored on `dsk` and whose album is provisioned, so the
/// roster route — and therefore the revocation write behind it — can run for real.
async fn anchored(dsk: &HybridSigningKey) -> (Fixture, String) {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    fixture
        .client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .header("x-capsule-identity-key", &support::identity_header(dsk))
        .body(
            "application/cbor",
            support::signed_directory_with_device(
                dsk,
                1,
                support::device(),
                dsk,
                "1970-01-01T00:00:00Z",
            ),
        )
        .send()
        .await
        .assert_status(StatusCode::OK);
    provision(&fixture, &bearer).await;
    // The peer the owner mints for, with the key its requests are signed under.
    support::pin_request_key(&fixture, PEER).await;
    (fixture, bearer)
}

/// PUT the seeded album's roster through the route, as the owner's client does.
async fn publish_roster(
    fixture: &Fixture,
    bearer: &str,
    dsk: &HybridSigningKey,
    version: u64,
    members: &[(&str, MemberRole)],
) -> kynos::test::TestResponse {
    fixture
        .client
        .put(&format!("/v1/albums/{}/roster", album()))
        .header("authorization", bearer)
        .header("accept", "application/json")
        .json(&serde_json::json!({
            "roster_cbor": support::signed_roster(
                dsk,
                support::device(),
                &album(),
                version,
                u32::try_from(version).expect("a small epoch"),
                members,
            ),
        }))
        .send()
        .await
}

/// Mint a capability through the route, as the owner's client does.
async fn mint(fixture: &Fixture, bearer: &str, body: Value) -> kynos::test::TestResponse {
    fixture
        .client
        .post(&format!("/v1/albums/{}/capabilities", album()))
        .header("authorization", bearer)
        .header("accept", "application/json")
        .json(&body)
        .send()
        .await
}

/// The mint body for `PEER` over Bob's membership. Not renewable, which is the default.
fn mint_body(scope: &str) -> Value {
    serde_json::json!({ "peer": PEER, "member": BOB, "scope": scope })
}

/// The same, renewable for `hours`.
fn renewable_body(scope: &str, hours: u64) -> Value {
    serde_json::json!({
        "peer": PEER,
        "member": BOB,
        "scope": scope,
        "renewable_for": hours * 3600,
    })
}

/// DELETE one capability of `on`, as `bearer`.
async fn revoke(
    fixture: &Fixture,
    bearer: &str,
    on: &AlbumId,
    jti: &str,
) -> kynos::test::TestResponse {
    fixture
        .client
        .delete(&format!("/v1/albums/{on}/capabilities/{jti}"))
        .header("authorization", bearer)
        .send()
        .await
}

/// POST the refresh, presenting `credential`.
async fn refresh(fixture: &Fixture, credential: &str) -> kynos::test::TestResponse {
    let path = "/v1/federation/capabilities/refresh";
    fixture
        .client
        .post(path)
        .header("authorization", credential)
        .header(
            SIGNATURE,
            &support::request_signature(fixture, "POST", path, credential),
        )
        .header("accept", "application/json")
        .send()
        .await
}

/// The `jti`s the published revocation list carries.
async fn published(fixture: &Fixture) -> Vec<String> {
    let list: Value = fixture
        .client
        .get("/.well-known/capsule/revoked-jti")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    list["revoked"]
        .as_array()
        .expect("an array")
        .iter()
        .map(|token| token["jti"].as_str().expect("a jti").to_owned())
        .collect()
}

/// E2E case 4 (server half), whole: the owner mints, the peer pulls, the roster cuts the grant.
#[tokio::test]
async fn e2e_case_4_the_owner_mints_the_peer_pulls_and_a_roster_change_cuts_the_grant() {
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    publish_roster(&fixture, &bearer, &dsk, 1, &[(BOB, MemberRole::Reader)])
        .await
        .assert_status(StatusCode::OK);
    let seq = publish_into(&fixture, "case-4", &album()).await;

    // The owner's client mints, over the album's own protocol pin.
    let minted: Value = mint(&fixture, &bearer, mint_body("read"))
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    assert_eq!(minted["album_id"], album().as_str());
    assert_eq!(minted["peer"], PEER);
    assert_eq!(minted["member"], BOB);
    assert_eq!(minted["scope"], "read");
    assert_eq!(minted["min_protocol_version"], PROTOCOL_VERSION);
    let jti = minted["jti"].as_str().expect("a jti").to_owned();
    let capability = format!("Bearer {}", minted["token"].as_str().expect("a token"));

    // The peer pulls the page with it.
    let body: Value = page(&fixture, &capability, &album_query())
        .await
        .assert_status(StatusCode::OK)
        .json();
    assert_eq!(
        body["entries"]
            .as_array()
            .expect("an array")
            .iter()
            .map(|entry| entry["sync_seq"].as_u64().expect("a position"))
            .collect::<Vec<_>>(),
        vec![seq]
    );
    assert!(!published(&fixture).await.contains(&jti));

    // The owner publishes a roster that omits Bob. The grant is cut and published, without the
    // owner having named it.
    publish_roster(&fixture, &bearer, &dsk, 2, &[])
        .await
        .assert_status(StatusCode::OK);
    assert!(
        published(&fixture).await.contains(&jti),
        "the roster change published the grant's jti"
    );
    let refused = page(&fixture, &capability, &album_query()).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.capability_revoked");
}

/// The block is a membership refusal the moment it is recorded, with no roster published: the blocked
/// account's own session and the grant its server holds both stop, and lifting it restores the
/// session and not the grant.
#[tokio::test]
async fn a_block_shuts_the_account_out_of_the_album_and_cuts_its_grant() {
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    let members = [(BOB, MemberRole::Reader), (CAROL, MemberRole::Reader)];
    publish_roster(&fixture, &bearer, &dsk, 1, &members)
        .await
        .assert_status(StatusCode::OK);
    publish_into(&fixture, "blocked", &album()).await;
    let minted: Value = mint(&fixture, &bearer, mint_body("read"))
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let jti = minted["jti"].as_str().expect("a jti").to_owned();
    let capability = format!("Bearer {}", minted["token"].as_str().expect("a token"));
    let bob = fixture.other_bearer(BOB).await;
    let reads = async |credential: &str| page(&fixture, credential, &album_query()).await.status();
    assert_eq!(reads(&bob).await, StatusCode::OK);
    assert_eq!(reads(&capability).await, StatusCode::OK);

    let block = format!("/v1/moderation/blocks/{BOB}");
    let blocked: Value = fixture
        .client
        .put(&block)
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    assert_eq!(blocked["user_id"], BOB);
    assert_ne!(reads(&bob).await, StatusCode::OK);
    assert_eq!(reads(&capability).await, StatusCode::FORBIDDEN);
    assert!(published(&fixture).await.contains(&jti));

    // Leaving him out, and then adding him again, is refused while the block stands.
    publish_roster(&fixture, &bearer, &dsk, 2, &members[1..])
        .await
        .assert_status(StatusCode::OK);
    let refused = publish_roster(&fixture, &bearer, &dsk, 3, &members).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.moderation.member_blocked");
    assert_eq!(refused["user_id"], BOB);

    fixture
        .client
        .delete(&block)
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    publish_roster(&fixture, &bearer, &dsk, 3, &members)
        .await
        .assert_status(StatusCode::OK);
    assert_eq!(reads(&bob).await, StatusCode::OK);
    assert_eq!(reads(&capability).await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_roster_change_that_keeps_the_member_cuts_nothing() {
    // An epoch bump is not a removal: the member still holds their keys and the server has
    // nothing to cut. Only the *member* leaving revokes.
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    publish_roster(&fixture, &bearer, &dsk, 1, &[(BOB, MemberRole::Reader)])
        .await
        .assert_status(StatusCode::OK);
    let minted: Value = mint(&fixture, &bearer, mint_body("read"))
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let jti = minted["jti"].as_str().expect("a jti").to_owned();
    let capability = format!("Bearer {}", minted["token"].as_str().expect("a token"));

    publish_roster(
        &fixture,
        &bearer,
        &dsk,
        2,
        &[
            (BOB, MemberRole::Writer),
            (OTHER_MEMBER, MemberRole::Reader),
        ],
    )
    .await
    .assert_status(StatusCode::OK);
    assert!(!published(&fixture).await.contains(&jti));
    page(&fixture, &capability, &album_query())
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_mint_is_refused_for_another_account_a_blocked_peer_and_a_member_off_the_roster() {
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    publish_roster(&fixture, &bearer, &dsk, 1, &[(BOB, MemberRole::Reader)])
        .await
        .assert_status(StatusCode::OK);

    // Not the caller's album is not found — the album ceremonies' answer, so a member holding
    // somebody else's album id learns nothing.
    let bob = fixture.other_bearer(BOB).await;
    let refused = mint(&fixture, &bob, mint_body("read")).await;
    refused.assert_status(StatusCode::NOT_FOUND);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.album_not_found");

    // A member the roster does not carry.
    let refused = mint(
        &fixture,
        &bearer,
        serde_json::json!({ "peer": PEER, "member": OTHER_MEMBER, "scope": "read" }),
    )
    .await;
    refused.assert_status(StatusCode::CONFLICT);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.member_not_on_roster");

    // A blocked peer gets no new grant, and gets one again when the block lifts.
    fixture
        .peers
        .block(&PeerId::new(PEER), fixture.clock.now(), None)
        .await
        .expect("blocks");
    let refused = mint(&fixture, &bearer, mint_body("read")).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.moderation.server_blocked");
    fixture
        .peers
        .unblock(&PeerId::new(PEER))
        .await
        .expect("unblocks");
    mint(&fixture, &bearer, mint_body("read"))
        .await
        .assert_status(StatusCode::CREATED);

    // And an empty peer origin is a client bug, not an unknown server.
    let refused = mint(
        &fixture,
        &bearer,
        serde_json::json!({ "peer": "   ", "member": BOB, "scope": "read" }),
    )
    .await;
    refused.assert_status(StatusCode::BAD_REQUEST);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.capability_malformed");
}

#[tokio::test]
async fn an_owner_revokes_one_grant_idempotently_and_cannot_reach_another_albums() {
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    publish_roster(&fixture, &bearer, &dsk, 1, &[(BOB, MemberRole::Reader)])
        .await
        .assert_status(StatusCode::OK);
    let minted: Value = mint(&fixture, &bearer, mint_body("read"))
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let jti = minted["jti"].as_str().expect("a jti").to_owned();
    let capability = format!("Bearer {}", minted["token"].as_str().expect("a token"));

    // Another album cannot revoke this album's grant, even though both are the owner's: the
    // record's own album is checked, so a `jti` is not a handle on somebody else's grant. The
    // second album is not provisioned, so the answer is the same not-found either way.
    revoke(&fixture, &bearer, &second_album(), &jti)
        .await
        .assert_status(StatusCode::NOT_FOUND);
    assert!(!published(&fixture).await.contains(&jti));

    revoke(&fixture, &bearer, &album(), &jti)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert!(published(&fixture).await.contains(&jti));
    // Idempotent, and silent about a jti it never held: not a probe over identifiers.
    revoke(&fixture, &bearer, &album(), &jti)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    revoke(
        &fixture,
        &bearer,
        &album(),
        "01937b7c-0000-7000-8000-0000000000ff",
    )
    .await
    .assert_status(StatusCode::NO_CONTENT);

    let refused = page(&fixture, &capability, &album_query()).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.capability_revoked");
}

#[tokio::test]
async fn a_refresh_issues_a_successor_cuts_the_predecessor_and_replays_to_the_same_token() {
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    publish_roster(&fixture, &bearer, &dsk, 1, &[(BOB, MemberRole::Reader)])
        .await
        .assert_status(StatusCode::OK);
    publish_into(&fixture, "refresh-1", &album()).await;
    let minted: Value = mint(
        &fixture,
        &bearer,
        renewable_body("read-derivative-only", 24 * 7),
    )
    .await
    .assert_status(StatusCode::CREATED)
    .json();
    assert_eq!(minted["renewable"], true);
    assert_eq!(minted["grant_expires_in"], 7 * 24 * 3600);
    assert_ne!(minted["grant_expires_in"], minted["expires_in"]);
    let old_jti = minted["jti"].as_str().expect("a jti").to_owned();
    let old = format!("Bearer {}", minted["token"].as_str().expect("a token"));

    // An account has nothing to refresh here.
    let refused = refresh(&fixture, &bearer).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.capability_invalid");

    let first: Value = refresh(&fixture, &old)
        .await
        .assert_status(StatusCode::OK)
        .json();
    assert_eq!(first["replayed"], false);
    assert_eq!(
        first["grant_expires_in"], minted["grant_expires_in"],
        "a refresh carries the grant's deadline unchanged"
    );
    let successor = format!("Bearer {}", first["token"].as_str().expect("a token"));
    assert_ne!(first["jti"], old_jti.as_str());

    // The predecessor is cut and published; the successor pulls, and carries the same scope.
    assert!(published(&fixture).await.contains(&old_jti));
    page(&fixture, &old, &album_query())
        .await
        .assert_status(StatusCode::FORBIDDEN);
    page(&fixture, &successor, &album_query())
        .await
        .assert_status(StatusCode::OK);

    // A replay of the same predecessor answers the same successor, byte for byte: the grant is
    // re-signed from its record, and every instant is at whole seconds.
    let replay: Value = refresh(&fixture, &old)
        .await
        .assert_status(StatusCode::OK)
        .json();
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["token"], first["token"]);
    assert_eq!(replay["jti"], first["jti"]);

    // And a replay whose successor has since been revoked is refused rather than re-issued.
    fixture
        .revocations
        .revoke_issued(first["jti"].as_str().expect("a jti"), fixture.clock.now())
        .await
        .expect("revokes");
    let refused = refresh(&fixture, &old).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.capability_revoked");
}

/// Assert `response` is the gate's answer: `404 error.federation.not_configured`.
fn assert_not_federating(response: &kynos::test::TestResponse, what: &str) {
    assert_eq!(response.status(), StatusCode::NOT_FOUND, "{what}");
    let body: Value = response.json();
    assert_eq!(body["code"], "error.federation.not_configured", "{what}");
}

/// Whether `key` is still at its full budget — nothing has been charged against it.
async fn uncharged(fixture: &Fixture, key: &CounterKey, budget: capsule_server::counter::Budget) {
    assert_eq!(
        fixture
            .counters
            .peek(key, budget, fixture.clock.now())
            .await
            .expect("the counter answers"),
        capsule_server::counter::Verdict::Admitted {
            remaining: budget.limit
        },
        "{key:?} was charged when nothing should have been"
    );
}

#[tokio::test]
async fn a_deployment_that_does_not_federate_answers_404_before_any_work() {
    // #509: off is the default, and off means no federated work for anyone — the four
    // operations answer before a credential, a body, a budget or a store, and no capability is
    // honoured on the read path.
    let fixture = Fixture::without_federation();
    let bearer = fixture.bearer().await;
    provision(&fixture, &bearer).await;
    roster(&fixture, 1, &[(BOB, MemberRole::Reader)]).await;
    publish_into(&fixture, "unfederated-1", &album()).await;
    // One key for the peer's reports and its requests, as a real peer has one operational key.
    // A grant recorded as though it were minted while federation was on, which pins that key.
    let (capability, jti) = capability(&fixture, PEER, Scope::Read, 1).await;
    let (signer, _) = support::request_keypair();
    let hash = support::checksum(b"the reported bytes");

    let pinned = fixture
        .peers
        .read(&PeerId::new(PEER))
        .await
        .expect("the store answers");

    assert_not_federating(&mint(&fixture, &bearer, mint_body("read")).await, "mint");
    assert_not_federating(&revoke(&fixture, &bearer, &album(), &jti).await, "revoke");
    assert_not_federating(&refresh(&fixture, &capability).await, "refresh");
    assert_not_federating(
        &file(&fixture, report(&signer, &hash, Some("csam"))).await,
        "report",
    );
    // Before the credential: no bearer at all is the same `404`, not a `401`.
    let anonymous = fixture
        .client
        .post(&format!("/v1/albums/{}/capabilities", album()))
        .header("accept", "application/json")
        .json(&mint_body("read"))
        .send()
        .await;
    assert_not_federating(&anonymous, "an unauthenticated mint");
    // Before the body: a body that would be `400` or `422` is the same `404`.
    assert_not_federating(
        &file(&fixture, serde_json::json!({ "reporting_server": "" })).await,
        "a malformed report",
    );

    // The read primitives honour no capability: the capability arm does not exist, so the
    // grant is the uncoded `401` any unknown bearer gets. A session is unaffected.
    page(&fixture, &capability, &album_query())
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    page(&fixture, &bearer, &album_query())
        .await
        .assert_status(StatusCode::OK);

    // Nothing was charged, nothing was minted, revoked or filed.
    uncharged(
        &fixture,
        &CounterKey::FederatedIntake(PEER.to_owned()),
        budgets::FEDERATED_INTAKE,
    )
    .await;
    uncharged(
        &fixture,
        &CounterKey::PeerRequests(PEER.to_owned()),
        budgets::PEER_REQUESTS,
    )
    .await;
    let live = fixture
        .revocations
        .live(
            &capsule_server::federation::CapabilityFilter::Album(album()),
            fixture.clock.now(),
        )
        .await
        .expect("the store answers");
    assert_eq!(
        live.iter()
            .map(|record| record.jti.as_str())
            .collect::<Vec<_>>(),
        [jti.as_str()],
        "the mint recorded nothing and the revoke cut nothing"
    );
    assert!(
        fixture
            .moderation
            .pending_reports()
            .await
            .expect("the store answers")
            .is_empty(),
        "the report was not filed"
    );
    assert_eq!(
        fixture
            .peers
            .read(&PeerId::new(PEER))
            .await
            .expect("the store answers"),
        pinned,
        "no peer row changed"
    );

    // Switching federation on is the same server and the same records: the grant pulls again,
    // because the switch never touched the capability store.
    fixture.federation.set_enabled(true);
    page(&fixture, &capability, &album_query())
        .await
        .assert_status(StatusCode::OK);
    mint(&fixture, &bearer, mint_body("read"))
        .await
        .assert_status(StatusCode::CREATED);
}

// ===========================================================================================
// Moderation's federated halves
// ===========================================================================================

/// Pin `key` as `PEER`'s operational key, as an operator does.
async fn pin(fixture: &Fixture, key: HybridVerifyingKey) {
    fixture
        .peers
        .pin(&PeerId::new(PEER), key, fixture.clock.now())
        .await
        .expect("the operator pins");
}

/// POST a federated report body.
async fn file(fixture: &Fixture, body: Value) -> kynos::test::TestResponse {
    fixture
        .client
        .post("/v1/federation/reports")
        .header("accept", "application/json")
        .json(&body)
        .send()
        .await
}

/// The account the suite's reports are about: the one the fixture actually seeded.
///
/// Not `BOB`, who is a roster member and not an account here. Intake refuses a `reported_user`
/// this server does not host — these operators could not act on it — so a case that reported
/// against a made-up id would be testing the `404` rather than what it meant to.
fn reported() -> String {
    support::user().as_str().to_owned()
}

/// A report from `PEER` about the seeded account's copy of `hash`, signed by `pair`.
fn report(pair: &OperationalKey, hash: &str, reason: Option<&str>) -> Value {
    support::signed_report(
        pair,
        PEER,
        &reported(),
        hash,
        &album(),
        reason,
        support::REPORTED_AT,
    )
}

#[tokio::test]
async fn a_signed_report_from_a_pinned_peer_is_filed_and_changes_nothing_about_the_account() {
    let (fixture, _) = shared().await;
    let (signer, public) = support::peer_keypair();
    pin(&fixture, public).await;
    let hash = support::checksum(b"the reported bytes");
    // A sub-microsecond tail on the server's clock, which a durable report store cannot hold.
    fixture.clock.advance(SignedDuration::from_nanos(1_001));

    let accepted: Value = file(&fixture, report(&signer, &hash, Some("csam")))
        .await
        .assert_status(StatusCode::ACCEPTED)
        .json();
    let report_id = accepted["report_id"].as_str().expect("a report id");

    // Asserted against the store the server wrote, never against a second read of the body.
    let pending = fixture
        .moderation
        .pending_reports()
        .await
        .expect("the store answers");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].report_id, report_id);
    assert_eq!(pending[0].reporting_server, PEER);
    assert_eq!(pending[0].reported_user, UserId::new(reported()));
    assert_eq!(pending[0].asset_hash, hash);
    assert_eq!(pending[0].album_id, album());
    assert_eq!(pending[0].reason.as_deref(), Some("csam"));
    assert!(
        !pending[0].signature.is_empty(),
        "the signature is kept so an operator can re-verify it"
    );
    // The instant the answer echoes is the one the queue holds, at the precision every adapter
    // can store — the Postgres one keeps microseconds, so a nanosecond echo would disagree with
    // the row an operator reads.
    let echoed: Timestamp = accepted["received_at"]
        .as_str()
        .expect("a received_at")
        .parse()
        .expect("an RFC 3339 instant");
    assert_eq!(echoed, pending[0].received_at);
    assert_eq!(
        echoed.subsec_nanosecond() % 1_000,
        0,
        "the echoed instant must be whole microseconds: {echoed}"
    );

    // A report is an input to a decision, never a decision: nothing was done to the account.
    assert_eq!(
        fixture
            .moderation
            .standing(&UserId::new(reported()))
            .await
            .expect("the store answers"),
        capsule_server::moderation::Standing::Active
    );
    assert!(
        fixture
            .moderation
            .events_for_user(&UserId::new(reported()))
            .await
            .expect("the store answers")
            .is_empty(),
        "nothing was done to the account, so nothing is on its record"
    );
}

#[tokio::test]
async fn a_filed_reports_signature_re_verifies_against_the_row_that_was_stored() {
    // H2. The stored fields are *normalized* — `reporting_server` is the canonical PeerId form
    // and `reported_at` is a parsed instant — so rebuilding a claim from them produces different
    // bytes and a signature that no longer verifies. What makes the row re-verifiable is that
    // the exact signed bytes are kept beside it. This case is the round trip an operator does.
    let (fixture, _) = shared().await;
    let (signer, public) = support::peer_keypair();
    pin(&fixture, public.clone()).await;
    let hash = support::checksum(b"the reported bytes");

    // Sent the way a real peer might: a trailing dot and mixed case on the origin, and padding
    // the intake trims. Every one of them survives into the signed bytes and none into the row.
    let body = support::signed_report(
        &signer,
        "Other.Test.",
        &reported(),
        &hash,
        &album(),
        Some("csam"),
        support::REPORTED_AT,
    );
    file(&fixture, body.clone())
        .await
        .assert_status(StatusCode::ACCEPTED);

    let filed = fixture
        .moderation
        .pending_reports()
        .await
        .expect("the store answers");
    let filed = filed.first().expect("one report");
    assert_eq!(
        filed.reporting_server, PEER,
        "the row carries the canonical peer id, not what the peer wrote"
    );
    assert_eq!(
        filed.reported_at,
        support::REPORTED_AT.parse::<Timestamp>().unwrap()
    );

    // The row re-verifies, months later, with nothing but its own two byte strings and the key.
    assert_eq!(
        capsule_server::federation::verify_signed_report(&filed.signed, &filed.signature, &public),
        Ok(()),
        "a filed report must re-verify from what was stored"
    );
    // And a different peer's key does not, so this is a real check and not a tautology.
    let (_, other) = support::peer_keypair();
    assert!(
        capsule_server::federation::verify_signed_report(&filed.signed, &filed.signature, &other)
            .is_err()
    );

    // The bytes are the peer's own, not a re-encoding of the row: rebuilding a claim from the
    // normalized fields would produce something else entirely.
    let rebuilt = capsule_server::federation::ReportClaim {
        reporting_server: filed.reporting_server.clone(),
        recipient_server: body["recipient_server"]
            .as_str()
            .expect("a recipient")
            .to_owned(),
        nonce: body["nonce"].as_str().expect("a nonce").to_owned(),
        reported_user: filed.reported_user.as_str().to_owned(),
        asset_hash: filed.asset_hash.clone(),
        album_id: filed.album_id.as_str().to_owned(),
        reason: filed.reason.clone(),
        reported_at: filed.reported_at.to_string(),
    };
    assert_ne!(
        rebuilt.signing_bytes().expect("it encodes"),
        filed.signed,
        "if these were equal the stored bytes would be redundant and this case pointless"
    );
}

#[tokio::test]
async fn a_report_is_refused_unsigned_from_an_unknown_peer_and_from_a_blocked_one() {
    let (fixture, _) = shared().await;
    let (signer, public) = support::peer_keypair();
    let hash = support::checksum(b"the reported bytes");

    // Nobody has pinned this peer, so there is nothing to verify against.
    let refused = file(&fixture, report(&signer, &hash, None)).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.peer_unknown");

    pin(&fixture, public).await;

    // Another key's signature over the same claim.
    let (impostor, _) = support::peer_keypair();
    let refused = file(&fixture, report(&impostor, &hash, None)).await;
    refused.assert_status(StatusCode::UNAUTHORIZED);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.moderation.report_unsigned");

    // The peer's own signature over a *different* claim, replayed onto this one.
    let mut tampered = report(&signer, &hash, Some("csam"));
    tampered["asset_hash"] = Value::from(support::checksum(b"other bytes"));
    let refused = file(&fixture, tampered).await;
    refused.assert_status(StatusCode::UNAUTHORIZED);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.moderation.report_unsigned");

    // Blocked: refused before the signature is even looked at.
    fixture
        .peers
        .block(
            &PeerId::new(PEER),
            fixture.clock.now(),
            Some("noise".into()),
        )
        .await
        .expect("blocks");
    let refused = file(&fixture, report(&signer, &hash, None)).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.moderation.server_blocked");

    assert!(
        fixture
            .moderation
            .pending_reports()
            .await
            .expect("the store answers")
            .is_empty(),
        "nothing a refusal saw reached the queue"
    );
}

#[tokio::test]
async fn a_peers_reports_about_one_account_are_bounded_and_another_account_is_its_own_budget() {
    // Invariant 24: the budget is per `(reporting_server, reported_user)`, so a flood against
    // one user cannot silence a peer that has something to say about another.
    let (fixture, _) = shared().await;
    let (signer, public) = support::peer_keypair();
    pin(&fixture, public).await;
    let hash = support::checksum(b"the reported bytes");

    for _ in 1..budgets::FEDERATED_REPORTS.limit {
        fixture
            .counters
            .hit(
                &CounterKey::FederatedReports(format!("{PEER}:{}", reported())),
                budgets::FEDERATED_REPORTS,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers");
    }
    file(&fixture, report(&signer, &hash, None))
        .await
        .assert_status(StatusCode::ACCEPTED);
    let refused = file(&fixture, report(&signer, &hash, None)).await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.moderation.report_rate_limited");

    // Another account on this server is a different boundary — and it has to be a *real* one,
    // which is the point of the account check this case leans on.
    fixture
        .accounts
        .insert("second@example.com", "pw", &UserId::new(OTHER_MEMBER));
    file(
        &fixture,
        support::signed_report(
            &signer,
            PEER,
            OTHER_MEMBER,
            &hash,
            &album(),
            None,
            support::REPORTED_AT,
        ),
    )
    .await
    .assert_status(StatusCode::ACCEPTED);

    fixture.clock.advance(budgets::FEDERATED_REPORTS.window);
    file(
        &fixture,
        support::signed_report(
            &signer,
            PEER,
            &reported(),
            &hash,
            &album(),
            None,
            &fixture.clock.now().to_string(),
        ),
    )
    .await
    .assert_status(StatusCode::ACCEPTED);
}

#[tokio::test]
async fn blocking_a_peer_cuts_and_publishes_every_grant_it_holds() {
    // The blocklist already refuses at every boundary; the cascade is what puts the peer's jtis
    // on the record every peer polls, so a block is legible rather than only enforced.
    let (fixture, _) = shared().await;
    let (first, first_jti) = capability(&fixture, PEER, Scope::Read, 1).await;
    let (_, second_jti) = capability(&fixture, PEER, Scope::ReadDerivativeOnly, 1).await;
    let (other, other_jti) = capability(&fixture, "third.test", Scope::Read, 1).await;

    // The operator's act, over the *same* stores the server holds, so what the cascade writes
    // is what the published list and the next presentation read.
    let admin = PeerAdministration::new(
        fixture.peers.clone(),
        fixture.revocations.clone(),
        fixture.clock.clone(),
    );
    let blocked = admin
        .block(&PeerId::new(PEER), None)
        .await
        .expect("the block and its cascade run");
    assert_eq!(blocked.revoked, 2);

    let list: Value = fixture
        .client
        .get("/.well-known/capsule/revoked-jti")
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let published: Vec<&str> = list["revoked"]
        .as_array()
        .expect("an array")
        .iter()
        .map(|token| token["jti"].as_str().expect("a jti"))
        .collect();
    assert!(published.contains(&first_jti.as_str()));
    assert!(published.contains(&second_jti.as_str()));
    assert!(
        !published.contains(&other_jti.as_str()),
        "another peer's grant is not this peer's block"
    );

    // Unblocking does not restore what the cascade cut.
    fixture
        .peers
        .unblock(&PeerId::new(PEER))
        .await
        .expect("unblocks");
    let refused = page(&fixture, &first, &album_query()).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.capability_revoked");
    page(&fixture, &other, &album_query())
        .await
        .assert_status(StatusCode::OK);
}

// ===========================================================================================
// The grant's absolute deadline (H1) and the refresh's own roster check
// ===========================================================================================

#[tokio::test]
async fn a_grant_the_owner_did_not_make_renewable_cannot_be_refreshed_at_all() {
    // The default, and the whole of H1's fix: without an absolute deadline a peer holding a
    // deliberately short grant refreshes to the default TTL inside its own lifetime and chains
    // forever, leaving `ttl_seconds` advisory for exactly one hop.
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    publish_roster(&fixture, &bearer, &dsk, 1, &[(BOB, MemberRole::Reader)])
        .await
        .assert_status(StatusCode::OK);

    let minted: Value = mint(
        &fixture,
        &bearer,
        serde_json::json!({ "peer": PEER, "member": BOB, "scope": "read", "ttl_seconds": 60 }),
    )
    .await
    .assert_status(StatusCode::CREATED)
    .json();
    assert_eq!(minted["renewable"], false);
    assert_eq!(
        minted["grant_expires_in"], minted["expires_in"],
        "a grant nobody made renewable dies with its first token"
    );
    let capability = format!("Bearer {}", minted["token"].as_str().expect("a token"));

    let refused = refresh(&fixture, &capability).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.capability_expired");
}

#[tokio::test]
async fn a_renewable_grant_stops_at_its_deadline_and_its_last_token_does_not_overhang_it() {
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    publish_roster(&fixture, &bearer, &dsk, 1, &[(BOB, MemberRole::Reader)])
        .await
        .assert_status(StatusCode::OK);

    // Renewable for ten hours; the default token life is six.
    let minted: Value = mint(&fixture, &bearer, renewable_body("read", 10))
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    assert_eq!(minted["grant_expires_in"], 10 * 3600);
    let mut capability = format!("Bearer {}", minted["token"].as_str().expect("a token"));

    // Five hours in, the grant has five left and the default token life is six: the successor
    // is minted for the five that remain, so it ends *at* the deadline rather than past it.
    fixture.clock.advance(SignedDuration::from_hours(5));
    let renewed: Value = refresh(&fixture, &capability)
        .await
        .assert_status(StatusCode::OK)
        .json();
    assert_eq!(
        renewed["expires_in"],
        5 * 3600,
        "the last token of a grant is minted for exactly what is left"
    );
    assert_eq!(
        renewed["grant_expires_in"],
        5 * 3600,
        "and the grant's own end never moves"
    );
    capability = format!("Bearer {}", renewed["token"].as_str().expect("a token"));

    // That successor is the last one. Refused while it is still a perfectly valid token, so the
    // answer is "this grant is over" and not "your token expired" — the peer's next move is the
    // album's owner, not this server.
    let refused = refresh(&fixture, &capability).await;
    refused.assert_status(StatusCode::FORBIDDEN);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.capability_expired");

    // And the token itself still works right up to the deadline.
    page(&fixture, &capability, &album_query())
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_mint_refuses_a_deadline_that_is_past_or_absurd() {
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    publish_roster(&fixture, &bearer, &dsk, 1, &[(BOB, MemberRole::Reader)])
        .await
        .assert_status(StatusCode::OK);

    for (name, seconds) in [
        ("no lifetime", 0),
        ("a century", 24 * 365 * 100 * 3600),
        ("past what a clock holds", u64::MAX),
    ] {
        let refused = mint(
            &fixture,
            &bearer,
            serde_json::json!({
                "peer": PEER, "member": BOB, "scope": "read", "renewable_for": seconds,
            }),
        )
        .await;
        refused.assert_status(StatusCode::BAD_REQUEST);
        let refused: Value = refused.json();
        assert_eq!(
            refused["code"], "error.federation.capability_malformed",
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_refresh_stops_once_the_member_leaves_the_roster() {
    // The read path already refuses such a token, so nothing is exposed — but a server that
    // kept issuing successors for a membership that had ended would be minting tokens that can
    // never be used and writing a store row for each.
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    publish_roster(&fixture, &bearer, &dsk, 1, &[(BOB, MemberRole::Reader)])
        .await
        .assert_status(StatusCode::OK);
    let minted: Value = mint(&fixture, &bearer, renewable_body("read", 24 * 7))
        .await
        .assert_status(StatusCode::CREATED)
        .json();
    let capability = format!("Bearer {}", minted["token"].as_str().expect("a token"));
    refresh(&fixture, &capability)
        .await
        .assert_status(StatusCode::OK);

    publish_roster(&fixture, &bearer, &dsk, 2, &[])
        .await
        .assert_status(StatusCode::OK);
    let refused = refresh(&fixture, &capability).await;
    refused.assert_status(StatusCode::CONFLICT);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.member_not_on_roster");
}

#[tokio::test]
async fn every_report_field_is_bounded_before_any_store_is_touched() {
    // M1. Each of these ends up in a store row, a log line or a counter key, and none is bounded
    // by anything but the route: `reported_user`, `asset_hash` and `album_id` are strings a peer
    // chooses. Asserted with the peer *unpinned*, which is what pins the ordering — a `400` here
    // rather than the `403` an unknown peer gets proves the bound ran before the peer lookup.
    let (fixture, _) = shared().await;
    let (signer, _) = support::peer_keypair();
    let hash = support::checksum(b"the reported bytes");

    for (name, mutate) in [
        ("reporting_server", "reporting_server"),
        ("reported_user", "reported_user"),
        ("asset_hash", "asset_hash"),
        ("album_id", "album_id"),
        ("reason", "reason"),
        ("reported_at", "reported_at"),
        ("signature", "signature"),
    ] {
        let mut body = report(&signer, &hash, Some("csam"));
        body[mutate] = Value::from("x".repeat(8192));
        let refused = file(&fixture, body).await;
        refused.assert_status(StatusCode::BAD_REQUEST);
        let refused: Value = refused.json();
        assert_eq!(
            refused["code"], "error.moderation.report_malformed",
            "an oversized {name} must be refused before the peer is looked up"
        );
    }

    // An empty field is the same refusal, and so is one that is only padding.
    for blank in ["", "   "] {
        let mut body = report(&signer, &hash, Some("csam"));
        body["asset_hash"] = Value::from(blank);
        file(&fixture, body)
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn a_peer_cycling_accounts_meets_a_ceiling_the_per_account_budget_cannot_give() {
    // M1's other half. `reported_user` is a string the peer chooses, so a peer that names a new
    // account each time mints itself a fresh per-account allowance; only a key that ignores the
    // account bounds the peer's total volume.
    let (fixture, _) = shared().await;
    let (signer, public) = support::peer_keypair();
    pin(&fixture, public).await;
    let hash = support::checksum(b"the reported bytes");

    // Spend the peer's whole ceiling through the port, leaving one.
    for _ in 1..budgets::PEER_REPORTS.limit {
        fixture
            .counters
            .hit(
                &CounterKey::PeerReports(PEER.to_owned()),
                budgets::PEER_REPORTS,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers");
    }
    file(&fixture, report(&signer, &hash, None))
        .await
        .assert_status(StatusCode::ACCEPTED);

    // A different account — a fresh per-account budget — and still refused.
    fixture
        .accounts
        .insert("third@example.com", "pw", &UserId::new(OTHER_MEMBER));
    let refused = file(
        &fixture,
        support::signed_report(
            &signer,
            PEER,
            OTHER_MEMBER,
            &hash,
            &album(),
            None,
            support::REPORTED_AT,
        ),
    )
    .await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.moderation.report_rate_limited");
}

#[tokio::test]
async fn a_stranger_cannot_spend_a_real_peers_intake_budget() {
    // #529. Charged on the origin a body merely *claimed*, the intake budget was one anybody
    // could spend in a real peer's name by sending garbage under it — silencing the peer for an
    // hour. It is charged only once the signature verifies.
    let (fixture, _) = shared().await;
    let (signer, public) = support::peer_keypair();
    pin(&fixture, public).await;
    let hash = support::checksum(b"the reported bytes");

    // A stranger floods reports claiming to be the peer, signed with its own key.
    let (impostor, _) = support::peer_keypair();
    for _ in 0..5 {
        file(&fixture, report(&impostor, &hash, None))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }
    uncharged(
        &fixture,
        &CounterKey::FederatedIntake(PEER.to_owned()),
        budgets::FEDERATED_INTAKE,
    )
    .await;
    // An unknown peer is not charged anything either: there is no verified peer to charge.
    let mut unknown = report(&impostor, &hash, None);
    unknown["reporting_server"] = Value::from("stranger.test");
    file(&fixture, unknown)
        .await
        .assert_status(StatusCode::FORBIDDEN);
    uncharged(
        &fixture,
        &CounterKey::FederatedIntake("stranger.test".to_owned()),
        budgets::FEDERATED_INTAKE,
    )
    .await;

    // The real peer is unaffected — and its own report is what spends its own budget, until the
    // budget is gone.
    file(&fixture, report(&signer, &hash, None))
        .await
        .assert_status(StatusCode::ACCEPTED);
    for _ in 1..budgets::FEDERATED_INTAKE.limit {
        fixture
            .counters
            .hit(
                &CounterKey::FederatedIntake(PEER.to_owned()),
                budgets::FEDERATED_INTAKE,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers");
    }
    let refused = file(&fixture, report(&signer, &hash, None)).await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.moderation.report_rate_limited");

    // The budget is above the policy one, so a real peer meets the budget that *is* the policy
    // first and never this one.
    const { assert!(budgets::FEDERATED_INTAKE.limit > budgets::PEER_REPORTS.limit) };
}

/// The claim the suite's reports carry, for the cases that need to vary one signed field.
fn claim(nonce: &str, reported_at: &str) -> capsule_server::federation::ReportClaim {
    capsule_server::federation::ReportClaim {
        reporting_server: PEER.to_owned(),
        recipient_server: support::SERVER_ORIGIN.to_owned(),
        nonce: nonce.to_owned(),
        reported_user: reported(),
        asset_hash: support::checksum(b"the reported bytes"),
        album_id: album().as_str().to_owned(),
        reason: None,
        reported_at: reported_at.to_owned(),
    }
}

/// How many reports the queue holds.
async fn queued(fixture: &Fixture) -> usize {
    fixture
        .moderation
        .pending_reports()
        .await
        .expect("the store answers")
        .len()
}

#[tokio::test]
async fn a_signed_report_is_accepted_once_and_a_replay_spends_nothing() {
    // #529. A captured report re-sent is the same signature over the same bytes, so only the
    // nonce tells it apart — and a replay must not spend the real peer's budgets either, or
    // replaying is a way to silence it.
    let (fixture, _) = shared().await;
    let (signer, public) = support::peer_keypair();
    pin(&fixture, public).await;
    let body = support::sign_report(
        &signer,
        &claim("0192f1a8-7c4e-4b6a-9d3e-000000000001", support::REPORTED_AT),
    );

    file(&fixture, body.clone())
        .await
        .assert_status(StatusCode::ACCEPTED);
    let intake_key = CounterKey::FederatedIntake(PEER.to_owned());
    let intake = fixture
        .counters
        .peek(&intake_key, budgets::FEDERATED_INTAKE, fixture.clock.now())
        .await
        .expect("the counter answers");

    for _ in 0..3 {
        let refused = file(&fixture, body.clone()).await;
        refused.assert_status(StatusCode::UNAUTHORIZED);
        let refused: Value = refused.json();
        assert_eq!(refused["code"], "error.moderation.report_unsigned");
    }
    assert_eq!(queued(&fixture).await, 1, "a replay is not filed");
    assert_eq!(
        fixture
            .counters
            .peek(&intake_key, budgets::FEDERATED_INTAKE, fixture.clock.now())
            .await
            .expect("the counter answers"),
        intake,
        "a replay spends none of the peer's intake budget"
    );

    // Still refused late in the window, while the report itself is still fresh.
    fixture
        .clock
        .advance(capsule_server::federation::REPORT_FRESHNESS);
    file(&fixture, body)
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    // A fresh nonce is a fresh report.
    file(
        &fixture,
        support::sign_report(
            &signer,
            &claim(
                "0192f1a8-7c4e-4b6a-9d3e-000000000002",
                &fixture.clock.now().to_string(),
            ),
        ),
    )
    .await
    .assert_status(StatusCode::ACCEPTED);
    assert_eq!(queued(&fixture).await, 2);
}

#[tokio::test]
async fn a_report_signed_for_another_server_or_at_another_time_is_refused() {
    // #529: the claim binds its recipient and its moment, and the signature binds the claim.
    let (fixture, _) = shared().await;
    let (signer, public) = support::peer_keypair();
    pin(&fixture, public).await;

    let mut elsewhere = claim("0192f1a8-7c4e-4b6a-9d3e-000000000003", support::REPORTED_AT);
    elsewhere.recipient_server = "third.test".to_owned();
    let stale = claim(
        "0192f1a8-7c4e-4b6a-9d3e-000000000004",
        "1969-12-31T23:54:59Z",
    );
    let early = claim(
        "0192f1a8-7c4e-4b6a-9d3e-000000000005",
        "1970-01-01T00:05:01Z",
    );
    for (name, claim) in [
        ("another recipient", elsewhere),
        ("signed too long ago", stale),
        ("signed in the future", early),
    ] {
        let refused = file(&fixture, support::sign_report(&signer, &claim)).await;
        refused.assert_status(StatusCode::UNAUTHORIZED);
        let refused: Value = refused.json();
        assert_eq!(
            refused["code"], "error.moderation.report_unsigned",
            "{name}"
        );
    }

    // The recipient is compared as an origin, so a peer naming this server the way it writes
    // its own name — any case, a trailing dot — is addressing it.
    let mut spelled = claim("0192f1a8-7c4e-4b6a-9d3e-000000000006", support::REPORTED_AT);
    spelled.recipient_server = "Capsule.Test.".to_owned();
    file(&fixture, support::sign_report(&signer, &spelled))
        .await
        .assert_status(StatusCode::ACCEPTED);
    // And at the edge of the window either way it is still fresh.
    let edge = claim(
        "0192f1a8-7c4e-4b6a-9d3e-000000000007",
        "1970-01-01T00:05:00Z",
    );
    file(&fixture, support::sign_report(&signer, &edge))
        .await
        .assert_status(StatusCode::ACCEPTED);
    assert_eq!(queued(&fixture).await, 2);

    // A nonce too short to be one is malformed.
    let short = claim("too-short", support::REPORTED_AT);
    file(&fixture, support::sign_report(&signer, &short))
        .await
        .assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_reason_is_signed_trimmed_like_every_other_field() {
    // #529: design/moderation.md signs every field whitespace-trimmed. A peer following it signs
    // the trimmed reason; the body may still carry the padding.
    let (fixture, _) = shared().await;
    let (signer, public) = support::peer_keypair();
    pin(&fixture, public).await;
    let mut trimmed = claim("0192f1a8-7c4e-4b6a-9d3e-000000000008", support::REPORTED_AT);
    trimmed.reason = Some("csam".to_owned());
    let mut body = support::sign_report(&signer, &trimmed);
    body["reason"] = Value::from("  csam\n");

    file(&fixture, body)
        .await
        .assert_status(StatusCode::ACCEPTED);
    let pending = fixture
        .moderation
        .pending_reports()
        .await
        .expect("the store answers");
    assert_eq!(pending[0].reason.as_deref(), Some("csam"));
}

#[tokio::test]
async fn a_mint_refuses_a_peer_that_is_not_a_host_name_and_a_member_out_of_bounds() {
    // #529: the peer becomes a row, a token's `sub`, a counter key and a log field.
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    publish_roster(&fixture, &bearer, &dsk, 1, &[(BOB, MemberRole::Reader)])
        .await
        .assert_status(StatusCode::OK);

    let huge = "a".repeat(4096);
    for (name, peer, member) in [
        ("a URL", "https://other.test/", BOB),
        ("a port", "other.test:8443", BOB),
        ("a megabyte of name", huge.as_str(), BOB),
        ("an empty label", "other..test", BOB),
        ("a member out of bounds", PEER, huge.as_str()),
    ] {
        let refused = mint(
            &fixture,
            &bearer,
            serde_json::json!({ "peer": peer, "member": member, "scope": "read" }),
        )
        .await;
        refused.assert_status(StatusCode::BAD_REQUEST);
        let refused: Value = refused.json();
        assert_eq!(
            refused["code"], "error.federation.capability_malformed",
            "{name}"
        );
    }
    // The canonical spelling of a real name is still a name.
    let minted: Value = mint(
        &fixture,
        &bearer,
        serde_json::json!({ "peer": "Other.Test.", "member": BOB, "scope": "read" }),
    )
    .await
    .assert_status(StatusCode::CREATED)
    .json();
    assert_eq!(minted["peer"], PEER);
}

#[tokio::test]
async fn an_accounts_mints_are_budgeted() {
    // #529: every mint writes a capability row, so an account's mints are bounded.
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    publish_roster(&fixture, &bearer, &dsk, 1, &[(BOB, MemberRole::Reader)])
        .await
        .assert_status(StatusCode::OK);
    for _ in 1..budgets::CAPABILITY_MINTS.limit {
        fixture
            .counters
            .hit(
                &CounterKey::CapabilityMints(support::user()),
                budgets::CAPABILITY_MINTS,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers");
    }
    mint(&fixture, &bearer, mint_body("read"))
        .await
        .assert_status(StatusCode::CREATED);
    let refused = mint(&fixture, &bearer, mint_body("read")).await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.rate_budget_exceeded");
}

/// Fill `sample`'s partition to its shipped ceiling with keys `fill` builds.
async fn saturate(
    fixture: &Fixture,
    sample: &CounterKey,
    budget: capsule_server::counter::Budget,
    fill: impl Fn(usize) -> CounterKey,
) {
    for i in 0..sample.ceiling() {
        fixture
            .counters
            .hit(&fill(i), budget, fixture.clock.now())
            .await
            .expect("the partition has room until it is full");
    }
}

#[tokio::test]
async fn a_full_mint_partition_is_a_429_never_a_500() {
    // #912: a full partition is the limiter working, so it is a `429`, not the outage a `500`
    // reports. #919: under the at-capacity code, because the account's own budget is unspent.
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    publish_roster(&fixture, &bearer, &dsk, 1, &[(BOB, MemberRole::Reader)])
        .await
        .assert_status(StatusCode::OK);
    saturate(
        &fixture,
        &CounterKey::CapabilityMints(support::user()),
        budgets::CAPABILITY_MINTS,
        |i| CounterKey::CapabilityMints(UserId::new(format!("filler-{i}"))),
    )
    .await;

    let refused = mint(&fixture, &bearer, mint_body("read")).await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.mint_at_capacity");
    assert_eq!(
        refused["detail"], "no capability can be minted right now; try again later",
        "the detail must not tell the caller its own budget is spent"
    );
}

#[tokio::test]
async fn a_full_report_intake_partition_is_an_at_capacity_429() {
    // #919: a report counter charged through `charge` that is full answers the at-capacity
    // code, never the spent-budget one, since this peer's intake budget is untouched.
    let (fixture, _) = shared().await;
    let (signer, public) = support::peer_keypair();
    pin(&fixture, public).await;
    saturate(
        &fixture,
        &CounterKey::FederatedIntake(PEER.to_owned()),
        budgets::FEDERATED_INTAKE,
        |i| CounterKey::FederatedIntake(format!("filler-{i}.test")),
    )
    .await;

    let refused = file(
        &fixture,
        support::sign_report(
            &signer,
            &claim("0192f1a8-7c4e-4b6a-9d3e-00000000000a", support::REPORTED_AT),
        ),
    )
    .await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.moderation.report_at_capacity");
    assert_eq!(
        refused["detail"], "no report can be filed right now; try again later",
        "the detail must not tell the peer its own budget is spent"
    );
    assert_eq!(queued(&fixture).await, 0, "nothing is filed");
}

#[tokio::test]
async fn a_full_report_nonce_partition_is_a_429_never_a_500_or_a_replay() {
    // #912: the nonce is spent after verification, so a full partition must neither read as a
    // replay (`401`) nor as an outage (`500`).
    let (fixture, _) = shared().await;
    let (signer, public) = support::peer_keypair();
    pin(&fixture, public).await;
    let sample = CounterKey::FederatedReportNonce(format!("{PEER}:sample"));
    saturate(&fixture, &sample, budgets::FEDERATED_REPORT_NONCE, |i| {
        CounterKey::FederatedReportNonce(format!("filler.test:{i}"))
    })
    .await;

    let refused = file(
        &fixture,
        support::sign_report(
            &signer,
            &claim("0192f1a8-7c4e-4b6a-9d3e-000000000009", support::REPORTED_AT),
        ),
    )
    .await;
    refused.assert_status(StatusCode::TOO_MANY_REQUESTS);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.moderation.report_at_capacity");
    assert_eq!(queued(&fixture).await, 0, "nothing is filed");
}

#[tokio::test]
async fn a_grant_of_exactly_the_lifetime_ceiling_is_minted_and_a_longer_one_is_a_400() {
    // #529. The store measures the ninety days from the token's `issued_at`, which the codec floors
    // to a whole second. On a clock with a sub-second tail the route must measure from there too,
    // or a grant of exactly the ceiling is a store failure.
    let dsk = support::identity_key();
    let (fixture, bearer) = anchored(&dsk).await;
    publish_roster(&fixture, &bearer, &dsk, 1, &[(BOB, MemberRole::Reader)])
        .await
        .assert_status(StatusCode::OK);
    fixture.clock.advance(SignedDuration::from_millis(500));
    let ceiling = capsule_server::federation::MAX_GRANT_LIFETIME
        .as_secs()
        .unsigned_abs();
    let body = |seconds: u64| {
        serde_json::json!({
            "peer": PEER, "member": BOB, "scope": "read", "renewable_for": seconds,
        })
    };

    mint(&fixture, &bearer, body(ceiling))
        .await
        .assert_status(StatusCode::CREATED);
    let refused = mint(&fixture, &bearer, body(ceiling + 1)).await;
    refused.assert_status(StatusCode::BAD_REQUEST);
    let refused: Value = refused.json();
    assert_eq!(refused["code"], "error.federation.capability_malformed");
}

#[tokio::test]
async fn a_capability_is_refused_on_every_surface_that_is_not_a_federated_read() {
    // The codec proves a capability is unreadable to the session verifier; this proves the
    // *routing*. Only three operations take `ReadBearer` — the two reads and the refresh — and
    // every other secured operation takes `Auth<AccessToken>`, so a capability presented there
    // must be refused by the scheme rather than admitted as some default principal. Asserted on
    // the wire, because "which scheme is mounted where" is a property of the router.
    let (fixture, _) = shared().await;
    let (capability, _) = capability(&fixture, PEER, Scope::Read, 1).await;

    // A write on the album the capability is *for*, so nothing here is refused merely for
    // naming the wrong album.
    let roster = format!("/v1/albums/{}/roster", album());
    let capabilities = format!("/v1/albums/{}/capabilities", album());
    for (name, response) in [
        (
            "POST /v1/albums",
            fixture
                .client
                .post("/v1/albums")
                .header("authorization", &capability)
                .header("x-capsule-protocol", PROTOCOL_VERSION)
                .json(&serde_json::json!({ "album_id": second_album().as_str() }))
                .send()
                .await,
        ),
        (
            "PUT /v1/albums/{album_id}/roster",
            fixture
                .client
                .put(&roster)
                .header("authorization", &capability)
                .header("x-capsule-protocol", PROTOCOL_VERSION)
                .json(&serde_json::json!({ "roster_cbor": "" }))
                .send()
                .await,
        ),
        (
            "POST /v1/albums/{album_id}/capabilities",
            fixture
                .client
                .post(&capabilities)
                .header("authorization", &capability)
                .header("x-capsule-protocol", PROTOCOL_VERSION)
                .json(&mint_body("read"))
                .send()
                .await,
        ),
        (
            "POST /v1/upload",
            fixture
                .client
                .post("/v1/upload")
                .header("authorization", &capability)
                .header("x-capsule-protocol", PROTOCOL_VERSION)
                .json(&serde_json::json!({ "album_id": album().as_str() }))
                .send()
                .await,
        ),
        (
            "GET /v1/quota",
            fixture
                .client
                .get("/v1/quota")
                .header("authorization", &capability)
                .header("x-capsule-protocol", PROTOCOL_VERSION)
                .send()
                .await,
        ),
        (
            "GET /v1/moderation/record",
            fixture
                .client
                .get("/v1/moderation/record")
                .header("authorization", &capability)
                .header("x-capsule-protocol", PROTOCOL_VERSION)
                .send()
                .await,
        ),
    ] {
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{name} admitted a federation capability, or refused it as something other than \
             an unreadable credential"
        );
    }

    // And the same token is admitted on the one read it is for, so the cases above are refusing
    // the *surface* and not a token that had gone bad.
    page(&fixture, &capability, &album_query())
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn a_report_about_an_account_this_server_does_not_host_is_accepted_and_dropped() {
    // The intake must not become an account-enumeration oracle. An unresolvable report is a
    // permanent orphan row nobody can act on, so it is *not filed* — but the peer is told the
    // same thing either way, because a distinct status is exactly what a peer would sweep
    // identifiers against. "Pinned" is not "trusted with enumeration".
    let (fixture, _) = shared().await;
    let (signer, public) = support::peer_keypair();
    pin(&fixture, public).await;
    let hash = support::checksum(b"the reported bytes");

    let hosted = file(&fixture, report(&signer, &hash, Some("csam"))).await;
    let hosted_status = hosted.status();
    let hosted: Value = hosted.json();

    let stranger = file(
        &fixture,
        support::signed_report(
            &signer,
            PEER,
            "01937b7c-0000-7000-8000-0000000000dd",
            &hash,
            &album(),
            Some("csam"),
            support::REPORTED_AT,
        ),
    )
    .await;
    assert_eq!(
        stranger.status(),
        hosted_status,
        "the status must not vary with whether the account exists"
    );
    let stranger: Value = stranger.json();

    // The bodies must be the same *shape*, differing only in the identifier every accepted
    // report gets a fresh one of — a body that were empty, or missing a field, would be the
    // oracle back again one field along.
    assert_eq!(
        stranger
            .as_object()
            .expect("an object")
            .keys()
            .collect::<Vec<_>>(),
        hosted
            .as_object()
            .expect("an object")
            .keys()
            .collect::<Vec<_>>()
    );
    assert!(
        stranger["report_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_ne!(stranger["report_id"], hosted["report_id"]);

    // Only the resolvable one reached the queue.
    let pending = fixture
        .moderation
        .pending_reports()
        .await
        .expect("the store answers");
    assert_eq!(pending.len(), 1, "an unresolvable report is not filed");
    assert_eq!(pending[0].reported_user, UserId::new(reported()));
    assert_eq!(
        pending[0].report_id,
        hosted["report_id"].as_str().expect("a report id")
    );

    // And probing is not free: both requests were charged before the account was looked at.
    assert_eq!(
        fixture
            .counters
            .peek(
                &CounterKey::PeerReports(PEER.to_owned()),
                budgets::PEER_REPORTS,
                fixture.clock.now(),
            )
            .await
            .expect("the counter answers"),
        capsule_server::counter::Verdict::Admitted {
            remaining: budgets::PEER_REPORTS.limit - 2
        },
        "a swept identifier costs the peer its allowance"
    );
}
