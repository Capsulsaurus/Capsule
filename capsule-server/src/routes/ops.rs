//! `POST /v1/albums/{album_id}/ops` — the lifecycle-write surface.
//!
//! One endpoint for every lifecycle write that does **not** move blob bytes: `delete`,
//! `trash-restore`, `metadata-update`, and a derivative over blobs the server already holds. A
//! write that moves bytes is an upload by definition, so `create` and `replace`
//! ride the upload surface.
//!
//! The endpoint is deliberately singular. A new action is a manifest-schema change under a new
//! `protocol_version`, never a new endpoint — which is what keeps the invariant battery in one
//! place rather than in one place per verb.
//!
//! # Where each invariant is decided, and why not all of them are here
//!
//! | Invariants | Decided by | Why there |
//! | --- | --- | --- |
//! | 1, 2, 6, 7, 8, 15, 16 | [`check_op`] | pure over the request, so no state can change under them |
//! | 25 | this module | it compares bytes in hand against a field in the manifest |
//! | **17, 18** | [`AssetIndex::apply_op`](crate::index::AssetIndex::apply_op) | they are the only two whose answer depends on **stored** state, and a check taken outside the write's critical section is a check on facts that can change before the write lands |
//!
//! That last row is the whole shape of this surface. Two concurrent ops that both read the same
//! chain head and then both write would both pass a handler-side check and double-apply, which
//! is the stale revival invariant 17 exists to catch, reintroduced by the code enforcing it.
//!
//! # Who a lifecycle record names, and what the server checks about it
//!
//! Every action this surface admits is a **chain continuation**. The allow-list in
//! [`check_op`] is `delete | trash-restore |
//! metadata-update | derivative-add | derivative-replace` — the five that do not move blob
//! bytes — and none may carry a null `prior_provenance_hash`. The two that *do* move bytes,
//! `create` and `replace`, are `POST /v1/upload`'s by definition.
//!
//! **`created_by_user` and `created_by_device` name the signer of *this record*, not the asset's
//! creator**, on a continuation exactly as on a create. That is not a convention this server
//! picked: `capsule_core::crypto::verify_asset` resolves the device inside *that account's*
//! published directory (step 6) and verifies `device_sig` under that entry's key (step 8), so a
//! record naming anyone but its own signer cannot verify by any reader. Album write authority is
//! decided separately, by `write_sig` under the epoch's write-tier key at step 10 — which is why
//! a member writing under their own name does not weaken the owner's album.
//!
//! So on a shared album, a writer member's delete of the owner's asset is authored by the
//! **member**, and the asset's creator remains recoverable from the `create` record at the head
//! of the append-only chain. The client half of that is
//! `capsule_library::lifecycle::provenance::sign_lifecycle`, which re-mints both fields per write.
//!
//! What this surface checks, in the order it decides:
//!
//! 1. the **bearer token** — the caller is an authenticated account, and everything below is
//!    about that account rather than about a field in the body;
//! 2. **write capability** — [`WriteAuthority::album_write_access`](crate::upload::WriteAuthority::album_write_access) answers
//!    owner-or-writer-member for *this caller* on *this album*, and a reader, a former member and
//!    a stranger get one indistinguishable `403`;
//! 3. **invariant 7, both halves** — `created_by_user` must be the caller, and
//!    `created_by_device` must be listed and unrevoked in that caller's **own** device directory,
//!    in the version in force as the request is received. The account half stops a member attributing a write to
//!    another account; the device half is the one an attacker cannot satisfy by editing a field,
//!    because a device id in your directory is not something another account can borrow.
//!
//! And what the server does **not** do, stated plainly so invariant 7 is not read as more than
//! it is: it holds no album keys, and it reads `manifest_cbor` only to see whether it is a
//! checkpoint, the one write whose `device_sig` it checks ([`crate::upload::checkpoint`]). Of the
//! others it checks that the *claimed* identity is the caller's and that the claimed device is
//! one the caller published — never that the signature over those bytes is real. Deciding
//! whether a stored record is authentic is a key-holder's job and stays one, in `verify_asset`
//! on the client.
//!
//! # A rejection writes nothing a client can observe
//!
//! The bundle's blobs are stored *before* the index is asked to apply the op, so a refusal can
//! leave an unreferenced blob behind. That is the deliberate reading of the authorization doc's
//! "rejections write nothing": an unreferenced blob is unreachable by content address and is
//! what refcount GC collects, while what the rule protects — the asset's row, its provenance
//! chain, its feed position — is untouched. Applying first would be worse and unrecoverably so:
//! it would point the feed at bytes the store might never receive.
//!
//! # The owner ledger brackets the index call
//!
//! Every op is a [`LedgerEvent::Lifecycle`] in the album owner's [ledger](crate::ledger)
//! before the index is asked to apply it, carrying the asset, the action and the manifest hash
//! — and no `sync_seq`, which the index has not minted yet. A ledger that cannot append refuses
//! the op with the surface's `503` and nothing is applied, so the index never holds a change
//! the blob root cannot account for. Once the index answers `Applied` or `Replayed`, a second
//! `Lifecycle` entry carries the sequence number it holds; that one is best-effort, as
//! finalization's `indexed` entry is. An op the index refuses (a stale chain, a regressed
//! epoch, an asset that is not there) leaves only the first entry, and a rebuild replaying it
//! re-runs the same checks and refuses it again — the ledger is the record of what was
//! attempted in what order, and the index's checks are what decide it.
//!
//! # Idempotency without remembering any bytes
//!
//! The contract says a replayed manifest returns the **byte-identical** prior response. The
//! retired implementation stored the serialized response in a table beside the op. Here the
//! response is a pure function of `(asset_id, action, sync_seq)` and all three are stored facts,
//! so byte-identity follows from determinism rather than from a second copy of something
//! derivable. A stored copy is a second thing that can be wrong.
//!
//! Note the ordering that makes it work: the index checks the replay key **before** invariant
//! 17. A client that lost an acknowledgement is resubmitting a manifest whose predecessor is no
//! longer the head, so checking the chain first would answer `409` to a client whose only fault
//! was not hearing the first answer.
//!
//! # The status audit
//!
//! | Salvo status | Verdict |
//! | --- | --- |
//! | `200` | kept, and now **static**. The retired handler picked its status at run time with `StatusCode::from_u16(result.status)`, which is why salvo-oapi could describe no responses at all and spargen refused the operation outright — and the value was unconditionally `200` every time |
//! | `400` (envelope, action, amk) | kept, each with its own `error.*` code |
//! | `403 error.upload.album_access_denied` | kept, and it now also answers an asset that is not the caller's — one value, because the asset id is client-chosen |
//! | `409 error.upload.stale_revival` | kept — invariant 17, the status this surface exists to be able to give |
//! | `401` | kept, and now the framework's |
//! | `503` | kept |

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_i18n::error_codes;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};

use crate::attestation::AttestationContext;
use crate::auth::AccessToken;
use crate::blob::ContentAddress;
use crate::index::authority::{AuthorityFault, WritePrecondition};
use crate::index::{DeleteTerms, FeedPosition, LifecycleOp, OpAction, OpBlob, OpOutcome, Released};
use crate::ledger::LedgerEvent;
use crate::problem::RetryAfterHeader;
use crate::store::{AlbumId, AssetId, OwnerId, UserId};
use crate::upload::checkpoint::{self, Verdict};
use crate::upload::envelope::{GateContext, GateReject, ManifestEnvelope, check_op};
use crate::upload::{AlbumWriteAccess, UploadContext, WriteRole};

/// The lifecycle surface: every write that changes an asset without moving its bytes.
#[derive(Tag)]
#[tag(
    name = "lifecycle",
    description = "Applying a signed lifecycle manifest to an album's assets."
)]
pub struct LifecycleTag;

/// The album the op is addressed to.
#[derive(PathParams, Schema)]
pub struct AlbumPath {
    /// The album's identifier.
    pub album_id: String,
}

/// The signed manifest bundle a lifecycle write carries.
#[derive(Schema, Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct OpRequest {
    /// The server-visible projection of the signed manifest's fields, exactly as
    /// `POST /v1/upload` carries it. Its `album_id` must equal the path segment and its
    /// `action` must be one this surface accepts.
    pub manifest_envelope: ManifestEnvelope,
    /// The signed manifest itself, base64 of the canonical CBOR.
    ///
    /// Stored verbatim as the asset's new provenance blob, so the feed serves the exact bytes
    /// the client signed for a lifecycle write as it already does for an upload. The
    /// server does not parse it: base64 is a transport encoding, and `decode(encode(b)) == b`.
    pub manifest_cbor: String,
    /// The encrypted metadata blob, base64, present exactly when the action carries one.
    ///
    /// Its content hash must equal the manifest's committed `metadata_blob_hash`
    /// (invariant 25). The server holds no key and never reads it.
    pub metadata_blob: Option<String>,
}

/// What a lifecycle write did.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct OpResponse {
    /// The asset the op chained onto.
    pub asset_id: String,
    /// The feed position it occupies, in the numbers the caller's feed of the album carries: the
    /// owner's own sequence for the owner, the album's for a member. On a replay, the position
    /// the *first* application took.
    pub sync_seq: u64,
    /// The action that was applied.
    pub action: String,
    /// Whether this response is a replay of an already-applied manifest.
    ///
    /// Advisory, and deliberately not something a correct client needs: the other three fields
    /// are identical either way, which is what "byte-identical prior response" means.
    pub replayed: bool,
}

/// Why a lifecycle write was refused.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum OpRejection {
    /// The manifest failed a structural check.
    #[error("{detail}")]
    #[problem(status = 400, title = "Invalid request")]
    Invalid {
        /// What was wrong, in English.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The protocol version is outside the accepted window.
    #[error("this server does not speak that protocol version")]
    #[problem(status = 426, title = "Upgrade required")]
    ProtocolUnsupported {
        /// The oldest protocol date the server accepts.
        #[problem(extension)]
        protocol_min: String,
        /// The newest.
        #[problem(extension)]
        protocol_max: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The caller may not write to this album, or the asset is not theirs.
    ///
    /// One value for both. The asset id is the manifest's `file_id` and therefore
    /// client-chosen, so a guess must cost nothing and buy nothing.
    #[error("this album is not writable by this caller")]
    #[problem(status = 403, title = "Forbidden")]
    AlbumAccessDenied {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// Invariant 17: the manifest does not chain onto the asset's stored head.
    #[error("this manifest does not follow the asset's current state")]
    #[problem(status = 409, title = "Stale revival")]
    StaleRevival {
        /// The chain head the manifest must name, so the client can re-read and rebase rather
        /// than retry a losing manifest forever. Absent when the asset has no accepted
        /// manifest yet. Reached only by the asset's owner, so it discloses nothing.
        #[problem(extension)]
        chain_head: Option<String>,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A `trash-restore` arrived at or after the asset's retention deadline, judged by the
    /// server's clock: the window in which the trash recovers an asset has closed.
    ///
    /// Permanent for this asset — no rebase or retry reopens the window — and fail-safe: nothing
    /// was written, no sequence number was minted, and the asset stays in the trash until the
    /// purge removes it.
    #[error("this asset's retention window has closed, so it can no longer be restored")]
    #[problem(status = 409, title = "Retention elapsed")]
    RetentionElapsed {
        /// How long ago the signed retention window closed, in seconds. Reached only by the asset's
        /// owner, whose own delete fixed it, so it discloses nothing.
        #[problem(extension)]
        retention_elapsed_for: u64,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The account is past its grace window, and this write would grow stored metadata.
    ///
    /// Never returned for a `delete` or a `trash-restore`: a user must be able to delete their
    /// way back under quota, and the provenance record a delete produces is itself a write. A
    /// quota that could lock someone out of freeing space would be a trap rather than a limit.
    #[error("this account is over its storage limit and past the grace window")]
    #[problem(status = 403, title = "Quota grace expired")]
    QuotaGraceExpired {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The account's quota is suspended by the server's operator, and this write would grow
    /// stored metadata (#705).
    ///
    /// Never returned for a `delete` or a `trash-restore`, for the reason
    /// [`Self::QuotaGraceExpired`] never is.
    #[error("this account's storage is suspended")]
    #[problem(status = 403, title = "Quota suspended")]
    QuotaSuspended {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A collaborator could not answer.
    #[error("the lifecycle write could not be applied")]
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

/// Apply one signed lifecycle manifest to an album's asset.
///
/// The whole battery runs before anything is written, and a rejection writes nothing —
/// including the blobs the bundle carries, which are stored only after the manifest has passed
/// every check the server can make without a key.
///
/// An op carrying a metadata blob is metadata growth: past the quota grace window it is
/// `403 error.quota.grace_locked`, and while the operator has suspended the account's quota
/// `403 error.quota.suspended`. A `delete` or `trash-restore` is never refused by quota.
///
/// An account that has ended keeps two of these: the owner's own `delete` and `trash-restore`, sent
/// without a metadata blob. Every other write is `400 error.upload.device_not_authorized`.
///
/// A deleted asset is kept for at least this server's minimum, seven days unless its operator
/// changed it, however short a window its `delete` signs.
///
/// A suspended account is refused none of these: a moderation suspension removes uploading and
/// sharing, and leaves its holder every edit and delete of what they already have.
///
/// A `trash-restore` at or after the server's deadline for the tombstone is
/// `409 error.upload.retention_elapsed`: the trash recovers an asset only within its window. The
/// server counts the deadline from when it received the `delete`, and never sets it before the
/// minimum above has passed, so it can be later than the record's own `retention_until`.
#[kynos::post(
    "/v1/albums/{album_id}/ops",
    operation_id = "album_lifecycle_op",
    tag = LifecycleTag
)]
pub async fn apply_op(
    Auth(credential): Auth<AccessToken>,
    Inject(upload): Inject<UploadContext>,
    Inject(attestation): Inject<AttestationContext>,
    Inject(quota): Inject<crate::quota::QuotaContext>,
    Path(path): Path<AlbumPath>,
    Json(request): Json<OpRequest>,
) -> Result<Json<OpResponse>, OpRejection> {
    let caller = credential.user.clone();
    let album = AlbumId::new(&path.album_id);

    // The envelope must agree with the path it arrived on. A contradiction is a client bug the
    // server would otherwise resolve in its own favour, and it would be wrong half the time.
    if request.manifest_envelope.album_id.as_deref() != Some(album.as_str()) {
        return Err(OpRejection::invalid(
            error_codes::UPLOAD_ENVELOPE_MISMATCH,
            "the manifest's album_id is not the album this op was addressed to",
        ));
    }

    // Invariant 7's account half. `created_by_user` names the account whose device signed this
    // record — a per-record fact, not the asset's creator — so on this surface it is the caller,
    // and a mismatch is a caller attributing a write to somebody else. See the module docs.
    //
    // A `400` and the envelope-mismatch code, like every other field that contradicts what the
    // request itself establishes: the album id in the path, the metadata hash over the bytes in
    // hand. The `403`s here are about *capability*; this is a contradiction.
    if request.manifest_envelope.created_by_user != caller.as_str() {
        tracing::info!(
            %caller, %album,
            "a lifecycle write was refused: created_by_user is not the caller"
        );
        return Err(OpRejection::invalid(
            error_codes::UPLOAD_ENVELOPE_MISMATCH,
            "created_by_user is not the authenticated caller",
        ));
    }

    // Invariant 6, the half only the authority can answer — and the namespace the op is filed
    // under, which is the album owner's whoever the caller is: the owner's feed is the
    // one every member's devices read.
    let AlbumWriteAccess::Writable {
        owner_id: owner,
        role,
        protocol_pin,
        retention_secs,
        ..
    } = upload
        .authority()
        .album_write_access(&caller, &album)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the write authority could not answer for an album");
            OpRejection::unavailable()
        })?
    else {
        tracing::info!(%caller, %album, "a lifecycle write was refused: no write capability");
        return Err(OpRejection::album_access_denied());
    };

    // Invariant 7.
    let device = crate::upload::envelope::created_by_device(&request.manifest_envelope)
        .map_err(OpRejection::from_gate)?;
    // Deleting and restoring go on after the account ended (keys C3): the owner's own, and only
    // one that brings no bytes. `check_op` refuses an action token it does not know.
    let owners_trash = role == WriteRole::Owner
        && matches!(
            request.manifest_envelope.action.as_str(),
            "delete" | "trash-restore"
        )
        && request.metadata_blob.is_none();
    let judged = if owners_trash {
        upload.authority().device_for_owners_trash(&caller, device)
    } else {
        upload.authority().device_in_force(&caller, device)
    };
    let Some(signer) = judged.await.map_err(|error| {
        tracing::error!(%error, "the write authority could not answer for a device");
        OpRejection::unavailable()
    })?
    else {
        tracing::info!(%caller, %device, "a lifecycle write was refused: unknown device");
        return Err(OpRejection::invalid(
            error_codes::UPLOAD_DEVICE_NOT_AUTHORIZED,
            "the manifest names a device this account has not published",
        ));
    };

    let now = upload.clock().now();
    let action = check_op(
        &request.manifest_envelope,
        &GateContext {
            policy: upload.policy(),
            album_pin: &protocol_pin,
            signer,
            server_clock: now,
        },
    )
    .map_err(OpRejection::from_gate)?;

    let manifest = decode(&request.manifest_cbor, "manifest_cbor")?;
    let metadata = match &request.metadata_blob {
        Some(encoded) => Some(decode(encoded, "metadata_blob")?),
        None => None,
    };

    // Invariant 25, over the bytes in hand rather than over a declaration about them.
    let metadata_address = match (&metadata, &request.manifest_envelope.metadata_blob_hash) {
        (Some(bytes), Some(committed)) => {
            let address = hash_bytes(bytes).to_hex();
            if &address != committed {
                tracing::info!(
                    %owner,
                    "a lifecycle write was refused: the metadata blob is not the one committed to"
                );
                return Err(OpRejection::invalid(
                    error_codes::UPLOAD_ENVELOPE_MISMATCH,
                    "the metadata blob's content hash is not the manifest's metadata_blob_hash",
                ));
            }
            Some(parse_address(&address)?)
        }
        (None, None) => None,
        // A blob with nothing committing to it, or a commitment with no blob. Both are the
        // client contradicting itself, and neither can be resolved in its favour.
        _ => {
            return Err(OpRejection::invalid(
                error_codes::UPLOAD_ENVELOPE_MISMATCH,
                "metadata_blob and metadata_blob_hash must be present together or not at all",
            ));
        }
    };

    // Quota, classified by what the op actually costs. A metadata blob is storage; a
    // delete or a restore is not, and is admitted in every state.
    let class = if metadata.is_some() {
        crate::quota::WriteClass::MetadataGrowth
    } else {
        crate::quota::WriteClass::Lifecycle
    };
    let state = crate::quota::current_state(&quota, &caller)
        .await
        .map_err(|error| {
            tracing::error!(%error, %caller, "the quota ledger could not answer");
            OpRejection::unavailable()
        })?;
    if !crate::quota::admits(state, class, 0, 0, quota.limits()) {
        if state == crate::quota::QuotaState::Suspended {
            tracing::info!(%caller, "a lifecycle write was refused: the account's quota is suspended");
            return Err(OpRejection::QuotaSuspended {
                code: error_codes::QUOTA_SUSPENDED.into(),
            });
        }
        tracing::info!(%caller, ?state, "a lifecycle write was refused: past the grace window");
        return Err(OpRejection::QuotaGraceExpired {
            code: error_codes::QUOTA_GRACE_LOCKED.into(),
        });
    }

    // The manifest's own content hash: the chain head this op will become, and the idempotency
    // key a replay is recognised by.
    let manifest_hash = hash_bytes(&manifest);
    let provenance = parse_address(&manifest_hash.to_hex())?;

    // The last two envelope fields the index needs, parsed before anything is stored or
    // ledgered: a malformed one is the client's `400`, and refusing it after the ledger append
    // would leave an entry for an op that never reached the index's checks.
    let prior_provenance_hash = prior_hash(&request.manifest_envelope)?;
    let asset_id = AssetId::new(&request.manifest_envelope.file_id);
    let releases = releases(
        &upload,
        &caller,
        &asset_id,
        &request.manifest_envelope,
        &manifest,
    )
    .await?;
    let retention_until = retention_window(&request.manifest_envelope)?
        .map(|asked| crate::store::deadline(now, asked));
    note_a_clock_ahead(&request.manifest_envelope, now);
    let terms = DeleteTerms {
        by: Some(caller.clone()),
        album_retention_secs: retention_secs,
        min_retention_secs: upload.policy().min_delete_retention_secs(),
    };

    // The bundle's bytes land before the op is applied, and the ordering is deliberate.
    //
    // The authorization doc says a rejection "writes nothing". Read literally that would forbid
    // this, so it is worth being explicit about the reading taken: a blob nothing references is
    // not state any client can observe — it is unreachable by content address (an unreferenced
    // hash answers `404`) and it is precisely what refcount GC exists to collect.
    // What "writes nothing" protects is the asset's *observable* state: no row changes, no
    // provenance record is appended, no sequence number is minted.
    //
    // The alternative order is worse in a way that is not recoverable: applying first would
    // point an asset — and therefore the feed — at bytes the store might never receive, which
    // is a dangling reference that content-address reads would have to answer `410` for.
    // Storing is idempotent, so a replay that reaches here writes nothing new either.
    store(&upload, &provenance, &manifest).await?;
    if let (Some(address), Some(bytes)) = (&metadata_address, &metadata) {
        store(&upload, address, bytes).await?;
    }

    // The owner ledger, before the index is touched (#753): an op the ledger cannot record is
    // refused, so no lifecycle change exists that a rebuild from the blob root would miss. A
    // checkpoint judged stale changes nothing, so it is not in there for a rebuild to weigh again.
    let op_action = wire_action(action);
    if releases.as_ref().is_none_or(|it| it.onto != manifest_hash) {
        attestation
            .append_to_ledger(
                &owner,
                lifecycle_event(&asset_id, op_action, manifest_hash, None, &terms),
                now,
            )
            .await
            .map_err(|error| {
                tracing::error!(
                    %error, %owner, asset = %asset_id,
                    "the owner ledger could not record a lifecycle write; nothing was applied"
                );
                OpRejection::unavailable()
            })?;
    }

    // Invariant 15: what this handler read is decided again in the transaction that writes.
    let authority = WritePrecondition {
        uploader: caller.clone(),
        device,
        album: album.clone(),
        owner: owner.clone(),
        protocol_pin,
        owners_trash,
    };
    let op = LifecycleOp {
        asset_id: asset_id.clone(),
        owner_id: owner.clone(),
        album_id: album,
        action: op_action,
        manifest_hash,
        prior_provenance_hash,
        amk_version: u64::from(request.manifest_envelope.amk_version),
        // The sizes of the bytes this request carried and the store now holds: the feed
        // serves them for a client to budget a fetch by (#1128).
        provenance: OpBlob {
            address: provenance,
            size: manifest.len() as u64,
        },
        original: None,
        metadata: metadata_address
            .zip(metadata.as_ref())
            .map(|(address, bytes)| OpBlob {
                address,
                size: bytes.len() as u64,
            }),
        releases,
        retention_until,
        terms: terms.clone(),
        at: now,
    };
    let outcome = upload
        .index()
        .apply_op_under(op, &authority)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the asset index could not apply a lifecycle write");
            OpRejection::unavailable()
        })?;

    // What the write committed, for the rebuild that has to reproduce its sequence number. A
    // replay records it too: the client is retrying because an answer was lost, which is exactly
    // when this entry may have been lost with it.
    let position = match &outcome {
        OpOutcome::Applied { row, .. } => row.position(),
        OpOutcome::Replayed {
            sync_seq,
            album_seq,
        } => Some(FeedPosition {
            owner: *sync_seq,
            album: *album_seq,
        }),
        _ => None,
    };
    if let Some(position) = position {
        let event = lifecycle_event(&asset_id, op_action, manifest_hash, Some(position), &terms);
        ledger_committed(&attestation, &owner, event, now).await;
    }

    let asset_id = request.manifest_envelope.file_id.clone();
    let action_wire = op_action.as_str().to_owned();
    match outcome {
        OpOutcome::Applied { .. } | OpOutcome::Replayed { .. } => Ok(Json(OpResponse {
            asset_id,
            sync_seq: position
                .ok_or_else(OpRejection::unavailable)?
                .told_to(caller.as_str() == owner.as_str()),
            action: action_wire,
            replayed: matches!(outcome, OpOutcome::Replayed { .. }),
        })),
        OpOutcome::StaleChain { head } => Err(OpRejection::StaleRevival {
            chain_head: head.map(|hash| hash.to_hex()),
            code: error_codes::UPLOAD_STALE_REVIVAL.into(),
        }),
        OpOutcome::AmkRegressed { stored } => Err(OpRejection::invalid(
            error_codes::UPLOAD_AMK_REGRESSED,
            &format!("amk_version regresses against the album's recorded epoch {stored}"),
        )),
        OpOutcome::RetentionElapsed { retention_until } => {
            tracing::info!(%owner, asset = %asset_id, %retention_until, "a trash-restore was refused: the retention window has closed");
            Err(OpRejection::RetentionElapsed {
                retention_elapsed_for: crate::store::seconds_until(now, retention_until),
                code: error_codes::UPLOAD_RETENTION_ELAPSED.into(),
            })
        }
        OpOutcome::Unauthorized(AuthorityFault::DeviceNotAuthorized) => {
            tracing::info!(%caller, "a lifecycle write was refused: its device is no longer in the directory");
            Err(OpRejection::invalid(
                error_codes::UPLOAD_DEVICE_NOT_AUTHORIZED,
                "the manifest names a device this account has not published",
            ))
        }
        OpOutcome::Unauthorized(AuthorityFault::AlbumNotWritable) => {
            tracing::info!(%caller, "a lifecycle write was refused: write capability was withdrawn");
            Err(OpRejection::album_access_denied())
        }
        OpOutcome::NotFound => {
            tracing::info!(%owner, asset = %asset_id, "a lifecycle write was refused: not this album's asset");
            Err(OpRejection::album_access_denied())
        }
    }
}

/// What the record `bytes` releases of `asset`'s chain, when it is a checkpoint; judged before
/// anything of the op is stored or ledgered.
///
/// This is the one lifecycle write whose signature the server checks: it is asked to let go of
/// signed records, which no later reader could take back. An asset or a row that is not there, or
/// a checkpoint the row already holds, is left for the index to answer.
async fn releases(
    upload: &UploadContext,
    caller: &UserId,
    asset: &AssetId,
    envelope: &ManifestEnvelope,
    bytes: &[u8],
) -> Result<Option<Released>, OpRejection> {
    let carries = crate::ledger::manifest::parse(bytes)
        .is_ok_and(|manifest| manifest.core.checkpoint.is_some());
    if !carries {
        return Ok(None);
    }
    let unavailable = |error: &dyn std::fmt::Display| {
        tracing::error!(%error, %asset, "a checkpoint could not be judged");
        OpRejection::unavailable()
    };
    let directory = upload
        .authority()
        .device_directory(caller)
        .await
        .map_err(|error| unavailable(&error))?;
    let manifest =
        crate::upload::signer::check_signed_manifest(bytes, envelope, caller, directory.as_ref())
            .map_err(|reject| {
                tracing::info!(%caller, %asset, reason = reject.as_str(), "a checkpoint was refused: its signer is not verified");
                OpRejection::from_gate(reject.gate())
            })?;
    let Some(checkpoint) = &manifest.core.checkpoint else {
        return Ok(None);
    };
    let row = upload
        .index()
        .read(asset)
        .await
        .map_err(|error| unavailable(&error))?;
    let address = parse_address(&hash_bytes(bytes).to_hex())?;
    let Some(row) = row.filter(|row| !row.chain().any(|held| *held == address)) else {
        return Ok(None);
    };
    match checkpoint::judge(upload, &row, &manifest, checkpoint)
        .await
        .map_err(|error| unavailable(&error))?
    {
        Verdict::Releases(released) => Ok(Some(released)),
        // Judged against itself, which is no head it can extend: the index answers with the head
        // it holds, or that it has applied this record before.
        Verdict::Stale => Ok(Some(Released {
            onto: hash_bytes(bytes),
            records: Vec::new(),
            missed: Vec::new(),
        })),
        Verdict::Refused(reason) => {
            tracing::info!(%caller, %asset, reason, "a checkpoint was refused");
            Err(OpRejection::invalid(
                error_codes::UPLOAD_ENVELOPE_MISMATCH,
                &format!("the checkpoint may not stand for the records it names: {reason}"),
            ))
        }
    }
}

/// Put `bytes` at `address`, mapping a store failure onto the surface's `503`.
async fn store(
    upload: &UploadContext,
    address: &ContentAddress,
    bytes: &[u8],
) -> Result<(), OpRejection> {
    upload
        .blobs()
        .put(address, bytes)
        .await
        .map(|_| ())
        .map_err(|error| {
            tracing::error!(%error, %address, "the blob store could not hold a lifecycle bundle");
            OpRejection::unavailable()
        })
}

/// The owner-ledger entry for a lifecycle op: before the index call `sync_seq` is `None`, and
/// once the index has answered it is the position the op holds.
fn lifecycle_event(
    asset_id: &AssetId,
    action: OpAction,
    manifest_hash: Hash32,
    position: Option<FeedPosition>,
    terms: &DeleteTerms,
) -> LedgerEvent {
    LedgerEvent::Lifecycle {
        asset_id: asset_id.as_str().to_owned(),
        action: action.as_str().to_owned(),
        manifest_hash: Some(manifest_hash),
        sync_seq: position.map(|position| position.owner),
        album_seq: position.map(|position| position.album),
        terms: (action == OpAction::Delete).then(|| terms.clone()),
    }
}

/// Append the entry that carries the sequence number an applied (or replayed) op holds.
///
/// Best-effort, as finalization's `indexed` entry is: the op has committed and the client is
/// about to be told so. A lost entry leaves the op's first entry unresolved, and a rebuild
/// replays it through the index's own replay key (the manifest hash) and cannot prove the
/// sequence number, which it handles like a lost tail.
async fn ledger_committed(
    attestation: &AttestationContext,
    owner: &OwnerId,
    event: LedgerEvent,
    now: jiff::Timestamp,
) {
    if let Err(error) = attestation
        .append_to_ledger(owner, event.clone(), now)
        .await
    {
        tracing::error!(
            %error, %owner, ?event,
            "the owner ledger could not record a lifecycle write that committed; \
             a rebuild will not be able to prove this owner's sequence"
        );
    }
}

/// Decode one base64 member of the bundle.
fn decode(encoded: &str, field: &'static str) -> Result<Vec<u8>, OpRejection> {
    BASE64.decode(encoded).map_err(|error| {
        OpRejection::invalid(
            error_codes::UPLOAD_MALFORMED_REQUEST,
            &format!("{field} is not base64: {error}"),
        )
    })
}

/// Parse a hex digest into a content address.
fn parse_address(hex: &str) -> Result<ContentAddress, OpRejection> {
    ContentAddress::parse(hex).map_err(|error| {
        // Unreachable: every hex here is one the server just computed.
        tracing::error!(%error, "a computed digest is not a content address");
        OpRejection::unavailable()
    })
}

/// The retention window the manifest asks for: from its own timestamp to its `retention_until`.
///
/// Read from the *envelope*, never from a server policy, so no configuration shortens it. The
/// server's minimum may lengthen it ([`DeleteTerms::deadline`]). An
/// unparseable value is a refusal rather than an absence: absent means "never purge", so silently
/// turning a malformed instant into `None` would be the safe-looking mistake that hides a client
/// bug forever.
fn retention_window(
    envelope: &ManifestEnvelope,
) -> Result<Option<jiff::SignedDuration>, OpRejection> {
    let Some(until) = &envelope.retention_until else {
        return Ok(None);
    };
    capsule_core::crypto::provenance::retention_window(&envelope.timestamp, until)
        .map(Some)
        .map_err(|error| {
            OpRejection::invalid(
                error_codes::UPLOAD_ENVELOPE_MISMATCH,
                &format!("retention_until is not an RFC 3339 instant: {error}"),
            )
        })
}

/// Say so when the client's clock is ahead of this server's. It changes nothing: a retention window
/// is counted from the receipt.
fn note_a_clock_ahead(envelope: &ManifestEnvelope, now: jiff::Timestamp) {
    if let Ok(signed) = envelope.timestamp.parse::<jiff::Timestamp>()
        && signed > now
    {
        tracing::debug!(
            asset = %envelope.file_id,
            %signed,
            %now,
            "a lifecycle record is dated ahead of this server's clock; the receipt decides"
        );
    }
}

/// The manifest's declared predecessor, parsed.
fn prior_hash(envelope: &ManifestEnvelope) -> Result<Option<Hash32>, OpRejection> {
    match &envelope.prior_provenance_hash {
        None => Ok(None),
        Some(hex) => Hash32::from_hex(hex).map(Some).map_err(|_| {
            OpRejection::invalid(
                error_codes::UPLOAD_ENVELOPE_MISMATCH,
                "prior_provenance_hash is not a 32-byte hex digest",
            )
        }),
    }
}

/// Map core's action onto the index's closed set.
///
/// Total because [`check_op`] has already refused the two that move bytes; the arm is a panic
/// rather than a fallback so that adding an action to core's enum without deciding what this
/// surface does with it fails loudly instead of silently becoming a metadata update.
fn wire_action(action: capsule_core::crypto::provenance::Action) -> OpAction {
    use capsule_core::crypto::provenance::Action;
    match action {
        Action::Delete => OpAction::Delete,
        Action::TrashRestore => OpAction::TrashRestore,
        Action::MetadataUpdate => OpAction::MetadataUpdate,
        Action::DerivativeAdd | Action::DerivativeReplace => OpAction::Derivative,
        Action::Create | Action::Replace => {
            unreachable!("check_op refuses the byte-moving actions before this point")
        }
    }
}

impl OpRejection {
    /// A structural refusal with its code.
    fn invalid(code: &'static str, detail: &str) -> Self {
        Self::Invalid {
            detail: detail.to_owned(),
            code: code.into(),
        }
    }

    /// The album is not writable, or the asset is not this album's.
    fn album_access_denied() -> Self {
        Self::AlbumAccessDenied {
            code: error_codes::UPLOAD_ALBUM_ACCESS_DENIED.into(),
        }
    }

    /// A collaborator could not answer.
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::UPLOAD_UNAVAILABLE.into(),
        }
    }

    /// Map the gate's verdict onto this surface's taxonomy.
    fn from_gate(reject: GateReject) -> Self {
        let invalid = |code, detail: &str| Self::invalid(code, detail);
        match reject {
            GateReject::ProtocolMalformed => invalid(
                error_codes::UPLOAD_MALFORMED_REQUEST,
                "protocol_version is not a YYYY-MM-DD date",
            ),
            GateReject::ProtocolOutOfRange => Self::ProtocolUnsupported {
                protocol_min: String::new(),
                protocol_max: String::new(),
                code: error_codes::PROTOCOL_VERSION_UNSUPPORTED.into(),
            },
            GateReject::UnknownCryptoSuite => invalid(
                error_codes::UPLOAD_UNKNOWN_CRYPTO_SUITE,
                "crypto_suite_id is not in this server's inventory",
            ),
            GateReject::AlbumPinMismatch => invalid(
                error_codes::UPLOAD_ENVELOPE_MISMATCH,
                "the album's pinned protocol_version is not the one this manifest was written under",
            ),
            GateReject::DeviceNotAuthorized => invalid(
                error_codes::UPLOAD_DEVICE_NOT_AUTHORIZED,
                "the manifest predates the device's admission to the directory",
            ),
            GateReject::TimestampOutOfRange => invalid(
                error_codes::UPLOAD_ENVELOPE_MISMATCH,
                "the manifest timestamp is unparseable or grossly drifted",
            ),
            GateReject::ActionNotAllowed
            | GateReject::ReplaceDoesNotChain
            | GateReject::ReplaceIncomplete(_) => invalid(
                error_codes::UPLOAD_INVALID_ACTION,
                "that action moves blob bytes and is therefore an upload, not a lifecycle op",
            ),
            GateReject::EnvelopeMismatch(field) => invalid(
                error_codes::UPLOAD_ENVELOPE_MISMATCH,
                &format!("{field} is not the shape its schema fixes"),
            ),
            // Reachable only from `check_create`, which reads a top-level blob declaration this
            // surface does not carry. Mapped rather than unwrapped so the match stays total.
            GateReject::InvalidHash
            | GateReject::InvalidSize
            | GateReject::FileTooLarge
            | GateReject::UnsupportedContentType
            | GateReject::UnknownDerivativeFormat(_) => invalid(
                error_codes::UPLOAD_MALFORMED_REQUEST,
                "the manifest is not a well-formed lifecycle bundle",
            ),
            // A checkpoint's: the one record whose signature this surface checks.
            GateReject::SignatureUnverified => invalid(
                error_codes::UPLOAD_ENVELOPE_MISMATCH,
                "the manifest does not verify under its signing device's published key",
            ),
        }
    }
}
