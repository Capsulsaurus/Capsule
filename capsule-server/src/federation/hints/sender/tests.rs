use jiff::{SignedDuration, Timestamp};

use super::*;
use crate::album::{AlbumRecord, InMemoryAlbums};
use crate::federation::pull::Ed25519RequestSigner;
use crate::federation::pull::remote::rest;
use crate::federation::{CapabilityRecord, InMemoryCapabilities, Scope};
use crate::index::conformance::{pending, publish};
use crate::index::memory::InMemoryAssetIndex;
use crate::store::UserId;
use crate::store::memory::ManualClock;

const CASE: &str = "hint-sender";

/// A peer that answers every hint with `status` and keeps what it was sent.
#[derive(Debug)]
struct Peer {
    status: u16,
    seen: Mutex<Vec<(String, serde_json::Value)>>,
}

impl rest::HttpBackend for Peer {
    fn execute(&self, request: http::Request<rest::HttpBody>) -> rest::ExecuteFuture<'_> {
        Box::pin(async move {
            let (head, body) = request.into_parts();
            let bytes = body.collect().await?;
            self.seen.lock().expect("unpoisoned").push((
                head.uri.to_string(),
                serde_json::from_slice(&bytes).expect("a JSON body"),
            ));
            let (kind, body) = if self.status < 300 {
                (
                    "application/json",
                    serde_json::json!({ "received_at": "2026-09-02T00:00:00Z" }),
                )
            } else {
                (
                    "application/problem+json",
                    serde_json::json!({ "type": "about:blank", "title": "refused",
                        "status": self.status, "code": "error.federation.hint_rate_limited" }),
                )
            };
            let mut response = http::Response::new(rest::HttpBody::from(body.to_string()));
            *response.status_mut() = reqwest::StatusCode::from_u16(self.status).expect("a status");
            response.headers_mut().insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static(kind),
            );
            Ok(response)
        })
    }
}

struct Rig {
    clock: ManualClock,
    capabilities: Arc<InMemoryCapabilities>,
    index: Arc<InMemoryAssetIndex>,
    peer: Arc<Peer>,
    public: [u8; 32],
    sender: HintSender,
}

impl Rig {
    /// A sender whose albums `a` and `b` are provisioned, and whose peers answer `status`.
    async fn new(status: u16) -> Self {
        let clock = ManualClock::new(Timestamp::from_second(1_800_000_000).expect("an instant"));
        let capabilities = Arc::new(InMemoryCapabilities::new(Arc::new(clock.clone())));
        let albums = Arc::new(InMemoryAlbums::new());
        for name in ["a", "b"] {
            let row = pending(&format!("{CASE}-{name}"), 0);
            albums
                .provision(AlbumRecord {
                    album_id: row.album_id,
                    owner_id: row.owner_id,
                    protocol_version: row.protocol_version,
                    created_at: clock.now(),
                    upgrade: None,
                })
                .await
                .expect("provisioned");
        }
        let index = Arc::new(InMemoryAssetIndex::new());
        let peer = Arc::new(Peer {
            status,
            seen: Mutex::default(),
        });
        let pkcs8 =
            ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .expect("a key");
        let signer = Ed25519RequestSigner::from_pkcs8(pkcs8.as_ref()).expect("it reads");
        let public = signer.public_key();
        let sender = HintSender::new(HintSenderParts {
            capabilities: capabilities.clone(),
            albums,
            index: index.clone(),
            signer: Arc::new(signer),
            backends: PeerBackends::new(peer.clone()),
            clock: Arc::new(clock.clone()),
            server_id: PeerId::new("home.test"),
        });
        Self {
            clock,
            capabilities,
            index,
            peer,
            public,
            sender,
        }
    }

    /// Grant album `name` to `peer`.
    async fn grant(&self, name: &str, peer: &str) {
        let now = self.clock.now();
        self.capabilities
            .issue(CapabilityRecord {
                jti: format!("{name}-{peer}"),
                album_id: pending(&format!("{CASE}-{name}"), 0).album_id,
                peer_id: PeerId::new(peer),
                member: UserId::new("member"),
                scope: Scope::Read,
                granted_epoch: 0,
                min_protocol_version: "2026-01-01".to_owned(),
                issued_at: now,
                expires_at: now + SignedDuration::from_hours(24),
                not_after: now + SignedDuration::from_hours(24),
                revoked_at: None,
                refreshed_to: None,
            })
            .await
            .expect("issued");
    }

    async fn change(&self, name: &str, n: u32) {
        publish(self.index.as_ref(), &format!("{CASE}-{name}"), n).await;
    }

    /// Every hint sent so far, as `(origin and path, album)`, oldest first.
    fn sent(&self) -> Vec<(String, String)> {
        self.peer
            .seen
            .lock()
            .expect("unpoisoned")
            .iter()
            .map(|(url, body)| {
                (
                    url.clone(),
                    body["album_id"].as_str().expect("an album").to_owned(),
                )
            })
            .collect()
    }
}

#[tokio::test]
async fn a_changed_album_is_hinted_once_to_each_peer_holding_a_grant() {
    let rig = Rig::new(202).await;
    rig.grant("a", "one.test").await;
    rig.grant("a", "two.test").await;
    rig.grant("b", "one.test").await;
    rig.change("a", 1).await;
    assert_eq!(rig.sender.round().await, 0, "a head first seen is not news");

    rig.change("a", 2).await;
    rig.change("a", 3).await;
    assert_eq!(rig.sender.round().await, 2);
    let album = format!("{CASE}-a-album");
    assert_eq!(
        rig.sent(),
        [
            (
                "https://one.test/v1/federation/hints".to_owned(),
                album.clone()
            ),
            ("https://two.test/v1/federation/hints".to_owned(), album),
        ],
        "one hint a peer for a burst, and none for the album that did not change"
    );
    assert_eq!(rig.sender.round().await, 0, "and none while nothing moves");
}

#[tokio::test]
async fn what_is_sent_verifies_as_the_receiving_side_verifies_it() {
    let rig = Rig::new(202).await;
    rig.grant("a", "one.test").await;
    rig.sender.round().await;
    rig.change("a", 1).await;
    assert_eq!(rig.sender.round().await, 1);

    let seen = rig.peer.seen.lock().expect("unpoisoned");
    let body = &seen[0].1;
    let field = |name: &str| body[name].as_str().expect("a string").to_owned();
    let claim = HintClaim {
        home_server: field("home_server"),
        recipient_server: field("recipient_server"),
        nonce: field("nonce"),
        album_id: field("album_id"),
        sent_at: field("sent_at"),
    };
    use base64::Engine as _;
    let signature = base64::engine::general_purpose::STANDARD
        .decode(field("signature"))
        .expect("base64");
    assert_eq!(claim.verify(&signature, &rig.public), Ok(()));
    assert_eq!(claim.home_server, "home.test");
    assert_eq!(claim.recipient_server, "one.test");
    assert!(claim.nonce.len() >= 16, "long enough to be accepted");
}

#[tokio::test]
async fn a_peer_whose_grant_ended_is_told_nothing() {
    let rig = Rig::new(202).await;
    rig.grant("a", "one.test").await;
    rig.sender.round().await;
    rig.capabilities
        .revoke_issued("a-one.test", rig.clock.now())
        .await
        .expect("revoked");
    rig.change("a", 1).await;
    assert_eq!(rig.sender.round().await, 0);
    assert!(rig.sent().is_empty());
}

#[tokio::test]
async fn a_peer_that_refuses_is_asked_once_a_round() {
    let rig = Rig::new(429).await;
    rig.grant("a", "one.test").await;
    rig.grant("b", "one.test").await;
    rig.sender.round().await;
    rig.change("a", 1).await;
    rig.change("b", 1).await;
    assert_eq!(rig.sender.round().await, 0);
    assert_eq!(rig.sent().len(), 1, "one refusal, not one an album");
}
