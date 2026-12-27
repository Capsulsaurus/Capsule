//! The master-key escrow surface, end to end.
//!
//! Two cases carry the acceptance. `a_rotation_replaces_the_escrow_and_the_old_one_is_gone`: after
//! a guided re-wrap the lost recovery secret must unwrap nothing, and a server that kept the
//! previous blob would preserve exactly the artifact the rotation exists to destroy.
//! `a_new_secret_the_old_one_did_not_sign_waits_and_can_be_stopped`: an unlocked device holds the
//! identity key, and that alone must not take the account's recovery away.

mod support;

use capsule_server::activity::ActivityKind;
use capsule_server::counter::budgets;
use capsule_server::escrow::authority::ESCROW_LOCK;
use kynos::http::StatusCode;
use kynos::test::TestResponse;
use serde_json::Value;
use support::Fixture;
use support::owner_keys::Owner;

/// A blob that is not a real wrap and does not need to be: the server cannot tell.
fn wrapped(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| seed ^ (i as u8)).collect()
}

/// A fixture whose account published one device, the account's keys, and a session.
async fn owned() -> (Fixture, Owner, String) {
    let fixture = Fixture::working();
    let owner = Owner::seeded();
    owner.publish(&fixture, 1, false).await;
    let bearer = fixture.bearer().await;
    (fixture, owner, bearer)
}

/// `PUT` `body` at `path` and assert the status.
async fn put(
    fixture: &Fixture,
    bearer: &str,
    path: &str,
    body: Vec<u8>,
    expect: StatusCode,
) -> TestResponse {
    let response = fixture
        .client
        .put(path)
        .header("authorization", bearer)
        .header("accept", "application/json")
        .body("application/octet-stream", body)
        .send()
        .await;
    response.assert_status(expect);
    response
}

/// Store `escrow` and assert the status.
async fn store(
    fixture: &Fixture,
    bearer: &str,
    escrow: Vec<u8>,
    expect: StatusCode,
) -> TestResponse {
    put(fixture, bearer, "/v1/auth/escrow", escrow, expect).await
}

async fn get(fixture: &Fixture, bearer: &str, path: &str, expect: StatusCode) -> TestResponse {
    let response = fixture
        .client
        .get(path)
        .header("authorization", bearer)
        .send()
        .await;
    response.assert_status(expect);
    response
}

/// Fetch the caller's escrow and assert the status.
async fn fetch(fixture: &Fixture, bearer: &str, expect: StatusCode) -> TestResponse {
    get(fixture, bearer, "/v1/auth/escrow", expect).await
}

/// How the caller's escrow stands.
async fn status(fixture: &Fixture, bearer: &str) -> Value {
    get(fixture, bearer, "/v1/auth/escrow/status", StatusCode::OK)
        .await
        .json()
}

/// The escrow events in the owner's log, newest first.
async fn logged(fixture: &Fixture) -> Vec<ActivityKind> {
    fixture
        .activity_kinds(&support::user())
        .await
        .into_iter()
        .filter(|kind| *kind != ActivityKind::SignInPassword)
        .collect()
}

#[tokio::test]
async fn a_stored_escrow_comes_back_byte_for_byte() {
    // The bytes are what a client runs its KDF against. A re-encoded wrap is a wrap that no
    // longer opens, and the failure would look like a lost master key.
    let (fixture, owner, bearer) = owned().await;
    let escrow = owner.root(1, 0xA5, &owner.secret("one"), None);

    let body: Value = store(&fixture, &bearer, escrow.clone(), StatusCode::OK)
        .await
        .json();
    assert_eq!(body["replaced"], false, "the account's first");
    assert_eq!(body["generation"], 1);
    assert_eq!(body.get("effective_in"), None, "a first escrow never waits");
    let fetched = fetch(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(fetched.bytes().as_ref(), escrow.as_slice());
    assert_eq!(
        logged(&fixture).await,
        [ActivityKind::EscrowFetched],
        "every fetch of what opens the account is in its owner's log"
    );

    // A log that cannot record does not stand between a person and their recovery.
    fixture.activity.set_unavailable(true);
    fetch(&fixture, &bearer, StatusCode::OK).await;
}

#[tokio::test]
async fn an_account_that_escrowed_nothing_says_so() {
    let (fixture, _, bearer) = owned().await;
    for path in ["/v1/auth/escrow", "/v1/auth/escrow/status"] {
        let problem: Value = get(&fixture, &bearer, path, StatusCode::NOT_FOUND)
            .await
            .json();
        assert_eq!(problem["code"], "error.escrow.not_stored");
    }
    assert_eq!(logged(&fixture).await, [], "nothing was served");
}

#[tokio::test]
async fn a_body_that_is_no_signed_escrow_is_malformed() {
    let (fixture, _, bearer) = owned().await;
    for body in [
        Vec::new(),
        wrapped(1, 64),
        vec![7; capsule_server::escrow::MAX_ESCROW_BYTES + 1],
    ] {
        let problem: Value = store(&fixture, &bearer, body, StatusCode::BAD_REQUEST)
            .await
            .json();
        assert_eq!(problem["code"], "error.escrow.malformed");
    }
    fetch(&fixture, &bearer, StatusCode::NOT_FOUND).await;
}

/// What a stolen session can do with this surface: nothing.
#[tokio::test]
async fn a_session_without_the_accounts_keys_stores_nothing() {
    let (fixture, owner, bearer) = owned().await;
    let secret = owner.secret("one");
    let held = owner.root(1, 1, &secret, None);
    store(&fixture, &bearer, held.clone(), StatusCode::OK).await;

    let thief = Owner::seeded();
    let theirs = thief.secret("theirs");
    for forged in [
        thief.root(2, 9, &theirs, None),
        thief.root(2, 9, &theirs, Some(&theirs)),
    ] {
        let problem: Value = store(&fixture, &bearer, forged, StatusCode::FORBIDDEN)
            .await
            .json();
        assert_eq!(problem["code"], "error.escrow.proof_invalid");
    }
    let fetched = fetch(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(fetched.bytes().as_ref(), held.as_slice());
}

#[tokio::test]
async fn an_account_without_a_directory_has_no_key_to_store_under() {
    let fixture = Fixture::working();
    let owner = Owner::seeded();
    let bearer = fixture.bearer().await;
    let escrow = owner.root(1, 1, &owner.secret("one"), None);
    store(&fixture, &bearer, escrow, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn a_rotation_replaces_the_escrow_and_the_old_one_is_gone() {
    // The single-active-escrow rule, which is the whole point of a guided re-wrap: the lost
    // recovery secret has to stop working.
    let (fixture, owner, bearer) = owned().await;
    let (old, new) = (owner.secret("old"), owner.secret("new"));
    store(
        &fixture,
        &bearer,
        owner.root(1, 1, &old, None),
        StatusCode::OK,
    )
    .await;
    let second = owner.root(2, 2, &new, Some(&old));
    let body: Value = store(&fixture, &bearer, second.clone(), StatusCode::OK)
        .await
        .json();
    assert_eq!(
        body["replaced"], true,
        "a rotation and a first escrow are different events, and a client acts on which it was"
    );
    assert_eq!(body.get("effective_in"), None, "the old secret signed it");
    assert_eq!(
        logged(&fixture).await,
        [ActivityKind::EscrowReplaced],
        "the rotation is a credential change the owner's log records"
    );
    let fetched = fetch(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(fetched.bytes().as_ref(), second.as_slice());

    // And the old secret authorizes nothing more.
    let back = owner.root(3, 3, &old, Some(&old));
    store(&fixture, &bearer, back, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn a_new_secret_the_old_one_did_not_sign_waits_and_can_be_stopped() {
    let (fixture, owner, bearer) = owned().await;
    let (mine, thiefs) = (owner.secret("mine"), owner.secret("thief's"));
    let held = owner.root(1, 1, &mine, None);
    store(&fixture, &bearer, held.clone(), StatusCode::OK).await;

    // A stolen unlocked device: it has the identity key and a session, not the secret.
    let taken = owner.root(2, 9, &thiefs, None);
    let body: Value = store(&fixture, &bearer, taken, StatusCode::OK).await.json();
    assert_eq!(body["replaced"], false);
    assert_eq!(body["effective_in"], ESCROW_LOCK.as_secs());

    // Every device sees it coming, and recovery still opens with the owner's secret.
    let seen = status(&fixture, &bearer).await;
    assert_eq!(seen["current"]["generation"], 1);
    assert_eq!(seen["pending"]["generation"], 2);
    assert_eq!(seen["pending"]["signed_by"], "identity");
    assert_ne!(seen["pending"]["digest"], seen["current"]["digest"]);
    assert_eq!(seen["effective_in"], ESCROW_LOCK.as_secs());
    let fetched = fetch(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(fetched.bytes().as_ref(), held.as_slice());

    // The new secret cannot hurry itself, and the owner's stops it.
    let hurry = owner.root(2, 9, &thiefs, Some(&thiefs));
    store(&fixture, &bearer, hurry, StatusCode::FORBIDDEN).await;
    let stop = owner.root(2, 1, &mine, Some(&mine));
    store(&fixture, &bearer, stop.clone(), StatusCode::OK).await;
    assert_eq!(status(&fixture, &bearer).await.get("pending"), None);
    assert_eq!(
        logged(&fixture).await,
        [
            ActivityKind::EscrowReplaced,
            ActivityKind::EscrowChangeCancelled,
            ActivityKind::EscrowFetched,
            ActivityKind::EscrowChangeStarted,
        ]
    );
    fixture.clock.advance(ESCROW_LOCK);
    let bearer = fixture.bearer().await;
    let fetched = fetch(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(fetched.bytes().as_ref(), stop.as_slice());
}

/// The owner who lost the secret, and a thief nobody stopped: the change takes effect.
#[tokio::test]
async fn a_change_nobody_stops_takes_effect_after_the_wait() {
    let (fixture, owner, bearer) = owned().await;
    let (lost, new) = (owner.secret("lost"), owner.secret("new"));
    store(
        &fixture,
        &bearer,
        owner.root(1, 1, &lost, None),
        StatusCode::OK,
    )
    .await;
    let next = owner.root(2, 2, &new, None);
    store(&fixture, &bearer, next.clone(), StatusCode::OK).await;

    fixture.clock.advance(ESCROW_LOCK);
    let bearer = fixture.bearer().await;
    let fetched = fetch(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(fetched.bytes().as_ref(), next.as_slice());
    let seen = status(&fixture, &bearer).await;
    assert_eq!(seen["current"]["generation"], 2);
    assert_eq!(seen.get("effective_in"), None);
    // The new secret is now the one in force.
    let third = owner.root(3, 3, &new, Some(&new));
    store(&fixture, &bearer, third, StatusCode::OK).await;
}

/// Two devices that both read generation 1: the second store is refused and told where it is.
#[tokio::test]
async fn a_store_over_a_generation_that_moved_on_is_a_conflict() {
    let (fixture, owner, bearer) = owned().await;
    let secret = owner.secret("one");
    store(
        &fixture,
        &bearer,
        owner.root(1, 1, &secret, None),
        StatusCode::OK,
    )
    .await;
    let first = owner.root(2, 2, &secret, Some(&secret));
    let second = owner.root(2, 3, &secret, Some(&secret));
    store(&fixture, &bearer, first, StatusCode::OK).await;
    let problem: Value = store(&fixture, &bearer, second, StatusCode::CONFLICT)
        .await
        .json();
    assert_eq!(problem["code"], "error.escrow.generation_conflict");
    assert_eq!(problem["stored"], 2);
}

#[tokio::test]
async fn a_stale_session_cannot_overwrite_the_recovery_path() {
    let (fixture, owner, bearer) = owned().await;
    let secret = owner.secret("one");
    let held = owner.root(1, 1, &secret, None);
    let next = owner.root(2, 2, &secret, Some(&secret));
    store(&fixture, &bearer, held.clone(), StatusCode::OK).await;
    fixture.clock.advance(jiff::SignedDuration::from_mins(6));

    // Refused before the body is read, so a client can ask before it shows a person a secret.
    for body in [next.clone(), Vec::new()] {
        let refused: Value = store(&fixture, &bearer, body, StatusCode::FORBIDDEN)
            .await
            .json();
        assert_eq!(refused["code"], "error.auth.credential_stale");
    }
    let fetched = fetch(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(fetched.bytes().as_ref(), held.as_slice());

    // The album slots are written by every push and stay open.
    let album = owner.album(ALBUM_A, 1, wrapped(3, 64));
    store_album_keys(&fixture, &bearer, ALBUM_A, album, StatusCode::OK).await;

    // Proving the password again opens the gate on the same session.
    fixture
        .client
        .post("/v1/auth/reauthenticate")
        .header("authorization", &bearer)
        .json(&serde_json::json!({ "password": support::PASSWORD }))
        .send()
        .await
        .assert_status(StatusCode::OK);
    store(&fixture, &bearer, next, StatusCode::OK).await;
}

/// A client tells "you have no recovery backup" (a setup prompt) from "we could not read it" (a
/// retry) by the code.
#[tokio::test]
async fn an_outage_is_not_an_absence() {
    let (fixture, owner, bearer) = owned().await;
    let escrow = owner.root(1, 1, &owner.secret("one"), None);
    fixture.escrows.set_unavailable(true);
    let answers = [
        store(&fixture, &bearer, escrow, StatusCode::SERVICE_UNAVAILABLE).await,
        fetch(&fixture, &bearer, StatusCode::SERVICE_UNAVAILABLE).await,
        get(
            &fixture,
            &bearer,
            "/v1/auth/escrow/status",
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await,
    ];
    for answer in answers {
        let problem: Value = answer.json();
        assert_eq!(problem["code"], "error.escrow.unavailable");
    }
}

/// The durable adapter keeps microseconds. A route that echoed the clock's nanoseconds would tell
/// the client one `stored_at` and hold another.
#[tokio::test]
async fn the_stored_at_a_put_echoes_is_the_stored_at_the_store_holds() {
    let (fixture, owner, bearer) = owned().await;
    fixture
        .clock
        .advance(jiff::SignedDuration::from_nanos(123_456_789));
    let escrow = owner.root(1, 1, &owner.secret("one"), None);
    let body: Value = store(&fixture, &bearer, escrow, StatusCode::OK)
        .await
        .json();
    let echoed: jiff::Timestamp = body["stored_at"]
        .as_str()
        .and_then(|at| at.parse().ok())
        .expect("RFC 3339");
    assert_eq!(echoed.subsec_nanosecond() % 1_000, 0, "{echoed}");
    let held = status(&fixture, &bearer).await;
    assert_eq!(held["current"]["stored_at"], body["stored_at"]);
}

#[tokio::test]
async fn an_escrow_is_scoped_to_its_account() {
    let (fixture, owner, bearer) = owned().await;
    let theirs = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;
    let held = owner.root(1, 1, &owner.secret("one"), None);
    store(&fixture, &theirs, held.clone(), StatusCode::FORBIDDEN).await;
    store(&fixture, &bearer, held, StatusCode::OK).await;
    fetch(&fixture, &theirs, StatusCode::NOT_FOUND).await;
    for path in ["/v1/auth/escrow", "/v1/auth/escrow/status"] {
        fixture
            .client
            .get(path)
            .send()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }
}

// ===========================================================================================
// The album key escrows beside it (#741)
// ===========================================================================================

/// Where the album key escrows are listed, and under which each album's is stored.
const ALBUM_KEYS: &str = "/v1/auth/escrow/albums";

/// A canonical album id.
const ALBUM_B: &str = "0198f3c2-9c4a-7b3d-8f21-4d7c9a1b2e35";

/// A canonical album id ordering before [`ALBUM_B`].
const ALBUM_A: &str = "0198f3c2-0000-7000-8000-000000000001";

/// Store `escrow` in `album`'s slot and assert the status.
async fn store_album_keys(
    fixture: &Fixture,
    bearer: &str,
    album: &str,
    escrow: Vec<u8>,
    expect: StatusCode,
) -> TestResponse {
    put(
        fixture,
        bearer,
        &format!("{ALBUM_KEYS}/{album}"),
        escrow,
        expect,
    )
    .await
}

/// The caller's album key escrows as `(album_id, blob)`, in the order served.
async fn list_album_keys(fixture: &Fixture, bearer: &str) -> Vec<(String, Vec<u8>)> {
    use base64::Engine as _;
    let response = fixture
        .client
        .get(ALBUM_KEYS)
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await;
    response.assert_status(StatusCode::OK);
    let body: Value = response.json();
    body["albums"]
        .as_array()
        .expect("a listing")
        .iter()
        .map(|entry| {
            assert!(entry["stored_at"].as_str().is_some(), "{entry}");
            (
                entry["album_id"].as_str().expect("an album id").to_owned(),
                base64::engine::general_purpose::STANDARD
                    .decode(entry["blob"].as_str().expect("a blob"))
                    .expect("standard base64"),
            )
        })
        .collect()
}

#[tokio::test]
async fn album_key_escrows_list_byte_for_byte_one_per_album_in_album_order() {
    // A recovered device opens each blob under the master key it recovered, so each comes back
    // exactly as stored; a second store for one album replaces only that album's.
    let (fixture, owner, bearer) = owned().await;
    assert!(
        list_album_keys(&fixture, &bearer).await.is_empty(),
        "no album escrowed is an empty listing, not a 404"
    );
    let first = owner.album(ALBUM_B, 1, wrapped(0xC1, 200));
    let body: Value = store_album_keys(&fixture, &bearer, ALBUM_B, first, StatusCode::OK)
        .await
        .json();
    assert_eq!(body["album_id"], ALBUM_B);
    assert_eq!(body["replaced"], false);
    let rotated = owner.album(ALBUM_B, 2, wrapped(0xC2, 260));
    let body: Value = store_album_keys(&fixture, &bearer, ALBUM_B, rotated.clone(), StatusCode::OK)
        .await
        .json();
    assert_eq!(body["replaced"], true, "one slot per album");
    let other = owner.album(ALBUM_A, 1, wrapped(0xC3, 64));
    store_album_keys(&fixture, &bearer, ALBUM_A, other.clone(), StatusCode::OK).await;
    assert_eq!(
        list_album_keys(&fixture, &bearer).await,
        vec![(ALBUM_A.to_owned(), other), (ALBUM_B.to_owned(), rotated)]
    );
    fetch(&fixture, &bearer, StatusCode::NOT_FOUND).await;
}

/// A stolen session, a revoked device, a slot meant for another album and a writer that lost the
/// race each change nothing.
#[tokio::test]
async fn album_keys_take_only_a_current_devices_next_generation() {
    let (fixture, owner, bearer) = owned().await;
    let held = owner.album(ALBUM_A, 1, wrapped(1, 64));
    store_album_keys(&fixture, &bearer, ALBUM_A, held.clone(), StatusCode::OK).await;

    let refused = [
        Owner::seeded().album(ALBUM_A, 2, wrapped(9, 64)),
        owner.album(ALBUM_B, 2, wrapped(9, 64)),
    ];
    for escrow in refused {
        let response =
            store_album_keys(&fixture, &bearer, ALBUM_A, escrow, StatusCode::FORBIDDEN).await;
        let problem: Value = response.json();
        assert_eq!(problem["code"], "error.escrow.proof_invalid");
    }
    let late = owner.album(ALBUM_A, 1, wrapped(2, 64));
    let problem: Value = store_album_keys(&fixture, &bearer, ALBUM_A, late, StatusCode::CONFLICT)
        .await
        .json();
    assert_eq!(problem["code"], "error.escrow.generation_conflict");
    assert_eq!(problem["stored"], 1);

    owner.publish(&fixture, 2, true).await;
    let revoked = owner.album(ALBUM_A, 2, wrapped(3, 64));
    store_album_keys(&fixture, &bearer, ALBUM_A, revoked, StatusCode::FORBIDDEN).await;
    assert_eq!(
        list_album_keys(&fixture, &bearer).await,
        vec![(ALBUM_A.to_owned(), held)]
    );
}

#[tokio::test]
async fn album_key_escrows_are_scoped_to_their_account_and_refused_with_codes() {
    let (fixture, owner, mine) = owned().await;
    let theirs = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;
    let held = owner.album(ALBUM_A, 1, wrapped(0xD1, 128));
    store_album_keys(&fixture, &mine, ALBUM_A, held.clone(), StatusCode::OK).await;
    assert!(list_album_keys(&fixture, &theirs).await.is_empty());

    // Past the escrow's ceiling is still an album's keys; past their own is refused.
    let large = owner.album(
        ALBUM_B,
        1,
        wrapped(0xD2, capsule_server::escrow::MAX_ESCROW_BYTES + 1),
    );
    store_album_keys(&fixture, &mine, ALBUM_B, large.clone(), StatusCode::OK).await;
    let huge = wrapped(0xD3, capsule_server::escrow::MAX_ALBUM_KEY_ESCROW_BYTES + 1);
    for body in [huge, Vec::new(), wrapped(4, 64)] {
        let problem: Value =
            store_album_keys(&fixture, &mine, ALBUM_A, body, StatusCode::BAD_REQUEST)
                .await
                .json();
        assert_eq!(problem["code"], "error.escrow.malformed");
    }
    for album in ["not-an-album", "0198F3C2-0000-7000-8000-000000000001"] {
        let problem: Value = store_album_keys(
            &fixture,
            &mine,
            album,
            held.clone(),
            StatusCode::BAD_REQUEST,
        )
        .await
        .json();
        assert_eq!(problem["code"], "error.album.invalid_id", "{album}");
    }
    assert_eq!(
        list_album_keys(&fixture, &mine).await,
        vec![
            (ALBUM_A.to_owned(), held.clone()),
            (ALBUM_B.to_owned(), large)
        ],
        "a refusal is not a deletion"
    );

    fixture.escrows.set_unavailable(true);
    let response = store_album_keys(
        &fixture,
        &mine,
        ALBUM_A,
        held,
        StatusCode::SERVICE_UNAVAILABLE,
    );
    let problem: Value = response.await.json();
    assert_eq!(problem["code"], "error.escrow.unavailable");
}

#[tokio::test]
async fn recovery_fetches_are_budgeted_per_account() {
    let (fixture, owner, bearer) = owned().await;
    let secret = owner.secret("one");
    store(
        &fixture,
        &bearer,
        owner.root(1, 1, &secret, None),
        StatusCode::OK,
    )
    .await;
    for _ in 0..budgets::RECOVERY_FETCH.limit {
        fetch(&fixture, &bearer, StatusCode::OK).await;
    }
    let refused: Value = fetch(&fixture, &bearer, StatusCode::TOO_MANY_REQUESTS)
        .await
        .json();
    assert_eq!(refused["code"], "error.auth.rate_limited");

    // Another account is not refused, the status is not budgeted, and a new recovery blob can
    // still be stored.
    let other = fixture.other_bearer("somebody-else").await;
    fetch(&fixture, &other, StatusCode::NOT_FOUND).await;
    status(&fixture, &bearer).await;
    let next = owner.root(2, 2, &secret, Some(&secret));
    store(&fixture, &bearer, next, StatusCode::OK).await;
}

/// The server lost its escrows and kept the directory. A copy of the last root comes back at the
/// generation it had, an older one that came back first gives way to it and never the reverse, and
/// the album slots go on above what they held, so that nothing signed before the loss is next.
#[tokio::test]
async fn a_lost_escrow_and_its_albums_come_back_at_their_generations() {
    let (fixture, owner, bearer) = owned().await;
    let (first, now) = (owner.secret("first"), owner.secret("now"));
    let older = owner.root(3, 1, &now, Some(&first));
    let copy = owner.root(4, 2, &now, Some(&now));
    // No directory names the key yet: a copy is no better than anybody's blob.
    store(&fixture, &bearer, copy.clone(), StatusCode::FORBIDDEN).await;
    owner.publish_naming(&fixture, 2, false, Some(&now)).await;

    let body: Value = store(&fixture, &bearer, older.clone(), StatusCode::OK)
        .await
        .json();
    assert_eq!(body["generation"], 3);
    assert_eq!(body.get("effective_in"), None);
    store(&fixture, &bearer, copy.clone(), StatusCode::OK).await;
    for behind in [older, copy.clone()] {
        let problem: Value = store(&fixture, &bearer, behind, StatusCode::CONFLICT)
            .await
            .json();
        assert_eq!(problem["stored"], 4);
    }
    let fetched = fetch(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(fetched.bytes().as_ref(), copy.as_slice());
    let next = owner.root(5, 3, &now, Some(&now));
    store(&fixture, &bearer, next, StatusCode::OK).await;

    let restored = owner.album(ALBUM_A, 6, wrapped(3, 64));
    store_album_keys(&fixture, &bearer, ALBUM_A, restored, StatusCode::OK).await;
    for generation in [1, 5, 6, 8] {
        let replayed = owner.album(ALBUM_A, generation, wrapped(4, 64));
        let status = StatusCode::CONFLICT;
        store_album_keys(&fixture, &bearer, ALBUM_A, replayed, status).await;
    }
    let next = owner.album(ALBUM_A, 7, wrapped(5, 64));
    store_album_keys(&fixture, &bearer, ALBUM_A, next, StatusCode::OK).await;
}

/// The server lost its escrows after the recovery secret was replaced. Somebody with a fresh session
/// and a saved copy of the first escrow, and no key, stores nothing. The owner's copy then comes back
/// at once.
#[tokio::test]
async fn an_old_escrow_does_not_fill_a_slot_the_server_lost() {
    let (fixture, owner, bearer) = owned().await;
    let (first, now) = (owner.secret("first"), owner.secret("now"));
    owner.publish_naming(&fixture, 2, false, Some(&now)).await;
    let saved = owner.root(1, 1, &first, None);
    let refused: Value = store(&fixture, &bearer, saved, StatusCode::FORBIDDEN)
        .await
        .json();
    assert_eq!(refused["code"], "error.escrow.proof_invalid");
    fetch(&fixture, &bearer, StatusCode::NOT_FOUND).await;

    let copy = owner.root(2, 2, &now, Some(&first));
    let body: Value = store(&fixture, &bearer, copy.clone(), StatusCode::OK)
        .await
        .json();
    assert_eq!(body.get("effective_in"), None);
    let fetched = fetch(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(fetched.bytes().as_ref(), copy.as_slice());
}

/// The server lost the account altogether: its owner registers again, publishes the directory it
/// had, and restores the escrow from a copy.
#[tokio::test]
async fn a_server_that_lost_the_account_takes_its_directory_and_then_its_escrow() {
    use base64::Engine as _;

    let fixture = Fixture::working();
    let owner = Owner::seeded();
    let bearer = fixture.bearer().await;
    let secret = owner.secret("kept");
    let copy = owner.root(8, 2, &secret, Some(&secret));
    store(&fixture, &bearer, copy.clone(), StatusCode::FORBIDDEN).await;
    let key =
        base64::engine::general_purpose::STANDARD.encode(owner.identity.verifying_key().to_bytes());
    fixture
        .client
        .post("/v1/auth/devices/directory")
        .header("authorization", &bearer)
        .header("x-capsule-identity-key", &key)
        .body(
            "application/cbor",
            owner.directory(12, false, Some(&secret), Vec::new()),
        )
        .send()
        .await
        .assert_status(StatusCode::OK);
    store(&fixture, &bearer, copy.clone(), StatusCode::OK).await;
    let fetched = fetch(&fixture, &bearer, StatusCode::OK).await;
    assert_eq!(fetched.bytes().as_ref(), copy.as_slice());
}
