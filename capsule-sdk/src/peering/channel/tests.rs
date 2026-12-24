//! The wire format, byte for byte, of every version this build speaks.
//!
//! `golden/VERSION.json` holds each frame as it crosses the channel inside TLS, in hex, with the
//! inputs that made it, so another implementation can be checked against the same bytes. A
//! recorded version never changes. A change to the format takes a new version, and that needs a
//! file of its own:
//!
//! ```text
//! cargo test -p capsule-sdk --lib record_the_wire_format -- --ignored
//! ```
//!
//! It writes the versions that have no file and never touches one that has.

use std::collections::BTreeSet;
use std::path::PathBuf;

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::{DirectoryCore, HybridSigningKey};

use super::super::session::MemoryDirectoryVersions;
use super::*;

/// Every version in the window, oldest first.
const SPOKEN: &[&str] = &[PEERING_PROTOCOL_MIN, OFFER_EXCHANGE_PROTOCOL];

const DEVICE_SEEDS: ([u8; 32], [u8; 32]) = ([1; 32], [2; 32]);
const EXPORTER: [u8; EXPORTER_LEN] = [3; EXPORTER_LEN];
const DEVICE: Uuid = Uuid::from_u128(0x0A);
const OTHER_DEVICE: Uuid = Uuid::from_u128(0x0B);
const ASSET: Uuid = Uuid::from_u128(0x0C);
const DIRECTORY_VERSION: u64 = 7;
const ADDRESS: &str = "0404040404040404040404040404040404040404040404040404040404040404";

/// The frames of one version and what they were made from. Byte strings are hex.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Golden {
    ed25519_seed: String,
    ml_dsa_seed: String,
    exporter: String,
    frames: BTreeMap<String, String>,
}

fn path(version: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src/peering/channel/golden")
        .join(format!("{version}.json"))
}

fn recorded(version: &str) -> Golden {
    let path = path(version);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e}. A new version needs its fixtures; see this module's docs",
            path.display()
        )
    });
    serde_json::from_str(&text).unwrap()
}

fn trust(key: &HybridSigningKey) -> PinnedTrust {
    let directory = DirectoryCore {
        user_id: Uuid::from_u128(0x0D),
        directory_version: DIRECTORY_VERSION,
        updated_at: "2026-05-16T00:00:00Z".into(),
        devices: vec![DeviceEntry {
            device_id: DEVICE,
            dsk_public: key.verifying_key(),
            dek_public: None,
            added_at: "2026-05-01T00:00:00Z".into(),
            revoked_at: None,
            unknown: BTreeMap::default(),
        }],
        recovery: None,
        unknown: BTreeMap::default(),
    };
    PinnedTrust {
        user_ik: key.verifying_key(),
        directory: directory.sign(key),
    }
}

/// The hello a build whose newest version is `version` sends as `role`.
fn hello(version: &str, role: HandshakeRole) -> PeerHello {
    let key = HybridSigningKey::from_seed_bytes(&DEVICE_SEEDS.0, &DEVICE_SEEDS.1);
    let local = LocalPeer {
        device_id: DEVICE,
        signer: &key,
        trust: &trust(&key),
        versions: &MemoryDirectoryVersions::default(),
    };
    PeerHello {
        peering_protocol: version.to_string(),
        ..build_hello(&local, role, &EXPORTER).unwrap()
    }
}

/// The version that added `message`. A new message does not compile until it names one.
fn since(message: &Message) -> &'static str {
    match message {
        Message::Offer { .. } => OFFER_EXCHANGE_PROTOCOL,
        Message::Listing { .. }
        | Message::Range { .. }
        | Message::RangeReply { .. }
        | Message::Ack { .. }
        | Message::Acked
        | Message::Refused { .. }
        | Message::Done => PEERING_PROTOCOL_MIN,
    }
}

/// Every message, each optional field both present and absent.
fn messages() -> Vec<(&'static str, Message)> {
    let range = |max_len| Message::Range {
        address: ADDRESS.into(),
        start: 5,
        max_len,
    };
    vec![
        ("offer", Message::Offer { pages: 1 }),
        (
            "listing",
            Message::Listing {
                artifacts: vec![Offered {
                    address: ADDRESS.into(),
                    len: 9,
                }],
            },
        ),
        ("listing_empty", Message::Listing { artifacts: vec![] }),
        ("range", range(Some(4))),
        ("range_to_the_ceiling", range(None)),
        ("range_reply", Message::RangeReply { len: 4 }),
        (
            "ack",
            Message::Ack {
                ack: HandOffAck {
                    asset_id: ASSET,
                    hand_off: ADDRESS.into(),
                    delegate_device: OTHER_DEVICE,
                },
            },
        ),
        ("acked", Message::Acked),
        (
            "refused",
            Message::Refused {
                kind: "revoked_device".into(),
                message: "refused".into(),
            },
        ),
        ("done", Message::Done),
    ]
}

/// An offer of `count` addresses. 64 fill the smallest page and 65 take the next size.
fn offer(count: u8) -> Offer {
    Offer::new((0..count).map(|n| Hash32([n; 32])).collect(), 6)
}

async fn hello_frame(hello: &PeerHello) -> Vec<u8> {
    let mut frame = Vec::new();
    write_frame(&mut frame, &encode(hello).unwrap())
        .await
        .unwrap();
    frame
}

async fn tagged_frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::new();
    write_tagged_frame(&mut frame, tag, payload).await.unwrap();
    frame
}

/// What this build sends when it speaks `version`.
async fn written(version: &str) -> Golden {
    let mut frames = BTreeMap::new();
    for (name, role) in [
        ("hello/dialer", HandshakeRole::Dialer),
        ("hello/listener", HandshakeRole::Listener),
    ] {
        frames.insert(name.to_string(), hello_frame(&hello(version, role)).await);
    }
    for (name, message) in messages() {
        if since(&message) <= version {
            let payload = message.encode().unwrap();
            let frame = tagged_frame(TAG_CONTROL, &payload).await;
            frames.insert(format!("message/{name}"), frame);
        }
    }
    if speaks_offers(version) {
        for count in [0, 2, 65] {
            let pages = offer(count).encode_pages();
            assert_eq!(pages.len(), 1);
            let frame = tagged_frame(TAG_DATA, &pages[0]).await;
            frames.insert(format!("offer_page/{count}"), frame);
        }
    }
    frames.insert("data/bytes".into(), tagged_frame(TAG_DATA, b"bytes").await);
    frames.insert("data/empty".into(), tagged_frame(TAG_DATA, b"").await);
    Golden {
        ed25519_seed: hex::encode(DEVICE_SEEDS.0),
        ml_dsa_seed: hex::encode(DEVICE_SEEDS.1),
        exporter: hex::encode(EXPORTER),
        frames: frames
            .into_iter()
            .map(|(name, frame)| (name, hex::encode(frame)))
            .collect(),
    }
}

#[test]
fn the_fixtures_span_the_window() {
    assert_eq!(SPOKEN.first(), Some(&PEERING_PROTOCOL_MIN));
    assert_eq!(SPOKEN.last(), Some(&PEERING_PROTOCOL));
    assert!(SPOKEN.is_sorted());
}

/// Every message's name on the wire, from the type itself: its decoder answers an unknown name
/// with the ones it knows, so no list here has to be kept.
fn declared() -> BTreeSet<String> {
    let refusal = serde_json::from_str::<Message>(r#"{"type":""}"#).unwrap_err();
    let refusal = refusal.to_string();
    let known = refusal
        .strip_prefix("unknown variant ``, expected one of ")
        .unwrap_or_else(|| panic!("the decoder names what it knows: {refusal}"));
    // Quoted in backticks, so every second piece is a name.
    let names = known.split('`').skip(1).step_by(2);
    names.map(str::to_owned).collect()
}

/// The recorded messages are every one there is, by the names they carry on the wire.
#[test]
fn every_message_is_recorded() {
    let golden = recorded(PEERING_PROTOCOL);
    let declared = declared();
    assert!(declared.contains("offer") && declared.contains("done"));
    for name in &declared {
        assert!(
            golden.frames.contains_key(&format!("message/{name}")),
            "{name} has no fixture: add it to `messages`"
        );
    }
    let made = messages();
    let made: BTreeSet<String> = made.iter().map(|(_, m)| m.name().to_owned()).collect();
    assert_eq!(made, declared);
}

/// A change to the bytes of a version that is already spoken fails here. It needs a new version.
#[tokio::test]
async fn the_wire_format_matches_its_fixtures() {
    for version in SPOKEN {
        let (written, recorded) = (written(version).await, recorded(version));
        for (name, frame) in &written.frames {
            assert_eq!(
                Some(frame),
                recorded.frames.get(name),
                "{name} changed in {version}, which is already spoken: add a version instead"
            );
        }
        assert_eq!(written, recorded, "{version}");
    }
}

/// The other direction: a recorded frame is read, and what was read is written back the same.
#[tokio::test]
async fn every_fixture_decodes_and_encodes_to_the_same_bytes() {
    let key = HybridSigningKey::from_seed_bytes(&DEVICE_SEEDS.0, &DEVICE_SEEDS.1);
    for version in SPOKEN {
        for (name, frame) in recorded(version).frames {
            let frame = hex::decode(frame).unwrap();
            let mut wire = frame.as_slice();
            let again = match name.split_once('/').unwrap() {
                ("hello", role) => {
                    let hello = decode(&read_frame(&mut wire).await.unwrap()).unwrap();
                    let from = match role {
                        "dialer" => HandshakeRole::Dialer,
                        _ => HandshakeRole::Listener,
                    };
                    let verified = verify_hello(
                        &hello,
                        from,
                        &EXPORTER,
                        OTHER_DEVICE,
                        &trust(&key),
                        &MemoryDirectoryVersions::default(),
                    );
                    assert_eq!(verified.unwrap(), (DEVICE, (*version).to_string()));
                    hello_frame(&hello).await
                }
                ("message", _) => {
                    let payload = read_tagged_frame(&mut wire, TAG_CONTROL, MAX_FRAME).await;
                    let message = Message::decode(&payload.unwrap()).unwrap();
                    tagged_frame(TAG_CONTROL, &message.encode().unwrap()).await
                }
                ("offer_page", count) => {
                    let page = read_tagged_frame(&mut wire, TAG_DATA, MAX_OFFER_PAGE_BYTES).await;
                    let page = decode_offer_page(&page.unwrap()).unwrap();
                    let read = Offer::from_pages(&[page]).unwrap();
                    assert_eq!(read, offer(count.parse().unwrap()));
                    tagged_frame(TAG_DATA, &read.encode_pages()[0]).await
                }
                _ => {
                    let data = read_tagged_frame(&mut wire, TAG_DATA, MAX_DATA_FRAME).await;
                    tagged_frame(TAG_DATA, &data.unwrap()).await
                }
            };
            assert!(wire.is_empty(), "{version} {name}: bytes left over");
            assert_eq!(again, frame, "{version} {name}");
        }
    }
}

#[tokio::test]
#[ignore = "records the fixtures of a new version"]
async fn record_the_wire_format() {
    for version in SPOKEN {
        let path = path(version);
        if !path.exists() {
            let mut text = serde_json::to_string_pretty(&written(version).await).unwrap();
            text.push('\n');
            std::fs::write(path, text).unwrap();
        }
    }
}
