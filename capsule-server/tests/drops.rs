//! Guest drops, end to end.
//!
//! Three cases carry the acceptance. `a_guest_drop_lands_in_the_owners_inbox_and_never_in_an_album`
//! is invariant 30's absence clause: nothing a guest sends can put bytes into an album.
//! `a_links_caps_are_spent_once_per_drop_and_refunded_when_one_is_refused` is invariant 26 —
//! the caps are the whole authorization model on a path with no credential.
//! `an_adoption_that_is_refused_returns_the_drop_to_the_inbox` is invariant 32's honest half: a
//! failed promotion must lose nothing and duplicate nothing.

mod support;

use std::net::SocketAddr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::receipts::{
    BlobRole as ReceiptRole, CustodyReceipt, ReceiptExpectations, verify_receipt,
};
use capsule_core::drop::{DROP_KEM_CT_LEN, PassphraseProof, UploadLinkId};
use capsule_server::blob::{BlobStore, ContentAddress};
use capsule_server::index::{AssetIndex, BlobRecord, PendingAsset, Reservation};
use capsule_server::quota::{QuotaLimits, QuotaStore};
use capsule_server::store::{AssetId, BlobRole, Clock, OwnerId};
use jiff::{SignedDuration, Timestamp};
use kynos::http::StatusCode;
use serde_json::{Value, json};
use support::{Fixture, PROTOCOL_VERSION, album, checksum, owner, payload, user};

/// A well-formed opaque id with letters in it.
fn opaque(tag: u8) -> String {
    format!(
        "{:032x}",
        u128::from(tag) | 0xabcd_ef01_2345_6789_abcd_ef01_2345_0000
    )
}

/// Provision a link, asserting the status.
async fn provision(fixture: &Fixture, bearer: &str, body: &Value, expect: StatusCode) -> Value {
    fixture
        .client
        .post("/v1/drops/links")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .json(body)
        .send()
        .await
        .assert_status(expect)
        .json()
}

/// A plain link with the given caps.
fn link_body(id: &str, caps: Value) -> Value {
    let mut body = support::drop_link_request(id);
    for (key, value) in caps.as_object().expect("caps is an object") {
        body[key] = value.clone();
    }
    body
}

/// Open a drop session through a link.
async fn create_drop(fixture: &Fixture, id: &str, bytes: &[u8], expect: StatusCode) -> Value {
    create_drop_with(fixture, id, bytes, None, expect).await
}

/// The same, presenting a passphrase proof.
async fn create_drop_with(
    fixture: &Fixture,
    id: &str,
    bytes: &[u8],
    proof: Option<Value>,
    expect: StatusCode,
) -> Value {
    let mut body = support::drop_request(bytes.len() as u64, &checksum(bytes));
    if let Some(proof) = proof {
        body["passphrase_proof"] = proof;
    }
    fixture
        .client
        .post(&format!("/d/{id}"))
        .header("accept", "application/json")
        .json(&body)
        .send()
        .await
        .assert_status(expect)
        .json()
}

/// The Argon2id verifier the suite's passphrase-gated links are provisioned with.
///
/// The server never derives it, so the suite does not run Argon2id: what is under test is
/// *possession of the derived value*, and a real KDF here would test `argon2`.
const VERIFIER: [u8; 32] = [0xA5; 32];

/// The `passphrase_verifier` of a request that provisions such a link.
fn gate() -> String {
    BASE64.encode(VERIFIER)
}

/// A proof as a request carries it.
fn wire(proof: &PassphraseProof) -> Value {
    json!({
        "sent_at": proof.sent_at,
        "nonce": BASE64.encode(proof.nonce),
        "mac": BASE64.encode(proof.mac),
    })
}

/// A fresh proof for `id`, made at `offset` from the server's clock by a holder of `verifier`.
fn proof(fixture: &Fixture, verifier: &[u8; 32], id: &str, offset: SignedDuration) -> Value {
    let link = UploadLinkId::from_hex(id).expect("an opaque id");
    let sent_at = u64::try_from((fixture.clock.now() + offset).as_second()).expect("after 1970");
    wire(&PassphraseProof::new(verifier, &link.0, sent_at))
}

/// The proof an honest guest sends now.
fn prove(fixture: &Fixture, id: &str) -> Value {
    proof(fixture, &VERIFIER, id, SignedDuration::ZERO)
}

/// Send the whole blob as one chunk.
async fn send(fixture: &Fixture, id: &str, upload_id: &str, bytes: &[u8], expect: StatusCode) {
    fixture
        .client
        .patch(&format!("/d/{id}/{upload_id}"))
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(bytes))
        .body("application/octet-stream", bytes.to_vec())
        .send()
        .await
        .assert_status(expect);
}

/// The owner's inbox.
async fn inbox(fixture: &Fixture, bearer: &str) -> Value {
    fixture
        .client
        .get("/v1/drops")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json()
}

/// Provision a link and deposit one drop through it.
async fn deposit(fixture: &Fixture, bearer: &str, tag: u8, bytes: &[u8]) -> String {
    let id = opaque(tag);
    provision(
        fixture,
        bearer,
        &link_body(&id, json!({})),
        StatusCode::CREATED,
    )
    .await;
    let opened = create_drop(fixture, &id, bytes, StatusCode::CREATED).await;
    let upload_id = opened["upload_id"]
        .as_str()
        .expect("a session id")
        .to_owned();
    send(fixture, &id, &upload_id, bytes, StatusCode::NO_CONTENT).await;
    id
}

#[tokio::test]
async fn a_guest_drop_lands_in_the_owners_inbox_and_never_in_an_album() {
    // Invariant 30's absence clause. A guest has no account, no keys and no membership, so
    // nothing they send can put bytes into an album — adoption is the *owner's* signed create,
    // and until it happens the drop is only an inbox row.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'g', 4096);
    let id = deposit(&fixture, &bearer, 1, &bytes).await;

    let body = inbox(&fixture, &bearer).await;
    let drops = body["drops"].as_array().expect("drops");
    assert_eq!(drops.len(), 1);
    assert_eq!(drops[0]["ciphertext_hash"], checksum(&bytes));
    assert_eq!(drops[0]["size"], bytes.len());
    assert_eq!(drops[0]["opaque_id"], id);
    assert_eq!(
        drops[0]["kem_ct"],
        BASE64.encode([9_u8; DROP_KEM_CT_LEN]),
        "the encapsulated key survives from the declaration to the inbox; without it the owner \
         holds bytes they can never decrypt"
    );
    let declared = support::drop_request(bytes.len() as u64, &checksum(&bytes));
    for field in [
        "content_type",
        "plaintext_size",
        "chunk_size",
        "nonce_prefix",
    ] {
        assert_eq!(
            drops[0][field], declared[field],
            "{field} is bound into the key wrap, so the owner needs it as it was declared"
        );
    }
    assert_eq!(drops[0]["adopting"], false);

    // The bytes are committed and content-addressed, and the asset index knows nothing.
    let address = ContentAddress::parse(&checksum(&bytes)).expect("an address");
    assert!(fixture.blobs.stat(&address).await.expect("stat").is_some());
    assert_eq!(
        fixture
            .client
            .get("/v1/sync")
            .header("authorization", &bearer)
            .header("accept", "application/json")
            .send()
            .await
            .assert_status(StatusCode::OK)
            .json::<Value>()["entries"]
            .as_array()
            .expect("entries")
            .len(),
        0,
        "a drop is not an asset until its owner signs for it"
    );
}

/// Provision a link and open one drop session through it, returning the link and the session.
async fn open_drop(fixture: &Fixture, bearer: &str, tag: u8, bytes: &[u8]) -> (String, String) {
    let id = opaque(tag);
    provision(
        fixture,
        bearer,
        &link_body(&id, json!({})),
        StatusCode::CREATED,
    )
    .await;
    let opened = create_drop(fixture, &id, bytes, StatusCode::CREATED).await;
    let upload_id = opened["upload_id"]
        .as_str()
        .expect("a session id")
        .to_owned();
    (id, upload_id)
}

/// Send one chunk at `offset`, returning the response unasserted.
async fn chunk_at(
    fixture: &Fixture,
    id: &str,
    upload_id: &str,
    offset: u64,
    bytes: &[u8],
) -> kynos::test::TestResponse {
    fixture
        .client
        .patch(&format!("/d/{id}/{upload_id}"))
        .header("x-capsule-offset", &offset.to_string())
        .header("x-capsule-checksum", &checksum(bytes))
        .body("application/octet-stream", bytes.to_vec())
        .send()
        .await
}

/// The refusal carries `code` and its wait in seconds, as `retry_after` and as the `Retry-After`
/// the guest's browser waits out.
fn assert_waits(response: &kynos::test::TestResponse, expected: &str) {
    let body = response.json::<Value>();
    assert_eq!(body["code"], expected);
    let member = body["retry_after"].as_u64().expect("a wait names itself");
    let header = response
        .header("retry-after")
        .expect("and repeats it on Retry-After")
        .parse::<u64>()
        .expect("in delta-seconds");
    assert!(header > 0, "a wait is never zero seconds from now");
    assert_eq!(header, member, "the header and the member name one wait");
}

/// A full disk under a guest's chunk is the album path's `507`, under the drop surface's own
/// code and with a wait. Nothing of the refused chunk was kept, so the same chunk at the same
/// offset lands.
#[tokio::test]
async fn a_full_disk_under_a_guest_chunk_is_a_507_and_the_retry_lands() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'f', 4096);
    let (id, upload_id) = open_drop(&fixture, &bearer, 40, &bytes).await;
    let upload_id = upload_id.as_str();

    fixture.blobs.fill_disk_on_next_append();
    let full = chunk_at(&fixture, &id, upload_id, 0, &bytes).await;
    full.assert_status(StatusCode::INSUFFICIENT_STORAGE);
    assert_waits(&full, "error.drop.storage_full");
    assert_eq!(
        fixture.blobs.staged_len_for_test(upload_id).await,
        Some(0),
        "nothing of the refused chunk was kept"
    );
    assert!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .is_empty(),
        "a refused chunk deposits nothing"
    );

    send(&fixture, &id, upload_id, &bytes, StatusCode::NO_CONTENT).await;
    assert_eq!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .len(),
        1,
        "the retry at the same offset completes the drop"
    );
}

/// A guest's range past the declared size ends the session, as an album upload's does, and the link
/// gets its caps back.
#[tokio::test]
async fn a_guest_range_past_the_declared_size_fails_the_session() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'f', 4096);
    let (id, upload_id) = open_drop(&fixture, &bearer, 47, &bytes).await;

    chunk_at(&fixture, &id, &upload_id, 0, &payload(b'f', 8192))
        .await
        .assert_status(StatusCode::CONFLICT);
    let record = fixture
        .uploads
        .read_for_test(&upload_id)
        .await
        .expect("the session is retained");
    assert_eq!(record.status.as_str(), "failed_processing");
    assert_eq!(
        record.failure_code.as_deref(),
        Some("error.upload.size_exceeded")
    );
    assert_eq!(
        fixture.blobs.staged_len_for_test(&upload_id).await,
        None,
        "its bytes are dropped"
    );
}

/// A disk that fills after the guest's last chunk landed fails the deposit with the code the probe
/// reports, files nothing, and gives the link and its owner back what the drop held.
#[tokio::test]
async fn a_full_disk_at_the_deposit_commit_is_reported_and_gives_the_link_back() {
    let fixture = Fixture::with_quota(one_drop());
    let bearer = fixture.bearer().await;
    let bytes = payload(b'f', 8192);
    let (id, upload_id) = open_drop(&fixture, &bearer, 48, &bytes).await;

    fixture.blobs.fill_disk_on_next_commit();
    send(&fixture, &id, &upload_id, &bytes, StatusCode::NO_CONTENT).await;
    assert_eq!(
        terminal_status(&fixture, &upload_id).await,
        "failed_processing"
    );
    let status = probed(&fixture, &id, &upload_id).await;
    assert_eq!(status["error_code"], "error.drop.storage_full");
    assert_eq!(fixture.blobs.blob_for_test(&checksum(&bytes)).await, None);
    assert_eq!(fixture.blobs.staged_len_for_test(&upload_id).await, None);
    assert_eq!(link_totals(&fixture, &id).await, (0, 0));
    assert_eq!(charged(&fixture).await, 0);
    assert!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .is_empty()
    );
}

/// Below the free-space reserve a guest's drop is refused before its link's caps are spent, and
/// is told to wait.
#[tokio::test]
async fn a_drop_below_the_free_space_reserve_is_a_507_and_costs_the_link_nothing() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'r', 4096);
    let id = opaque(41);
    // One drop is all the link has, so a refusal that spent it would show.
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({ "single_use": true })),
        StatusCode::CREATED,
    )
    .await;

    fixture.blobs.set_below_reserve(true);
    let refused = create_drop(&fixture, &id, &bytes, StatusCode::INSUFFICIENT_STORAGE).await;
    assert_eq!(refused["code"], "error.drop.storage_full");
    assert!(refused["retry_after"].as_u64().is_some());

    fixture.blobs.set_below_reserve(false);
    create_drop(&fixture, &id, &bytes, StatusCode::CREATED).await;
}

/// A store that cannot answer under a guest's chunk is a `503` with a wait, not a `500`: the
/// guest's browser can tell an outage it should wait out from a server that is broken.
#[tokio::test]
async fn an_outage_under_a_guest_chunk_is_a_503_and_the_retry_lands() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'o', 4096);
    let (id, upload_id) = open_drop(&fixture, &bearer, 41, &bytes).await;

    fixture.dropstore.set_unavailable(true);
    let down = chunk_at(&fixture, &id, &upload_id, 0, &bytes).await;
    down.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    assert_waits(&down, "error.drop.chunk_unavailable");
    fixture.dropstore.set_unavailable(false);

    fixture.uploads.set_unavailable(true);
    let down = chunk_at(&fixture, &id, &upload_id, 0, &bytes).await;
    down.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    assert_waits(&down, "error.drop.chunk_unavailable");
    fixture.uploads.set_unavailable(false);

    send(&fixture, &id, &upload_id, &bytes, StatusCode::NO_CONTENT).await;
    assert_eq!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .len(),
        1,
        "the same chunk at the same offset completes the drop once the store is back"
    );
}

/// A stage shorter than the session's counter stays a `500` with no wait: bytes the server
/// acknowledged are gone, and no resend of the next chunk can bring them back.
#[tokio::test]
async fn a_stage_that_lost_acknowledged_bytes_is_a_500_without_a_wait() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let first = payload(b'p', 4096);
    let rest = payload(b'q', 4096);
    let both: Vec<u8> = first.iter().chain(rest.iter()).copied().collect();
    let (id, upload_id) = open_drop(&fixture, &bearer, 42, &both).await;

    fixture.blobs.swallow_next_append();
    chunk_at(&fixture, &id, &upload_id, 0, &first)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let broken = chunk_at(&fixture, &id, &upload_id, 4096, &rest).await;
    broken.assert_status(StatusCode::INTERNAL_SERVER_ERROR);
    let body = broken.json::<Value>();
    assert_eq!(body["code"], "error.drop.unavailable");
    assert!(
        body.get("retry_after").is_none() && broken.header("retry-after").is_none(),
        "a failure a retry cannot repair is never told to wait"
    );
}

#[tokio::test]
async fn a_drop_that_names_an_album_is_refused_rather_than_ignored() {
    // The other half of invariant 30. A field the server quietly dropped would let a guest
    // believe they had written into an album.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(1);
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({})),
        StatusCode::CREATED,
    )
    .await;
    let bytes = payload(b'g', 1024);

    let mut body = support::drop_request(bytes.len() as u64, &checksum(&bytes));
    body["album_id"] = json!(album().as_str());
    fixture
        .client
        .post(&format!("/d/{id}"))
        .json(&body)
        .send()
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
}

/// Invariant 30, for each field a server that can open none of them can still check. A drop that
/// passed with one wrong would be one its owner cannot open or adopt.
#[tokio::test]
async fn a_declaration_that_cannot_be_a_sealed_drop_is_refused_and_spends_no_cap() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(1);
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({ "max_file_count": 1 })),
        StatusCode::CREATED,
    )
    .await;
    let bytes = payload(b'g', 1024);
    let short_kem_ct = BASE64.encode([9_u8; DROP_KEM_CT_LEN - 1]);
    let faults = [
        ("size", json!(0)),
        ("size", json!(1025)),
        ("plaintext_size", json!(1024)),
        ("plaintext_size", json!(u64::MAX)),
        ("chunk_size", json!(1024)),
        ("nonce_prefix", json!(BASE64.encode([7_u8; 6]))),
        ("ciphertext_hash", json!("not-a-hash")),
        ("kem_ct", json!(short_kem_ct)),
        ("kem_ct", json!("!!")),
        ("content_type", json!(" ")),
    ];
    for (field, value) in faults {
        let mut body = support::drop_request(bytes.len() as u64, &checksum(&bytes));
        body[field] = value;
        let problem: Value = fixture
            .client
            .post(&format!("/d/{id}"))
            .header("accept", "application/json")
            .json(&body)
            .send()
            .await
            .assert_status(StatusCode::BAD_REQUEST)
            .json();
        assert_eq!(problem["code"], "error.drop.malformed", "{field}");
    }
    create_drop(&fixture, &id, &bytes, StatusCode::CREATED).await;
}

#[tokio::test]
async fn a_links_caps_are_spent_once_per_drop_and_refunded_when_one_is_refused() {
    // Invariant 26. The caps are the whole authorization model on a path with no credential, so
    // a refused drop that still spent a slot would let anyone burn a link down without
    // depositing anything.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(1);
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({ "max_file_count": 1 })),
        StatusCode::CREATED,
    )
    .await;

    // A refusal that happens *after* the charge — the quota — must refund.
    let fixture_full = Fixture::with_quota(capsule_server::quota::QuotaLimits::new(
        100,
        200,
        SignedDuration::from_hours(24),
    ));
    let full_bearer = fixture_full.bearer().await;
    let full_id = opaque(2);
    provision(
        &fixture_full,
        &full_bearer,
        &link_body(&full_id, json!({ "max_file_count": 1 })),
        StatusCode::CREATED,
    )
    .await;
    let big = payload(b'g', 4096);
    let problem = create_drop(&fixture_full, &full_id, &big, StatusCode::FORBIDDEN).await;
    assert_eq!(problem["code"], "error.quota.exceeded");

    // The link's one slot is still there, which is what the refund buys.
    let small = payload(b'g', 100);
    create_drop(&fixture_full, &full_id, &small, StatusCode::CREATED).await;

    // And on the ordinary link, the second drop is refused for the cap rather than vanishing.
    let bytes = payload(b'g', 512);
    create_drop(&fixture, &id, &bytes, StatusCode::CREATED).await;
    let problem = create_drop(&fixture, &id, &payload(b'h', 512), StatusCode::CONFLICT).await;
    assert_eq!(
        problem["code"], "error.drop.cap_exhausted",
        "a full link is a 409, not the indistinguishable 404: the guest was handed a real link \
         and needs to ask for a new one"
    );
}

#[tokio::test]
async fn a_held_opaque_id_cannot_be_reprovisioned_and_the_refusal_is_one_answer() {
    // #553: every guest a link reaches knows its opaque id. Were a re-provision a replace, any
    // account could take the link over, and the guests' deposits with it, and the owner
    // could reset a spent link's totals.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let stranger = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;
    let id = opaque(3);
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({ "max_file_count": 1 })),
        StatusCode::CREATED,
    )
    .await;
    create_drop(&fixture, &id, &payload(b'g', 512), StatusCode::CREATED).await;

    let takeover = link_body(&id, json!({}));
    let from_stranger = support::without_request_id(
        provision(&fixture, &stranger, &takeover, StatusCode::BAD_REQUEST).await,
    );
    let from_owner = support::without_request_id(
        provision(&fixture, &bearer, &takeover, StatusCode::BAD_REQUEST).await,
    );
    assert_eq!(
        from_stranger, from_owner,
        "the refusal must not say whose the id is"
    );
    assert_eq!(from_stranger["code"], "error.drop.malformed");

    let problem = create_drop(&fixture, &id, &payload(b'h', 512), StatusCode::CONFLICT).await;
    assert_eq!(
        problem["code"], "error.drop.cap_exhausted",
        "a refused re-provision must leave the spent cap spent"
    );
}

#[tokio::test]
async fn an_oversized_file_is_told_so_rather_than_told_the_link_is_full() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(1);
    provision(
        &fixture,
        &bearer,
        &link_body(
            &id,
            json!({ "max_file_size": 100, "max_total_bytes": 1_000_000 }),
        ),
        StatusCode::CREATED,
    )
    .await;

    let problem = create_drop(
        &fixture,
        &id,
        &payload(b'g', 101),
        StatusCode::PAYLOAD_TOO_LARGE,
    )
    .await;
    assert_eq!(problem["code"], "error.drop.file_too_large");
    assert_eq!(problem["limit"], 100);
}

#[tokio::test]
async fn an_unknown_expired_revoked_or_spent_link_is_one_answer() {
    // The guest path carries no credential, so anything that distinguished these would be an
    // enumeration oracle exactly as on the share path.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'g', 128);

    let expired = opaque(2);
    provision(
        &fixture,
        &bearer,
        &link_body(&expired, json!({ "expires_in": 1 })),
        StatusCode::CREATED,
    )
    .await;

    let revoked = opaque(3);
    provision(
        &fixture,
        &bearer,
        &link_body(&revoked, json!({})),
        StatusCode::CREATED,
    )
    .await;
    fixture
        .client
        .delete(&format!("/v1/drops/links/{revoked}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let spent = opaque(4);
    provision(
        &fixture,
        &bearer,
        &link_body(&spent, json!({ "single_use": true })),
        StatusCode::CREATED,
    )
    .await;
    create_drop(&fixture, &spent, &bytes, StatusCode::CREATED).await;

    // The same three behind a passphrase. No proof is presented, which must not matter: a dead
    // link that asked for one would say it once lived (#1639).
    let gated = |id: &str, caps: Value| {
        let mut body = link_body(id, caps);
        body["passphrase_verifier"] = json!(gate());
        body
    };
    let gated_expired = opaque(5);
    provision(
        &fixture,
        &bearer,
        &gated(&gated_expired, json!({ "expires_in": 1 })),
        StatusCode::CREATED,
    )
    .await;
    let gated_revoked = opaque(6);
    provision(
        &fixture,
        &bearer,
        &gated(&gated_revoked, json!({})),
        StatusCode::CREATED,
    )
    .await;
    fixture
        .client
        .delete(&format!("/v1/drops/links/{gated_revoked}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let gated_spent = opaque(7);
    provision(
        &fixture,
        &bearer,
        &gated(&gated_spent, json!({ "single_use": true })),
        StatusCode::CREATED,
    )
    .await;
    create_drop_with(
        &fixture,
        &gated_spent,
        &bytes,
        Some(prove(&fixture, &gated_spent)),
        StatusCode::CREATED,
    )
    .await;

    fixture.clock.advance(SignedDuration::from_hours(1));

    let mut bodies = Vec::new();
    for id in [
        opaque(9),
        expired,
        revoked,
        spent,
        gated_expired,
        gated_revoked,
        gated_spent,
        "not-an-opaque-id".to_owned(),
    ] {
        bodies.push(support::without_request_id(
            create_drop(&fixture, &id, &bytes, StatusCode::NOT_FOUND).await,
        ));
    }
    for body in &bodies[1..] {
        assert_eq!(body, &bodies[0], "these must be byte-identical: {body}");
    }
}

/// The sealed private half comes back to the account that provisioned it, byte for byte, and to
/// nobody else: not to another account, not to a caller with no session, and not to the guest the
/// link was given to (#1473).
#[tokio::test]
async fn a_links_sealed_key_is_served_to_its_owner_only() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(8);
    let body = link_body(
        &id,
        json!({ "passphrase_verifier": gate(), "max_file_count": 3 }),
    );
    provision(&fixture, &bearer, &body, StatusCode::CREATED).await;
    let bytes = payload(b'g', 512);
    let created = create_drop_with(
        &fixture,
        &id,
        &bytes,
        Some(prove(&fixture, &id)),
        StatusCode::CREATED,
    )
    .await;
    let sealed = body["sealed_drop_key"].as_str().expect("a sealed key");
    assert!(!created.to_string().contains(sealed));

    let list = |bearer: Option<String>| {
        let mut request = fixture.client.get("/v1/drops/links");
        if let Some(bearer) = bearer {
            request = request.header("authorization", &bearer);
        }
        request.header("accept", "application/json").send()
    };
    let listed: Value = list(Some(bearer.clone()))
        .await
        .assert_status(StatusCode::OK)
        .json();
    let links = listed["links"].as_array().expect("links");
    assert_eq!(links.len(), 1);
    assert_eq!(links[0]["opaque_id"], id);
    assert_eq!(links[0]["sealed_drop_key"], sealed);
    assert_eq!(links[0]["has_passphrase"], true);
    assert_eq!(links[0]["max_file_count"], 3);
    assert_eq!(links[0]["used_files"], 1);
    assert!(
        !listed.to_string().contains(&gate()),
        "whoever holds the verifier passes the gate, and no client needs it back"
    );

    list(None).await.assert_status(StatusCode::UNAUTHORIZED);
    let other: Value = list(Some(
        fixture
            .other_bearer("01937b7c-0000-7000-8000-0000000000ee")
            .await,
    ))
    .await
    .assert_status(StatusCode::OK)
    .json();
    assert_eq!(other["links"], json!([]));

    // Revoked, it is still listed: what arrived before still has to be opened.
    fixture
        .client
        .delete(&format!("/v1/drops/links/{id}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let listed: Value = list(Some(bearer))
        .await
        .assert_status(StatusCode::OK)
        .json();
    assert_eq!(listed["links"][0]["sealed_drop_key"], sealed);
    assert!(listed["links"][0]["revoked_at"].is_string());
}

#[tokio::test]
async fn a_provision_with_an_unusable_key_verifier_or_suite_is_refused() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(8);
    for (field, value) in [
        ("sealed_drop_key", json!("")),
        ("sealed_drop_key", json!("!!")),
        ("sealed_drop_key", json!(BASE64.encode([5_u8; 1025]))),
        ("passphrase_verifier", json!(BASE64.encode([5_u8; 16]))),
        ("passphrase_verifier", json!("$argon2id$v=19$")),
        ("crypto_suite_id", json!(0)),
    ] {
        let mut body = link_body(&id, json!({}));
        body[field] = value;
        provision(&fixture, &bearer, &body, StatusCode::BAD_REQUEST).await;
    }
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({})),
        StatusCode::CREATED,
    )
    .await;
}

#[tokio::test]
async fn a_provision_that_carries_the_drop_key_is_refused() {
    // The public half travels in the link's fragment only. A server that took it could be asked
    // for it, and an owner's client that sent it would not find out (#1639).
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(8);
    let mut body = link_body(&id, json!({}));
    body["drop_pubkey"] = json!(BASE64.encode([7_u8; 32]));
    let refused = fixture
        .client
        .post("/v1/drops/links")
        .header("authorization", &bearer)
        .json(&body)
        .send()
        .await;
    assert!(refused.status().is_client_error(), "{}", refused.status());
    create_drop(&fixture, &id, &payload(b'g', 128), StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn a_single_use_link_still_lets_its_own_drop_finish() {
    // The one place "live for a new drop" and "live for these chunks" differ. A single-use link
    // is spent the moment it admits a drop and must nonetheless let that drop land.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(1);
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({ "single_use": true })),
        StatusCode::CREATED,
    )
    .await;

    let bytes = payload(b'g', 8192);
    let opened = create_drop(&fixture, &id, &bytes, StatusCode::CREATED).await;
    let upload_id = opened["upload_id"].as_str().expect("a session").to_owned();

    // Two chunks, so the session is genuinely mid-flight when the link is already spent.
    fixture
        .client
        .patch(&format!("/d/{id}/{upload_id}"))
        .header("x-capsule-offset", "0")
        .header("x-capsule-checksum", &checksum(&bytes[..4096]))
        .body("application/octet-stream", bytes[..4096].to_vec())
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture
        .client
        .patch(&format!("/d/{id}/{upload_id}"))
        .header("x-capsule-offset", "4096")
        .header("x-capsule-checksum", &checksum(&bytes[4096..]))
        .body("application/octet-stream", bytes[4096..].to_vec())
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    assert_eq!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .len(),
        1
    );
}

#[tokio::test]
async fn a_revoked_link_stops_a_drop_that_is_already_uploading() {
    // Which is the point of revoking: a guest mid-upload is exactly who the owner is revoking
    // against.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(1);
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({})),
        StatusCode::CREATED,
    )
    .await;
    let bytes = payload(b'g', 8192);
    let opened = create_drop(&fixture, &id, &bytes, StatusCode::CREATED).await;
    let upload_id = opened["upload_id"].as_str().expect("a session").to_owned();

    fixture
        .client
        .delete(&format!("/v1/drops/links/{id}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    send(&fixture, &id, &upload_id, &bytes, StatusCode::NOT_FOUND).await;
    assert!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .is_empty()
    );
    assert_eq!(
        fixture.activity_kinds(&user()).await[..2],
        [
            capsule_server::activity::ActivityKind::DropLinkRevoked,
            capsule_server::activity::ActivityKind::DropLinkCreated
        ]
    );
}

#[tokio::test]
async fn a_session_cannot_be_appended_to_through_another_account_s_link() {
    // Otherwise a guest holding one link could append to a session opened under another by
    // guessing its id.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let mine = opaque(1);
    let theirs = opaque(2);
    provision(
        &fixture,
        &bearer,
        &link_body(&mine, json!({})),
        StatusCode::CREATED,
    )
    .await;

    let stranger = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;
    provision(
        &fixture,
        &stranger,
        &link_body(&theirs, json!({})),
        StatusCode::CREATED,
    )
    .await;

    let bytes = payload(b'g', 512);
    let opened = create_drop(&fixture, &mine, &bytes, StatusCode::CREATED).await;
    let upload_id = opened["upload_id"].as_str().expect("a session").to_owned();

    send(&fixture, &theirs, &upload_id, &bytes, StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn an_inbox_is_the_owners_alone() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    deposit(&fixture, &bearer, 1, &payload(b'g', 256)).await;
    let stranger = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;

    assert_eq!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .len(),
        1
    );
    assert!(
        inbox(&fixture, &stranger).await["drops"]
            .as_array()
            .expect("drops")
            .is_empty()
    );
}

/// The owner reads a waiting drop's bytes, whole or from any offset, and nobody else does: not
/// another account, not a caller without a credential, and not through the blob route.
#[tokio::test]
async fn a_waiting_drops_bytes_are_served_to_its_owner_only() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'c', 4096);
    deposit(&fixture, &bearer, 1, &bytes).await;
    let drop_id = inbox(&fixture, &bearer).await["drops"][0]["drop_id"]
        .as_str()
        .expect("a drop id")
        .to_owned();
    let content = format!("/v1/drops/{drop_id}/content");
    let stranger = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;

    let whole = fixture
        .client
        .get(&content)
        .header("authorization", &bearer)
        .send()
        .await;
    whole.assert_status(StatusCode::OK);
    assert_eq!(whole.bytes().as_ref(), bytes.as_slice());
    let rest = fixture
        .client
        .get(&content)
        .header("authorization", &bearer)
        .header("range", "bytes=4000-")
        .send()
        .await;
    rest.assert_status(StatusCode::PARTIAL_CONTENT);
    assert_eq!(rest.bytes().as_ref(), &bytes[4000..]);

    fixture
        .client
        .get(&content)
        .header("authorization", &stranger)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    fixture
        .client
        .get(&content)
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    fixture
        .client
        .get(&format!("/v1/blob/{}", checksum(&bytes)))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn discarding_removes_a_drop_and_is_only_the_owners() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    deposit(&fixture, &bearer, 1, &payload(b'g', 256)).await;
    let drop_id = inbox(&fixture, &bearer).await["drops"][0]["drop_id"]
        .as_str()
        .expect("a drop id")
        .to_owned();
    let stranger = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;

    fixture
        .client
        .delete(&format!("/v1/drops/{drop_id}"))
        .header("authorization", &stranger)
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);
    assert_eq!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .len(),
        1
    );

    fixture
        .client
        .delete(&format!("/v1/drops/{drop_id}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .is_empty()
    );
}

/// #1366: however long the owner takes, an applied collection leaves a waiting drop's bytes.
#[tokio::test]
async fn a_drop_nobody_reviewed_outlives_every_collection() {
    use capsule_server::blob::{BlobStore as _, ContentAddress};
    use capsule_server::gc::{CollectionContext, DEFAULT_GRACE_WINDOW, Mode, collect};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'w', 4096);
    deposit(&fixture, &bearer, 1, &bytes).await;
    let collection = CollectionContext::new(
        fixture.references(),
        fixture.blobs.clone(),
        fixture.marks.clone(),
        fixture.quotas.clone(),
        fixture.clock.clone(),
        DEFAULT_GRACE_WINDOW,
    );
    for _ in 0..3 {
        let report = collect(&collection, Mode::Apply).await.expect("a pass");
        assert!(report.marked.is_empty(), "{report:?}");
        fixture.clock.advance(SignedDuration::from_hours(24 * 10));
    }
    let address = ContentAddress::parse(&checksum(&bytes)).expect("an address");
    assert!(fixture.blobs.stat(&address).await.expect("stat").is_some());
}

#[tokio::test]
async fn an_adoption_promotes_the_drop_and_empties_the_inbox_row() {
    // Invariant 32. The bytes are already committed, so this is a promotion in place rather
    // than a re-upload — and it is the *owner's* signed create that makes an asset.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'g', 4096);
    deposit(&fixture, &bearer, 1, &bytes).await;
    let drop_id = inbox(&fixture, &bearer).await["drops"][0]["drop_id"]
        .as_str()
        .expect("a drop id")
        .to_owned();

    let manifest = support::create_request(&fixture.clock, &bytes, "original");
    let body: Value = fixture
        .client
        .post(&format!("/v1/drops/{drop_id}/adopt"))
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({
            "album_id": album().as_str(),
            "asset_id": ADOPTED,
            "size": bytes.len(),
            "hash": checksum(&bytes),
            "content_type": "image/jpeg",
            "crypto_suite_id": capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            "protocol_version": PROTOCOL_VERSION,
            "key_mode": "wrapped",
            "manifest_envelope": manifest["manifest_envelope"],
        }))
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();

    assert_eq!(body["asset_id"], ADOPTED);
    assert!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .is_empty(),
        "the row goes once the asset exists"
    );
    let _ = user();
}

#[tokio::test]
async fn an_adoption_that_is_refused_returns_the_drop_to_the_inbox() {
    // The honest half of invariant 32: across two ports there is no transaction, so a failed
    // promotion must lose nothing and duplicate nothing. A claim makes that true.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'g', 4096);
    deposit(&fixture, &bearer, 1, &bytes).await;
    let drop_id = inbox(&fixture, &bearer).await["drops"][0]["drop_id"]
        .as_str()
        .expect("a drop id")
        .to_owned();
    let manifest = support::create_request(&fixture.clock, &bytes, "original");

    // A `key_mode` outside its closed enum, refused before anything is claimed.
    let problem: Value = fixture
        .client
        .post(&format!("/v1/drops/{drop_id}/adopt"))
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({
            "album_id": album().as_str(),
            "asset_id": ADOPTED,
            "size": bytes.len(),
            "hash": checksum(&bytes),
            "content_type": "image/jpeg",
            "crypto_suite_id": capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            "protocol_version": PROTOCOL_VERSION,
            "key_mode": "smuggled",
            "manifest_envelope": manifest["manifest_envelope"],
        }))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST)
        .json();
    assert_eq!(problem["code"], "error.drop.adoption_refused");

    // A manifest naming somebody else's blob, refused *after* the claim — so this is the case
    // the release exists for.
    let other = payload(b'z', 4096);
    fixture
        .client
        .post(&format!("/v1/drops/{drop_id}/adopt"))
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .json(&json!({
            "album_id": album().as_str(),
            "asset_id": ADOPTED,
            "size": other.len(),
            "hash": checksum(&other),
            "content_type": "image/jpeg",
            "crypto_suite_id": capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            "protocol_version": PROTOCOL_VERSION,
            "key_mode": "wrapped",
            "manifest_envelope": manifest["manifest_envelope"],
        }))
        .send()
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    let held = inbox(&fixture, &bearer).await;
    let drops = held["drops"].as_array().expect("drops");
    assert_eq!(drops.len(), 1, "the drop is still there");
    assert_eq!(
        drops[0]["adopting"], false,
        "and it is claimable again, rather than stuck holding a claim nobody owns"
    );
}

#[tokio::test]
async fn another_accounts_drop_cannot_be_adopted() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'g', 4096);
    deposit(&fixture, &bearer, 1, &bytes).await;
    let drop_id = inbox(&fixture, &bearer).await["drops"][0]["drop_id"]
        .as_str()
        .expect("a drop id")
        .to_owned();
    let stranger = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;
    let manifest = support::create_request(&fixture.clock, &bytes, "original");

    fixture
        .client
        .post(&format!("/v1/drops/{drop_id}/adopt"))
        .header("authorization", &stranger)
        .header("accept", "application/json")
        .json(&json!({
            "album_id": album().as_str(),
            "asset_id": ADOPTED,
            "size": bytes.len(),
            "hash": checksum(&bytes),
            "content_type": "image/jpeg",
            "crypto_suite_id": capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            "protocol_version": PROTOCOL_VERSION,
            "key_mode": "wrapped",
            "manifest_envelope": manifest["manifest_envelope"],
        }))
        .send()
        .await
        .assert_status(StatusCode::NOT_FOUND);

    assert_eq!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .len(),
        1
    );
}

/// The asset id an adoption names: the `file_id` [`support::create_request`] signs, which the
/// request's `asset_id` must restate. The adoption-refusal cases collide with it.
const ADOPTED: &str = support::OPS_ASSET;

/// Deposit one drop and return its id, the bytes it holds, and a create manifest over them.
async fn pending_drop(fixture: &Fixture, bearer: &str) -> (String, Vec<u8>, Value) {
    let bytes = payload(b'g', 4096);
    deposit(fixture, bearer, 1, &bytes).await;
    let drop_id = inbox(fixture, bearer).await["drops"][0]["drop_id"]
        .as_str()
        .expect("a drop id")
        .to_owned();
    let manifest = support::create_request(&fixture.clock, &bytes, "original");
    (drop_id, bytes, manifest)
}

/// Adopt `drop_id` as [`ADOPTED`] with `envelope`, expecting `expect`.
async fn adopt(
    fixture: &Fixture,
    bearer: &str,
    drop_id: &str,
    bytes: &[u8],
    envelope: &Value,
    expect: StatusCode,
) -> Value {
    adopt_as(fixture, bearer, drop_id, ADOPTED, bytes, envelope, expect).await
}

/// Adopt `drop_id` as `asset_id` with `envelope`, expecting `expect`.
async fn adopt_as(
    fixture: &Fixture,
    bearer: &str,
    drop_id: &str,
    asset_id: &str,
    bytes: &[u8],
    envelope: &Value,
    expect: StatusCode,
) -> Value {
    fixture
        .client
        .post(&format!("/v1/drops/{drop_id}/adopt"))
        .header("authorization", bearer)
        .header("accept", "application/json")
        .json(&json!({
            "album_id": album().as_str(),
            "asset_id": asset_id,
            "size": bytes.len(),
            "hash": checksum(bytes),
            "content_type": "image/jpeg",
            "crypto_suite_id": capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            "protocol_version": PROTOCOL_VERSION,
            "key_mode": "wrapped",
            "manifest_envelope": envelope,
        }))
        .send()
        .await
        .assert_status(expect)
        .json()
}

/// The refused adoption left its drop in the inbox, unclaimed.
async fn assert_drop_kept(fixture: &Fixture, bearer: &str) {
    let held = inbox(fixture, bearer).await;
    let drops = held["drops"].as_array().expect("drops");
    assert_eq!(
        drops.len(),
        1,
        "a refused adoption does not settle its drop"
    );
    assert_eq!(drops[0]["adopting"], false, "and it is claimable again");
}

/// Reserve [`ADOPTED`] in the index under `owner_id`, in the fixture's album and pin.
async fn reserve_adopted(fixture: &Fixture, owner_id: OwnerId) {
    let reserved = fixture
        .index
        .reserve(PendingAsset {
            created_by: capsule_server::store::UserId::new(owner_id.as_str()),
            asset_id: AssetId::new(ADOPTED),
            owner_id,
            album_id: album(),
            protocol_version: PROTOCOL_VERSION.to_owned(),
            crypto_suite_id: capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            created_at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index reserves");
    assert!(matches!(reserved, Reservation::Created(_)));
}

#[tokio::test]
async fn an_adoption_onto_another_owners_pending_asset_is_refused_and_keeps_the_drop() {
    // The asset id is client-chosen. One already filed under another account is a reservation
    // conflict, and an adoption over it must neither answer `200` nor settle the drop — which
    // would lose the drop and leave no asset of the caller's behind it.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (drop_id, bytes, manifest) = pending_drop(&fixture, &bearer).await;
    reserve_adopted(
        &fixture,
        OwnerId::new("01937b7c-0000-7000-8000-0000000000ff"),
    )
    .await;

    let problem = adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::BAD_REQUEST,
    )
    .await;

    assert_eq!(problem["code"], "error.drop.adoption_refused");
    assert_drop_kept(&fixture, &bearer).await;
    let row = fixture
        .index
        .read(&AssetId::new(ADOPTED))
        .await
        .expect("the index answers")
        .expect("the foreign row stands");
    assert!(row.blobs.is_empty(), "nothing was recorded against it");
}

#[tokio::test]
async fn an_adoption_onto_an_asset_holding_another_original_is_refused_and_keeps_the_drop() {
    // The owner's own pending row joins, but it already holds a different original: recording
    // this drop's blob is a conflict, not a re-point, and the drop must stay in the inbox.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (drop_id, bytes, manifest) = pending_drop(&fixture, &bearer).await;
    reserve_adopted(&fixture, owner()).await;
    let elsewhere = payload(b'o', 4096);
    let address = ContentAddress::parse(&checksum(&elsewhere)).expect("a content address");
    fixture
        .index
        .record_blob(
            &AssetId::new(ADOPTED),
            BlobRecord {
                role: BlobRole::Original,
                address,
                size: elsewhere.len() as u64,
                manifest_sha256: None,
                named: None,
                amk_version: None,
                finalized_at: Timestamp::UNIX_EPOCH,
            },
        )
        .await
        .expect("the index records");

    let problem = adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::BAD_REQUEST,
    )
    .await;

    assert_eq!(problem["code"], "error.drop.adoption_refused");
    assert_drop_kept(&fixture, &bearer).await;
    assert!(
        adopted_receipts(&fixture).await.is_empty(),
        "a refused adoption committed nothing, so it has no receipt"
    );
}

/// Every custody receipt the log holds for [`ADOPTED`].
async fn adopted_receipts(fixture: &Fixture) -> Vec<CustodyReceipt> {
    fixture
        .receipts
        .for_asset(&AssetId::new(ADOPTED))
        .await
        .expect("the log answers")
}

#[tokio::test]
async fn an_adopted_blob_has_a_receipt_that_verifies_under_the_published_key() {
    // Invariant 33: adoption is the second path that indexes a blob, so it is the second path
    // that must write a receipt with it. Read back the way the owner reads it — the durable
    // chain — and verified the way a client verifies one.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (drop_id, bytes, manifest) = pending_drop(&fixture, &bearer).await;

    adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::OK,
    )
    .await;

    let body: Value = fixture
        .client
        .get(&format!("/v1/assets/{ADOPTED}/receipts"))
        .header("authorization", &bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json();
    let entries = body["receipts"].as_array().expect("a receipts array");
    assert_eq!(entries.len(), 1, "one custody event, one receipt");
    assert_eq!(
        entries[0]["upload_id"], drop_id,
        "the receipt is filed under the drop the owner adopted"
    );

    let cbor = BASE64
        .decode(entries[0]["receipt_cbor"].as_str().expect("base64 CBOR"))
        .expect("the CBOR decodes from base64");
    let receipt = CustodyReceipt::from_canonical_cbor(&cbor).expect("a receipt");
    assert_eq!(
        verify_receipt(
            &receipt,
            &[fixture.attestation_key.verifying_key()],
            &ReceiptExpectations {
                ciphertext_hash: hash_bytes(&bytes),
                size: bytes.len() as u64,
                role: ReceiptRole::Original,
                envelope_hash: None,
            },
            receipt
                .core
                .received_at
                .parse::<Timestamp>()
                .expect("an instant")
                .as_second(),
        ),
        Ok(()),
    );
    assert_eq!(receipt.core.asset_id, ADOPTED);
    assert_eq!(
        receipt.core.uploaded_by_user,
        user().as_str(),
        "an adopted drop's author is the adopter"
    );
}

#[tokio::test]
async fn a_retried_adoption_returns_the_same_receipt() {
    // The index commits the blob and its receipt, and the answer is lost: the adoption is
    // refused as unavailable and the drop returns to the inbox. The retry finds the blob
    // already held, and must get the receipt that committed — never a second one for the same
    // custody event.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (drop_id, bytes, manifest) = pending_drop(&fixture, &bearer).await;

    fixture.index_fault.arm_after_commit();
    adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(fixture.index_fault.fired(), 1, "the fault fired");
    assert_drop_kept(&fixture, &bearer).await;
    let committed = adopted_receipts(&fixture).await;
    assert_eq!(
        committed.len(),
        1,
        "the lost answer still committed the rows and their receipt together"
    );

    adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::OK,
    )
    .await;

    assert_eq!(
        adopted_receipts(&fixture).await,
        committed,
        "the retry returned the receipt that committed rather than minting another"
    );
}

#[tokio::test]
async fn a_retried_adoption_naming_another_asset_is_refused_and_indexes_nothing() {
    // The receipt is filed under the drop id, which names no asset. A retry after a lost
    // answer that signs a fresh manifest (another `file_id`) must not index the blob under a
    // second asset while the log hands back the first asset's receipt: that second asset would
    // be indexed with no receipt (invariant 33). It is refused, names the asset the drop was
    // adopted as, and a retry naming that asset then settles the drop.
    const RETRIED: &str = "018f3f1e-4b7a-7c9d-8e2f-00000000cafe";
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (drop_id, bytes, manifest) = pending_drop(&fixture, &bearer).await;

    fixture.index_fault.arm_after_commit();
    adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(fixture.index_fault.fired(), 1, "the fault fired");
    let committed = adopted_receipts(&fixture).await;
    assert_eq!(committed.len(), 1, "the first adoption committed");

    let mut retried = manifest["manifest_envelope"].clone();
    retried["file_id"] = RETRIED.into();
    let problem = adopt_as(
        &fixture,
        &bearer,
        &drop_id,
        RETRIED,
        &bytes,
        &retried,
        StatusCode::BAD_REQUEST,
    )
    .await;

    assert_eq!(problem["code"], "error.drop.adoption_refused");
    assert!(
        problem["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains(ADOPTED)),
        "the refusal names the asset the drop was adopted as: {problem}"
    );
    assert_drop_kept(&fixture, &bearer).await;
    assert!(
        fixture
            .index
            .read(&AssetId::new(RETRIED))
            .await
            .expect("the index answers")
            .is_none(),
        "no second asset was reserved or indexed for the drop's blob"
    );
    {
        assert!(
            fixture
                .receipts
                .for_asset(&AssetId::new(RETRIED))
                .await
                .expect("the log answers")
                .is_empty(),
            "and no receipt names it"
        );
    }

    adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        adopted_receipts(&fixture).await,
        committed,
        "the retry naming the committed asset settles on the receipt that committed"
    );
}

#[tokio::test]
async fn an_adoption_attributed_to_another_account_is_refused_and_keeps_the_drop() {
    // Invariant 7's account half, as the upload and ops surfaces enforce it: the adopter is the
    // author, so a manifest naming somebody else is refused before anything is reserved, and
    // the claim is released.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (drop_id, bytes, mut manifest) = pending_drop(&fixture, &bearer).await;
    manifest["manifest_envelope"]["created_by_user"] =
        "01937b7c-0000-7000-8000-0000000000ff".into();

    let problem = adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::BAD_REQUEST,
    )
    .await;

    assert_eq!(problem["code"], "error.drop.adoption_refused");
    assert_drop_kept(&fixture, &bearer).await;
    assert!(
        fixture
            .index
            .read(&AssetId::new(ADOPTED))
            .await
            .expect("the index answers")
            .is_none(),
        "no asset was reserved for it"
    );
}

/// Invariant 7 on this surface: the directory in force refuses the adopter's revoked device, and a
/// manifest dated back to when the device was good changes nothing (#1483).
#[tokio::test]
async fn an_adoption_signed_by_a_revoked_device_is_refused_and_keeps_the_drop() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (drop_id, bytes, mut manifest) = pending_drop(&fixture, &bearer).await;
    fixture
        .authority
        .revoke_device(&support::user(), support::device());
    let now = capsule_server::store::Clock::now(&*fixture.clock);
    manifest["manifest_envelope"]["timestamp"] = (now - jiff::SignedDuration::from_hours(24 * 7))
        .to_string()
        .into();

    let problem = adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(problem["code"], "error.drop.adoption_refused");
    assert_drop_kept(&fixture, &bearer).await;
}

#[tokio::test]
async fn an_adoption_whose_asset_id_is_not_the_signed_file_id_is_refused_and_keeps_the_drop() {
    // The signed manifest's `file_id` is the asset id; `asset_id` only restates it. An adoption
    // whose two disagree would reserve under an id the owner's signature does not cover, so it
    // is refused before anything is claimed or reserved, under either id.
    const SIGNED: &str = "018f3f1e-4b7a-7c9d-8e2f-00000000beef";
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (drop_id, bytes, mut manifest) = pending_drop(&fixture, &bearer).await;
    manifest["manifest_envelope"]["file_id"] = SIGNED.into();

    let problem = adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::BAD_REQUEST,
    )
    .await;

    assert_eq!(problem["code"], "error.drop.adoption_refused");
    assert_drop_kept(&fixture, &bearer).await;
    for id in [ADOPTED, SIGNED] {
        assert!(
            fixture
                .index
                .read(&AssetId::new(id))
                .await
                .expect("the index answers")
                .is_none(),
            "no asset was reserved under {id}"
        );
    }
}

#[tokio::test]
async fn the_owner_operations_need_a_credential_and_the_guest_path_does_not() {
    let fixture = Fixture::working();
    for (method, path) in [
        ("POST", "/v1/drops/links"),
        ("GET", "/v1/drops/links"),
        ("GET", "/v1/drops"),
    ] {
        let request = if method == "GET" {
            fixture.client.get(path)
        } else {
            fixture.client.post(path)
        };
        request
            .json(&json!({}))
            .send()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }

    // And the guest path answers on its own merits with no credential in sight.
    create_drop(
        &fixture,
        &opaque(9),
        &payload(b'g', 128),
        StatusCode::NOT_FOUND,
    )
    .await;
}

#[tokio::test]
async fn drop_session_creation_is_rate_limited_per_link() {
    // Invariant 31's per-link half. The caps bound how much a link can ever deposit; this
    // bounds how fast it can be hammered, and the two are not substitutes — a link with a
    // generous byte cap and no limiter is a free amplifier.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(1);
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({ "max_file_count": 1000 })),
        StatusCode::CREATED,
    )
    .await;

    let bytes = payload(b'g', 128);
    for _ in 0..30 {
        fixture
            .client
            .post(&format!("/d/{id}"))
            .json(&support::drop_request(
                bytes.len() as u64,
                &checksum(&bytes),
            ))
            .send()
            .await;
    }

    let problem = create_drop(&fixture, &id, &bytes, StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(problem["code"], "error.drop.rate_limited");

    // A second link has its own budget: one hammered link must not close every other.
    let other = opaque(2);
    provision(
        &fixture,
        &bearer,
        &link_body(&other, json!({})),
        StatusCode::CREATED,
    )
    .await;
    create_drop(&fixture, &other, &bytes, StatusCode::CREATED).await;
}

#[tokio::test]
async fn probing_a_link_that_does_not_exist_still_costs_the_prober() {
    // Charged before the link is resolved, so a caller walking the id space pays for it — the
    // same discipline the share path applies, and for the same reason.
    let fixture = Fixture::working();
    let bytes = payload(b'g', 128);
    let unknown = opaque(9);

    for _ in 0..30 {
        fixture
            .client
            .post(&format!("/d/{unknown}"))
            .json(&support::drop_request(
                bytes.len() as u64,
                &checksum(&bytes),
            ))
            .send()
            .await;
    }
    create_drop(&fixture, &unknown, &bytes, StatusCode::TOO_MANY_REQUESTS).await;
}

// ===========================================================================================
// The passphrase abuse gate
// ===========================================================================================

#[tokio::test]
async fn a_gated_link_refuses_a_drop_with_no_proof() {
    // The case this test exists for. The gate was provisioned and never checked, so a
    // passphrase-gated link spent the owner's quota for anyone holding the opaque id.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(60);
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({ "passphrase_verifier": gate() })),
        StatusCode::CREATED,
    )
    .await;

    let bytes = payload(b'p', 4096);
    let body = create_drop_with(&fixture, &id, &bytes, None, StatusCode::FORBIDDEN).await;
    assert_eq!(body["code"], "error.drop.passphrase_required");
    assert_eq!(
        body["server_time"],
        fixture.clock.now().as_second(),
        "a guest whose clock is far off proves again by the server's"
    );
}

#[tokio::test]
async fn a_wrong_proof_is_refused_and_spends_no_cap() {
    // A guess that burned a cap would let a guesser take the link down, which is the one thing
    // the passphrase exists to stop — so the refusal has to land before the reservation.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(61);
    provision(
        &fixture,
        &bearer,
        &link_body(
            &id,
            json!({ "passphrase_verifier": gate(), "max_file_count": 1 }),
        ),
        StatusCode::CREATED,
    )
    .await;

    let bytes = payload(b'q', 4096);
    let now = SignedDuration::ZERO;
    let right = prove(&fixture, &id);
    // The nonce of a refused proof is not spent, or a guesser could burn an honest guest's.
    let mut forged = right.clone();
    forged["mac"] = json!(BASE64.encode([0_u8; 32]));
    let mut malformed = right.clone();
    malformed["nonce"] = json!(BASE64.encode([0_u8; 15]));
    for (why, wrong) in [
        ("forged", forged),
        ("malformed", malformed),
        ("another passphrase", proof(&fixture, &[0x5A; 32], &id, now)),
        ("another link", proof(&fixture, &VERIFIER, &opaque(62), now)),
    ] {
        let body =
            create_drop_with(&fixture, &id, &bytes, Some(wrong), StatusCode::FORBIDDEN).await;
        assert_eq!(body["code"], "error.drop.passphrase_required", "{why}");
    }

    // The link's single file cap is intact: the right proof still opens a session.
    create_drop_with(&fixture, &id, &bytes, Some(right), StatusCode::CREATED).await;
}

/// A proof is worth one use inside a few minutes, so one an observer captured is worth none
/// (#1473).
#[tokio::test]
async fn a_captured_proof_opens_no_second_session() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(66);
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({ "passphrase_verifier": gate() })),
        StatusCode::CREATED,
    )
    .await;
    let bytes = payload(b'q', 4096);

    let captured = prove(&fixture, &id);
    create_drop_with(
        &fixture,
        &id,
        &bytes,
        Some(captured.clone()),
        StatusCode::CREATED,
    )
    .await;
    // Until it is stale it is remembered, and once it is forgotten it is stale.
    for wait in [0, 4, 5, 5, 30] {
        fixture.clock.advance(SignedDuration::from_mins(wait));
        create_drop_with(
            &fixture,
            &id,
            &bytes,
            Some(captured.clone()),
            StatusCode::FORBIDDEN,
        )
        .await;
    }

    // Five minutes either way is a guest's clock; past it is a replay's.
    for (offset, expect) in [
        (301, StatusCode::FORBIDDEN),
        (-301, StatusCode::FORBIDDEN),
        (300, StatusCode::CREATED),
        (-299, StatusCode::CREATED),
    ] {
        let sent = proof(&fixture, &VERIFIER, &id, SignedDuration::from_secs(offset));
        create_drop_with(&fixture, &id, &bytes, Some(sent), expect).await;
    }
}

/// W4: the vector the browser's tests also read is admitted here, bytes as published. The two
/// sides once encoded the proof differently, and no test presented one to the other (#1371).
#[tokio::test]
async fn the_pinned_proof_the_browser_makes_is_admitted() {
    let vector: Value = serde_json::from_str(include_str!(
        "../../capsule-core/tests/vectors/drop-proof.json"
    ))
    .expect("the vector is JSON");
    let bytes_of = |field: &str| {
        let text = vector[field].as_str().expect("hex");
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
            .collect::<Vec<u8>>()
    };
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = vector["opaque_id"].as_str().expect("an id");
    provision(
        &fixture,
        &bearer,
        &link_body(
            id,
            json!({ "passphrase_verifier": BASE64.encode(bytes_of("verifier_hex")) }),
        ),
        StatusCode::CREATED,
    )
    .await;
    let sent_at = Timestamp::from_second(vector["sent_at"].as_i64().expect("seconds")).unwrap();
    fixture
        .clock
        .advance(sent_at.duration_since(fixture.clock.now()));
    let proof = json!({
        "sent_at": vector["sent_at"],
        "nonce": BASE64.encode(bytes_of("nonce_hex")),
        "mac": BASE64.encode(bytes_of("mac_hex")),
    });
    create_drop_with(
        &fixture,
        id,
        &payload(b'v', 128),
        Some(proof),
        StatusCode::CREATED,
    )
    .await;
}

#[tokio::test]
async fn the_right_proof_opens_a_session() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(62);
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({ "passphrase_verifier": gate() })),
        StatusCode::CREATED,
    )
    .await;

    let bytes = payload(b'r', 4096);
    let sent = Some(prove(&fixture, &id));
    let opened = create_drop_with(&fixture, &id, &bytes, sent, StatusCode::CREATED).await;
    let upload_id = opened["upload_id"].as_str().expect("an upload id");
    send(&fixture, &id, upload_id, &bytes, StatusCode::NO_CONTENT).await;

    let listing = inbox(&fixture, &bearer).await;
    assert_eq!(listing["drops"].as_array().expect("an array").len(), 1);
}

#[tokio::test]
async fn a_proof_presented_to_an_ungated_link_is_ignored() {
    // An ungated link has nothing to compare against, and refusing a caller who sent one anyway
    // would break a guest who typed a passphrase into a link that never needed it.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(63);
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({})),
        StatusCode::CREATED,
    )
    .await;

    let bytes = payload(b's', 4096);
    create_drop_with(
        &fixture,
        &id,
        &bytes,
        Some(prove(&fixture, &id)),
        StatusCode::CREATED,
    )
    .await;
}

#[tokio::test]
async fn a_gated_link_that_does_not_exist_is_still_indistinguishable() {
    // The 403 must not become an oracle over which opaque ids name a real link: an id that
    // resolves to nothing answers the same 404 it always did, proof or no proof.
    let fixture = Fixture::working();
    let bytes = payload(b't', 4096);

    create_drop_with(
        &fixture,
        &opaque(64),
        &bytes,
        Some(prove(&fixture, &opaque(64))),
        StatusCode::NOT_FOUND,
    )
    .await;
    create_drop_with(&fixture, &opaque(65), &bytes, None, StatusCode::NOT_FOUND).await;
}

/// A saturated limiter partition must not impersonate an outage.
///
/// The drop path charges a caller-supplied opaque id before it resolves the link, and its window
/// is an hour long — the cheapest partition on the surface to hold saturated, at under six
/// fabricated ids a second. Partitioning (decision 22) keeps that off the other surfaces; it
/// does not keep it off this one, so every first-time visitor to *any* drop link is refused while
/// the flood runs. They are told `429 error.drop.at_capacity` with a retry hint rather than the
/// `500 error.drop.unavailable` this used to render, which is the difference between a client
/// backing off and an operator being paged for an outage that is not happening.
#[tokio::test]
async fn a_saturated_limiter_partition_is_a_429_and_not_an_outage() {
    let fixture = Fixture::with_counter_ceiling(1);
    let bearer = fixture.bearer().await;
    let bytes = payload(b'h', 128);

    let id = opaque(1);
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({ "max_file_count": 1000 })),
        StatusCode::CREATED,
    )
    .await;
    let other = opaque(2);
    provision(
        &fixture,
        &bearer,
        &link_body(&other, json!({ "max_file_count": 1000 })),
        StatusCode::CREATED,
    )
    .await;

    // One link fills the partition.
    create_drop(&fixture, &id, &bytes, StatusCode::CREATED).await;

    // A guest arriving at a different link finds no room, and is told to wait rather than told
    // the server is broken.
    let problem = create_drop(&fixture, &other, &bytes, StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(
        problem["code"], "error.drop.at_capacity",
        "a full partition has a code of its own, distinct from a spent budget and from an outage"
    );
    assert!(problem["retry_after"].as_u64().is_some_and(|s| s > 0));

    // The link already being counted keeps working, to its own budget, and the spent-budget
    // refusal keeps its own code — the two causes stay distinguishable on the wire.
    create_drop(&fixture, &id, &bytes, StatusCode::CREATED).await;
    for _ in 0..30 {
        fixture
            .client
            .post(&format!("/d/{id}"))
            .json(&support::drop_request(
                bytes.len() as u64,
                &checksum(&bytes),
            ))
            .send()
            .await;
    }
    let problem = create_drop(&fixture, &id, &bytes, StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(problem["code"], "error.drop.rate_limited");
    assert!(problem["retry_after"].as_u64().is_some_and(|s| s > 0));
}

/// Open a drop session from `peer`, returning the status.
async fn create_drop_from(fixture: &Fixture, id: &str, bytes: &[u8], peer: &str) -> StatusCode {
    fixture
        .client
        .post(&format!("/d/{id}"))
        .header("accept", "application/json")
        .peer(SocketAddr::new(
            peer.parse().expect("a test address"),
            40_000,
        ))
        .json(&support::drop_request(bytes.len() as u64, &checksum(bytes)))
        .send()
        .await
        .status()
}

#[tokio::test]
async fn drop_session_creation_is_rate_limited_per_source_independently_of_the_link() {
    // Invariant 31's per-source half (#704). An address spraying fabricated ids never spends
    // any one link's budget, so only a per-source key sees it — and once it is spent, the
    // sprayer cannot drain the budget of a real link a guest was sent.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let id = opaque(1);
    provision(
        &fixture,
        &bearer,
        &link_body(&id, json!({ "max_file_count": 1000 })),
        StatusCode::CREATED,
    )
    .await;
    let bytes = payload(b'h', 128);

    // `DROP_SOURCE` is sixty an hour, each against a different unknown link.
    for tag in 0..60_u8 {
        let status = create_drop_from(&fixture, &opaque(100 + tag), &bytes, "203.0.113.9").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    assert_eq!(
        create_drop_from(&fixture, &id, &bytes, "203.0.113.9").await,
        StatusCode::TOO_MANY_REQUESTS,
        "the sprayer is refused even on a live link"
    );
    assert_eq!(
        create_drop_from(&fixture, &id, &bytes, "198.51.100.7").await,
        StatusCode::CREATED,
        "the link's own budget is untouched, so a guest elsewhere still deposits"
    );
}

// ===========================================================================================
// The owner ledger (#753)
// ===========================================================================================

/// An adoption ledgers its custody before the index write, and the receipt it issued after, as
/// a finalization does — under the drop id.
#[tokio::test]
async fn an_adoption_ledgers_custody_then_the_index_write() {
    use capsule_server::ledger::LedgerEvent;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (drop_id, bytes, manifest) = pending_drop(&fixture, &bearer).await;
    assert!(
        fixture.verified_ledger(&owner()).await.is_empty(),
        "a deposit indexes nothing, so it ledgers nothing"
    );

    adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::OK,
    )
    .await;

    let entries = fixture.verified_ledger(&owner()).await;
    let [custody, indexed] = entries.as_slice() else {
        panic!("one custody and one indexed entry, got {entries:?}");
    };
    let LedgerEvent::Custody {
        upload_id,
        asset_id,
        content_hash,
        size,
        upload_user_id,
        ..
    } = &custody.core.event
    else {
        panic!("the first entry is the custody: {custody:?}");
    };
    assert_eq!(upload_id, &drop_id);
    assert_eq!(asset_id, ADOPTED);
    assert_eq!(content_hash, &hash_bytes(&bytes));
    assert_eq!(*size, bytes.len() as u64);
    assert_eq!(upload_user_id, user().as_str());

    let LedgerEvent::Indexed {
        upload_id, receipt, ..
    } = &indexed.core.event
    else {
        panic!("the second entry is the index write: {indexed:?}");
    };
    assert_eq!(upload_id, &drop_id);
    assert_eq!(
        receipt.as_deref().map(|receipt| vec![receipt.clone()]),
        Some(adopted_receipts(&fixture).await),
        "the ledger holds the receipt the index issued"
    );
}

/// A ledger that cannot append refuses the adoption before the index, and keeps the drop.
#[tokio::test]
async fn a_ledger_that_cannot_append_refuses_the_adoption_and_keeps_the_drop() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (drop_id, bytes, manifest) = pending_drop(&fixture, &bearer).await;
    fixture.ledger.set_unavailable(true);

    let problem = adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(problem["code"], "error.drop.unavailable");
    assert_drop_kept(&fixture, &bearer).await;
    assert!(
        adopted_receipts(&fixture).await.is_empty(),
        "nothing was indexed, so nothing was receipted"
    );
    let row = fixture
        .index
        .read(&AssetId::new(ADOPTED))
        .await
        .expect("the index answers")
        .expect("the adoption reserved a row");
    assert!(row.blobs.is_empty(), "no row without a ledger entry");
}

/// An adoption the index refuses resolves its custody entry with a refused one.
#[tokio::test]
async fn a_refused_adoption_resolves_its_custody_entry() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (drop_id, bytes, manifest) = pending_drop(&fixture, &bearer).await;
    reserve_adopted(&fixture, owner()).await;
    let elsewhere = payload(b'o', 4096);
    fixture
        .index
        .record_blob(
            &AssetId::new(ADOPTED),
            BlobRecord {
                role: BlobRole::Original,
                address: ContentAddress::parse(&checksum(&elsewhere)).expect("a content address"),
                size: elsewhere.len() as u64,
                manifest_sha256: None,
                named: None,
                amk_version: None,
                finalized_at: Timestamp::UNIX_EPOCH,
            },
        )
        .await
        .expect("the index records");

    adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::BAD_REQUEST,
    )
    .await;

    let kinds: Vec<_> = fixture
        .verified_ledger(&owner())
        .await
        .iter()
        .map(|entry| entry.core.event.kind())
        .collect();
    assert_eq!(
        kinds,
        ["custody", "refused"],
        "a rebuild must not replay a write the server refused"
    );
}

// ===========================================================================================
// A full drop reaches the inbox whatever happens to its request (#818)
// ===========================================================================================

/// Wait, boundedly, for `upload_id`'s session to reach a terminal status, and return it.
///
/// The deposit is its own task once the request that started it is gone, so a case that dropped
/// that request has nothing to await but the store.
async fn terminal_status(fixture: &Fixture, upload_id: &str) -> &'static str {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let record = fixture
                .uploads
                .read_for_test(upload_id)
                .await
                .expect("the session survives as a receipt");
            if record.status.is_terminal() {
                return record.status.as_str();
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("a full drop session reaches a terminal status")
}

/// The owner's inbox holds exactly one drop: `bytes`, at their address, with the guest's
/// encapsulated key.
async fn assert_one_drop(fixture: &Fixture, bearer: &str, bytes: &[u8]) {
    let body = inbox(fixture, bearer).await;
    let drops = body["drops"].as_array().expect("drops");
    assert_eq!(drops.len(), 1, "exactly one drop is filed: {body}");
    assert_eq!(drops[0]["ciphertext_hash"], checksum(bytes));
    assert_eq!(drops[0]["size"], bytes.len());
    assert_eq!(drops[0]["kem_ct"], BASE64.encode([9_u8; DROP_KEM_CT_LEN]));
    let address = ContentAddress::parse(&checksum(bytes)).expect("an address");
    assert!(
        fixture.blobs.stat(&address).await.expect("stat").is_some(),
        "the drop's bytes are committed at their address"
    );
}

/// Record `last` at `offset` the way the completing request does, and then lose the request
/// before it claims the deposit: the bytes staged and counted, the session full and unclaimed.
async fn record_without_depositing(fixture: &Fixture, upload_id: &str, offset: u64, last: &[u8]) {
    use capsule_server::store::{Clock as _, CommittedRange, UploadId, UploadSessionStore as _};

    let upload = UploadId::new(upload_id);
    fixture
        .blobs
        .write_staged(&upload, offset, last)
        .await
        .expect("the stage takes the range");
    let recorded = fixture
        .uploads
        .record_range(
            &upload,
            CommittedRange {
                start: offset,
                end: offset + last.len() as u64,
                accepted_at: fixture.clock.now(),
            },
        )
        .await
        .expect("the store records the range")
        .expect("the session is live");
    assert!(recorded.is_full(), "the session is full");
    assert_eq!(
        recorded.status.as_str(),
        "uploading",
        "and nobody has claimed it"
    );
}

/// Run boot recovery over the fixture's stores, as a restarted process would before it binds:
/// the album recovery and the drop recovery, over the one listing of claims.
async fn recover_at_boot(
    fixture: &Fixture,
) -> (
    capsule_server::upload::finalize::Recovery,
    capsule_server::upload::finalize::Recovery,
) {
    use capsule_server::attestation::AttestationContext;
    use capsule_server::drop::DropContext;
    use capsule_server::upload::UploadContext;
    use kynos::di::Provides as _;

    let app = fixture.app();
    let upload: UploadContext = app.provide();
    let attestation: AttestationContext = app.provide();
    let drops: DropContext = app.provide();
    let stranded = upload
        .sessions()
        .claimed()
        .await
        .expect("the store lists its claims");
    let albums =
        capsule_server::upload::finalize::recover(&upload, &attestation, stranded.clone()).await;
    let deposits = capsule_server::drop::deposit::recover(&drops, stranded).await;
    (albums, deposits)
}

#[tokio::test]
async fn a_guest_who_disconnects_after_the_commit_still_has_their_drop_filed() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'd', 4096);
    let (id, upload_id) = open_drop(&fixture, &bearer, 60, &bytes).await;

    // The only chunk completes the drop and starts its deposit, and is answered at once; the
    // deposit is parked after its commit has landed, with nobody waiting on it — the guest's
    // browser went away between the commit and the inbox row.
    let hold = fixture.blobs.hold_commits();
    let answered = chunk_at(&fixture, &id, &upload_id, 0, &bytes).await;
    answered.assert_status(StatusCode::NO_CONTENT);
    answered.assert_header("x-capsule-upload-status", "waiting_for_processing");
    drop(answered);
    tokio::time::timeout(std::time::Duration::from_secs(10), hold.entered.notified())
        .await
        .expect("the detached deposit reaches its commit");
    assert_eq!(
        fixture.blobs.staged_len_for_test(&upload_id).await,
        None,
        "the commit landed before the request went away"
    );
    hold.release.add_permits(1);

    // The deposit the request started finishes without it.
    assert_eq!(terminal_status(&fixture, &upload_id).await, "completed");
    assert_one_drop(&fixture, &bearer, &bytes).await;

    // The guest's resend finds a finished drop and files nothing twice.
    chunk_at(&fixture, &id, &upload_id, 0, &bytes)
        .await
        .assert_status(StatusCode::CONFLICT);
    assert_one_drop(&fixture, &bearer, &bytes).await;
}

#[tokio::test]
async fn a_full_drop_nobody_deposited_is_deposited_by_the_replay_of_its_last_chunk() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let first = payload(b'r', 4096);
    let last = payload(b's', 4096);
    let both: Vec<u8> = first.iter().chain(last.iter()).copied().collect();
    let (id, upload_id) = open_drop(&fixture, &bearer, 61, &both).await;
    chunk_at(&fixture, &id, &upload_id, 0, &first)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    record_without_depositing(&fixture, &upload_id, 4096, &last).await;
    assert!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .is_empty(),
        "nothing filed the drop"
    );

    let replay = chunk_at(&fixture, &id, &upload_id, 4096, &last).await;
    replay.assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        replay.header("x-capsule-offset"),
        Some("8192"),
        "the replay is answered with the offset its chunk reached"
    );
    assert_eq!(terminal_status(&fixture, &upload_id).await, "completed");
    assert_one_drop(&fixture, &bearer, &both).await;
}

/// Run the boot pass over full, unclaimed sessions, as a restarted process does: one listing,
/// the album finisher and the drop finisher.
async fn finish_unclaimed_at_boot(
    fixture: &Fixture,
) -> (
    capsule_server::upload::finalize::Recovery,
    capsule_server::upload::finalize::Recovery,
) {
    use capsule_server::attestation::AttestationContext;
    use capsule_server::drop::DropContext;
    use capsule_server::upload::UploadContext;
    use kynos::di::Provides as _;

    let app = fixture.app();
    let upload: UploadContext = app.provide();
    let attestation: AttestationContext = app.provide();
    let drops: DropContext = app.provide();
    let full = capsule_server::upload::finalize::full_unclaimed(upload.sessions())
        .await
        .expect("the store lists its sessions");
    let albums =
        capsule_server::upload::finalize::finish_unclaimed(&upload, &attestation, full.clone())
            .await;
    let deposits = capsule_server::drop::deposit::finish_unclaimed(&drops, full).await;
    (albums, deposits)
}

#[tokio::test]
async fn a_full_drop_whose_process_died_before_its_claim_is_deposited_at_boot() {
    use capsule_server::store::UploadId;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let first = payload(b'u', 4096);
    let last = payload(b'v', 4096);
    let both: Vec<u8> = first.iter().chain(last.iter()).copied().collect();
    let (id, upload_id) = open_drop(&fixture, &bearer, 63, &both).await;
    chunk_at(&fixture, &id, &upload_id, 0, &first)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    record_without_depositing(&fixture, &upload_id, 4096, &last).await;
    // A second drop still short of its size: a guest's transfer in progress, not a finish.
    let pending = payload(b'w', 8192);
    let (_, in_progress) = open_drop(&fixture, &bearer, 64, &pending).await;

    // No guest replays a chunk: the next boot is what files the drop.
    let (albums, deposits) = finish_unclaimed_at_boot(&fixture).await;
    assert_eq!(
        albums,
        capsule_server::upload::finalize::Recovery::default(),
        "the album finisher leaves a drop alone"
    );
    assert_eq!(
        deposits
            .completed
            .iter()
            .map(UploadId::as_str)
            .collect::<Vec<_>>(),
        vec![upload_id.as_str()],
        "{deposits:?}"
    );
    assert!(deposits.failed.is_empty(), "{deposits:?}");
    assert_eq!(terminal_status(&fixture, &upload_id).await, "completed");
    assert_one_drop(&fixture, &bearer, &both).await;
    assert!(
        !fixture
            .uploads
            .read_for_test(&in_progress)
            .await
            .expect("the transfer is live")
            .status
            .is_terminal(),
        "a drop still short of its size is left to its guest"
    );

    // A second boot finds nothing to finish, and files nothing twice.
    let (albums, deposits) = finish_unclaimed_at_boot(&fixture).await;
    assert_eq!(
        (albums, deposits),
        Default::default(),
        "nothing is left full and unclaimed"
    );
    assert_one_drop(&fixture, &bearer, &both).await;
}

#[tokio::test]
async fn a_drop_deposit_whose_process_died_is_recovered_at_boot_and_never_finalized_as_an_album_upload()
 {
    use capsule_server::blob::BlobStore as _;
    use capsule_server::store::UploadId;

    for committed in [false, true] {
        let fixture = Fixture::working();
        let bearer = fixture.bearer().await;
        let first = payload(b'b', 4096);
        let last = payload(b'c', 4096);
        let both: Vec<u8> = first.iter().chain(last.iter()).copied().collect();
        let (id, upload_id) = open_drop(&fixture, &bearer, 62, &both).await;
        chunk_at(&fixture, &id, &upload_id, 0, &first)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        // Full and claimed, and — when `committed` — already at its address: the session a
        // process that died mid-deposit leaves.
        record_without_depositing(&fixture, &upload_id, 4096, &last).await;
        fixture.uploads.claim_for_test(&upload_id).await;
        if committed {
            let address = ContentAddress::parse(&checksum(&both)).expect("an address");
            fixture
                .blobs
                .commit(&UploadId::new(&upload_id), &address)
                .await
                .expect("the stage commits");
        }

        let (albums, deposits) = recover_at_boot(&fixture).await;
        assert_eq!(
            albums,
            capsule_server::upload::finalize::Recovery::default(),
            "the album recovery leaves a drop's claim alone (committed: {committed})"
        );
        assert_eq!(
            deposits
                .completed
                .iter()
                .map(UploadId::as_str)
                .collect::<Vec<_>>(),
            vec![upload_id.as_str()],
            "the drop recovery files it (committed: {committed}): {deposits:?}"
        );
        assert!(deposits.failed.is_empty(), "{deposits:?}");
        assert_eq!(terminal_status(&fixture, &upload_id).await, "completed");
        assert_one_drop(&fixture, &bearer, &both).await;

        // A second boot finds nothing left to recover.
        let (albums, deposits) = recover_at_boot(&fixture).await;
        assert_eq!(
            albums,
            capsule_server::upload::finalize::Recovery::default()
        );
        assert_eq!(
            deposits,
            capsule_server::upload::finalize::Recovery::default()
        );
    }
}

/// A deposit resumed after its commit flushes the blob it finds before the drop is filed.
#[tokio::test]
async fn a_recovered_deposit_whose_blob_cannot_be_flushed_files_nothing() {
    use capsule_server::blob::BlobStore as _;
    use capsule_server::store::UploadId;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'f', 4096);
    let (id, upload_id) = open_drop(&fixture, &bearer, 63, &bytes).await;
    record_without_depositing(&fixture, &upload_id, 0, &bytes).await;
    fixture.uploads.claim_for_test(&upload_id).await;
    let address = ContentAddress::parse(&checksum(&bytes)).expect("an address");
    fixture
        .blobs
        .commit(&UploadId::new(&upload_id), &address)
        .await
        .expect("the stage commits");
    fixture.blobs.fail_flush_of(address.as_str());

    let (_, deposits) = recover_at_boot(&fixture).await;
    assert_eq!(deposits.failed.len(), 1, "{deposits:?}");
    let refused = probed(&fixture, &id, &upload_id).await;
    assert_eq!(refused["status"], "failed_processing");
    assert_eq!(refused["error_code"], "error.upload.storage_failed");
    assert_eq!(link_totals(&fixture, &id).await, (0, 0));
}

/// A guest's bytes are hashed on the blocking pool too, on arrival and at the deposit (#1377).
#[tokio::test]
async fn a_guest_chunk_and_its_deposit_wait_for_a_hashing_thread() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (first, last) = (payload(b'b', 65_536), payload(b'c', 65_536));
    let both: Vec<u8> = first.iter().chain(last.iter()).copied().collect();
    let (id, upload_id) = open_drop(&fixture, &bearer, 63, &both).await;
    let other = || async { drop(inbox(&fixture, &bearer).await) };

    support::NoHashing::begin()
        .await
        .stalls(chunk_at(&fixture, &id, &upload_id, 0, &first), other())
        .await
        .assert_status(StatusCode::NO_CONTENT);

    record_without_depositing(&fixture, &upload_id, 65_536, &last).await;
    fixture.uploads.claim_for_test(&upload_id).await;
    let (_, deposits) = support::NoHashing::begin()
        .await
        .stalls(Box::pin(recover_at_boot(&fixture)), other())
        .await;
    assert_eq!(deposits.completed.len(), 1, "{deposits:?}");
    assert_one_drop(&fixture, &bearer, &both).await;
}

/// A deposit that filed its drop and then lost the status write is not failed: the drop landed.
/// The claim is left for boot recovery, which finds the drop filed and completes the session
/// without filing it twice.
#[tokio::test]
async fn a_filed_drop_whose_status_write_was_lost_is_completed_at_boot_not_failed() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'w', 4096);
    let (id, upload_id) = open_drop(&fixture, &bearer, 65, &bytes).await;

    fixture.uploads.refuse_status_writes(true);
    let refused_before = fixture.uploads.refused_status_writes();
    // The chunk is answered once the deposit is started; the deposit loses its status write
    // later, detached, and that refused write is the last thing it does.
    chunk_at(&fixture, &id, &upload_id, 0, &bytes)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while fixture.uploads.refused_status_writes() == refused_before {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the detached deposit reaches its status write");
    fixture.uploads.refuse_status_writes(false);
    assert_eq!(
        fixture
            .uploads
            .read_for_test(&upload_id)
            .await
            .expect("the session is live")
            .status
            .as_str(),
        "waiting_for_processing",
        "the claim outlived its depositor"
    );
    assert_one_drop(&fixture, &bearer, &bytes).await;

    let (albums, deposits) = recover_at_boot(&fixture).await;
    assert_eq!(
        albums,
        capsule_server::upload::finalize::Recovery::default()
    );
    assert_eq!(deposits.completed.len(), 1, "{deposits:?}");
    assert!(deposits.failed.is_empty(), "{deposits:?}");
    assert_eq!(terminal_status(&fixture, &upload_id).await, "completed");
    assert_one_drop(&fixture, &bearer, &bytes).await;
}

/// The link's file and byte totals.
async fn link_totals(fixture: &Fixture, id: &str) -> (u32, u64) {
    use capsule_server::drop::DropStore as _;

    let link = fixture
        .dropstore
        .resolve(id)
        .await
        .expect("the drop store answers")
        .expect("the link is provisioned");
    (link.used_files, link.used_bytes)
}

/// A filing whose statement committed but whose answer was lost is a filed drop: the guest is
/// told it landed, the session completes, and the link keeps the reservation the drop spent —
/// a `500` here would send the guest to upload it a second time.
#[tokio::test]
async fn a_filing_whose_answer_was_lost_is_a_filed_drop_not_a_failed_one() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'l', 4096);
    let (id, upload_id) = open_drop(&fixture, &bearer, 66, &bytes).await;

    fixture
        .dropstore
        .fault_next_file(support::FileFault::AnswerLost);
    chunk_at(&fixture, &id, &upload_id, 0, &bytes)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(terminal_status(&fixture, &upload_id).await, "completed");
    assert_one_drop(&fixture, &bearer, &bytes).await;
    assert_eq!(
        link_totals(&fixture, &id).await,
        (1, 4096),
        "a drop that landed keeps its reservation"
    );
}

/// A filing that really did not happen is the failure it reports: the session is terminal, the
/// inbox is empty, and the link gets its reservation back.
#[tokio::test]
async fn a_filing_that_did_not_happen_fails_the_drop_and_gives_the_link_back() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'n', 4096);
    let (id, upload_id) = open_drop(&fixture, &bearer, 67, &bytes).await;

    fixture
        .dropstore
        .fault_next_file(support::FileFault::Refused);
    // The chunk landed; the deposit it started fails later, and no request waits to hear it.
    let answered = chunk_at(&fixture, &id, &upload_id, 0, &bytes).await;
    answered.assert_status(StatusCode::NO_CONTENT);
    answered.assert_header("x-capsule-upload-status", "waiting_for_processing");
    assert_eq!(
        terminal_status(&fixture, &upload_id).await,
        "failed_processing"
    );
    assert!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .is_empty()
    );
    assert_eq!(link_totals(&fixture, &id).await, (0, 0));
}

/// The link owner holds a drop's session as its uploader, but the album surface is not where a
/// drop finishes: a chunk sent there is answered as an unknown session, writes nothing, and the
/// guest's own chunk still deposits the drop.
#[tokio::test]
async fn a_drop_session_is_unknown_to_the_album_chunk_path() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'a', 4096);
    let (id, upload_id) = open_drop(&fixture, &bearer, 64, &bytes).await;

    let refused = fixture.chunk(&upload_id, 0, &bytes, &bearer).send().await;
    refused.assert_status(StatusCode::NOT_FOUND);
    assert_eq!(
        refused.json::<Value>()["code"],
        "error.upload.session_not_found"
    );
    assert_eq!(
        fixture.blobs.staged_len_for_test(&upload_id).await,
        Some(0),
        "nothing landed on the drop's stage"
    );

    chunk_at(&fixture, &id, &upload_id, 0, &bytes)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(terminal_status(&fixture, &upload_id).await, "completed");
    assert_one_drop(&fixture, &bearer, &bytes).await;
}

#[tokio::test]
async fn a_drop_whose_bytes_are_not_its_declared_hash_is_refused_and_gives_the_link_back() {
    use capsule_server::drop::DropStore as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let declared = payload(b'h', 4096);
    let sent = payload(b'x', 4096);
    let (id, upload_id) = open_drop(&fixture, &bearer, 63, &declared).await;
    let charged = fixture
        .dropstore
        .resolve(&id)
        .await
        .expect("the drop store answers")
        .expect("the link is provisioned");
    assert_eq!(charged.used_files, 1, "opening the drop reserved a file");

    // Each chunk is its own checksum, so the chunk lands; the whole is not the declared blob,
    // which the detached deposit finds after the chunk is answered.
    chunk_at(&fixture, &id, &upload_id, 0, &sent)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        terminal_status(&fixture, &upload_id).await,
        "failed_processing"
    );

    let declared_address = ContentAddress::parse(&checksum(&declared)).expect("an address");
    let sent_address = ContentAddress::parse(&checksum(&sent)).expect("an address");
    assert!(
        fixture
            .blobs
            .stat(&declared_address)
            .await
            .expect("stat")
            .is_none(),
        "nothing was placed at the address the guest declared"
    );
    assert!(
        fixture
            .blobs
            .stat(&sent_address)
            .await
            .expect("stat")
            .is_none(),
        "nor anywhere else"
    );
    assert_eq!(fixture.blobs.staged_len_for_test(&upload_id).await, None);
    assert!(
        inbox(&fixture, &bearer).await["drops"]
            .as_array()
            .expect("drops")
            .is_empty(),
        "a refused drop files nothing"
    );
    let refunded = fixture
        .dropstore
        .resolve(&id)
        .await
        .expect("the drop store answers")
        .expect("the link is provisioned");
    assert_eq!(
        (refunded.used_files, refunded.used_bytes),
        (0, 0),
        "a drop that never landed does not spend the link"
    );
}

// ===========================================================================================
// The status probe
// ===========================================================================================

/// Probe `upload_id`'s status through link `id`, returning the response unasserted.
async fn probe(fixture: &Fixture, id: &str, upload_id: &str) -> kynos::test::TestResponse {
    fixture
        .client
        .get(&format!("/d/{id}/{upload_id}"))
        .header("accept", "application/json")
        .send()
        .await
}

/// Probe, asserting a `200`, and return the body.
async fn probed(fixture: &Fixture, id: &str, upload_id: &str) -> Value {
    let response = probe(fixture, id, upload_id).await;
    response.assert_status(StatusCode::OK);
    response.json()
}

/// The guest reads the deposit the completing chunk started while its re-hash is parked, and
/// reads it filed once the disk answers — no request ever waited on the re-hash.
#[tokio::test]
async fn a_guest_reads_a_held_deposit_as_waiting_and_then_as_filed() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let first = payload(b'p', 4096);
    let last = payload(b'q', 4096);
    let both: Vec<u8> = first.iter().chain(last.iter()).copied().collect();
    let (id, upload_id) = open_drop(&fixture, &bearer, 70, &both).await;

    let opened = probed(&fixture, &id, &upload_id).await;
    assert_eq!(opened["status"], "pending");
    assert_eq!(opened["received_bytes"], 0);
    assert_eq!(opened["total_size"], both.len());
    assert!(opened.get("error_code").is_none(), "{opened}");

    chunk_at(&fixture, &id, &upload_id, 0, &first)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let halfway = probed(&fixture, &id, &upload_id).await;
    assert_eq!(halfway["status"], "uploading");
    assert_eq!(halfway["received_bytes"], 4096);

    // Every read of the stage parks: the deposit's re-hash is as slow as the test needs.
    let hold = fixture.blobs.hold_staged_reads();
    let bound = std::time::Duration::from_secs(5);
    let answered = tokio::time::timeout(bound, chunk_at(&fixture, &id, &upload_id, 4096, &last))
        .await
        .expect("the completing chunk is answered while the re-hash is parked");
    answered.assert_status(StatusCode::NO_CONTENT);
    answered.assert_header("x-capsule-upload-status", "waiting_for_processing");
    tokio::time::timeout(bound, hold.entered.notified())
        .await
        .expect("the detached deposit reached its re-hash");

    let waiting = tokio::time::timeout(bound, probed(&fixture, &id, &upload_id))
        .await
        .expect("the probe is answered while the re-hash is parked");
    assert_eq!(waiting["status"], "waiting_for_processing");
    assert_eq!(waiting["received_bytes"], both.len());
    assert!(waiting.get("error_code").is_none(), "{waiting}");

    // One permit is enough: each parked read gives it back as it goes on.
    hold.release.add_permits(1);
    assert_eq!(terminal_status(&fixture, &upload_id).await, "completed");
    let filed = probed(&fixture, &id, &upload_id).await;
    assert_eq!(filed["status"], "completed");
    assert!(filed.get("error_code").is_none(), "{filed}");
    assert_one_drop(&fixture, &bearer, &both).await;
}

/// A deposit that refuses the bytes is read as refused, with the code that says why, and the
/// link has its reservation back — the guest can drop again without spending a file.
#[tokio::test]
async fn a_guest_reads_a_refused_deposit_with_its_code() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let declared = payload(b'h', 4096);
    let sent = payload(b'x', 4096);
    let (id, upload_id) = open_drop(&fixture, &bearer, 71, &declared).await;

    let hold = fixture.blobs.hold_staged_reads();
    let bound = std::time::Duration::from_secs(5);
    chunk_at(&fixture, &id, &upload_id, 0, &sent)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    tokio::time::timeout(bound, hold.entered.notified())
        .await
        .expect("the detached deposit reached its re-hash");
    let waiting = probed(&fixture, &id, &upload_id).await;
    assert_eq!(waiting["status"], "waiting_for_processing");
    assert!(waiting.get("error_code").is_none(), "{waiting}");

    hold.release.add_permits(1);
    assert_eq!(
        terminal_status(&fixture, &upload_id).await,
        "failed_processing"
    );
    let refused = probed(&fixture, &id, &upload_id).await;
    assert_eq!(refused["status"], "failed_processing");
    assert_eq!(refused["error_code"], "error.upload.content_hash_mismatch");
    assert_eq!(link_totals(&fixture, &id).await, (0, 0));
}

/// A deposit that could not file the drop is read as refused under the drop surface's own code.
#[tokio::test]
async fn a_filing_that_did_not_happen_is_read_as_unavailable() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'u', 4096);
    let (id, upload_id) = open_drop(&fixture, &bearer, 72, &bytes).await;

    fixture
        .dropstore
        .fault_next_file(support::FileFault::Refused);
    chunk_at(&fixture, &id, &upload_id, 0, &bytes)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        terminal_status(&fixture, &upload_id).await,
        "failed_processing"
    );
    let refused = probed(&fixture, &id, &upload_id).await;
    assert_eq!(refused["status"], "failed_processing");
    assert_eq!(refused["error_code"], "error.drop.unavailable");
}

/// The probe is the chunk path's capability and no wider: anything but this link's own drop
/// session is the one `404`, so it says nothing about any other session.
#[tokio::test]
async fn the_probe_answers_one_404_for_everything_but_the_links_own_drop() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let bytes = payload(b'v', 4096);
    let (mine, upload_id) = open_drop(&fixture, &bearer, 73, &bytes).await;

    let stranger = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000fe")
        .await;
    let (theirs, their_upload) = open_drop(&fixture, &stranger, 74, &bytes).await;
    // The owner's own album upload shares the session store and is not a drop.
    let album_upload = fixture
        .open_session(&payload(b'w', 4096), "original", &bearer)
        .await;

    let not_found = [
        // Another account's link, naming my session.
        (theirs.clone(), upload_id.clone()),
        // My link, naming another account's session.
        (mine.clone(), their_upload.clone()),
        // My link, naming my own album upload.
        (mine.clone(), album_upload),
        // My link, naming no session.
        (
            mine.clone(),
            "01937b7c-0000-4000-8000-000000000000".to_owned(),
        ),
        // A link that was never provisioned.
        (opaque(75), upload_id.clone()),
        // Not an opaque id at all.
        ("not-an-opaque-id".to_owned(), upload_id.clone()),
    ];
    for (link, session) in &not_found {
        probe(&fixture, link, session)
            .await
            .assert_status(StatusCode::NOT_FOUND);
    }

    // A revoked link stops answering for its sessions, as it stops taking their chunks.
    probed(&fixture, &theirs, &their_upload).await;
    fixture
        .client
        .delete(&format!("/v1/drops/links/{theirs}"))
        .header("authorization", &stranger)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    probe(&fixture, &theirs, &their_upload)
        .await
        .assert_status(StatusCode::NOT_FOUND);
    // And mine still answers.
    assert_eq!(
        probed(&fixture, &mine, &upload_id).await["status"],
        "pending"
    );
}

// ===========================================================================================
// The link owner's quota (#1629)
// ===========================================================================================

/// Thresholds one 8 KiB drop fits under and two do not.
fn one_drop() -> QuotaLimits {
    QuotaLimits::new(4096, 12_288, capsule_server::quota::DEFAULT_GRACE_WINDOW)
}

/// What the link's owner is charged.
async fn charged(fixture: &Fixture) -> u64 {
    fixture
        .quotas
        .usage(&user())
        .await
        .expect("the ledger answers")
        .used
}

#[tokio::test]
async fn concurrent_drops_cannot_pass_the_owners_limit() {
    let fixture = Fixture::with_quota(one_drop());
    let bearer = fixture.bearer().await;
    let (id, first) = open_drop(&fixture, &bearer, 1, &payload(b'a', 8192)).await;
    assert_eq!(
        charged(&fixture).await,
        8192,
        "the declared size is charged before a byte arrives"
    );

    // Neither drop has landed, so a check of what is stored would admit this one.
    let refused = create_drop(&fixture, &id, &payload(b'b', 8192), StatusCode::FORBIDDEN).await;
    assert_eq!(refused["code"], "error.quota.exceeded");
    assert_eq!(
        link_totals(&fixture, &id).await,
        (1, 8192),
        "the refused drop gave the link its caps back"
    );

    send(
        &fixture,
        &id,
        &first,
        &payload(b'a', 8192),
        StatusCode::NO_CONTENT,
    )
    .await;
    assert_eq!(terminal_status(&fixture, &first).await, "completed");
    assert_eq!(charged(&fixture).await, 8192, "a filed drop stays charged");
    fixture.clock.advance(SignedDuration::from_hours(48));
    sweep_reservations(&fixture).await;
    assert_eq!(
        charged(&fixture).await,
        8192,
        "its charge was settled, so no sweep gives it back"
    );
}

#[tokio::test]
async fn a_refused_or_expired_drop_gives_the_owner_the_charge_back() {
    let fixture = Fixture::with_quota(one_drop());
    let bearer = fixture.bearer().await;

    // Bytes that are not the declared ones: the deposit refuses them.
    let declared = payload(b'c', 8192);
    let (id, upload) = open_drop(&fixture, &bearer, 1, &declared).await;
    send(
        &fixture,
        &id,
        &upload,
        &payload(b'd', 8192),
        StatusCode::NO_CONTENT,
    )
    .await;
    assert_eq!(
        terminal_status(&fixture, &upload).await,
        "failed_processing"
    );
    assert_eq!(charged(&fixture).await, 0, "a refused drop costs nothing");

    // A guest who never sends a byte.
    create_drop(&fixture, &id, &declared, StatusCode::CREATED).await;
    assert_eq!(charged(&fixture).await, 8192);
    fixture.clock.advance(SignedDuration::from_hours(48));
    sweep_reservations(&fixture).await;
    assert_eq!(charged(&fixture).await, 0, "nor does one that expired");
}

/// I10: a drop its guest never finished gives the link its file and bytes back, and leaves no
/// stage, in a server that does not restart.
#[tokio::test]
async fn an_expired_drop_gives_its_link_the_caps_back() {
    use capsule_server::blob::BlobStore as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, _) = open_drop(&fixture, &bearer, 1, &payload(b'e', 8192)).await;
    assert_eq!(link_totals(&fixture, &id).await, (1, 8192));

    let mut upkeep = fixture.upkeep();
    fixture.clock.advance(SignedDuration::from_hours(48));
    upkeep.pass().await;
    fixture.clock.advance(SignedDuration::from_mins(10));
    upkeep.pass().await;
    assert_eq!(link_totals(&fixture, &id).await, (0, 0));
    assert!(fixture.blobs.staged().await.expect("listed").is_empty());
}

#[tokio::test]
async fn an_adopted_drop_is_charged_once() {
    let fixture = Fixture::with_quota(one_drop());
    let bearer = fixture.bearer().await;
    let (drop_id, bytes, manifest) = pending_drop(&fixture, &bearer).await;
    let charge = charged(&fixture).await;
    assert_ne!(charge, 0);

    adopt(
        &fixture,
        &bearer,
        &drop_id,
        &bytes,
        &manifest["manifest_envelope"],
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        charged(&fixture).await,
        charge,
        "the adopted bytes are the ones the drop was charged for"
    );
}

/// Run the reservation sweep over the fixture's stores at its clock's now.
async fn sweep_reservations(fixture: &Fixture) {
    capsule_server::upload::reservation::ReservationSweep::new(
        fixture.quotas.clone(),
        fixture.blobs.clone(),
        fixture.uploads.clone(),
        one_drop(),
    )
    .sweep(fixture.clock.now())
    .await
    .expect("the sweep answers");
}
