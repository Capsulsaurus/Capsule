//! Sending a file through somebody's upload link, with nothing but its URL: the native twin of the
//! browser's upload page.
//!
//! The file is sealed on this device by [`capsule_core::drop::seal_drop_from`]; this module opens
//! the link's session, sends the sealed bytes in chunks and waits for the server's word that they
//! are in the owner's inbox. The requests carry no session, even to the server the sender is
//! signed in to: a guest has no account, and the owner learns of none.

use std::io::{Read, Seek, SeekFrom};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::hash::hash_bytes;
use capsule_core::drop::{DropDescriptor, GuestFragment, PassphraseVerifier, UploadLinkId};
use capsule_i18n::error_codes;
use jiff::Timestamp;
use tracing::instrument;

use crate::auth::retry_after_of;
use crate::client::describe_error;
use crate::net::{RetryClass, RetryDecision, RetryEngine, RetryVerdict, Sleeper, TokioSleeper};
use crate::rest;
use crate::upload::{FinalizePoll, MAX_SERVER_BACKOFF};

/// How many bytes one request carries: whole 4 KiB blocks, as every chunk but the last must.
const CHUNK: usize = 4 * 1024 * 1024;

/// The longest wait a server may ask for before a file's first byte is sent. The sender is a person
/// who is told at once that the link takes nothing for now, rather than left with a silent program.
const LONGEST_OPEN_WAIT: Duration = Duration::from_secs(30);

/// The longest wait the sender is not told about: past it, a program that says nothing looks stuck.
pub const ANNOUNCED_WAIT: Duration = Duration::from_secs(30);

/// Told of each wait over [`ANNOUNCED_WAIT`] as it begins: how long it is, and the failure behind it.
pub type WaitNotice = Box<dyn Fn(Duration, &GuestError) + Send + Sync>;

/// How far a proof may be from the server's clock (design/web-upload W2).
const PROOF_WINDOW: Duration = Duration::from_mins(5);

/// Why a file was not sent.
#[derive(Debug, thiserror::Error)]
pub enum GuestError {
    /// The text is not an upload link's URL, or lost its end.
    #[error("not a complete upload link")]
    NotALink,
    /// The link takes no files: it never existed, ended, or was revoked. The server does not say
    /// which.
    #[error("the server has no such upload link")]
    NotFound,
    /// The server refused, or could not answer.
    #[error("the server answered {status}")]
    Refused {
        /// The HTTP status; 0 for a drop the server took and then would not file.
        status: u16,
        /// The server's stable `error.*` code, when it sent one.
        code: Option<String>,
    },
    /// The request did not complete.
    #[error("the upload did not complete: {0}")]
    Transport(String),
    /// Every byte was sent, and the server did not say in time that it filed them.
    #[error("the server has the file and has not confirmed it")]
    Unconfirmed,
    /// The sealed file could not be read.
    #[error("could not read the sealed file: {0}")]
    Read(#[from] std::io::Error),
}

impl GuestError {
    /// The stable `error.*` catalog code a client localizes, when the server sent one.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::Refused { code, .. } => code.as_deref(),
            _ => None,
        }
    }
}

/// A request that failed, and what the answer says about asking again.
#[derive(Debug)]
struct Failed {
    error: GuestError,
    verdict: RetryVerdict,
    /// The wait the server asked for.
    after: Option<Duration>,
    /// Whether the server itself answered, with a refusal its contract declares.
    declared: bool,
}

/// The retries of one step, by the class it declares (design/networking-adverse, Retry Policy
/// Classes).
struct Retries<'a, S> {
    engine: RetryEngine,
    sleeper: &'a S,
    notice: Option<&'a WaitNotice>,
}

impl<S: Sleeper> Retries<'_, S> {
    /// Wait before asking again after `failed`, or return its error when it is final or the class
    /// gives up.
    async fn wait(&mut self, failed: Failed) -> Result<(), GuestError> {
        if !failed.verdict.permits_retry() {
            return Err(failed.error);
        }
        let asked = failed.after.map(|wait| wait.min(MAX_SERVER_BACKOFF));
        let RetryDecision::Retry { after } = self.engine.next_backoff(asked) else {
            return Err(failed.error);
        };
        tracing::debug!(
            error = %failed.error,
            class = ?self.engine.class(),
            retry = self.engine.attempts(),
            ?after,
            "drop: waiting before asking again"
        );
        if after > ANNOUNCED_WAIT
            && let Some(notice) = self.notice
        {
            notice(after, &failed.error);
        }
        self.sleeper.sleep(after).await;
        Ok(())
    }
}

/// An upload link's URL, taken apart. `Debug` prints no fragment.
#[derive(Clone)]
pub struct UploadUrl {
    root: String,
    link: UploadLinkId,
    fragment: GuestFragment,
}

impl std::fmt::Debug for UploadUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadUrl")
            .field("root", &self.root)
            .field("link", &self.link)
            .finish_non_exhaustive()
    }
}

impl UploadUrl {
    /// Read `{root}/u/{opaque id}#{fragment}`.
    ///
    /// # Errors
    ///
    /// [`GuestError::NotALink`] for anything else, a link whose end was cut off included.
    pub fn parse(text: &str) -> Result<Self, GuestError> {
        let mut url = url::Url::parse(text.trim()).map_err(|_| GuestError::NotALink)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(GuestError::NotALink);
        }
        let fragment = url
            .fragment()
            .and_then(GuestFragment::parse)
            .ok_or(GuestError::NotALink)?;
        url.set_fragment(None);
        url.set_query(None);
        let (root, id) = url
            .as_str()
            .rsplit_once("/u/")
            .ok_or(GuestError::NotALink)?;
        Ok(Self {
            root: root.to_owned(),
            link: UploadLinkId::from_hex(id).ok_or(GuestError::NotALink)?,
            fragment,
        })
    }

    /// The API root of the server the link is on.
    #[must_use]
    pub fn server(&self) -> &str {
        &self.root
    }

    /// The link's id, which its files are sealed to.
    #[must_use]
    pub fn link(&self) -> UploadLinkId {
        self.link
    }

    /// The key its files are sealed to.
    #[must_use]
    pub fn drop_pubkey(&self) -> &[u8] {
        &self.fragment.drop_pubkey
    }

    /// Whether a sender must know a passphrase.
    #[must_use]
    pub fn needs_passphrase(&self) -> bool {
        self.fragment.passphrase.is_some()
    }

    /// What `passphrase` proves itself with, for a link that has one. Slow on purpose: do it once
    /// for all the files of a run.
    #[must_use]
    pub fn verifier(&self, passphrase: &str) -> Option<PassphraseVerifier> {
        let (salt, params) = self.fragment.passphrase?;
        PassphraseVerifier::with_salt(passphrase, salt, params).ok()
    }
}

/// Sends sealed files through one upload link.
pub struct DropGuest<S = TokioSleeper> {
    client: rest::Client,
    link: UploadLinkId,
    verifier: Option<PassphraseVerifier>,
    sleeper: S,
    notice: Option<WaitNotice>,
}

impl DropGuest {
    /// A sender through `url`, proving `verifier` on a link with a passphrase.
    ///
    /// # Errors
    ///
    /// [`GuestError::Transport`] when no client can be made for the link's server.
    pub fn new(url: &UploadUrl, verifier: Option<PassphraseVerifier>) -> Result<Self, GuestError> {
        let http = crate::net::trust::http_client_for(&url.root)
            .map_err(|error| GuestError::Transport(error.to_string()))?;
        Ok(Self {
            client: crate::client::negotiated_client(http, &url.root)
                .map_err(GuestError::Transport)?,
            link: url.link,
            verifier,
            sleeper: TokioSleeper,
            notice: None,
        })
    }

    /// Tell `notice` of each wait over [`ANNOUNCED_WAIT`], as it begins.
    #[must_use]
    pub fn announcing(mut self, notice: WaitNotice) -> Self {
        self.notice = Some(notice);
        self
    }
}

impl<S: Sleeper> DropGuest<S> {
    /// Retries of one step of `class`.
    fn retries(&self, class: RetryClass) -> Retries<'_, S> {
        Retries {
            engine: class.engine(),
            sleeper: &self.sleeper,
            notice: self.notice.as_ref(),
        }
    }

    /// Send the `size` sealed bytes of `ciphertext`, which `descriptor` describes, and return once
    /// they are in the owner's inbox.
    ///
    /// # Errors
    ///
    /// The refusals [`GuestError`] names. Only [`GuestError::Unconfirmed`] leaves it open whether
    /// the owner has the file.
    #[instrument(skip_all, fields(link = %self.link.to_hex(), size))]
    pub async fn send<R: Read + Seek + Send>(
        &self,
        descriptor: &DropDescriptor,
        size: u64,
        ciphertext: &mut R,
    ) -> Result<(), GuestError> {
        let upload = self.open(descriptor, size).await?;
        tracing::debug!(upload, "drop: a session is open");
        // Resume-first and patient: what ends it is a run of failures with nothing new landed.
        let mut retries = self.retries(RetryClass::BulkTransfer);
        let (mut sent, mut furthest) = (0, 0);
        let mut buffer = vec![0; CHUNK];
        while sent < size {
            ciphertext.seek(SeekFrom::Start(sent))?;
            let left = usize::try_from(size - sent).unwrap_or(CHUNK).min(CHUNK);
            ciphertext.read_exact(&mut buffer[..left])?;
            sent = self
                .chunk(&upload, sent, &buffer[..left], &mut retries)
                .await?;
            if sent > furthest {
                furthest = sent;
                retries.engine.reset();
            }
            tracing::trace!(sent, "drop: a chunk landed");
        }
        self.filed(&upload).await
    }

    /// Open a session, asking again when the server says that it opened none and a later request
    /// may. One whose answer was lost is not repeated: it may have spent a use of the link.
    async fn open(&self, descriptor: &DropDescriptor, size: u64) -> Result<String, GuestError> {
        let mut retries = self.retries(RetryClass::Interactive);
        loop {
            let failed = match self.try_open(descriptor, size).await {
                Ok(upload) => return Ok(upload),
                Err(failed) => failed,
            };
            let too_long = failed.after.is_some_and(|wait| wait > LONGEST_OPEN_WAIT);
            if too_long || !failed.declared {
                return Err(failed.error);
            }
            retries.wait(failed).await?;
        }
    }

    /// Ask for a session once. A proof refused because this device's clock is wrong is made once
    /// more by the server's.
    async fn try_open(&self, descriptor: &DropDescriptor, size: u64) -> Result<String, Failed> {
        let now = u64::try_from(Timestamp::now().as_second()).unwrap_or_default();
        let request = |at: u64| rest::types::CreateDropRequest {
            content_type: descriptor.content_type.clone(),
            size,
            ciphertext_hash: descriptor.ciphertext_hash.to_hex(),
            plaintext_size: descriptor.plaintext_size,
            chunk_size: descriptor.chunk_size,
            nonce_prefix: BASE64.encode(descriptor.nonce_prefix),
            kem_ct: BASE64.encode(&descriptor.kem_ct),
            passphrase_proof: crate::client::absent_unless(self.verifier.as_ref().map(|gate| {
                let proof = gate.prove(self.link, at);
                rest::types::CreateDropRequestPassphraseProof {
                    sent_at: proof.sent_at,
                    nonce: BASE64.encode(proof.nonce),
                    mac: BASE64.encode(proof.mac),
                }
            })),
        };
        let link = self.link.to_hex();
        let mut answer = self.client.create_drop(link.as_str(), request(now)).await;
        if let Err(rest::Error::Api(refused)) = &answer
            && let rest::CreateDropError::Status403(problem) = refused.inner()
            && problem.code == error_codes::DROP_PASSPHRASE_REQUIRED
            && self.verifier.is_some()
            && let Some(theirs) = date_of(refused.headers())
            && theirs.abs_diff(now) > PROOF_WINDOW.as_secs()
        {
            tracing::info!(
                theirs,
                now,
                "drop: the proof is made again by the server's clock"
            );
            answer = self
                .client
                .create_drop(link.as_str(), request(theirs))
                .await;
        }
        answer
            .map(|created| created.into_inner().upload_id)
            .map_err(|error| refusal(error, open_code))
    }

    /// Send one chunk at `offset`, and return how far the server now is. After an answer that does
    /// not say whether the chunk landed, or that says the server is elsewhere, the server is asked.
    async fn chunk(
        &self,
        upload: &str,
        offset: u64,
        bytes: &[u8],
        retries: &mut Retries<'_, S>,
    ) -> Result<u64, GuestError> {
        let link = self.link.to_hex();
        let checksum = hash_bytes(bytes).to_hex();
        loop {
            let answer = self
                .client
                .append_drop_chunk(
                    link.as_str(),
                    upload,
                    rest::AppendDropChunkParams {
                        x_capsule_offset: Some(offset.to_string()),
                        x_capsule_checksum: Some(checksum.clone()),
                    },
                    bytes.to_vec(),
                )
                .await;
            let failed = match answer {
                Ok(_) => return Ok(offset + bytes.len() as u64),
                Err(error) => refusal(error, chunk_code),
            };
            retries.wait(failed).await?;
            match self.status(upload).await {
                Ok(status) if status.status == FAILED => return Err(not_filed(status)),
                Ok(status) if status.received_bytes > offset => return Ok(status.received_bytes),
                // Nothing of it landed, or nobody says: it is sent again.
                Ok(_) | Err(_) => {}
            }
        }
    }

    /// Wait until the server has filed the drop, or refused it.
    async fn filed(&self, upload: &str) -> Result<(), GuestError> {
        let mut poll = FinalizePoll::new();
        let mut retries = self.retries(RetryClass::BulkTransfer);
        loop {
            match self.status(upload).await {
                Ok(status) if status.status == "completed" => {
                    tracing::info!("drop: the file is in the owner's inbox");
                    return Ok(());
                }
                Ok(status) if status.status == FAILED => return Err(not_filed(status)),
                Ok(_) => {
                    retries.engine.reset();
                    let Some(wait) = poll.next() else {
                        return Err(GuestError::Unconfirmed);
                    };
                    self.sleeper.sleep(wait).await;
                }
                Err(failed) => {
                    let may_pass = failed.verdict.permits_retry();
                    // Every byte is sent, so a server that stops answering leaves it open.
                    retries.wait(failed).await.map_err(|error| {
                        if may_pass {
                            GuestError::Unconfirmed
                        } else {
                            error
                        }
                    })?;
                }
            }
        }
    }

    async fn status(&self, upload: &str) -> Result<rest::types::DropStatusResponse, Failed> {
        self.client
            .drop_status(self.link.to_hex(), upload)
            .await
            .map(rest::ResponseValue::into_inner)
            .map_err(|error| refusal(error, status_code))
    }
}

/// The state of a drop the server took and then would not file.
const FAILED: &str = "failed_processing";

fn not_filed(status: rest::types::DropStatusResponse) -> GuestError {
    GuestError::Refused {
        status: 0,
        code: status.error_code.into_option(),
    }
}

/// When the server answered, by its own clock. The refusal's body has it too, in a member the
/// contract does not declare, which the generated type leaves out.
fn date_of(headers: &http::HeaderMap) -> Option<u64> {
    let date = headers.get(http::header::DATE)?.to_str().ok()?;
    let at = jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(date)
        .ok()?;
    u64::try_from(at.as_second()).ok()
}

/// Map a generated-client failure; `code` reads the stable code out of a declared refusal.
fn refusal<E: std::error::Error + 'static>(error: rest::Error<E>, code: fn(E) -> String) -> Failed {
    let Some(status) = error.status().map(|status| status.as_u16()) else {
        return Failed {
            error: GuestError::Transport(describe_error(&error)),
            verdict: RetryVerdict::of_transport(),
            after: None,
            declared: false,
        };
    };
    let (code, after) = match error {
        rest::Error::Api(refused) => {
            let after = retry_after_of(refused.headers());
            (Some(code(refused.into_inner())), after)
        }
        // An answer the contract does not declare: a proxy's own page, or a status of a newer
        // server. It says how long to wait all the same.
        rest::Error::UnexpectedStatus { headers, .. } | rest::Error::Decode { headers, .. } => {
            (None, retry_after_of(&headers))
        }
        _ => (None, None),
    };
    tracing::info!(
        status,
        ?code,
        ?after,
        "the server refused an upload link request"
    );
    let named = code.as_deref() == Some(error_codes::DROP_CHUNK_REFUSED);
    Failed {
        verdict: RetryVerdict::of_status(status, named),
        after: after.map(Duration::from_secs),
        declared: code.is_some(),
        error: if status == 404 {
            GuestError::NotFound
        } else {
            GuestError::Refused { status, code }
        },
    }
}

fn open_code(refused: rest::CreateDropError) -> String {
    use rest::CreateDropError as Refusal;
    match refused {
        Refusal::Status400(problem)
        | Refusal::Status403(problem)
        | Refusal::Status404(problem)
        | Refusal::Status408(problem)
        | Refusal::Status409(problem)
        | Refusal::Status415(problem)
        | Refusal::Status422(problem)
        | Refusal::Status425(problem)
        | Refusal::Status503(problem) => problem.code,
        Refusal::Status413(problem) => problem.code,
        Refusal::Status429(problem) => problem.code,
        Refusal::Status507(problem) => problem.code,
    }
}

fn chunk_code(refused: rest::AppendDropChunkError) -> String {
    use rest::AppendDropChunkError as Refusal;
    match refused {
        Refusal::Status400(problem)
        | Refusal::Status404(problem)
        | Refusal::Status408(problem)
        | Refusal::Status409(problem)
        | Refusal::Status413(problem)
        | Refusal::Status415(problem)
        | Refusal::Status425(problem)
        | Refusal::Status500(problem) => problem.code,
        Refusal::Status503(problem) => problem.code,
        Refusal::Status507(problem) => problem.code,
    }
}

fn status_code(refused: rest::DropStatusError) -> String {
    use rest::DropStatusError as Refusal;
    match refused {
        Refusal::Status400(problem)
        | Refusal::Status404(problem)
        | Refusal::Status413(problem)
        | Refusal::Status503(problem) => problem.code,
    }
}

#[cfg(test)]
mod tests;
