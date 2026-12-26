//! Verify-before-destroy: the client half of storage verification (SSoT:
//! [Storage Verification — Verify Before Destroy]).
//!
//! Before any post-write local cleanup of irreplaceable bytes (releasing a device-owned
//! original, deleting a Move-import source, a streaming-mode release) a client needs facts only
//! the server has, for every blob the asset needs to be served. [`ReleaseCoordinator`] fetches
//! them and hands them to the offline gate ([`capsule_library::library::ReleaseGate`]):
//!
//! 1. **Accountability.** The asset's receipt log, in which every declared blob must have a
//!    [`CustodyReceipt`] that verifies under the pinned attestation keys and matches what the
//!    client sent.
//! 2. **Durability, re-read.** `POST /storage/verify` with `deep`, asked only after the
//!    receipts were in hand, so the check is always later than the custody it confirms.
//!
//! Beside the gate, [`StorageVerifyClient::verify_signed`] asks for the verdict in its **signed**
//! form, bound to a client nonce and verified under the same pinned attestation keys, so a
//! client can keep the server's own statement of what it holds — or has lost — as evidence.
//!
//! A verdict is a point-in-time fact: a [`CustodyVerifier`] answers from it for the **60-second
//! re-verify window** and refuses afterwards. Callers with many assets resolve and release one
//! [`custody_batches`] batch at a time. Anything short of a release keeps the local copy.
//!
//! [Storage Verification — Verify Before Destroy]: https://docs/design/transfer/durability/#verify-before-destroy

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use capsule_core::crypto::attestation_keys::{AttestationKeyEntry, AttestationKeyHistory};
use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::keys::HybridVerifyingKey;
use capsule_core::crypto::primitives::PROTOCOL_VERSION;
use capsule_core::crypto::storage_attestation::{
    ATTESTATION_NONCE_LEN, AttestationNonce, AttestationRejection, DeclaredAsset,
    StorageAttestation, verify_storage_attestation,
};
use capsule_library::library::{
    BlobRole, BlobVerdict, CustodyReceipt, DeepResult, ReceiptExpectations, StorageVerdict,
    StorageVerifier, VerifierError, release_blobs, verify_receipt,
};
use capsule_library::lifecycle::{AssetState, UploadBundle};
use tracing::{debug, instrument, warn};
use uuid::Uuid;

use crate::auth::AuthError;
use crate::client::absent_unless;
use crate::client::wire::{Caller, Failed, Screening, Wire, root_of};
use crate::events::{TransferEvent, TransferEvents, millis};
use crate::net::{LaneRetries, RetryClass, RetryDecision, RetryVerdict};
use crate::rest;
use crate::rest::types::{
    AssetReceiptsResponse, AssetVerifyRequest, AttestationKeysResponse, StorageVerdictResponse,
    StorageVerifyRequest, StorageVerifyResponse,
};
use crate::upload::MAX_SERVER_BACKOFF;

// ─── Errors ───────────────────────────────────────────────────────────────────

/// A failure fetching or decoding a verdict, receipt, or attestation-key document. The gate
/// folds these into a `Retain` decision — a client never destroys on an unresolved fetch.
#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    /// The HTTP request failed on the wire, or the session could not authorize it.
    #[error("storage-verify transport: {0}")]
    Transport(String),
    /// The server answered with a non-success status.
    #[error("storage-verify server status {status}")]
    Status {
        /// The HTTP status code.
        status: u16,
        /// The stable `error.*` code, when the server supplied one.
        code: Option<String>,
    },
    /// The response body was missing a field or otherwise unparsable.
    #[error("malformed storage-verify response: {0}")]
    Malformed(String),
    /// A signed verdict came back and is not evidence for this request: a signature that does
    /// not verify under a pinned attestation key, another request's nonce, or verdicts that
    /// answer a different question.
    #[error("storage attestation rejected: {0}")]
    Attestation(AttestationRejection),
    /// The server will not take this client's writes: its `426`, or a window it advertised
    /// that already refuses this build (issue #674). Update the app.
    #[error(transparent)]
    UpgradeRequired(Box<crate::net::negotiation::UpgradeRequired>),
}

impl VerifyError {
    /// The stable `error.*` code, when one applies.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::Status { code, .. } => code.as_deref(),
            Self::UpgradeRequired(refusal) => Some(refusal.error_code()),
            _ => None,
        }
    }
}

impl From<crate::auth::AuthError> for VerifyError {
    fn from(err: crate::auth::AuthError) -> Self {
        match err {
            crate::auth::AuthError::UpgradeRequired(refusal) => {
                VerifyError::UpgradeRequired(refusal)
            }
            other => VerifyError::Transport(other.to_string()),
        }
    }
}

impl From<Failed> for VerifyError {
    fn from(failed: Failed) -> Self {
        match failed {
            Failed::Session(error) => error.into(),
            Failed::Upgrade(refusal) => Self::UpgradeRequired(Box::new(refusal)),
            Failed::Refused(refusal) => Self::Status {
                status: refusal.status,
                code: refusal.code(),
            },
            Failed::Malformed(detail) => Self::Malformed(detail),
            Failed::Cut(cut) => Self::Transport(cut.to_string()),
            Failed::Transport(detail) => Self::Transport(detail),
        }
    }
}

// ─── Authorized transport ──────────────────────────────────────────────────────

/// A fixed bearer token, for tests and callers that already hold a live token.
#[derive(Debug, Clone)]
pub struct StaticToken(pub String);

/// The authorized transport for the storage-verification and receipt surfaces.
#[derive(Clone)]
pub struct VerifyTransport {
    caller: Caller,
}

impl VerifyTransport {
    /// Build a transport that authorizes through an authenticated SDK session — the
    /// sanctioned production path. `base_url` is the API root, with or without its `/v1`.
    pub fn with_session(session: crate::auth::Session, base_url: impl Into<String>) -> Self {
        Self {
            caller: Caller::with_session(session, &base_url.into()),
        }
    }

    /// Build a transport over a fixed bearer token (tests; callers holding a live token).
    ///
    /// `http` **must** come from [`crate::net::http_builder`] or [`crate::net::http_client`]: a
    /// client built any other way sends no protocol handshake, and every gated route refuses it.
    pub fn with_static_token(
        http: crate::net::HttpClient,
        base_url: impl Into<String>,
        token: StaticToken,
    ) -> Self {
        Self {
            caller: Caller::with_token(http, &base_url.into(), token.0),
        }
    }
}

// ─── Verdicts and receipts ─────────────────────────────

/// One asset to verify: the exact blob hashes the client is relying on.
#[derive(Debug, Clone)]
pub struct AssetQuery {
    /// The asset id.
    pub asset_id: Uuid,
    /// Every blob content address (as `Hash32`) the client relies on.
    pub blob_hashes: Vec<Hash32>,
}

/// The role string the server uses, mapped to the closed core enum (`unknown` and anything
/// unrecognized fall to `Derivative` — the safest bucket, since it does not satisfy the
/// required-blob set the gate re-checks).
fn role_from_str(role: &str) -> BlobRole {
    match role {
        "original" => BlobRole::Original,
        "metadata" => BlobRole::Metadata,
        "provenance" => BlobRole::Provenance,
        _ => BlobRole::Derivative,
    }
}

/// The core verdict an unsigned answer states.
fn verdict_of(wire: StorageVerdictResponse) -> Result<StorageVerdict, VerifyError> {
    let asset_id = Uuid::parse_str(&wire.asset_id)
        .map_err(|e| VerifyError::Malformed(format!("verdict asset_id: {e}")))?;
    let blobs = wire
        .blobs
        .into_iter()
        .map(|b| {
            let hash = Hash32::from_hex(&b.hash)
                .map_err(|_| VerifyError::Malformed(format!("blob hash: {}", b.hash)))?;
            Ok(BlobVerdict {
                hash,
                role: role_from_str(&b.role),
                stored: b.stored,
                indexed: b.indexed,
                retrievable: b.retrievable,
                deep: b
                    .deep
                    .as_option()
                    .map(String::as_str)
                    .map(DeepResult::from_wire),
            })
        })
        .collect::<Result<Vec<_>, VerifyError>>()?;
    Ok(StorageVerdict {
        asset_id,
        durable: wire.durable,
        blobs,
        checked_at: wire.checked_at,
    })
}

/// A signed verdict that verified for the request it answers.
///
/// `cbor` is the attestation exactly as the server signed it — the bytes a client keeps as
/// evidence, beside its custody receipts. `verdicts` is read from the **signed** core, never from
/// the unsigned JSON projection beside it, so nothing a caller acts on was outside the signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedAttestation {
    /// The decoded, verified attestation.
    pub attestation: StorageAttestation,
    /// Its canonical-CBOR bytes, as received.
    pub cbor: Vec<u8>,
    /// The signed verdicts, one per asset asked about, in request order.
    pub verdicts: Vec<StorageVerdict>,
}

/// Read the verdicts out of a verified attestation's signed core.
fn signed_verdicts(attestation: &StorageAttestation) -> Result<Vec<StorageVerdict>, VerifyError> {
    attestation
        .core
        .verdicts
        .iter()
        .map(|asset| {
            let asset_id = Uuid::parse_str(&asset.asset_id)
                .map_err(|e| VerifyError::Malformed(format!("attested asset_id: {e}")))?;
            Ok(StorageVerdict {
                asset_id,
                durable: asset.durable,
                blobs: asset
                    .blobs
                    .iter()
                    .map(|blob| BlobVerdict {
                        hash: blob.hash,
                        role: role_from_str(&blob.role),
                        stored: blob.stored,
                        indexed: blob.indexed,
                        retrievable: blob.retrievable,
                        deep: blob.deep.as_deref().map(DeepResult::from_wire),
                    })
                    .collect(),
                checked_at: attestation.core.checked_at.clone(),
            })
        })
        .collect()
}

// ─── The client ─────────────────────────────────────────────────────────────────

/// The storage-verification + custody-receipt client over an authorized [`VerifyTransport`].
#[derive(Clone)]
pub struct StorageVerifyClient {
    transport: VerifyTransport,
    /// The retries every custody question this client and its clones ask may take while none is
    /// answered, so a server that is down costs a run of many assets one patience and not one each.
    lane: LaneRetries,
    pause: Pause,
    /// Where each wait for the server is published.
    events: TransferEvents,
}

/// Waits between two requests.
type Pause = Arc<dyn Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// The retries custody questions share: twice what one question may take, so that a single
/// question's own cap binds first.
const CUSTODY_RETRIES: u32 = 16;

/// What a failed custody question means for asking it again.
struct Faltered {
    /// Whether one more request may fare better.
    verdict: RetryVerdict,
    /// The wait the server asked for.
    asked: Option<Duration>,
    /// The status and code the server answered with, when it answered.
    answer: Option<(u16, Option<String>)>,
}

impl Faltered {
    fn of(failed: &Failed) -> Self {
        match failed {
            Failed::Refused(refusal) => {
                Self::answered(refusal.status, refusal.code(), refusal.retry_after())
            }
            // The session refreshes its token before the question is sent, and the server may be
            // no more able to answer that.
            Failed::Session(AuthError::RateLimited {
                retry_after_secs,
                code,
            }) => Self::answered(429, code.clone(), Some(*retry_after_secs)),
            Failed::Session(AuthError::Unexpected { status, code, .. }) => {
                Self::answered(*status, code.clone(), None)
            }
            Failed::Cut(_) | Failed::Transport(_) | Failed::Session(AuthError::Network { .. }) => {
                Self::unanswered(RetryVerdict::of_transport())
            }
            Failed::Session(_) | Failed::Upgrade(_) | Failed::Malformed(_) => {
                Self::unanswered(RetryVerdict::Terminal)
            }
        }
    }

    fn answered(status: u16, code: Option<String>, retry_after: Option<u64>) -> Self {
        Self {
            // The server says it does not know the question, so it will not know it later either.
            verdict: if status == 501 {
                RetryVerdict::Terminal
            } else {
                RetryVerdict::of_status(status, false)
            },
            asked: retry_after.map(Duration::from_secs),
            answer: Some((status, code)),
        }
    }

    const fn unanswered(verdict: RetryVerdict) -> Self {
        Self {
            verdict,
            asked: None,
            answer: None,
        }
    }
}

impl StorageVerifyClient {
    /// Build a client over an authorized transport.
    pub fn new(transport: VerifyTransport) -> Self {
        Self {
            transport,
            lane: LaneRetries::new(CUSTODY_RETRIES),
            pause: Arc::new(|wait| Box::pin(tokio::time::sleep(wait))),
            events: TransferEvents::disabled(),
        }
    }

    /// Publish each wait a custody check takes because the server asked for one
    /// ([`TransferEvent::ServerWaiting`]) to `events`.
    #[must_use]
    pub fn with_events(mut self, events: TransferEvents) -> Self {
        self.events = events;
        self
    }

    /// Hand each wait to `waited` instead of taking it.
    #[cfg(test)]
    pub(crate) fn pausing(mut self, waited: impl Fn(Duration) + Send + Sync + 'static) -> Self {
        self.pause = Arc::new(move |wait| {
            waited(wait);
            Box::pin(std::future::ready(()))
        });
        self
    }

    /// Ask a custody question until it is answered, or until its failure is one a later request
    /// cannot change or the retries are spent (transfer/durability.md, V9). It returns the last
    /// failure then, on which every caller keeps the local copy.
    async fn until_answered<T, A, F>(&self, ask: A) -> Result<T, VerifyError>
    where
        A: Fn() -> F,
        F: Future<Output = Result<T, Failed>>,
    {
        let mut engine = RetryClass::BulkTransfer.engine();
        loop {
            let failed = match ask().await {
                Ok(answer) => {
                    self.lane.record_success();
                    return Ok(answer);
                }
                Err(failed) => failed,
            };
            let Faltered {
                verdict,
                asked,
                answer,
            } = Faltered::of(&failed);
            let error = VerifyError::from(failed);
            if !verdict.permits_retry() {
                return Err(error);
            }
            let asked = asked.map(|wait| wait.min(MAX_SERVER_BACKOFF));
            let RetryDecision::Retry { after } = engine.next_backoff(asked) else {
                return Err(error);
            };
            if !self.lane.try_spend() {
                return Err(error);
            }
            warn!(
                %error,
                retry = engine.attempts(),
                ?after,
                "custody: the server did not answer the check; asking again"
            );
            if let Some((status, code)) = answer {
                self.events.emit(|| TransferEvent::ServerWaiting {
                    blob: None,
                    status,
                    code,
                    wait_ms: millis(after),
                });
            }
            (self.pause)(after).await;
        }
    }

    /// [`verify`](Self::verify) for a custody check: asked again while the server cannot answer.
    pub(crate) async fn verify_custody(
        &self,
        assets: &[AssetQuery],
        deep: bool,
    ) -> Result<Vec<StorageVerdict>, VerifyError> {
        let wire = self
            .until_answered(|| self.post_verify(assets, deep, None))
            .await?;
        wire.verdicts.into_iter().map(verdict_of).collect()
    }

    /// [`fetch_asset_receipts`](Self::fetch_asset_receipts) for a custody check: asked again while
    /// the server cannot answer.
    pub(crate) async fn custody_receipts(
        &self,
        asset_id: Uuid,
    ) -> Result<Vec<CustodyReceipt>, VerifyError> {
        receipts_of(&self.until_answered(|| self.get_receipts(asset_id)).await?)
    }

    /// `POST /storage/verify`: confirm each asset's declared blobs are stored, indexed, and
    /// retrievable. `deep` also has the server re-read and re-hash them, charged by the byte to
    /// the account's budget; a release needs it.
    #[instrument(skip_all, fields(assets = assets.len(), deep))]
    pub async fn verify(
        &self,
        assets: &[AssetQuery],
        deep: bool,
    ) -> Result<Vec<StorageVerdict>, VerifyError> {
        let wire = self.post_verify(assets, deep, None).await?;
        wire.verdicts.into_iter().map(verdict_of).collect()
    }

    /// `POST /storage/verify` for the **signed** verdict, bound to `nonce`, verified under
    /// `pinned_keys` (the published attestation-key history).
    ///
    /// Returns the attestation only when its signature verifies, it carries `nonce`, and its
    /// verdicts answer exactly `assets` — the same assets and declared hashes, in order. Anything
    /// else is [`VerifyError::Attestation`]; a response with no attestation at all is
    /// [`VerifyError::Malformed`]. The server prices a signed request like `deep`, so a spent
    /// budget is [`VerifyError::Status`] with `429` and `error.storage.deep_rate_limited`.
    ///
    /// `nonce` must be fresh per request — [`ReleaseCoordinator::fetch_verified_attestation`]
    /// draws one — or a replayed answer to an earlier request would verify.
    #[instrument(skip_all, fields(assets = assets.len(), deep))]
    pub async fn verify_signed(
        &self,
        assets: &[AssetQuery],
        deep: bool,
        nonce: &AttestationNonce,
        pinned_keys: &[HybridVerifyingKey],
    ) -> Result<VerifiedAttestation, VerifyError> {
        let wire = self.post_verify(assets, deep, Some(nonce)).await?;
        let encoded = wire.attestation.as_option().ok_or_else(|| {
            VerifyError::Malformed("a signed verdict was asked for and none came back".into())
        })?;
        let cbor = base64::engine::general_purpose::STANDARD
            .decode(encoded.as_bytes())
            .map_err(|e| VerifyError::Malformed(format!("attestation base64: {e}")))?;
        let attestation = StorageAttestation::from_canonical_cbor(&cbor)
            .map_err(|e| VerifyError::Malformed(format!("attestation cbor: {e}")))?;

        let declared: Vec<DeclaredAsset> = assets
            .iter()
            .map(|asset| DeclaredAsset {
                asset_id: asset.asset_id.to_string(),
                blob_hashes: asset.blob_hashes.clone(),
            })
            .collect();
        verify_storage_attestation(&attestation, pinned_keys, nonce, &declared).map_err(
            |rejection| {
                warn!(%rejection, "a storage attestation did not verify");
                VerifyError::Attestation(rejection)
            },
        )?;
        let verdicts = signed_verdicts(&attestation)?;
        debug!(
            key_id = %attestation.core.server_key_id,
            checked_at = %attestation.core.checked_at,
            "storage attestation verified"
        );
        Ok(VerifiedAttestation {
            attestation,
            cbor,
            verdicts,
        })
    }

    /// The one `POST /storage/verify` both forms send.
    async fn post_verify(
        &self,
        assets: &[AssetQuery],
        deep: bool,
        nonce: Option<&AttestationNonce>,
    ) -> Result<StorageVerifyResponse, Failed> {
        let body = StorageVerifyRequest {
            assets: assets
                .iter()
                .map(|a| AssetVerifyRequest {
                    asset_id: a.asset_id.to_string(),
                    blob_hashes: a.blob_hashes.iter().map(Hash32::to_hex).collect(),
                })
                .collect(),
            deep: Some(deep),
            attestation_nonce: absent_unless(
                nonce.map(|nonce| Hash32::from_bytes(*nonce).to_hex()),
            ),
        };
        let answer = self
            .transport
            .caller
            .call(|client| {
                let body = body.clone();
                async move {
                    client
                        .verify_storage(
                            rest::VerifyStorageParamsRequired {
                                x_capsule_protocol: PROTOCOL_VERSION.into(),
                            },
                            body,
                        )
                        .await
                }
            })
            .await?;
        Ok(answer.into_inner())
    }

    /// `GET /upload/{id}/receipt`: the session-window custody-receipt fetch (pairs with lost-ACK
    /// recovery). Returns the decoded, signed receipt — verify it with
    /// [`capsule_library::library::verify_receipt`] before trusting it.
    ///
    /// The server serves the receipt as `application/cbor`: the body **is** the signed canonical
    /// encoding, so it is decoded from the bytes as they arrived and never round-trips through
    /// a JSON or base64 projection that could hand the verifier bytes the signature does not
    /// cover.
    #[instrument(skip_all, fields(%upload_id))]
    pub async fn fetch_receipt(&self, upload_id: Uuid) -> Result<CustodyReceipt, VerifyError> {
        let bytes = self
            .transport
            .caller
            .call(|client| async move {
                client
                    .get_upload_receipt(
                        upload_id.to_string(),
                        rest::GetUploadReceiptParamsRequired {
                            x_capsule_protocol: PROTOCOL_VERSION.into(),
                        },
                    )
                    .await
            })
            .await?
            .into_inner();
        debug!(len = bytes.len(), "custody receipt bytes received");
        decode_receipt_cbor(&bytes)
    }

    /// `GET /assets/{asset_id}/receipts`: the durable, permanent receipt log for an asset, in
    /// chain order. Each is signed — verify before trusting.
    #[instrument(skip_all, fields(%asset_id))]
    pub async fn fetch_asset_receipts(
        &self,
        asset_id: Uuid,
    ) -> Result<Vec<CustodyReceipt>, VerifyError> {
        receipts_of(&self.get_receipts(asset_id).await?)
    }

    /// The one `GET /assets/{asset_id}/receipts` both forms send.
    async fn get_receipts(&self, asset_id: Uuid) -> Result<AssetReceiptsResponse, Failed> {
        let answer = self
            .transport
            .caller
            .call(|client| async move {
                client
                    .get_asset_receipts(
                        asset_id.to_string(),
                        rest::GetAssetReceiptsParamsRequired {
                            x_capsule_protocol: PROTOCOL_VERSION.into(),
                        },
                    )
                    .await
            })
            .await?;
        Ok(answer.into_inner())
    }

    /// Fetch the server's published attestation-key history from
    /// `GET {origin}/.well-known/capsule/attestation-keys`. This only fetches: the caller checks
    /// the result against the history it pinned for the server before trusting it
    /// (`capsule_library::library::pin_attestation_keys` — TOFU on first contact, and after it
    /// only keys a pinned key signed in). Every published key is returned so a receipt's `server_key_id` resolves against the whole
    /// history — a pre-rotation receipt still verifies.
    ///
    /// The record lives at the **origin** (RFC 8615), not under `/v1`.
    #[instrument(skip_all)]
    pub async fn fetch_attestation_keys(&self) -> Result<AttestationKeyHistory, VerifyError> {
        let wire = self
            .transport
            .caller
            .call(|client| async move { client.attestation_keys().await })
            .await?
            .into_inner();
        history_from_wire(wire)
    }
}

/// Fetch the key history of the server at `base_url` without a session: the record is public.
///
/// # Errors
///
/// As [`StorageVerifyClient::fetch_attestation_keys`].
#[instrument]
pub async fn published_attestation_keys(
    base_url: &str,
) -> Result<AttestationKeyHistory, VerifyError> {
    let http = crate::net::http_client().map_err(|e| VerifyError::Transport(e.to_string()))?;
    let wire = Wire::open(http, &root_of(base_url), Screening::Writes, None)?;
    let answer = Box::pin(wire.client().attestation_keys()).await;
    history_from_wire(wire.read(answer)?.into_inner())
}

fn history_from_wire(wire: AttestationKeysResponse) -> Result<AttestationKeyHistory, VerifyError> {
    let decode = |text: &str| {
        base64::engine::general_purpose::STANDARD
            .decode(text.as_bytes())
            .map_err(|e| VerifyError::Malformed(format!("attestation key base64: {e}")))
    };
    let keys = wire
        .keys
        .into_iter()
        .map(|k| {
            // A succession that does not decode vouches for nothing, exactly as an absent
            // one does. Refusing the whole record would lose the keys already pinned.
            let succession = k
                .succession
                .as_option()
                .and_then(|text| decode(text).ok())
                .and_then(|bytes| capsule_core::cbor::from_slice(&bytes).ok());
            Ok(AttestationKeyEntry {
                key: HybridVerifyingKey::from_bytes(&decode(&k.public)?)
                    .map_err(|e| VerifyError::Malformed(format!("attestation key: {e}")))?,
                active_from: k.active_from,
                succession,
            })
        })
        .collect::<Result<_, VerifyError>>()?;
    Ok(AttestationKeyHistory {
        server_id: wire.server_id,
        keys,
    })
}

/// The receipts an asset's log holds, in chain order.
fn receipts_of(wire: &AssetReceiptsResponse) -> Result<Vec<CustodyReceipt>, VerifyError> {
    wire.receipts
        .iter()
        .map(|r| decode_receipt_b64(&r.receipt_cbor))
        .collect()
}

/// Decode a receipt carried as base64 inside a JSON document (the asset-receipts chain).
fn decode_receipt_b64(b64: &str) -> Result<CustodyReceipt, VerifyError> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .map_err(|e| VerifyError::Malformed(format!("receipt base64: {e}")))?;
    decode_receipt_cbor(&bytes)
}

/// Decode the signed canonical-CBOR receipt bytes.
fn decode_receipt_cbor(bytes: &[u8]) -> Result<CustodyReceipt, VerifyError> {
    CustodyReceipt::from_canonical_cbor(bytes)
        .map_err(|e| VerifyError::Malformed(format!("receipt cbor: {e}")))
}

// ─── The 60-second re-verify window + release coordination ─────────────────────

/// The client's clock, injected so the re-verify window is deterministic under test.
pub trait ReleaseClock: Send + Sync {
    /// The current UNIX time in seconds.
    fn now_unix(&self) -> i64;
}

/// The wall clock (`jiff::Timestamp::now`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl ReleaseClock for SystemClock {
    fn now_unix(&self) -> i64 {
        jiff::Timestamp::now().as_second()
    }
}

/// The default re-verify window: a verdict older than this is re-fetched before any release
/// (SSoT: Storage Verification — "the client re-verifies if more than a bounded interval,
/// default 60 s, elapses between verdict and release").
pub const DEFAULT_REVERIFY_WINDOW_SECS: i64 = 60;

/// The most assets one `POST /storage/verify` may name (the server's own cap).
pub const MAX_ASSETS_PER_VERIFY: usize = 100;

/// The most declared bytes one deep request asks the server to re-read, unless one asset alone
/// is larger: 256 MiB. It bounds how long the server reads before it answers, and so how old the
/// first asset's verdict is by the time the last one's arrives.
pub const MAX_DEEP_BATCH_BYTES: u64 = 256 * 1024 * 1024;

/// Split `items` into runs of at most [`MAX_ASSETS_PER_VERIFY`] whose declared bytes stay within
/// [`MAX_DEEP_BATCH_BYTES`], in order. An item larger than that is a run of its own.
///
/// One run is one deep request, and is what a caller resolves and releases before it resolves
/// the next, so that no verdict waits behind the work of a long batch.
pub fn custody_batches<T>(items: Vec<T>, bytes: impl Fn(&T) -> u64) -> Vec<Vec<T>> {
    let mut batches: Vec<Vec<T>> = Vec::new();
    let mut held = 0_u64;
    for item in items {
        let size = bytes(&item);
        match batches.last_mut() {
            Some(batch)
                if batch.len() < MAX_ASSETS_PER_VERIFY
                    && held.saturating_add(size) <= MAX_DEEP_BATCH_BYTES =>
            {
                held += size;
                batch.push(item);
            }
            _ => {
                held = size;
                batches.push(vec![item]);
            }
        }
    }
    batches
}

/// Fetches the server's facts for the release gate, and bounds how long they may be acted on.
pub struct ReleaseCoordinator<C: ReleaseClock = SystemClock> {
    client: StorageVerifyClient,
    attestation_keys: Vec<HybridVerifyingKey>,
    window_secs: i64,
    clock: Arc<C>,
}

impl ReleaseCoordinator<SystemClock> {
    /// Build a coordinator over the wall clock with the default 60 s window.
    pub fn new(client: StorageVerifyClient, attestation_keys: Vec<HybridVerifyingKey>) -> Self {
        Self::with_clock(
            client,
            attestation_keys,
            DEFAULT_REVERIFY_WINDOW_SECS,
            SystemClock,
        )
    }
}

impl<C: ReleaseClock + 'static> ReleaseCoordinator<C> {
    /// Build a coordinator with an explicit window and clock (tests advance the clock to drive
    /// the re-verify window deterministically).
    pub fn with_clock(
        client: StorageVerifyClient,
        attestation_keys: Vec<HybridVerifyingKey>,
        window_secs: i64,
        clock: C,
    ) -> Self {
        Self {
            client,
            attestation_keys,
            window_secs,
            clock: Arc::new(clock),
        }
    }

    /// A signed durability verdict for `assets`, under a nonce drawn fresh from the OS CSPRNG
    /// and verified under the pinned attestation keys — the evidence form of the verdict
    /// (transfer/durability.md, Signed Storage Attestation). The caller keeps
    /// [`VerifiedAttestation::cbor`] beside the asset's custody receipts.
    ///
    /// Not part of [`resolve_custody`](Self::resolve_custody): the release gate needs a fresh
    /// verdict, not evidence, and a signature spends the account's deep budget too.
    #[instrument(skip_all, fields(assets = assets.len(), deep))]
    pub async fn fetch_verified_attestation(
        &self,
        assets: &[AssetQuery],
        deep: bool,
    ) -> Result<VerifiedAttestation, VerifyError> {
        let nonce = capsule_core::crypto::rng::random_array::<ATTESTATION_NONCE_LEN>();
        self.client
            .verify_signed(assets, deep, &nonce, &self.attestation_keys)
            .await
    }

    /// Fetch the server-side facts the release gate needs for each of `releases`, and hand
    /// them back as a [`CustodyVerifier`] — the production
    /// [`StorageVerifier`] the offline data plane's gate
    /// ([`Workspace::release_move_source`](capsule_library::lifecycle::Workspace::release_move_source))
    /// consults synchronously.
    ///
    /// The receipts come first: the asset's durable log (`GET /assets/{id}/receipts`) must hold
    /// one for every declared blob that verifies under the pinned attestation keys and matches
    /// what the client sent. Then the verdicts, up to [`MAX_ASSETS_PER_VERIFY`] assets to a
    /// request. Assets whose receipts are all in hand are asked about with `deep`, so the server
    /// re-reads bytes it already took custody of; the others get the structural verdict, which
    /// spends no budget and still says whether the server holds them.
    ///
    /// Never fails: a fetch the server cannot answer is asked again with backoff, and one that
    /// still fails is recorded as that asset's fact, which the gate turns into a `Retain`. The
    /// facts are point-in-time and stop answering after the re-verify window, so resolve
    /// immediately before releasing, one [`custody_batches`] batch at a time.
    #[instrument(skip_all, fields(assets = releases.len()))]
    pub async fn resolve_custody(&self, releases: &[HeldRelease]) -> CustodyVerifier {
        let mut receipted = Vec::new();
        let mut unreceipted = Vec::new();
        for release in releases {
            let receipt = self.receipt_log_covers(release).await;
            if receipt == Ok(true) {
                receipted.push((release, receipt));
            } else {
                unreceipted.push((release, receipt));
            }
        }
        let mut facts = HashMap::with_capacity(releases.len());
        for (group, deep) in [(unreceipted, false), (receipted, true)] {
            for batch in custody_batches(group, |(release, _)| release.bytes()) {
                self.resolve_batch(batch, deep, &mut facts).await;
            }
        }
        CustodyVerifier {
            facts,
            window_secs: self.window_secs,
            clock: self.clock.clone(),
        }
    }

    /// Ask for the verdicts of one `batch` and record each asset's facts.
    async fn resolve_batch(
        &self,
        batch: Vec<(&HeldRelease, Result<bool, String>)>,
        deep: bool,
        facts: &mut HashMap<Uuid, CustodyFacts>,
    ) {
        let queries: Vec<AssetQuery> = batch
            .iter()
            .map(|(release, _)| AssetQuery {
                asset_id: release.asset_id,
                blob_hashes: release.blob_hashes(),
            })
            .collect();
        let answer = self
            .client
            .verify_custody(&queries, deep)
            .await
            .map_err(|error| {
                warn!(assets = queries.len(), deep, %error, "custody: verdict fetch failed");
                error.to_string()
            });
        // Read once the answer is in: a re-read of a large original may itself outlast the
        // window, and it is the wait after the answer that the window bounds.
        let fetched_at = self.clock.now_unix();
        for ((release, receipt), query) in batch.into_iter().zip(queries) {
            let verdict = answer.as_ref().map_err(Clone::clone).and_then(|verdicts| {
                verdicts
                    .iter()
                    .find(|verdict| verdict.asset_id == release.asset_id)
                    .cloned()
                    .ok_or_else(|| "the verdict omits the asset asked about".to_owned())
            });
            debug!(
                asset = %release.asset_id,
                deep,
                durable = verdict.as_ref().is_ok_and(|v| v.durable),
                receipts_verified = ?receipt,
                "custody: facts resolved"
            );
            facts.insert(
                release.asset_id,
                CustodyFacts {
                    blob_hashes: query.blob_hashes,
                    verdict,
                    receipt,
                    fetched_at,
                },
            );
        }
    }

    /// Whether the asset's receipt log holds, for every blob `release` declares, a receipt
    /// that verifies under the pinned keys with matching fields. `Err` when the log fetch fails.
    async fn receipt_log_covers(&self, release: &HeldRelease) -> Result<bool, String> {
        let log = self
            .client
            .custody_receipts(release.asset_id)
            .await
            .map_err(|error| {
                warn!(asset = %release.asset_id, %error, "custody: receipt log fetch failed");
                error.to_string()
            })?;
        let now = self.clock.now_unix();
        let missing: Vec<String> = release
            .blobs
            .iter()
            .filter(|expected| {
                !log.iter().any(|receipt| {
                    verify_receipt(receipt, &self.attestation_keys, expected, now).is_ok()
                })
            })
            .map(|expected| expected.ciphertext_hash.to_hex())
            .collect();
        if !missing.is_empty() {
            warn!(
                asset = %release.asset_id,
                ?missing,
                log = log.len(),
                "custody: no verified receipt for every declared blob"
            );
        }
        Ok(missing.is_empty())
    }
}

// ─── The production release-gate verifier ─────────────────────────────────────

/// One asset whose local bytes wait on server custody before they may be released, asked
/// about through [`ReleaseCoordinator::resolve_custody`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldRelease {
    /// The asset.
    pub asset_id: Uuid,
    /// One entry per required blob: what the client sent, matched against the receipt log.
    /// Their `ciphertext_hash`es, in order, are the blobs declared to `/storage/verify`.
    pub blobs: Vec<ReceiptExpectations>,
}

impl HeldRelease {
    /// The blobs a release of `bundle`'s original waits on: the original ciphertext, the sealed
    /// metadata blob when the create binds one, and the signed create itself — in the order
    /// [`release_blobs`] declares them for an asset whose head is still that create.
    #[must_use]
    pub fn for_original(bundle: &UploadBundle) -> Self {
        let mut blobs = vec![ReceiptExpectations {
            ciphertext_hash: bundle.ciphertext_hash,
            size: bundle.ciphertext_size(),
            role: BlobRole::Original,
            envelope_hash: None,
        }];
        if let Some(hash) = bundle.metadata_blob_hash {
            blobs.push(ReceiptExpectations {
                ciphertext_hash: hash,
                size: bundle.metadata_blob.len() as u64,
                role: BlobRole::Metadata,
                envelope_hash: None,
            });
        }
        let manifest = hash_bytes(&bundle.provenance_blob);
        blobs.push(ReceiptExpectations {
            ciphertext_hash: manifest,
            size: bundle.provenance_blob.len() as u64,
            role: BlobRole::Provenance,
            envelope_hash: Some(manifest),
        });
        Self {
            asset_id: bundle.asset_id,
            blobs,
        }
    }

    /// The blobs a release of `asset`'s original waits on, read off its provenance chain
    /// **head** ([`release_blobs`]) — exactly the set the offline gate declares. Unlike
    /// [`for_original`](Self::for_original) it needs no upload bundle, which carries the create
    /// and cannot be built once an edit has replaced the create's metadata blob.
    #[must_use]
    pub fn for_head(asset: &AssetState) -> Self {
        Self {
            asset_id: asset.asset_id,
            blobs: release_blobs(asset),
        }
    }

    /// The declared bytes: what a deep check of this release re-reads.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.blobs.iter().map(|blob| blob.size).sum()
    }

    /// The declared addresses, in order.
    #[must_use]
    pub fn blob_hashes(&self) -> Vec<Hash32> {
        self.blobs.iter().map(|b| b.ciphertext_hash).collect()
    }
}

/// What [`ReleaseCoordinator::resolve_custody`] fetched for one asset. A fetch that failed is
/// kept as its English detail.
#[derive(Debug, Clone)]
struct CustodyFacts {
    blob_hashes: Vec<Hash32>,
    verdict: Result<StorageVerdict, String>,
    receipt: Result<bool, String>,
    /// When the verdict arrived, on the client's clock.
    fetched_at: i64,
}

/// The production [`StorageVerifier`]: server facts resolved over [`StorageVerifyClient`] by
/// [`ReleaseCoordinator::resolve_custody`], answered synchronously to the offline gate.
///
/// It answers only what was resolved. An asset it was not asked about, or the right asset with
/// a different blob set, is a [`VerifierError`] — which the gate turns into a `Retain` — so
/// nothing is ever released on a verdict that answered another question. Nor on an old one: past
/// the re-verify window, or if the clock went back, it answers [`VerifierError::Expired`].
#[derive(Clone)]
pub struct CustodyVerifier {
    facts: HashMap<Uuid, CustodyFacts>,
    window_secs: i64,
    clock: Arc<dyn ReleaseClock>,
}

impl std::fmt::Debug for CustodyVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CustodyVerifier")
            .field("facts", &self.facts)
            .field("window_secs", &self.window_secs)
            .finish_non_exhaustive()
    }
}

impl CustodyVerifier {
    fn facts(
        &self,
        asset_id: Uuid,
        blob_hashes: &[Hash32],
    ) -> Result<&CustodyFacts, VerifierError> {
        match self.facts.get(&asset_id) {
            Some(facts) if facts.blob_hashes == blob_hashes => {
                let age = self.clock.now_unix().saturating_sub(facts.fetched_at);
                if (0..self.window_secs).contains(&age) {
                    Ok(facts)
                } else {
                    warn!(asset = %asset_id, age, "custody: the verdict is too old to act on");
                    Err(VerifierError::Expired)
                }
            }
            Some(_) => Err(VerifierError::Transport(format!(
                "custody for {asset_id} was resolved over a different blob set"
            ))),
            None => Err(VerifierError::Transport(format!(
                "custody for {asset_id} was not resolved"
            ))),
        }
    }
}

impl StorageVerifier for CustodyVerifier {
    fn verify(
        &self,
        asset_id: Uuid,
        blob_hashes: &[Hash32],
    ) -> Result<StorageVerdict, VerifierError> {
        self.facts(asset_id, blob_hashes)?
            .verdict
            .clone()
            .map_err(VerifierError::Transport)
    }

    fn receipt_verified(
        &self,
        asset_id: Uuid,
        blob_hashes: &[Hash32],
    ) -> Result<bool, VerifierError> {
        self.facts(asset_id, blob_hashes)?
            .receipt
            .clone()
            .map_err(VerifierError::Transport)
    }
}

#[cfg(test)]
mod tests;
