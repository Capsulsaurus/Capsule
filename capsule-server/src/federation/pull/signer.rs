//! The puller's half of design/federation/index.md's Request Signatures: every capability this server
//! presents to a peer is signed with this server's operational key.
//!
//! The claim is [`RequestClaim`], the **same** type the verifying half in
//! [`scheme`](crate::federation::scheme) reads, so the bytes this server signs and the bytes it
//! verifies cannot drift apart: the vector `scheme`'s tests pin covers both directions. Every
//! request is signed afresh — a new nonce, the current second — because the issuer accepts each
//! signature once.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64URL;
use jiff::Timestamp;

use crate::auth::OperationalKey;
use crate::federation::scheme::{RequestClaim, RequestSignatureError};

/// The `X-Capsule-Request-Signature` value for presenting `token` on `method path`, signed at
/// `signed_at` with `nonce`.
///
/// `path` is the operation's own path (`/v1/sync`, `/v1/blob/{hash}` with the hash filled in),
/// never the base URL's prefix and never the query.
///
/// # Errors
///
/// [`RequestSignatureError::Unencodable`], which no string or integer argument can cause.
pub fn signature_header(
    key: &OperationalKey,
    method: &str,
    path: &str,
    token: &str,
    signed_at: Timestamp,
    nonce: &str,
) -> Result<String, RequestSignatureError> {
    RequestClaim::new(method, path, token, signed_at.as_second(), nonce)
        .sign(key)
        .map(|signature| signature.to_header_value())
}

/// A nonce no request of this process repeats: a UUIDv7's sixteen bytes, base64url — the
/// shortest the issuer accepts. Its instant is already in `t`, so it leaks nothing new.
pub fn fresh_nonce() -> String {
    BASE64URL.encode(uuid::Uuid::now_v7().as_bytes())
}

#[cfg(test)]
mod tests;
