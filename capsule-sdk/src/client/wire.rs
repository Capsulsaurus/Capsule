//! One generated call, watched: what an answer said when it was not the one the contract
//! describes, and how long the exchange may go without moving.
//!
//! The generated client types every answer the document declares. What it cannot type is an
//! answer from something else on the path (a proxy's own `502`, a problem without a code), and
//! the recovery rules switch on the code whichever status carried it. So [`Wire`] puts one layer
//! over the client's transport that keeps the last refusal as it arrived, and [`Wire::read`]
//! turns a failed call into a [`Failed`] the modules above map onto their own errors. No module
//! above this one names an HTTP library, builds a URL or reads a body.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use bytes::{Bytes, BytesMut};
use http_body_util::BodyExt as _;
use secrecy::{ExposeSecret as _, SecretString};

use super::{Negotiate, describe_error};
use crate::auth::{AuthError, Session};
use crate::net::negotiation::{self, UpgradeRequired};
use crate::net::{ExchangeProgress, RequestBounds, RequestCut, within_bounds};
use crate::rest;

/// Why a generated call did not yield its declared answer.
#[derive(Debug)]
pub(crate) enum Failed {
    /// The session could not authorize it.
    Session(AuthError),
    /// The server's protocol window refuses this build, whoever noticed.
    Upgrade(UpgradeRequired),
    /// The server, or something in front of it, answered something other than success.
    Refused(Box<Refusal>),
    /// The exchange stopped moving inside its [`Pace`].
    Cut(RequestCut),
    /// The answer was not one the contract describes, or was larger than the call allows.
    Malformed(String),
    /// The request did not complete.
    Transport(String),
}

/// An answer other than success, as it arrived.
#[derive(Debug, Clone)]
pub(crate) struct Refusal {
    pub(crate) status: u16,
    pub(crate) headers: http::HeaderMap,
    body: Bytes,
}

impl Failed {
    /// This failure as the session layer's, for a module that has mapped the refusals it knows.
    pub(crate) fn into_auth(self, endpoint: &'static str) -> AuthError {
        match self {
            Self::Session(error) => error,
            Self::Upgrade(refusal) => refusal.into(),
            Self::Refused(refusal) => AuthError::Unexpected {
                status: refusal.status,
                endpoint,
                detail: refusal.detail(),
                code: refusal.code(),
            },
            Self::Malformed(reason) => AuthError::MalformedResponse { endpoint, reason },
            Self::Cut(cut) => AuthError::Network {
                endpoint,
                detail: cut.to_string(),
            },
            Self::Transport(detail) => AuthError::Network { endpoint, detail },
        }
    }
}

impl Refusal {
    /// A string member of the problem body, when there is one.
    pub(crate) fn member(&self, name: &str) -> Option<String> {
        serde_json::from_slice::<serde_json::Value>(&self.body)
            .ok()?
            .get(name)?
            .as_str()
            .map(str::to_owned)
    }

    /// The stable `error.*` code, when the body is a coded problem.
    pub(crate) fn code(&self) -> Option<String> {
        self.member("code")
    }

    /// The problem's English detail; the whole body as text when it is no problem.
    pub(crate) fn detail(&self) -> String {
        negotiation::problem_detail(&String::from_utf8_lossy(&self.body))
    }

    /// The `Retry-After` the answer carries, in its delta-seconds form. The HTTP-date form is
    /// not read: a value that is neither leaves the caller on its own backoff.
    pub(crate) fn retry_after(&self) -> Option<u64> {
        self.headers
            .get(http::header::RETRY_AFTER)?
            .to_str()
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

/// How long an exchange may stand still, and where its movement is recorded.
#[derive(Debug, Clone)]
pub(crate) struct Pace {
    pub(crate) bounds: RequestBounds,
    pub(crate) progress: ExchangeProgress,
}

/// What the layer noticed about the last exchange.
#[derive(Debug, Default)]
struct Seen {
    /// The protocol date the request named.
    protocol: String,
    refusal: Option<Refusal>,
    cut: Option<RequestCut>,
}

/// The transport layer: keep the last refusal, and cut an exchange that stops moving.
#[derive(Debug)]
struct Watch {
    inner: Arc<dyn rest::HttpBackend>,
    pace: Option<Pace>,
    seen: Arc<Mutex<Seen>>,
}

impl Watch {
    /// Drive `step` under the pace, if there is one.
    async fn paced<F: Future>(
        pace: Option<&Pace>,
        seen: &Mutex<Seen>,
        during: &str,
        step: F,
    ) -> Result<F::Output, rest::TransportError> {
        let Some(pace) = pace else {
            return Ok(step.await);
        };
        within_bounds(pace.bounds, &pace.progress, step)
            .await
            .map_err(|cut| {
                tracing::info!(
                    ?cut,
                    during,
                    stall_ms = u64::try_from(pace.bounds.stall.as_millis()).unwrap_or(u64::MAX),
                    "a request was cut"
                );
                lock(seen).cut = Some(cut);
                rest::TransportError::connection(cut.to_string())
            })
    }
}

fn lock(seen: &Mutex<Seen>) -> std::sync::MutexGuard<'_, Seen> {
    // Nothing below panics while holding it, and a poisoned record still reads.
    seen.lock().unwrap_or_else(PoisonError::into_inner)
}

impl rest::HttpBackend for Watch {
    fn execute(&self, request: http::Request<rest::HttpBody>) -> rest::ExecuteFuture<'_> {
        let inner = Arc::clone(&self.inner);
        let pace = self.pace.clone();
        let seen = Arc::clone(&self.seen);
        Box::pin(async move {
            // The clock starts with this request, not with the call: a refresh may come before it,
            // and a replay after it. A streamed body restarts it as it sends.
            if let Some(pace) = &pace {
                if request.body().as_bytes().is_some() {
                    pace.progress.on_sent_all();
                } else {
                    pace.progress.on_sending();
                }
            }
            *lock(&seen) = Seen {
                protocol: negotiation::protocol_of(request.headers()),
                ..Seen::default()
            };
            let response =
                Self::paced(pace.as_ref(), &seen, "request", inner.execute(request)).await??;
            let status = response.status();
            // An unpaced success is the generated client's to read, as it arrives.
            if pace.is_none() && status.is_success() {
                return Ok(response);
            }
            if let Some(pace) = &pace {
                pace.progress.on_received();
            }
            let (parts, mut body) = response.into_parts();
            let mut bytes = BytesMut::new();
            while let Some(frame) =
                Self::paced(pace.as_ref(), &seen, "response body", body.frame()).await?
            {
                if let Some(pace) = &pace {
                    pace.progress.on_received();
                }
                if let Ok(data) = frame?.into_data() {
                    bytes.extend_from_slice(&data);
                }
            }
            let bytes = bytes.freeze();
            if !status.is_success() {
                lock(&seen).refusal = Some(Refusal {
                    status: status.as_u16(),
                    headers: parts.headers.clone(),
                    body: bytes.clone(),
                });
            }
            Ok(http::Response::from_parts(parts, bytes.into()))
        })
    }
}

/// Whether a write the latched protocol window refuses is stopped before it leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Screening {
    /// It is: every data request.
    Writes,
    /// It is not, and only the server's own `426` refuses it: a session's upkeep. Reads keep
    /// working against any server (Versioning, Update Policy) and a read needs a session, so
    /// refusing a refresh because the advisory build floor is above this build would make every
    /// read fail the moment its token expired.
    ServerOnly,
}

/// A generated client for one call, and what its transport saw.
#[derive(Debug)]
pub(crate) struct Wire {
    client: rest::Client,
    seen: Arc<Mutex<Seen>>,
}

impl Wire {
    /// A client for the API at `root`, sending on `http`.
    pub(crate) fn open(
        http: crate::net::HttpClient,
        root: &str,
        screening: Screening,
        pace: Option<Pace>,
    ) -> Result<Self, Failed> {
        let backend = crate::net::backend(http);
        let screened = match screening {
            Screening::Writes => Negotiate::over(backend),
            Screening::ServerOnly => Negotiate::observing(backend),
        };
        let seen = Arc::new(Mutex::new(Seen::default()));
        let watch = Arc::new(Watch {
            inner: Arc::new(screened),
            pace,
            seen: Arc::clone(&seen),
        });
        let client = crate::net::generated_client(watch, root).map_err(Failed::Transport)?;
        Ok(Self { client, seen })
    }

    /// The client to call the operation on.
    pub(crate) fn client(&self) -> &rest::Client {
        &self.client
    }

    /// Whether the last answer refused the bearer token itself, whatever operation it answered.
    fn token_refused(&self) -> bool {
        lock(&self.seen).refusal.as_ref().is_some_and(|refusal| {
            refusal.status == 401 && refusal.code().as_deref() == Some(super::EXPIRED_TOKEN_CODE)
        })
    }

    /// `answer`, with a failure read as whoever answered it meant it.
    pub(crate) fn read<T, E: std::error::Error + 'static>(
        &self,
        answer: Result<T, rest::Error<E>>,
    ) -> Result<T, Failed> {
        let error = match answer {
            Ok(answer) => return Ok(answer),
            Err(error) => error,
        };
        let seen = std::mem::take(&mut *lock(&self.seen));
        if let Some(cut) = seen.cut {
            return Err(Failed::Cut(cut));
        }
        if let Some(refusal) = seen.refusal {
            let code = refusal.code();
            if refusal.status == 426
                || code.as_deref() == Some(capsule_i18n::error_codes::PROTOCOL_VERSION_UNSUPPORTED)
            {
                return Err(Failed::Upgrade(UpgradeRequired::refused(
                    &refusal.headers,
                    &seen.protocol,
                    refusal.detail(),
                )));
            }
            return Err(Failed::Refused(Box::new(refusal)));
        }
        let detail = describe_error(&error);
        Err(match error {
            rest::Error::Decode { .. }
            | rest::Error::UnexpectedStatus { .. }
            | rest::Error::BodyTooLarge { .. }
            | rest::Error::Protocol(_) => Failed::Malformed(detail),
            _ => Failed::Transport(detail),
        })
    }
}

/// How a [`Caller`] authorizes its calls.
#[derive(Clone)]
enum Credential {
    /// The SDK session: pre-flight refresh, single-flight, one refresh-and-replay on a `401` that
    /// refuses the token.
    Session(Session),
    /// A fixed bearer over a client of the caller's (tests, and callers that hold a live token).
    Static {
        http: crate::net::HttpClient,
        token: SecretString,
    },
}

/// One server's API under one credential: what every authenticated call goes through.
#[derive(Clone)]
pub(crate) struct Caller {
    root: String,
    credential: Credential,
}

impl std::fmt::Debug for Caller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Caller")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl Caller {
    /// Calls under `session`. `base_url` is the server's API root, or the address of a surface
    /// under it (`…/v1/upload`), whose path is dropped: a generated operation carries its own.
    pub(crate) fn with_session(session: Session, base_url: &str) -> Self {
        Self {
            root: root_of(base_url),
            credential: Credential::Session(session),
        }
    }

    /// Calls under a fixed bearer, sent on `http`. See [`Self::with_session`] for `base_url`.
    ///
    /// `http` **must** come from [`crate::net::http_builder`]: a client built any other way sends
    /// no protocol handshake, and every gated route refuses it.
    pub(crate) fn with_token(http: crate::net::HttpClient, base_url: &str, token: String) -> Self {
        Self {
            root: root_of(base_url),
            credential: Credential::Static {
                http,
                token: SecretString::from(token),
            },
        }
    }

    /// Call one operation. `send` may run twice, the second time after a refresh, so it builds
    /// its body each time.
    pub(crate) async fn call<T, E, F, Fut>(&self, send: F) -> Result<T, Failed>
    where
        E: std::error::Error + 'static,
        F: Fn(rest::Client) -> Fut,
        Fut: Future<Output = Result<T, rest::Error<E>>>,
    {
        self.call_paced(None, send).await
    }

    /// [`Self::call`], cut when the exchange stops moving inside `pace`.
    pub(crate) async fn call_paced<T, E, F, Fut>(
        &self,
        pace: Option<Pace>,
        send: F,
    ) -> Result<T, Failed>
    where
        E: std::error::Error + 'static,
        F: Fn(rest::Client) -> Fut,
        Fut: Future<Output = Result<T, rest::Error<E>>>,
    {
        let http = match &self.credential {
            Credential::Session(session) => {
                session.http_for(&self.root).map_err(Failed::Transport)?
            }
            Credential::Static { http, .. } => http.clone(),
        };
        let wire = Wire::open(http, &self.root, Screening::Writes, pace)?;
        // Boxed: a generated call is the largest future in every flow above, and each caller up to
        // the CLI's dispatch would otherwise carry it inline.
        let answer = match &self.credential {
            Credential::Session(session) => {
                Box::pin(session.call(wire.client(), |_| wire.token_refused(), send))
                    .await
                    .map_err(|error| match error {
                        AuthError::UpgradeRequired(refusal) => Failed::Upgrade(*refusal),
                        other => Failed::Session(other),
                    })?
            }
            Credential::Static { token, .. } => {
                Box::pin(send(wire.client().clone().with_bearer(token.clone()))).await
            }
        };
        wire.read(answer)
    }
}

impl Caller {
    /// A client that carries this credential on every call, for a module that reads the
    /// generated errors itself. It refreshes ahead of expiry and not on a `401`.
    pub(crate) fn client(&self) -> Result<rest::Client, String> {
        let (http, bearer) = match &self.credential {
            Credential::Session(session) => {
                let http = session.http_for(&self.root)?;
                let session = session.clone();
                let provider: rest::TokenProvider = Arc::new(move || {
                    let session = session.clone();
                    Box::pin(async move {
                        session
                            .bearer()
                            .await
                            .map_err(|error| rest::AuthError::new(error.to_string()))
                    })
                });
                (http, super::Bearer::Provider(provider))
            }
            Credential::Static { http, token } => (
                http.clone(),
                super::Bearer::Token(token.expose_secret().to_owned()),
            ),
        };
        Ok(bearer.attach(super::negotiated_client(http, &self.root)?))
    }

    /// The session behind the credential, when it can be refreshed.
    pub(crate) fn session(&self) -> Option<&Session> {
        match &self.credential {
            Credential::Session(session) => Some(session),
            Credential::Static { .. } => None,
        }
    }
}

/// The API root `base_url` hangs off: everything before its `/v1` segment, or all of it.
pub(crate) fn root_of(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    base.find("/v1/")
        .or_else(|| base.ends_with("/v1").then(|| base.len() - "/v1".len()))
        .map_or(base, |at| &base[..at])
        .to_owned()
}

#[cfg(test)]
mod tests;
