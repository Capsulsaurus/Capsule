//! Share links, end to end.
//!
//! The case that carries the acceptance is `a_link_cannot_be_walked_into_a_blob_it_does_not_name`.
//! design/share-links.md asks the serve path to apply the boundary-crossing privacy strip, and
//! a key-free server cannot — the metadata is ciphertext sealed under material the server does
//! not hold. What it *can* enforce is the property that makes the client's strip stick: a link
//! reaches the addresses its record enumerates and nothing else. That is the assertion.
//!
//! The other load-bearing case is `every_refusal_on_the_public_path_is_one_answer`: not found,
//! revoked, expired, malformed and out-of-scope must be byte-identical, because the opaque id
//! is the entire credential and anything that distinguishes them is an enumeration oracle.

mod support;

use std::net::SocketAddr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::encryption::StreamId;
use capsule_server::blob::{BlobStore, ContentAddress};
use capsule_server::client_addr::ProxyTrust;
use capsule_server::counter::{CounterKey, budgets};
use capsule_server::index::{AssetIndex as _, BlobRecord, PendingAsset};
use capsule_server::store::{AssetId, BlobRole};
use jiff::{SignedDuration, Timestamp};
use kynos::http::StatusCode;
use kynos::test::TestClient;
use serde_json::{Value, json};
use support::{Fixture, payload};

/// A well-formed opaque id with letters in it.
fn opaque(tag: u8) -> String {
    format!(
        "{:032x}",
        u128::from(tag) | 0xabcd_ef01_2345_6789_abcd_ef01_2345_0000
    )
}

/// Put `bytes` in the store and return their address.
async fn store(fixture: &Fixture, bytes: &[u8]) -> ContentAddress {
    let address = ContentAddress::parse(&support::checksum(bytes)).expect("a content address");
    fixture
        .blobs
        .put(&address, bytes)
        .await
        .expect("the blob store accepts");
    address
}

/// Put `bytes` in the store as the original of the published asset `asset` of the fixture's owner,
/// and return their address. A link serves no blob that no asset holds.
async fn original_of(fixture: &Fixture, asset: &str, bytes: &[u8]) -> ContentAddress {
    let asset_id = AssetId::new(asset);
    fixture
        .index
        .reserve(PendingAsset {
            created_by: capsule_server::store::UserId::new(support::owner().as_str()),
            asset_id: asset_id.clone(),
            owner_id: support::owner(),
            album_id: support::album(),
            protocol_version: support::PROTOCOL_VERSION.to_owned(),
            crypto_suite_id: 1,
            created_at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index reserves");
    let (provenance, metadata) = (format!("{asset}-provenance"), format!("{asset}-metadata"));
    for (role, held) in [
        (BlobRole::Provenance, provenance.as_bytes()),
        (BlobRole::Metadata, metadata.as_bytes()),
        (BlobRole::Original, bytes),
    ] {
        let record = BlobRecord {
            role,
            address: store(fixture, held).await,
            size: held.len() as u64,
            manifest_sha256: None,
            named: None,
            amk_version: None,
            finalized_at: Timestamp::UNIX_EPOCH,
        };
        fixture
            .index
            .record_blob(&asset_id, record)
            .await
            .expect("the index records");
    }
    address_of(bytes)
}

/// Issue a link over the wire.
async fn issue(fixture: &Fixture, bearer: &str, body: &Value, expect: StatusCode) -> Value {
    fixture
        .client
        .post("/v1/shares")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .json(body)
        .send()
        .await
        .assert_status(expect)
        .json()
}

/// The address `bytes` would be stored under, without storing them.
fn address_of(bytes: &[u8]) -> ContentAddress {
    ContentAddress::parse(&support::checksum(bytes)).expect("a content address")
}

/// A link over one metadata record and one original.
///
/// The original is put straight into the store and the index, standing in for an upload. The record
/// travels in the issue request, as a client sends it (#653).
async fn live_link(
    fixture: &Fixture,
    bearer: &str,
    tag: u8,
) -> (String, ContentAddress, ContentAddress) {
    let record = payload(b'm', 64);
    let metadata = address_of(&record);
    let original = original_of(fixture, &format!("shared-{tag}"), &payload(b'o', 512)).await;
    let id = opaque(tag);
    issue(
        fixture,
        bearer,
        &json!({
            "opaque_id": id,
            "metadata_hash": metadata.as_str(),
            "serves": [metadata.as_str(), original.as_str()],
            "metadata_blob": BASE64.encode(&record),
        }),
        StatusCode::CREATED,
    )
    .await;
    (id, metadata, original)
}

/// Fetch a share record with no credential.
async fn fetch(fixture: &Fixture, path: &str, expect: StatusCode) -> kynos::test::TestResponse {
    let response = fixture
        .client
        .get(path)
        .header("accept", "application/json")
        .send()
        .await;
    response.assert_status(expect);
    response
}

#[tokio::test]
async fn a_live_link_serves_its_metadata_and_its_blobs_without_a_credential() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, metadata, original) = live_link(&fixture, &bearer, 1).await;

    let body: Value = fetch(&fixture, &format!("/s/{id}"), StatusCode::OK)
        .await
        .json();
    assert_eq!(body["metadata_hash"], metadata.as_str());
    assert_eq!(body["passphrase_protected"], false);
    assert!(
        body.as_object().expect("an object").len() == 2,
        "the record discloses the metadata address and whether a passphrase is needed — nothing \
         about the owner, the album, the scope or the expiry: {body}"
    );

    let bytes = fetch(
        &fixture,
        &format!("/s/{id}/blob/{original}"),
        StatusCode::OK,
    )
    .await;
    assert_eq!(bytes.bytes().as_ref(), payload(b'o', 512).as_slice());
}

/// The owner's `share_link.served` events, newest first, read past the HTTP surface.
async fn link_served(fixture: &Fixture) -> Vec<capsule_server::activity::ActivityEvent> {
    use capsule_server::activity::{ActivityKind, ActivityStore as _};

    fixture.activity_settled().await;
    fixture
        .activity
        .recent(&support::user(), jiff::Timestamp::MIN, 1_000)
        .await
        .expect("the in-memory log reads")
        .into_iter()
        .filter(|event| event.kind == ActivityKind::ShareLinkServed)
        .collect()
}

#[tokio::test]
async fn serving_a_links_blobs_leaves_one_event_per_window_naming_the_link_only() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, metadata, original) = live_link(&fixture, &bearer, 7).await;

    // Opening the link, and a revalidation, send none of its blobs.
    fetch(&fixture, &format!("/s/{id}"), StatusCode::OK).await;
    fixture
        .client
        .get(&format!("/s/{id}/blob/{original}"))
        .header("if-none-match", &format!("\"{original}\""))
        .send()
        .await
        .assert_status(StatusCode::NOT_MODIFIED);
    assert!(link_served(&fixture).await.is_empty());

    for path in [&metadata, &original, &original, &metadata] {
        fetch(&fixture, &format!("/s/{id}/blob/{path}"), StatusCode::OK).await;
    }
    let events = link_served(&fixture).await;
    assert_eq!(events.len(), 1, "four blobs in one window are one event");
    assert_eq!(events[0].subject.as_deref(), Some(id.as_str()));
    assert_eq!(events[0].session_id, None);
    for address in [&metadata, &original] {
        assert!(
            !format!("{:?}", events[0]).contains(address.as_str()),
            "the event carries no content address"
        );
    }

    // A second link has a window of its own, and the next window writes the first again.
    let (other, _, other_original) = live_link(&fixture, &bearer, 8).await;
    fetch(
        &fixture,
        &format!("/s/{other}/blob/{other_original}"),
        StatusCode::OK,
    )
    .await;
    fixture
        .clock
        .advance(capsule_server::activity::DETACHED_COALESCE_WINDOW);
    fetch(
        &fixture,
        &format!("/s/{id}/blob/{original}"),
        StatusCode::OK,
    )
    .await;
    let subjects: Vec<Option<String>> = link_served(&fixture)
        .await
        .into_iter()
        .map(|event| event.subject)
        .collect();
    assert_eq!(subjects, [Some(id.clone()), Some(other), Some(id)]);
}

/// Lowercase hex, the encoding the browser surface takes its URL components in.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// #614, end to end: a link built by the issuer's own `publish_share`, registered through
/// `POST /v1/shares`, served by the three public routes, and opened through the very
/// `capsule-wasm` entry points the browser viewer calls — the metadata record, then the scope
/// (from the record for a link-only link, from `wrapped-secret` for a passphrase link), then every
/// covered asset's ciphertext. Before #614 the viewer read a shape no server produced, so this
/// sequence could not complete for any link.
#[tokio::test]
async fn a_published_link_opens_through_the_browser_surface_from_what_the_server_serves() {
    use capsule_core::crypto::encryption::{NONCE_PREFIX_LEN, encrypt_asset_vec_with_prefix};
    use capsule_core::crypto::hash::hash_bytes;
    use capsule_core::crypto::primitives::Argon2Params;
    use capsule_core::sharing::{
        LinkKeys, ScopeKind, ScopeMaterial, SharedAsset, encapsulate_scope, generate_opaque_id,
        publish_share,
    };

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let fast = Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let plaintext = payload(b'p', 5000);

    // An album of two shared without a passphrase, and a single asset shared behind one. Between
    // them: both scope kinds, and both places a scope can travel.
    let cases = [
        (ScopeKind::Album, None, vec![0x3C_u8, 0x6B]),
        (
            ScopeKind::Asset,
            Some("correct horse battery staple"),
            vec![0x42],
        ),
    ];

    for (kind, passphrase, assets) in cases {
        let mut shared = Vec::new();
        let mut material = ScopeMaterial {
            kind,
            file_keys: std::collections::BTreeMap::new(),
        };
        for tag in assets {
            let asset_id = uuid::Uuid::now_v7();
            let (key, nonce_prefix) = ([tag; 32], [tag; NONCE_PREFIX_LEN]);
            let (_, ciphertext) = encrypt_asset_vec_with_prefix(
                &key,
                StreamId::without_epoch(nonce_prefix),
                &plaintext,
            );
            original_of(&fixture, &asset_id.to_string(), &ciphertext).await;
            material.file_keys.insert(asset_id, key.into());
            shared.push(SharedAsset {
                asset_id,
                content_hash: hash_bytes(&ciphertext),
                content_type: "image/png".to_owned(),
                size: plaintext.len() as u64,
                key_epoch: 0,
                nonce_prefix,
                sidecar: None,
            });
        }

        // The issuer's side: encapsulate, publish, upload the record, register the link.
        let opaque_id = generate_opaque_id();
        let keys = LinkKeys::generate();
        let fragment = keys.fragment().to_hex();
        let wrapped = encapsulate_scope(&material, &keys.secret, &opaque_id, passphrase, fast)
            .expect("encapsulate");
        let publication =
            publish_share(&wrapped, &keys, &opaque_id, None, shared.clone()).expect("publish");
        let id = hex(&opaque_id);
        // The record crosses the wire in the issue request; nothing puts it in the store but
        // the server (#653).
        let mut body = json!({
            "opaque_id": id,
            "metadata_hash": publication.metadata_hash.to_hex(),
            "serves": publication.serves.iter().map(capsule_core::crypto::hash::Hash32::to_hex).collect::<Vec<_>>(),
            "metadata_blob": BASE64.encode(&publication.metadata_blob),
        });
        if let Some(secret) = &publication.wrapped_secret {
            body["wrapped_secret"] = json!(BASE64.encode(secret));
        }
        issue(&fixture, &bearer, &body, StatusCode::CREATED).await;

        // The viewer's side, with nothing but the URL.
        let served: Value = fetch(&fixture, &format!("/s/{id}"), StatusCode::OK)
            .await
            .json();
        assert_eq!(served["passphrase_protected"], passphrase.is_some());
        let metadata_hash = served["metadata_hash"].as_str().expect("a hash");
        let record = fetch(
            &fixture,
            &format!("/s/{id}/blob/{metadata_hash}"),
            StatusCode::OK,
        )
        .await;
        let view = capsule_wasm::open_share_metadata_wasm(record.bytes(), &id, &fragment)
            .expect("the served record opens with the URL alone");

        assert_eq!(view.needs_passphrase(), passphrase.is_some());
        let expected = if passphrase.is_some() {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        let secret = fetch(&fixture, &format!("/s/{id}/wrapped-secret"), expected).await;
        let scope = view
            .unlock(
                passphrase.map(|_| secret.bytes().to_vec()),
                passphrase.map(str::to_owned),
            )
            .expect("the scope opens");

        let listed = view.assets();
        assert_eq!(listed.len(), shared.len());
        for asset in listed {
            let ciphertext = fetch(
                &fixture,
                &format!("/s/{id}/blob/{}", asset.content_hash()),
                StatusCode::OK,
            )
            .await;
            let opened = scope
                .decrypt_blob(&asset.asset_id(), ciphertext.bytes())
                .expect("every covered asset decrypts");
            assert_eq!(opened, plaintext);
        }
    }
}

#[tokio::test]
async fn a_link_cannot_be_walked_into_a_blob_it_does_not_name() {
    // The enforceable half of the privacy strip. The server cannot redact ciphertext, so what
    // it guarantees instead is that a share reaches exactly the blobs the issuing client
    // prepared for the boundary crossing — never the album's unstripped metadata, even though
    // the same store holds it and the same server serves it elsewhere.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, _, _) = live_link(&fixture, &bearer, 1).await;

    let unstripped = store(&fixture, &payload(b'u', 128)).await;
    assert!(
        fixture
            .blobs
            .stat(&unstripped)
            .await
            .expect("stat")
            .is_some(),
        "the bytes are right there, which is what makes the refusal about the link rather than \
         about the store"
    );

    fetch(
        &fixture,
        &format!("/s/{id}/blob/{unstripped}"),
        StatusCode::NOT_FOUND,
    )
    .await;
}

#[tokio::test]
async fn every_refusal_on_the_public_path_is_one_answer() {
    // The opaque id is the entire credential, so anything that distinguishes these is an
    // enumeration oracle. Compared as whole bodies rather than by status, because a differing
    // `detail` would be just as much of a signal.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;

    // Expired.
    let record = payload(b'm', 64);
    let metadata = address_of(&record);
    let expired = opaque(2);
    issue(
        &fixture,
        &bearer,
        &json!({
            "opaque_id": expired,
            "metadata_hash": metadata.as_str(),
            "serves": [metadata.as_str()],
            "metadata_blob": BASE64.encode(&record),
            "expires_in": 1,
        }),
        StatusCode::CREATED,
    )
    .await;
    fixture.clock.advance(SignedDuration::from_hours(1));
    // The clock moved past the access token's own fifteen minutes, so the owner signs in again
    // before the operations that need a credential.
    let bearer = fixture.bearer().await;

    // Revoked.
    let (revoked, _, _) = live_link(&fixture, &bearer, 3).await;
    fixture
        .client
        .delete(&format!("/v1/shares/{revoked}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    // And a live link, for the out-of-scope blob case.
    let (live, _, _) = live_link(&fixture, &bearer, 4).await;
    let stranger = store(&fixture, &payload(b'x', 32)).await;

    let mut bodies = Vec::new();
    for path in [
        format!("/s/{}", opaque(9)),          // never existed
        format!("/s/{expired}"),              // expired
        format!("/s/{revoked}"),              // revoked
        "/s/not-an-opaque-id".to_owned(),     // malformed
        format!("/s/{live}/blob/{stranger}"), // a blob the link does not serve
        format!("/s/{}/wrapped-secret", opaque(9)),
    ] {
        let body: Value = fetch(&fixture, &path, StatusCode::NOT_FOUND).await.json();
        bodies.push(support::without_request_id(body));
    }

    for body in &bodies[1..] {
        assert_eq!(
            body, &bodies[0],
            "the public path's refusals must be byte-identical, and `410` must never appear: \
             {body}"
        );
    }
}

#[tokio::test]
async fn a_passphrase_protected_link_serves_the_wrapped_material_and_never_the_passphrase() {
    // The server is not in the password-trust path: it stores and returns wrapped bytes, and
    // unwrap is client-side. There is no request shape here that carries a passphrase, which is
    // what makes that structural rather than a promise.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let record = payload(b'm', 64);
    let metadata = address_of(&record);
    let wrapped = payload(b'w', 96);
    let id = opaque(5);

    issue(
        &fixture,
        &bearer,
        &json!({
            "opaque_id": id,
            "metadata_hash": metadata.as_str(),
            "serves": [metadata.as_str()],
            "metadata_blob": BASE64.encode(&record),
            "wrapped_secret": BASE64.encode(&wrapped),
        }),
        StatusCode::CREATED,
    )
    .await;

    let body: Value = fetch(&fixture, &format!("/s/{id}"), StatusCode::OK)
        .await
        .json();
    assert_eq!(body["passphrase_protected"], true);

    let served = fetch(&fixture, &format!("/s/{id}/wrapped-secret"), StatusCode::OK).await;
    assert_eq!(
        served.bytes().as_ref(),
        wrapped.as_slice(),
        "wrapped material is opaque and comes back byte for byte; a re-encoded wrap is one that \
         no longer opens"
    );
}

#[tokio::test]
async fn a_link_without_a_passphrase_has_no_wrapped_secret_to_serve() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, _, _) = live_link(&fixture, &bearer, 6).await;

    fetch(
        &fixture,
        &format!("/s/{id}/wrapped-secret"),
        StatusCode::NOT_FOUND,
    )
    .await;
}

#[tokio::test]
async fn revocation_takes_effect_immediately_and_is_only_the_owners() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, _, original) = live_link(&fixture, &bearer, 7).await;
    let stranger = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;

    // A stranger's revoke answers the same 204 — saying "there was nothing to revoke" would be
    // a lookup — and changes nothing.
    fixture
        .client
        .delete(&format!("/v1/shares/{id}"))
        .header("authorization", &stranger)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fetch(&fixture, &format!("/s/{id}"), StatusCode::OK).await;

    fixture
        .client
        .delete(&format!("/v1/shares/{id}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);

    fetch(&fixture, &format!("/s/{id}"), StatusCode::NOT_FOUND).await;
    fetch(
        &fixture,
        &format!("/s/{id}/blob/{original}"),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert!(
        fixture.blobs.stat(&original).await.expect("stat").is_some(),
        "revoking a link is a serving constraint; the owner's bytes stay"
    );
    // The owner's log holds the issue and the one revocation that changed something; the
    // stranger's indistinguishable `204` recorded nothing anywhere.
    assert_eq!(
        fixture.activity_kinds(&support::user()).await[..2],
        [
            capsule_server::activity::ActivityKind::ShareLinkRevoked,
            capsule_server::activity::ActivityKind::ShareLinkCreated
        ]
    );
    assert!(
        fixture
            .activity_kinds(&capsule_server::store::UserId::new(
                "01937b7c-0000-7000-8000-0000000000ff"
            ))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn a_held_opaque_id_cannot_be_reissued_and_the_refusal_is_one_answer() {
    // #553: every recipient of a link knows its opaque id. Were a re-issue a replace, any
    // account could take the link over and re-point it at its own blobs.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, metadata, original) = live_link(&fixture, &bearer, 8).await;
    let stranger = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;
    let record = payload(b'h', 64);
    let hostile = address_of(&record);
    let takeover = json!({
        "opaque_id": id,
        "metadata_hash": hostile.as_str(),
        "serves": [hostile.as_str()],
        "metadata_blob": BASE64.encode(&record),
    });

    let from_stranger = support::without_request_id(
        issue(&fixture, &stranger, &takeover, StatusCode::BAD_REQUEST).await,
    );
    let from_owner = support::without_request_id(
        issue(&fixture, &bearer, &takeover, StatusCode::BAD_REQUEST).await,
    );
    assert_eq!(
        from_stranger, from_owner,
        "the refusal must not say whose the id is"
    );
    assert_eq!(from_stranger["code"], "error.share.malformed");

    let body: Value = fetch(&fixture, &format!("/s/{id}"), StatusCode::OK)
        .await
        .json();
    assert_eq!(body["metadata_hash"], metadata.as_str());
    fetch(
        &fixture,
        &format!("/s/{id}/blob/{original}"),
        StatusCode::OK,
    )
    .await;
    fetch(
        &fixture,
        &format!("/s/{id}/blob/{hostile}"),
        StatusCode::NOT_FOUND,
    )
    .await;
}

#[tokio::test]
async fn an_unreachable_store_refuses_rather_than_answering_not_found() {
    // Fail-closed, and the one place this surface distinguishes anything: answering `404` here
    // would be indistinguishable from "revoked" to a client that would then stop retrying a
    // link that is perfectly good.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, _, _) = live_link(&fixture, &bearer, 8).await;
    fixture.shares.set_unavailable(true);

    let problem: Value = fetch(
        &fixture,
        &format!("/s/{id}"),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await
    .json();
    assert_eq!(problem["code"], "error.share.unavailable");
}

#[tokio::test]
async fn a_link_that_cannot_serve_its_own_metadata_is_refused_at_issue() {
    // Otherwise every viewer's first request is a 404 the owner has no way to diagnose.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let record = payload(b'm', 64);
    let metadata = address_of(&record);
    let other = store(&fixture, &payload(b'o', 64)).await;

    let problem = issue(
        &fixture,
        &bearer,
        &json!({
            "opaque_id": opaque(1),
            "metadata_hash": metadata.as_str(),
            "serves": [other.as_str()],
            "metadata_blob": BASE64.encode(&record),
        }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(problem["code"], "error.share.malformed");
}

/// #653: the server stores only the record `metadata_hash` names, within its bound.
#[tokio::test]
async fn a_metadata_record_that_is_not_the_named_one_is_refused_and_nothing_is_stored() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let record = payload(b'm', 64);
    let metadata = address_of(&record);
    let oversized = vec![0x5A; capsule_server::share::MAX_SHARE_METADATA_BYTES + 1];
    let oversized_address = address_of(&oversized);

    for (tag, hash, blob) in [
        // Another record's bytes under this one's address.
        (1, &metadata, BASE64.encode(payload(b'x', 64))),
        // Not base64 at all.
        (2, &metadata, "not base64!".to_owned()),
        // The right hash, and one byte past the bound.
        (3, &oversized_address, BASE64.encode(&oversized)),
    ] {
        let problem = issue(
            &fixture,
            &bearer,
            &json!({
                "opaque_id": opaque(tag),
                "metadata_hash": hash.as_str(),
                "serves": [hash.as_str()],
                "metadata_blob": blob,
            }),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(problem["code"], "error.share.malformed", "{problem}");
        assert!(
            fixture.blobs.stat(hash).await.expect("stat").is_none(),
            "a refused record must not reach the store"
        );
        fetch(
            &fixture,
            &format!("/s/{}", opaque(tag)),
            StatusCode::NOT_FOUND,
        )
        .await;
    }
}

/// #1372: a link's record is its own. One that names bytes the store holds for somebody else, or that
/// sends an asset's blob as its record, is refused, and nothing is charged or issued.
#[tokio::test]
async fn a_record_that_is_not_the_links_own_is_refused_at_issue() {
    use capsule_server::quota::QuotaStore as _;

    let fixture = Fixture::working();
    let owners = fixture.bearer().await;
    let strangers = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;
    let photo = payload(b'p', 64);
    let address = original_of(&fixture, "a-photo", &photo).await;
    let loose = store(&fixture, &payload(b'l', 64)).await;

    // Naming alone is no longer a request, whatever holds the bytes.
    for named in [&address, &loose] {
        issue(
            &fixture,
            &owners,
            &json!({
                "opaque_id": opaque(1),
                "metadata_hash": named.as_str(),
                "serves": [named.as_str()],
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    }
    // The owner and a stranger who came by the bytes get one answer.
    for bearer in [&owners, &strangers] {
        let problem = issue(
            &fixture,
            bearer,
            &json!({
                "opaque_id": opaque(1),
                "metadata_hash": address.as_str(),
                "serves": [address.as_str()],
                "metadata_blob": BASE64.encode(&photo),
            }),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(problem["code"], "error.share.malformed", "{problem}");
    }
    for user in [
        support::user().as_str(),
        "01937b7c-0000-7000-8000-0000000000ff",
    ] {
        let user = capsule_server::store::UserId::new(user);
        assert_eq!(fixture.quotas.usage(&user).await.expect("usage").used, 0);
    }
    fetch(
        &fixture,
        &format!("/s/{}", opaque(1)),
        StatusCode::NOT_FOUND,
    )
    .await;
}

/// #653: the record is metadata growth, refused past the quota grace window like any other.
#[tokio::test]
async fn a_metadata_record_from_an_account_past_its_grace_window_is_refused() {
    use capsule_server::quota::{DEFAULT_GRACE_WINDOW, QuotaLimits, QuotaStore as _};
    use capsule_server::store::Clock as _;

    let limits = QuotaLimits::new(4096, 12_288, DEFAULT_GRACE_WINDOW);
    let fixture = Fixture::with_quota(limits);
    fixture
        .quotas
        .charge(
            &capsule_server::store::UserId::new(support::user().as_str()),
            &address_of(b"pre-existing storage"),
            20_000,
            fixture.clock.now(),
            limits,
        )
        .await
        .expect("the ledger accepts");
    fixture
        .clock
        .advance(DEFAULT_GRACE_WINDOW + SignedDuration::from_hours(1));
    let bearer = fixture.bearer().await;

    let record = payload(b'm', 64);
    let metadata = address_of(&record);
    let problem = issue(
        &fixture,
        &bearer,
        &json!({
            "opaque_id": opaque(1),
            "metadata_hash": metadata.as_str(),
            "serves": [metadata.as_str()],
            "metadata_blob": BASE64.encode(&record),
        }),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(problem["code"], "error.quota.grace_locked");
    assert!(fixture.blobs.stat(&metadata).await.expect("stat").is_none());
    fetch(
        &fixture,
        &format!("/s/{}", opaque(1)),
        StatusCode::NOT_FOUND,
    )
    .await;
}

/// #653: a record whose new bytes would reach the hard limit is refused, like an upload of them.
///
/// The bound on the grace window: without it an account over its limit could store any number
/// of distinct records until the window closed. Bytes the ledger already attributes add
/// nothing, so a second link over the same record is still admitted.
#[tokio::test]
async fn a_metadata_record_that_would_cross_the_hard_limit_is_refused() {
    use capsule_server::quota::{DEFAULT_GRACE_WINDOW, QuotaLimits, QuotaStore as _};
    use capsule_server::store::Clock as _;

    let limits = QuotaLimits::new(4096, 12_288, DEFAULT_GRACE_WINDOW);
    let fixture = Fixture::with_quota(limits);
    let owner = capsule_server::store::UserId::new(support::user().as_str());
    fixture
        .quotas
        .charge(
            &owner,
            &address_of(b"pre-existing storage"),
            12_200,
            fixture.clock.now(),
            limits,
        )
        .await
        .expect("the ledger accepts");
    let bearer = fixture.bearer().await;

    // 12 200 + 64 stays under the limit.
    let (_, first, _) = live_link(&fixture, &bearer, 1).await;
    let used = fixture.quotas.usage(&owner).await.expect("usage").used;
    assert_eq!(used, 12_264);

    // A second, distinct record would reach it.
    let record = payload(b'n', 64);
    let refused = address_of(&record);
    let problem = issue(
        &fixture,
        &bearer,
        &json!({
            "opaque_id": opaque(2),
            "metadata_hash": refused.as_str(),
            "serves": [refused.as_str()],
            "metadata_blob": BASE64.encode(&record),
        }),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(problem["code"], "error.quota.exceeded", "{problem}");
    assert_eq!(
        fixture.quotas.usage(&owner).await.expect("usage").used,
        used,
        "a refused record is not charged"
    );
    // #662: and never stored, so an account over its limit leaves nothing uncharged behind.
    assert!(
        fixture.blobs.stat(&refused).await.expect("stat").is_none(),
        "a record refused at the hard limit must not reach the store"
    );
    fetch(
        &fixture,
        &format!("/s/{}", opaque(2)),
        StatusCode::NOT_FOUND,
    )
    .await;

    // The first record again, under a third link: already attributed, so admitted.
    issue(
        &fixture,
        &bearer,
        &json!({
            "opaque_id": opaque(3),
            "metadata_hash": first.as_str(),
            "serves": [first.as_str()],
            "metadata_blob": BASE64.encode(payload(b'm', 64)),
        }),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(
        fixture.quotas.usage(&owner).await.expect("usage").used,
        used
    );
}

/// #653: the collector keeps a live link's record, and reclaims it once the link is revoked.
#[tokio::test]
async fn the_collector_keeps_a_live_links_record_and_reclaims_a_revoked_ones() {
    use capsule_server::gc::{CollectionContext, DEFAULT_GRACE_WINDOW, Mode, collect};

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, metadata, _) = live_link(&fixture, &bearer, 1).await;
    let collection = CollectionContext::new(
        fixture.references(),
        fixture.blobs.clone(),
        fixture.marks.clone(),
        fixture.quotas.clone(),
        fixture.clock.clone(),
        DEFAULT_GRACE_WINDOW,
    );

    let report = collect(&collection, Mode::Apply).await.expect("a pass");
    assert!(
        !report.marked.contains(&metadata),
        "a live link's record has no asset row and must still be held: {report:?}"
    );
    fixture
        .clock
        .advance(DEFAULT_GRACE_WINDOW + SignedDuration::from_hours(1));
    let report = collect(&collection, Mode::Apply).await.expect("a pass");
    assert!(!report.swept.contains(&metadata), "{report:?}");
    let bearer = fixture.bearer().await;
    fetch(
        &fixture,
        &format!("/s/{id}/blob/{metadata}"),
        StatusCode::OK,
    )
    .await;

    fixture
        .client
        .delete(&format!("/v1/shares/{id}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let report = collect(&collection, Mode::Apply).await.expect("a pass");
    assert!(report.marked.contains(&metadata), "{report:?}");
    fixture
        .clock
        .advance(DEFAULT_GRACE_WINDOW + SignedDuration::from_hours(1));
    let report = collect(&collection, Mode::Apply).await.expect("a pass");
    assert!(report.swept.contains(&metadata), "{report:?}");
    assert!(fixture.blobs.stat(&metadata).await.expect("stat").is_none());
    // The record was charged to the owner at issue, and the sweep gives the bytes back.
    let owner = capsule_server::store::UserId::new(support::user().as_str());
    assert!(
        report.credited.contains(&(owner, 64)),
        "the swept record's bytes go back to the account that issued it: {report:?}"
    );
}

/// #653: a collaborator that cannot answer is a `500`, never a link issued without its record.
///
/// One case per collaborator issue touches before it records the link: the quota ledger's read
/// (the grace-window gate), the ledger's charge, and the blob store's `put`. Each leaves no link
/// and nothing charged: the charge failure stores nothing, and a failed `put` releases the charge
/// taken just before it (#662).
#[tokio::test]
async fn a_collaborator_that_cannot_answer_issues_nothing() {
    use capsule_server::quota::QuotaStore as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let owner = capsule_server::store::UserId::new(support::user().as_str());
    let record = payload(b'm', 64);
    let metadata = address_of(&record);
    let body = |tag: u8| {
        json!({
            "opaque_id": opaque(tag),
            "metadata_hash": metadata.as_str(),
            "serves": [metadata.as_str()],
            "metadata_blob": BASE64.encode(&record),
        })
    };

    // The quota state read.
    fixture.quotas.set_unavailable(true);
    let problem = issue(&fixture, &bearer, &body(1), StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(problem["code"], "error.share.unavailable", "{problem}");
    assert!(fixture.blobs.stat(&metadata).await.expect("stat").is_none());
    fixture.quotas.set_unavailable(false);

    // The blob store's put.
    fixture.blobs.set_puts_unavailable(true);
    let problem = issue(&fixture, &bearer, &body(2), StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(problem["code"], "error.share.unavailable", "{problem}");
    assert_eq!(
        fixture.quotas.usage(&owner).await.expect("usage").used,
        0,
        "a record that was not stored is not charged"
    );
    fixture.blobs.set_puts_unavailable(false);

    // The ledger's charge, after the read answered and before the record is stored (#662).
    fixture.quotas.set_charges_unavailable(true);
    let problem = issue(&fixture, &bearer, &body(3), StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(problem["code"], "error.share.unavailable", "{problem}");
    fixture.quotas.set_charges_unavailable(false);
    assert_eq!(fixture.quotas.usage(&owner).await.expect("usage").used, 0);
    assert!(
        fixture.blobs.stat(&metadata).await.expect("stat").is_none(),
        "a record the ledger could not charge is not stored"
    );

    for tag in 1..=3 {
        fetch(
            &fixture,
            &format!("/s/{}", opaque(tag)),
            StatusCode::NOT_FOUND,
        )
        .await;
    }
}

/// #653: a stored record counts against the owner's quota, once per distinct record.
#[tokio::test]
async fn a_metadata_record_is_charged_to_the_owner_once() {
    use capsule_server::quota::QuotaStore as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let owner = capsule_server::store::UserId::new(support::user().as_str());
    let before = fixture.quotas.usage(&owner).await.expect("usage").used;

    let (_, metadata, _) = live_link(&fixture, &bearer, 1).await;
    let after = fixture.quotas.usage(&owner).await.expect("usage").used;
    assert_eq!(
        after,
        before + 64,
        "the 64-byte record is the owner's storage"
    );

    // The same record under a second link is the same bytes, and is not charged again.
    issue(
        &fixture,
        &bearer,
        &json!({
            "opaque_id": opaque(2),
            "metadata_hash": metadata.as_str(),
            "serves": [metadata.as_str()],
            "metadata_blob": BASE64.encode(payload(b'm', 64)),
        }),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(
        fixture.quotas.usage(&owner).await.expect("usage").used,
        after
    );
}

/// #662: a failed store releases only a charge its own request made.
///
/// The record is charged before it is stored, so a `put` that fails must undo the debit, but a
/// record the ledger already attributes was charged by an earlier link whose bytes are stored and
/// served. Releasing that would leave a live link's record uncharged.
#[tokio::test]
async fn a_failed_store_keeps_an_earlier_links_charge() {
    use capsule_server::quota::QuotaStore as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let owner = capsule_server::store::UserId::new(support::user().as_str());
    let (_, metadata, _) = live_link(&fixture, &bearer, 1).await;
    let charged = fixture.quotas.usage(&owner).await.expect("usage").used;

    fixture.blobs.set_puts_unavailable(true);
    let problem = issue(
        &fixture,
        &bearer,
        &json!({
            "opaque_id": opaque(2),
            "metadata_hash": metadata.as_str(),
            "serves": [metadata.as_str()],
            "metadata_blob": BASE64.encode(payload(b'm', 64)),
        }),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    fixture.blobs.set_puts_unavailable(false);
    assert_eq!(problem["code"], "error.share.unavailable", "{problem}");
    assert_eq!(
        fixture.quotas.usage(&owner).await.expect("usage").used,
        charged,
        "the first link's record stays charged"
    );
    fetch(
        &fixture,
        &format!("/s/{}", opaque(2)),
        StatusCode::NOT_FOUND,
    )
    .await;
}

/// #662: a request cancelled between the charge and the store finishing still releases the charge
/// a failed store owes.
///
/// The request is dropped while its `put` is parked, as a client that hangs up would drop it, and
/// the `put` then fails. Had the charge and the store run inside the request's own future, the
/// release would never run and the account would keep a charge for a blob that was never stored,
/// which the collector cannot credit back.
#[tokio::test]
async fn a_cancelled_issue_still_releases_the_charge_a_failed_store_owes() {
    use capsule_server::quota::QuotaStore as _;

    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let owner = capsule_server::store::UserId::new(support::user().as_str());
    let record = payload(b'm', 64);
    let metadata = address_of(&record);
    let body = json!({
        "opaque_id": opaque(1),
        "metadata_hash": metadata.as_str(),
        "serves": [metadata.as_str()],
        "metadata_blob": BASE64.encode(&record),
    });

    let hold = fixture.blobs.hold_puts();
    tokio::select! {
        _ = issue(&fixture, &bearer, &body, StatusCode::SERVICE_UNAVAILABLE) => {
            panic!("the parked `put` cannot answer before it is released");
        }
        () = hold.entered.notified() => {}
    }
    // The request future is gone. Its record was charged before the `put` it is parked in.
    assert_eq!(
        fixture.quotas.usage(&owner).await.expect("usage").used,
        64,
        "the record is charged before it is stored"
    );

    fixture.blobs.set_puts_unavailable(true);
    hold.release.add_permits(1);
    // The test runtime is single-threaded, so each yield lets the detached task run.
    for _ in 0..100 {
        if fixture.quotas.usage(&owner).await.expect("usage").used == 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        fixture.quotas.usage(&owner).await.expect("usage").used,
        0,
        "a cancelled request's failed store releases its charge"
    );
    assert!(
        fixture.blobs.stat(&metadata).await.expect("stat").is_none(),
        "the failed store left nothing behind"
    );
}

#[tokio::test]
async fn a_structured_or_short_opaque_id_is_refused_at_issue() {
    // 128 bits is the defense against enumeration *independent of rate limiting*, which this
    // port does not have. A UUIDv7 would cut real entropy to about 62 bits.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let record = payload(b'm', 64);
    let metadata = address_of(&record);

    for bad in [
        "0123456789abcdef",
        "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e6f",
        &opaque(1).to_uppercase(),
    ] {
        let problem = issue(
            &fixture,
            &bearer,
            &json!({
                "opaque_id": bad,
                "metadata_hash": metadata.as_str(),
                "serves": [metadata.as_str()],
                "metadata_blob": BASE64.encode(&record),
            }),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(problem["code"], "error.share.malformed");
    }
}

#[tokio::test]
async fn issuing_and_revoking_need_a_credential_and_serving_does_not() {
    let fixture = Fixture::working();
    fixture
        .client
        .post("/v1/shares")
        .json(&json!({ "opaque_id": opaque(1), "metadata_hash": "x", "serves": [] }))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    fixture
        .client
        .delete(&format!("/v1/shares/{}", opaque(1)))
        .send()
        .await
        .assert_status(StatusCode::UNAUTHORIZED);

    // And the public path answers on its own merits, with no credential in sight.
    fetch(
        &fixture,
        &format!("/s/{}", opaque(1)),
        StatusCode::NOT_FOUND,
    )
    .await;
}

#[tokio::test]
async fn the_public_path_is_rate_limited_per_link_across_all_three_operations() {
    // Enumeration does not care which of the three endpoints it probes with, so all three
    // charge the same budget. And the refusal is a `429` rather than the indistinguishable
    // `404`: a `404` that was really a throttle would teach a legitimate viewer that a live
    // link is dead.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, _, original) = live_link(&fixture, &bearer, 1).await;

    // Spend the budget across a mix of the three, so no single one is carrying the count.
    for step in 0..60 {
        let path = match step % 3 {
            0 => format!("/s/{id}"),
            1 => format!("/s/{id}/wrapped-secret"),
            _ => format!("/s/{id}/blob/{original}"),
        };
        fixture.client.get(&path).send().await;
    }

    for path in [
        format!("/s/{id}"),
        format!("/s/{id}/wrapped-secret"),
        format!("/s/{id}/blob/{original}"),
    ] {
        let problem: Value = fetch(&fixture, &path, StatusCode::TOO_MANY_REQUESTS)
            .await
            .json();
        assert_eq!(problem["code"], "error.share.rate_limited");
    }

    // A different link has its own budget: one probed link must not take every other share on
    // the server down with it.
    let (other, _, _) = live_link(&fixture, &bearer, 2).await;
    fetch(&fixture, &format!("/s/{other}"), StatusCode::OK).await;
}

#[tokio::test]
async fn probing_a_link_that_does_not_exist_still_costs_the_prober() {
    // Charged before the link is resolved. A limiter that only ran for real links would be a
    // free oracle for every id that is not one.
    let fixture = Fixture::working();
    let unknown = opaque(9);

    for _ in 0..60 {
        fixture.client.get(&format!("/s/{unknown}")).send().await;
    }
    fetch(
        &fixture,
        &format!("/s/{unknown}"),
        StatusCode::TOO_MANY_REQUESTS,
    )
    .await;
}

/// A saturated limiter partition must not impersonate an outage.
///
/// The share path charges a caller-supplied opaque id before it resolves it, so an attacker
/// minting ids fills the `ShareLink` partition. Partitioning (decision 22) stops that reaching
/// the other surfaces; it does not stop it reaching *this* one, and a first-time visitor to any
/// share link is refused while it lasts. What they are told matters: `429` with a code of its own
/// and a retry hint means a client backs off and an operator paged on `5xx` is not paged at all,
/// where the `500 error.share.unavailable` this used to render said "the server is broken".
#[tokio::test]
async fn a_saturated_limiter_partition_is_a_429_and_not_an_outage() {
    let fixture = Fixture::with_counter_ceiling(1);
    let bearer = fixture.bearer().await;
    let (id, _, _) = live_link(&fixture, &bearer, 1).await;

    // One key fills the partition.
    fetch(&fixture, &format!("/s/{id}"), StatusCode::OK).await;

    // A second, never-seen link finds no room. It is told to wait, not that the server broke.
    let (other, _, _) = live_link(&fixture, &bearer, 2).await;
    let problem: Value = fetch(
        &fixture,
        &format!("/s/{other}"),
        StatusCode::TOO_MANY_REQUESTS,
    )
    .await
    .json();
    assert_eq!(
        problem["code"], "error.share.at_capacity",
        "a full partition has a code of its own, distinct from a spent budget and from an outage"
    );
    let retry_after = problem["retry_after"]
        .as_u64()
        .expect("a retry hint the client can act on");
    assert!(retry_after > 0);

    // And the link that already holds a window keeps being served: the flood locks out new
    // keys, never the ones already counted.
    fetch(&fixture, &format!("/s/{id}"), StatusCode::OK).await;

    // The spent-budget 429 stays its own code, so the two causes remain distinguishable.
    for _ in 0..60 {
        fixture.client.get(&format!("/s/{id}")).send().await;
    }
    let problem: Value = fetch(&fixture, &format!("/s/{id}"), StatusCode::TOO_MANY_REQUESTS)
        .await
        .json();
    assert_eq!(problem["code"], "error.share.rate_limited");
    assert!(problem["retry_after"].as_u64().is_some_and(|s| s > 0));
}

/// `SHARE_SOURCE`: requests from one source address in one window.
const SOURCE_BUDGET: u8 = 120;

fn socket(address: &str) -> SocketAddr {
    SocketAddr::new(address.parse().expect("a test address"), 40_000)
}

/// Send one share request from `peer`, optionally carrying an `X-Forwarded-For`.
async fn probe_from(
    client: &support::Client,
    path: &str,
    peer: &str,
    forwarded_for: Option<&str>,
) -> kynos::test::TestResponse {
    let mut request = client
        .get(path)
        .header("accept", "application/json")
        .peer(socket(peer));
    if let Some(value) = forwarded_for {
        request = request.header("x-forwarded-for", value);
    }
    request.send().await
}

/// Spend `SOURCE_BUDGET` from one source, each request against a different unknown link so no
/// per-link budget is anywhere near spent.
async fn spend_source_budget(
    client: &support::Client,
    peer: &str,
    forwarded_for: impl Fn(u8) -> Option<String>,
) {
    for tag in 0..SOURCE_BUDGET {
        let path = format!("/s/{}", opaque(100 + tag));
        probe_from(client, &path, peer, forwarded_for(tag).as_deref())
            .await
            .assert_status(StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn the_public_path_is_rate_limited_per_source_independently_of_the_link() {
    // The contract's second limiter (#704). One address sweeping many ids spends its own budget
    // long before it spends any one link's, so a per-link limiter alone never sees the sweep.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, _, _) = live_link(&fixture, &bearer, 1).await;

    spend_source_budget(&fixture.client, "203.0.113.9", |_| None).await;

    // The sweeper is refused even on a live link it has never asked for...
    let problem: Value = probe_from(&fixture.client, &format!("/s/{id}"), "203.0.113.9", None)
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS)
        .json();
    assert_eq!(problem["code"], "error.share.rate_limited");
    assert!(problem["retry_after"].as_u64().is_some_and(|s| s > 0));

    // ...while that link's own budget is untouched, so a viewer elsewhere is served.
    probe_from(&fixture.client, &format!("/s/{id}"), "198.51.100.7", None)
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn served_bytes_are_limited_per_source_and_then_per_link() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, _, original) = live_link(&fixture, &bearer, 1).await;
    let path = format!("/s/{id}/blob/{original}");
    let (greedy, other) = ("203.0.113.9", "198.51.100.7");
    let ranged = || {
        fixture
            .client
            .get(&path)
            .header("range", "bytes=0-9")
            .peer(socket(greedy))
            .send()
    };

    // Two kibibytes left for one viewer: a range costs its own length, rounded up, and the
    // spent budget answers in place of the body.
    let per_source = budgets::SHARE_SOURCE_KIBIBYTES;
    let source = CounterKey::ShareSourceBytes(greedy.to_owned());
    fixture
        .spend_units(&source, per_source.limit - 2, per_source)
        .await;
    for _ in 0..2 {
        ranged().await.assert_status(StatusCode::PARTIAL_CONTENT);
    }
    let problem: Value = probe_from(&fixture.client, &path, greedy, None)
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS)
        .json();
    assert_eq!(problem["code"], "error.share.rate_limited");
    assert!(problem["retry_after"].as_u64().is_some_and(|s| s > 0));

    // Asking about the bytes sends none, so it is not refused for them.
    fixture
        .client
        .head(&path)
        .peer(socket(greedy))
        .send()
        .await
        .assert_status(StatusCode::OK);

    // The link still opens for them, and serves everybody else until its own budget is spent.
    probe_from(&fixture.client, &format!("/s/{id}"), greedy, None)
        .await
        .assert_status(StatusCode::OK);
    probe_from(&fixture.client, &path, other, None)
        .await
        .assert_status(StatusCode::OK);
    let per_link = budgets::SHARE_LINK_KIBIBYTES;
    let link = CounterKey::ShareLinkBytes(id.clone());
    fixture.refill(&link).await;
    fixture.spend_units(&link, per_link.limit, per_link).await;
    probe_from(&fixture.client, &path, other, None)
        .await
        .assert_status(StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_spoofed_forwarded_for_from_an_untrusted_peer_is_ignored() {
    // No proxy is trusted, so a client that writes a fresh `X-Forwarded-For` on every request
    // is still one source: the socket peer. Were the header believed, it would choose a new
    // bucket each time and the limiter would bound nothing.
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, _, _) = live_link(&fixture, &bearer, 1).await;

    spend_source_budget(&fixture.client, "203.0.113.9", |tag| {
        Some(format!("192.0.2.{tag}"))
    })
    .await;

    probe_from(
        &fixture.client,
        &format!("/s/{id}"),
        "203.0.113.9",
        Some("192.0.2.250"),
    )
    .await
    .assert_status(StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_trusted_proxy_networks_forwarded_for_is_honoured() {
    assert_forwarded_for_is_honoured_behind(&ProxyTrust {
        hops: 0,
        networks: ProxyTrust::parse_networks("10.0.0.0/8").expect("it parses"),
        ..ProxyTrust::default()
    })
    .await;
}

#[tokio::test]
async fn a_trusted_proxy_hops_forwarded_for_is_honoured() {
    // One hop trusted by count rather than by address: the proxy's own address is never named.
    assert_forwarded_for_is_honoured_behind(&ProxyTrust {
        hops: 1,
        networks: Vec::new(),
        ..ProxyTrust::default()
    })
    .await;
}

/// Behind a proxy `trust` names, the client is the address the proxy appended: two clients
/// behind one proxy are two sources, and a client cannot escape its own bucket by prepending a
/// spoofed element of its own.
async fn assert_forwarded_for_is_honoured_behind(trust: &ProxyTrust) {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    let (id, _, _) = live_link(&fixture, &bearer, 1).await;
    let behind = support::Client::new(TestClient::new(
        capsule_server::service_behind(fixture.app(), trust).expect("the router builds"),
    ));

    spend_source_budget(&behind, "10.0.0.1", |tag| {
        Some(format!("192.0.2.{tag}, 203.0.113.9"))
    })
    .await;

    probe_from(
        &behind,
        &format!("/s/{id}"),
        "10.0.0.1",
        Some("203.0.113.9"),
    )
    .await
    .assert_status(StatusCode::TOO_MANY_REQUESTS);
    probe_from(
        &behind,
        &format!("/s/{id}"),
        "10.0.0.1",
        Some("198.51.100.7"),
    )
    .await
    .assert_status(StatusCode::OK);
}

/// The caller's list of links.
async fn list(fixture: &Fixture, bearer: &str) -> Value {
    fixture
        .client
        .get("/v1/shares")
        .header("authorization", bearer)
        .header("accept", "application/json")
        .send()
        .await
        .assert_status(StatusCode::OK)
        .json()
}

/// #2164: the owner reads which files each live link names, without the link's own record, and
/// nobody else reads anything of it.
#[tokio::test]
async fn the_owner_alone_lists_the_live_links_and_the_files_each_names() {
    let fixture = Fixture::working();
    let bearer = fixture.bearer().await;
    assert_eq!(list(&fixture, &bearer).await, json!({ "links": [] }));
    let (first, _, original) = live_link(&fixture, &bearer, 1).await;
    let (second, _, _) = live_link(&fixture, &bearer, 2).await;

    // One more, behind a passphrase and for an hour.
    let record = payload(b'h', 64);
    let metadata = address_of(&record);
    let hour = opaque(3);
    let body = json!({
        "opaque_id": hour,
        "metadata_hash": metadata.as_str(),
        "serves": [metadata.as_str(), original.as_str()],
        "metadata_blob": BASE64.encode(&record),
        "wrapped_secret": BASE64.encode(b"opaque"),
        "expires_in": 3600,
    });
    issue(&fixture, &bearer, &body, StatusCode::CREATED).await;

    let open = |id: &str| json!({ "opaque_id": id, "files": [original.as_str()], "passphrase_protected": false });
    let with_hour = json!({ "links": [open(&first), open(&second), {
        "opaque_id": hour,
        "files": [original.as_str()],
        "passphrase_protected": true,
        "expires_in": 3600,
    }] });
    assert_eq!(list(&fixture, &bearer).await, with_hour);

    let stranger = fixture
        .other_bearer("01937b7c-0000-7000-8000-0000000000ff")
        .await;
    assert_eq!(list(&fixture, &stranger).await, json!({ "links": [] }));
    fetch(&fixture, "/v1/shares", StatusCode::UNAUTHORIZED).await;

    // A link that opens for nobody any more is not listed.
    fixture
        .client
        .delete(&format!("/v1/shares/{first}"))
        .header("authorization", &bearer)
        .send()
        .await
        .assert_status(StatusCode::NO_CONTENT);
    fixture.clock.advance(SignedDuration::from_secs(3_600));
    let bearer = fixture.bearer().await;
    assert_eq!(
        list(&fixture, &bearer).await,
        json!({ "links": [open(&second)] })
    );
}
