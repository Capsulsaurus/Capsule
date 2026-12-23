//! [`CodedProblems`] — the `error.*` code every rejection owes, including the ones Capsule does
//! not write.
//!
//! # The contract, and where it was broken
//!
//! [i18n](../../capsule-docs/src/content/docs/design/i18n.md) says every server rejection carries
//! a stable code from the `error.*` namespace, which the client localizes **offline** while the
//! English `detail` stays English. That is the whole design: no server-side catalogs, no
//! `Accept-Language` negotiation, and a client that can name a refusal in the user's language
//! with the network down.
//!
//! Every rejection this crate *owns* carries one, because every variant declares a
//! `#[problem(extension)] code` field. The ones it does not own carried nothing:
//!
//! | Response | Whose |
//! | --- | --- |
//! | `401`, `403` | `Auth<AccessToken>` — Kynos's `AuthRejection` |
//! | `413` | the body-size interceptor |
//! | `400` | a `Path` or `Headers` extractor that could not decode |
//! | `415`, `422` | the `Json` extractor |
//! | `416` | a blob read's `Delivery`, for a range past the end |
//! | `404`, `405`, `501` | the router's own fallbacks, for a request no operation answers |
//!
//! Between them those are a large share of what a client actually sees, and each one reached a
//! user as untranslatable English.
//!
//! # Why an interceptor and not a wrapper
//!
//! The obvious fix — emit Capsule's own `401` beside the framework's — is the one the bearer
//! scheme's module docs already rejected: it would mean an operation with two different `401`
//! bodies, one of which does not carry the `WWW-Authenticate` header the document declares as
//! required. And Kynos's rejection types have no extension seam to add a member through; they
//! are foreign types with private shapes.
//!
//! What *is* available is the response itself. An interceptor sees what the chain produced, and
//! `Continued::take_body`/`set_body` exist precisely so one can rewrite a body. So this reads
//! the problem the framework rendered and fills in the member it could not.
//!
//! # What it does not do, which is most of it
//!
//! - **It never invents a response.** `Short` is [`Infallible`], so this interceptor cannot
//!   refuse a request; it can only edit what something else already decided.
//! - **It never changes a status, a header, or a media type.** `Adds` is `()`. The status is the
//!   key it reads, and reading is all it does with it.
//! - **It never overwrites a code.** A body that already carries `code` is passed through
//!   untouched, which is what keeps a Capsule rejection's own catalog entry authoritative. The
//!   interceptor exists for the gap and cannot reach anything else.
//! - **It touches nothing but `application/problem+json`.** A `200`, a `206` of ciphertext, a
//!   `304`: the content type is checked before the body is taken, so nothing on the hot path is
//!   buffered.
//!
//! # The status → code mapping is a fallback, not a taxonomy
//!
//! A framework rejection knows less than a Capsule one: it knows a request could not be decoded,
//! not *which field* or *why it mattered here*. So the codes it gets are the coarse ones — one
//! per status, in the `error.request.*` namespace — and they are deliberately not reused by any
//! handler. A route that wants to say something specific declares its own variant with its own
//! code, exactly as every route does today; seeing `error.request.unprocessable` in the wild
//! means the framework refused before a handler ran.
//!
//! [`UNMAPPED`] is the honest end of that: a status the mapping does not name still gets a code,
//! because a codeless problem is the defect this module exists to remove, and the alternative
//! would be a hole that opens silently the next time the surface grows a status.
//!
//! # Ordering
//!
//! Mounted **outermost**, on the router rather than a group, so it sees problems produced by
//! inner interceptors — the body-size `413` in particular — as well as by extractors and
//! handlers. Kynos runs a chain head-first, so the first mounted is the outermost.
//!
//! # The other half
//!
//! Attaching the member is only half the i18n contract; a generated client also has to know the
//! member is there. That is why [`crate::openapi`](fn@crate::openapi) describes `code` on every
//! problem response — the two are one change, and this module is the half that makes the
//! document's claim true for the framework's own responses.

use std::convert::Infallible;

use bytes::Bytes;
use capsule_i18n::error_codes;
use kynos::http::{self, Request, header};
use kynos::middleware::{Continued, Interceptor, Next};

/// The media type an RFC 9457 problem is served as.
const PROBLEM_JSON: &str = "application/problem+json";

/// The extension member the i18n contract is written in terms of.
pub const CODE_MEMBER: &str = "code";

/// The extension member every problem carries its request id in.
///
/// Stamped by [`crate::request_span::RequestSpan`], which owns the id: the same UUIDv7 the
/// `X-Request-Id` header carries and the request's log lines are filed under, so a user quoting
/// a refusal hands an operator the one string that finds it.
pub const REQUEST_ID_MEMBER: &str = "request_id";

/// The code a status the mapping does not name receives.
///
/// Reaching this means the surface grew a rejection nobody localized. It is a code rather than
/// nothing so that "every response carries a code" stays true by construction, and it is
/// deliberately vague so that nobody is tempted to render it on purpose.
pub const UNMAPPED: &str = error_codes::REQUEST_FAILED;

/// The `error.*` code for a framework-rendered `status`.
///
/// Public so a test can assert the mapping is total over the statuses the document declares
/// rather than over the ones somebody remembered.
#[must_use]
pub fn code_for(status: u16) -> &'static str {
    match status {
        400 => error_codes::REQUEST_MALFORMED,
        401 => error_codes::REQUEST_UNAUTHENTICATED,
        403 => error_codes::REQUEST_FORBIDDEN,
        // The router's own fallbacks, which this interceptor sees because it is the root
        // router's: Kynos runs those around an unrouted request too.
        404 => error_codes::REQUEST_NOT_FOUND,
        405 => error_codes::REQUEST_METHOD_NOT_ALLOWED,
        406 => error_codes::REQUEST_NOT_ACCEPTABLE,
        // Kynos's body extractors, for a body that stalled before it arrived whole.
        408 => error_codes::REQUEST_TIMEOUT,
        413 => error_codes::REQUEST_TOO_LARGE,
        415 => error_codes::REQUEST_UNSUPPORTED_MEDIA_TYPE,
        // The blob reads' `Delivery`, for a range that starts past the last byte.
        416 => error_codes::REQUEST_RANGE_NOT_SATISFIABLE,
        422 => error_codes::REQUEST_UNPROCESSABLE,
        // [`TooEarly`] carries its own; named here so a `425` from anywhere else is not vague.
        425 => error_codes::REQUEST_TOO_EARLY,
        501 => error_codes::REQUEST_NOT_IMPLEMENTED,
        // A bearer scheme whose session or capability store could not answer.
        503 => error_codes::REQUEST_UNAVAILABLE,
        _ => UNMAPPED,
    }
}

/// A stable `error.*` catalog code, as a rejection's `#[problem(extension)] code` field holds
/// it.
///
/// Kynos describes an extension member by its type's [`Schema`](kynos::schema::Schema), and
/// `&'static str` has none; the orphan rule keeps Capsule from giving it one. This is that
/// `&'static str` with the schema a string has: it serializes as the bare string, so the wire
/// is unchanged, and the document describes the member as `{"type": "string"}`. A value comes
/// from a `capsule_i18n::error_codes` constant through [`From`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(transparent)]
pub struct Code(pub &'static str);

impl Code {
    /// The code as the catalog spells it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl From<&'static str> for Code {
    fn from(code: &'static str) -> Self {
        Self(code)
    }
}

impl PartialEq<&str> for Code {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<Code> for &str {
    fn eq(&self, other: &Code) -> bool {
        *self == other.0
    }
}

impl std::fmt::Display for Code {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl kynos::schema::Schema for Code {
    fn schema(registry: &mut kynos::schema::registry::Registry) -> kynos::openapi::Schema {
        <String as kynos::schema::Schema>::schema(registry)
    }
}

/// Fills in the `error.*` code on problems the framework rendered.
///
/// See the module docs. Holds nothing: the mapping is a function of the status and the decision
/// of whether to act is a function of the response.
#[derive(Debug, Clone, Copy, Default)]
pub struct CodedProblems;

impl CodedProblems {
    /// The interceptor.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl<C: Sync + 'static> Interceptor<C> for CodedProblems {
    type Reads = ();
    type Adds = ();
    /// Never answers on its own. This interceptor edits a decision; it does not make one.
    type Short = Infallible;

    async fn intercept(
        &self,
        request: Request,
        (): (),
        _context: &C,
        next: Next<'_, C>,
    ) -> Result<Continued<()>, Infallible> {
        let mut continued = next.run(request).await;

        // Checked before the body is taken, so a ranged ciphertext delivery is never buffered.
        if !is_problem(continued.headers()) {
            return Ok(continued);
        }

        let status = continued.status().as_u16();
        let body = continued.take_body();
        let bytes = match collect(body).await {
            Ok(bytes) => bytes,
            Err(error) => {
                // The body is already gone and there is nothing to put back. A problem body is
                // produced in memory by the framework, so this is not a state a request can
                // cause; it is logged loudly and the empty body is returned rather than
                // panicking inside a response path.
                tracing::error!(%error, status, "a problem body could not be read to code it");
                return Ok(continued);
            }
        };

        continued.set_body(kynos::http::body::Body::from_bytes(coded(status, bytes)));
        Ok(continued)
    }
}

// ===========================================================================================
// Retry-After
// ===========================================================================================

/// The extension member a problem names its retry instant in, as Unix seconds.
///
/// Every throttled or temporarily refused answer on this surface already carries one —
/// `counter::unix_seconds` is its one spelling — which is what lets [`RetryAfter`] read it rather
/// than every rejection learning to set a header.
pub const RETRY_AFTER_MEMBER: &str = "retry_after";

/// The response header [`RetryAfter`] attaches.
pub const RETRY_AFTER_HEADER: &str = "Retry-After";

/// How long a client is told to wait after a collaborator could not answer.
///
/// Short, because an outage the server noticed is usually a reconnect away from over. Every
/// `503` leaves with it unless the refusal names an instant of its own.
pub(crate) const UNAVAILABLE_RETRY: jiff::SignedDuration = jiff::SignedDuration::from_secs(30);

/// The `Retry-After` header, in delta-seconds (RFC 9110 §10.2.3).
#[derive(kynos::prelude::HeaderParams)]
pub struct RetryAfterHeader {
    /// Seconds until the refused request may be retried. Present on every `503`, and on any other
    /// problem that carries a `retry_after` member.
    #[header(rename = "Retry-After")]
    retry_after: Option<u64>,
}

/// Lifts a problem's `retry_after` member onto the `Retry-After` header.
///
/// # Why an interceptor
///
/// A Kynos `ApiError` has no seam for a response header — the reason the upload surface's offset
/// once rode a `409` as an extension member — and an interceptor sees every response the chain
/// beneath it produces. So the rejections keep saying *when* in the body, as they always have,
/// and this says it again where HTTP clients look: a `429`, a `503` or a `507` that carries a
/// retry instant leaves with `Retry-After` (transfer/upload.md, Hostile Clients).
///
/// # What it reads, and what it leaves alone
///
/// Only an `application/problem+json` body carrying an integer `retry_after`; everything else is
/// passed through without its body being touched, so a ranged ciphertext delivery is never
/// buffered. The header is the **delta** from the server's own clock to that instant, never
/// negative: an instant already past is `0`, "retry now".
///
/// A `503` that names no instant gets [`UNAVAILABLE_RETRY`], so an unreachable database is
/// answered alike on every operation (design/filesystem/operations.md, S4).
#[derive(Debug, Clone, Copy, Default)]
pub struct RetryAfter;

impl RetryAfter {
    /// The interceptor.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl<C> Interceptor<C> for RetryAfter
where
    C: kynos::di::Provides<crate::upload::UploadContext> + Sync + 'static,
{
    type Reads = ();
    type Adds = RetryAfterHeader;
    /// Never answers on its own.
    type Short = Infallible;

    async fn intercept(
        &self,
        request: Request,
        (): (),
        context: &C,
        next: Next<'_, C>,
    ) -> Result<Continued<RetryAfterHeader>, Infallible> {
        let mut continued = next.run(request).await;
        if !is_problem(continued.headers()) {
            return Ok(continued.with_headers(RetryAfterHeader { retry_after: None }));
        }

        let status = continued.status().as_u16();
        let bytes = match collect(continued.take_body()).await {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::error!(%error, status, "a problem body could not be read for its retry hint");
                return Ok(continued.with_headers(RetryAfterHeader { retry_after: None }));
            }
        };
        let instant = retry_instant(&bytes);
        continued.set_body(kynos::http::body::Body::from_bytes(bytes));

        let upload: crate::upload::UploadContext = context.provide();
        let now = crate::counter::unix_seconds(upload.clock().now());
        let retry_after = instant
            .map(|at| at.saturating_sub(now))
            .or_else(|| (status == 503).then_some(UNAVAILABLE_RETRY.as_secs().unsigned_abs()));
        if let Some(seconds) = retry_after {
            tracing::debug!(status, seconds, "a refusal carries Retry-After");
        }
        Ok(continued.with_headers(RetryAfterHeader { retry_after }))
    }
}

// ===========================================================================================
// Early data
// ===========================================================================================

/// The request header a TLS-terminating proxy sets on a request it forwards from TLS 1.3 early
/// data (RFC 8470 §5.1). Its only defined value is `1`.
pub const EARLY_DATA_HEADER: &str = "Early-Data";

/// Whether `request` is a **write** that arrived as TLS early data: a non-safe method carrying
/// `Early-Data: 1`.
///
/// Early data can be replayed by anyone who captured it, so a write in it could take effect
/// twice; a safe method cannot change anything and is let through ("early data MAY carry `GET`
/// and `HEAD`", design/networking.md, HTTP Transport). Any instance of the header with the value
/// `1` counts, since a proxy chain may append rather than replace it; any other value is not the
/// one RFC 8470 defines and is ignored.
#[must_use]
pub fn is_early_write(request: &Request) -> bool {
    !request.method().is_safe()
        && request
            .headers()
            .get_all(EARLY_DATA_HEADER)
            .iter()
            .any(|value| value.as_bytes().trim_ascii() == b"1")
}

/// The refusal of a write that arrived as TLS early data.
#[derive(Debug, thiserror::Error, kynos::prelude::ApiError)]
pub enum TooEarlyRejection {
    /// A non-safe method carried `Early-Data: 1`.
    #[error("this write arrived as TLS early data; re-send it once the handshake has completed")]
    #[problem(status = 425, title = "Too early")]
    TooEarly {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
}

/// Refuses a write forwarded as TLS early data with `425 Too Early`, before its body is read.
///
/// # Mounted per group, on the writes
///
/// The rule covers every non-safe operation, the protocol-exempt guest deposits and session
/// upkeep included. It is the **first** interceptor of every group of writes in
/// `lib.rs::router` — ahead of the body-size cap, so the body is never read — and of no group
/// of reads, for the protocol gates' reason: an interceptor's declaration is its type, so a read
/// mounted behind this would declare a `425` it can never render. The method is still checked
/// here, so a safe method that ever lands in a write group is let through rather than refused.
/// The root router's coder and protocol window sit outside every group, so the `425` leaves
/// coded and advertised.
///
/// The SDK classifies a `425` as retryable by status: it re-sends the same request, which a
/// client that keeps writes out of early data sends after the handshake.
#[derive(Debug, Clone, Copy, Default)]
pub struct TooEarly;

impl TooEarly {
    /// The interceptor.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl<C: Sync + 'static> Interceptor<C> for TooEarly {
    type Reads = ();
    type Adds = ();
    type Short = TooEarlyRejection;

    async fn intercept(
        &self,
        request: Request,
        (): (),
        _context: &C,
        next: Next<'_, C>,
    ) -> Result<Continued<()>, TooEarlyRejection> {
        if is_early_write(&request) {
            tracing::info!(
                method = %request.method(),
                path = request.uri().path(),
                "a write arrived as TLS early data and was refused with 425"
            );
            return Err(TooEarlyRejection::TooEarly {
                code: error_codes::REQUEST_TOO_EARLY.into(),
            });
        }
        Ok(next.run(request).await)
    }
}

/// The `retry_after` instant a problem body carries, if it carries one.
fn retry_instant(bytes: &[u8]) -> Option<u64> {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()?
        .get(RETRY_AFTER_MEMBER)?
        .as_u64()
}

/// Whether the response is an RFC 9457 problem.
pub(crate) fn is_problem(headers: &http::HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        // A parameterized `application/problem+json; charset=utf-8` still is one.
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|essence| essence.trim().eq_ignore_ascii_case(PROBLEM_JSON))
        })
}

/// The body with a `code` member, or unchanged when it already has one.
///
/// Falls through on anything unexpected — a body that is not JSON, or is not an object — rather
/// than inventing one. A problem this crate cannot parse is a problem it has no business
/// rewriting, and returning the original bytes is the answer that cannot make things worse.
fn coded(status: u16, bytes: Bytes) -> Bytes {
    let Ok(serde_json::Value::Object(mut members)) =
        serde_json::from_slice::<serde_json::Value>(&bytes)
    else {
        tracing::warn!(
            status,
            "a problem body was not a JSON object, so it was left alone"
        );
        return bytes;
    };
    if members.contains_key(CODE_MEMBER) {
        return bytes;
    }

    let code = code_for(status);
    if code == UNMAPPED {
        // Loud, because it means the surface grew a status the catalog does not name and a user
        // is about to see the vaguest message the product has.
        tracing::error!(status, "a framework rejection has no mapped error code");
    }
    members.insert(
        CODE_MEMBER.to_owned(),
        serde_json::Value::String(code.to_owned()),
    );

    serde_json::to_vec(&serde_json::Value::Object(members)).map_or(bytes, Bytes::from)
}

/// Reads a body to bytes.
pub(crate) async fn collect(
    body: kynos::http::body::Body,
) -> Result<Bytes, Box<dyn std::error::Error + Send + Sync>> {
    use http_body_util::BodyExt as _;
    body.collect()
        .await
        .map(http_body_util::Collected::to_bytes)
}

#[cfg(test)]
mod tests;
