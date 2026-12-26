//! The master-key escrow surface.
//!
//! Three operations on one record per account, the wrapped master key with the sealed identity it
//! opens: store it, fetch it back, and ask how it stands. There is no delete — see below.
//!
//! Another pair holds the account's **album keys** (#741): `PUT /v1/auth/escrow/albums/{album_id}`
//! stores one album's whole key state, sealed by the client under the master key, in a slot of
//! that album's own, and `GET /v1/auth/escrow/albums` lists every one the account holds, each
//! blob standard-base64 in a JSON listing. The listing is never a `404`: an account with no
//! albums escrowed is an empty list, which is what a recovery of an account that never created
//! an album has to read.
//!
//! # A session does not suffice to store
//!
//! Every store is signed by the account's keys and names the generation after the stored one
//! ([`crate::escrow::authority`]). A new recovery secret that only the identity key signs waits
//! seven days, during which the status says so to every device and the current recovery key can
//! override it.
//!
//! [`crate::escrow`] owns the port, the single-active-escrow rule and the reason replacement is
//! one store operation. This module is the wire shape and its refusals.
//!
//! # Scoped to the caller, with no path parameter
//!
//! Unlike the device directory, an escrow is **not** public: the directory carries public keys
//! and exists to be read by strangers, while an escrow is a wrapped master key and the only
//! account entitled to it is its own. So there is no `{user_id}` segment to get wrong — the
//! account comes from the credential, which makes "fetching somebody else's escrow" not a
//! forbidden request but an unrepresentable one.
//!
//! # There is no delete, deliberately
//!
//! design/backup-recovery.md gives escrow three verbs — store, fetch, replace — and replace is
//! `PUT` over the same path. A standalone delete would be a way to remove an account's last
//! recovery path in one authenticated request, which is exactly the capability a stolen session
//! token should not have; rotation replaces, and account deletion takes the escrow with it.
//!
//! # The status audit
//!
//! | Status | Verdict |
//! | --- | --- |
//! | store `200` | the escrow is held; the body says whether it displaced one, or in how many seconds it will |
//! | store `403 error.auth.credential_stale` | the root slot alone: nobody has presented a credential on this session recently. Checked before the body, so a client can ask with an empty one. The album slots are not gated, because every push writes them |
//! | store `400 error.escrow.malformed` | empty, past the coarse ceiling, or not a signed record |
//! | store `403 error.escrow.proof_invalid` | the account's keys did not sign it, or the account has published no directory to know them by, or nothing is stored and the directory names another recovery key than the escrow's |
//! | store `409 error.escrow.generation_conflict` | another device stored first; the body carries the generation in force |
//! | store `415` | the body is not `application/octet-stream`; [`crate::body`] replaces the framework's uncoded rejection |
//! | fetch `404 error.escrow.not_stored` | this account has escrowed nothing |
//! | status `404 error.escrow.not_stored` | the same |
//! | album keys store `400 error.album.invalid_id` | the path's album id is not a canonical UUID |
//! | album keys store `400 error.escrow.malformed` | empty, or past the album keys' own ceiling |
//! | album keys store `409 error.escrow.album_keys_full` | the account's album key escrows are at their slot or byte bound |
//! | album keys list `200` | every album escrowed, possibly none |
//! | `401` / `403` | the framework's, through `Auth` |
//! | `503 error.escrow.unavailable` | the store could not answer |
//!
//! Storing over an existing escrow is the *documented* operation, so the `409` is not about that:
//! it says that the record the client built on is no longer the one in force.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use capsule_core::crypto::escrow_write::{AlbumEscrow, RootAuthority, RootEscrow};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::{DeviceDirectory, HybridVerifyingKey};
use capsule_i18n::error_codes;
use jiff::Timestamp;
use kynos::extract::body::binary::Binary;
use kynos::http::media::MediaType;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::activity::{ActivityContext, ActivityKind};
use crate::album::is_canonical_album_id;
use crate::auth::{AccessToken, AuthenticatedSession};
use crate::body::{CodedMedia, OpaqueBody};
use crate::counter::{CounterContext, CounterKey, budgets};
use crate::directory::DeviceDirectoryContext;
use crate::escrow::authority::{RootReject, judge_root};
use crate::escrow::{
    AlbumKeyRecord, AlbumKeysStored, EscrowContext, MalformedEscrow, Replaced, RootRecord,
    RootStored, admissible, admissible_album_keys,
};
use crate::problem::RetryAfterHeader;
use crate::store::{AlbumId, StoreError, UserId};

/// The recovery surface: the one blob a server holds that can reconstruct a library.
#[derive(Tag)]
#[tag(
    name = "escrow",
    description = "Storing and fetching the wrapped account master key. Opaque to the server."
)]
pub struct EscrowTag;

/// `application/octet-stream` — the escrow is ciphertext and has no schema the server knows.
///
/// Deliberately *not* a vendor type like the directory's `application/cbor`: that document has a
/// shape a generated client decodes, and this one does not. Claiming a structured media type
/// for bytes the server cannot parse would be a promise nobody can keep.
#[derive(Clone, Copy, Debug)]
pub struct OctetStream;

impl MediaType for OctetStream {
    const MEDIA_TYPE: &'static str = "application/octet-stream";
}

impl CodedMedia for OctetStream {
    const UNSUPPORTED_MEDIA_TYPE: &'static str = error_codes::ESCROW_MALFORMED;
    const UNREADABLE: &'static str = error_codes::ESCROW_MALFORMED;
}

/// The wrapped master key, as it arrives.
pub type EscrowBody = OpaqueBody<OctetStream>;

/// What storing an escrow did.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct StoreEscrowResponse {
    /// When the server accepted it, RFC 3339.
    ///
    /// Echoed so a client can tell whether a cached copy is current — the stale-cache rule,
    /// which exists because a rotation from another device would otherwise manufacture false
    /// verification failures on this one.
    pub stored_at: String,
    /// Whether this displaced an earlier escrow.
    ///
    /// A rotation and a first escrow are different events for a client: one completes account
    /// setup, and the other means the previous recovery secret has stopped working.
    pub replaced: bool,
    /// The generation of the record stored. The next store names the one after it.
    pub generation: u64,
    /// In how many seconds it takes effect, when it does not at once: the account has a recovery
    /// key, and it did not sign this change. Until then the earlier record stays in force.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_in: Option<u64>,
}

/// Why an escrow was not stored.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum StoreEscrowRejection {
    /// The session's credential was presented too long ago.
    ///
    /// These two slots are the account's whole recovery path, so a stolen token alone must not
    /// overwrite them.
    #[error("sign in again to change this account's recovery backup")]
    #[problem(status = 403, title = "Credential too old")]
    CredentialStale {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// The body cannot be an escrow at any version.
    #[error("{detail}")]
    #[problem(status = 400, title = "Malformed escrow")]
    Malformed {
        /// What was wrong, in English.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The account's keys did not sign this store.
    #[error("this change to the recovery backup is not signed by the account's keys")]
    #[problem(status = 403, title = "Escrow not signed")]
    ProofInvalid {
        /// The stable client-dispatch key.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The slot moved on since the client read it.
    #[error("the recovery backup is at generation {stored}; build on that one")]
    #[problem(status = 409, title = "Escrow generation conflict")]
    GenerationConflict {
        /// The generation in force.
        #[problem(extension)]
        stored: u64,
        /// The stable client-dispatch key.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The store could not answer.
    #[error("the escrow could not be stored")]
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

/// Why an escrow was not returned.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum FetchEscrowRejection {
    /// Too many fetches of this account's recovery material. Wait until `retry_after`.
    #[error("the recovery backup was fetched too often; try again later")]
    #[problem(status = 429, title = "Too many attempts")]
    RateLimited {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// How long to wait before retrying, in seconds. An upper bound: one limiter window.
        #[problem(extension)]
        retry_after: u64,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },

    /// This account has escrowed nothing.
    #[error("no escrow has been stored for this account")]
    #[problem(status = 404, title = "Not found")]
    NotStored {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The store could not answer.
    #[error("the escrow could not be read")]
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

super::limited_on_accounts!(FetchEscrowRejection);

/// Store the caller's wrapped master key, replacing whatever they had.
///
/// `PUT`, because there is exactly one escrow per account and this is its address. Storing over
/// an existing escrow is the guided re-wrap, and it deletes the old blob in the same operation —
/// the lost recovery secret must stop working, which is the entire point of rotating.
#[kynos::put("/v1/auth/escrow", operation_id = "store_escrow", tag = EscrowTag)]
pub async fn store_escrow(
    Auth(credential): Auth<AccessToken>,
    Inject(escrow): Inject<EscrowContext>,
    Inject(directories): Inject<DeviceDirectoryContext>,
    Inject(activity): Inject<ActivityContext>,
    body: EscrowBody,
) -> Result<Json<StoreEscrowResponse>, StoreEscrowRejection> {
    require_fresh(&credential, &escrow)?;
    let user = UserId::new(credential.user.as_str());
    let blob = body.into_vec();
    admissible(&blob).map_err(|error| {
        tracing::info!(%user, %error, "an escrow was refused");
        StoreEscrowRejection::malformed(&error)
    })?;
    let signed = RootEscrow::from_bytes(&blob).map_err(|error| {
        tracing::info!(%user, %error, "an escrow was refused: it is not a signed record");
        StoreEscrowRejection::Malformed {
            detail: "the body is not a signed escrow".to_owned(),
            code: error_codes::ESCROW_MALFORMED.into(),
        }
    })?;

    // Truncated to the microsecond before it is stored, so the instant this response echoes is
    // the instant every adapter keeps: the durable one holds microseconds, and a `stored_at`
    // that disagreed with the held one would manufacture the false stale-cache verdict the
    // field exists to prevent.
    let now = crate::postgres::time::stored(escrow.clock().now());
    let unavailable = |error: StoreError| {
        tracing::error!(%error, %user, "the escrow store could not store");
        StoreEscrowRejection::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::ESCROW_UNAVAILABLE.into(),
        }
    };
    let slot = escrow
        .escrows()
        .fetch_root(&user, now)
        .await
        .map_err(unavailable)?;
    let published = directories
        .store()
        .fetch(&user)
        .await
        .map_err(unavailable)?;
    let identity = published
        .as_ref()
        .and_then(|published| HybridVerifyingKey::from_bytes(&published.identity_key).ok());
    let named = published
        .and_then(|published| {
            capsule_core::cbor::from_slice::<DeviceDirectory>(&published.document).ok()
        })
        .and_then(|directory| directory.core.recovery)
        .map(|recovery| recovery.anchor);
    let effective_at = user_uuid(&user)
        .ok_or(RootReject::Unproven)
        .and_then(|id| {
            judge_root(
                &signed,
                id,
                slot.as_ref(),
                identity.as_ref(),
                named.as_ref(),
                now,
            )
        })
        .map_err(|refused| {
            tracing::warn!(%user, %refused, "an escrow was refused");
            StoreEscrowRejection::refused(refused)
        })?;

    let generation = signed.generation();
    // The generation the judgement was made over is checked again inside the store, with the
    // write: a concurrent store moves it, and so does a waiting change that takes effect.
    let stored = escrow
        .escrows()
        .store_root(
            RootRecord {
                user_id: user.clone(),
                escrow: blob,
                generation,
                stored_at: now,
            },
            slot.as_ref().map(|slot| slot.current.generation),
            now,
            effective_at,
        )
        .await
        .map_err(unavailable)?;

    // A replacement is a credential change: the recovery secret the old wrap opened under stops
    // working. The event names no key material, only that it happened and which session did it.
    let (replaced, events): (bool, &[ActivityKind]) = match stored {
        RootStored::Conflict(at) => {
            return Err(StoreEscrowRejection::refused(RootReject::Conflict { at }));
        }
        RootStored::Locked => (false, &[ActivityKind::EscrowChangeStarted]),
        RootStored::Stored {
            replaced: Replaced::No,
            ..
        } => (false, &[]),
        RootStored::Stored {
            replaced: Replaced::Yes,
            cancelled: false,
        } => (true, &[ActivityKind::EscrowReplaced]),
        RootStored::Stored {
            replaced: Replaced::Yes,
            cancelled: true,
        } => (
            true,
            &[
                ActivityKind::EscrowChangeCancelled,
                ActivityKind::EscrowReplaced,
            ],
        ),
    };
    for event in events {
        activity
            .record(&user, *event, Some(&credential.session), None)
            .await;
    }

    Ok(Json(StoreEscrowResponse {
        stored_at: now.to_string(),
        replaced,
        generation,
        effective_in: effective_at.map(|at| seconds_until(at, now)),
    }))
}

/// Fetch the caller's wrapped master key, verbatim.
///
/// The bytes are what a client runs its KDF against, so they come back exactly as they went in.
/// The server never derives, unwraps or re-encodes: a re-encoded wrap is a wrap that no longer
/// opens, and the failure would look like a lost master key.
#[kynos::get("/v1/auth/escrow", operation_id = "fetch_escrow", tag = EscrowTag)]
pub async fn fetch_escrow(
    Auth(credential): Auth<AccessToken>,
    Inject(escrow): Inject<EscrowContext>,
    Inject(activity): Inject<ActivityContext>,
    Inject(counters): Inject<CounterContext>,
) -> Result<Binary<OctetStream>, FetchEscrowRejection> {
    let user = UserId::new(credential.user.as_str());
    counters
        .admit(
            &CounterKey::RecoveryFetch(user.clone()),
            budgets::RECOVERY_FETCH,
        )
        .await?;
    let held = escrow
        .escrows()
        .fetch_root(&user, escrow.clock().now())
        .await
        .map_err(|error| {
            tracing::error!(%error, %user, "the escrow store could not answer");
            FetchEscrowRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::ESCROW_UNAVAILABLE.into(),
            }
        })?
        .ok_or_else(|| {
            tracing::debug!(%user, "no escrow has been stored for this account");
            FetchEscrowRejection::NotStored {
                code: error_codes::ESCROW_NOT_STORED.into(),
            }
        })?;

    // The blob is what an attacker holding a session takes away to guess at offline, so the
    // owner is told it left. Recorded before it is served; a log that cannot record does not
    // refuse a recovery.
    activity
        .record(
            &user,
            ActivityKind::EscrowFetched,
            Some(&credential.session),
            None,
        )
        .await;
    tracing::debug!(%user, bytes = held.current.escrow.len(), "serving an escrow");
    Ok(Binary::new(held.current.escrow))
}

/// How the escrow in force, or the change that waits, was stored.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct EscrowRevision {
    /// Its generation; 0 for one stored before stores were signed.
    pub generation: u64,
    /// When the server accepted it, RFC 3339.
    pub stored_at: String,
    /// The hash of its two blobs, lowercase hex: what a device compares with the one it last saw.
    pub digest: String,
    /// The key that authorized it: `recovery`, `identity`, or `none` for an unsigned one.
    pub signed_by: String,
    /// The recovery key it names, as standard base64 of its canonical CBOR. A device puts this
    /// anchor in the account's directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
}

/// How an account's recovery backup stands.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct EscrowStatus {
    /// The one in force.
    pub current: EscrowRevision,
    /// A change that waits. Every device shows it, and the recovery secret in force stops it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<EscrowRevision>,
    /// In how many seconds the waiting change takes effect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_in: Option<u64>,
}

/// Why the status was not returned.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum EscrowStatusRejection {
    /// This account has escrowed nothing.
    #[error("no escrow has been stored for this account")]
    #[problem(status = 404, title = "Not found")]
    NotStored {
        /// The stable client-dispatch key.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The store could not answer.
    #[error("the escrow could not be read")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable client-dispatch key.
        #[problem(extension)]
        code: crate::problem::Code,
        /// When to try again.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

/// Say how the caller's recovery backup stands, without serving it.
///
/// It holds nothing to guess at, so it is neither budgeted nor logged: a device asks on every
/// sync, compares the digest with the one it last saw, and tells its owner of a change it did not
/// make and of one that waits.
#[kynos::get("/v1/auth/escrow/status", operation_id = "escrow_status", tag = EscrowTag)]
pub async fn escrow_status(
    Auth(credential): Auth<AccessToken>,
    Inject(escrow): Inject<EscrowContext>,
) -> Result<Json<EscrowStatus>, EscrowStatusRejection> {
    let user = UserId::new(credential.user.as_str());
    let now = escrow.clock().now();
    let slot = escrow
        .escrows()
        .fetch_root(&user, now)
        .await
        .map_err(|error| {
            tracing::error!(%error, %user, "the escrow store could not answer");
            EscrowStatusRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::ESCROW_UNAVAILABLE.into(),
            }
        })?
        .ok_or_else(|| EscrowStatusRejection::NotStored {
            code: error_codes::ESCROW_NOT_STORED.into(),
        })?;
    tracing::debug!(%user, generation = slot.current.generation, waiting = slot.pending.is_some(), "reporting an escrow's status");
    Ok(Json(EscrowStatus {
        current: revision(&slot.current),
        effective_in: slot
            .pending
            .as_ref()
            .map(|pending| seconds_until(pending.effective_at, now)),
        pending: slot
            .pending
            .as_ref()
            .map(|pending| revision(&pending.record)),
    }))
}

fn revision(record: &RootRecord) -> EscrowRevision {
    let escrow = RootEscrow::from_bytes(&record.escrow).ok();
    let write = escrow.as_ref().and_then(|escrow| escrow.write.as_ref());
    EscrowRevision {
        generation: record.generation,
        stored_at: record.stored_at.to_string(),
        digest: escrow
            .as_ref()
            .map_or_default(|escrow| Hash32(escrow.blobs.digest()).to_hex()),
        signed_by: match write.map(|write| write.authority) {
            Some(RootAuthority::Recovery) => "recovery",
            Some(RootAuthority::Identity) => "identity",
            None => "none",
        }
        .to_owned(),
        recovery: write.map(|write| {
            STANDARD.encode(
                capsule_core::cbor::to_canonical_vec(&write.recovery)
                    .expect("a recovery anchor serializes"),
            )
        }),
    }
}

/// The whole seconds from `now` to `at`, rounded up, so that a client that waits them out does not
/// come back early.
fn seconds_until(at: Timestamp, now: Timestamp) -> u64 {
    u64::try_from(at.duration_since(now).as_millis())
        .unwrap_or(0)
        .div_ceil(1_000)
}

fn user_uuid(user: &UserId) -> Option<Uuid> {
    Uuid::parse_str(user.as_str()).ok()
}

/// Refuse a session nobody has presented a credential on recently.
fn require_fresh(
    credential: &AuthenticatedSession,
    escrow: &EscrowContext,
) -> Result<(), StoreEscrowRejection> {
    if credential.is_fresh(escrow.clock().now()) {
        return Ok(());
    }
    tracing::info!(
        user = %credential.user,
        "a recovery write was refused: the session's credential is stale"
    );
    Err(StoreEscrowRejection::CredentialStale {
        code: error_codes::AUTH_CREDENTIAL_STALE.into(),
    })
}

impl StoreEscrowRejection {
    fn refused(refused: RootReject) -> Self {
        match refused {
            RootReject::Conflict { at } => Self::GenerationConflict {
                stored: at,
                code: error_codes::ESCROW_GENERATION_CONFLICT.into(),
            },
            RootReject::NotNamed | RootReject::Unproven => Self::ProofInvalid {
                code: error_codes::ESCROW_PROOF_INVALID.into(),
            },
        }
    }

    /// The body cannot be an escrow.
    fn malformed(error: &MalformedEscrow) -> Self {
        Self::Malformed {
            detail: error.to_string(),
            code: error_codes::ESCROW_MALFORMED.into(),
        }
    }
}

/// The album whose keys an album key escrow is.
#[derive(PathParams, Schema)]
pub struct AlbumKeysPath {
    /// The album's id, as a canonical lowercase hyphenated UUID.
    pub album_id: String,
}

/// What storing an album key escrow did.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct StoreAlbumKeysResponse {
    /// The album, echoed.
    pub album_id: String,
    /// When the server accepted it, RFC 3339.
    pub stored_at: String,
    /// Whether this displaced an earlier escrow of this album's keys — the album changed since
    /// (an epoch was rotated in), rather than this being its first.
    pub replaced: bool,
}

/// Why an album key escrow was not stored.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum StoreAlbumKeysRejection {
    /// The path names no album: its id is not a canonical lowercase hyphenated UUID.
    #[error("album_id must be a canonical lowercase hyphenated UUID")]
    #[problem(status = 400, title = "Malformed escrow")]
    InvalidAlbumId {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The body cannot be an album key escrow at any version.
    #[error("{detail}")]
    #[problem(status = 400, title = "Malformed escrow")]
    Malformed {
        /// What was wrong, in English.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The account's album key escrows are at their bound: storing this one would pass the slot
    /// count or the total bytes an account may hold. Nothing was written.
    #[error("this account's album key escrows are full")]
    #[problem(status = 409, title = "Album key escrows full")]
    Full {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// No device of the account signed this store.
    #[error("this album key escrow is not signed by a device of the account")]
    #[problem(status = 403, title = "Escrow not signed")]
    ProofInvalid {
        /// The stable client-dispatch key.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The slot moved on since the client read it.
    #[error("the album's keys are at generation {stored}; build on that one")]
    #[problem(status = 409, title = "Escrow generation conflict")]
    GenerationConflict {
        /// The generation in force.
        #[problem(extension)]
        stored: u64,
        /// The stable client-dispatch key.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The store could not answer.
    #[error("the album key escrow could not be stored")]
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

/// One album key escrow, as the listing carries it.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct EscrowedAlbumKeys {
    /// The album the keys are of.
    pub album_id: String,
    /// The sealed keys, standard base64 — exactly the bytes the client stored.
    pub blob: String,
    /// When the server accepted them, RFC 3339.
    pub stored_at: String,
}

/// Every album key escrow the caller holds.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AlbumKeysListing {
    /// One entry per escrowed album, in album id order. Empty when none is held: an account
    /// with no albums is a state, not a missing resource.
    pub albums: Vec<EscrowedAlbumKeys>,
}

/// Why the album key escrows were not listed.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum ListAlbumKeysRejection {
    /// The store could not answer.
    #[error("the album key escrows could not be read")]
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

/// Store the caller's key escrow for one album, replacing whatever that album's slot held.
///
/// The album's whole key state — every epoch's content key, its signing seeds and its
/// authority — sealed by the client under the account master key, so a device recovered from the
/// escrow can open the album (#741). Opaque here: one slot per album, replaced in one operation,
/// never versioned, and refused only empty, past its coarse ceiling, or past the account's bound
/// on escrowed albums (`409 error.escrow.album_keys_full`, [`crate::escrow::album_keys_fit`]):
/// slots are never deleted, so without a bound an account could grow them, and the listing
/// every push reads, without limit. The album id is the
/// slot's name and nothing more; the server does not check the album exists, because a client
/// escrows an album's keys **before** the album's first asset reaches the server.
#[kynos::put(
    "/v1/auth/escrow/albums/{album_id}",
    operation_id = "store_album_keys",
    tag = EscrowTag
)]
pub async fn store_album_keys(
    Auth(credential): Auth<AccessToken>,
    Inject(escrow): Inject<EscrowContext>,
    Inject(directories): Inject<DeviceDirectoryContext>,
    Path(path): Path<AlbumKeysPath>,
    body: EscrowBody,
) -> Result<Json<StoreAlbumKeysResponse>, StoreAlbumKeysRejection> {
    let user = UserId::new(credential.user.as_str());
    if !is_canonical_album_id(&path.album_id) {
        tracing::info!(%user, album = %path.album_id, "an album key escrow named no album");
        return Err(StoreAlbumKeysRejection::InvalidAlbumId {
            code: error_codes::ALBUM_INVALID_ID.into(),
        });
    }
    let album = AlbumId::new(&path.album_id);
    let blob = body.into_vec();
    admissible_album_keys(&blob).map_err(|error| {
        tracing::info!(%user, %album, %error, "an album key escrow was refused");
        StoreAlbumKeysRejection::Malformed {
            detail: error.to_string(),
            code: error_codes::ESCROW_MALFORMED.into(),
        }
    })?;

    let signed = AlbumEscrow::from_bytes(&blob).map_err(|error| {
        tracing::info!(%user, %album, %error, "an album key escrow was refused: it is not a signed record");
        StoreAlbumKeysRejection::Malformed {
            detail: "the body is not a signed album key escrow".to_owned(),
            code: error_codes::ESCROW_MALFORMED.into(),
        }
    })?;
    let unavailable = |error: StoreError| {
        tracing::error!(%error, %user, %album, "the escrow store could not store album keys");
        StoreAlbumKeysRejection::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::ESCROW_UNAVAILABLE.into(),
        }
    };
    let directory = directories
        .store()
        .fetch(&user)
        .await
        .map_err(unavailable)?
        .and_then(|published| {
            capsule_core::cbor::from_slice::<DeviceDirectory>(&published.document).ok()
        });
    let signed_by_a_device = Uuid::parse_str(album.as_str())
        .is_ok_and(|id| directory.is_some_and(|directory| signed.verify(id, &directory)));
    if !signed_by_a_device {
        tracing::warn!(%user, %album, device = %signed.device_id, "an album key escrow was refused: no device of the account signed it");
        return Err(StoreAlbumKeysRejection::ProofInvalid {
            code: error_codes::ESCROW_PROOF_INVALID.into(),
        });
    }

    // Truncated to the microsecond for the escrow's reason: the instant echoed is the instant
    // every adapter keeps.
    let stored_at = crate::postgres::time::stored(escrow.clock().now());
    let stored = escrow
        .escrows()
        .store_album_keys(AlbumKeyRecord {
            user_id: user.clone(),
            album_id: album.clone(),
            generation: signed.generation,
            blob,
            stored_at,
        })
        .await
        .map_err(unavailable)?;
    let replaced = match stored {
        AlbumKeysStored::Stored(replaced) => replaced,
        AlbumKeysStored::Full => {
            return Err(StoreAlbumKeysRejection::Full {
                code: error_codes::ESCROW_ALBUM_KEYS_FULL.into(),
            });
        }
        AlbumKeysStored::Conflict(stored) => {
            return Err(StoreAlbumKeysRejection::GenerationConflict {
                stored,
                code: error_codes::ESCROW_GENERATION_CONFLICT.into(),
            });
        }
    };

    Ok(Json(StoreAlbumKeysResponse {
        album_id: album.as_str().to_owned(),
        stored_at: stored_at.to_string(),
        replaced: replaced == Replaced::Yes,
    }))
}

/// List every album key escrow the caller holds, each blob verbatim.
///
/// What `capsule auth recover` reads to give a library created from the master key the
/// account's albums before anything creates one, and what a push compares its albums against
/// to re-escrow only the ones that changed. An account that has escrowed no album gets an
/// empty list, never a `404`.
#[kynos::get(
    "/v1/auth/escrow/albums",
    operation_id = "list_album_keys",
    tag = EscrowTag
)]
pub async fn list_album_keys(
    Auth(credential): Auth<AccessToken>,
    Inject(escrow): Inject<EscrowContext>,
) -> Result<Json<AlbumKeysListing>, ListAlbumKeysRejection> {
    let user = UserId::new(credential.user.as_str());
    let held = escrow
        .escrows()
        .list_album_keys(&user)
        .await
        .map_err(|error| {
            tracing::error!(%error, %user, "the escrow store could not list album keys");
            ListAlbumKeysRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::ESCROW_UNAVAILABLE.into(),
            }
        })?;
    tracing::debug!(%user, albums = held.len(), "serving the album key escrows");
    Ok(Json(AlbumKeysListing {
        albums: held
            .into_iter()
            .map(|record| EscrowedAlbumKeys {
                album_id: record.album_id.as_str().to_owned(),
                blob: STANDARD.encode(&record.blob),
                stored_at: record.stored_at.to_string(),
            })
            .collect(),
    }))
}
