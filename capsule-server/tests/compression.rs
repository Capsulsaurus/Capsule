//! Which answers are compressed, and that no other is (networking doc, Compression).

mod support;

use std::collections::BTreeSet;

use capsule_server::blob::{BlobStore as _, ContentAddress};
use capsule_server::index::{AssetIndex as _, BlobRecord, PendingAsset};
use capsule_server::store::{AssetId, BlobRole};
use jiff::Timestamp;
use kynos::http::StatusCode;
use support::{Fixture, PROTOCOL_VERSION, album, owner};

/// The allowlist, by operation id (C1).
const COMPRESSED: [&str; 5] = [
    "get_asset_receipts",
    "list_devices",
    "list_pulled_assets",
    "list_upload_sessions",
    "sync_feed",
];

/// The compressed operations are exactly the listed ones, each a read whose answer is JSON or
/// CBOR. The coder declares its `406` on whatever it covers, so mounting it on another group, or
/// an operation in its group, shows here.
#[test]
fn only_the_listed_operations_are_compressed() {
    let document = serde_json::to_value(capsule_server::openapi().expect("a document")).unwrap();
    let mut covered = BTreeSet::new();
    for item in document["paths"].as_object().unwrap().values() {
        for (method, operation) in item.as_object().unwrap() {
            if operation.pointer("/responses/406").is_none() {
                continue;
            }
            let id = operation["operationId"].as_str().unwrap().to_owned();
            assert_eq!(method, "get", "{id}");
            for media in operation["responses"]["200"]["content"]
                .as_object()
                .unwrap()
                .keys()
            {
                assert!(
                    ["application/json", "application/cbor"].contains(&media.as_str()),
                    "{id} answers {media}"
                );
            }
            covered.insert(id);
        }
    }
    let covered: Vec<_> = covered.iter().map(String::as_str).collect();
    assert_eq!(covered, COMPRESSED);
}

fn record(role: BlobRole, address: &ContentAddress, size: usize) -> BlobRecord {
    BlobRecord {
        role,
        address: address.clone(),
        size: size as u64,
        manifest_sha256: None,
        named: None,
        amk_version: None,
        finalized_at: Timestamp::UNIX_EPOCH,
    }
}

/// Publish enough assets that a feed page passes the size threshold, and return a blob's address.
async fn publish_a_page(fixture: &Fixture) -> ContentAddress {
    let mut last = None;
    for at in 0..24 {
        let id = AssetId::new(format!("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e{at:02}"));
        let bytes = format!("signed-manifest-for-{at}").repeat(200).into_bytes();
        let address = ContentAddress::parse(&support::checksum(&bytes)).expect("an address");
        fixture.blobs.put(&address, &bytes).await.expect("stores");
        fixture
            .index
            .reserve(PendingAsset {
                created_by: capsule_server::store::UserId::new(owner().as_str()),
                asset_id: id.clone(),
                owner_id: owner(),
                album_id: album(),
                protocol_version: PROTOCOL_VERSION.to_owned(),
                crypto_suite_id: 1,
                created_at: Timestamp::UNIX_EPOCH,
            })
            .await
            .expect("reserves");
        fixture
            .index
            .record_blob(&id, record(BlobRole::Provenance, &address, bytes.len()))
            .await
            .expect("records");
        // The index tier is what publishes the asset.
        fixture
            .index
            .record_blob(&id, record(BlobRole::Metadata, &address, bytes.len()))
            .await
            .expect("records");
        last = Some(address);
    }
    last.expect("one was published")
}

/// The feed prefers zstd, honours what a client asks for, and always says the answer varies. A
/// blob and an operation off the list are sent as they are to the same client.
#[tokio::test]
async fn the_feed_is_encoded_and_a_blob_and_an_unlisted_list_are_not() {
    let fixture = Fixture::working();
    let blob = publish_a_page(&fixture).await;
    let bearer = format!("Bearer {}", fixture.login().await.access_token);
    let get = async |path: &str, accept: Option<&str>| {
        let mut request = fixture
            .client
            .get(path)
            .header("authorization", &bearer)
            .header("x-capsule-protocol", PROTOCOL_VERSION);
        if let Some(accept) = accept {
            request = request.header("accept-encoding", accept);
        }
        let answer = request.send().await;
        answer.assert_status(StatusCode::OK);
        answer
    };

    let plain = get("/v1/sync", None).await;
    assert_eq!(plain.header("content-encoding"), None);
    let length = plain.bytes().len();
    for (accept, coding) in [
        ("zstd, gzip", "zstd"),
        ("gzip, zstd", "zstd"),
        ("gzip", "gzip"),
    ] {
        let encoded = get("/v1/sync", Some(accept)).await;
        assert_eq!(encoded.header("content-encoding"), Some(coding), "{accept}");
        assert!(encoded.bytes().len() * 4 < length, "{accept}");
        let vary = encoded.header("vary").expect("the answer varies");
        assert!(vary.to_lowercase().contains("accept-encoding"), "{vary}");
    }
    let vary = plain.header("vary").expect("the answer varies");
    assert!(vary.to_lowercase().contains("accept-encoding"), "{vary}");

    for path in [&format!("/v1/blob/{blob}"), "/v1/auth/activity"] {
        let sent = get(path, Some("zstd, gzip")).await;
        assert_eq!(sent.header("content-encoding"), None, "{path}");
    }
}
