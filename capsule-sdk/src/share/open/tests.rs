//! Tests for opening a share link, against the in-process mock server.

use std::sync::{Arc, Mutex};

use capsule_core::crypto::encryption::{NONCE_PREFIX_LEN, StreamId, encrypt_asset_vec_with_prefix};
use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::keys::HybridSigningKey;
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::sharing::{
    LinkKeys, ScopeKind, ScopeMaterial, SharePublication, encapsulate_scope, publish_share,
};
use uuid::Uuid;

use super::*;
use crate::testmock::{MockRequest, MockResponse, MockServer};

const OPAQUE_ID: [u8; OPAQUE_ID_LEN] = [0x5E; OPAQUE_ID_LEN];
const PLAINTEXT: &[u8] = b"a shared photo";
const FILE_KEY: [u8; 32] = [7; 32];
const SEALING: StreamId = StreamId::without_epoch([7; NONCE_PREFIX_LEN]);
const FAST: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// A published link over one file, and the file's ciphertext.
struct Link {
    keys: LinkKeys,
    publication: SharePublication,
    ciphertext: Vec<u8>,
}

fn link(keys: LinkKeys, passphrase: Option<&str>) -> Link {
    let asset_id = Uuid::now_v7();
    let (_, ciphertext) = encrypt_asset_vec_with_prefix(&FILE_KEY, SEALING, PLAINTEXT);
    let material = ScopeMaterial {
        kind: ScopeKind::Asset,
        file_keys: std::collections::BTreeMap::from([(asset_id, FILE_KEY.into())]),
    };
    let wrapped = encapsulate_scope(&material, &keys.secret, &OPAQUE_ID, passphrase, FAST).unwrap();
    let asset = SharedAsset {
        asset_id,
        content_hash: hash_bytes(&ciphertext),
        content_type: "image/jpeg".to_owned(),
        size: PLAINTEXT.len() as u64,
        key_epoch: 0,
        nonce_prefix: SEALING.nonce_prefix,
        sidecar: None,
    };
    let publication = publish_share(&wrapped, &keys, &OPAQUE_ID, None, vec![asset]).unwrap();
    Link {
        keys,
        publication,
        ciphertext,
    }
}

/// Serve `link` as the server does, with `file` at the shared file's address, and record every
/// request.
async fn serve(link: &Link, file: Vec<u8>) -> (MockServer, Arc<Mutex<Vec<MockRequest>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let publication = link.publication.clone();
    let server = MockServer::start(move |request: &MockRequest| {
        sink.lock().unwrap().push(request.clone());
        let root = format!("/s/{}", hex::encode(OPAQUE_ID));
        let octets = |bytes: &[u8]| {
            let mut answer =
                MockResponse::new(200, "OK").header("Content-Type", "application/octet-stream");
            answer.body = bytes.to_vec();
            answer
        };
        let path = request.path.as_str();
        if path == root {
            let mut answer =
                MockResponse::new(200, "OK").header("Content-Type", "application/json");
            answer.body = format!(
                r#"{{"metadata_hash":"{}","passphrase_protected":{}}}"#,
                publication.metadata_hash.to_hex(),
                publication.wrapped_secret.is_some()
            )
            .into_bytes();
            answer
        } else if path == format!("{root}/blob/{}", publication.metadata_hash.to_hex()) {
            octets(&publication.metadata_blob)
        } else if path == format!("{root}/blob/{}", publication.serves[1].to_hex()) {
            octets(&file)
        } else if let (true, Some(secret)) = (
            path == format!("{root}/wrapped-secret"),
            &publication.wrapped_secret,
        ) {
            octets(secret)
        } else {
            MockResponse::new(404, "Not Found")
        }
    })
    .await;
    (server, seen)
}

fn url(server: &MockServer, fragment: &str) -> ShareUrl {
    ShareUrl::parse(&format!(
        "{}/s/{}#{fragment}",
        server.base_url(),
        hex::encode(OPAQUE_ID)
    ))
    .unwrap()
}

/// #1469: a link opens with the URL and its passphrase, and neither the fragment nor the passphrase
/// nor a credential is in any request.
#[tokio::test]
async fn a_link_opens_and_no_request_carries_its_secrets() {
    let link = link(LinkKeys::generate(), Some("a passphrase"));
    let (server, seen) = serve(&link, link.ciphertext.clone()).await;
    let fragment = link.keys.fragment().to_hex();
    let shared = SharedLink::fetch(&url(&server, &fragment)).await.unwrap();
    assert!(shared.needs_passphrase());
    assert_eq!(
        shared.unlock(Some("a guess")).unwrap_err(),
        SharingError::WrongPassphrase
    );
    let open = shared.unlock(Some("a passphrase")).unwrap();
    let asset = &shared.record().assets[0];
    assert_eq!(
        shared.download(&open, asset, Vec::new()).await.unwrap(),
        PLAINTEXT
    );

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    for request in seen.iter() {
        let printed = format!("{request:?}").to_lowercase();
        for secret in [
            &fragment[..64],
            &fragment[64..],
            "passphrase\"",
            "authorization",
        ] {
            assert!(!printed.contains(secret), "{printed}");
        }
        assert!(request.body.is_empty());
    }
}

/// A file that is not the one listed, cut short, or with more after it, is refused: also one that
/// someone else with the link sealed under its key, whose every tag verifies.
#[tokio::test]
async fn a_file_that_is_not_the_listed_one_is_refused() {
    let link = link(LinkKeys::generate(), None);
    let mut altered = link.ciphertext.clone();
    altered[0] ^= 1;
    let cut = link.ciphertext[..link.ciphertext.len() - 1].to_vec();
    let mut longer = link.ciphertext.clone();
    longer.push(0);
    let (_, forged) = encrypt_asset_vec_with_prefix(&FILE_KEY, SEALING, b"another photo!");
    assert_eq!(forged.len(), link.ciphertext.len());
    for file in [altered, cut, longer, forged] {
        let (server, _) = serve(&link, file).await;
        let shared = SharedLink::fetch(&url(&server, &link.keys.fragment().to_hex()))
            .await
            .unwrap();
        let open = shared.unlock(None).unwrap();
        let asset = &shared.record().assets[0];
        assert!(matches!(
            shared.download(&open, asset, Vec::new()).await,
            Err(OpenShareError::Sharing(SharingError::NotAuthentic))
        ));
    }
}

/// #1364: a record signed by any key but the one the URL names does not open, and a link the server
/// does not have is `NotFound`.
#[tokio::test]
async fn a_forged_record_and_a_missing_link_do_not_open() {
    let keys = LinkKeys::generate();
    let forged = link(
        LinkKeys {
            secret: keys.secret,
            signing: HybridSigningKey::generate(),
        },
        None,
    );
    let (server, _) = serve(&forged, Vec::new()).await;
    let fragment = keys.fragment().to_hex();
    assert!(matches!(
        SharedLink::fetch(&url(&server, &fragment)).await,
        Err(OpenShareError::Sharing(SharingError::NotAuthentic))
    ));
    let missing = format!("{}/s/{}#{fragment}", server.base_url(), "00".repeat(16));
    assert!(matches!(
        SharedLink::fetch(&ShareUrl::parse(&missing).unwrap()).await,
        Err(OpenShareError::NotFound)
    ));
}

#[test]
fn only_a_whole_link_parses() {
    let (id, fragment) = ("5e".repeat(16), "ab".repeat(64));
    let whole = format!("https://capsule.example/s/{id}#{fragment}");
    let parsed = ShareUrl::parse(&format!(" {whole}\n")).unwrap();
    assert_eq!(parsed.server(), "https://capsule.example");
    assert!(!format!("{parsed:?}").contains("abab"));
    for wrong in [
        String::new(),
        format!("https://capsule.example/s/{id}"),
        format!("https://capsule.example/s/{id}#{}", &fragment[..64]),
        format!("https://capsule.example/s/{}#{fragment}", &id[2..]),
        format!("https://capsule.example/u/{id}#{fragment}"),
        format!("file:///s/{id}#{fragment}"),
    ] {
        assert!(
            matches!(ShareUrl::parse(&wrong), Err(OpenShareError::NotALink)),
            "{wrong}"
        );
    }
}
