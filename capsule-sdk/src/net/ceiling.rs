//! The cap on every response body, applied to its decoded bytes before anything parses them
//! (networking doc, H7).
//!
//! It is the innermost layer of the generated client's transport, so what the layers above it
//! collect — a refusal's problem body, a whole answer — is already bounded. A coding the server
//! applied is undone beneath it, so a small body that decodes to a large one is cut by what it
//! decodes to.

use std::sync::Arc;

use http_body_util::{BodyExt as _, LengthLimitError, Limited};

use crate::rest::{self, ops};

/// The cap on a refusal and on any answer that is one record: past every body the server admits
/// for what it stores and hands back whole.
pub(crate) const RECORD_BYTES: usize = 2 * 1024 * 1024;

/// The cap on a page, and on a list the account's own data makes long.
pub(crate) const LIST_BYTES: usize = 64 * 1024 * 1024;

/// The cap on a sealed metadata blob answered whole, and on a share link's wrapped secret, which
/// holds a key for each file of an album.
const METADATA_BYTES: usize = 16 * 1024 * 1024;

/// The operations whose answer grows with an account or a page.
const LISTS: &[ops::Operation] = &[
    ops::DRAIN_ENROLLMENT_CHANNEL,
    ops::GET_ASSET_RECEIPTS,
    ops::LIST_ACTIVITY,
    ops::LIST_ALBUM_KEYS,
    ops::LIST_DEVICES,
    ops::LIST_INBOX,
    ops::LIST_PULLED_ASSETS,
    ops::LIST_SUBSCRIPTIONS,
    ops::LIST_UPLOAD_SESSIONS,
    ops::MODERATION_RECORD,
    ops::REVOKED_JTI,
    ops::SYNC_FEED,
    ops::VERIFY_STORAGE,
];

/// The operations whose answer is a blob of any size, handed on piece by piece. Their caller
/// counts the pieces against the length the asset's signed record lists, or against its own limit
/// for a blob of unlisted size ([`crate::fetch::RangedFetcher`]), and nothing here holds them.
const BLOBS: &[ops::Operation] = &[ops::GET_BLOB, ops::SHARE_BLOB];

/// How many decoded bytes a success of `operation` may hold; `None` for a streamed blob.
fn of(operation: Option<&ops::Operation>) -> Option<usize> {
    match operation {
        Some(operation) if BLOBS.contains(operation) => None,
        Some(operation) if LISTS.contains(operation) => Some(LIST_BYTES),
        Some(operation)
            if [ops::GET_PULLED_ASSET_METADATA, ops::SHARE_WRAPPED_SECRET].contains(operation) =>
        {
            Some(METADATA_BYTES)
        }
        _ => Some(RECORD_BYTES),
    }
}

/// A body that kept going past its operation's cap.
#[derive(Debug, thiserror::Error)]
#[error("the answer holds more than the {limit} bytes this operation may answer")]
pub(crate) struct OverCeiling {
    limit: usize,
}

/// Whether `error` is a body cut at its cap, so that the same request would be cut again.
pub(crate) fn is_over(error: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(error), |error| error.source())
        .any(<dyn std::error::Error>::is::<OverCeiling>)
}

/// The layer that cuts each body at its cap.
#[derive(Debug)]
pub(crate) struct Ceiling {
    inner: Arc<dyn rest::HttpBackend>,
}

impl Ceiling {
    pub(crate) fn over(inner: Arc<dyn rest::HttpBackend>) -> Self {
        Self { inner }
    }
}

impl rest::HttpBackend for Ceiling {
    fn execute(&self, mut request: http::Request<rest::HttpBody>) -> rest::ExecuteFuture<'_> {
        // A range names unencoded bytes, and a part of an encoded body decodes to nothing, so the
        // codings the transport offers for every other request are not offered for one.
        if request.headers().contains_key(http::header::RANGE) {
            request.headers_mut().insert(
                http::header::ACCEPT_ENCODING,
                http::HeaderValue::from_static("identity"),
            );
        }
        Box::pin(async move {
            let operation = request.extensions().get::<ops::Operation>().copied();
            let response = self.inner.execute(request).await?;
            let limit = if response.status().is_success() {
                of(operation.as_ref())
            } else {
                Some(RECORD_BYTES)
            };
            let Some(limit) = limit else {
                return Ok(response);
            };
            Ok(response.map(|body| {
                rest::HttpBody::wrap(Limited::new(body, limit).map_err(move |error| {
                    if error.is::<LengthLimitError>() {
                        tracing::warn!(
                            operation = operation.map(|operation| operation.id),
                            limit,
                            "an answer was cut at its cap"
                        );
                        return rest::TransportError::protocol(OverCeiling { limit });
                    }
                    match error.downcast::<rest::TransportError>() {
                        Ok(error) => *error,
                        Err(error) => rest::TransportError::interrupted(error),
                    }
                }))
            }))
        })
    }
}

#[cfg(test)]
mod tests;
