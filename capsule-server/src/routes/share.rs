//! Share links over the wire — one public serve path and three owner operations.
//!
//! [`crate::share`] owns the record, the liveness rule, and the three decisions that shaped
//! this surface: why the privacy strip cannot happen here, why every refusal is one answer, and
//! why the id does not rely on the rate limits `throttle` charges.
//!
//! # The public path takes no credential and must leak nothing
//!
//! `/s/{opaque-id}` is the only surface on this server reachable with no account. Three
//! consequences run through every handler below:
//!
//! - **The id is checked for shape before any lookup**, so the path is not an oracle over
//!   arbitrary strings — the same discipline [`crate::serve`] applies to a content address.
//! - **Not found, revoked and expired are one `404`** with one body. Never `410`, which would
//!   confirm a link once existed.
//! - **Nothing about the link is disclosed.** No owner, no album, no scope, no expiry. The
//!   contract is explicit that the URL leaks nothing about what it points to, and a response
//!   that named an album would leak it after one fetch.
//!
//! # The status audit
//!
//! | Status | Verdict |
//! | --- | --- |
//! | issue `201` / list `200` / revoke `204` | the owner's three operations |
//! | list `400 error.share.malformed` | an `after` that is no opaque id |
//! | issue `400 error.share.malformed` | a body that cannot be a link record, including a `metadata_blob` that is not base64, exceeds 8 MiB, or does not hash to `metadata_hash`; or a `metadata_hash` that is or was a blob of an asset |
//! | issue `403 error.quota.grace_locked` | any link from an account past its quota grace window |
//! | issue `403 error.quota.exceeded` | a `metadata_blob` whose new bytes would carry the account to its hard limit |
//! | issue `403 error.quota.suspended` | any link from an account whose quota the operator suspended (#705) |
//! | serve `200` / `206` / `416` | the metadata, the wrapped secret, and ranged ciphertext |
//! | serve `404` | **one answer** for a malformed id, an unknown link, a revoked one, an expired one, a blob the link does not name, a blob its issuer may no longer read or that is under a takedown, and a link with no wrapped secret |
//! | serve `429 error.share.rate_limited` / `error.share.at_capacity` | the per-source or per-link budget is spent, or its limiter partition is full, with a `retry_after` |
//! | `401` / `403` | the framework's, on the owner's operations only |
//! | `503 error.share.unavailable` | a store could not answer, the limiter's included |

use std::collections::BTreeSet;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::hash::hash_bytes;
use capsule_i18n::error_codes;
use kynos::extract::body::binary::Binary;
use kynos::extract::params::query::Query;
use kynos::http::etag::ETag;
use kynos::http::media::OctetStream;
use kynos::prelude::*;
use kynos::response::range::served::{Conditions, Served};
use kynos::response::status::NoContent;
use serde::{Deserialize, Serialize};

use super::blob::MeteredDelivery;
use crate::activity::{ActivityContext, ActivityKind, Served as ServedTo};
use crate::auth::AccessToken;
use crate::blob::ContentAddress;
use crate::client_addr::ClientAddr;
use crate::counter::{CounterContext, CounterKey, Refusal, budgets};
use crate::moderation::{self, ModerationContext, NotActive};
use crate::problem::RetryAfterHeader;
use crate::quota::{QuotaContext, WriteClass};
use crate::serve::{BlobSource, ServeContext};
use crate::share::{
    IssueOutcome, MAX_SHARE_METADATA_BYTES, ShareContext, ShareRecord, is_opaque_id,
};
use crate::store::UserId;

/// The public share surface, and the owner operations behind it.
#[derive(Tag)]
#[tag(
    name = "shares",
    description = "Public share links. The only surface served without an account."
)]
pub struct SharesTag;

/// A link the owner's client has issued.
#[derive(Schema, Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct IssueShareRequest {
    /// The 128-bit opaque id, 32 lowercase hex characters, drawn from the client's CSPRNG.
    ///
    /// Minted by the client rather than the server because the client is what knows the
    /// fragment secret the id is paired with; the server checks its shape and stores it.
    pub opaque_id: String,
    /// The metadata blob a viewer starts from. Must appear in `serves`.
    ///
    /// The blob is the issuer's sealed share metadata record (`share-metadata/v2`, built by
    /// `capsule_core::sharing::publish_share`), opaque to this server.
    pub metadata_hash: String,
    /// Every blob this link may serve, and nothing else.
    ///
    /// Enumerated by the issuing client, which is what makes the boundary-crossing strip
    /// stick: the client points the link at blobs it prepared for export, and the server has no
    /// path from an opaque id to anything outside this set.
    pub serves: Vec<String>,
    /// The passphrase-wrapped scope material, base64, when the link is passphrase-protected.
    ///
    /// Opaque to this server. The passphrase never crosses the wire — unwrap is client-side.
    /// Absent for a link with no passphrase, whose scope travels inside the sealed metadata blob.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapped_secret: Option<String>,
    /// How long the link stays live, in seconds from its arrival here. Absent means no expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<u64>,
    /// The sealed metadata record itself, base64.
    ///
    /// Its SHA-256 must equal `metadata_hash`, and it may be at most 8 MiB decoded. The server
    /// stores it before it records the link, so a viewer's first fetch finds it, and keeps it
    /// for as long as the link is live. It counts against the caller's storage quota, and is
    /// refused when its new bytes would carry the account to its hard limit. Opaque to this
    /// server: it is sealed under material derived from the URL fragment, which never reaches
    /// it.
    ///
    /// Refused when it is, or was, a blob of an asset: a link serves an asset's blobs only while
    /// the issuer can read that asset, and its own record is the one blob that rule does not cover.
    pub metadata_blob: String,
}

/// The two ways issuing answers.
///
/// `201` because a link is a resource the caller has created, and it is the same status the
/// upload surface uses for the same reason. Re-issuing the same opaque id replaces the record
/// rather than conflicting: the client owns the id, and a `409` would leave a client that
/// retried a timed-out request unable to proceed.
#[derive(Reply)]
pub enum IssueShareReply {
    /// The link is servable.
    #[reply(
        status = 201,
        description = "The share link is registered and servable"
    )]
    Created(IssueShareResponse),
}

/// Confirmation that a link is now servable.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IssueShareResponse {
    /// The opaque id, echoed.
    pub opaque_id: String,
}

/// Which page of the caller's links is asked for.
#[derive(Schema, QueryParams, Debug)]
pub struct ListSharesQuery {
    /// The `next` a previous page returned. Absent means from the beginning.
    pub after: Option<String>,
}

/// One live link of the caller's.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct LiveShareResponse {
    /// The opaque id, which `DELETE /v1/shares/{opaque_id}` revokes.
    pub opaque_id: String,
    /// The content address of every file the link names, without the link's own sealed record.
    ///
    /// The server knows files and not photos: which photo an address belongs to, and whether that
    /// photo is hidden, only the owner's client can tell.
    pub files: Vec<String>,
    /// Whether a viewer also needs a passphrase.
    pub passphrase_protected: bool,
    /// How long the link stays live, in seconds from this answer. Absent means no expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<u64>,
}

/// One page of the caller's live links.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct LiveSharesResponse {
    /// The links, in the order of their opaque ids. A link is never split over two pages.
    pub links: Vec<LiveShareResponse>,
    /// What to send as `after` for the next page. Absent on the last one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// What a viewer needs to start.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SharedMetadataResponse {
    /// The metadata blob's content address; fetch it from `/s/{opaque_id}/blob/{hash}`.
    pub metadata_hash: String,
    /// Whether a passphrase is required before the scope material can be opened.
    ///
    /// The one property of the link this path discloses, and it has to: a viewer cannot know to
    /// ask for a passphrase otherwise. It says nothing about *what* the link points at.
    pub passphrase_protected: bool,
}

/// The link being addressed.
#[derive(PathParams, Schema)]
pub struct SharePath {
    /// The opaque id.
    pub opaque_id: String,
}

/// A blob within a link.
#[derive(PathParams, Schema)]
pub struct ShareBlobPath {
    /// The opaque id.
    pub opaque_id: String,
    /// The blob's content address.
    pub hash: String,
}

/// Why a link was not issued.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum IssueShareRejection {
    /// The body cannot be a link record.
    #[error("{detail}")]
    #[problem(status = 400, title = "Malformed share link")]
    Malformed {
        /// What was wrong, in English.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The account is over its storage limit and past the grace window.
    ///
    /// The same refusal, and the same code, a lifecycle write's metadata blob gets: a share
    /// link is metadata growth, whether or not it carries its record. Never returned
    /// by a revocation, which frees nothing but must never be refused either.
    #[error("this account is over its storage limit and past the grace window")]
    #[problem(status = 403, title = "Quota grace expired")]
    QuotaGraceExpired {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// Storing the link's metadata record would carry the account to its hard storage limit.
    ///
    /// The refusal an upload of the same bytes gets, under the same code. Never returned for a
    /// record the ledger already attributes, which adds nothing.
    #[error("this share link's metadata record would cross the account's storage limit")]
    #[problem(status = 403, title = "Quota exceeded")]
    QuotaExceeded {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The account's quota is suspended by the server's operator (#705).
    ///
    /// A link is metadata growth, which a suspension refuses as the grace window does. Never
    /// returned by a revocation.
    #[error("this account's storage is suspended")]
    #[problem(status = 403, title = "Quota suspended")]
    QuotaSuspended {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The account is suspended, which refuses a new share link (design/moderation.md).
    #[error("this account is suspended")]
    #[problem(status = 403, title = "Account suspended")]
    AccountSuspended {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The store could not answer.
    #[error("the share link could not be issued")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

impl From<NotActive> for IssueShareRejection {
    fn from(refusal: NotActive) -> Self {
        match refusal {
            NotActive::Suspended => Self::AccountSuspended {
                code: error_codes::MODERATION_ACCOUNT_SUSPENDED.into(),
            },
            NotActive::Unavailable => Self::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::SHARE_UNAVAILABLE.into(),
            },
        }
    }
}

/// Why the caller's links were not listed.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum ListSharesRejection {
    /// `after` is not something a page returned.
    #[error("after must be the `next` of an earlier page")]
    #[problem(status = 400, title = "Malformed page")]
    Malformed {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The store could not answer.
    #[error("the share links could not be listed")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

/// Why a share request served nothing.
///
/// **One refusal variant, carrying nothing.** A malformed id, an unknown link, a revoked link,
/// an expired link, a blob the link does not name, and a link with no wrapped secret all render
/// the same bytes. The catalog specifies a *bodyless* `404`; this is a constant problem document
/// with no extension members, which carries the same property through a framework whose error
/// type always has a body.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum ShareRejection {
    /// There is nothing here. Whatever the reason.
    #[error("not found")]
    #[problem(status = 404, title = "Not found")]
    NotFound,

    /// Too many requests against this link, or from this source.
    ///
    /// Charged on **every** `/s/{opaque-id}` request — metadata, blob and wrapped-secret alike —
    /// because enumeration does not care which of the three it probes with. Deliberately *not*
    /// folded into the indistinguishable `404`: a `404` that was really a throttle would teach a
    /// legitimate viewer that a live link is dead.
    ///
    /// Two causes, one status, told apart by `code`: `error.share.rate_limited` is this link's
    /// own budget spent, `error.share.at_capacity` is the limiter's per-link partition full. The
    /// second used to render the `500` below, which told a client to report an outage and an
    /// operator to go looking for one, when the limiter was working exactly as designed and
    /// would clear itself inside the window.
    #[error("too many requests")]
    #[problem(status = 429, title = "Too many requests")]
    RateLimited {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// How long to wait before retrying, in seconds. An **upper** bound: one limiter window,
        /// by which time a live window has lapsed and freed room.
        #[problem(extension)]
        retry_after: u64,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },

    /// The store could not answer.
    ///
    /// Distinct from the `404` **on purpose**, and it is the one place this surface tells a
    /// caller anything: fail-closed means a serving process that cannot confirm a link is live
    /// must refuse, and answering `404` would be indistinguishable from "revoked" to a client
    /// that would then stop retrying a link that is perfectly good.
    #[error("the share could not be served")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

/// Register a share link the caller's client has issued.
///
/// A link is metadata growth: an account past its quota grace window is refused
/// `403 error.quota.grace_locked`, and one whose quota the operator suspended
/// `403 error.quota.suspended`. A suspended account is refused
/// `403 error.moderation.account_suspended`.
#[kynos::post("/v1/shares", operation_id = "issue_share", tag = SharesTag)]
pub async fn issue_share(
    Auth(credential): Auth<AccessToken>,
    Inject(share): Inject<ShareContext>,
    Inject(serve): Inject<ServeContext>,
    Inject(quota): Inject<QuotaContext>,
    Inject(activity): Inject<ActivityContext>,
    Inject(moderation): Inject<ModerationContext>,
    Json(request): Json<IssueShareRequest>,
) -> Result<IssueShareReply, IssueShareRejection> {
    let owner = UserId::new(credential.user.as_str());
    moderation::require_active(&moderation, &owner, "issue a share link").await?;

    if !is_opaque_id(&request.opaque_id) {
        return Err(IssueShareRejection::malformed(
            "opaque_id must be 32 lowercase hex characters",
        ));
    }

    let metadata = ContentAddress::parse(&request.metadata_hash)
        .map_err(|_| IssueShareRejection::malformed("metadata_hash is not a content address"))?;

    let mut serves = BTreeSet::new();
    for hash in &request.serves {
        let address = ContentAddress::parse(hash)
            .map_err(|_| IssueShareRejection::malformed("serves carries a malformed address"))?;
        serves.insert(address);
    }
    if !serves.contains(&metadata) {
        // Otherwise the link points at a metadata blob it may not serve, and every viewer's
        // first request would be a `404` the owner has no way to diagnose.
        return Err(IssueShareRejection::malformed(
            "serves must include metadata_hash",
        ));
    }

    let now = crate::postgres::time::stored(share.clock().now());
    let expires_at = request
        .expires_in
        .map(|seconds| crate::store::seconds_from(now, seconds));

    let wrapped_secret = match &request.wrapped_secret {
        None => None,
        Some(raw) => {
            let secret = BASE64
                .decode(raw)
                .map_err(|_| IssueShareRejection::malformed("wrapped_secret is not base64"))?;
            // A file key per covered asset, so it grows with the album as the record does.
            if secret.len() > MAX_SHARE_METADATA_BYTES {
                return Err(IssueShareRejection::malformed(
                    "wrapped_secret is too large",
                ));
            }
            Some(secret)
        }
    };

    // Always in the request. Bytes that are in the store and in no asset are somebody's all the
    // same - a guest's drop, a pulled album's metadata, a purged photo not yet collected - and
    // naming their address must not publish them (#1372).
    let record = metadata_record(&request.metadata_blob, &metadata)?;
    // Past the grace window a new share link is refused (quota.md, "Grace expired"): a link is
    // metadata growth.
    admit_metadata_growth(&quota, &owner).await?;

    // An early answer and not the guard: the same bytes may become an asset's after this, which is
    // why `shareable` asks again on every serve. Asked only of a caller who holds the bytes.
    let taken = crate::serve::is_an_assets(serve.index(), &metadata)
        .await
        .map_err(|error| {
            tracing::error!(%error, %owner, "the asset index could not check a share's record");
            IssueShareRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::SHARE_UNAVAILABLE.into(),
            }
        })?;
    if taken {
        tracing::warn!(%owner, address = %metadata, "a share link was refused: its record is a blob of an asset");
        return Err(IssueShareRejection::malformed(
            "metadata_hash must name the link's own record, not a blob of an asset",
        ));
    }

    // Stored before the link is recorded, so no viewer ever resolves a link whose record is
    // not yet servable. A link refused below leaves a blob no live link names, which the
    // collector reclaims on its ordinary terms; the reverse order would leave a live link
    // pointing at nothing.
    //
    // Run as its own task and awaited, so a request cancelled between the charge and the
    // store finishing — a client that hangs up, a server timeout — cannot drop the future
    // halfway: the charge, the `put`, and the release a failed `put` owes all run to the
    // end whether or not anyone is still waiting for the answer.
    tokio::spawn(store_metadata_record(
        share.clone(),
        quota.clone(),
        owner.clone(),
        metadata.clone(),
        record,
    ))
    .await
    .map_err(|error| {
        tracing::error!(%error, %owner, "the task storing a share's metadata record did not finish");
        IssueShareRejection::Unavailable { retry: RetryAfterHeader::outage(),
            code: error_codes::SHARE_UNAVAILABLE.into(),
        }
    })??;

    let outcome = share
        .shares()
        .issue(ShareRecord {
            opaque_id: request.opaque_id.clone(),
            owner_id: owner.clone(),
            // The scope is the client's to know. The server records what the link *serves*, and
            // an album id here would be a field the public path could one day leak.
            scope: capsule_core::sharing::ShareScope::Album(uuid::Uuid::nil()),
            serves,
            metadata,
            wrapped_secret,
            expires_at,
            revoked_at: None,
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, %owner, "the share store could not issue");
            IssueShareRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::SHARE_UNAVAILABLE.into(),
            }
        })?;
    if outcome == IssueOutcome::Conflict {
        // One answer whoever holds the id, the caller included, so this is no oracle over
        // whose a known id is. A `400` under the existing malformed code rather than a new
        // `409`: a client's CSPRNG never repeats 128 bits, so only a replayed or hostile
        // request lands here (#553).
        return Err(IssueShareRejection::malformed(
            "opaque_id is already in use",
        ));
    }

    activity
        .record(
            &owner,
            ActivityKind::ShareLinkCreated,
            Some(&credential.session),
            Some(&request.opaque_id),
        )
        .await;
    Ok(IssueShareReply::Created(IssueShareResponse {
        opaque_id: request.opaque_id,
    }))
}

/// The caller's live links, each with the files it names.
///
/// For the owner to find out which links still give out a photo, also one issued by an app that
/// kept no record of it. The caller's own links only: there is no parameter that could name another
/// account's. A revoked or expired link opens for nobody and is not listed.
#[kynos::get("/v1/shares", operation_id = "list_shares", tag = SharesTag)]
pub async fn list_shares(
    Auth(credential): Auth<AccessToken>,
    Inject(share): Inject<ShareContext>,
    Query(query): Query<ListSharesQuery>,
) -> Result<Json<LiveSharesResponse>, ListSharesRejection> {
    let owner = UserId::new(credential.user.as_str());
    let after = query.after.as_deref();
    if after.is_some_and(|after| !is_opaque_id(after)) {
        return Err(ListSharesRejection::Malformed {
            code: error_codes::SHARE_MALFORMED.into(),
        });
    }
    let now = share.clock().now();
    let page = share
        .shares()
        .live_of(&owner, now, after)
        .await
        .map_err(|error| {
            tracing::error!(%error, %owner, "the share store could not list an account's links");
            ListSharesRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::SHARE_UNAVAILABLE.into(),
            }
        })?;
    tracing::debug!(
        %owner,
        links = page.links.len(),
        is_last = page.next.is_none(),
        "a page of an account's share links was listed"
    );
    let links = page.links.into_iter().map(|link| LiveShareResponse {
        opaque_id: link.opaque_id,
        files: link
            .files
            .iter()
            .map(|address| address.as_str().to_owned())
            .collect(),
        passphrase_protected: link.is_passphrase_protected,
        expires_in: link
            .expires_at
            .map(|at| crate::store::seconds_until(at, now)),
    });
    Ok(Json(LiveSharesResponse {
        links: links.collect(),
        next: page.next,
    }))
}

/// Revoke one of the caller's links.
///
/// Idempotent from the caller's side and **indistinguishable**: a link that was never theirs, a
/// link that does not exist, and a link they already revoked are all `204`. Revocation is the
/// one operation where saying "there was nothing to revoke" would be a lookup.
#[kynos::delete(
    "/v1/shares/{opaque_id}",
    operation_id = "revoke_share",
    tag = SharesTag
)]
pub async fn revoke_share(
    Auth(credential): Auth<AccessToken>,
    Inject(share): Inject<ShareContext>,
    Inject(activity): Inject<ActivityContext>,
    Path(path): Path<SharePath>,
) -> Result<NoContent, IssueShareRejection> {
    let owner = UserId::new(credential.user.as_str());
    let now = share.clock().now();

    let revoked = share
        .shares()
        .revoke(&owner, &path.opaque_id, now)
        .await
        .map_err(|error| {
            tracing::error!(%error, %owner, "the share store could not revoke");
            IssueShareRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::SHARE_UNAVAILABLE.into(),
            }
        })?;

    tracing::info!(%owner, revoked, "a share revocation was processed");
    // Only a revocation that changed something is the owner's event; the answer stays the same
    // either way, so this records nothing a caller can observe about somebody else's link.
    if revoked {
        activity
            .record(
                &owner,
                ActivityKind::ShareLinkRevoked,
                Some(&credential.session),
                Some(&path.opaque_id),
            )
            .await;
    }
    Ok(NoContent)
}

/// What a viewer needs to begin, for a live link.
#[kynos::get("/s/{opaque_id}", operation_id = "share_metadata", tag = SharesTag)]
pub async fn share_metadata(
    Inject(share): Inject<ShareContext>,
    Inject(counters): Inject<CounterContext>,
    client: ClientAddr,
    Path(path): Path<SharePath>,
) -> Result<Json<SharedMetadataResponse>, ShareRejection> {
    throttle(&counters, client, &path.opaque_id).await?;
    let record = live(&share, &path.opaque_id).await?;
    Ok(Json(SharedMetadataResponse {
        metadata_hash: record.metadata.as_str().to_owned(),
        passphrase_protected: record.wrapped_secret.is_some(),
    }))
}

/// The passphrase-wrapped scope material, when there is one.
///
/// The octets the issuer registered as `wrapped_secret`, byte for byte. A viewer fetches this only
/// for a passphrase-protected link; a link with no passphrase carries its scope in the sealed
/// metadata blob instead.
///
/// A link with no passphrase answers `404` rather than `204` or an empty body: whether a link is
/// passphrase-protected is already disclosed by the metadata record, and a *second* way to ask
/// the same question with a different shape is a second thing to keep consistent.
#[kynos::get(
    "/s/{opaque_id}/wrapped-secret",
    operation_id = "share_wrapped_secret",
    tag = SharesTag
)]
pub async fn share_wrapped_secret(
    Inject(share): Inject<ShareContext>,
    Inject(counters): Inject<CounterContext>,
    client: ClientAddr,
    Path(path): Path<SharePath>,
) -> Result<Binary<OctetStream>, ShareRejection> {
    throttle(&counters, client, &path.opaque_id).await?;
    let record = live(&share, &path.opaque_id).await?;
    let Some(wrapped) = record.wrapped_secret else {
        return Err(ShareRejection::NotFound);
    };
    Ok(Binary::new(wrapped))
}

/// Ciphertext for one of the link's blobs, ranged.
///
/// The membership check is the security property: a link serves the addresses its record
/// enumerates and nothing else, so it cannot be walked sideways into the album's unstripped
/// metadata. A blob the link does not name is the same `404` as a link that does not exist.
///
/// A blob of an asset under a takedown, or of one the issuer can no longer read, is that `404` too:
/// a link never reaches further than the account that issued it.
///
/// A delivery that carries bytes is recorded in the owner's activity log, aggregated: one
/// `share_link.served` per link per window, naming the link and never the blob, and written
/// off the response path so it neither slows nor refuses the serve.
#[kynos::get(
    "/s/{opaque_id}/blob/{hash}",
    operation_id = "share_blob",
    tag = SharesTag
)]
pub async fn share_blob(
    Inject(share): Inject<ShareContext>,
    Inject(serve): Inject<ServeContext>,
    Inject(counters): Inject<CounterContext>,
    Inject(activity): Inject<ActivityContext>,
    client: ClientAddr,
    Path(path): Path<ShareBlobPath>,
    conditions: Conditions,
) -> Result<MeteredDelivery, ShareRejection> {
    throttle(&counters, client, &path.opaque_id).await?;
    let record = live(&share, &path.opaque_id).await?;

    let Ok(address) = ContentAddress::parse(&path.hash) else {
        return Err(ShareRejection::NotFound);
    };
    if !record.serves(&address) {
        tracing::info!("a share link was asked for a blob it does not serve");
        return Err(ShareRejection::NotFound);
    }
    // A takedown answers the public path like a link that never existed, never `410` (#1372).
    if !crate::serve::shareable(&serve, &record, &address)
        .await
        .map_err(|error| {
            tracing::error!(%error, "a shared address could not be checked for a serving hold");
            ShareRejection::unavailable()
        })?
    {
        return Err(ShareRejection::NotFound);
    }

    let stat = share.blobs().stat(&address).await.map_err(|error| {
        tracing::error!(%error, "the blob store could not stat a shared address");
        ShareRejection::unavailable()
    })?;
    let Some(stat) = stat else {
        return Err(ShareRejection::NotFound);
    };

    let etag = ETag::strong(address.as_str());
    let source = BlobSource::new(share.blob_handle(), address, stat.size);
    let delivery = Served::<_, OctetStream>::new(source)
        .etag(etag)
        // `private` even though the caller is anonymous: the bytes are one account's ciphertext,
        // the link is revocable, and a shared cache holding them would keep serving a share the
        // owner has taken back.
        .cache_control("private, max-age=3600")
        .deliver(&conditions)
        .await
        .map_err(|error| {
            tracing::error!(%error, "a shared blob vanished between resolution and delivery");
            ShareRejection::unavailable()
        })?;
    let delivery = MeteredDelivery::new(delivery);
    charge_served(
        &share,
        &counters,
        client,
        &path.opaque_id,
        delivery.blob_bytes(),
    )
    .await?;
    // A revalidation or a refused range sends none of the blob, so it is not a serve.
    if super::blob::delivers_bytes(delivery.status()) {
        activity.record_served(&record.owner_id, ServedTo::ShareLink(&record.opaque_id));
    }
    Ok(delivery)
}

/// Charge the contract's two limiters, and refuse if either is spent (#704).
///
/// Charged **before** the link is resolved, so probing costs the prober whether or not the id
/// exists — a limiter that only ran for real links would be a free oracle for the rest.
///
/// The per-source budget is charged first. A source that has spent its own budget is refused
/// without touching the link's, so one address cannot drain a link's budget for every other
/// viewer faster than its own budget lets it. The source is the [`ClientAddr`] the router
/// resolved through the deployment's trusted proxies — never a forwarding header taken on its
/// word, which would throttle by a value the attacker chooses.
async fn throttle(
    counters: &CounterContext,
    client: ClientAddr,
    opaque_id: &str,
) -> Result<(), ShareRejection> {
    counters
        .admit(
            &CounterKey::ShareSource(client.source_key()),
            budgets::SHARE_SOURCE,
        )
        .await?;
    counters
        .admit(
            &CounterKey::ShareLink(opaque_id.to_owned()),
            budgets::SHARE_LINK,
        )
        .await?;
    Ok(())
}

/// Charge what a delivery is about to send, and refuse it whole if either budget is spent.
///
/// The source first, for the reason [`throttle`] gives. Charged once the delivery is decided and
/// before a byte of it is sent, so a spent budget is a `429` in place of the body and never a
/// body cut short.
async fn charge_served(
    share: &ShareContext,
    counters: &CounterContext,
    client: ClientAddr,
    opaque_id: &str,
    bytes: u64,
) -> Result<(), ShareRejection> {
    if bytes == 0 {
        return Ok(());
    }
    let allowed = share.served_budgets();
    counters
        .admit_bytes(
            &CounterKey::ShareSourceBytes(client.source_key()),
            bytes,
            allowed.per_source,
        )
        .await?;
    counters
        .admit_bytes(
            &CounterKey::ShareLinkBytes(opaque_id.to_owned()),
            bytes,
            allowed.per_link,
        )
        .await?;
    Ok(())
}

/// Resolve `opaque_id` to a link that may serve right now, or refuse.
///
/// The single place the public path decides anything. Shape first, then existence, then
/// liveness — and all three failures leave through one variant, so the order cannot become
/// observable.
async fn live(share: &ShareContext, opaque_id: &str) -> Result<ShareRecord, ShareRejection> {
    if !is_opaque_id(opaque_id) {
        return Err(ShareRejection::NotFound);
    }

    let record = share.shares().resolve(opaque_id).await.map_err(|error| {
        tracing::error!(%error, "the share store could not resolve");
        ShareRejection::unavailable()
    })?;

    // Fail-closed: a store that cannot answer is a `503` above, never an implicit "live".
    record
        .filter(|record| record.is_live_at(share.clock().now()))
        .ok_or(ShareRejection::NotFound)
}

/// Decode an inline metadata record and prove it is the one `metadata_hash` names (#653).
///
/// The size is checked on the encoded length first, so an oversized body is refused before it
/// is decoded into a second copy, and then on the decoded bytes, which is the bound itself.
fn metadata_record(
    encoded: &str,
    metadata: &ContentAddress,
) -> Result<Vec<u8>, IssueShareRejection> {
    let too_large = "metadata_blob exceeds the 8 MiB bound on a share's metadata record";
    if encoded.len() / 4 * 3 > MAX_SHARE_METADATA_BYTES + 2 {
        return Err(IssueShareRejection::malformed(too_large));
    }
    let record = BASE64
        .decode(encoded)
        .map_err(|_| IssueShareRejection::malformed("metadata_blob is not base64"))?;
    if record.len() > MAX_SHARE_METADATA_BYTES {
        return Err(IssueShareRejection::malformed(too_large));
    }
    // The server addresses a blob by the SHA-256 of its bytes, and a committed blob is
    // immutable and deduplicated by address: bytes stored under the wrong address would be what
    // every reader of that address gets.
    if hash_bytes(&record).to_hex() != metadata.as_str() {
        return Err(IssueShareRejection::malformed(
            "metadata_blob's SHA-256 is not metadata_hash",
        ));
    }
    Ok(record)
}

/// The state that refuses a metadata-growth write from `owner`, or `None` when it is admitted.
///
/// The one question every metadata-growth endpoint asks — a share link here, an upload link in
/// [`crate::routes::drop`] — so the two cannot drift on which states refuse. `Some` is
/// [`crate::quota::QuotaState::GraceExpired`] or [`crate::quota::QuotaState::Suspended`]; each
/// caller renders it as its own surface's `403`.
///
/// # Errors
///
/// Propagates the ledger's failure.
pub(crate) async fn metadata_growth_refusal(
    quota: &QuotaContext,
    owner: &UserId,
) -> Result<Option<crate::quota::QuotaState>, crate::store::StoreError> {
    let state = crate::quota::current_state(quota, owner).await?;
    if crate::quota::admits(state, WriteClass::MetadataGrowth, 0, 0, quota.limits()) {
        Ok(None)
    } else {
        Ok(Some(state))
    }
}

/// Refuse a share link from an account past its quota grace window, or whose quota the
/// operator suspended (#705).
async fn admit_metadata_growth(
    quota: &QuotaContext,
    owner: &UserId,
) -> Result<(), IssueShareRejection> {
    let refusal = metadata_growth_refusal(quota, owner)
        .await
        .map_err(|error| {
            tracing::error!(%error, %owner, "the quota ledger could not answer");
            IssueShareRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::SHARE_UNAVAILABLE.into(),
            }
        })?;
    let Some(state) = refusal else {
        return Ok(());
    };
    if state == crate::quota::QuotaState::Suspended {
        tracing::info!(%owner, "a share link was refused: the account's quota is suspended");
        return Err(IssueShareRejection::QuotaSuspended {
            code: error_codes::QUOTA_SUSPENDED.into(),
        });
    }
    tracing::info!(%owner, ?state, "a share link was refused: past the quota grace window");
    Err(IssueShareRejection::QuotaGraceExpired {
        code: error_codes::QUOTA_GRACE_LOCKED.into(),
    })
}

/// Charge a link's metadata record, then store it, releasing the charge when the store fails.
///
/// Charged before it is stored, as an upload session is charged before its stage opens (#662):
/// a record refused at the hard limit never reaches the store, so an account over its limit
/// cannot leave uncharged records behind for the collector to find.
///
/// Owns its arguments so [`issue_share`] can run it as a task of its own. Between the charge and
/// the end of the `put`, a dropped future would leave a charge with no stored blob behind it,
/// which the collector never credits back because it credits only the blobs it sweeps. A
/// spawned task is not dropped with the request. A process that stops inside that window still
/// leaves the charge behind, a residue share-links.md (Quota) accepts.
async fn store_metadata_record(
    share: ShareContext,
    quota: QuotaContext,
    owner: UserId,
    metadata: ContentAddress,
    record: Vec<u8>,
) -> Result<(), IssueShareRejection> {
    let charge = charge_metadata(&quota, &owner, &metadata, record.len() as u64).await?;
    if let Err(error) = share.blobs().put(&metadata, &record).await {
        tracing::error!(%error, %owner, "the blob store could not hold a share's metadata record");
        release_metadata_charge(&quota, &owner, &metadata, charge).await;
        return Err(IssueShareRejection::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::SHARE_UNAVAILABLE.into(),
        });
    }
    tracing::info!(%owner, size = record.len(), "stored a share's sealed metadata record");
    Ok(())
}

/// Attribute a metadata record to the link's owner before it is stored, refusing one that would
/// cross the hard limit.
///
/// Charged, not only admitted: a link holds its record from the collector for as long as it is
/// live, which may be forever, so an uncharged record would be storage an account could grow
/// without limit by issuing links. A record the ledger already attributes — the same bytes under a second link — is
/// not charged twice, and is never refused. The collector credits it back when it sweeps the
/// blob, as it does every blob (`release_attribution`).
///
/// Refused, like an upload, when the new bytes would carry the account to its hard limit
/// ([`crate::quota::charge_upload`] charges, checks, and releases a refused charge). Without
/// that, an account over the limit but inside its grace window could store any number of
/// distinct 8 MiB records, each publicly servable through its link.
///
/// Charged **before** the store (#662), as an upload session is charged before its stage
/// opens, so a refused record is never stored. A store that then fails hands the returned
/// charge to [`release_metadata_charge`], which undoes it only when this call made it.
async fn charge_metadata(
    quota: &QuotaContext,
    owner: &UserId,
    address: &ContentAddress,
    size: u64,
) -> Result<crate::quota::UploadCharge, IssueShareRejection> {
    let outcome = crate::quota::charge_upload(quota, owner, address, size)
        .await
        .map_err(|error| {
            tracing::error!(%error, %owner, "the quota ledger could not charge a share's metadata record");
            IssueShareRejection::Unavailable { retry: RetryAfterHeader::outage(),
                code: error_codes::SHARE_UNAVAILABLE.into(),
            }
        })?;
    tracing::debug!(%owner, size, ?outcome, "charged a share's metadata record");
    match outcome {
        crate::quota::UploadCharge::Admitted | crate::quota::UploadCharge::AlreadyAttributed => {
            Ok(outcome)
        }
        crate::quota::UploadCharge::Refused => {
            tracing::info!(%owner, size, "a share link was refused: its record would cross the hard quota limit");
            Err(IssueShareRejection::QuotaExceeded {
                code: error_codes::QUOTA_EXCEEDED.into(),
            })
        }
        // Suspended after `admit_metadata_growth` read the state: the charge's own check refuses.
        crate::quota::UploadCharge::Suspended => {
            tracing::info!(%owner, size, "a share link was refused: the account's quota is suspended");
            Err(IssueShareRejection::QuotaSuspended {
                code: error_codes::QUOTA_SUSPENDED.into(),
            })
        }
    }
}

/// Undo [`charge_metadata`]'s debit for a record the store did not take.
///
/// Only a charge this request made is released. A record the ledger already attributed was
/// charged by an earlier write whose bytes may be stored and linked, and releasing it would
/// leave them uncharged. A release that itself fails is logged and swallowed: the caller is
/// already answering `503`, and the residue is an attribution with no blob behind it, which
/// the log line names for an operator to credit back.
async fn release_metadata_charge(
    quota: &QuotaContext,
    owner: &UserId,
    address: &ContentAddress,
    charge: crate::quota::UploadCharge,
) {
    if charge != crate::quota::UploadCharge::Admitted {
        tracing::debug!(%owner, %address, ?charge, "no charge of this request's to release");
        return;
    }
    match quota.quotas().release(owner, address).await {
        Ok(released) => {
            tracing::info!(%owner, %address, released, "released the charge for a share record the store did not take");
        }
        Err(error) => {
            tracing::error!(%error, %owner, %address, "the quota ledger could not release the charge for a share record the store did not take");
        }
    }
}

impl IssueShareRejection {
    /// The body cannot be a link record.
    fn malformed(detail: &str) -> Self {
        Self::Malformed {
            detail: detail.to_owned(),
            code: error_codes::SHARE_MALFORMED.into(),
        }
    }
}

impl From<Refusal> for ShareRejection {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Limited { retry_after, now } => Self::RateLimited {
                code: error_codes::SHARE_RATE_LIMITED.into(),
                retry_after: RetryAfterHeader::until(retry_after, now).retry_after,
                retry: RetryAfterHeader::until(retry_after, now),
            },
            Refusal::AtCapacity { retry_after, now } => Self::at_capacity(retry_after, now),
            Refusal::Unreachable => Self::unavailable(),
        }
    }
}

impl ShareRejection {
    /// A store could not answer.
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::SHARE_UNAVAILABLE.into(),
        }
    }

    /// The limiter is holding as many distinct links as it will hold.
    ///
    /// A `429` and not the `500` this used to be: the limiter is working as designed and clears
    /// itself inside the window, so the caller is told to wait rather than told the server is
    /// broken. Deliberately still distinct from the indistinguishable `404` — a `404` that was
    /// really a capacity refusal would teach a legitimate viewer that a live link is dead.
    fn at_capacity(retry_after: jiff::Timestamp, now: jiff::Timestamp) -> Self {
        Self::RateLimited {
            code: error_codes::SHARE_AT_CAPACITY.into(),
            retry_after: RetryAfterHeader::until(retry_after, now).retry_after,
            retry: RetryAfterHeader::until(retry_after, now),
        }
    }
}

#[cfg(test)]
mod tests;
