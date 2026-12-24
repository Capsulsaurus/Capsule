//! Guest drops over the wire — the link, the deposit, and the adoption.
//!
//! [`crate::drop`] owns the store, the caps, and the reasons adoption is claimed rather than
//! taken. This module is the wire shape and its refusals.
//!
//! # Two audiences on one surface
//!
//! `/d/{opaque-id}` and its chunk path take **no credential**: the party using them is a guest
//! with no account. Everything under `/v1/drops` takes one, because it is the provisioning
//! owner reviewing what arrived. The two never overlap — a guest cannot list an inbox, and an
//! owner does not deposit through their own link.
//!
//! # Chunks are the album path's, verbatim
//!
//! `PATCH /d/{opaque-id}/{upload_id}` runs [`crate::upload::chunk::write_range`] — the same function
//! `PATCH /v1/upload/{id}` runs. Invariants 9–12 mean the same thing on both surfaces, and the
//! contract says so in as many words. What differs is authorization: an album chunk is the
//! session's uploader, a drop chunk is whoever holds the link, and that one difference is the
//! only thing this module reimplements.
//!
//! # The status audit
//!
//! | Status | Verdict |
//! | --- | --- |
//! | provision `201` / revoke `204` / discard `204` | the owner's operations |
//! | provision `403 error.quota.grace_locked` / `error.quota.suspended` | a link is metadata growth: the owner is past the quota grace window, or the operator suspended their quota (#725). A revocation is never refused |
//! | create `201` | a drop session, with its suggested chunk size |
//! | chunk `204` | staged, with the authoritative offset and `X-Capsule-Upload-Status`. The completing chunk is answered `waiting_for_processing` as soon as its deposit is started, never once the deposit ends (#1040) |
//! | status `200` | the session's state, its offset and declared size, and for `failed_processing` the deposit's `error.*` code: the one place a guest learns whether a detached deposit filed or refused the drop |
//! | links `200` | the owner's own links, each with its sealed Drop Key, whatever their state |
//! | content `200`/`206`/`304`/`416` | a pending drop's ciphertext, ranged, for its owner to review |
//! | content `404` | the row is not in the caller's inbox: unknown, adopted, discarded or another account's |
//! | adopt `200` | the asset exists and the inbox row is gone |
//! | status `503 error.drop.unavailable` | a store could not answer the probe; the guest polls again |
//! | create/chunk/status `404` | **one answer** for a malformed id, an unknown link, an expired one, a revoked one, a spent single-use one, and an unknown session — the guest path carries no credential |
//! | create `409 error.drop.cap_exhausted` | invariant 26: a cumulative cap on an otherwise-live link, which is *not* the indistinguishable `404` because the guest was handed a real link and needs to ask for a new one |
//! | create `413 error.drop.file_too_large` | invariant 28 |
//! | create `400 error.drop.malformed` | invariants 27 and 30 |
//! | create `403 error.drop.passphrase_required` | the link has a passphrase and the proof is absent, wrong, stale or already used |
//! | create `403 error.quota.exceeded` | invariant 29, charged to the **link owner** |
//! | create `403 error.quota.suspended` | the link owner's quota is suspended by the operator (#705) |
//! | create `507 error.drop.storage_full` | the server's disk is full or below its free-space reserve; no cap was spent. Carries a `retry_after` |
//! | create `429 error.drop.rate_limited` / `error.drop.at_capacity` | invariant 31: the per-source or per-link budget is spent, or its limiter partition is full, with a `retry_after` |
//! | adopt `404` / `409` | the row is not the caller's, or another adoption holds it |
//! | chunk `507 error.drop.storage_full` | the server's disk is full; nothing of the chunk was kept, so the same chunk at the same offset lands later. Carries a `retry_after`, and so `Retry-After` |
//! | chunk `503 error.drop.chunk_unavailable` | a collaborator could not answer before the chunk was recorded. Carries a `retry_after`; the guest resends the same chunk at the same offset |
//! | chunk `500` | the stage is shorter than the session's counter, which a retry does not repair. A deposit's failure is not a chunk's answer: no chunk waits for the deposit |
//! | `503` | elsewhere, a store could not answer, the limiter's included |

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::encryption::{NONCE_PREFIX_LEN, PLAINTEXT_CHUNK, ciphertext_len};
use capsule_core::crypto::keys::MAX_SEALED_SECRET_LEN;
use capsule_core::crypto::primitives::SuiteId;
use capsule_core::drop::{DROP_KEM_CT_LEN, PROOF_NONCE_LEN, PassphraseProof, UploadLinkId};
use capsule_i18n::error_codes;
use kynos::http::etag::ETag;
use kynos::http::media::OctetStream;
use kynos::prelude::*;
use kynos::response::range::served::{Conditions, Delivery, Served};
use kynos::response::status::NoContent;
use serde::{Deserialize, Serialize};
use tracing::Instrument as _;
use uuid::Uuid;

use crate::activity::{ActivityContext, ActivityKind};
use crate::auth::AccessToken;
use crate::blob::ContentAddress;
use crate::client_addr::ClientAddr;
use crate::counter::{Budget, CounterContext, CounterKey, Refusal, budgets};
use crate::drop::{
    Admission, DropContext, DropDeclaration, InboxEntry, LinkCaps, LinkProvisionOutcome,
    PROOF_FRESHNESS, UploadLinkRecord, deposit, is_opaque_id,
};
use crate::moderation::{self, ModerationContext, NotActive};
use crate::problem::{RetryAfterHeader, UNAVAILABLE_RETRY};
use crate::routes::upload::STORAGE_FULL_RETRY;
use crate::serve::BlobSource;
use crate::store::{BlobRole, OwnerId, UploadId, UploadSessionRecord, UploadSessionStatus, UserId};
use crate::upload::body::ChunkBody;
use crate::upload::chunk::{self, parse_checksum, parse_offset};

/// The drop surface: upload links, the guest deposit, and the owner's inbox.
#[derive(Tag)]
#[tag(
    name = "drops",
    description = "Guest uploads through a capability link, and the inbox they land in."
)]
pub struct DropsTag;

/// A link the owner is provisioning.
#[derive(Schema, Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ProvisionLinkRequest {
    /// The 128-bit opaque id, 32 lowercase hex characters, from the client's CSPRNG.
    pub opaque_id: String,
    /// The suite a drop must be sealed under.
    pub crypto_suite_id: u16,
    /// How long the link accepts drops, in seconds from its arrival here. Absent means no expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<u64>,
    /// Cumulative bytes across every drop on this link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_bytes: Option<u64>,
    /// How many files the link may deposit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_file_count: Option<u32>,
    /// The largest single file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_file_size: Option<u64>,
    /// Whether the link dies after its first successful drop.
    #[serde(default)]
    pub single_use: bool,
    /// An Argon2id **verifier**, 32 bytes as base64, when the link is passphrase-gated.
    ///
    /// A verifier and never a passphrase: this is an abuse gate the server checks, which is why
    /// it is stored here at all — unlike a share link's passphrase, which protects decryption
    /// and which the server never sees in any form. The salt and the cost it was derived with
    /// are the link fragment's, for the guest; the server needs neither.
    #[schema(max_length = 256)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passphrase_verifier: Option<String>,
    /// The Drop Key's private half, sealed for the owner's own devices, base64. Opaque to the
    /// server, which keeps it so that any of those devices can open what guests send, and
    /// returns it from the link listing to the owner only.
    pub sealed_drop_key: String,
}

/// One of the caller's upload links.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct UploadLinkResponse {
    /// The opaque id: the last path segment of the link's URL.
    pub opaque_id: String,
    /// The suite a drop is sealed under.
    pub crypto_suite_id: u16,
    /// When it was provisioned, RFC 3339.
    pub created_at: String,
    /// How long it still accepts drops, in seconds from this answer; `0` once it expired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<u64>,
    /// When it was revoked, RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
    /// Cumulative bytes it accepts across every drop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_bytes: Option<u64>,
    /// How many files it accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_file_count: Option<u32>,
    /// The largest single file it accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_file_size: Option<u64>,
    /// Whether it ends after its first drop.
    pub single_use: bool,
    /// Whether a guest must prove it knows a passphrase. The verifier itself is not returned.
    pub has_passphrase: bool,
    /// Bytes deposited through it.
    pub used_bytes: u64,
    /// Files deposited through it.
    pub used_files: u32,
    /// The sealed private half of its Drop Key, base64, as it was provisioned. Absent for a link
    /// from before the server kept it, through which no drop can be opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_drop_key: Option<String>,
}

/// The caller's upload links.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct UploadLinksResponse {
    /// Every link the caller provisioned, oldest first, whatever its state: a drop that arrived
    /// before its link ended still needs the link's key.
    pub links: Vec<UploadLinkResponse>,
}

/// Confirmation that a link is live.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ProvisionLinkResponse {
    /// The opaque id, echoed.
    pub opaque_id: String,
}

/// The two ways provisioning answers.
#[derive(Reply)]
pub enum ProvisionLinkReply {
    /// The link is live.
    #[reply(
        status = 201,
        description = "The upload link is provisioned and accepting drops"
    )]
    Created(ProvisionLinkResponse),
}

/// A guest's proof that it knows a link's passphrase (design/web-upload W2).
///
/// An HMAC-SHA-256 keyed by the Argon2id output the link's verifier is, over the link, the
/// guest's clock and a nonce. Neither the passphrase nor the derived value is ever sent, and a
/// captured proof is worth one use of one link inside a few minutes, which its guest has already
/// spent.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DropPassphraseProof {
    /// When the guest made it, in seconds since the Unix epoch. Refused more than five minutes
    /// from the server's clock, which a refusal reports as `server_time`.
    pub sent_at: u64,
    /// Sixteen bytes the guest never uses twice, base64.
    pub nonce: String,
    /// The MAC, 32 bytes, base64.
    pub mac: String,
}

/// A guest's declared drop.
///
/// Every field but `size` and `passphrase_proof` is an input to the key that wraps the file's own
/// key inside `kem_ct`, so the owner gets back exactly what is declared here, or a drop that does
/// not open.
///
/// **No `album_id`, no `amk_version`, no manifest, no provenance.** `deny_unknown_fields` is
/// what enforces invariant 30's *absence* clause: a drop that names an album is a `400` rather
/// than a field the server quietly ignores, because ignoring it would let a guest believe they
/// had written into an album.
#[derive(Schema, Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct CreateDropRequest {
    /// The declared content type, from the link's pinned protocol enum (invariant 27).
    #[schema(max_length = 255)]
    pub content_type: String,
    /// The ciphertext's total length.
    pub size: u64,
    /// The lowercase-hex SHA-256 finalization verifies against.
    pub ciphertext_hash: String,
    /// How many bytes the file has once decrypted. `size` must be the length that encrypts to.
    pub plaintext_size: u64,
    /// The plaintext chunk size it was encrypted in, which the suite fixes.
    pub chunk_size: u32,
    /// The STREAM nonce prefix, seven bytes, base64.
    pub nonce_prefix: String,
    /// The file's key and its name, encapsulated to the link's Drop Key, base64. Length fixed by
    /// the suite (invariant 30), whatever the name.
    #[schema(max_length = 8192)]
    pub kem_ct: String,
    /// The proof for a passphrase-gated link. Required exactly when the link carries a verifier,
    /// and ignored otherwise.
    ///
    /// It gates a **write** and adds no confidentiality — the guest already encrypts every
    /// asset. What it limits is *who may spend the owner's quota*
    /// ([Web Upload](../../../capsule-docs/src/content/docs/design/web-upload.md)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passphrase_proof: Option<DropPassphraseProof>,
}

/// The session a guest uploads into.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CreateDropResponse {
    /// The session id, and the last path segment of the chunk endpoint.
    pub upload_id: String,
    /// The chunk size to start with.
    pub suggested_chunk_size: u64,
}

/// The two ways creating a drop session answers.
#[derive(Reply)]
pub enum CreateDropReply {
    /// The session is open.
    #[reply(
        status = 201,
        description = "A drop session is open and accepting chunks"
    )]
    Created(CreateDropResponse),
}

/// One drop waiting for the owner.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct InboxEntryResponse {
    /// The drop's identifier, which adoption and discard name.
    pub drop_id: String,
    /// The link it arrived through.
    pub opaque_id: String,
    /// The ciphertext's content address.
    pub ciphertext_hash: String,
    /// How many bytes.
    pub size: u64,
    /// The guest's declared content type.
    pub content_type: String,
    /// The guest's declared plaintext size.
    pub plaintext_size: u64,
    /// The guest's declared chunk size.
    pub chunk_size: u32,
    /// The STREAM nonce prefix, seven bytes, base64.
    pub nonce_prefix: String,
    /// The file's key and its name, encapsulated to the link's Drop Key, base64. The owner opens
    /// it with the link's sealed key and every declared field above, as the guest declared them.
    pub kem_ct: String,
    /// When it landed, RFC 3339.
    pub received_at: String,
    /// Whether an adoption currently holds this row.
    ///
    /// Surfaced rather than hidden: a crash between claim and settle leaves a row here, and an
    /// owner who cannot see it cannot act on it.
    pub adopting: bool,
}

/// The owner's pending drops.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct InboxResponse {
    /// Everything waiting, oldest first.
    pub drops: Vec<InboxEntryResponse>,
}

/// What adoption produced.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AdoptResponse {
    /// The asset the drop became.
    pub asset_id: String,
}

/// The link being addressed.
#[derive(PathParams, Schema)]
pub struct LinkPath {
    /// The opaque id.
    pub opaque_id: String,
}

/// A chunk within a drop session.
#[derive(PathParams, Schema)]
pub struct DropChunkPath {
    /// The opaque id of the link the session belongs to.
    pub opaque_id: String,
    /// The session id.
    pub upload_id: String,
}

/// A pending drop.
#[derive(PathParams, Schema)]
pub struct DropPath {
    /// The drop's identifier.
    pub drop_id: String,
}

/// The headers a drop chunk carries.
#[derive(HeaderParams)]
pub struct DropChunkHeaders {
    /// Where in the blob this chunk starts.
    #[header(rename = "X-Capsule-Offset")]
    offset: Option<String>,
    /// The chunk's SHA-256, bare lowercase hex. Required: the idempotency tuple is undefined
    /// without it.
    #[header(rename = "X-Capsule-Checksum")]
    checksum: Option<String>,
}

/// The authoritative offset and the session's state, returned on every accepted chunk.
#[derive(HeaderParams)]
pub struct DropOffsetHeader {
    /// Where the session is now.
    #[header(rename = "X-Capsule-Offset")]
    offset: u64,
    /// `uploading`, or `waiting_for_processing` once the drop holds every declared byte and its
    /// deposit is running. The deposit is never awaited by the chunk that completes it.
    #[header(rename = "X-Capsule-Upload-Status")]
    upload_status: String,
}

/// Why an owner operation failed.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum LinkRejection {
    /// The body cannot be a link.
    #[error("{detail}")]
    #[problem(status = 400, title = "Malformed upload link")]
    Malformed {
        /// What was wrong, in English.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The owner is over their storage limit and past the grace window.
    ///
    /// A new upload link is metadata growth (quota.md, "Grace expired"), refused as a new share
    /// link is. Never returned by a revocation, which frees nothing but must never be refused.
    #[error("this account is over its storage limit and past the grace window")]
    #[problem(status = 403, title = "Quota grace expired")]
    QuotaGraceExpired {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The owner's quota is suspended by the server's operator (#705).
    ///
    /// A new upload link is metadata growth, which a suspension refuses as the grace window
    /// does. Never returned by a revocation.
    #[error("this account's storage is suspended")]
    #[problem(status = 403, title = "Quota suspended")]
    QuotaSuspended {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The account is suspended, which refuses a new upload link (design/moderation.md).
    #[error("this account is suspended")]
    #[problem(status = 403, title = "Account suspended")]
    AccountSuspended {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A store could not answer.
    #[error("the upload link could not be provisioned")]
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

impl From<NotActive> for LinkRejection {
    fn from(refusal: NotActive) -> Self {
        match refusal {
            NotActive::Suspended => Self::AccountSuspended {
                code: error_codes::MODERATION_ACCOUNT_SUSPENDED.into(),
            },
            NotActive::Unavailable => Self::unavailable(),
        }
    }
}

/// Why a guest's chunk was refused.
///
/// A separate enum from [`DropRejection`] rather than a shared one, because the chunk path
/// cannot produce a quota refusal, a cap exhaustion or a too-large file — those are decided once
/// when the session opens. Sharing would make this operation declare three statuses it can never
/// return, which is the over-declared-status defect running the other way.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum DropChunkRejection {
    /// The chunk's own headers or body are unusable.
    #[error("{detail}")]
    #[problem(status = 400, title = "Malformed chunk")]
    Malformed {
        /// What was wrong, in English.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The link or the session is not here. One answer, as on session creation.
    #[error("not found")]
    #[problem(status = 404, title = "Not found")]
    NotFound,

    /// The chunk was refused by invariants 9–12.
    #[error("{detail}")]
    #[problem(status = 409, title = "Chunk refused")]
    Refused {
        /// What was wrong, in English.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A failure a retry of this chunk cannot repair, so it is not a wait: the stage is shorter
    /// than the session's counter.
    #[error("the chunk could not be accepted")]
    #[problem(status = 500, title = "Internal server error")]
    Internal {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The server's disk is full. Nothing of this chunk was kept, so the same chunk at the same
    /// offset lands once space is freed.
    #[error("the server has no space left for this chunk")]
    #[problem(status = 507, title = "Insufficient storage")]
    StorageFull {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// How long to wait before retrying, in seconds.
        #[problem(extension)]
        retry_after: u64,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },

    /// A collaborator could not answer. Retryable: the guest waits out `Retry-After` and sends
    /// the same chunk at the same offset.
    #[error("the chunk could not be accepted")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// How long to wait before retrying, in seconds.
        #[problem(extension)]
        retry_after: u64,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

impl DropChunkRejection {
    /// The refusal's stable code, for its log line.
    fn code(&self) -> &'static str {
        match self {
            // Coded by the layer above, which every codeless problem passes through.
            Self::NotFound => error_codes::REQUEST_NOT_FOUND,
            Self::Malformed { code, .. }
            | Self::Refused { code, .. }
            | Self::Internal { code }
            | Self::StorageFull { code, .. }
            | Self::Unavailable { code, .. } => code.as_str(),
        }
    }

    /// The chunk's headers or body are unusable.
    fn malformed(detail: &str) -> Self {
        Self::Malformed {
            detail: detail.to_owned(),
            code: error_codes::DROP_MALFORMED.into(),
        }
    }

    /// Invariants 9–12 refused it.
    fn refused(detail: &str) -> Self {
        Self::Refused {
            detail: detail.to_owned(),
            code: error_codes::DROP_CHUNK_REFUSED.into(),
        }
    }

    /// A collaborator could not answer; the guest retries after a short wait.
    fn unavailable() -> Self {
        Self::Unavailable {
            code: error_codes::DROP_CHUNK_UNAVAILABLE.into(),
            retry_after: RetryAfterHeader::wait(UNAVAILABLE_RETRY).retry_after,
            retry: RetryAfterHeader::wait(UNAVAILABLE_RETRY),
        }
    }

    /// The disk is full; the guest retries once space has had time to come back.
    fn storage_full() -> Self {
        Self::StorageFull {
            code: error_codes::DROP_STORAGE_FULL.into(),
            retry_after: RetryAfterHeader::wait(STORAGE_FULL_RETRY).retry_after,
            retry: RetryAfterHeader::wait(STORAGE_FULL_RETRY),
        }
    }

    /// A failure a retry of the chunk cannot repair.
    fn internal() -> Self {
        Self::Internal {
            code: error_codes::DROP_UNAVAILABLE.into(),
        }
    }
}

/// Why a guest's drop was refused.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum DropRejection {
    /// The declaration is not a usable drop (invariants 27 and 30).
    #[error("{detail}")]
    #[problem(status = 400, title = "Malformed drop")]
    Malformed {
        /// What was wrong, in English.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The link, or the session, is not here.
    ///
    /// **One answer** for a malformed id, an unknown link, an expired one, a revoked one, a
    /// spent single-use one, and an unknown session. The guest path carries no credential, so
    /// anything that distinguished them would be an enumeration oracle.
    #[error("not found")]
    #[problem(status = 404, title = "Not found")]
    NotFound,

    /// The link is passphrase-gated and the presented proof was absent, wrong, too far from the
    /// server's clock, or already used.
    ///
    /// Distinct from the indistinguishable `404`, and deliberately so: the caller already holds
    /// the opaque id, so "this link needs a passphrase" tells them nothing they did not have —
    /// and answering `404` would send a guest with a typo away believing the link is dead.
    #[error("this link requires a passphrase")]
    #[problem(status = 403, title = "Passphrase required")]
    PassphraseRequired {
        /// This server's clock, in seconds since the Unix epoch. A guest whose own clock is far
        /// off makes its proof again by this one, rather than being told a right passphrase is
        /// wrong for as long as its clock is.
        #[problem(extension)]
        server_time: u64,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The owner's quota will not admit the drop (invariant 29).
    #[error("the link owner's quota will not admit this drop")]
    #[problem(status = 403, title = "Quota exceeded")]
    QuotaExceeded {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The link owner's quota is suspended by the server's operator (#705).
    ///
    /// Distinct from [`Self::QuotaExceeded`] because waiting for the owner to free space will not
    /// lift it, which is what the guest needs to know.
    #[error("the link owner's storage is suspended")]
    #[problem(status = 403, title = "Quota suspended")]
    QuotaSuspended {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A cumulative cap on an otherwise-live link (invariant 26).
    ///
    /// Deliberately **not** the indistinguishable `404`: the guest was handed a real link by
    /// somebody who wants their photos, and needs to be told to ask for a new one rather than
    /// to conclude the link never existed.
    #[error("this link has no room left")]
    #[problem(status = 409, title = "Link capacity exhausted")]
    CapExhausted {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The file alone is larger than the link permits (invariant 28).
    #[error("this link accepts files up to {limit} bytes")]
    #[problem(status = 413, title = "File too large")]
    FileTooLarge {
        /// The largest single file this link accepts.
        #[problem(extension)]
        limit: u64,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// Too many drop-session creations against this link (invariant 31), **or** the limiter is
    /// holding as many distinct links as it will hold.
    ///
    /// Two causes, one status, told apart by `code`: `error.drop.rate_limited` is this link's own
    /// budget spent, `error.drop.at_capacity` is the limiter's per-link partition full. The
    /// second used to render `500 error.drop.unavailable`, which told a client to report an
    /// outage and an operator to go looking for one, when the limiter was working exactly as
    /// designed and would clear itself inside the window.
    #[error("too many uploads through this link")]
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

    /// The server's disk is full, or below its free-space reserve. No cap was spent.
    #[error("the server has no space left for this drop")]
    #[problem(status = 507, title = "Insufficient storage")]
    StorageFull {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// How long to wait before retrying, in seconds.
        #[problem(extension)]
        retry_after: u64,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },

    /// A store could not answer.
    #[error("the drop could not be accepted")]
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

/// Why the inbox, or the caller's links, could not be read.
///
/// One variant, because one thing can go wrong: the caller is authenticated, the account is
/// theirs, and there is nothing to look up. A shared enum across the three inbox operations
/// would make this operation *declare* a `404` and a `400` it cannot produce, which is exactly
/// the over-declared-status defect in reverse.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum InboxReadRejection {
    /// The store could not answer.
    #[error("the drop store could not be read")]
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

/// Why a drop's bytes were not served.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum DropContentRejection {
    /// No such drop in the caller's inbox: one answer for unknown, adopted, discarded and
    /// somebody else's.
    #[error("no such drop")]
    #[problem(status = 404, title = "Not found")]
    NotFound {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A store could not answer.
    #[error("the drop could not be served")]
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

impl DropContentRejection {
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::DROP_UNAVAILABLE.into(),
        }
    }
}

/// Why a discard failed.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum DiscardRejection {
    /// No such drop in the caller's inbox.
    #[error("no such drop")]
    #[problem(status = 404, title = "Not found")]
    NotFound {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The store could not answer.
    #[error("the drop could not be discarded")]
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

/// Why an adoption failed.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum AdoptRejection {
    /// No such drop in the caller's inbox.
    ///
    /// One answer for unknown and for somebody else's, so the endpoint is not an oracle over
    /// guessed drop ids.
    #[error("no such drop")]
    #[problem(status = 404, title = "Not found")]
    NotFound {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The adoption's manifest or its target was refused.
    #[error("{detail}")]
    #[problem(status = 400, title = "Adoption refused")]
    Refused {
        /// What was wrong, in English.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The account is suspended, which refuses an adoption (design/moderation.md).
    #[error("this account is suspended")]
    #[problem(status = 403, title = "Account suspended")]
    AccountSuspended {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A store could not answer.
    #[error("the inbox could not be read")]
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

impl From<NotActive> for AdoptRejection {
    fn from(refusal: NotActive) -> Self {
        match refusal {
            NotActive::Suspended => Self::AccountSuspended {
                code: error_codes::MODERATION_ACCOUNT_SUSPENDED.into(),
            },
            NotActive::Unavailable => Self::unavailable(),
        }
    }
}

/// Provision an upload link.
///
/// A link is metadata growth: an owner past their quota grace window is refused
/// `403 error.quota.grace_locked`, and one whose quota the operator suspended
/// `403 error.quota.suspended`. A suspended account is refused
/// `403 error.moderation.account_suspended`.
#[kynos::post("/v1/drops/links", operation_id = "provision_link", tag = DropsTag)]
pub async fn provision_link(
    Auth(credential): Auth<AccessToken>,
    Inject(drops): Inject<DropContext>,
    Inject(quota): Inject<crate::quota::QuotaContext>,
    Inject(activity): Inject<ActivityContext>,
    Inject(moderation): Inject<ModerationContext>,
    Json(request): Json<ProvisionLinkRequest>,
) -> Result<ProvisionLinkReply, LinkRejection> {
    let owner = UserId::new(credential.user.as_str());
    moderation::require_active(&moderation, &owner, "provision an upload link").await?;

    if !is_opaque_id(&request.opaque_id) {
        return Err(LinkRejection::malformed(
            "opaque_id must be 32 lowercase hex characters",
        ));
    }
    if SuiteId::from_u16(request.crypto_suite_id).is_none() {
        return Err(LinkRejection::malformed("crypto_suite_id is not known"));
    }
    let passphrase_verifier = match &request.passphrase_verifier {
        None => None,
        Some(raw) => Some(decode_array(raw).ok_or_else(|| {
            LinkRejection::malformed("passphrase_verifier is not 32 bytes of base64")
        })?),
    };
    let sealed_drop_key = BASE64
        .decode(&request.sealed_drop_key)
        .ok()
        .filter(|key| !key.is_empty() && key.len() <= MAX_SEALED_SECRET_LEN)
        .ok_or_else(|| {
            LinkRejection::malformed("sealed_drop_key is not base64 of a sealed secret's length")
        })?;
    let now = crate::postgres::time::stored(drops.clock().now());
    let expires_at = request
        .expires_in
        .map(|seconds| crate::store::seconds_from(now, seconds));

    // After the body is known to be a link, so a malformed request is told so whatever the
    // owner's state, and before anything is recorded (quota.md, "Grace expired").
    admit_link_growth(&quota, &owner).await?;

    let outcome = drops
        .drops()
        .provision(UploadLinkRecord {
            opaque_id: request.opaque_id.clone(),
            owner_id: owner.clone(),
            crypto_suite_id: request.crypto_suite_id,
            protocol_version: capsule_core::crypto::primitives::PROTOCOL_VERSION.to_owned(),
            caps: LinkCaps {
                expires_at,
                max_total_bytes: request.max_total_bytes,
                max_file_count: request.max_file_count,
                max_file_size: request.max_file_size,
                single_use: request.single_use,
            },
            passphrase_verifier,
            sealed_drop_key: Some(sealed_drop_key),
            created_at: now,
            used_bytes: 0,
            used_files: 0,
            revoked_at: None,
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, %owner, "the drop store could not provision a link");
            LinkRejection::unavailable()
        })?;
    if outcome == LinkProvisionOutcome::Conflict {
        // One answer whoever holds the id, the caller included, so this is no oracle over
        // whose a known id is — and never a replace, which would hand the link over (#553).
        return Err(LinkRejection::malformed(OPAQUE_ID_HELD));
    }

    activity
        .record(
            &owner,
            ActivityKind::DropLinkCreated,
            Some(&credential.session),
            Some(&request.opaque_id),
        )
        .await;
    Ok(ProvisionLinkReply::Created(ProvisionLinkResponse {
        opaque_id: request.opaque_id,
    }))
}

/// The caller's upload links, each with the sealed private half of its Drop Key.
///
/// How a device that did not issue a link comes to open what arrived through it. The caller's
/// own links only: there is no parameter that could name another account's.
#[kynos::get("/v1/drops/links", operation_id = "list_upload_links", tag = DropsTag)]
pub async fn list_upload_links(
    Auth(credential): Auth<AccessToken>,
    Inject(drops): Inject<DropContext>,
) -> Result<Json<UploadLinksResponse>, InboxReadRejection> {
    let owner = UserId::new(credential.user.as_str());
    let links = drops.drops().links(&owner).await.map_err(|error| {
        tracing::error!(%error, %owner, "the drop store could not list an account's links");
        InboxReadRejection::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::DROP_UNAVAILABLE.into(),
        }
    })?;
    tracing::debug!(%owner, links = links.len(), "an account's upload links were listed");
    let now = drops.clock().now();
    Ok(Json(UploadLinksResponse {
        links: links
            .into_iter()
            .map(|link| describe_link(link, now))
            .collect(),
    }))
}

/// Refuse a new upload link from an owner past their quota grace window, or whose quota the
/// operator suspended (#705) — the states a share link is refused in, decided by the same
/// [`crate::routes::share::metadata_growth_refusal`].
async fn admit_link_growth(
    quota: &crate::quota::QuotaContext,
    owner: &UserId,
) -> Result<(), LinkRejection> {
    let refusal = crate::routes::share::metadata_growth_refusal(quota, owner)
        .await
        .map_err(|error| {
            tracing::error!(%error, %owner, "the quota ledger could not answer for an upload link");
            LinkRejection::unavailable()
        })?;
    match refusal {
        None => Ok(()),
        Some(crate::quota::QuotaState::Suspended) => {
            tracing::info!(%owner, "an upload link was refused: the account's quota is suspended");
            Err(LinkRejection::QuotaSuspended {
                code: error_codes::QUOTA_SUSPENDED.into(),
            })
        }
        Some(state) => {
            tracing::info!(%owner, ?state, "an upload link was refused: past the quota grace window");
            Err(LinkRejection::QuotaGraceExpired {
                code: error_codes::QUOTA_GRACE_LOCKED.into(),
            })
        }
    }
}

/// Revoke one of the caller's links.
///
/// Never consults the quota: a revocation frees nothing but is admitted in every state,
/// suspended and past the grace window included.
///
/// Indistinguishable and idempotent, for the same reason a share revocation is: saying "there
/// was nothing to revoke" would be a lookup.
#[kynos::delete(
    "/v1/drops/links/{opaque_id}",
    operation_id = "revoke_link",
    tag = DropsTag
)]
pub async fn revoke_link(
    Auth(credential): Auth<AccessToken>,
    Inject(drops): Inject<DropContext>,
    Inject(activity): Inject<ActivityContext>,
    Path(path): Path<LinkPath>,
) -> Result<NoContent, LinkRejection> {
    let owner = UserId::new(credential.user.as_str());
    let revoked = drops
        .drops()
        .revoke(&owner, &path.opaque_id, drops.clock().now())
        .await
        .map_err(|error| {
            tracing::error!(%error, %owner, "the drop store could not revoke a link");
            LinkRejection::unavailable()
        })?;
    // As a share revocation: only one that changed something is the owner's event.
    if revoked {
        activity
            .record(
                &owner,
                ActivityKind::DropLinkRevoked,
                Some(&credential.session),
                Some(&path.opaque_id),
            )
            .await;
    }
    Ok(NoContent)
}

/// Charge one of invariant 31's limiters, failing closed.
async fn charge_drop_limiter(
    counters: &CounterContext,
    key: &CounterKey,
    budget: Budget,
) -> Result<(), DropRejection> {
    counters
        .admit(key, budget)
        .await
        .map_err(|refusal| match refusal {
            Refusal::Limited { retry_after, now } => DropRejection::RateLimited {
                code: error_codes::DROP_RATE_LIMITED.into(),
                retry_after: RetryAfterHeader::until(retry_after, now).retry_after,
                retry: RetryAfterHeader::until(retry_after, now),
            },
            // A full partition is the limiter working, not a broken store, and a caller told
            // `500` cannot tell the difference. Fail-closed either way; only the answer differs.
            Refusal::AtCapacity { retry_after, now } => DropRejection::RateLimited {
                code: error_codes::DROP_AT_CAPACITY.into(),
                retry_after: RetryAfterHeader::until(retry_after, now).retry_after,
                retry: RetryAfterHeader::until(retry_after, now),
            },
            Refusal::Unreachable => DropRejection::unavailable(),
        })
}

/// Open a drop session through a link.
///
/// Invariants 26–30 in order: the link admits the file and reserves its caps in one store
/// operation, then the owner's quota is charged, then the declaration is checked. A drop the
/// owner's quota will not admit is `403 error.quota.exceeded`, or `403 error.quota.suspended`
/// while the operator has suspended the owner's quota.
#[kynos::post("/d/{opaque_id}", operation_id = "create_drop", tag = DropsTag)]
pub async fn create_drop(
    Inject(drops): Inject<DropContext>,
    Inject(quota): Inject<crate::quota::QuotaContext>,
    Inject(counters): Inject<CounterContext>,
    client: ClientAddr,
    Path(path): Path<LinkPath>,
    Json(request): Json<CreateDropRequest>,
) -> Result<CreateDropReply, DropRejection> {
    // Invariant 31's two limiters, charged before the link is resolved so probing costs the
    // prober whether or not the id exists. The per-source budget goes first and is
    // charged even for a malformed id, so a sweep of junk ids still spends the sweeper's budget;
    // a source that has spent it cannot drain the link's budget for the guest it was sent to.
    // The source is the address the router resolved through the trusted proxies (#704), never a
    // forwarding header taken on its word.
    charge_drop_limiter(
        &counters,
        &CounterKey::DropSource(client.source_key()),
        budgets::DROP_SOURCE,
    )
    .await?;
    if !is_opaque_id(&path.opaque_id) {
        return Err(DropRejection::NotFound);
    }
    charge_drop_limiter(
        &counters,
        &CounterKey::DropLink(path.opaque_id.clone()),
        budgets::DROP_LINK,
    )
    .await?;

    // Invariant 30's shape, before the link is touched: a declaration that cannot be a drop
    // must not spend a cap on its way to being refused.
    if request.size == 0 {
        return Err(DropRejection::malformed("size must be greater than zero"));
    }
    let Ok(address) = ContentAddress::parse(&request.ciphertext_hash) else {
        return Err(DropRejection::malformed(
            "ciphertext_hash is not a content address",
        ));
    };
    let declared = declaration_of(&request)?;

    let link = drops
        .drops()
        .resolve(&path.opaque_id)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the drop store could not resolve a link");
            DropRejection::unavailable()
        })?
        // Before the passphrase: a dead link that asked for one would say it once lived (#1639).
        .filter(|link| link.is_live_at(drops.clock().now()))
        .ok_or(DropRejection::NotFound)?;

    // The abuse gate, **before** the cap is reserved. A wrong passphrase that spent a cap on its
    // way to being refused would let a guesser burn the link down — which is the one thing the
    // passphrase exists to stop. That costs a second lookup of a record `charge` also reads, and
    // the duplication is not a race: a verifier is fixed at provision, and a link that is revoked
    // between the two reads still fails `charge`.
    if let Some(verifier) = &link.passphrase_verifier {
        require_proof(
            &counters,
            drops.clock().now(),
            &path.opaque_id,
            verifier,
            request.passphrase_proof.as_ref(),
        )
        .await?;
    }

    // Before a cap is reserved, so a drop the disk could not take costs the link nothing.
    drops.blobs().admits_writes().await.map_err(|error| {
        tracing::warn!(%error, "a drop was refused: the blob root takes no writes");
        DropRejection::from_blob_store(&error)
    })?;

    let now = drops.clock().now();
    let admission = drops
        .drops()
        .charge(&path.opaque_id, request.size, now)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the drop store could not charge a link");
            DropRejection::unavailable()
        })?;

    let (owner, protocol_version) = match admission {
        Admission::Admitted {
            owner_id,
            protocol_version,
            ..
        } => (owner_id, protocol_version),
        Admission::NotLive => return Err(DropRejection::NotFound),
        Admission::CapExhausted => {
            return Err(DropRejection::CapExhausted {
                code: error_codes::DROP_CAP_EXHAUSTED.into(),
            });
        }
        Admission::FileTooLarge { limit } => {
            return Err(DropRejection::FileTooLarge {
                limit,
                code: error_codes::DROP_FILE_TOO_LARGE.into(),
            });
        }
    };

    // Invariant 29: the *link owner's* quota, not the guest's — the guest has no account. The
    // album path's own reservation, with `upload_user_id = owner_id`: concurrent drops are each
    // charged before a byte arrives, so together they cannot pass the owner's limit. A refusal
    // gives the link its caps back: a drop the quota refused never happened, and leaving the cap
    // spent would let a full account burn a guest's link down.
    let charge = match charge_owner(&quota, &owner, &address, request.size).await {
        Ok(charge) => charge,
        Err(rejection) => {
            refund(&drops, &path.opaque_id, request.size).await;
            return Err(rejection);
        }
    };

    let upload_id = UploadId::new(Uuid::new_v4().to_string());
    let record = UploadSessionRecord {
        upload_id: upload_id.clone(),
        // The drop id the inbox will file it under. Minted now so the session and the row it
        // becomes are one identifier from the start.
        asset_id: crate::store::AssetId::new(DropContext::new_drop_id()),
        owner_id: OwnerId::new(owner.as_str()),
        upload_user_id: owner.clone(),
        // No album, ever (invariant 30). A drop can only land in the inbox.
        album_id: None,
        content_type: Some(request.content_type.clone()),
        expected_hash: address.as_str().to_owned(),
        crypto_suite_id: 0,
        protocol_version,
        blob_role: BlobRole::Original,
        intent_id: None,
        // A drop carries no manifest. The album path's envelope gate never runs here, which is
        // invariant 30's *absence* clause made structural rather than checked.
        manifest_envelope: String::new(),
        committed: crate::store::CommittedSet::default(),
        // The guest drop client sends in order, one range at a time.
        in_flight_cap: 1,
        total_size: request.size,
        status: UploadSessionStatus::Pending,
        failure_code: None,
        created_at: now,
        last_progress_at: now,
    };

    let drop_id = record.asset_id.to_string();
    // The stage first, then the record that names it, as the album path opens a session: a stage
    // with no session is an orphan the sweeps delete, never a session that cannot take a byte.
    if let Err(error) = drops.blobs().begin(&upload_id).await {
        tracing::error!(%error, "the blob store could not stage a drop");
        undo_create(&drops, &path.opaque_id, &record).await;
        return Err(DropRejection::from_blob_store(&error));
    }
    if let Err(error) = drops.sessions().open(record.clone()).await {
        tracing::error!(%error, "the upload session store could not open a drop");
        undo_create(&drops, &path.opaque_id, &record).await;
        return Err(DropRejection::unavailable());
    }

    // Charged nothing because the bytes were already attributed: that attribution may have gone
    // while the session opened, so it is asked again now the session holds the address
    // ([`crate::upload::reservation`], "Racing a create for the same bytes").
    if charge == crate::quota::UploadCharge::AlreadyAttributed
        && let Err(rejection) = charge_owner(&quota, &owner, &address, request.size).await
    {
        undo_create(&drops, &path.opaque_id, &record).await;
        return Err(rejection);
    }

    // The guest's declaration, held until the bytes land. It has nowhere to live on the upload
    // session record — `kem_ct` is a drop's field and an album upload has none.
    if let Err(error) = drops
        .drops()
        .reserve(
            crate::drop::PendingDeposit {
                drop_id,
                opaque_id: path.opaque_id.clone(),
                owner_id: owner.clone(),
                declared,
                size: request.size,
            },
            &upload_id,
        )
        .await
    {
        tracing::error!(%error, "a drop declaration could not be held");
        undo_create(&drops, &path.opaque_id, &record).await;
        return Err(DropRejection::unavailable());
    }

    tracing::info!(%owner, size = request.size, "a guest opened a drop session");
    Ok(CreateDropReply::Created(CreateDropResponse {
        upload_id: upload_id.to_string(),
        suggested_chunk_size: chunk::suggested_chunk_size(request.size),
    }))
}

/// `text` as base64 of exactly `N` bytes.
fn decode_array<const N: usize>(text: &str) -> Option<[u8; N]> {
    BASE64.decode(text).ok()?.try_into().ok()
}

/// The fields of a request the owner needs back, checked as far as a server that can open none of
/// them can (invariant 30).
fn declaration_of(request: &CreateDropRequest) -> Result<DropDeclaration, DropRejection> {
    if request.content_type.trim().is_empty() {
        return Err(DropRejection::malformed("content_type is required"));
    }
    if usize::try_from(request.chunk_size) != Ok(PLAINTEXT_CHUNK) {
        return Err(DropRejection::malformed(
            "chunk_size is not the suite's chunk size",
        ));
    }
    // Compared first, so the expected length is computed for a size that exists.
    if request.plaintext_size > request.size
        || ciphertext_len(request.plaintext_size) != request.size
    {
        return Err(DropRejection::malformed(
            "size is not what plaintext_size encrypts to",
        ));
    }
    let nonce_prefix: [u8; NONCE_PREFIX_LEN] = decode_array(&request.nonce_prefix)
        .ok_or_else(|| DropRejection::malformed("nonce_prefix is not 7 bytes of base64"))?;
    let kem_ct = BASE64
        .decode(&request.kem_ct)
        .ok()
        .filter(|kem_ct| kem_ct.len() == DROP_KEM_CT_LEN)
        .ok_or_else(|| {
            DropRejection::malformed("kem_ct is not base64 of the suite's fixed length")
        })?;
    Ok(DropDeclaration {
        content_type: request.content_type.clone(),
        plaintext_size: request.plaintext_size,
        chunk_size: request.chunk_size,
        nonce_prefix,
        kem_ct,
    })
}

/// Pass a guest whose `proof` a holder of the link's passphrase made, a moment ago, and that no
/// one has presented before (design/web-upload W1 and W2).
///
/// The nonce is looked up before the MAC is checked and spent only after, so guesses cannot fill
/// the memory of nonces, and two copies racing past the look-up still meet a one-use budget.
async fn require_proof(
    counters: &CounterContext,
    now: jiff::Timestamp,
    opaque_id: &str,
    verifier: &[u8; 32],
    proof: Option<&DropPassphraseProof>,
) -> Result<(), DropRejection> {
    let refused = |why: &'static str| {
        tracing::info!(%opaque_id, why, "a drop was refused: no usable passphrase proof");
        DropRejection::PassphraseRequired {
            server_time: u64::try_from(now.as_second()).unwrap_or(0),
            code: error_codes::DROP_PASSPHRASE_REQUIRED.into(),
        }
    };
    let link = UploadLinkId::from_hex(opaque_id).ok_or(DropRejection::NotFound)?;
    let Some(proof) = proof else {
        return Err(refused("absent"));
    };
    let nonce: Option<[u8; PROOF_NONCE_LEN]> = decode_array(&proof.nonce);
    let (Some(nonce), Some(mac)) = (nonce, decode_array(&proof.mac)) else {
        return Err(refused("malformed"));
    };
    let fresh = i64::try_from(proof.sent_at)
        .ok()
        .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
        .is_some_and(|sent_at| now.duration_since(sent_at).abs() <= PROOF_FRESHNESS);
    if !fresh {
        return Err(refused("stale"));
    }

    let unreachable = |error: crate::store::StoreError| {
        tracing::error!(%error, "the proof nonce counter could not be reached");
        DropRejection::unavailable()
    };
    // The bytes and not the text they arrived as, so no second spelling is a second nonce.
    let used =
        CounterKey::DropProofNonce(format!("{opaque_id}:{:032x}", u128::from_be_bytes(nonce)));
    if !counters
        .peek(&used, budgets::DROP_PROOF_NONCE)
        .await
        .map_err(unreachable)?
        .admits()
    {
        return Err(refused("replayed"));
    }
    let presented = PassphraseProof {
        sent_at: proof.sent_at,
        nonce,
        mac,
    };
    if !presented.verify(verifier, &link.0) {
        return Err(refused("wrong"));
    }
    match counters.admit(&used, budgets::DROP_PROOF_NONCE).await {
        Ok(()) => {
            tracing::debug!(%opaque_id, "a passphrase proof was accepted and its nonce spent");
            Ok(())
        }
        Err(Refusal::Limited { .. }) => Err(refused("replayed")),
        Err(Refusal::AtCapacity { retry_after, now }) => Err(DropRejection::RateLimited {
            code: error_codes::DROP_AT_CAPACITY.into(),
            retry_after: RetryAfterHeader::until(retry_after, now).retry_after,
            retry: RetryAfterHeader::until(retry_after, now),
        }),
        Err(Refusal::Unreachable) => Err(DropRejection::unavailable()),
    }
}

/// Append one chunk to a drop session.
///
/// The link is the credential: possession of the opaque id, plus a session that belongs to it.
/// Everything after that is [`crate::upload::chunk::write_range`] — the album path's own
/// function.
#[kynos::patch(
    "/d/{opaque_id}/{upload_id}",
    operation_id = "append_drop_chunk",
    tag = DropsTag
)]
pub async fn append_drop_chunk(
    Inject(drops): Inject<DropContext>,
    Path(path): Path<DropChunkPath>,
    Headers(headers): Headers<DropChunkHeaders>,
    body: ChunkBody,
) -> Result<WithHeaders<NoContent, DropOffsetHeader>, DropChunkRejection> {
    let id = UploadId::new(&path.upload_id);
    append(drops, &path.opaque_id, &id, headers, body)
        .await
        .inspect_err(|refusal| {
            tracing::info!(upload_id = %id, code = refusal.code(), %refusal, "a drop chunk was refused");
        })
}

/// [`append_drop_chunk`], whose every refusal that logs with the upload id.
async fn append(
    drops: DropContext,
    opaque_id: &str,
    id: &UploadId,
    headers: DropChunkHeaders,
    body: ChunkBody,
) -> Result<WithHeaders<NoContent, DropOffsetHeader>, DropChunkRejection> {
    if !is_opaque_id(opaque_id) {
        return Err(DropChunkRejection::NotFound);
    }

    let link = drops.drops().resolve(opaque_id).await.map_err(|error| {
        tracing::error!(%error, "the drop store could not resolve a link");
        DropChunkRejection::unavailable()
    })?;
    // A revoked link stops accepting chunks for sessions already open under it. That is the
    // point of revoking: a guest mid-upload is exactly who the owner is revoking against.
    let Some(link) = link.filter(|link| link.is_live_for_chunks_at(drops.clock().now())) else {
        return Err(DropChunkRejection::NotFound);
    };

    let record = drops.sessions().read(id).await.map_err(|error| {
        tracing::error!(%error, "the upload session store could not answer for a drop");
        DropChunkRejection::unavailable()
    })?;
    // The session must belong to *this* link's owner, or a guest holding one link could append
    // to another's session by guessing its id — and it must be a drop: the owner's own album
    // uploads share the session store, and one finished through here would be deposited rather
    // than finalized.
    let Some(record) =
        record.filter(|record| record.upload_user_id == link.owner_id && record.is_guest_drop())
    else {
        return Err(DropChunkRejection::NotFound);
    };
    if !record.status.is_active() || record.status == UploadSessionStatus::WaitingForProcessing {
        return Err(DropChunkRejection::refused("this session is not active"));
    }

    let Some(offset) = headers.offset.as_deref().and_then(parse_offset) else {
        return Err(DropChunkRejection::malformed(
            "X-Capsule-Offset is required",
        ));
    };
    let Some(checksum) = headers.checksum.as_deref().and_then(parse_checksum) else {
        return Err(DropChunkRejection::malformed(
            "X-Capsule-Checksum is required",
        ));
    };

    let bytes = body.bytes();
    if bytes.is_empty() {
        return Err(DropChunkRejection::malformed("a chunk cannot be empty"));
    }
    if !chunk::within_chunk_ceiling(bytes.len() as u64) {
        return Err(DropChunkRejection::malformed(
            "the chunk is past the ceiling",
        ));
    }
    let (received_hash, body) = crate::hashing::digest(body).await;
    if received_hash.to_hex() != checksum {
        return Err(DropChunkRejection::refused("the chunk is not its checksum"));
    }

    // The append is a task of its own, awaited here for the answer: a guest who disconnects
    // drops this future, and the append may not stop with it — a drop whose last chunk was
    // recorded and never deposited is a full session nobody finishes (#818). The deposit the
    // append starts is detached and never awaited, so the completing chunk's answer does not
    // depend on how long the deposit's re-hash takes; one stopped after its commit would be bytes
    // with no inbox row, which is why it outlives the request either way.
    let declared_size = record.total_size;
    let landed = tokio::spawn(
        append_and_deposit(drops.clone(), record, offset, body)
            .instrument(tracing::Span::current()),
    )
    .await
    .map_err(|join| {
        // A panic inside the append or the deposit. A claim it held is left for the next boot's
        // recovery; a full session it left unclaimed is deposited by the guest's replay — so the
        // guest is told to wait and resend, as the album route tells its client.
        tracing::error!(error = %join, "the drop chunk task did not finish");
        DropChunkRejection::unavailable()
    })?
    .map_err(|error| {
        tracing::error!(%error, "a drop chunk could not be appended");
        DropChunkRejection::unavailable()
    })?;

    let committed = match landed {
        chunk::Accepted::Committed { committed, .. }
        | chunk::Accepted::Duplicate { committed, .. } => committed,
        chunk::Accepted::RangeConflict { committed, .. } => {
            return Err(DropChunkRejection::refused(&format!(
                "that range overlaps one already sent; this session is at offset {}",
                committed.prefix()
            )));
        }
        chunk::Accepted::TooManyInFlight | chunk::Accepted::TooFragmented { .. } => {
            return Err(DropChunkRejection::refused(
                "send one chunk at a time, in order",
            ));
        }
        chunk::Accepted::NotAligned => {
            return Err(DropChunkRejection::refused("the chunk is not aligned"));
        }
        chunk::Accepted::SizeExceeded => {
            // As on the album path: the declaration is broken, so the session goes.
            deposit::refused(&drops, id, error_codes::UPLOAD_SIZE_EXCEEDED).await;
            return Err(DropChunkRejection::refused(
                "the chunk would exceed the declared size",
            ));
        }
        chunk::Accepted::NotActive => {
            return Err(DropChunkRejection::refused("this session is not active"));
        }
        // The album path's answers, verbatim: a full disk is a wait, the server's own
        // inconsistency is not.
        chunk::Accepted::StorageFull => {
            tracing::warn!("a drop chunk met a full disk");
            return Err(DropChunkRejection::storage_full());
        }
        chunk::Accepted::StorageInconsistent => {
            tracing::error!("a drop's stage and its session disagree");
            return Err(DropChunkRejection::internal());
        }
        chunk::Accepted::StorageFailed => {
            deposit::refused(&drops, id, error_codes::UPLOAD_STORAGE_FAILED).await;
            return Err(DropChunkRejection::Internal {
                code: error_codes::UPLOAD_STORAGE_FAILED.into(),
            });
        }
        chunk::Accepted::SessionGone => return Err(DropChunkRejection::NotFound),
    };

    // A drop holding every byte has its deposit running — started by this chunk, or by the
    // request that raced it — and anything short of that is still uploading.
    let upload_status = if committed.is_full(declared_size) {
        UploadSessionStatus::WaitingForProcessing
    } else {
        UploadSessionStatus::Uploading
    };
    Ok(WithHeaders::new(
        NoContent,
        DropOffsetHeader {
            offset: committed.prefix(),
            upload_status: upload_status.as_str().to_owned(),
        },
    ))
}

/// What a guest's drop session is doing, as its status probe reports it.
///
/// The session's own state and nothing else: no drop id, no owner, no link totals. Every field
/// is one the guest already holds or is owed — the bytes they sent, the size they declared, and
/// the outcome of the deposit they started.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DropStatusResponse {
    /// Where the session is in its state machine: `pending`, `uploading`,
    /// `waiting_for_processing` while its deposit runs, then `completed` once the drop is in its
    /// owner's inbox, or `failed_processing` once the deposit refused it.
    pub status: String,
    /// Bytes durably accepted so far — the offset a resumed upload continues from.
    pub received_bytes: u64,
    /// The declared total.
    pub total_size: u64,
    /// For a `failed_processing` session, the `error.*` code the deposit failed with. Absent for
    /// every other state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// The one way the status probe answers.
#[derive(Reply)]
pub enum DropStatusReply {
    /// The session's state.
    #[reply(status = 200, description = "The drop session's state")]
    Status(DropStatusResponse),
}

/// Why a status probe was refused.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum DropStatusRejection {
    /// The link or the session is not here. One answer, as on the chunk path: a malformed id, an
    /// unknown, expired or revoked link, an unknown session, and another link owner's session
    /// are indistinguishable.
    #[error("not found")]
    #[problem(status = 404, title = "Not found")]
    NotFound,

    /// A store could not answer. The guest asks again later.
    #[error("the drop's status could not be read")]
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

impl DropStatusRejection {
    /// A store could not answer.
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::DROP_UNAVAILABLE.into(),
        }
    }
}

/// Report a drop session's state, and its deposit's outcome once it has one.
///
/// The completing chunk is answered `waiting_for_processing` before the deposit's re-hash runs,
/// so this is where a guest learns whether the drop was filed or refused: `completed`, or
/// `failed_processing` with the deposit's `error.*` code. A guest polls it with backoff.
///
/// Authorized exactly as a chunk is: the link's opaque id, live for chunks, plus a session that
/// is a drop under that link's owner. Read-only — it starts nothing, so polling it cannot change
/// what it reports — and it charges no limiter: it reveals nothing the holder of the two ids does
/// not already own, and a poll spending the per-source budget would refuse the guest's next drop.
#[kynos::get(
    "/d/{opaque_id}/{upload_id}",
    operation_id = "drop_status",
    tag = DropsTag
)]
pub async fn drop_status(
    Inject(drops): Inject<DropContext>,
    Path(path): Path<DropChunkPath>,
) -> Result<DropStatusReply, DropStatusRejection> {
    if !is_opaque_id(&path.opaque_id) {
        return Err(DropStatusRejection::NotFound);
    }
    let link = drops
        .drops()
        .resolve(&path.opaque_id)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the drop store could not resolve a link for a status probe");
            DropStatusRejection::unavailable()
        })?;
    // The chunk path's liveness, so the probe is never the one guest surface a revoked link
    // still answers on.
    let Some(link) = link.filter(|link| link.is_live_for_chunks_at(drops.clock().now())) else {
        return Err(DropStatusRejection::NotFound);
    };
    let id = UploadId::new(&path.upload_id);
    let record = drops.sessions().read(&id).await.map_err(|error| {
        tracing::error!(%error, "the upload session store could not answer a drop status probe");
        DropStatusRejection::unavailable()
    })?;
    // The chunk path's binding: a session under this link's owner, and a drop. Anything else —
    // another owner's session, the owner's own album upload — is the one `404`.
    let Some(record) =
        record.filter(|record| record.upload_user_id == link.owner_id && record.is_guest_drop())
    else {
        return Err(DropStatusRejection::NotFound);
    };
    let error_code = crate::routes::upload::failure_code_of(&record);
    tracing::debug!(
        upload = %record.upload_id,
        status = record.status.as_str(),
        error_code = error_code.as_deref(),
        "a guest read their drop's status"
    );
    Ok(DropStatusReply::Status(DropStatusResponse {
        status: record.status.as_str().to_owned(),
        received_bytes: record.committed.prefix(),
        total_size: record.total_size,
        error_code,
    }))
}

/// The owner's signed `create` over a drop already in their inbox.
///
/// The same shape a `POST /v1/upload` create carries, minus everything about transferring bytes:
/// the blob is already committed, so there is no size to negotiate and no session to open. What
/// remains is the manifest, which is the whole point — a drop becomes an asset only when the
/// **owner** signs for it.
#[derive(Schema, Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct AdoptRequest {
    /// The album to adopt into.
    pub album_id: String,
    /// The asset the drop becomes.
    pub asset_id: String,
    /// The blob's declared size — the inbox row's, restated and checked against it.
    pub size: u64,
    /// The ciphertext hash, which must name **this drop's** blob.
    pub hash: String,
    /// The declared content type.
    pub content_type: String,
    /// The crypto suite.
    pub crypto_suite_id: u16,
    /// The protocol version the manifest is written against.
    pub protocol_version: String,
    /// How the asset's key is carried. `derived` or `wrapped` (invariant 32).
    pub key_mode: String,
    /// The signed manifest envelope, verbatim.
    pub manifest_envelope: crate::upload::ManifestEnvelope,
}

/// Adopt a pending drop into an album.
///
/// Invariant 32. The manifest re-runs the create battery — a drop that skipped it would be the
/// one write on this server that entered an album unvalidated — and its `ciphertext_hash` must
/// name a blob in **the caller's own inbox**, which is what stops an adoption from minting an
/// asset over somebody else's bytes.
///
/// The row is **claimed, written, then settled**. Across two ports there is no transaction, and
/// the two failure directions are not equal: writing first and deleting after can duplicate a
/// photo, taking first and failing to write loses one. A claim leaves a crash visible in the
/// owner's own inbox instead, marked `adopting`.
#[kynos::post(
    "/v1/drops/{drop_id}/adopt",
    operation_id = "adopt_drop",
    tag = DropsTag
)]
pub async fn adopt_drop(
    Auth(credential): Auth<AccessToken>,
    Inject(drops): Inject<DropContext>,
    Inject(upload): Inject<crate::upload::UploadContext>,
    Inject(attestation): Inject<crate::attestation::AttestationContext>,
    Inject(moderation): Inject<ModerationContext>,
    Path(path): Path<DropPath>,
    Json(request): Json<AdoptRequest>,
) -> Result<Json<AdoptResponse>, AdoptRejection> {
    let owner = UserId::new(credential.user.as_str());
    moderation::require_active(&moderation, &owner, "adopt a drop").await?;

    // `key_mode`'s closed enum (invariant 32). Checked before the claim, so a malformed request
    // does not hold a row it is going to be refused for.
    if !matches!(request.key_mode.as_str(), "derived" | "wrapped") {
        return Err(AdoptRejection::refused(
            "key_mode must be derived or wrapped",
        ));
    }
    // The asset id is the signed manifest's `file_id` (design/web-upload.md: "`file_id` is the
    // asset id"), as `POST /v1/upload` takes it. `asset_id` restates it unsigned, so a
    // disagreement would reserve and record under an id the owner's signature does not cover.
    // Checked before the claim: it is a property of the request alone, like `key_mode`.
    if request.asset_id != request.manifest_envelope.file_id {
        tracing::info!(%owner, "an adoption was refused: asset_id is not the manifest's file_id");
        return Err(AdoptRejection::refused(
            "asset_id must be the manifest's file_id",
        ));
    }

    let claimed = drops
        .drops()
        .claim(&owner, &path.drop_id)
        .await
        .map_err(|error| {
            tracing::error!(%error, %owner, "the drop store could not claim");
            AdoptRejection::unavailable()
        })?;
    // Unknown, somebody else's, and already-claimed answer the same: the first two must not be
    // an oracle over guessed drop ids, and the third is a concurrent adoption whose loser has
    // nothing to do but stand down.
    let Some(entry) = claimed else {
        return Err(AdoptRejection::not_found());
    };

    match adopt_claimed(&drops, &upload, &attestation, &owner, &entry, &request).await {
        Ok(asset_id) => {
            drops
                .drops()
                .settle(&entry.drop_id)
                .await
                .map_err(|error| {
                    // The asset exists and the row does not go. Loud, because the owner will
                    // see a drop they have already adopted and needs it to be explicable.
                    tracing::error!(
                        %error,
                        drop_id = %entry.drop_id,
                        "an adopted drop's inbox row could not be removed"
                    );
                    AdoptRejection::unavailable()
                })?;
            tracing::info!(%owner, %asset_id, "a drop was adopted into an album");
            Ok(Json(AdoptResponse {
                asset_id: asset_id.to_string(),
            }))
        }
        Err(rejection) => {
            // The write was refused, so the drop goes back to the inbox rather than being lost.
            if let Err(error) = drops.drops().release(&entry.drop_id).await {
                tracing::error!(%error, "a refused adoption could not release its drop");
            }
            Err(rejection)
        }
    }
}

/// The write half of an adoption, for a row this caller holds.
async fn adopt_claimed(
    drops: &DropContext,
    upload: &crate::upload::UploadContext,
    attestation: &crate::attestation::AttestationContext,
    owner: &UserId,
    entry: &InboxEntry,
    request: &AdoptRequest,
) -> Result<crate::store::AssetId, AdoptRejection> {
    // The manifest must name **this** drop's blob. Without it an owner could adopt their own
    // inbox row while pointing the manifest at any address the store happens to hold.
    if request.hash != entry.address.as_str() {
        return Err(AdoptRejection::refused(
            "the manifest does not name this drop's blob",
        ));
    }
    if request.size != entry.size {
        return Err(AdoptRejection::refused(
            "the manifest does not declare this drop's size",
        ));
    }
    // Invariant 7's account half, as `POST /v1/upload` and `POST /v1/albums/{album_id}/ops`
    // enforce it: an adopted drop's author is the adopter (design/web-upload.md), so a manifest
    // naming another account is the caller attributing a write to somebody else. After the
    // claim, so a stranger's adoption still answers `404` rather than telling this apart.
    if request.manifest_envelope.created_by_user != owner.as_str() {
        tracing::info!(%owner, "an adoption was refused: created_by_user is not the caller");
        return Err(AdoptRejection::refused(
            "created_by_user is not the authenticated caller",
        ));
    }

    let owner_id = OwnerId::new(owner.as_str());
    let album = crate::store::AlbumId::new(&request.album_id);

    // Invariant 6, unchanged: adoption is a write into an album and needs the same capability
    // any other write does. And it stays a write into the link owner's **own** album: a drop is
    // deposited with one account, and promoting it into an album that account merely writes to
    // would file a guest's bytes under a third party.
    let crate::upload::AlbumWriteAccess::Writable {
        owner_id: filed_under,
        role,
        protocol_pin,
        ..
    } = upload
        .authority()
        .album_write_access(owner, &album)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the write authority could not answer for an adoption");
            AdoptRejection::unavailable()
        })?
    else {
        return Err(AdoptRejection::refused(
            "no write capability for that album",
        ));
    };
    if role != crate::upload::WriteRole::Owner || filed_under != owner_id {
        tracing::info!(%owner, %album, "an adoption was refused: the album is not the link owner's own");
        return Err(AdoptRejection::refused(
            "no write capability for that album",
        ));
    }

    // Invariant 7, unchanged.
    let device = crate::upload::envelope::created_by_device(&request.manifest_envelope)
        .map_err(|_| AdoptRejection::refused("the manifest names no usable device"))?;
    let Some(signer) = upload
        .authority()
        .device_in_force(owner, device)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the write authority could not answer for a device");
            AdoptRejection::unavailable()
        })?
    else {
        return Err(AdoptRejection::refused(
            "that device is not in your directory",
        ));
    };

    let declared = crate::upload::DeclaredBlob {
        size: request.size,
        hash: &request.hash,
        content_type: &request.content_type,
        crypto_suite_id: request.crypto_suite_id,
        protocol_version: &request.protocol_version,
        album_id: Some(request.album_id.as_str()),
        blob_role: crate::store::BlobRole::Original,
    };
    crate::upload::envelope::check_create(
        &declared,
        &request.manifest_envelope,
        &crate::upload::envelope::GateContext {
            policy: upload.policy(),
            album_pin: &protocol_pin,
            signer,
            server_clock: drops.clock().now(),
        },
    )
    .map_err(|reject| AdoptRejection::refused(&format!("the manifest is refused: {reject:?}")))?;

    let asset_id = crate::store::AssetId::new(&request.asset_id);
    // What the index transaction decides again (invariant 15).
    let authority = crate::index::authority::WritePrecondition {
        uploader: owner.clone(),
        device,
        album,
        owner: owner_id.clone(),
        protocol_pin,
        owners_delete: false,
    };

    // The receipt is keyed by the drop id, which names no asset, so the binding is checked
    // here: a drop whose adoption already committed (its answer lost) has its receipt under
    // that asset, and a retry naming another asset would index the blob a second time while
    // the log's per-upload idempotency handed back the first asset's receipt — leaving the new
    // asset indexed with none (invariant 33). Refused before anything is reserved, naming the
    // asset the drop was adopted as so the retry can name it. The claim held above makes this
    // read race-free: no other adoption of this drop can commit until it is released.
    if let Some(committed) = adopted_as(attestation, entry).await?
        && committed != request.asset_id
    {
        tracing::info!(
            %owner,
            drop_id = %entry.drop_id,
            %asset_id,
            committed_asset_id = %committed,
            "an adoption was refused: the drop was already adopted as another asset"
        );
        return Err(AdoptRejection::refused(&format!(
            "this drop was already adopted as asset {committed}"
        )));
    }

    let now = drops.clock().now();
    match upload
        .index()
        .reserve(crate::index::PendingAsset {
            asset_id: asset_id.clone(),
            owner_id: owner_id.clone(),
            album_id: authority.album.clone(),
            protocol_version: authority.protocol_pin.clone(),
            crypto_suite_id: request.crypto_suite_id,
            created_by: UserId::new(owner.as_str()),
            created_at: now,
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, "an adoption could not reserve its asset");
            AdoptRejection::unavailable()
        })? {
        // A new asset, or the owner's own pending row for the same album and pin.
        crate::index::Reservation::Created(_) | crate::index::Reservation::Joined(_) => {}
        // The id names a row filed under another owner, album or pin. Refused with the same
        // answer as a missing capability, as `POST /v1/upload` does: the id is client-chosen, so
        // a guess must buy the caller nothing — and the drop must not settle over it.
        crate::index::Reservation::Conflict => {
            tracing::info!(%owner, %asset_id, "an adoption was refused: the asset id is not this caller's");
            return Err(AdoptRejection::refused(
                "no write capability for that album",
            ));
        }
    }

    // The bytes are already committed — that is what makes adoption an in-place promotion
    // rather than a re-upload — so this records the blob the guest deposited against the asset
    // the owner just signed for, with its custody receipt in the same critical section
    // (invariant 33): an adoption is the second path by which a blob becomes indexed, and it
    // must not be the one that leaves an indexed blob without a receipt.
    let draft = adoption_receipt(entry, request, owner, &asset_id, now)?;

    // The owner ledger brackets the index write exactly as it does finalization's (#753): a
    // custody entry before it, whose failure refuses the adoption so no row exists without one,
    // and an indexed or refused entry after it. An adoption is the second path by which a blob
    // becomes indexed, so it must not be the one a rebuild from the blob root cannot see.
    attestation
        .append_to_ledger(&owner_id, custody_event(&draft), now)
        .await
        .map_err(|error| {
            tracing::error!(
                %error,
                drop_id = %entry.drop_id,
                %asset_id,
                "the owner ledger could not record an adoption's custody; nothing was indexed"
            );
            AdoptRejection::unavailable()
        })?;

    let crate::index::Receipted { outcome, receipt } = upload
        .index()
        .record_blob_with_receipt(
            &asset_id,
            crate::index::BlobRecord {
                role: crate::store::BlobRole::Original,
                address: entry.address.clone(),
                size: entry.size,
                manifest_sha256: None,
                named: None,
                amk_version: None,
                finalized_at: now,
            },
            crate::index::Custody {
                draft: &draft,
                signer: attestation.signer(),
                authority: &authority,
            },
        )
        .await
        .map_err(|error| {
            tracing::error!(
                %error,
                drop_id = %entry.drop_id,
                %asset_id,
                "an adoption could not confirm its blob and receipt; the outcome is unknown \
                 (both committed together or neither did) and a retry of the same asset resolves it"
            );
            AdoptRejection::unavailable()
        })?;
    if let Some(receipt) = &receipt {
        tracing::info!(
            drop_id = %entry.drop_id,
            %asset_id,
            receipt_seq = receipt.core.receipt_seq,
            "custody receipt committed with the adoption"
        );
    }
    match outcome {
        // Recorded, or already held at this exact address: a retried adoption.
        crate::index::BlobOutcome::Recorded { row, minted } => {
            ledger_resolution(
                attestation,
                &owner_id,
                entry,
                &asset_id,
                indexed_event(&draft, minted.and(row.position()), receipt),
                now,
            )
            .await;
        }
        crate::index::BlobOutcome::AlreadyHeld(row) => {
            ledger_resolution(
                attestation,
                &owner_id,
                entry,
                &asset_id,
                indexed_event(&draft, row.position(), receipt),
                now,
            )
            .await;
        }
        // The asset already holds a different original. Re-pointing it would swap the bytes
        // under a signature that still verifies against the old ones, so it is refused and the
        // drop goes back to the inbox.
        crate::index::BlobOutcome::Conflict | crate::index::BlobOutcome::NotNamed(_) => {
            tracing::info!(%owner, %asset_id, "an adoption was refused: the asset already holds a different original");
            let reason = "the asset already holds, or names, a different original";
            let refused = crate::ledger::LedgerEvent::Refused {
                upload_id: draft.upload_id.as_str().to_owned(),
                asset_id: asset_id.as_str().to_owned(),
                reason: reason.to_owned(),
            };
            ledger_resolution(attestation, &owner_id, entry, &asset_id, refused, now).await;
            return Err(AdoptRejection::refused(reason));
        }
        crate::index::BlobOutcome::Unauthorized(fault) => {
            tracing::info!(%owner, %asset_id, ?fault, "an adoption was refused inside its index transaction");
            let reason = "the write's authority no longer holds";
            let refused = crate::ledger::LedgerEvent::Refused {
                upload_id: draft.upload_id.as_str().to_owned(),
                asset_id: asset_id.as_str().to_owned(),
                reason: reason.to_owned(),
            };
            ledger_resolution(attestation, &owner_id, entry, &asset_id, refused, now).await;
            return Err(AdoptRejection::refused(reason));
        }
        // The row reserved a moment ago is gone: the server's own inconsistency. An epoch
        // refusal is unreachable — an adoption records an original, which carries no epoch — so
        // it is the same inconsistency rather than a refusal to put to the caller.
        crate::index::BlobOutcome::NotFound | crate::index::BlobOutcome::AmkRegressed { .. } => {
            tracing::error!(%owner, %asset_id, "an adoption found no asset row for the reservation it made, or an epoch on a blob that carries none");
            return Err(AdoptRejection::unavailable());
        }
    }

    Ok(asset_id)
}

/// The owner-ledger custody entry for an adoption: the facts its receipt will sign.
fn custody_event(draft: &crate::attestation::ReceiptDraft) -> crate::ledger::LedgerEvent {
    crate::ledger::LedgerEvent::Custody {
        upload_id: draft.upload_id.as_str().to_owned(),
        asset_id: draft.asset_id.as_str().to_owned(),
        blob_role: draft.blob_role.clone(),
        content_hash: draft.ciphertext_hash,
        size: draft.size,
        manifest_sha256: draft.envelope_hash,
        upload_user_id: draft.uploaded_by_user.clone(),
        uploader_device: draft.uploaded_by_device.clone(),
        received_at: draft.received_at.clone(),
        reannounced: false,
    }
}

/// The owner-ledger entry resolving an adoption's custody entry with what the index committed.
fn indexed_event(
    draft: &crate::attestation::ReceiptDraft,
    position: Option<crate::index::FeedPosition>,
    receipt: Option<capsule_core::crypto::receipts::CustodyReceipt>,
) -> crate::ledger::LedgerEvent {
    crate::ledger::LedgerEvent::Indexed {
        upload_id: draft.upload_id.as_str().to_owned(),
        asset_id: draft.asset_id.as_str().to_owned(),
        sync_seq: position.map(|position| position.owner),
        album_seq: position.map(|position| position.album),
        receipt: receipt.map(Box::new),
    }
}

/// Append the entry that resolves an adoption's custody entry: `indexed` or `refused`.
///
/// Best-effort, as finalization's are: the index has already answered. A lost `indexed` entry
/// is a sequence a rebuild cannot prove; a lost `refused` one is replayed and refused again by
/// the same checks.
async fn ledger_resolution(
    attestation: &crate::attestation::AttestationContext,
    owner: &OwnerId,
    entry: &InboxEntry,
    asset_id: &crate::store::AssetId,
    event: crate::ledger::LedgerEvent,
    now: jiff::Timestamp,
) {
    let kind = event.kind();
    if let Err(error) = attestation.append_to_ledger(owner, event, now).await {
        tracing::error!(
            %error,
            drop_id = %entry.drop_id,
            %asset_id,
            kind,
            "the owner ledger could not resolve an adoption's custody entry; \
             a rebuild will replay it"
        );
    }
}

/// The asset `entry` was already adopted as, read from the custody receipt filed under its
/// drop id, or `None` when no adoption of it has committed.
async fn adopted_as(
    attestation: &crate::attestation::AttestationContext,
    entry: &InboxEntry,
) -> Result<Option<String>, AdoptRejection> {
    let receipt = attestation
        .receipts()
        .filed_for_upload(&UploadId::new(&entry.drop_id))
        .await
        .map_err(|error| {
            tracing::error!(
                %error,
                drop_id = %entry.drop_id,
                "the receipt log could not answer for an adopted drop"
            );
            AdoptRejection::unavailable()
        })?;
    Ok(receipt.map(|receipt| receipt.asset_id.as_str().to_owned()))
}

/// The custody receipt an adoption commits with its index rows.
///
/// The facts are the server's, as finalization's are: the address and size the drop's own
/// commit established (the request restates them and was checked against them), and the
/// adopting owner as the uploader, since an adopted drop's author is the adopter
/// (design/web-upload.md).
///
/// `upload_id` is the **drop id**. A deposit has no session of the owner's — the guest's
/// session id was never shown to them — while the drop id is the identifier the owner adopted
/// by, and it is stable across a retried adoption, which is what keeps the log's per-upload
/// idempotency returning the one receipt rather than minting a second. The owner reads it back
/// through `GET /v1/assets/{asset_id}/receipts`.
fn adoption_receipt(
    entry: &InboxEntry,
    request: &AdoptRequest,
    owner: &UserId,
    asset_id: &crate::store::AssetId,
    now: jiff::Timestamp,
) -> Result<crate::attestation::ReceiptDraft, AdoptRejection> {
    let ciphertext_hash = capsule_core::crypto::hash::Hash32::from_hex(entry.address.as_str())
        .map_err(|_| {
            // Unreachable while a content address is a digest: the drop's commit parsed it as
            // one. Guarded because an index write must not go ahead without its receipt.
            tracing::error!(drop_id = %entry.drop_id, "a drop's address is not a digest");
            AdoptRejection::unavailable()
        })?;
    Ok(crate::attestation::ReceiptDraft {
        owner_id: OwnerId::new(owner.as_str()),
        crypto_suite_id: request.crypto_suite_id,
        protocol_version: request.protocol_version.clone(),
        upload_id: UploadId::new(&entry.drop_id),
        asset_id: asset_id.clone(),
        blob_role: crate::store::BlobRole::Original.as_str().to_owned(),
        ciphertext_hash,
        size: entry.size,
        envelope_hash: None,
        uploaded_by_user: owner.as_str().to_owned(),
        uploaded_by_device: None,
        received_at: now.to_string(),
    })
}

/// The caller's pending drops.
#[kynos::get("/v1/drops", operation_id = "list_inbox", tag = DropsTag)]
pub async fn list_inbox(
    Auth(credential): Auth<AccessToken>,
    Inject(drops): Inject<DropContext>,
) -> Result<Json<InboxResponse>, InboxReadRejection> {
    let owner = UserId::new(credential.user.as_str());
    let entries = drops.drops().inbox(&owner).await.map_err(|error| {
        tracing::error!(%error, %owner, "the drop store could not read an inbox");
        InboxReadRejection::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::DROP_UNAVAILABLE.into(),
        }
    })?;

    Ok(Json(InboxResponse {
        drops: entries.into_iter().map(describe).collect(),
    }))
}

/// Fetch a pending drop's ciphertext, ranged, to review it.
///
/// `GET /v1/blob/{hash}` answers `404` for these bytes: a drop is no asset, and nothing in the
/// library's index names it. This serves them to the account whose inbox holds the drop and to
/// nobody else.
#[kynos::get("/v1/drops/{drop_id}/content", operation_id = "get_drop_content", tag = DropsTag)]
pub async fn get_drop_content(
    Auth(credential): Auth<AccessToken>,
    Inject(drops): Inject<DropContext>,
    Path(path): Path<DropPath>,
    conditions: Conditions,
) -> Result<Delivery<OctetStream>, DropContentRejection> {
    let owner = UserId::new(credential.user.as_str());
    let entries = drops.drops().inbox(&owner).await.map_err(|error| {
        tracing::error!(%error, %owner, "the drop store could not read an inbox");
        DropContentRejection::unavailable()
    })?;
    let entry = entries
        .into_iter()
        .find(|entry| entry.drop_id == path.drop_id)
        .ok_or_else(|| {
            tracing::debug!(%owner, "a drop asked for is not in the caller's inbox");
            DropContentRejection::NotFound {
                code: error_codes::DROP_NOT_FOUND.into(),
            }
        })?;
    let etag = ETag::strong(entry.address.as_str());
    let source = BlobSource::new(drops.upload().blob_handle(), entry.address, entry.size);
    tracing::debug!(%owner, drop_id = %entry.drop_id, size = entry.size, "serving a pending drop");
    Served::<_, OctetStream>::new(source)
        .etag(etag)
        .cache_control("private, no-store")
        .deliver(&conditions)
        .await
        .map_err(|error| {
            tracing::error!(%error, %owner, "a pending drop's bytes could not be read");
            DropContentRejection::unavailable()
        })
}

/// Discard a pending drop.
///
/// The bytes become unreferenced and the collector reclaims them; the link's cap is **not**
/// refunded, because the drop did happen — a guest deposited a file and the owner chose not to
/// keep it, which is not the same as a link slot never having been used.
#[kynos::delete("/v1/drops/{drop_id}", operation_id = "discard_drop", tag = DropsTag)]
pub async fn discard_drop(
    Auth(credential): Auth<AccessToken>,
    Inject(drops): Inject<DropContext>,
    Path(path): Path<DropPath>,
) -> Result<NoContent, DiscardRejection> {
    let owner = UserId::new(credential.user.as_str());
    let discarded = drops
        .drops()
        .discard(&owner, &path.drop_id)
        .await
        .map_err(|error| {
            tracing::error!(%error, %owner, "the drop store could not discard");
            DiscardRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::DROP_UNAVAILABLE.into(),
            }
        })?;

    if !discarded {
        return Err(DiscardRejection::NotFound {
            code: error_codes::DROP_NOT_FOUND.into(),
        });
    }
    Ok(NoContent)
}

/// Append one chunk to a drop and, when the session then holds every byte and nobody has
/// claimed its deposit, start the deposit detached ([`start_deposit`]) without waiting for it.
///
/// Run as its own task by [`append_drop_chunk`], so it reaches its end whether or not the
/// guest's request does. Depositing on a replay is what finishes a drop whose completing
/// request was lost before it claimed the deposit: the guest's resend is one request left,
/// and [`deposit::deposit`]'s claim makes a resend that races the original stand down.
async fn append_and_deposit(
    drops: DropContext,
    record: UploadSessionRecord,
    offset: u64,
    body: ChunkBody,
) -> Result<chunk::Accepted, crate::store::StoreError> {
    let accepted = chunk::write_range(
        drops.sessions(),
        drops.blobs(),
        drops.clock(),
        &record,
        offset,
        body.bytes(),
    )
    .await?;
    let finishes = matches!(
        accepted,
        chunk::Accepted::Committed { complete: true, .. }
            | chunk::Accepted::Duplicate {
                unfinished: true,
                ..
            }
    );
    if finishes {
        // Detached: the handle is dropped, and the deposit runs to its end regardless.
        drop(start_deposit(drops.clone(), record.upload_id.clone()));
    }
    Ok(accepted)
}

/// Run `upload`'s deposit as a task of its own, detached from the request that started it.
///
/// The deposit's claim is the first thing it does, so two of these racing deposit once. Its
/// outcome is logged here, because no request is waiting to hear it: a failure leaves the
/// session `FailedProcessing` with its stage dropped, which the drop's status probe reports.
fn start_deposit(
    drops: DropContext,
    upload: UploadId,
) -> tokio::task::JoinHandle<Result<deposit::Outcome, deposit::DepositFailure>> {
    tracing::info!(%upload, "starting a finished drop's deposit, detached from its request");
    tokio::spawn(
        async move {
            let started = std::time::Instant::now();
            let outcome = deposit::deposit(&drops, &upload).await;
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            match &outcome {
                Ok(outcome) => {
                    tracing::info!(%upload, ?outcome, elapsed_ms, "a detached drop deposit ended");
                }
                Err(failure) => {
                    tracing::error!(%upload, %failure, elapsed_ms, "a finished drop could not be deposited");
                }
            }
            outcome
        }
        .instrument(tracing::Span::current()),
    )
}

/// Reserve a drop's declared size against its link owner's quota, or say why it is refused.
async fn charge_owner(
    quota: &crate::quota::QuotaContext,
    owner: &UserId,
    address: &ContentAddress,
    size: u64,
) -> Result<crate::quota::UploadCharge, DropRejection> {
    match crate::quota::reserve_upload(quota, owner, address, size).await {
        Ok(
            charge @ (crate::quota::UploadCharge::Admitted
            | crate::quota::UploadCharge::AlreadyAttributed),
        ) => Ok(charge),
        Ok(crate::quota::UploadCharge::Refused) => {
            tracing::info!(%owner, size, "a drop was refused: it would pass the link owner's quota");
            Err(DropRejection::QuotaExceeded {
                code: error_codes::QUOTA_EXCEEDED.into(),
            })
        }
        Ok(crate::quota::UploadCharge::Suspended) => {
            tracing::info!(%owner, "a drop was refused: the link owner's quota is suspended");
            Err(DropRejection::QuotaSuspended {
                code: error_codes::QUOTA_SUSPENDED.into(),
            })
        }
        Err(error) => {
            tracing::error!(%error, %owner, "the quota ledger could not answer for a drop");
            Err(DropRejection::unavailable())
        }
    }
}

/// Undo a create that failed after its caps and its owner's quota were reserved: the session and
/// its stage go, the link gets its caps back and the owner their quota. Each step is logged
/// rather than failed; what one leaves is the sweeps' to reclaim.
async fn undo_create(drops: &DropContext, opaque_id: &str, record: &UploadSessionRecord) {
    let upload = &record.upload_id;
    if let Err(error) = drops.sessions().discard(upload).await {
        tracing::error!(%error, %upload, "a drop that was not opened could not be discarded");
    }
    if let Err(error) = drops.blobs().abandon(upload).await {
        tracing::error!(%error, %upload, "the stage of a drop that was not opened was not dropped");
    }
    refund(drops, opaque_id, record.total_size).await;
    crate::upload::reservation::release_logged(drops.upload(), record).await;
}

/// Put a reservation back, logging rather than failing: the caller is already refusing.
async fn refund(drops: &DropContext, opaque_id: &str, size: u64) {
    if let Err(error) = drops.drops().refund(opaque_id, size).await {
        tracing::error!(%error, "a drop reservation could not be refunded");
    }
}

/// The wire projection of one inbox entry.
fn describe(entry: InboxEntry) -> InboxEntryResponse {
    InboxEntryResponse {
        drop_id: entry.drop_id,
        opaque_id: entry.opaque_id,
        ciphertext_hash: entry.address.as_str().to_owned(),
        size: entry.size,
        content_type: entry.declared.content_type,
        plaintext_size: entry.declared.plaintext_size,
        chunk_size: entry.declared.chunk_size,
        nonce_prefix: BASE64.encode(entry.declared.nonce_prefix),
        kem_ct: BASE64.encode(&entry.declared.kem_ct),
        received_at: entry.received_at.to_string(),
        adopting: entry.adopting,
    }
}

/// A link as its owner sees it. The verifier stays behind: nobody the server answers needs it.
fn describe_link(link: UploadLinkRecord, now: jiff::Timestamp) -> UploadLinkResponse {
    UploadLinkResponse {
        opaque_id: link.opaque_id,
        crypto_suite_id: link.crypto_suite_id,
        created_at: link.created_at.to_string(),
        expires_in: link
            .caps
            .expires_at
            .map(|at| crate::store::seconds_until(at, now)),
        revoked_at: link.revoked_at.map(|at| at.to_string()),
        max_total_bytes: link.caps.max_total_bytes,
        max_file_count: link.caps.max_file_count,
        max_file_size: link.caps.max_file_size,
        single_use: link.caps.single_use,
        has_passphrase: link.passphrase_verifier.is_some(),
        used_bytes: link.used_bytes,
        used_files: link.used_files,
        sealed_drop_key: link.sealed_drop_key.map(|key| BASE64.encode(key)),
    }
}

/// The refusal for an opaque id that is already held.
///
/// A `400` under the existing malformed code rather than a new `409`: a client's CSPRNG never
/// repeats 128 bits, so this answers only a replayed or hostile request, and it is the same
/// answer whoever holds the id.
const OPAQUE_ID_HELD: &str = "opaque_id is already in use";

impl LinkRejection {
    /// The body cannot be a link.
    fn malformed(detail: &str) -> Self {
        Self::Malformed {
            detail: detail.to_owned(),
            code: error_codes::DROP_MALFORMED.into(),
        }
    }

    /// A store could not answer.
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::DROP_UNAVAILABLE.into(),
        }
    }
}

impl DropRejection {
    /// The declaration is not a usable drop.
    fn malformed(detail: &str) -> Self {
        Self::Malformed {
            detail: detail.to_owned(),
            code: error_codes::DROP_MALFORMED.into(),
        }
    }

    /// A store could not answer.
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::DROP_UNAVAILABLE.into(),
        }
    }

    /// The blob store will not take a drop's bytes: a full disk is a wait, anything else an
    /// outage.
    fn from_blob_store(error: &crate::blob::BlobError) -> Self {
        match error {
            crate::blob::BlobError::StorageFull { .. } => Self::StorageFull {
                code: error_codes::DROP_STORAGE_FULL.into(),
                retry_after: RetryAfterHeader::wait(STORAGE_FULL_RETRY).retry_after,
                retry: RetryAfterHeader::wait(STORAGE_FULL_RETRY),
            },
            _ => Self::unavailable(),
        }
    }
}

impl AdoptRejection {
    /// The adoption was refused on its merits.
    fn refused(detail: &str) -> Self {
        Self::Refused {
            detail: detail.to_owned(),
            code: error_codes::DROP_ADOPTION_REFUSED.into(),
        }
    }

    /// No such drop in the caller's inbox.
    fn not_found() -> Self {
        Self::NotFound {
            code: error_codes::DROP_NOT_FOUND.into(),
        }
    }

    /// A store could not answer.
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::DROP_UNAVAILABLE.into(),
        }
    }
}

#[cfg(test)]
mod tests;
