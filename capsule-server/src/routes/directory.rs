//! Device-directory publish and fetch.
//!
//! A user publishes their master-signed [`DeviceDirectory`] as opaque canonical CBOR; the
//! account itself, and an account that shares an album with it, fetches the directory to pin it
//! and to verify the manifests that directory's devices signed. Nothing downstream works without
//! this: a sync consumer that cannot resolve a device key cannot verify anything it receives.
//!
//! [`crate::directory`] owns the port, the invariant-23 guard and the reason the guard lives in
//! the store rather than here. This module is the wire shape and its refusals.
//!
//! # Publishing is scoped by what was *signed*, not by the request
//!
//! A caller may publish only their own directory, and "their own" is decided by the `user_id`
//! inside the signed core rather than by a path parameter or the token alone. A document signed
//! for one account cannot be published under another's name even by the account that holds it.
//!
//! # Fetching is scoped to the accounts that need the keys
//!
//! A directory holds no secret, and it does list every device an account has and when each came
//! and went. So it is served to the account itself and to an account on an album the target is on
//! or once was, either of them possibly as its owner
//! ([`MembershipContext::shares_an_album`]). Those are the readers of something the target
//! signed. An owner lists an account on the album's roster before fetching its directory.
//!
//! Everyone else is answered as for an account that never published: the same status, code and
//! text, decided before the directory is read, so the answer does not say whether the account
//! exists. The time it takes can: the check reads one album record for each album either account
//! is listed on, so refusing a caller takes longer for an account on many rosters than for one on
//! none.
//!
//! The roster is the owner's word alone, and an account listed on one has not agreed to it
//! (#1769).
//!
//! # Every accepted version is in the owner ledger
//!
//! A publish appends a [`LedgerEvent::Directory`] entry (the account, the version, the hash of
//! the signed document) to the publishing account's [owner ledger](crate::ledger) before the
//! store commits, so a rebuild can verify every manifest against the directory as it stood when
//! that manifest was accepted. Before the entry it attaches a
//! [`DirectoryCopy`] — the document and the identity key presented with it — beside the ledger
//! under the document's hash, because the store keeps only the version in force and a rebuild
//! reads every version from the blob root ([`crate::ledger::directory`]). A ledger that cannot
//! attach or append refuses the publish with the surface's `503` and nothing is stored. A publish the store then refuses (a stale version, a
//! foreign identity key) leaves its entry behind, unresolved, exactly as a refused lifecycle op
//! does: the ledger records what was offered and in what order, and whatever replays it has to
//! re-run the store's checks (strictly advancing version, the account's identity anchor) to
//! learn which offers were in force. A stale offer is decidable from the ledger alone; an
//! identity mismatch from the copy, which carries the key.
//!
//! # The status audit
//!
//! | Salvo status | Verdict |
//! | --- | --- |
//! | publish `200` | kept |
//! | publish `400 error.directory.malformed` | kept, and now also covers a document signed for another account and one past the size ceiling |
//! | publish `415 error.directory.unsupported_media_type` | **new, and it replaces a phantom.** Kynos's own `Binary` rejection declares `400`, `415` *and* a `422` a raw-bytes body cannot produce, and carries no `error.*` code; [`DirectoryBody`] delegates the enforcement and replaces only the rejection — see [`crate::body`] |
//! | publish `409 error.directory.version_conflict` | kept — invariant 23's first clause, and the one status the whole surface exists for |
//! | publish `403 error.directory.identity_mismatch` | invariant 23's *second* clause: another identity key than the account's, with no rotation the recovery key signed |
//! | publish `410 error.directory.account_ended` | the owner ended the account ([`revoke_account`]) |
//! | publish `403 error.directory.recovery_mismatch` | the document drops the account's recovery key or names one the server does not know |
//! | fetch `200` (`application/cbor`, verbatim) | kept, and now names the identity key in `X-Capsule-Identity-Key` |
//! | fetch `404` | kept, and now carries `error.directory.not_published`; also the answer to a caller who shares no album with the account |
//! | `401` | kept, and now the framework's |
//! | `503` | kept, with `error.directory.unavailable` |
//!
//! The retired `GET .../directory/{user_id}` was one of the four Salvo operations spargen 0.4
//! refuses outright: it carried a path template variable and declared **no path parameters**, so
//! no typed client could call it. Kynos checks at compile time that a path type's fields are
//! exactly the template's variables, which is why that defect is not expressible here.
//!
//! [`DeviceDirectory`]: capsule_core::crypto::keys::DeviceDirectory

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::account_revocation::AccountRevocation;
use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::keys::{DeviceDirectory, HybridVerifyingKey};
use capsule_i18n::error_codes;
use kynos::extract::body::binary::Binary;
use kynos::http::media::MediaType;
use kynos::prelude::*;
use kynos::response::headers::WithHeaders;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::activity::{ActivityContext, ActivityKind};
use crate::album::AlbumContext;
use crate::attestation::AttestationContext;
use crate::auth::{AccessToken, AuthContext};
use crate::body::{CodedMedia, OpaqueBody};
use crate::directory::succession::{NotASuccessor, judge};
use crate::directory::{
    DeviceDirectoryContext, EndOutcome, MalformedDirectory, PublishOutcome, PublishedDirectory,
    Succession,
};
use crate::escrow::EscrowContext;
use crate::escrow::authority::anchor_of;
use crate::ledger::LedgerEvent;
use crate::ledger::directory::DirectoryCopy;
use crate::membership::MembershipContext;
use crate::problem::RetryAfterHeader;
use crate::routes::devices::SessionsTag;
use crate::store::{OwnerId, SessionId, StoreError, UserId};

/// `application/cbor` — the encoding the directory is *signed* in.
///
/// A vendor marker rather than a reach for `application/octet-stream`: these bytes are not
/// opaque like a ciphertext blob, they are a canonical-CBOR document with a schema the client
/// knows. Saying so in the media type is what lets a generated client decode without guessing.
#[derive(Clone, Copy, Debug)]
pub struct Cbor;

impl MediaType for Cbor {
    const MEDIA_TYPE: &'static str = "application/cbor";
}

/// A body that is not CBOR, or that did not arrive whole, is refused with a directory code —
/// see [`crate::body`] for why the framework's own body rejection is not used directly.
impl CodedMedia for Cbor {
    const UNSUPPORTED_MEDIA_TYPE: &'static str = error_codes::DIRECTORY_UNSUPPORTED_MEDIA_TYPE;
    const UNREADABLE: &'static str = error_codes::DIRECTORY_MALFORMED;
}

/// The signed device directory, as it arrives.
pub type DirectoryBody = OpaqueBody<Cbor>;

/// The identity anchor a publish presents.
///
/// Beside the body rather than inside it, deliberately: the document is stored and served back
/// **verbatim**, so anything the server needs that the signed core does not carry has to travel
/// somewhere the bytes are not. A header keeps the signed structure untouched — the alternative,
/// wrapping the document in an envelope, would change the media type of a record whose whole
/// contract is "exactly the bytes the client signed".
///
/// Read as a string rather than as typed bytes so a malformed one is *this* surface's coded
/// `400` rather than the framework's uncoded one, which is the same reason
/// `X-Capsule-Protocol` is a string on the upload path.
#[derive(HeaderParams)]
pub struct IdentityHeader {
    /// The account's identity public key, standard base64 over the hybrid `classical ‖ ml`
    /// layout. Required: invariant 23's second clause is undefined without it.
    #[header(rename = "X-Capsule-Identity-Key")]
    identity_key: Option<String>,
}

/// The key a fetched directory verifies under.
///
/// The document names no key, so a reader that has never seen the account needs it beside the
/// bytes. A reader that has pinned one refuses any other: this server is not a witness to whose
/// key it is.
#[derive(HeaderParams)]
pub struct FetchedIdentityHeader {
    /// The account's identity public key, standard base64 over the hybrid `classical ‖ ml`
    /// layout: the one its first publish pinned.
    #[header(rename = "X-Capsule-Identity-Key")]
    identity_key: String,
}

/// The account whose directory is being fetched.
#[derive(PathParams, Schema)]
pub struct DirectoryPath {
    /// The account id.
    pub user_id: String,
}

/// The accepted version, echoed so a client knows what is now in force.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PublishDirectoryResponse {
    /// The version now stored, which equals the submitted one.
    pub directory_version: u64,
}

/// Why a directory was not published.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum PublishRejection {
    /// The body is not a signed directory this account may publish.
    #[error("{detail}")]
    #[problem(status = 400, title = "Malformed device directory")]
    Malformed {
        /// What was wrong, in English.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The submitted identity key is not this account's anchor.
    ///
    /// `403` rather than `400`: the document is well-formed and correctly signed — it is signed
    /// by *somebody else*. Carrying nothing about the stored anchor, because a refusal that
    /// answered a question the caller did not ask would be used for exactly that.
    #[error("this directory is signed under a key that is not the account's identity anchor")]
    #[problem(status = 403, title = "Identity anchor mismatch")]
    IdentityMismatch {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The document does not carry the account's recovery key, or carries one the server does not
    /// know.
    #[error("this directory does not carry the account's recovery key")]
    #[problem(status = 403, title = "Recovery key mismatch")]
    RecoveryMismatch {
        /// The stable client-dispatch key.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The account's owner ended it. It takes no directory any more.
    #[error("this account was ended by its owner")]
    #[problem(status = 410, title = "Account ended")]
    Ended {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// Invariant 23: the version does not strictly advance, or it is further ahead than any number
    /// of device changes explains.
    ///
    /// Carries both numbers. That is not a disclosure — the caller may fetch their own
    /// directory and read the stored version anyway — and it is the difference between a client
    /// that re-reads and republishes and one that retries the same losing document forever.
    #[error("directory version {submitted} does not follow the stored version {stored}")]
    #[problem(status = 409, title = "Directory version conflict")]
    VersionConflict {
        /// The version currently in force.
        #[problem(extension)]
        stored: u64,
        /// The version that was offered.
        #[problem(extension)]
        submitted: u64,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The store could not answer.
    #[error("the device directory could not be published")]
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

/// Why a directory was not returned.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum FetchRejection {
    /// This account has never published a directory, or the caller shares no album with it. The
    /// two are one answer.
    #[error("no device directory has been published for this account")]
    #[problem(status = 404, title = "Not found")]
    NotPublished {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The store could not answer.
    #[error("the device directory could not be read")]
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

/// Publish the caller's signed device directory.
///
/// The bytes are stored verbatim; the server decodes them to read `directory_version` and
/// nothing else. The monotonicity comparison is the store's, not this handler's — see
/// [`crate::directory`] for why a read-compare-write here would be a rollback window.
#[kynos::post(
    "/v1/auth/devices/directory",
    operation_id = "publish_device_directory",
    tag = SessionsTag
)]
#[expect(
    clippy::too_many_arguments,
    reason = "each is one thing the framework extracts"
)]
pub async fn publish_device_directory(
    Auth(credential): Auth<AccessToken>,
    Inject(auth): Inject<AuthContext>,
    Inject(directories): Inject<DeviceDirectoryContext>,
    Inject(escrow): Inject<EscrowContext>,
    Inject(activity): Inject<ActivityContext>,
    Inject(attestation): Inject<AttestationContext>,
    Headers(headers): Headers<IdentityHeader>,
    body: DirectoryBody,
) -> Result<Json<PublishDirectoryResponse>, PublishRejection> {
    let user = UserId::new(credential.user.as_str());
    let document = body.into_vec();

    let Some(encoded) = headers.identity_key else {
        tracing::info!(%user, "a device directory publish carried no identity key");
        return Err(PublishRejection::Malformed {
            detail: "X-Capsule-Identity-Key is required".to_owned(),
            code: error_codes::DIRECTORY_MALFORMED.into(),
        });
    };
    let identity_key = BASE64.decode(encoded.trim()).map_err(|error| {
        tracing::info!(%user, %error, "a device directory publish carried an unreadable identity key");
        PublishRejection::Malformed {
            detail: "X-Capsule-Identity-Key is not base64".to_owned(),
            code: error_codes::DIRECTORY_MALFORMED.into(),
        }
    })?;

    let directory =
        crate::directory::read_directory(&document, &user, &identity_key).map_err(|error| {
            tracing::info!(%user, %error, "a device directory publish was refused as malformed");
            PublishRejection::malformed(&error)
        })?;
    let directory_version = directory.core.directory_version;

    let after = succession(
        &auth,
        &directories,
        &escrow,
        &user,
        &directory,
        &identity_key,
    )
    .await?;
    let rotated = after
        .as_ref()
        .is_some_and(|after| after.rotated_from.is_some());

    // The owner ledger, before the store commits (#753): a rebuild verifies each manifest
    // against the directory as it stood when the manifest was accepted, so a version the ledger
    // cannot record is not published.
    let now = directories.clock().now();
    let document_hash = hash_bytes(&document);
    let owner = OwnerId::new(user.as_str());
    // The copy a rebuild verifies against, beside the ledger and before the entry naming it
    // (#782): the database holds only the version in force, and a rebuild may have neither.
    attestation
        .ledger()
        .attach(
            &owner,
            document_hash,
            DirectoryCopy {
                identity_key: identity_key.clone(),
                document: document.clone(),
            }
            .encode(),
        )
        .await
        .map_err(|error| {
            tracing::error!(
                %error, %user, directory_version,
                "the owner ledger could not keep a device directory's copy; nothing was published"
            );
            PublishRejection::unavailable()
        })?;
    attestation
        .append_to_ledger(
            &owner,
            LedgerEvent::Directory {
                user_id: user.as_str().to_owned(),
                directory_version,
                document_hash,
            },
            now,
        )
        .await
        .map_err(|error| {
            tracing::error!(
                %error, %user, directory_version,
                "the owner ledger could not record a device directory; nothing was published"
            );
            PublishRejection::unavailable()
        })?;

    let outcome = directories
        .store()
        .publish(
            PublishedDirectory {
                revoked: None,
                user_id: user.clone(),
                directory_version,
                document,
                identity_key,
                published_at: now,
            },
            after,
        )
        .await
        .map_err(|error| {
            tracing::error!(%error, %user, "the device directory store could not publish");
            PublishRejection::unavailable()
        })?;

    match outcome {
        PublishOutcome::Published { directory_version } => {
            if rotated {
                close_other_sessions(&auth, &activity, &user, &credential.session).await;
            }
            Ok(Json(PublishDirectoryResponse { directory_version }))
        }
        PublishOutcome::Stale { stored } => {
            tracing::info!(
                %user, stored, submitted = directory_version, %document_hash,
                "a device directory publish was refused as stale after it was ledgered"
            );
            Err(PublishRejection::VersionConflict {
                stored,
                submitted: directory_version,
                code: error_codes::DIRECTORY_VERSION_CONFLICT.into(),
            })
        }
        PublishOutcome::Revoked => Err(PublishRejection::Ended {
            code: error_codes::DIRECTORY_ACCOUNT_ENDED.into(),
        }),
        PublishOutcome::IdentityMismatch => {
            tracing::info!(
                %user, directory_version, %document_hash,
                "a device directory publish was refused for its identity key after it was ledgered"
            );
            Err(PublishRejection::IdentityMismatch {
                code: error_codes::DIRECTORY_IDENTITY_MISMATCH.into(),
            })
        }
    }
}

/// Judge the document against the directory in force, or a first one against the key the account
/// registered.
async fn succession(
    auth: &AuthContext,
    directories: &DeviceDirectoryContext,
    escrow: &EscrowContext,
    user: &UserId,
    directory: &DeviceDirectory,
    identity_key: &[u8],
) -> Result<Option<Succession>, PublishRejection> {
    let unread = |error: StoreError| {
        tracing::error!(%error, %user, "what a device directory is judged against could not be read");
        PublishRejection::unavailable()
    };
    let stored = directories.store().fetch(user).await.map_err(unread)?;
    // Before the owner ledger hears of it: a rebuild takes its directories from there.
    if stored
        .as_ref()
        .is_some_and(|stored| stored.revoked.is_some())
    {
        tracing::warn!(%user, "a device directory was refused: the account was ended");
        return Err(PublishRejection::Ended {
            code: error_codes::DIRECTORY_ACCOUNT_ENDED.into(),
        });
    }
    if stored.is_none() {
        let registered = auth
            .registry()
            .registered_key(user)
            .await
            .map_err(|error| {
                tracing::error!(%error, %user, "the account's identity anchor could not be read");
                PublishRejection::unavailable()
            })?;
        if registered.is_some_and(|registered| registered != identity_key) {
            tracing::warn!(
                %user,
                "a first device directory was refused: it is not under the key the account registered"
            );
            return Err(PublishRejection::IdentityMismatch {
                code: error_codes::DIRECTORY_IDENTITY_MISMATCH.into(),
            });
        }
    }
    let in_force = escrow
        .escrows()
        .fetch_root(user, directories.clock().now())
        .await
        .map_err(unread)?
        .and_then(|slot| anchor_of(&slot.current));
    judge(stored.as_ref(), in_force.as_ref(), directory, identity_key).map_err(|refused| {
        tracing::warn!(%user, version = directory.core.directory_version, %refused, "a device directory was refused");
        match refused {
            NotASuccessor::Recovery => PublishRejection::RecoveryMismatch {
                code: error_codes::DIRECTORY_RECOVERY_MISMATCH.into(),
            },
            NotASuccessor::Identity => PublishRejection::IdentityMismatch {
                code: error_codes::DIRECTORY_IDENTITY_MISMATCH.into(),
            },
            NotASuccessor::TooFarAhead { stored } => PublishRejection::VersionConflict {
                stored,
                submitted: directory.core.directory_version,
                code: error_codes::DIRECTORY_VERSION_CONFLICT.into(),
            },
        }
    })
}

/// End every session but the one that replaced the identity key. Whoever made the owner do that may
/// hold one. The rotation stands whether or not this succeeds.
async fn close_other_sessions(
    auth: &AuthContext,
    activity: &ActivityContext,
    user: &UserId,
    current: &SessionId,
) {
    let held = match auth.sessions().sessions_for_user(user).await {
        Ok(held) => held,
        Err(error) => {
            tracing::error!(%error, %user, "the sessions of an account whose identity key was replaced could not be listed; they stay open");
            return;
        }
    };
    for session in held {
        if session.session_id == *current {
            continue;
        }
        if let Err(error) = auth.sessions().close_session(&session.session_id).await {
            tracing::error!(%error, %user, session_id = %session.session_id, "a session outlives the identity key it was opened under");
            continue;
        }
        activity
            .record(
                user,
                ActivityKind::SessionRevoked,
                Some(current),
                Some(session.session_id.as_str()),
            )
            .await;
    }
}

/// Fetch a user's signed device directory, verbatim.
///
/// Served to the account itself and to an account that shares an album with it. Any other caller
/// is told that no directory is published.
///
/// The response body is the exact bytes the owner signed. Re-encoding them would detach the
/// document from its signature, and the failure would look like the *publisher's* bug. The
/// identity key the account's first publish pinned travels beside it.
#[kynos::get(
    "/v1/auth/devices/directory/{user_id}",
    operation_id = "fetch_device_directory",
    tag = SessionsTag
)]
pub async fn fetch_device_directory(
    Auth(credential): Auth<AccessToken>,
    Inject(directories): Inject<DeviceDirectoryContext>,
    Inject(membership): Inject<MembershipContext>,
    Inject(albums): Inject<AlbumContext>,
    Path(path): Path<DirectoryPath>,
) -> Result<WithHeaders<Binary<Cbor>, FetchedIdentityHeader>, FetchRejection> {
    let caller = UserId::new(credential.user.as_str());
    let target = UserId::new(&path.user_id);
    let unavailable = |error: StoreError| {
        tracing::error!(%error, user = %target, "a device directory could not be looked up");
        FetchRejection::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::DIRECTORY_UNAVAILABLE.into(),
        }
    };
    let not_published = || FetchRejection::NotPublished {
        code: error_codes::DIRECTORY_NOT_PUBLISHED.into(),
    };
    let may_read = caller == target
        || membership
            .shares_an_album(albums.albums(), &caller, &target)
            .await
            .map_err(unavailable)?;
    if !may_read {
        tracing::info!(%caller, user = %target, "a device directory was asked for by a stranger");
        return Err(not_published());
    }
    let published = directories
        .store()
        .fetch(&target)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| {
            tracing::debug!(user = %target, "no device directory has been published");
            not_published()
        })?;

    tracing::debug!(
        %caller,
        user = %target,
        version = published.directory_version,
        "serving a device directory"
    );
    Ok(WithHeaders::new(
        Binary::new(published.document),
        FetchedIdentityHeader {
            identity_key: BASE64.encode(&published.identity_key),
        },
    ))
}

/// The certificate that ends an account.
#[derive(Schema, Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct RevokeAccountRequest {
    /// The certificate, canonical CBOR signed by the account's identity key, base64.
    pub certificate: String,
}

/// Why an account was not ended.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum RevokeAccountRejection {
    /// The certificate cannot be read.
    #[error("the body is not an account revocation certificate")]
    #[problem(status = 400, title = "Malformed certificate")]
    Malformed {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The certificate names another account, or the account's identity key did not sign it.
    #[error("the account's identity key did not sign this certificate")]
    #[problem(status = 403, title = "Identity anchor mismatch")]
    IdentityMismatch {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The store could not answer.
    #[error("the account could not be ended")]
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

/// End the caller's account for good.
///
/// The certificate is served to anyone who asks for this account at
/// `/.well-known/capsule/account-revocations/{user_id}`. From here on the account publishes no
/// device list, and no device of it uploads or changes a roster. Reading, exporting and deleting
/// go on. Every other session ends. Sending it again is no error, and nothing takes it back.
#[kynos::post(
    "/v1/auth/account/revocation",
    operation_id = "revoke_account",
    tag = SessionsTag
)]
pub async fn revoke_account(
    Auth(credential): Auth<AccessToken>,
    Inject(auth): Inject<AuthContext>,
    Inject(directories): Inject<DeviceDirectoryContext>,
    Inject(activity): Inject<ActivityContext>,
    Json(request): Json<RevokeAccountRequest>,
) -> Result<NoContent, RevokeAccountRejection> {
    let user = UserId::new(credential.user.as_str());
    let malformed = || RevokeAccountRejection::Malformed {
        code: error_codes::DIRECTORY_MALFORMED.into(),
    };
    let refused = || {
        tracing::warn!(%user, "an account revocation was refused: the account's identity key did not sign it");
        RevokeAccountRejection::IdentityMismatch {
            code: error_codes::DIRECTORY_IDENTITY_MISMATCH.into(),
        }
    };
    let unavailable = |error: StoreError| {
        tracing::error!(%error, %user, "an account could not be ended");
        RevokeAccountRejection::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::DIRECTORY_UNAVAILABLE.into(),
        }
    };
    let bytes = BASE64
        .decode(request.certificate.trim())
        .map_err(|_| malformed())?;
    let certificate: AccountRevocation =
        capsule_core::cbor::from_slice(&bytes).map_err(|_| malformed())?;
    let published = directories
        .store()
        .fetch(&user)
        .await
        .map_err(unavailable)?
        .ok_or_else(refused)?;
    let signed = Uuid::parse_str(user.as_str())
        .ok()
        .zip(HybridVerifyingKey::from_bytes(&published.identity_key).ok())
        .is_some_and(|(id, identity)| certificate.verify(id, &identity));
    if !signed {
        return Err(refused());
    }
    match directories
        .store()
        .revoke(&user, &published.identity_key, bytes)
        .await
        .map_err(unavailable)?
    {
        EndOutcome::IdentityMismatch => Err(refused()),
        EndOutcome::Revoked => {
            activity
                .record(
                    &user,
                    ActivityKind::AccountRevoked,
                    Some(&credential.session),
                    None,
                )
                .await;
            close_other_sessions(&auth, &activity, &user, &credential.session).await;
            Ok(NoContent)
        }
        EndOutcome::AlreadyRevoked => {
            // The run before may have stopped here.
            close_other_sessions(&auth, &activity, &user, &credential.session).await;
            Ok(NoContent)
        }
    }
}

impl PublishRejection {
    /// The body was not a directory this account may publish.
    fn malformed(error: &MalformedDirectory) -> Self {
        Self::Malformed {
            detail: error.to_string(),
            code: error_codes::DIRECTORY_MALFORMED.into(),
        }
    }

    /// The store could not answer.
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::DIRECTORY_UNAVAILABLE.into(),
        }
    }
}
