//! `POST /v1/albums` — album provisioning.
//!
//! The one endpoint that lets a client tell the server an album exists. A container album's id
//! is derived from the account master key, so the client already knows it; this binds that id
//! to the authenticated caller so invariant 6 can pass for a real, client-named album.
//! [`crate::album`] owns the port and the reasoning; this is the wire shape.
//!
//! ```text
//! POST /v1/albums     { "album_id": "0198f3c2-9c4a-7b3d-8f21-4d7c9a1b2e35" }
//!
//! 201 { "album_id": …, "protocol_version": …, "created": true  }
//! 200 { "album_id": …, "protocol_version": …, "created": false }
//! 400 error.album.invalid_id
//! 403 error.album.not_available
//! ```
//!
//! **`created` is for logs, not for branching.** A client re-provisions on every device and
//! after recovery; both answers mean "the album is yours and writable", and a client that
//! branched on the flag would be treating a normal case as an error.
//!
//! **`403` is uninformative on purpose.** One code, one fixed message, whatever the reason — a
//! derived album id is unguessable before creation, and an answer that said "somebody else
//! holds this" would turn the endpoint into an existence oracle over other accounts' ids.
//!
//! **No name is accepted.** The body is strict and holds the id and the album's retention window, so a `name` or
//! `description` is a `400` rather than a silently-dropped extra: a client is told the server
//! will not hold album titles rather than left to assume it did.
//!
//! **The pin comes back.** A client that has just provisioned learns which protocol the album
//! is pinned to without a second call — which is the value invariant 6 will compare its next
//! upload against.

use capsule_core::sidecar::album_retention_secs;
use capsule_i18n::error_codes;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};

use crate::album::{AlbumContext, AlbumRecord, ProvisionOutcome, is_canonical_album_id};
use crate::auth::AccessToken;
use crate::problem::RetryAfterHeader;
use crate::store::{AlbumId, OwnerId};

/// The albums surface: telling the server an album exists.
#[derive(Tag)]
#[tag(
    name = "albums",
    description = "Binding a client-derived album id to its owner."
)]
pub struct AlbumsTag;

/// The provisioning request.
#[derive(Schema, Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ProvisionAlbumRequest {
    /// The client-derived album id, as a canonical lowercase hyphenated UUID.
    pub album_id: String,
    /// How long the album keeps a deleted photo when the delete is not the owner's or the
    /// photo's creator's to shorten, in seconds. The first call fixes it for the album's life.
    /// Under 30 days, and absent, it is 30 days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_secs: Option<u64>,
}

/// What provisioning did.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ProvisionAlbumResponse {
    /// The album, echoed.
    pub album_id: String,
    /// The protocol date the album is pinned to — the server's, fixed at creation.
    pub protocol_version: String,
    /// How long the album keeps a deleted photo by default, in seconds, as fixed at creation.
    /// Absent from a server that predates it.
    pub retention_secs: Option<u64>,
    /// Whether this call created the album. Advisory; both answers mean the same thing.
    pub created: bool,
}

/// The two ways provisioning succeeds.
///
/// Both mean "the album is yours and writable"; the distinction is whether this call was the
/// one that made it so. A client never branches on it — which is why the `created` flag in the
/// body says the same thing as the status, for a reader looking at a log line rather than at a
/// response head.
#[derive(Reply)]
pub enum ProvisionReply {
    /// The album row was created and bound to the caller.
    #[reply(
        status = 201,
        description = "The album was created and bound to the caller"
    )]
    Created(ProvisionAlbumResponse),
    /// The id was already this caller's. Nothing was written.
    #[reply(
        status = 200,
        description = "The album id was already provisioned to this account; nothing was written"
    )]
    AlreadyProvisioned(ProvisionAlbumResponse),
}

/// Why an album was not provisioned.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum ProvisionRejection {
    /// The id is not a canonical hyphenated UUID.
    #[error("album_id must be a canonical lowercase hyphenated UUID")]
    #[problem(status = 400, title = "Invalid album id")]
    InvalidId {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The id cannot be bound to this account. One answer for every reason.
    #[error("that album id is not available")]
    #[problem(status = 403, title = "Album not available")]
    NotAvailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The store could not answer.
    #[error("the album could not be provisioned")]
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

/// Bind an album id to the authenticated caller.
///
/// Idempotent: the same id from a second device, or after a recovery, is a success that writes
/// nothing.
#[kynos::post("/v1/albums", operation_id = "provision_album", tag = AlbumsTag)]
pub async fn provision_album(
    Auth(credential): Auth<AccessToken>,
    Inject(albums): Inject<AlbumContext>,
    Json(request): Json<ProvisionAlbumRequest>,
) -> Result<ProvisionReply, ProvisionRejection> {
    if !is_canonical_album_id(&request.album_id) {
        return Err(ProvisionRejection::InvalidId {
            code: error_codes::ALBUM_INVALID_ID.into(),
        });
    }

    let owner = OwnerId::new(credential.user.as_str());
    let outcome = albums
        .albums()
        .provision(AlbumRecord {
            album_id: AlbumId::new(&request.album_id),
            owner_id: owner.clone(),
            // The server's own protocol, never the request's. An album whose pin came
            // from a request would have invariant 6 comparing a write against itself.
            protocol_version: capsule_core::crypto::primitives::PROTOCOL_VERSION.to_owned(),
            retention_secs: album_retention_secs(request.retention_secs),
            upgrade: None,
            created_at: albums.clock().now(),
        })
        .await
        .map_err(|error| unavailable(&error, &owner))?;

    match outcome {
        ProvisionOutcome::Created(record) => Ok(ProvisionReply::Created(describe(&record, true))),
        ProvisionOutcome::AlreadyProvisioned(record) => {
            Ok(ProvisionReply::AlreadyProvisioned(describe(&record, false)))
        }
        ProvisionOutcome::NotAvailable => Err(ProvisionRejection::NotAvailable {
            code: error_codes::ALBUM_NOT_AVAILABLE.into(),
        }),
    }
}

/// The album an owner's imports go to.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DefaultAlbumRequest {
    /// The album, as a canonical lowercase hyphenated UUID. One of the caller's.
    pub album_id: String,
}

/// Where an owner's imports go.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DefaultAlbumResponse {
    /// The album the owner chose, or `null` for the one every device of theirs derives.
    pub album_id: Option<String>,
}

/// The album the caller's imports go to when the user picks none.
///
/// It is no secret and grants nothing: an import still needs the album's write key.
#[kynos::get("/v1/albums/default", operation_id = "get_default_album", tag = AlbumsTag)]
pub async fn get_default_album(
    Auth(credential): Auth<AccessToken>,
    Inject(albums): Inject<AlbumContext>,
) -> Result<Json<DefaultAlbumResponse>, ProvisionRejection> {
    let owner = OwnerId::new(credential.user.as_str());
    let album = albums.albums().default_of(&owner).await;
    let album = album.map_err(|error| unavailable(&error, &owner))?;
    Ok(Json(DefaultAlbumResponse {
        album_id: album.map(|album| album.as_str().to_owned()),
    }))
}

/// Send the caller's imports to one of their albums, on every device.
///
/// An album that is not the caller's and one that does not exist are the same refusal.
#[kynos::put("/v1/albums/default", operation_id = "set_default_album", tag = AlbumsTag)]
pub async fn set_default_album(
    Auth(credential): Auth<AccessToken>,
    Inject(albums): Inject<AlbumContext>,
    Json(request): Json<DefaultAlbumRequest>,
) -> Result<Json<DefaultAlbumResponse>, ProvisionRejection> {
    if !is_canonical_album_id(&request.album_id) {
        return Err(ProvisionRejection::InvalidId {
            code: error_codes::ALBUM_INVALID_ID.into(),
        });
    }
    let owner = OwnerId::new(credential.user.as_str());
    let album = AlbumId::new(&request.album_id);
    let set = albums.albums().set_default(&owner, &album).await;
    if !set.map_err(|error| unavailable(&error, &owner))? {
        return Err(ProvisionRejection::NotAvailable {
            code: error_codes::ALBUM_NOT_AVAILABLE.into(),
        });
    }
    tracing::info!(%owner, %album, "an owner pointed their imports at an album");
    Ok(Json(DefaultAlbumResponse {
        album_id: Some(request.album_id),
    }))
}

/// The answer to a store that could not.
fn unavailable(error: &crate::store::StoreError, owner: &OwnerId) -> ProvisionRejection {
    tracing::error!(%error, %owner, "the album store could not answer");
    ProvisionRejection::Unavailable {
        retry: RetryAfterHeader::outage(),
        code: error_codes::ALBUM_UNAVAILABLE.into(),
    }
}

/// The response an accepted provisioning renders.
fn describe(record: &AlbumRecord, created: bool) -> ProvisionAlbumResponse {
    ProvisionAlbumResponse {
        album_id: record.album_id.as_str().to_owned(),
        protocol_version: record.protocol_version.clone(),
        retention_secs: Some(record.retention_secs),
        created,
    }
}
