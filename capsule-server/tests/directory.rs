//! The device-directory surface, end to end.
//!
//! Two properties carry the whole suite: the bytes come back exactly as they went in, and a
//! version that does not strictly advance changes nothing. The first is what makes a signature
//! still verify after a round trip; the second is what stops a server rolling a directory back
//! to un-revoke a device somebody deliberately removed.

mod support;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::account_revocation::RevocationCore;
use capsule_core::crypto::keys::{DeviceDirectory, DirectoryCore, HybridSigningKey};
use capsule_server::album::{AlbumRecord, AlbumStore as _};
use capsule_server::membership::{MemberRole, MembershipStore as _, RosterOutcome, RosterRecord};
use capsule_server::store::{AlbumId, Clock as _, OwnerId, UserId};
use kynos::http::StatusCode;
use serde_json::Value;
use support::owner_keys::Owner;
use support::{Fixture, album, owner, user};
use uuid::Uuid;

/// An account's identity key.
///
/// Held by the caller rather than generated inside `signed`, because the server anchors an
/// account to the first key it sees and a fresh key per publish would make every
/// second one a `403`.
fn ik() -> HybridSigningKey {
    HybridSigningKey::generate()
}

/// The `X-Capsule-Identity-Key` header value for `ik`.
fn anchor(ik: &HybridSigningKey) -> String {
    BASE64.encode(ik.verifying_key().to_bytes())
}

/// The signed CBOR of a directory for `user` at `version`, signed by `ik`.
fn signed_by(ik: &HybridSigningKey, user: Uuid, version: u64) -> Vec<u8> {
    let directory: DeviceDirectory = DirectoryCore {
        user_id: user,
        directory_version: version,
        updated_at: "2026-01-01T00:00:00Z".to_owned(),
        devices: Vec::new(),
        recovery: None,
        unknown: Default::default(),
    }
    .sign(ik);
    capsule_core::cbor::to_canonical_vec(&directory).expect("a directory serializes")
}

/// The seeded account's own id, as a UUID.
fn account() -> Uuid {
    Uuid::parse_str(user().as_str()).expect("the seeded account id is a uuid")
}

/// The bearer for the seeded account.
async fn bearer(fixture: &Fixture) -> String {
    format!("Bearer {}", fixture.login().await.access_token)
}

/// Publish `document`, asserting the status, and return the body.
async fn publish(
    fixture: &Fixture,
    bearer: &str,
    ik: &HybridSigningKey,
    document: Vec<u8>,
    expect: StatusCode,
) -> kynos::test::TestResponse {
    let response = fixture
        .client
        .post("/v1/auth/devices/directory")
        .header("authorization", bearer)
        .header("x-capsule-identity-key", &anchor(ik))
        .body("application/cbor", document)
        .send()
        .await;
    response.assert_status(expect);
    response
}

// ===========================================================================================

/// The bytes a client signed are the bytes every reader gets back.
#[tokio::test]
async fn a_published_directory_is_served_back_byte_for_byte() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let ik = ik();
    let document = signed_by(&ik, account(), 1);

    let accepted: Value = publish(&fixture, &bearer, &ik, document.clone(), StatusCode::OK)
        .await
        .json();
    assert_eq!(accepted["directory_version"], 1);

    let fetched = fixture
        .client
        .get(&format!("/v1/auth/devices/directory/{}", user()))
        .header("authorization", &bearer)
        .send()
        .await;
    fetched.assert_status(StatusCode::OK);
    assert_eq!(
        fetched.header("content-type"),
        Some("application/cbor"),
        "the media type is what lets a generated client decode without guessing"
    );
    assert_eq!(
        fetched.bytes().as_ref(),
        document.as_slice(),
        "a re-encoded directory is a directory whose signature no longer verifies, and the \
         failure would look like the publisher's bug"
    );
}

/// Invariant 23: a version that does not strictly advance is refused and changes nothing, and so is
/// one that jumps.
#[tokio::test]
async fn a_non_advancing_version_is_refused_and_leaves_the_stored_document_alone() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let ik = ik();
    let held = signed_by(&ik, account(), 5);
    publish(&fixture, &bearer, &ik, held.clone(), StatusCode::OK).await;

    // Equal is refused too. A republished version could carry a *different* device list under
    // the same number, which is the rollback wearing the right version. One out of reach would
    // leave the owner no next version to revoke a device with.
    for version in [5_u64, 4, 1, 5 + (1 << 16) + 1, u64::MAX] {
        let problem: Value = publish(
            &fixture,
            &bearer,
            &ik,
            signed_by(&ik, account(), version),
            StatusCode::CONFLICT,
        )
        .await
        .json();
        assert_eq!(problem["code"], "error.directory.version_conflict");
        assert_eq!(problem["stored"], 5);
        assert_eq!(
            problem["submitted"], version,
            "the client is told both numbers, which is the difference between re-reading and \
             retrying the same losing document forever"
        );
    }

    let fetched = fixture
        .client
        .get(&format!("/v1/auth/devices/directory/{}", user()))
        .header("authorization", &bearer)
        .send()
        .await;
    assert_eq!(
        fetched.bytes().as_ref(),
        held.as_slice(),
        "a refused publish must not have replaced the document a revocation is recorded in"
    );
}

/// Somebody with the identity key made a full jump, the owner went above it, and then the server
/// lost the account. The owner's directory is the first one there, and the next one follows it.
#[tokio::test]
async fn a_server_that_lost_the_account_takes_its_directory_at_any_version_it_had() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let ik = ik();
    let first = 1 << 32;
    for (version, expect) in [
        (first + 1, StatusCode::CONFLICT),
        (u64::MAX, StatusCode::CONFLICT),
        ((1 << 16) + 2, StatusCode::OK),
        ((1 << 16) + 3, StatusCode::OK),
        (first, StatusCode::CONFLICT),
    ] {
        let document = signed_by(&ik, account(), version);
        publish(&fixture, &bearer, &ik, document, expect).await;
    }
}

/// A strictly advancing version replaces it.
#[tokio::test]
async fn an_advancing_version_replaces_the_stored_document() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let ik = ik();
    publish(
        &fixture,
        &bearer,
        &ik,
        signed_by(&ik, account(), 1),
        StatusCode::OK,
    )
    .await;
    let newer = signed_by(&ik, account(), 2);
    let accepted: Value = publish(&fixture, &bearer, &ik, newer.clone(), StatusCode::OK)
        .await
        .json();
    assert_eq!(accepted["directory_version"], 2);

    let fetched = fixture
        .client
        .get(&format!("/v1/auth/devices/directory/{}", user()))
        .header("authorization", &bearer)
        .send()
        .await;
    assert_eq!(fetched.bytes().as_ref(), newer.as_slice());
}

/// A document signed for another account cannot be published under this one.
#[tokio::test]
async fn a_document_signed_for_another_account_is_refused() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let somebody_else = Uuid::parse_str("01937b7c-0000-7000-8000-0000000000ff").expect("a uuid");

    let ik = ik();
    let problem: Value = publish(
        &fixture,
        &bearer,
        &ik,
        signed_by(&ik, somebody_else, 1),
        StatusCode::BAD_REQUEST,
    )
    .await
    .json();
    assert_eq!(problem["code"], "error.directory.malformed");
    assert!(
        problem["detail"]
            .as_str()
            .expect("a detail")
            .contains("different account"),
        "the account is decided by the signed core, not by the token alone"
    );
}

/// Bytes that are not a directory are refused before anything is stored.
#[tokio::test]
async fn a_body_that_is_not_a_directory_is_refused() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;

    let problem: Value = publish(
        &fixture,
        &bearer,
        &ik(),
        b"not a directory".to_vec(),
        StatusCode::BAD_REQUEST,
    )
    .await
    .json();
    assert_eq!(problem["code"], "error.directory.malformed");

    fixture
        .client
        .get(&format!("/v1/auth/devices/directory/{}", user()))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
}

/// A body in the wrong media type is refused by the extractor, not by the handler.
#[tokio::test]
async fn a_body_in_the_wrong_media_type_is_refused() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;

    fixture
        .client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .header("x-capsule-identity-key", &anchor(&ik()))
        .body("application/json", "{}")
        .send()
        .await
        .assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

/// An account that has never published is a coded `404`, not an empty document.
#[tokio::test]
async fn an_unpublished_account_is_not_found() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;

    let response = fixture
        .client
        .get("/v1/auth/devices/directory/01937b7c-0000-7000-8000-0000000000ff")
        .header("authorization", &bearer)
        .send()
        .await;
    response.assert_status(StatusCode::NOT_FOUND);
    let problem: Value = response.json();
    assert_eq!(problem["code"], "error.directory.not_published");
}

/// An account that is not the seeded one.
const BOB: &str = "01937b7c-0000-7000-8000-0000000000b0";

/// Fetch `target`'s directory as `bearer`.
async fn fetch(fixture: &Fixture, bearer: &str, target: &str) -> kynos::test::TestResponse {
    fixture
        .client
        .get(&format!("/v1/auth/devices/directory/{target}"))
        .header("authorization", bearer)
        .send()
        .await
}

/// Put `album`, owned by `owner`, in the stores with `members` on its roster at `version`.
async fn share(fixture: &Fixture, album: &AlbumId, owner: &str, version: u64, members: &[&str]) {
    fixture
        .albums
        .provision(AlbumRecord {
            retention_secs: capsule_core::sidecar::MIN_ALBUM_RETENTION_SECS,
            album_id: album.clone(),
            owner_id: OwnerId::new(owner),
            protocol_version: "2026-01-01".to_owned(),
            created_at: fixture.clock.now(),
            upgrade: None,
        })
        .await
        .expect("the store provisions");
    let applied = fixture
        .members
        .apply_roster(
            RosterRecord {
                album_id: album.clone(),
                roster_version: version,
                amk_epoch: version,
                attested_by_device: Uuid::from_u128(1),
                received_at: fixture.clock.now(),
                document: version.to_be_bytes().to_vec(),
            },
            members
                .iter()
                .map(|user| (UserId::new(*user), MemberRole::Reader))
                .collect(),
        )
        .await
        .expect("the store applies");
    assert!(matches!(applied, RosterOutcome::Applied(_)), "{applied:?}");
}

/// A stranger is answered for a published directory exactly as for one that never was.
#[tokio::test]
async fn a_stranger_cannot_tell_a_published_directory_from_none() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let ik = ik();
    publish(
        &fixture,
        &bearer,
        &ik,
        signed_by(&ik, account(), 1),
        StatusCode::OK,
    )
    .await;
    // Bob shares an album with somebody else, which gives him nothing here.
    share(&fixture, &album(), "somebody-else", 1, &[BOB]).await;

    let stranger = fixture.other_bearer(BOB).await;
    let published = fetch(&fixture, &stranger, user().as_str()).await;
    published.assert_status(StatusCode::NOT_FOUND);
    let never = fetch(&fixture, &stranger, "01937b7c-0000-7000-8000-0000000000ff").await;
    never.assert_status(StatusCode::NOT_FOUND);
    let said = |response: &kynos::test::TestResponse| {
        let mut problem: Value = response.json();
        // Drawn for each request.
        problem
            .as_object_mut()
            .expect("a problem object")
            .remove("request_id");
        problem
    };
    assert_eq!(said(&published), said(&never));
    assert_eq!(published.header("x-capsule-identity-key"), None);
}

/// Sharing an album gives a member the directory of its owner and of every other member, former
/// ones included, and gives the owner a member's. It ends when the reader leaves.
#[tokio::test]
async fn accounts_that_share_an_album_fetch_each_others_directory() {
    const OWNER: &str = "01937b7c-0000-7000-8000-0000000000a0";
    let me = user();
    // Who owns the album, who is on its first roster, and who is on its second.
    for (owner, first, second, allowed) in [
        (me.as_str(), &[BOB][..], &[BOB][..], true),
        (BOB, &[me.as_str()], &[me.as_str()], true),
        (OWNER, &[me.as_str(), BOB], &[me.as_str(), BOB], true),
        (OWNER, &[me.as_str(), BOB], &[BOB], true),
        (OWNER, &[me.as_str(), BOB], &[me.as_str()], false),
        (me.as_str(), &[BOB], &[], false),
        (BOB, &[me.as_str()], &[], true),
    ] {
        let fixture = Fixture::working();
        let bearer = bearer(&fixture).await;
        let ik = ik();
        let document = signed_by(&ik, account(), 1);
        publish(&fixture, &bearer, &ik, document.clone(), StatusCode::OK).await;
        share(&fixture, &album(), owner, 1, first).await;
        share(&fixture, &album(), owner, 2, second).await;

        let fetched = fetch(&fixture, &fixture.other_bearer(BOB).await, me.as_str()).await;
        if allowed {
            fetched.assert_status(StatusCode::OK);
            assert_eq!(fetched.bytes().as_ref(), document.as_slice());
            assert_eq!(
                fetched.header("x-capsule-identity-key"),
                Some(anchor(&ik).as_str())
            );
        } else {
            fetched.assert_status(StatusCode::NOT_FOUND);
        }
    }
}

/// Membership that cannot be read is an outage and not a stranger's `404`.
#[tokio::test]
async fn an_unreadable_membership_is_an_outage() {
    let fixture = Fixture::working();
    fixture.members.set_unavailable(true);
    let bob = fixture.other_bearer(BOB).await;
    fetch(&fixture, &bob, user().as_str())
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
}

/// Both operations need a credential.
#[tokio::test]
async fn the_directory_surface_requires_a_credential() {
    let fixture = Fixture::working();

    fixture
        .client
        .post("/v1/auth/devices/directory")
        .header("x-capsule-identity-key", &anchor(&ik()))
        .body("application/cbor", signed_by(&ik(), account(), 1))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    fixture
        .client
        .get(&format!("/v1/auth/devices/directory/{}", user()))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

/// The account is anchored to the first identity key it publishes under.
///
/// This is invariant 23's second clause reaching the wire. Before it, an authenticated caller
/// could publish a document that verifies under no key, and the revoke-all — which
/// accepts a candidate IK only if it verifies the account's stored directory — would have been
/// permanently disabled for that account by a stolen session token. A stolen token cannot
/// revoke everything; it must not be able to make sure nobody can.
#[tokio::test]
async fn a_second_identity_key_cannot_take_over_an_anchored_account() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let anchored = ik();
    let attacker = ik();

    publish(
        &fixture,
        &bearer,
        &anchored,
        signed_by(&anchored, account(), 1),
        StatusCode::OK,
    )
    .await;

    let problem: Value = publish(
        &fixture,
        &bearer,
        &attacker,
        signed_by(&attacker, account(), 2),
        StatusCode::FORBIDDEN,
    )
    .await
    .json();
    assert_eq!(problem["code"], "error.directory.identity_mismatch");
    assert!(
        !problem.to_string().contains(&anchor(&anchored)),
        "the refusal must not echo the stored anchor: a refusal that answers a question the \
         caller did not ask is a refusal that will be used for it"
    );

    // The anchored key still works, so this is a lockout of the impostor and not of the account.
    publish(
        &fixture,
        &bearer,
        &anchored,
        signed_by(&anchored, account(), 2),
        StatusCode::OK,
    )
    .await;
}

/// The one way the account's identity key moves: the recovery key in force signs the next one
/// into its place. Everybody else signed in is signed out by it.
#[tokio::test]
async fn the_recovery_key_in_force_replaces_the_identity_key_and_ends_every_other_session() {
    let fixture = Fixture::working();
    let mut keys = Owner::seeded();
    let recovery = keys.secret("the owner's");
    let bearer = bearer(&fixture).await;
    let thief = format!("Bearer {}", fixture.login().await.access_token);

    // The account's recovery key, pinned by its first escrow and named by its directory.
    let first = keys.directory(1, false, None, Vec::new());
    publish(&fixture, &bearer, &keys.identity, first, StatusCode::OK).await;
    let early = keys.directory(2, false, Some(&recovery), Vec::new());
    let refused: Value = publish(
        &fixture,
        &bearer,
        &keys.identity,
        early.clone(),
        StatusCode::FORBIDDEN,
    )
    .await
    .json();
    assert_eq!(refused["code"], "error.directory.recovery_mismatch");
    fixture
        .client
        .put("/v1/auth/escrow")
        .header("authorization", &bearer)
        .body("application/octet-stream", keys.root(1, 1, &recovery, None))
        .send()
        .await
        .assert_status(StatusCode::OK);
    publish(&fixture, &bearer, &keys.identity, early, StatusCode::OK).await;

    // The thief has the identity key: it cannot drop the recovery key, nor rotate.
    let dropped = keys.directory(3, false, None, Vec::new());
    let refused: Value = publish(
        &fixture,
        &thief,
        &keys.identity,
        dropped,
        StatusCode::FORBIDDEN,
    )
    .await
    .json();
    assert_eq!(refused["code"], "error.directory.recovery_mismatch");
    let next = ik();
    let forged = keys.rotation(&keys.secret("the thief's"), &next, 3);
    let signed = keys.rotation(&recovery, &next, 3);
    let old = std::mem::replace(&mut keys.identity, next);
    let forged = keys.directory(3, false, Some(&recovery), vec![forged]);
    let refused: Value = publish(
        &fixture,
        &thief,
        &keys.identity,
        forged,
        StatusCode::FORBIDDEN,
    )
    .await
    .json();
    assert_eq!(refused["code"], "error.directory.identity_mismatch");

    let rotated = keys.directory(3, false, Some(&recovery), vec![signed]);
    publish(&fixture, &bearer, &keys.identity, rotated, StatusCode::OK).await;
    let profile = async |bearer: &str, expect| {
        fixture
            .client
            .get("/v1/auth/profile")
            .header("authorization", bearer)
            .send()
            .await
            .assert_status(expect);
    };
    profile(&bearer, StatusCode::OK).await;
    profile(&thief, StatusCode::UNAUTHORIZED).await;

    // The key it replaced publishes no more.
    let current = std::mem::replace(&mut keys.identity, old);
    let back = keys.directory(4, false, Some(&recovery), Vec::new());
    publish(
        &fixture,
        &bearer,
        &keys.identity,
        back,
        StatusCode::FORBIDDEN,
    )
    .await;
    drop(current);
}

/// A document that does not verify under the key it was published with is refused.
#[tokio::test]
async fn a_document_that_does_not_verify_under_its_declared_key_is_refused() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let declared = ik();
    let actual = ik();

    let problem: Value = publish(
        &fixture,
        &bearer,
        &declared,
        signed_by(&actual, account(), 1),
        StatusCode::BAD_REQUEST,
    )
    .await
    .json();
    assert_eq!(problem["code"], "error.directory.malformed");

    fixture
        .client
        .get(&format!("/v1/auth/devices/directory/{}", user()))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
}

/// A publish with no identity key is refused rather than stored unverified.
#[tokio::test]
async fn a_publish_without_an_identity_key_is_refused() {
    // The header is required, not optional-with-a-fallback. An optional anchor would mean the
    // unverified path still exists and every client that omits the header takes it.
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;

    let response = fixture
        .client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .body("application/cbor", signed_by(&ik(), account(), 1))
        .send()
        .await;
    response.assert_status(StatusCode::BAD_REQUEST);
    let problem: Value = response.json();
    assert_eq!(problem["code"], "error.directory.malformed");
}

/// A malformed identity key is refused before the document is decoded.
#[tokio::test]
async fn an_identity_key_that_is_not_base64_is_refused() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;

    let response = fixture
        .client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .header("x-capsule-identity-key", "not base64 at all!!")
        .body("application/cbor", signed_by(&ik(), account(), 1))
        .send()
        .await;
    response.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json::<Value>()["code"],
        "error.directory.malformed"
    );
}

// ===========================================================================================
// The owner ledger (#753)
// ===========================================================================================

/// A publish is ledgered before the store commits: the account, the version and the hash of the
/// signed document.
#[tokio::test]
async fn a_publish_is_ledgered_with_its_version_and_document_hash() {
    use capsule_server::ledger::LedgerEvent;

    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let ik = ik();
    let document = signed_by(&ik, account(), 3);
    publish(&fixture, &bearer, &ik, document.clone(), StatusCode::OK).await;

    let entries = fixture.verified_ledger(&owner()).await;
    let [entry] = entries.as_slice() else {
        panic!("one directory entry, got {entries:?}");
    };
    assert_eq!(
        entry.core.event,
        LedgerEvent::Directory {
            user_id: user().as_str().to_owned(),
            directory_version: 3,
            document_hash: capsule_core::crypto::hash::hash_bytes(&document),
        }
    );
}

/// A publish keeps the document and the identity key beside the ledger under the hash its entry
/// records, so a rebuild verifies manifests against it from the blob root alone (#782).
#[tokio::test]
async fn a_publish_attaches_its_document_and_identity_key_under_the_ledgered_hash() {
    use capsule_server::ledger::OwnerLedger as _;
    use capsule_server::ledger::directory::DirectoryCopy;

    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let ik = ik();
    let document = signed_by(&ik, account(), 1);
    publish(&fixture, &bearer, &ik, document.clone(), StatusCode::OK).await;

    let kept = fixture
        .ledger
        .attachment(&owner(), &capsule_core::crypto::hash::hash_bytes(&document))
        .await
        .expect("the ledger answers")
        .expect("the copy is kept");
    assert_eq!(
        DirectoryCopy::decode(&kept),
        Ok(DirectoryCopy {
            identity_key: ik.verifying_key().to_bytes(),
            document,
        })
    );
}

/// A copy that lands while the entry cannot still refuses the publish: nothing is stored or
/// ledgered, and the copy left behind names nothing.
#[tokio::test]
async fn an_attached_copy_whose_entry_cannot_append_still_refuses_the_publish() {
    use capsule_server::ledger::OwnerLedger as _;

    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let ik = ik();
    let document = signed_by(&ik, account(), 1);
    fixture.ledger.set_appends_unavailable(true);

    let problem: Value = publish(
        &fixture,
        &bearer,
        &ik,
        document.clone(),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await
    .json();
    assert_eq!(problem["code"], "error.directory.unavailable");
    assert!(
        fixture
            .ledger
            .attachment(&owner(), &capsule_core::crypto::hash::hash_bytes(&document))
            .await
            .expect("the ledger answers")
            .is_some(),
        "the copy was attached before the append failed"
    );
    assert!(
        fixture.verified_ledger(&owner()).await.is_empty(),
        "nothing was ledgered"
    );
    fixture
        .client
        .get(&format!("/v1/auth/devices/directory/{}", user()))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
}

/// A ledger that cannot append refuses the publish, and nothing is stored.
#[tokio::test]
async fn a_ledger_that_cannot_append_refuses_the_publish() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let ik = ik();
    fixture.ledger.set_unavailable(true);

    let problem: Value = publish(
        &fixture,
        &bearer,
        &ik,
        signed_by(&ik, account(), 1),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await
    .json();
    assert_eq!(problem["code"], "error.directory.unavailable");

    fixture
        .client
        .get(&format!("/v1/auth/devices/directory/{}", user()))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
}

/// A publish refused before the ledger is reached leaves no entry, and one the store refuses
/// after it leaves the entry it was offered under.
#[tokio::test]
async fn only_a_publish_that_reaches_the_store_is_ledgered() {
    let fixture = Fixture::working();
    let bearer = bearer(&fixture).await;
    let ik = ik();
    publish(
        &fixture,
        &bearer,
        &ik,
        b"not a directory".to_vec(),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(
        fixture.verified_ledger(&owner()).await.is_empty(),
        "a malformed body is refused before anything is ledgered"
    );

    publish(
        &fixture,
        &bearer,
        &ik,
        signed_by(&ik, account(), 2),
        StatusCode::OK,
    )
    .await;
    publish(
        &fixture,
        &bearer,
        &ik,
        signed_by(&ik, account(), 1),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        fixture.verified_ledger(&owner()).await.len(),
        2,
        "the stale offer is recorded as attempted; replaying it re-runs the version check"
    );
}

/// A registered account is anchored before it publishes: a stolen session cannot anchor another
/// key by publishing first, nothing of the attempt is ledgered, and the registrant's own first
/// publish still goes through.
#[tokio::test]
async fn a_registered_accounts_first_directory_is_under_the_key_it_registered() {
    let fixture = Fixture::working();
    let tokens: Value = fixture
        .client
        .post("/v1/auth/register")
        .header("accept", "application/json")
        .json(&support::registration(
            "anchored@example.test",
            "correct horse battery",
        ))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let bearer = format!(
        "Bearer {}",
        tokens["access_token"].as_str().expect("a token")
    );
    let profile: Value = fixture
        .client
        .get("/v1/auth/profile")
        .header("authorization", &bearer)
        .send()
        .await
        .json();
    let id = profile["user_id"].as_str().expect("an id");
    let account = Uuid::parse_str(id).expect("a uuid");

    let thief = ik();
    let problem: Value = publish(
        &fixture,
        &bearer,
        &thief,
        signed_by(&thief, account, 1),
        StatusCode::FORBIDDEN,
    )
    .await
    .json();
    assert_eq!(problem["code"], "error.directory.identity_mismatch");
    let entries = fixture.verified_ledger(&OwnerId::new(id)).await;
    assert!(entries.is_empty(), "the refused publish was ledgered");

    let own = support::registration_key();
    publish(
        &fixture,
        &bearer,
        &own,
        signed_by(&own, account, 1),
        StatusCode::OK,
    )
    .await;
}

/// Register `email`, and answer with its bearer and its id.
async fn registered(fixture: &Fixture, email: &str) -> (String, Uuid) {
    let tokens: Value = fixture
        .client
        .post("/v1/auth/register")
        .header("accept", "application/json")
        .json(&support::registration(email, "correct horse battery"))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let bearer = format!(
        "Bearer {}",
        tokens["access_token"].as_str().expect("a token")
    );
    let id = account_of(fixture, &bearer).await;
    (bearer, id)
}

async fn account_of(fixture: &Fixture, bearer: &str) -> Uuid {
    let profile: Value = fixture
        .client
        .get("/v1/auth/profile")
        .header("authorization", bearer)
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    Uuid::parse_str(profile["user_id"].as_str().expect("an id")).expect("a uuid")
}

async fn change_id(fixture: &Fixture, bearer: &str, body: &Value, expect: StatusCode) -> Value {
    fixture
        .client
        .post("/v1/auth/account-id")
        .header("accept", "application/json")
        .header("authorization", bearer)
        .json(body)
        .send()
        .await
        .assert_status(expect)
        .json()
}

/// An account that holds nothing takes its library's id once (#1720): the answer's tokens name
/// the new id, the old ones are over, a directory for the new id publishes, and from then on the
/// id stays.
#[tokio::test]
async fn an_account_that_holds_nothing_takes_its_librarys_id_once() {
    let fixture = Fixture::working();
    let (old_bearer, from) = registered(&fixture, "offline@example.test").await;
    let library = Uuid::now_v7();
    let body = support::account_id_change(from, library);
    let tokens = change_id(&fixture, &old_bearer, &body, StatusCode::OK).await;
    let bearer = format!(
        "Bearer {}",
        tokens["access_token"].as_str().expect("a token")
    );
    assert_eq!(account_of(&fixture, &bearer).await, library);
    fixture
        .client
        .get("/v1/auth/profile")
        .header("authorization", &old_bearer)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    let own = support::registration_key();
    publish(
        &fixture,
        &bearer,
        &own,
        signed_by(&own, library, 1),
        StatusCode::OK,
    )
    .await;
    let again = support::account_id_change(library, Uuid::now_v7());
    let problem = change_id(&fixture, &bearer, &again, StatusCode::CONFLICT).await;
    assert_eq!(problem["code"], "error.auth.account_in_use");
}

/// The id is proven by the key the account is anchored to, and neither a live account's id nor
/// one somebody left is given to another.
#[tokio::test]
async fn an_id_is_not_taken_from_another_account_or_under_another_key() {
    let fixture = Fixture::working();
    let (bearer, from) = registered(&fixture, "first@example.test").await;
    let library = Uuid::now_v7();
    let thief = capsule_core::crypto::account_id::AccountIdProof::sign(
        &ik(),
        support::SERVER_ORIGIN,
        from,
        library,
    );
    let mut stolen = support::account_id_change(from, library);
    stolen["identity_key"] = BASE64.encode(thief.identity_key.to_bytes()).into();
    stolen["identity_proof"] = BASE64.encode(thief.signature.to_bytes()).into();
    let problem = change_id(&fixture, &bearer, &stolen, StatusCode::FORBIDDEN).await;
    assert_eq!(problem["code"], "error.directory.identity_mismatch");

    let good = support::account_id_change(from, library);
    change_id(&fixture, &bearer, &good, StatusCode::OK).await;
    let (other, other_id) = registered(&fixture, "second@example.test").await;
    for taken in [library, from] {
        let body = support::account_id_change(other_id, taken);
        let problem = change_id(&fixture, &other, &body, StatusCode::CONFLICT).await;
        assert_eq!(problem["code"], "error.auth.account_id_used");
    }
}

/// A session whose credential is old cannot move the account.
#[tokio::test]
async fn a_stale_session_does_not_change_an_account_id() {
    let fixture = Fixture::working();
    let (bearer, from) = registered(&fixture, "stale@example.test").await;
    fixture.clock.advance(jiff::SignedDuration::from_mins(11));
    let body = support::account_id_change(from, Uuid::now_v7());
    let problem = change_id(&fixture, &bearer, &body, StatusCode::FORBIDDEN).await;
    assert_eq!(problem["code"], "error.auth.credential_stale");
}

/// The certificate that ends `user`'s account, signed by `ik`, as the wire carries it.
fn certificate(ik: &HybridSigningKey, user: Uuid) -> String {
    let signed = RevocationCore {
        user_id: user,
        revoked_at: "2026-01-02T00:00:00Z".to_owned(),
    }
    .sign(ik);
    BASE64.encode(capsule_core::cbor::to_canonical_vec(&signed).expect("a certificate encodes"))
}

/// End the caller's account with `certificate`, asserting the status.
async fn end(fixture: &Fixture, bearer: &str, certificate: &str, expect: StatusCode) {
    fixture
        .client
        .post("/v1/auth/account/revocation")
        .header("authorization", bearer)
        .json(&serde_json::json!({ "certificate": certificate }))
        .send()
        .await
        .assert_status(expect);
}

/// The public record for `id`.
async fn served(fixture: &Fixture, id: &str) -> kynos::test::TestResponse {
    fixture
        .client
        .get(&format!("/.well-known/capsule/account-revocations/{id}"))
        .send()
        .await
}

/// An ended account publishes no more, anyone can fetch the proof, and an account in use reads the
/// same as one that does not exist.
#[tokio::test]
async fn an_ended_account_takes_no_directory_and_its_certificate_is_public() {
    let fixture = Fixture::working();
    let ik = ik();
    let first = bearer(&fixture).await;
    let other = bearer(&fixture).await;
    publish(
        &fixture,
        &first,
        &ik,
        signed_by(&ik, account(), 1),
        StatusCode::OK,
    )
    .await;

    let in_use = served(&fixture, user().as_str()).await;
    in_use.assert_status(StatusCode::NOT_FOUND);
    let nobody = served(&fixture, &Uuid::from_u128(77).to_string()).await;
    nobody.assert_status(StatusCode::NOT_FOUND);
    let code = |response: &kynos::test::TestResponse| response.json::<Value>()["code"].clone();
    assert_eq!(code(&in_use), code(&nobody));

    let signed = certificate(&ik, account());
    end(&fixture, &first, &signed, StatusCode::NO_CONTENT).await;
    end(&fixture, &first, &signed, StatusCode::NO_CONTENT).await;
    let record = served(&fixture, user().as_str()).await;
    record.assert_status(StatusCode::OK);
    assert_eq!(record.json::<Value>()["certificate"], signed.as_str());

    let refused = publish(
        &fixture,
        &first,
        &ik,
        signed_by(&ik, account(), 2),
        StatusCode::GONE,
    )
    .await;
    assert_eq!(code(&refused), "error.directory.account_ended");
    let entries = fixture.verified_ledger(&owner()).await;
    assert_eq!(entries.len(), 1, "a rebuild finds no directory from after");
    // Every other session ended with it.
    fixture
        .client
        .get("/v1/auth/devices")
        .header("authorization", &other)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

/// What the server's own authority says of an ended account's device: in force for nothing, and
/// still known for the owner's delete and restore.
#[tokio::test]
async fn an_ended_accounts_device_is_known_for_the_trash_only() {
    use capsule_core::crypto::keys::DeviceEntry;
    use capsule_server::upload::WriteAuthority as _;

    let fixture = Fixture::working();
    let ik = ik();
    let first = bearer(&fixture).await;
    let device = Uuid::from_u128(0xD1);
    let core = DirectoryCore {
        user_id: account(),
        directory_version: 1,
        updated_at: "2026-01-01T00:00:00Z".to_owned(),
        devices: vec![DeviceEntry {
            device_id: device,
            dsk_public: HybridSigningKey::generate().verifying_key(),
            dek_public: None,
            added_at: "2026-01-01T00:00:00Z".to_owned(),
            revoked_at: None,
            unknown: Default::default(),
        }],
        recovery: None,
        unknown: Default::default(),
    };
    let document = capsule_core::cbor::to_canonical_vec(&core.sign(&ik)).expect("encodes");
    publish(&fixture, &first, &ik, document, StatusCode::OK).await;
    let authority = capsule_server::album::authority::ProvisionedAuthority::new(
        fixture.albums.clone(),
        fixture.directories.clone(),
        fixture.members.clone(),
        fixture.clock.clone(),
    );
    for ended in [false, true] {
        if ended {
            let signed = certificate(&ik, account());
            end(&fixture, &first, &signed, StatusCode::NO_CONTENT).await;
        }
        let caller = user();
        let writes = authority.device_in_force(&caller, device).await;
        assert_eq!(writes.expect("answers").is_some(), !ended);
        for (named, known) in [(device, true), (Uuid::from_u128(0xD2), false)] {
            let trash = authority.device_for_owners_trash(&caller, named).await;
            assert_eq!(trash.expect("answers").is_some(), known);
        }
    }
}

/// A session alone ends nothing: the account's own identity key signs, for this account.
#[tokio::test]
async fn only_the_accounts_identity_key_ends_it() {
    let fixture = Fixture::working();
    let ik = ik();
    let bearer = bearer(&fixture).await;
    end(
        &fixture,
        &bearer,
        &certificate(&ik, account()),
        StatusCode::FORBIDDEN,
    )
    .await;
    publish(
        &fixture,
        &bearer,
        &ik,
        signed_by(&ik, account(), 1),
        StatusCode::OK,
    )
    .await;
    let stranger = HybridSigningKey::generate();
    for (certificate, status) in [
        (certificate(&stranger, account()), StatusCode::FORBIDDEN),
        (certificate(&ik, Uuid::from_u128(5)), StatusCode::FORBIDDEN),
        (BASE64.encode(b"garbage"), StatusCode::BAD_REQUEST),
        ("%%".to_owned(), StatusCode::BAD_REQUEST),
    ] {
        end(&fixture, &bearer, &certificate, status).await;
    }
    publish(
        &fixture,
        &bearer,
        &ik,
        signed_by(&ik, account(), 2),
        StatusCode::OK,
    )
    .await;
}
