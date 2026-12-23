use std::io::{BufRead as _, BufReader, Write as _};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::attestation_keys::sign_succession;
use capsule_core::crypto::keys::HybridSigningKey;

use super::*;

const FROM: &str = "2026-12-01T00:00:00Z";

fn key(seed: u8) -> HybridSigningKey {
    HybridSigningKey::from_seed64(&[seed; 64])
}

fn id(seed: u8) -> String {
    attestation_key_id(&key(seed).verifying_key()).to_hex()
}

/// A server that answers every request with the record of `keys`: a seed, and the seed of the key
/// that signed it in. It runs on a thread for the life of the test process.
fn serve(keys: &[(u8, Option<u8>)]) -> RemoteConfig {
    let keys: Vec<_> = keys
        .iter()
        .map(|(seed, signer)| {
            let public = key(*seed).verifying_key();
            let succession = signer.map(|signer| {
                let signature =
                    sign_succession(&key(signer), "capsule.example", &public, FROM).unwrap();
                BASE64.encode(capsule_core::cbor::to_canonical_vec(&signature).unwrap())
            });
            serde_json::json!({
                "key_id": id(*seed),
                "public": BASE64.encode(public.to_bytes()),
                "algorithm": "hybrid-ed25519-mldsa65",
                "active_from": FROM,
                "succession": succession,
            })
        })
        .collect();
    let body = serde_json::json!({ "server_id": "capsule.example", "keys": keys }).to_string();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    RemoteConfig {
        auth_endpoint: format!("{origin}/v1/auth"),
        upload_endpoint: format!("{origin}/v1/upload"),
        albums_endpoint: format!("{origin}/v1/albums"),
        sync_endpoint: origin,
        protocol_version: capsule_core::crypto::primitives::PROTOCOL_VERSION.to_owned(),
    }
}

fn trusted(report: &ServerKeysReport) -> Vec<(String, bool)> {
    report
        .keys
        .iter()
        .map(|key| (key.key_id.clone(), key.trusted))
        .collect()
}

/// A server that lost key 1: nothing signed key 2 in, and key 2 signed key 3 in.
#[tokio::test]
async fn trusting_a_key_also_trusts_what_it_signed_in() {
    let library = tempfile::tempdir().unwrap();
    let before = serve(&[(1, None)]);
    let remote = serve(&[(1, None), (2, None), (3, Some(2))]);
    // The library pinned key 1 when the server had no other.
    let origin = server_origin(&remote.sync_endpoint).unwrap();
    let first = published_attestation_keys(&before.sync_endpoint)
        .await
        .unwrap();
    pin_attestation_keys(library.path(), &origin, &first).unwrap();

    let shown = run(&remote, library.path(), None).await.unwrap();
    assert_eq!(
        trusted(&shown),
        [(id(1), true), (id(2), false), (id(3), false)]
    );

    let after = run(&remote, library.path(), Some(&id(2))).await.unwrap();
    assert_eq!(
        trusted(&after),
        [(id(1), true), (id(2), true), (id(3), true)]
    );
    assert_eq!(lines(&after)[1], format!("{}  from {FROM}  trusted", id(1)));
}

#[tokio::test]
async fn only_a_published_key_named_by_its_id_can_be_trusted() {
    let library = tempfile::tempdir().unwrap();
    let remote = serve(&[(1, None)]);
    assert!(matches!(
        run(&remote, library.path(), Some("key one")).await,
        Err(ServerKeysError::NotAKeyId(_))
    ));
    assert!(matches!(
        run(&remote, library.path(), Some(&id(9))).await,
        Err(ServerKeysError::NotPublished(_))
    ));
    let shown = run(&remote, library.path(), None).await.unwrap();
    assert_eq!(trusted(&shown), [(id(1), false)], "nothing was pinned");
}
