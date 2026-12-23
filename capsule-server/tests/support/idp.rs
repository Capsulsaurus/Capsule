//! An in-process OpenID Connect provider, speaking the real wire on loopback.
//!
//! Serves the discovery document, a JWK Set and a form-decoding token endpoint that mints
//! EdDSA-signed ID tokens, so `HttpIdentityProvider` is exercised over exactly the bytes a real
//! provider sends: discovery JSON, `application/jwk-set+json`, an
//! `application/x-www-form-urlencoded` `POST`, a compact JWS. Every negative case the relying
//! party has to refuse is a [`Tamper`] on the grant the test issues.
//!
//! `mise run test-rust` runs offline and container-free, so this stands in for the testcontainer
//! provider `design/authentication.md` names; the dex service in `capsule-server/compose.yaml` is
//! the manual run against a real one.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::jwk::{
    AlgorithmParameters, CommonParameters, EllipticCurve, Jwk, JwkSet, KeyAlgorithm,
    OctetKeyPairParameters, OctetKeyPairType,
};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use ring::signature::KeyPair as _;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

/// The `client_id` the provider knows.
pub(crate) const CLIENT_ID: &str = "capsule";

/// How the provider should misbehave when it mints a token for one grant.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum Tamper {
    /// A conforming token.
    #[default]
    None,
    /// `iss` set to this.
    Issuer(String),
    /// `aud` set to this.
    Audience(String),
    /// `exp` an hour in the past.
    Expired,
    /// `nonce` set to this instead of the grant's.
    Nonce(String),
    /// Signed by a key the JWK Set has never published, under a `kid` it never listed.
    UnpublishedKey,
    /// `alg: none`, unsigned.
    AlgNone,
    /// Signed by the published key, then one byte of the signature flipped.
    BadSignature,
    /// Signed under the `kid` of a symmetric (`oct`) key the JWK Set publishes, with `alg`
    /// EdDSA: the key resolves, and cannot verify anything.
    OctKey,
}

/// A code the test issues for the relying party to redeem.
#[derive(Debug, Clone)]
pub(crate) struct Grant {
    pub(crate) code_challenge: String,
    pub(crate) nonce: String,
    pub(crate) redirect_uri: String,
    pub(crate) subject: String,
    pub(crate) email: Option<String>,
    pub(crate) tamper: Tamper,
}

/// One signing key and its published form.
struct Signer {
    kid: String,
    encoding: EncodingKey,
    public: Vec<u8>,
}

impl Signer {
    fn generate(kid: String) -> Self {
        let der = ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
            .expect("the platform generates keys");
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(der.as_ref())
            .expect("a key just generated parses");
        Self {
            kid,
            encoding: EncodingKey::from_ed_der(der.as_ref()),
            public: pair.public_key().as_ref().to_vec(),
        }
    }

    fn jwk(&self) -> Jwk {
        Jwk {
            common: CommonParameters {
                key_id: Some(self.kid.clone()),
                key_algorithm: Some(KeyAlgorithm::EdDSA),
                ..CommonParameters::default()
            },
            algorithm: AlgorithmParameters::OctetKeyPair(OctetKeyPairParameters {
                key_type: OctetKeyPairType::OctetKeyPair,
                curve: EllipticCurve::Ed25519,
                x: URL_SAFE_NO_PAD.encode(&self.public),
            }),
        }
    }
}

/// Who approved a device authorization, and how the token minted for it misbehaves.
#[derive(Debug, Clone)]
pub(crate) struct DeviceApproval {
    pub(crate) subject: String,
    pub(crate) email: Option<String>,
    /// `Tamper::Nonce` puts a nonce in the token, which a device grant's token must not carry.
    pub(crate) tamper: Tamper,
}

/// Where one device authorization stands at the provider.
#[derive(Debug, Clone)]
enum DeviceState {
    /// The person has not finished: `authorization_pending`.
    Pending,
    /// Answer the next poll `slow_down`, then pending again.
    SlowDown,
    /// The person declined: `access_denied`, from now on.
    Denied,
    /// The code lapsed: `expired_token`, from now on.
    Expired,
    /// The person approved: the next poll is issued tokens, once.
    Approved(DeviceApproval),
}

struct State {
    issuer: String,
    /// Whether discovery names a device endpoint and the endpoint answers.
    device_offered: AtomicBool,
    /// The refusal the device endpoint answers with instead of a code: a status and the
    /// `error` member (empty for a body without one), or none.
    device_refusal: Mutex<Option<(u16, &'static str)>>,
    /// The `interval` the device endpoint publishes, or none.
    device_interval: Mutex<Option<u64>>,
    /// Every device code issued, by code.
    devices: Mutex<BTreeMap<String, DeviceState>>,
    device_hits: AtomicUsize,
    /// Every key the JWK Set publishes; the last one signs.
    published: Mutex<Vec<Signer>>,
    /// Symmetric keys the JWK Set publishes beside them, by `kid`.
    oct_keys: Mutex<Vec<String>>,
    grants: Mutex<BTreeMap<String, Grant>>,
    next_code: AtomicUsize,
    discovery_hits: AtomicUsize,
    jwks_hits: AtomicUsize,
    token_hits: AtomicUsize,
    discovery_down: AtomicBool,
}

/// A running mock provider. Dropping it aborts the accept loop and every connection.
pub(crate) struct MockIdp {
    state: Arc<State>,
    handle: tokio::task::JoinHandle<()>,
    /// The private CA's certificate, PEM, when the provider serves TLS.
    ca_pem: Option<String>,
}

/// `der` as a PEM `CERTIFICATE` block (RFC 7468), without rcgen's `pem` feature.
fn pem_of(der: &[u8]) -> String {
    let body = base64::engine::general_purpose::STANDARD.encode(der);
    let lines: Vec<&str> = body
        .as_bytes()
        .chunks(64)
        .map(|chunk| std::str::from_utf8(chunk).expect("base64 is ASCII"))
        .collect();
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        lines.join("\n")
    )
}

/// A private CA and the leaf it signed for `127.0.0.1`, for the TLS provider.
struct PrivateCa {
    ca_pem: String,
    config: Arc<rustls::ServerConfig>,
}

impl PrivateCa {
    fn generate() -> Self {
        let ca_key = rcgen::KeyPair::generate().expect("a CA key");
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("params");
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).expect("a CA certificate");

        let leaf_key = rcgen::KeyPair::generate().expect("a leaf key");
        let leaf_params =
            rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()]).expect("params");
        let leaf = leaf_params
            .signed_by(&leaf_key, &rcgen::Issuer::from_params(&ca_params, &ca_key))
            .expect("a leaf signed by the CA");

        // The provider is named: reqwest's `rustls` enables aws-lc-rs beside this crate's `ring`,
        // so rustls has no single process default to fall back on.
        let config = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone(), ca.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
        )
        .expect("a server config");
        Self {
            ca_pem: pem_of(ca.der()),
            config: Arc::new(config),
        }
    }
}

impl Drop for MockIdp {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl MockIdp {
    /// Bind on loopback and start serving plain HTTP, with one published key.
    pub(crate) async fn start() -> Self {
        Self::start_with(None).await
    }

    /// The same provider behind TLS, with a leaf signed by a private CA the test can read.
    ///
    /// Its issuer is `https://127.0.0.1:{port}/idp`, so nothing about it is the loopback
    /// carve-out: the relying party has to trust the CA, which is what `OIDC_CA_BUNDLE` is for.
    pub(crate) async fn start_tls() -> Self {
        Self::start_with(Some(PrivateCa::generate())).await
    }

    async fn start_with(tls: Option<PrivateCa>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback binds");
        let addr = listener.local_addr().expect("a bound address");
        let scheme = if tls.is_some() { "https" } else { "http" };
        let ca_pem = tls.as_ref().map(|ca| ca.ca_pem.clone());
        let acceptor = tls.map(|ca| tokio_rustls::TlsAcceptor::from(ca.config));
        let state = Arc::new(State {
            issuer: format!("{scheme}://{addr}/idp"),
            device_offered: AtomicBool::new(true),
            device_refusal: Mutex::new(None),
            device_interval: Mutex::new(Some(5)),
            devices: Mutex::new(BTreeMap::new()),
            device_hits: AtomicUsize::new(0),
            published: Mutex::new(vec![Signer::generate("k1".to_owned())]),
            oct_keys: Mutex::new(Vec::new()),
            grants: Mutex::new(BTreeMap::new()),
            next_code: AtomicUsize::new(1),
            discovery_hits: AtomicUsize::new(0),
            jwks_hits: AtomicUsize::new(0),
            token_hits: AtomicUsize::new(0),
            discovery_down: AtomicBool::new(false),
        });
        let serving = Arc::clone(&state);
        let handle = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                while connections.try_join_next().is_some() {}
                let state = Arc::clone(&serving);
                let acceptor = acceptor.clone();
                connections.spawn(async move {
                    match acceptor {
                        Some(acceptor) => {
                            // A handshake the client refuses (an untrusted CA) ends here, which
                            // is the refusal the `OIDC_CA_BUNDLE` case asserts from the other side.
                            if let Ok(stream) = acceptor.accept(stream).await {
                                serve(stream, state).await;
                            }
                        }
                        None => serve(stream, state).await,
                    }
                });
            }
        });
        Self {
            state,
            handle,
            ca_pem,
        }
    }

    /// The private CA's certificate, PEM — what an operator would put in `OIDC_CA_BUNDLE`.
    pub(crate) fn ca_pem(&self) -> &str {
        self.ca_pem.as_deref().expect("started with start_tls")
    }

    /// The issuer the relying party is configured with. Loopback `http`, the carve-out.
    pub(crate) fn issuer(&self) -> String {
        self.state.issuer.clone()
    }

    /// Issue a code the token endpoint will redeem for a token minted from `grant`.
    pub(crate) fn grant(&self, grant: Grant) -> String {
        let code = format!(
            "code-{}",
            self.state.next_code.fetch_add(1, Ordering::SeqCst)
        );
        lock(&self.state.grants).insert(code.clone(), grant);
        code
    }

    /// Publish a new key and sign with it from now on.
    pub(crate) fn rotate(&self, kid: &str) {
        lock(&self.state.published).push(Signer::generate(kid.to_owned()));
    }

    /// Publish a symmetric key under `kid`, as a misconfigured provider might.
    pub(crate) fn publish_oct_key(&self, kid: &str) {
        lock(&self.state.oct_keys).push(kid.to_owned());
    }

    /// Whether the discovery endpoint answers at all.
    pub(crate) fn set_discovery_down(&self, down: bool) {
        self.state.discovery_down.store(down, Ordering::SeqCst);
    }

    pub(crate) fn discovery_hits(&self) -> usize {
        self.state.discovery_hits.load(Ordering::SeqCst)
    }

    pub(crate) fn jwks_hits(&self) -> usize {
        self.state.jwks_hits.load(Ordering::SeqCst)
    }

    pub(crate) fn token_hits(&self) -> usize {
        self.state.token_hits.load(Ordering::SeqCst)
    }

    pub(crate) fn device_hits(&self) -> usize {
        self.state.device_hits.load(Ordering::SeqCst)
    }

    /// Whether discovery names a device endpoint at all.
    pub(crate) fn set_device_offered(&self, offered: bool) {
        self.state.device_offered.store(offered, Ordering::SeqCst);
    }

    /// Make the device endpoint answer `status` with `error` as its `error` member (no member
    /// when `error` is empty), or, with none, issue codes again.
    pub(crate) fn set_device_refusal(&self, refusal: Option<(u16, &'static str)>) {
        *lock(&self.state.device_refusal) = refusal;
    }

    /// The `interval` the device endpoint publishes; `None` omits the member.
    pub(crate) fn set_device_interval(&self, interval: Option<u64>) {
        *lock(&self.state.device_interval) = interval;
    }

    fn set_device(&self, device_code: &str, to: DeviceState) {
        let mut devices = lock(&self.state.devices);
        let device = devices
            .get_mut(device_code)
            .expect("the device code was issued");
        *device = to;
    }

    /// The person approves `device_code`.
    pub(crate) fn approve_device(&self, device_code: &str, approval: DeviceApproval) {
        self.set_device(device_code, DeviceState::Approved(approval));
    }

    /// The person declines `device_code`.
    pub(crate) fn deny_device(&self, device_code: &str) {
        self.set_device(device_code, DeviceState::Denied);
    }

    /// `device_code` lapses.
    pub(crate) fn expire_device(&self, device_code: &str) {
        self.set_device(device_code, DeviceState::Expired);
    }

    /// The next poll of `device_code` is answered `slow_down`.
    pub(crate) fn slow_down_device(&self, device_code: &str) {
        self.set_device(device_code, DeviceState::SlowDown);
    }
}

/// The relying party's `code_challenge`, S256 (RFC 7636 §4.2).
fn challenge_of(verifier: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest.as_ref())
}

/// The token endpoint: verify the grant and mint the ID token.
fn token_response(
    state: &State,
    form: &BTreeMap<String, String>,
    basic: Option<&str>,
) -> (u16, String) {
    let refuse = |error: &str, description: &str| {
        (
            400,
            serde_json::json!({ "error": error, "error_description": description }).to_string(),
        )
    };
    if form.get("grant_type").map(String::as_str) != Some("authorization_code") {
        return refuse("unsupported_grant_type", "only authorization_code");
    }
    // A public client names itself in the body; a confidential one authenticates instead.
    let client_id = form
        .get("client_id")
        .cloned()
        .or_else(|| basic.map(str::to_owned));
    if client_id.as_deref() != Some(CLIENT_ID) {
        return refuse("invalid_client", "unknown client");
    }
    let Some(code) = form.get("code") else {
        return refuse("invalid_request", "no code");
    };
    // Single-use at the provider, like a real one.
    let Some(grant) = lock(&state.grants).remove(code) else {
        return refuse("invalid_grant", "unknown or spent code");
    };
    if form.get("redirect_uri") != Some(&grant.redirect_uri) {
        return refuse("invalid_grant", "redirect_uri mismatch");
    }
    let verifier_ok = form
        .get("code_verifier")
        .is_some_and(|verifier| challenge_of(verifier) == grant.code_challenge);
    if !verifier_ok {
        return refuse("invalid_grant", "PKCE verification failed");
    }

    let id_token = mint_id_token(
        state,
        &grant.subject,
        grant.email.as_deref(),
        Some(&grant.nonce),
        &grant.tamper,
    );
    issued(&id_token)
}

/// The token endpoint's success body around `id_token`.
fn issued(id_token: &str) -> (u16, String) {
    (
        200,
        serde_json::json!({
            "id_token": id_token,
            "access_token": "opaque-access-token",
            "token_type": "Bearer",
        })
        .to_string(),
    )
}

/// The token endpoint's answer to a device-code poll (RFC 8628 §3.4–3.5).
fn device_token_response(state: &State, form: &BTreeMap<String, String>) -> (u16, String) {
    let refuse = |error: &str| (400, serde_json::json!({ "error": error }).to_string());
    if form.get("client_id").map(String::as_str) != Some(CLIENT_ID) {
        return refuse("invalid_client");
    }
    let Some(code) = form.get("device_code") else {
        return refuse("invalid_request");
    };
    let mut devices = lock(&state.devices);
    let Some(device) = devices.get_mut(code) else {
        return refuse("invalid_grant");
    };
    match std::mem::replace(device, DeviceState::Pending) {
        DeviceState::Pending => refuse("authorization_pending"),
        DeviceState::SlowDown => refuse("slow_down"),
        DeviceState::Denied => {
            *device = DeviceState::Denied;
            refuse("access_denied")
        }
        DeviceState::Expired => {
            *device = DeviceState::Expired;
            refuse("expired_token")
        }
        DeviceState::Approved(approval) => {
            // Single-use, like a real provider: the code is spent once its tokens are taken.
            devices.remove(code);
            drop(devices);
            let nonce = match &approval.tamper {
                Tamper::Nonce(nonce) => Some(nonce.as_str()),
                _ => None,
            };
            let id_token = mint_id_token(
                state,
                &approval.subject,
                approval.email.as_deref(),
                nonce,
                &approval.tamper,
            );
            issued(&id_token)
        }
    }
}

/// The device authorization endpoint (RFC 8628 §3.1–3.2).
fn device_code_response(state: &State, form: &BTreeMap<String, String>) -> (u16, String) {
    if form.get("client_id").map(String::as_str) != Some(CLIENT_ID) {
        return (
            401,
            serde_json::json!({ "error": "invalid_client" }).to_string(),
        );
    }
    if !form
        .get("scope")
        .is_some_and(|scope| scope.split(' ').any(|s| s == "openid"))
    {
        return (
            400,
            serde_json::json!({ "error": "invalid_scope" }).to_string(),
        );
    }
    let n = state.next_code.fetch_add(1, Ordering::SeqCst);
    let device_code = format!("device-{n}");
    let user_code = format!("USER-{n}");
    lock(&state.devices).insert(device_code.clone(), DeviceState::Pending);
    let mut body = serde_json::json!({
        "device_code": device_code,
        "user_code": user_code,
        "verification_uri": format!("{}/device", state.issuer),
        "verification_uri_complete": format!("{}/device?user_code={user_code}", state.issuer),
        "expires_in": 600,
    });
    if let Some(interval) = *lock(&state.device_interval) {
        body["interval"] = serde_json::json!(interval);
    }
    (200, body.to_string())
}

/// How long before it mints a token the provider says the person presented a credential, in
/// seconds: a cookie answered, which is what `auth_time` exists to report.
pub(crate) const AUTHENTICATED_AGO: i64 = 1234;

/// An ID token for `subject`, signed as `tamper` says.
fn mint_id_token(
    state: &State,
    subject: &str,
    email: Option<&str>,
    nonce: Option<&str>,
    tamper: &Tamper,
) -> String {
    let now = jiff::Timestamp::now().as_second();
    let mut claims = serde_json::json!({
        "iss": state.issuer,
        "sub": subject,
        "aud": CLIENT_ID,
        // Three hours, not the five minutes a real provider mints: the relying party under
        // test judges time by a clock the tests move forward by more than an hour to exercise
        // the key-cache ceiling, and a five-minute token would expire under it.
        "exp": now + 3 * 3600,
        "iat": now,
        "auth_time": now - AUTHENTICATED_AGO,
    });
    if let Some(nonce) = nonce {
        claims["nonce"] = serde_json::json!(nonce);
    }
    if let Some(email) = email {
        claims["email"] = serde_json::json!(email);
        claims["email_verified"] = serde_json::json!(true);
    }
    match tamper {
        Tamper::None
        | Tamper::UnpublishedKey
        | Tamper::AlgNone
        | Tamper::BadSignature
        | Tamper::OctKey => {}
        Tamper::Issuer(issuer) => claims["iss"] = serde_json::json!(issuer),
        Tamper::Audience(audience) => claims["aud"] = serde_json::json!(audience),
        Tamper::Expired => claims["exp"] = serde_json::json!(now - 3600),
        Tamper::Nonce(nonce) => claims["nonce"] = serde_json::json!(nonce),
    }

    match tamper {
        Tamper::AlgNone => {
            let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
            let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
            format!("{header}.{payload}.")
        }
        Tamper::UnpublishedKey => {
            let rogue = Signer::generate("k-never-published".to_owned());
            let mut header = Header::new(Algorithm::EdDSA);
            header.kid = Some(rogue.kid.clone());
            jsonwebtoken::encode(&header, &claims, &rogue.encoding).expect("the key signs")
        }
        Tamper::OctKey => {
            let kid = lock(&state.oct_keys)
                .last()
                .cloned()
                .expect("publish_oct_key was called");
            let rogue = Signer::generate(kid.clone());
            let mut header = Header::new(Algorithm::EdDSA);
            header.kid = Some(kid);
            jsonwebtoken::encode(&header, &claims, &rogue.encoding).expect("the key signs")
        }
        Tamper::BadSignature => {
            let published = lock(&state.published);
            let signer = published.last().expect("a signing key");
            let mut header = Header::new(Algorithm::EdDSA);
            header.kid = Some(signer.kid.clone());
            let token =
                jsonwebtoken::encode(&header, &claims, &signer.encoding).expect("the key signs");
            // Flip the first character of the signature to a different base64url character.
            // The first, not the last: the last symbol of an unpadded base64url string carries
            // padding bits, so not every character is valid there and the token would be
            // malformed rather than mis-signed.
            let mut bytes = token.into_bytes();
            let signature_start = bytes
                .iter()
                .rposition(|byte| *byte == b'.')
                .expect("a compact JWS has two dots")
                + 1;
            let first = &mut bytes[signature_start];
            *first = if *first == b'A' { b'B' } else { b'A' };
            String::from_utf8(bytes).expect("still ASCII")
        }
        _ => {
            let published = lock(&state.published);
            let signer = published.last().expect("a signing key");
            let mut header = Header::new(Algorithm::EdDSA);
            header.kid = Some(signer.kid.clone());
            jsonwebtoken::encode(&header, &claims, &signer.encoding).expect("the key signs")
        }
    }
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, state: Arc<State>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos;
        }
        match stream.read(&mut tmp).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut content_length = 0usize;
    let mut basic = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            if name.eq_ignore_ascii_case("authorization")
                && let Some(encoded) = value.strip_prefix("Basic ")
                && let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(encoded)
                && let Ok(text) = String::from_utf8(decoded)
                && let Some((user, _)) = text.split_once(':')
            {
                basic = Some(user.to_owned());
            }
        }
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut tmp).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
        }
    }
    body.truncate(content_length);

    let (status, content_type, payload) = match (method.as_str(), path.as_str()) {
        ("GET", "/idp/.well-known/openid-configuration") => {
            state.discovery_hits.fetch_add(1, Ordering::SeqCst);
            if state.discovery_down.load(Ordering::SeqCst) {
                (503, "text/plain", "down".to_owned())
            } else {
                let base = state.issuer.trim_end_matches("/idp");
                let mut document = serde_json::json!({
                    "issuer": state.issuer,
                    "authorization_endpoint": format!("{base}/idp/authorize"),
                    "token_endpoint": format!("{base}/idp/token"),
                    "jwks_uri": format!("{base}/idp/keys"),
                    "response_types_supported": ["code"],
                    "subject_types_supported": ["public"],
                    "id_token_signing_alg_values_supported": ["EdDSA"],
                });
                if state.device_offered.load(Ordering::SeqCst) {
                    document["device_authorization_endpoint"] =
                        serde_json::json!(format!("{base}/idp/device/code"));
                }
                (200, "application/json", document.to_string())
            }
        }
        ("GET", "/idp/keys") => {
            state.jwks_hits.fetch_add(1, Ordering::SeqCst);
            let mut keys: Vec<Jwk> = lock(&state.published).iter().map(Signer::jwk).collect();
            keys.extend(lock(&state.oct_keys).iter().map(|kid| Jwk {
                common: CommonParameters {
                    key_id: Some(kid.clone()),
                    key_algorithm: Some(KeyAlgorithm::HS256),
                    ..CommonParameters::default()
                },
                algorithm: AlgorithmParameters::OctetKey(jsonwebtoken::jwk::OctetKeyParameters {
                    key_type: jsonwebtoken::jwk::OctetKeyType::Octet,
                    value: URL_SAFE_NO_PAD.encode(b"a shared secret"),
                }),
            }));
            let set = JwkSet { keys };
            (
                200,
                "application/jwk-set+json",
                serde_json::to_string(&set).expect("a set serializes"),
            )
        }
        ("POST", "/idp/token") => {
            state.token_hits.fetch_add(1, Ordering::SeqCst);
            let form = form_of(&body);
            let (status, payload) = if form.get("grant_type").map(String::as_str)
                == Some("urn:ietf:params:oauth:grant-type:device_code")
            {
                device_token_response(&state, &form)
            } else {
                token_response(&state, &form, basic.as_deref())
            };
            (status, "application/json", payload)
        }
        ("POST", "/idp/device/code") if state.device_offered.load(Ordering::SeqCst) => {
            state.device_hits.fetch_add(1, Ordering::SeqCst);
            let refusal = *lock(&state.device_refusal);
            let (status, payload) = match refusal {
                Some((status, "")) => (status, "{}".to_owned()),
                Some((status, error)) => {
                    (status, serde_json::json!({ "error": error }).to_string())
                }
                None => device_code_response(&state, &form_of(&body)),
            };
            (status, "application/json", payload)
        }
        _ => (404, "text/plain", "no such route".to_owned()),
    };

    let response = format!(
        "HTTP/1.1 {status} STATUS\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
}

/// A form body, decoded. `Url` decodes form bodies for free; the query-pair parser is the form
/// parser.
fn form_of(body: &[u8]) -> BTreeMap<String, String> {
    reqwest::Url::parse(&format!("http://x/?{}", String::from_utf8_lossy(body))).map_or_default(
        |url| {
            url.query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect()
        },
    )
}

/// The address the mock is bound to, for a case that wants to name it.
#[allow(dead_code, reason = "kept for a case that reads the socket address")]
pub(crate) fn address_of(issuer: &str) -> SocketAddr {
    reqwest::Url::parse(issuer)
        .ok()
        .and_then(|url| url.socket_addrs(|| None).ok())
        .and_then(|addrs| addrs.first().copied())
        .expect("the issuer names a loopback socket")
}
