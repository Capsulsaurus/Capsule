//! The web client's calls to its server: the client `build.rs` generates from the committed
//! contract, behind one exported class (networking doc, One HTTP Stack).
//!
//! Each method is one operation. It takes the operation's body as the object the contract
//! describes and resolves to the object the server answered, both typed by the interfaces
//! `build.rs` derives from the same document. What stays in TypeScript is orchestration: when to
//! refresh a session, what a refusal means to the person looking at it.
//!
//! A call that does not succeed throws an `ApiFailure`: an `Error` that carries the status, the
//! stable `error.*` code and the body as the server sent them, whichever status it chose and
//! whoever answered in its place.

use std::future::Future;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, PoisonError};

use bytes::{Bytes, BytesMut};
use capsule_core::crypto::primitives::PROTOCOL_VERSION;
use capsule_core::crypto::provenance::continuity::Continuity;
use capsule_core::sharing::MAX_SHARE_RECORD_LEN;
use http_body_util::{BodyExt as _, Limited};
use secrecy::SecretString;
use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::prelude::*;

use crate::sync::ResyncedEntry;

/// The generated client. Its lints are the generator's to keep.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    dead_code,
    missing_docs,
    unreachable_pub,
    unused_imports,
    rustdoc::broken_intra_doc_links,
    reason = "generated code"
)]
mod rest {
    include!(concat!(env!("OUT_DIR"), "/api_client.rs"));
}

/// The interfaces of the bodies the methods below take and resolve to.
#[wasm_bindgen(typescript_custom_section)]
const CONTRACT: &str = include_str!(concat!(env!("OUT_DIR"), "/contract.d.ts"));

#[wasm_bindgen(typescript_custom_section)]
const OUTCOMES: &str = r"
/**
 * What a door that opens a session answered: exactly one member is present.
 */
export interface SignIn {
    /**
     * The session, when the sign-in is complete.
     */
    readonly tokens?: TokenResponse;
    /**
     * The challenge a code from the second factor completes, when the account has one.
     */
    readonly second_factor?: SecondFactorChallenge;
}

/**
 * Where a drop's upload stands after a chunk.
 */
export interface ChunkReceipt {
    /**
     * The next byte the server expects, when it said.
     */
    readonly offset?: number;
    /**
     * The upload's status, when the server named one.
     */
    readonly status?: string;
}

/**
 * What every method throws when its call does not succeed.
 */
export interface ApiFailure extends Error {
    /**
     * The status answered, or `0` when nothing was.
     */
    readonly status: number;
    /**
     * The stable `error.*` code, when the answer was a problem document.
     */
    readonly code?: string;
    /**
     * The `Retry-After` header as sent: seconds, or an HTTP date.
     */
    readonly retryAfter?: string;
    /**
     * The members of the answer's body, when it was a JSON object.
     */
    readonly body?: Record<string, unknown>;
}
";

/// The most a JSON answer or a sealed record may hold: past the largest feed page.
const MAX_ANSWER_BYTES: usize = 64 * 1024 * 1024;

/// The most one shared original may hold. The tab keeps the ciphertext and the plaintext both,
/// and a wasm module addresses 4 GiB.
const MAX_BLOB_BYTES: usize = 1024 * 1024 * 1024;

/// The most one provenance record may hold, as `capsule-sdk` reads one.
const MAX_RECORD_BYTES: usize = 1024 * 1024;

/// The most of a refusal that is read; a longer one is dropped, and its status kept.
const MAX_REFUSAL_BYTES: usize = 64 * 1024;

/// The protocol date this build speaks, sent with every gated call.
#[wasm_bindgen(js_name = protocolVersion)]
#[must_use]
pub fn protocol_version() -> String {
    PROTOCOL_VERSION.to_owned()
}

/// A refusal as it arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Refusal {
    status: u16,
    retry_after: Option<String>,
    body: Bytes,
}

impl Refusal {
    /// The body's members, when it is a JSON object.
    fn members(&self) -> Option<serde_json::Map<String, serde_json::Value>> {
        serde_json::from_slice(&self.body).ok()
    }
}

/// The layer that keeps a call's refusal. The generated errors have one type per operation and
/// none for a status the document does not declare, and a page reads every refusal alike.
#[derive(Debug)]
struct Keep {
    inner: Arc<dyn rest::HttpBackend>,
    refusal: Met,
}

impl rest::HttpBackend for Keep {
    fn execute(&self, request: http::Request<rest::HttpBody>) -> rest::ExecuteFuture<'_> {
        Box::pin(async move {
            let response = self.inner.execute(request).await?;
            if response.status().is_success() {
                return Ok(response);
            }
            let (parts, body) = response.into_parts();
            let mut body = Limited::new(body, MAX_REFUSAL_BYTES);
            let mut held = BytesMut::new();
            // Cut short or too long, what the answer said is lost and its status is not.
            loop {
                match body.frame().await {
                    None => break,
                    Some(Ok(frame)) => {
                        if let Ok(data) = frame.into_data() {
                            held.extend_from_slice(&data);
                        }
                    }
                    Some(Err(_)) => {
                        held.clear();
                        break;
                    }
                }
            }
            let held = held.freeze();
            *self.refusal.lock().unwrap_or_else(PoisonError::into_inner) = Some(Refusal {
                status: parts.status.as_u16(),
                retry_after: parts
                    .headers
                    .get(http::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned),
                body: held.clone(),
            });
            Ok(http::Response::from_parts(parts, held.into()))
        })
    }
}

/// An `Error` carrying `members`.
fn failure(message: &str, status: u16, refusal: Option<&Refusal>) -> JsValue {
    let error = js_sys::Error::new(message);
    error.set_name("ApiFailure");
    let set = |name: &str, value: JsValue| {
        // Setting a member of a fresh, extensible object cannot fail.
        let _ = js_sys::Reflect::set(&error, &name.into(), &value);
    };
    set("status", status.into());
    if let Some(refusal) = refusal {
        if let Some(wait) = &refusal.retry_after {
            set("retryAfter", wait.into());
        }
        if let Some(members) = refusal.members() {
            if let Some(code) = members.get("code").and_then(serde_json::Value::as_str) {
                set("code", code.into());
            }
            if let Ok(body) = to_js(&members) {
                set("body", body);
            }
        }
    }
    error.into()
}

/// `value` as the plain object `JSON.parse` would make of it.
fn to_js(value: &impl Serialize) -> Result<JsValue, JsValue> {
    let text =
        serde_json::to_string(value).map_err(|error| failure(&error.to_string(), 0, None))?;
    js_sys::JSON::parse(&text)
}

/// The body a caller built, as the contract's type.
fn from_js<T: DeserializeOwned>(value: &JsValue) -> Result<T, JsValue> {
    let text = js_sys::JSON::stringify(value)?;
    serde_json::from_str(&String::from(text))
        .map_err(|error| failure(&format!("not the body this call takes: {error}"), 0, None))
}

/// The refusal one call met, once it has.
type Met = Arc<Mutex<Option<Refusal>>>;

/// What a call that did not succeed throws: the refusal it met, else what stopped it.
fn thrown(met: &Met, stopped: &str, status: Option<http::StatusCode>) -> JsValue {
    let refusal = met.lock().unwrap_or_else(PoisonError::into_inner).take();
    let Some(refusal) = refusal else {
        return failure(stopped, status.map_or(0, |status| status.as_u16()), None);
    };
    let detail = refusal
        .members()
        .and_then(|members| Some(members.get("detail")?.as_str()?.to_owned()));
    let said = detail.unwrap_or_else(|| format!("HTTP {}", refusal.status));
    failure(&said, refusal.status, Some(&refusal))
}

/// A server, and the session its calls are made in.
#[wasm_bindgen]
pub struct CapsuleApi {
    base: String,
    token: Option<SecretString>,
}

// One `call` is compiled per operation, so what does not depend on the operation is outside it.
impl CapsuleApi {
    /// A client for one call, and where the refusal it meets is kept.
    fn client(&self, limit: usize) -> Result<(rest::Client, Met), JsValue> {
        let met = Met::default();
        let backend = Keep {
            inner: Arc::new(rest::ReqwestBackend::new(reqwest::Client::new())),
            refusal: Arc::clone(&met),
        };
        // The exempt operations declare no handshake, and every request carries one (G4).
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "x-capsule-protocol",
            http::HeaderValue::from_static(PROTOCOL_VERSION),
        );
        let client = rest::Client::with_backend(Arc::new(backend), &self.base)
            .map_err(|error| failure(&error.to_string(), 0, None))?
            .with_options(rest::RequestOptions {
                max_body: Some(limit),
                headers,
                ..rest::RequestOptions::default()
            });
        Ok((
            match &self.token {
                Some(token) => client.with_bearer(token.clone()),
                None => client,
            },
            met,
        ))
    }

    /// Make one call and read its answer.
    async fn call<T, E, Sent>(
        &self,
        limit: usize,
        send: impl FnOnce(rest::Client) -> Sent,
    ) -> Result<rest::ResponseValue<T>, JsValue>
    where
        rest::Error<E>: std::fmt::Display,
        Sent: Future<Output = Result<rest::ResponseValue<T>, rest::Error<E>>>,
    {
        let (client, met) = self.client(limit)?;
        send(client)
            .await
            .map_err(|error| thrown(&met, &error.to_string(), error.status()))
    }

    async fn json<T: Serialize, E, Sent>(
        &self,
        send: impl FnOnce(rest::Client) -> Sent,
    ) -> Result<JsValue, JsValue>
    where
        rest::Error<E>: std::fmt::Display,
        Sent: Future<Output = Result<rest::ResponseValue<T>, rest::Error<E>>>,
    {
        to_js(&self.call(MAX_ANSWER_BYTES, send).await?.into_inner())
    }

    /// One blob a share link serves, of at most `limit` bytes.
    async fn sealed_blob(
        &self,
        limit: usize,
        opaque_id: String,
        hash: String,
    ) -> Result<Vec<u8>, JsValue> {
        let answer = self
            .call(limit, async |client: rest::Client| {
                client.share_blob(opaque_id, hash, None).await
            })
            .await?;
        Ok(match answer.into_inner() {
            rest::ShareBlobResponse::Status200(bytes)
            | rest::ShareBlobResponse::Status206(bytes) => bytes.to_vec(),
        })
    }

    async fn done<E, Sent>(&self, send: impl FnOnce(rest::Client) -> Sent) -> Result<(), JsValue>
    where
        rest::Error<E>: std::fmt::Display,
        Sent: Future<Output = Result<rest::ResponseValue<()>, rest::Error<E>>>,
    {
        self.call(MAX_ANSWER_BYTES, send).await.map(drop)
    }
}

/// `SignIn` of `OUTCOMES`, as it is built.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum SignIn {
    Tokens(Box<rest::types::TokenResponse>),
    SecondFactor(Box<rest::types::SecondFactorChallenge>),
}

/// The handshake a gated operation requires.
macro_rules! handshake {
    ($required:ident) => {
        rest::$required {
            x_capsule_protocol: PROTOCOL_VERSION.into(),
        }
    };
}

#[wasm_bindgen]
impl CapsuleApi {
    /// The server at `base`, an origin with any path the API is mounted under. `token` is the
    /// access token of the session the calls are made in, for the operations that need one.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new(base: String, token: Option<String>) -> Self {
        Self {
            base,
            token: token.map(SecretString::from),
        }
    }

    /// `POST /v1/auth/register`.
    #[wasm_bindgen(unchecked_return_type = "TokenResponse")]
    pub async fn register(
        &self,
        #[wasm_bindgen(unchecked_param_type = "RegisterRequest")] body: JsValue,
    ) -> Result<JsValue, JsValue> {
        let body: rest::types::RegisterRequest = from_js(&body)?;
        self.json(async |client: rest::Client| {
            client
                .register_user(handshake!(RegisterUserParamsRequired), body)
                .await
        })
        .await
    }

    /// `POST /v1/auth/login`.
    #[wasm_bindgen(unchecked_return_type = "SignIn")]
    pub async fn login(
        &self,
        #[wasm_bindgen(unchecked_param_type = "LoginRequest")] body: JsValue,
    ) -> Result<JsValue, JsValue> {
        let body: rest::types::LoginRequest = from_js(&body)?;
        let answer = self
            .call(MAX_ANSWER_BYTES, async |client: rest::Client| {
                client
                    .login_user(handshake!(LoginUserParamsRequired), body)
                    .await
            })
            .await?;
        to_js(&match answer.into_inner() {
            rest::LoginUserResponse::Status200(tokens) => SignIn::Tokens(tokens),
            rest::LoginUserResponse::Status202(challenge) => SignIn::SecondFactor(challenge),
        })
    }

    /// `POST /v1/auth/login/verify-totp`: complete a sign-in with a code.
    #[wasm_bindgen(js_name = verifyTotpLogin, unchecked_return_type = "TokenResponse")]
    pub async fn verify_totp_login(
        &self,
        #[wasm_bindgen(unchecked_param_type = "VerifyLoginRequest")] body: JsValue,
    ) -> Result<JsValue, JsValue> {
        let body: rest::types::VerifyLoginRequest = from_js(&body)?;
        self.json(async |client: rest::Client| {
            client
                .totp_verify_login(handshake!(TotpVerifyLoginParamsRequired), body)
                .await
        })
        .await
    }

    /// `POST /v1/auth/oidc/authorize`: begin a sign-in through the identity provider.
    #[wasm_bindgen(js_name = beginOidcLogin, unchecked_return_type = "OidcAuthorizationResponse")]
    pub async fn begin_oidc_login(
        &self,
        #[wasm_bindgen(unchecked_param_type = "OidcAuthorizeRequest")] body: JsValue,
    ) -> Result<JsValue, JsValue> {
        let body: rest::types::OidcAuthorizeRequest = from_js(&body)?;
        self.json(async |client: rest::Client| {
            client
                .begin_oidc_login(handshake!(BeginOidcLoginParamsRequired), body)
                .await
        })
        .await
    }

    /// `POST /v1/auth/oidc/callback`: finish a sign-in with what the provider's redirect carried.
    #[wasm_bindgen(js_name = completeOidcLogin, unchecked_return_type = "SignIn")]
    pub async fn complete_oidc_login(
        &self,
        #[wasm_bindgen(unchecked_param_type = "OidcCallbackRequest")] body: JsValue,
    ) -> Result<JsValue, JsValue> {
        let body: rest::types::OidcCallbackRequest = from_js(&body)?;
        let answer = self
            .call(MAX_ANSWER_BYTES, async |client: rest::Client| {
                client
                    .complete_oidc_login(handshake!(CompleteOidcLoginParamsRequired), body)
                    .await
            })
            .await?;
        to_js(&match answer.into_inner() {
            rest::CompleteOidcLoginResponse::Status200(tokens) => SignIn::Tokens(tokens),
            rest::CompleteOidcLoginResponse::Status202(challenge) => {
                SignIn::SecondFactor(challenge)
            }
            // Answered to a ceremony that confirms a session already open, which this page
            // never begins.
            rest::CompleteOidcLoginResponse::Status204 => {
                return Err(failure("the callback opened no session", 204, None));
            }
        })
    }

    /// `POST /v1/auth/refresh`.
    #[wasm_bindgen(unchecked_return_type = "TokenResponse")]
    pub async fn refresh(
        &self,
        #[wasm_bindgen(unchecked_param_type = "RefreshRequest")] body: JsValue,
    ) -> Result<JsValue, JsValue> {
        let body: rest::types::RefreshRequest = from_js(&body)?;
        self.json(async |client: rest::Client| client.refresh_token(body).await)
            .await
    }

    /// `POST /v1/auth/logout`: end this session.
    pub async fn logout(&self) -> Result<(), JsValue> {
        self.done(async |client: rest::Client| client.logout().await)
            .await
    }

    /// `GET /.well-known/capsule/server-info`.
    #[wasm_bindgen(js_name = serverInfo, unchecked_return_type = "ServerInfoResponse")]
    pub async fn server_info(&self) -> Result<JsValue, JsValue> {
        self.json(async |client: rest::Client| client.server_info().await)
            .await
    }

    /// `GET /v1/auth/profile`.
    #[wasm_bindgen(js_name = getProfile, unchecked_return_type = "ProfileResponse")]
    pub async fn get_profile(&self) -> Result<JsValue, JsValue> {
        self.json(async |client: rest::Client| {
            client
                .get_profile(handshake!(GetProfileParamsRequired))
                .await
        })
        .await
    }

    /// `PATCH /v1/auth/profile`: an absent member is left alone, and `null` clears it.
    #[wasm_bindgen(js_name = updateProfile, unchecked_return_type = "ProfileResponse")]
    pub async fn update_profile(
        &self,
        #[wasm_bindgen(unchecked_param_type = "UpdateProfileRequest")] body: JsValue,
    ) -> Result<JsValue, JsValue> {
        let body: rest::types::UpdateProfileRequest = from_js(&body)?;
        self.json(async |client: rest::Client| {
            client
                .update_profile(handshake!(UpdateProfileParamsRequired), body)
                .await
        })
        .await
    }

    /// `POST /v1/auth/password`.
    #[wasm_bindgen(js_name = changePassword)]
    pub async fn change_password(
        &self,
        #[wasm_bindgen(unchecked_param_type = "ChangePasswordRequest")] body: JsValue,
    ) -> Result<(), JsValue> {
        let body: rest::types::ChangePasswordRequest = from_js(&body)?;
        self.done(async |client: rest::Client| {
            client
                .change_password(handshake!(ChangePasswordParamsRequired), body)
                .await
        })
        .await
    }

    /// `POST /v1/auth/totp/enroll`.
    #[wasm_bindgen(js_name = totpEnroll, unchecked_return_type = "EnrollmentResponse")]
    pub async fn totp_enroll(&self) -> Result<JsValue, JsValue> {
        self.json(async |client: rest::Client| {
            client
                .totp_enroll(handshake!(TotpEnrollParamsRequired))
                .await
        })
        .await
    }

    /// `POST /v1/auth/totp/verify-enrollment`.
    #[wasm_bindgen(js_name = totpVerifyEnrollment)]
    pub async fn totp_verify_enrollment(
        &self,
        #[wasm_bindgen(unchecked_param_type = "CodeRequest")] body: JsValue,
    ) -> Result<(), JsValue> {
        let body: rest::types::CodeRequest = from_js(&body)?;
        self.done(async |client: rest::Client| {
            client
                .totp_verify_enrollment(handshake!(TotpVerifyEnrollmentParamsRequired), body)
                .await
        })
        .await
    }

    /// `POST /v1/auth/totp/disable`.
    #[wasm_bindgen(js_name = totpDisable)]
    pub async fn totp_disable(
        &self,
        #[wasm_bindgen(unchecked_param_type = "CodeRequest")] body: JsValue,
    ) -> Result<(), JsValue> {
        let body: rest::types::CodeRequest = from_js(&body)?;
        self.done(async |client: rest::Client| {
            client
                .totp_disable(handshake!(TotpDisableParamsRequired), body)
                .await
        })
        .await
    }

    /// `GET /v1/auth/devices`.
    #[wasm_bindgen(js_name = listDevices, unchecked_return_type = "DevicesResponse")]
    pub async fn list_devices(&self) -> Result<JsValue, JsValue> {
        self.json(async |client: rest::Client| {
            client
                .list_devices(handshake!(ListDevicesParamsRequired))
                .await
        })
        .await
    }

    /// `GET /v1/sync`: one page of the feed after `cursor`, or from its beginning without one.
    #[wasm_bindgen(js_name = syncFeed, unchecked_return_type = "SyncPageResponse")]
    pub async fn sync_feed(
        &self,
        cursor: Option<String>,
        page_size: Option<u32>,
    ) -> Result<JsValue, JsValue> {
        let params = rest::SyncFeedParams {
            cursor,
            page_size,
            ..rest::SyncFeedParams::from(handshake!(SyncFeedParamsRequired))
        };
        self.json(async |client: rest::Client| client.sync_feed(params).await)
            .await
    }

    /// Whether a resynced `entry` stands: it is, or follows, the head held for its asset, or none
    /// is held. `GET /v1/blob/{hash}` reads the records between them when the entry does not name
    /// the held head itself.
    ///
    /// A record the server does not serve proves nothing, so the entry does not stand. A server
    /// that does not answer is thrown, and the page is judged again later.
    #[wasm_bindgen(js_name = follows)]
    pub async fn follows(&self, entry: &ResyncedEntry) -> Result<bool, JsValue> {
        match entry.standing() {
            Continuity::New | Continuity::Same | Continuity::Extends => return Ok(true),
            Continuity::Unproven => {}
        }
        let Some(mut walk) = entry.walk() else {
            return Ok(false);
        };
        loop {
            let hash = walk.address();
            let params = rest::GetBlobParams::from(handshake!(GetBlobParamsRequired));
            let (client, met) = self.client(MAX_RECORD_BYTES)?;
            let record = match client.get_blob(hash, params).await {
                Ok(answer) => match answer.into_inner() {
                    rest::GetBlobResponse::Status200(bytes)
                    | rest::GetBlobResponse::Status206(bytes) => bytes,
                },
                Err(error) => {
                    let status = error.status();
                    return match status.map(|status| status.as_u16()) {
                        Some(403 | 404 | 410) => Ok(false),
                        _ => Err(thrown(&met, &error.to_string(), status)),
                    };
                }
            };
            if let ControlFlow::Break(proven) = walk.step(&record) {
                return Ok(proven);
            }
        }
    }

    /// `GET /s/{opaque_id}`.
    #[wasm_bindgen(js_name = shareMetadata, unchecked_return_type = "SharedMetadataResponse")]
    pub async fn share_metadata(&self, opaque_id: String) -> Result<JsValue, JsValue> {
        self.json(async |client: rest::Client| client.share_metadata(opaque_id).await)
            .await
    }

    /// `GET /s/{opaque_id}/wrapped-secret`.
    #[wasm_bindgen(js_name = shareWrappedSecret)]
    pub async fn share_wrapped_secret(&self, opaque_id: String) -> Result<Vec<u8>, JsValue> {
        let answer = self
            .call(MAX_ANSWER_BYTES, async |client: rest::Client| {
                client.share_wrapped_secret(opaque_id).await
            })
            .await?;
        Ok(answer.into_inner().to_vec())
    }

    /// `GET /s/{opaque_id}/blob/{hash}`: one covered blob, whole and still sealed.
    #[wasm_bindgen(js_name = shareBlob)]
    pub async fn share_blob(&self, opaque_id: String, hash: String) -> Result<Vec<u8>, JsValue> {
        self.sealed_blob(MAX_BLOB_BYTES, opaque_id, hash).await
    }

    /// `GET /s/{opaque_id}/blob/{hash}` for the link's own sealed record, which is held whole and
    /// so is read no further than its bound.
    #[wasm_bindgen(js_name = shareRecord)]
    pub async fn share_record(&self, opaque_id: String, hash: String) -> Result<Vec<u8>, JsValue> {
        self.sealed_blob(MAX_SHARE_RECORD_LEN, opaque_id, hash)
            .await
    }

    /// `POST /d/{opaque_id}`: open a drop's upload.
    #[wasm_bindgen(js_name = createDrop, unchecked_return_type = "CreateDropResponse")]
    pub async fn create_drop(
        &self,
        opaque_id: String,
        #[wasm_bindgen(unchecked_param_type = "CreateDropRequest")] body: JsValue,
    ) -> Result<JsValue, JsValue> {
        let body: rest::types::CreateDropRequest = from_js(&body)?;
        self.json(async |client: rest::Client| client.create_drop(opaque_id, body).await)
            .await
    }

    /// `PATCH /d/{opaque_id}/{upload_id}`: one chunk at the whole number `offset`, with its lowercase-hex SHA-256.
    #[wasm_bindgen(js_name = appendDropChunk, unchecked_return_type = "ChunkReceipt")]
    pub async fn append_drop_chunk(
        &self,
        opaque_id: String,
        upload_id: String,
        offset: f64,
        checksum: String,
        chunk: Vec<u8>,
    ) -> Result<JsValue, JsValue> {
        let params = rest::AppendDropChunkParams {
            x_capsule_offset: Some(offset.to_string()),
            x_capsule_checksum: Some(checksum),
        };
        let answer = self
            .call(MAX_ANSWER_BYTES, async |client: rest::Client| {
                client
                    .append_drop_chunk(opaque_id, upload_id, params, Bytes::from(chunk))
                    .await
            })
            .await?;
        let header = |name: &str| answer.headers().get(name)?.to_str().ok().map(str::to_owned);
        to_js(&ChunkReceipt {
            offset: header("X-Capsule-Offset").and_then(|value| value.parse().ok()),
            status: header("X-Capsule-Upload-Status"),
        })
    }

    /// `GET /d/{opaque_id}/{upload_id}`: where a drop's upload stands.
    #[wasm_bindgen(js_name = dropStatus, unchecked_return_type = "DropStatusResponse")]
    pub async fn drop_status(
        &self,
        opaque_id: String,
        upload_id: String,
    ) -> Result<JsValue, JsValue> {
        self.json(async |client: rest::Client| client.drop_status(opaque_id, upload_id).await)
            .await
    }
}

/// `ChunkReceipt` of `OUTCOMES`, as it is built.
#[derive(Serialize)]
struct ChunkReceipt {
    #[serde(skip_serializing_if = "Option::is_none")]
    offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
}
