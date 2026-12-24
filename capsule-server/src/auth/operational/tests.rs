use serde_json::{Value, json};

use super::*;

const KIND: SignedKind = SignedKind::SessionToken;

/// The bytes a signature's Ed25519 half takes.
const CLASSICAL: usize = 64;

fn pkcs8() -> Vec<u8> {
    ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
        .expect("a key generates")
        .as_ref()
        .to_vec()
}

fn read(key: &OperationalKey, token: &str) -> Result<Value, TokenRefusal> {
    read_token(&key.verifying_key(), KIND, token)
}

/// `token` with its signature replaced by what `edit` makes of the signature's bytes.
fn with_signature(token: &str, edit: impl FnOnce(&[u8]) -> Vec<u8>) -> String {
    let (signed, signature) = token.rsplit_once('.').expect("a signature");
    let signature = BASE64URL.decode(signature).expect("base64url");
    format!("{signed}.{}", BASE64URL.encode(edit(&signature)))
}

#[test]
fn both_halves_of_the_key_come_from_the_configured_document() {
    use ring::signature::KeyPair as _;
    let der = pkcs8();
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(&der).expect("it parses");
    let key = OperationalKey::from_pkcs8(&der).expect("it reads");
    assert_eq!(&key.public_key()[..32], pair.public_key().as_ref());
    assert_eq!(key.public_key().len(), 32 + 1952);
    let again = OperationalKey::from_pkcs8(&der).expect("it reads");
    assert_eq!(key.public_key(), again.public_key());

    // The version 1 document `openssl genpkey` writes, which has no public half.
    let mut version_1 = vec![0x30, 0x2e];
    version_1.extend_from_slice(&der[2..48]);
    version_1[4] = 0;
    let first = OperationalKey::from_pkcs8(&version_1).expect("version 1 reads");
    assert_eq!(first.public_key(), key.public_key());

    assert!(OperationalKey::from_pkcs8(b"not a key").is_err());
}

#[test]
fn a_token_reads_back_under_its_key_and_its_kind_only() {
    let key = OperationalKey::from_seed(&[7; 32]);
    let token = key
        .sign_token(KIND, &json!({"sub": "user"}))
        .expect("it signs");
    assert_eq!(read(&key, &token), Ok(json!({"sub": "user"})));
    assert_eq!(
        key.sign_token(KIND, &json!({"sub": "user"}))
            .expect("it signs"),
        token,
        "the same claims give the same token"
    );
    assert_eq!(
        read(&OperationalKey::from_seed(&[8; 32]), &token),
        Err(TokenRefusal::Signature)
    );
    assert_eq!(
        read_token::<Value>(
            &key.verifying_key(),
            SignedKind::FederationCapability,
            &token
        ),
        Err(TokenRefusal::Signature)
    );
}

#[test]
fn a_token_with_one_half_of_its_signature_is_refused() {
    let key = OperationalKey::from_seed(&[7; 32]);
    let token = key
        .sign_token(KIND, &json!({"sub": "user"}))
        .expect("it signs");
    let other = OperationalKey::from_seed(&[8; 32]);
    let foreign = other.sign(KIND, b"something else").to_bytes();

    let classical_only = with_signature(&token, |signature| signature[..CLASSICAL].to_vec());
    let post_quantum_only = with_signature(&token, |signature| signature[CLASSICAL..].to_vec());
    let bad_post_quantum = with_signature(&token, |signature| {
        [&signature[..CLASSICAL], &foreign[CLASSICAL..]].concat()
    });
    let bad_classical = with_signature(&token, |signature| {
        [&foreign[..CLASSICAL], &signature[CLASSICAL..]].concat()
    });
    for forged in [
        classical_only,
        post_quantum_only,
        bad_post_quantum,
        bad_classical,
        with_signature(&token, |_| Vec::new()),
    ] {
        assert_eq!(read(&key, &forged), Err(TokenRefusal::Signature));
    }
}

#[test]
fn a_token_that_names_another_algorithm_is_refused_unread() {
    let key = OperationalKey::from_seed(&[7; 32]);
    let payload = BASE64URL.encode(br#"{"sub":"user"}"#);
    for header in [
        r#"{"alg":"none","typ":"JWT"}"#,
        r#"{"alg":"EdDSA","typ":"JWT"}"#,
        r#"{"typ":"JWT","alg":"hybrid-ed25519-mldsa65"}"#,
    ] {
        // Signed by the real key over exactly these bytes: only the header is at fault.
        let signed = format!("{}.{payload}", BASE64URL.encode(header));
        let signature = BASE64URL.encode(key.sign(KIND, signed.as_bytes()).to_bytes());
        assert_eq!(
            read(&key, &format!("{signed}.{signature}")),
            Err(TokenRefusal::Form),
            "{header}"
        );
    }
    for garbage in ["", ".", "..", "a.b", "a.b.c", "Bearer x"] {
        assert_eq!(read(&key, garbage), Err(TokenRefusal::Form), "{garbage:?}");
    }
}

/// nginx, the smallest of the common reverse proxies, allows 8 KiB for one header line and refuses
/// a longer one. HTTP/2 stacks commonly stop at 16 KiB for all the headers together.
#[test]
fn a_signed_request_fits_the_header_limits_of_a_reverse_proxy() {
    let clock = std::sync::Arc::new(crate::store::memory::ManualClock::default());
    let codec = crate::federation::CapabilityCodec::from_pkcs8(&pkcs8(), "h".repeat(253), clock)
        .expect("it parses");
    // Names at the longest a domain name may be.
    let capability = codec
        .mint(&crate::federation::MintRequest {
            peer: crate::federation::PeerId::new("p".repeat(253)),
            album: crate::store::AlbumId::new("01937b7c-0000-7000-8000-00000000a1b0"),
            scope: crate::federation::Scope::ReadDerivativeOnly,
            min_protocol_version: "2026-06-01".to_owned(),
            ttl: jiff::SignedDuration::from_hours(6),
        })
        .expect("it mints")
        .token;
    assert!(capability.len() <= crate::federation::subscriptions::MAX_CAPABILITY_BYTES);
    let bearer = format!("Authorization: Bearer {capability}\r\n");
    let signature = crate::federation::scheme::RequestClaim::new(
        "GET",
        "/v1/sync",
        &capability,
        1_767_225_600,
        &"n".repeat(crate::federation::scheme::MAX_NONCE_CHARS),
    )
    .sign(&OperationalKey::from_seed(&[7; 32]))
    .expect("it encodes")
    .to_header_value();
    let presentation = format!("X-Capsule-Request-Signature: {signature}\r\n");
    for line in [&bearer, &presentation] {
        assert!(line.len() <= 8 * 1024, "{} bytes", line.len());
    }
    assert!(bearer.len() + presentation.len() <= 12 * 1024);
}

#[test]
fn the_key_never_prints_itself() {
    assert_eq!(
        format!("{:?}", OperationalKey::from_seed(&[7; 32])),
        "OperationalKey(<redacted>)"
    );
}
