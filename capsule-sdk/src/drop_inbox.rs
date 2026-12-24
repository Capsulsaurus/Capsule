//! The drops waiting in the account's inbox: list them (`GET /v1/drops`), fetch one's sealed bytes
//! to review it (`GET /v1/drops/{id}/content`), adopt it as an asset
//! (`POST /v1/drops/{id}/adopt`) or discard it (`DELETE /v1/drops/{id}`).
//!
//! Orchestration only. `capsule-library` opens a drop, checks it and signs the asset it becomes;
//! this module moves what that needs. An adoption moves no bytes: the server keeps the guest's
//! ciphertext as the asset's original.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::primitives::PROTOCOL_VERSION;
use capsule_core::crypto::provenance::ManifestCore;
use capsule_core::drop::{DropDescriptor, UploadLinkId};
use tracing::instrument;

use crate::albums::op_wire::op_envelope;
use crate::auth::Session;
use crate::client::AuthenticatedClient;
use crate::drop_links::{DropLinkError, api_client, refusal};
use crate::fetch::{
    BlobSource, RangeOutcome, RangeSink, StreamedRange, collect_range, fetch_blob_into,
    range_header, session_failure, stream_blob_answer,
};
use crate::rest;

/// One drop waiting for its owner. Everything in it but the times is a guest's word, until the
/// library has opened the drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingDrop {
    /// The server's id for it.
    pub drop_id: String,
    /// The link it arrived through.
    pub link: UploadLinkId,
    /// What its key is bound to.
    pub descriptor: DropDescriptor,
    /// How many sealed bytes the server holds.
    pub size: u64,
    /// When it landed, RFC 3339.
    pub received_at: String,
    /// Whether an adoption holds it. One that was cut short is finished by adopting it again.
    pub adopting: bool,
}

impl WaitingDrop {
    fn read(wire: rest::types::InboxEntryResponse) -> Result<Self, DropLinkError> {
        let bad = DropLinkError::BadAnswer;
        Ok(Self {
            link: UploadLinkId::from_hex(&wire.opaque_id)
                .ok_or(bad("a drop's link id is malformed"))?,
            descriptor: DropDescriptor {
                content_type: wire.content_type,
                plaintext_size: wire.plaintext_size,
                chunk_size: wire.chunk_size,
                nonce_prefix: BASE64
                    .decode(&wire.nonce_prefix)
                    .ok()
                    .and_then(|bytes| bytes.try_into().ok())
                    .ok_or(bad("a drop's nonce prefix is malformed"))?,
                ciphertext_hash: Hash32::from_hex(&wire.ciphertext_hash)
                    .map_err(|_| bad("a drop's hash is malformed"))?,
                kem_ct: BASE64
                    .decode(&wire.kem_ct)
                    .map_err(|_| bad("a drop's sealed key is malformed"))?,
            },
            drop_id: wire.drop_id,
            size: wire.size,
            received_at: wire.received_at,
            adopting: wire.adopting,
        })
    }
}

/// Reads, adopts and discards the drops in the caller's inbox.
pub struct DropInboxClient {
    client: AuthenticatedClient,
    session: Session,
    api_root: String,
}

impl DropInboxClient {
    /// Build a client against the **API root**, as
    /// [`DropLinkClient::new`](crate::drop_links::DropLinkClient::new).
    ///
    /// # Errors
    ///
    /// [`DropLinkError::InvalidBaseUrl`] when `api_base_url` does not parse.
    pub fn new(session: Session, api_base_url: &str) -> Result<Self, DropLinkError> {
        Ok(Self {
            client: api_client(session.clone(), api_base_url)?,
            session,
            api_root: api_base_url.to_owned(),
        })
    }

    /// Every drop in the caller's inbox, oldest first.
    ///
    /// # Errors
    ///
    /// The refusals [`DropLinkError`] names.
    #[instrument(skip(self))]
    pub async fn list(&self) -> Result<Vec<WaitingDrop>, DropLinkError> {
        let drops = self
            .client
            .list_inbox(rest::ListInboxParamsRequired {
                x_capsule_protocol: PROTOCOL_VERSION.into(),
            })
            .await
            .map_err(|error| refusal(error, list_problem))?
            .into_inner()
            .drops;
        tracing::debug!(drops = drops.len(), "inbox listed");
        drops.into_iter().map(WaitingDrop::read).collect()
    }

    /// Fetch `waiting`'s sealed bytes into `sink`, resuming where a connection broke, and check
    /// them against its hash. `sink` holds unverified bytes until this returns `Ok`.
    ///
    /// # Errors
    ///
    /// [`DropLinkError::Content`].
    #[instrument(skip_all, fields(drop_id = %waiting.drop_id, size = waiting.size))]
    pub async fn fetch_into<W: std::io::Write + Send>(
        &self,
        waiting: &WaitingDrop,
        sink: &mut W,
    ) -> Result<(), DropLinkError> {
        let source = DropSource {
            session: &self.session,
            client: self.session.api_client(&self.api_root).map_err(|reason| {
                DropLinkError::InvalidBaseUrl {
                    url: self.api_root.clone(),
                    reason,
                }
            })?,
            drop_id: &waiting.drop_id,
        };
        let hash = waiting.descriptor.ciphertext_hash.to_hex();
        fetch_blob_into(&source, &hash, waiting.size, sink)
            .await
            .map_err(DropLinkError::Content)
    }

    /// Have the server make `waiting` the original of the asset whose signed create is `core`.
    /// Repeating it with the same create changes nothing.
    ///
    /// # Errors
    ///
    /// The refusals [`DropLinkError`] names. The drop then stays in the inbox.
    #[instrument(skip_all, fields(drop_id = %waiting.drop_id, asset_id = %core.file_id))]
    pub async fn adopt(
        &self,
        waiting: &WaitingDrop,
        core: &ManifestCore,
    ) -> Result<(), DropLinkError> {
        let envelope = op_envelope(core);
        self.client
            .adopt_drop(
                waiting.drop_id.clone(),
                rest::AdoptDropParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
                rest::types::AdoptRequest {
                    album_id: core.album_id.to_string(),
                    asset_id: core.file_id.to_string(),
                    size: waiting.size,
                    hash: core.ciphertext_hash.to_hex(),
                    content_type: waiting.descriptor.content_type.clone(),
                    crypto_suite_id: core.crypto_suite_id,
                    protocol_version: core.protocol_version.clone(),
                    key_mode: envelope.key_mode.clone(),
                    manifest_envelope: envelope,
                },
            )
            .await
            .map_err(|error| refusal(error, adopt_problem))?;
        tracing::info!("the server adopted the drop");
        Ok(())
    }

    /// Discard the drop `drop_id`. Its bytes are gone for good.
    ///
    /// # Errors
    ///
    /// The refusals [`DropLinkError`] names, a drop that is not in the inbox among them.
    #[instrument(skip(self))]
    pub async fn discard(&self, drop_id: &str) -> Result<(), DropLinkError> {
        self.client
            .discard_drop(
                drop_id.to_owned(),
                rest::DiscardDropParamsRequired {
                    x_capsule_protocol: PROTOCOL_VERSION.into(),
                },
            )
            .await
            .map_err(|error| refusal(error, discard_problem))?;
        tracing::info!("the drop is discarded");
        Ok(())
    }
}

/// One waiting drop's bytes as the ranged fetcher reads them. The hash it is asked for is the
/// drop's own, which the fetcher checks the bytes against.
struct DropSource<'a> {
    session: &'a Session,
    client: rest::Client,
    drop_id: &'a str,
}

impl BlobSource for DropSource<'_> {
    async fn get_range(&self, hash: &str, start: u64, max_len: Option<u64>) -> RangeOutcome {
        collect_range(self, hash, start, max_len).await
    }

    async fn stream_range(
        &self,
        _hash: &str,
        start: u64,
        max_len: Option<u64>,
        sink: &mut RangeSink<'_>,
    ) -> StreamedRange {
        let range = range_header(start, max_len);
        let answer = self
            .session
            .call(&self.client, crate::auth::token_refused, |client| {
                let params = rest::GetDropContentParams {
                    range: Some(range.clone()),
                    ..rest::GetDropContentParams::from(rest::GetDropContentParamsRequired {
                        x_capsule_protocol: PROTOCOL_VERSION.into(),
                    })
                };
                let drop_id = self.drop_id.to_owned();
                async move { client.get_drop_content_stream(drop_id, params).await }
            })
            .await;
        match answer {
            Ok(answer) => stream_blob_answer(answer, start, sink).await,
            Err(error) => session_failure(&error),
        }
    }
}

fn list_problem(error: rest::ListInboxError) -> Box<rest::types::CodedProblem> {
    use rest::ListInboxError as Refusal;
    match error {
        Refusal::Status400(problem)
        | Refusal::Status401(problem)
        | Refusal::Status403(problem)
        | Refusal::Status413(problem)
        | Refusal::Status503(problem) => problem,
    }
}

fn adopt_problem(error: rest::AdoptDropError) -> Box<rest::types::CodedProblem> {
    use rest::AdoptDropError as Refusal;
    match error {
        Refusal::Status400(problem)
        | Refusal::Status401(problem)
        | Refusal::Status403(problem)
        | Refusal::Status404(problem)
        | Refusal::Status408(problem)
        | Refusal::Status413(problem)
        | Refusal::Status415(problem)
        | Refusal::Status422(problem)
        | Refusal::Status425(problem)
        | Refusal::Status426(problem)
        | Refusal::Status503(problem) => problem,
    }
}

fn discard_problem(error: rest::DiscardDropError) -> Box<rest::types::CodedProblem> {
    use rest::DiscardDropError as Refusal;
    match error {
        Refusal::Status400(problem)
        | Refusal::Status401(problem)
        | Refusal::Status403(problem)
        | Refusal::Status404(problem)
        | Refusal::Status413(problem)
        | Refusal::Status425(problem)
        | Refusal::Status426(problem)
        | Refusal::Status503(problem) => problem,
    }
}
