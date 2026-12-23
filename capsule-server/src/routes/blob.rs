//! `GET /v1/blob/{hash}` — key-free ranged blob serving.
//!
//! The read side of the store. A client learns an address from a sync entry and fetches the
//! ciphertext here, resumably: [Encryption — ranged reads] fixes the client's stride at the
//! 65,536-byte ciphertext chunk so every fetched span decrypts in isolation, and this surface
//! honours whatever `Range` arrives without knowing why it was chosen. The decision the server
//! makes is [`crate::serve::resolve`]'s; this module is the wire shape around it.
//!
//! # What Kynos does here that the Salvo surface did by hand
//!
//! The retired route built a `NamedFile` and let it write the range, which tied resumable
//! serving to the blob store being a **filesystem**. Kynos's `ByteSource` is a trait over
//! spans, so the range rides on the blob *port* instead: an object-store adapter resumes with
//! nothing above it changing, and the tests range over a `BTreeMap`. `Conditions` arrives as
//! one extractor because RFC 9110 fixes the order `Range`, `If-Range`, `If-None-Match` and
//! `If-Modified-Since` are evaluated in — taking them separately is how they get applied in the
//! wrong one — and taking it is also what puts all four in the emitted document.
//!
//! The content address **is** a strong validator, so `ETag` is not a construction here but the
//! name itself. That is what makes `If-Range` honest: a resumed fetch cannot splice bytes from
//! a different representation, because a different representation has a different address.
//!
//! # The status audit
//!
//! | Salvo status | Verdict |
//! | --- | --- |
//! | `200`/`206`/`416` | kept, and now derived — `Delivery` declares all three from its own type |
//! | `404` | kept. Bodyless there, an RFC 9457 problem here: every `404` this route renders is byte-identical, so it discriminates nothing and gains the `error.*` code the i18n contract requires |
//! | `410` | kept |
//! | `409 error.blob.pending_upload` | **rendered from the caller's own in-flight upload**, not from a reference the index does not have — see [`crate::serve`] |
//! | `401` | kept, and now the framework's, with the `WWW-Authenticate` challenge |
//! | `503` | kept, with `error.blob.unavailable` |
//!
//! # The hashes of a file's chunks
//!
//! `GET /v1/blob/{hash}/chunk-hashes` serves the leaves of the tree whose root the file's manifest
//! signs ([Encryption — chunk root]), under the same resolution and authority.
//!
//! # A peer fetches here too
//!
//! `Authorization: Bearer` carries a session token **or** a federation capability, on the same
//! component and through the same scheme the feed uses. A peer is admitted first
//! ([`crate::federation::admit`]) — revoked grant, blocked peer, spent events budget — and then
//! resolves through exactly the path an account does, with two differences the principal owns:
//! there is no transient `409` for a peer (it reports the caller's *own* device), and the
//! authority may answer `403 error.federation.scope_insufficient` when the grant's scope does
//! not cover the blob's role. The `403` a peer gets for a revoked grant carries
//! `error.federation.capability_revoked`, not the account's `error.blob.access_revoked`: the
//! two say different things about what to do next.
//!
//! [Encryption — chunk root]: ../../../capsule-docs/src/content/docs/design/cryptography/encryption.md
//! [Encryption — ranged reads]: ../../../capsule-docs/src/content/docs/design/cryptography/encryption.md

use capsule_i18n::error_codes;
use kynos::http::etag::ETag;
use kynos::http::media::OctetStream;
use kynos::prelude::*;
use kynos::response::range::served::{Conditions, Delivery, Served};
use kynos::response::range::source::ByteSource;
use kynos::response::{IntoResponse, Responses};
use kynos::schema::registry::Registry;

use crate::activity::{ActivityContext, Served as ServedTo};
use crate::blob::{BlobError, ContentAddress};
use crate::counter::CounterContext;
use crate::federation::scheme::RequestSignatureHeader;
use crate::federation::{
    self, FederationContext, PeerTier, Principal, ReadBearer, Refusal, VerifiedCapability,
};
use crate::problem::RetryAfterHeader;
use crate::serve::{BlobSource, ChunkHashSource, ReadPrincipal, ServeContext, ServeResolution};

/// The media surface: fetching the opaque ciphertext a sync entry named.
#[derive(Tag)]
#[tag(
    name = "media",
    description = "Fetching content-addressed ciphertext, resumably."
)]
pub struct MediaTag;

/// Who is fetching, owning the credential the borrowed [`ReadPrincipal`] points into.
enum Reader {
    /// An account, through a session access token.
    Account(crate::store::OwnerId),
    /// A peer server, through an admitted federation capability, and the tier it was admitted
    /// under — the one its bytes are charged against.
    Peer(Box<VerifiedCapability>, PeerTier),
}

/// The content address in the path.
#[derive(PathParams, Schema)]
pub struct BlobPath {
    /// The blob's ciphertext content address, lowercase hex.
    pub hash: String,
}

/// Why no bytes were served.
///
/// The split between these four is the whole contract, so each says what a client should do:
/// `404` and `410` are permanent and the client degrades to a representation it already holds;
/// `409` is **transient** and the client waits; `503` is the server's and is retried. Collapsing
/// `409` into either neighbour is what makes a client give up on bytes that are on their way, or
/// retry forever for bytes that are not.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum BlobRejection {
    /// No live reference names the address — or it is not an address.
    ///
    /// One body for both, deliberately: a malformed address and an unknown one must be
    /// indistinguishable, or this route becomes an oracle over guesses.
    #[error("no such blob")]
    #[problem(status = 404, title = "Not found")]
    NotFound {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// Not referenced *yet*: the caller's own account has an upload of exactly these bytes in
    /// flight. Transient.
    ///
    /// Carries no session identifier and no progress. The fetcher is a different device from
    /// the uploader, and telling it *which* upload or how far along would be reporting on
    /// another device's transfer to satisfy nothing a client can act on — the action is "wait
    /// and retry", which the status alone says.
    #[error("the original has not finished uploading yet")]
    #[problem(status = 409, title = "Upload in progress")]
    Pending {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The caller was a member of the album that holds these bytes and has been removed from
    /// its roster. An authorization change, not a durability loss: the client re-syncs
    /// its album membership before retrying, and only then degrades.
    ///
    /// Only a former member ever sees this. Everyone else gets [`Self::NotFound`], byte-identical
    /// to an unknown address, because a `403` confirms the address is referenced by somebody.
    #[error("you no longer have access to this album")]
    #[problem(status = 403, title = "Access revoked")]
    Forbidden {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// Referenced, but not retrievable per policy. Permanent.
    #[error("this blob is no longer available")]
    #[problem(status = 410, title = "Gone")]
    Gone {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A peer's capability has been revoked.
    ///
    /// The federated counterpart of [`Self::Forbidden`], and a different code because the
    /// action is different: an account re-syncs its album membership, while a peer asks the
    /// home server for a fresh grant or stops pulling.
    #[error("this capability has been revoked")]
    #[problem(status = 403, title = "Capability revoked")]
    CapabilityRevoked {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The peer is on this server's blocklist.
    #[error("this server is blocked")]
    #[problem(status = 403, title = "Server blocked")]
    PeerBlocked {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The peer is entitled to the album but its grant does not cover this blob's role.
    ///
    /// A `read-derivative-only` capability asking for an `original`, or any capability asking
    /// for a `backup`. `403` rather than `404` because the peer already knows the asset is
    /// there — the feed told it — and a `404` would send it hunting an address that exists.
    #[error("this capability does not cover this blob")]
    #[problem(status = 403, title = "Scope insufficient")]
    ScopeInsufficient {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The peer's events-per-hour budget is spent (invariant 21).
    #[error("this peer has reached its request budget")]
    #[problem(status = 429, title = "Rate budget exceeded")]
    RateLimited {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A collaborator could not answer, so nothing was decided.
    #[error("the blob could not be served")]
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

impl From<Refusal> for BlobRejection {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Revoked => Self::CapabilityRevoked {
                code: error_codes::FEDERATION_CAPABILITY_REVOKED.into(),
            },
            Refusal::PeerBlocked => Self::PeerBlocked {
                code: error_codes::MODERATION_SERVER_BLOCKED.into(),
            },
            Refusal::RateLimited { .. } => Self::RateLimited {
                code: error_codes::FEDERATION_RATE_BUDGET_EXCEEDED.into(),
            },
            Refusal::Unavailable => Self::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::FEDERATION_UNAVAILABLE.into(),
            },
        }
    }
}

impl BlobRejection {
    /// A former member of the album that holds the bytes.
    fn forbidden() -> Self {
        Self::Forbidden {
            code: error_codes::BLOB_ACCESS_REVOKED.into(),
        }
    }

    /// No live reference, or a malformed address.
    fn not_found() -> Self {
        Self::NotFound {
            code: error_codes::BLOB_NOT_FOUND.into(),
        }
    }

    /// On its way.
    fn pending() -> Self {
        Self::Pending {
            code: error_codes::BLOB_PENDING_UPLOAD.into(),
        }
    }

    /// Referenced but gone.
    fn gone() -> Self {
        Self::Gone {
            code: error_codes::BLOB_GONE.into(),
        }
    }

    /// A collaborator could not answer.
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::BLOB_UNAVAILABLE.into(),
        }
    }

    /// A peer's grant does not cover this blob's role.
    fn scope_insufficient() -> Self {
        Self::ScopeInsufficient {
            code: error_codes::FEDERATION_SCOPE_INSUFFICIENT.into(),
        }
    }
}

/// Fetch a ciphertext blob by its content address, ranged.
///
/// Opaque octets: the server holds no key and this route never learns what it is serving. An
/// account fetches the blobs of its own assets and of the albums it is currently a member of; a
/// former member is told `403`, and everyone else is told what an unknown address is told —
/// see [`crate::serve`] for the boundary and its reasons.
///
/// The one answer that *is* account-scoped is the transient `409`: it reports the caller's own
/// in-flight upload and nobody else's.
///
/// A federated peer fetches here with a capability instead of a session token, through
/// the same resolution and the same authority.
#[kynos::get("/v1/blob/{hash}", operation_id = "get_blob", tag = MediaTag)]
#[allow(
    clippy::too_many_arguments,
    reason = "one extractor per argument; Kynos resolves each one, and bundling them would hide which the contract declares"
)]
pub async fn get_blob(
    Auth(principal): Auth<ReadBearer>,
    Inject(serve): Inject<ServeContext>,
    Inject(federation): Inject<FederationContext>,
    Inject(counters): Inject<CounterContext>,
    Inject(activity): Inject<ActivityContext>,
    Path(path): Path<BlobPath>,
    // Declared for the contract; `ReadBearer` has already verified it (see its module docs).
    Headers(_signature): Headers<RequestSignatureHeader>,
    conditions: Conditions,
) -> Result<Delivery<OctetStream>, BlobRejection> {
    let (reader, held) = admit(&serve, &federation, &counters, principal, &path.hash).await?;
    let etag = ETag::strong(held.address.as_str());
    let size = held.size;
    let source = BlobSource::new(serve.blob_handle(), held.address, size)
        .reporting(serve.failures().clone());
    let delivery = deliver(source, etag, &conditions).await?;
    charge(
        &reader,
        &held.owner,
        delivery.status(),
        size,
        &counters,
        &activity,
    )
    .await?;
    Ok(delivery)
}

/// Fetch the hashes of a file's ciphertext chunks, ranged.
///
/// The leaves of the tree whose root the file's signed manifest carries, 32 bytes each, in chunk
/// order: what a client needs to trust one chunk of a photo before the rest has arrived. The
/// server derives them from the bytes it holds and stores nothing, and it asserts nothing: a
/// client accepts the list only when it makes the signed root.
///
/// Everything else is [`get_blob`]'s: who may ask, every refusal, and a peer's budget, which is
/// charged for the whole file because that is what is read to answer. A blob that is not a
/// file of chunks has no such list and answers `404`.
#[kynos::get("/v1/blob/{hash}/chunk-hashes", operation_id = "get_blob_chunk_hashes", tag = MediaTag)]
#[allow(
    clippy::too_many_arguments,
    reason = "one extractor per argument; Kynos resolves each one, and bundling them would hide which the contract declares"
)]
pub async fn get_blob_chunk_hashes(
    Auth(principal): Auth<ReadBearer>,
    Inject(serve): Inject<ServeContext>,
    Inject(federation): Inject<FederationContext>,
    Inject(counters): Inject<CounterContext>,
    Inject(activity): Inject<ActivityContext>,
    Path(path): Path<BlobPath>,
    // Declared for the contract; `ReadBearer` has already verified it (see its module docs).
    Headers(_signature): Headers<RequestSignatureHeader>,
    conditions: Conditions,
) -> Result<Delivery<OctetStream>, BlobRejection> {
    let (reader, held) = admit(&serve, &federation, &counters, principal, &path.hash).await?;
    let blob = BlobSource::new(serve.blob_handle(), held.address.clone(), held.size)
        .reporting(serve.failures().clone());
    let source = ChunkHashSource::open(blob).await.map_err(|error| {
        tracing::error!(%error, "a file's header could not be read");
        BlobRejection::unavailable()
    })?;
    let Some(source) = source else {
        tracing::debug!(address = %held.address, "chunk hashes were asked of a blob that has none");
        return Err(BlobRejection::not_found());
    };
    let etag = ETag::strong(format!("{}-chunk-hashes", held.address.as_str()));
    let delivery = deliver(source, etag, &conditions).await?;
    charge(
        &reader,
        &held.owner,
        delivery.status(),
        held.size,
        &counters,
        &activity,
    )
    .await?;
    Ok(delivery)
}

/// A blob its reader may have.
struct HeldBlob {
    address: ContentAddress,
    size: u64,
    /// Whose blob it is, for the activity event a peer's fetch records.
    owner: crate::store::OwnerId,
}

/// Who is asking, and the blob they may read, or the refusal they are told.
async fn admit(
    serve: &ServeContext,
    federation: &FederationContext,
    counters: &CounterContext,
    principal: Principal,
    hash: &str,
) -> Result<(Reader, HeldBlob), BlobRejection> {
    // Who is asking, in the shape the read authority decides from. A peer is *admitted* before
    // anything is resolved — a revoked grant, a blocked peer or a spent budget is refused
    // without the index being touched — and only then does it become a principal.
    let reader: Reader = match principal {
        Principal::Session(credential) => {
            Reader::Account(crate::store::OwnerId::new(credential.user.as_str()))
        }
        Principal::Peer(capability) => {
            let tier = federation::admit(
                federation,
                counters,
                &capability,
                federation::Presentation::Read,
            )
            .await?;
            Reader::Peer(capability, tier)
        }
    };
    let principal = match &reader {
        Reader::Account(owner) => ReadPrincipal::Account(owner),
        Reader::Peer(capability, _) => ReadPrincipal::Peer(capability),
    };
    let resolution = crate::serve::resolve(serve, principal, hash)
        .await
        .map_err(|error| {
            tracing::error!(%error, reader = %principal, "a blob fetch could not be resolved");
            BlobRejection::unavailable()
        })?;

    let held = match resolution {
        ServeResolution::Serve {
            address,
            size,
            owner,
        } => HeldBlob {
            address,
            size,
            owner,
        },
        ServeResolution::AwaitingUpload { .. } => return Err(BlobRejection::pending()),
        ServeResolution::NotFound => return Err(BlobRejection::not_found()),
        // The `403` says the same thing to both readers and says it differently, because what
        // the reader does next differs: an account re-syncs its membership, a peer asks its
        // home server for a fresh grant.
        ServeResolution::Forbidden => {
            return Err(match &reader {
                Reader::Account(_) => BlobRejection::forbidden(),
                Reader::Peer(..) => BlobRejection::from(Refusal::Revoked),
            });
        }
        ServeResolution::ScopeInsufficient => return Err(BlobRejection::scope_insufficient()),
        ServeResolution::Gone => return Err(BlobRejection::gone()),
    };

    Ok((reader, held))
}

/// Answer `conditions` from `source`.
///
/// `etag` is the validator: the content address, or a name that is a function of it. Strong
/// because it follows from the bytes themselves, which is the only claim under which `If-Range`
/// is defined — and one this store can make honestly, unlike a mtime.
async fn deliver<S>(
    source: S,
    etag: ETag,
    conditions: &Conditions,
) -> Result<Delivery<OctetStream>, BlobRejection>
where
    S: ByteSource<Error = BlobError> + Send + Sync + 'static,
{
    Served::<_, OctetStream>::new(source)
        .etag(etag)
        // Immutable by construction: the bytes at an address cannot change without changing the
        // address, so a client may keep them for as long as it likes. `private` because a blob
        // is one account's ciphertext and a shared cache has no business holding it.
        .cache_control("private, max-age=31536000, immutable")
        .deliver(conditions)
        .await
        .map_err(|error| {
            tracing::error!(%error, "a blob vanished between resolution and delivery");
            BlobRejection::unavailable()
        })
}

/// Charge a peer for the `size` bytes answering it reads, and tell the owner.
async fn charge(
    reader: &Reader,
    owner: &crate::store::OwnerId,
    status: kynos::http::StatusCode,
    size: u64,
    counters: &CounterContext,
    activity: &ActivityContext,
) -> Result<(), BlobRejection> {
    // A peer's bytes budget is charged once the delivery is decided and before a byte of it is
    // sent, so a spent budget is a `429` in place of the body rather than a body cut short. Only
    // a delivery that carries the blob is charged: a `304`, `412` or `416` sends none of it.
    if let Reader::Peer(capability, tier) = reader
        && delivers_bytes(status)
    {
        federation::charge_served_bytes(counters, &capability.record.peer_id, *tier, size).await?;
        // The owner's log names the peer, aggregated per window, and never the address: an
        // account's own fetches are not an event about it and record nothing.
        activity.record_served(
            &crate::store::UserId::new(owner.as_str()),
            ServedTo::Peer(capability.record.peer_id.as_str()),
        );
    }
    Ok(())
}

/// A ranged delivery that knows how much of the blob it sends.
///
/// What a [`Delivery`] is once decided, keeping the response so a route can charge for its
/// length before the first byte leaves.
pub struct MeteredDelivery(kynos::http::Response);

impl MeteredDelivery {
    /// `delivery`, decided and not yet sent.
    pub(crate) fn new(delivery: Delivery<OctetStream>) -> Self {
        Self(delivery.into_response())
    }

    /// The status it will send.
    pub(crate) fn status(&self) -> kynos::http::StatusCode {
        self.0.status()
    }

    /// How many bytes of the blob it will send: the range asked for, or all of it, and none for
    /// a revalidation, a refusal or a `HEAD`.
    pub(crate) fn blob_bytes(&self) -> u64 {
        use http_body::Body as _;
        if !delivers_bytes(self.status()) || self.0.body().is_end_stream() {
            return 0;
        }
        self.0
            .headers()
            .get(kynos::http::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse().ok())
            .unwrap_or(u64::MAX)
    }
}

impl IntoResponse for MeteredDelivery {
    fn into_response(self) -> kynos::http::Response {
        self.0
    }
}

impl Responses for MeteredDelivery {
    fn responses(registry: &mut Registry) -> kynos::openapi::Responses {
        Delivery::<OctetStream>::responses(registry)
    }
}

/// Whether a delivery with `status` carries any of the blob's bytes.
pub(crate) fn delivers_bytes(status: kynos::http::StatusCode) -> bool {
    matches!(
        status,
        kynos::http::StatusCode::OK | kynos::http::StatusCode::PARTIAL_CONTENT
    )
}
