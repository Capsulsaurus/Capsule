//! Opening somebody else's share link, with nothing but its URL (#1469): the native twin of the
//! browser viewer.
//!
//! The client that opens the link is code the reader installed, so the server that serves the link
//! serves only sealed bytes, never the program that receives the fragment and the passphrase. Every
//! check is [`capsule_core::sharing::ShareReader`]'s; this module fetches what it reads.
//!
//! The requests carry no session, even to the server the reader is signed in to: whoever issued a
//! link learns nothing of who opened it, and the fragment and passphrase are in no request.

use std::io::Write;

use capsule_core::crypto::encryption::{AddressCheck, StreamError, ciphertext_len};
use capsule_core::crypto::hash::Sha256Hasher;
use capsule_core::sharing::{
    LinkFragment, OPAQUE_ID_LEN, OpenShare, ShareMetadata, ShareReader, SharedAsset, SharingError,
};
use tracing::instrument;

use crate::client::describe_error;
use crate::rest;

/// The most a share record may be, sealed. Past what `POST /v1/shares` accepts.
const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;

/// Why a share link did not open.
#[derive(Debug, thiserror::Error)]
pub enum OpenShareError {
    /// The text is not a share link's URL, or lost its end.
    #[error("not a complete share link")]
    NotALink,
    /// The server serves no such link: it never existed, expired, or was revoked. The server does
    /// not say which.
    #[error("the server has no such share link")]
    NotFound,
    /// The server refused, or could not answer.
    #[error("the server answered {status}")]
    Refused {
        /// The HTTP status.
        status: u16,
        /// The server's stable `error.*` code, when it sent one.
        code: Option<String>,
    },
    /// The request did not complete.
    #[error("the share request did not complete: {0}")]
    Transport(String),
    /// What the server served does not open, or is not what the link's issuer published.
    #[error(transparent)]
    Sharing(#[from] SharingError),
    /// The decrypted bytes could not be written.
    #[error("could not write the shared file: {0}")]
    Write(std::io::Error),
}

impl OpenShareError {
    /// The stable `error.*` catalog code a client localizes, when the server sent one.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::Refused { code, .. } => code.as_deref(),
            _ => None,
        }
    }
}

/// A share link's URL, taken apart. `Debug` prints no fragment.
#[derive(Debug, Clone)]
pub struct ShareUrl {
    /// The API root the link hangs off.
    root: String,
    opaque_id: [u8; OPAQUE_ID_LEN],
    fragment: LinkFragment,
}

impl ShareUrl {
    /// Read `{root}/s/{opaque id}#{fragment}`.
    ///
    /// # Errors
    ///
    /// [`OpenShareError::NotALink`] for anything else, a link whose end was cut off included.
    pub fn parse(text: &str) -> Result<Self, OpenShareError> {
        let mut url = url::Url::parse(text.trim()).map_err(|_| OpenShareError::NotALink)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(OpenShareError::NotALink);
        }
        let fragment = url
            .fragment()
            .and_then(LinkFragment::from_hex)
            .ok_or(OpenShareError::NotALink)?;
        url.set_fragment(None);
        url.set_query(None);
        let (root, id) = url
            .as_str()
            .rsplit_once("/s/")
            .ok_or(OpenShareError::NotALink)?;
        let mut opaque_id = [0; OPAQUE_ID_LEN];
        hex::decode_to_slice(id, &mut opaque_id).map_err(|_| OpenShareError::NotALink)?;
        Ok(Self {
            root: root.to_owned(),
            opaque_id,
            fragment,
        })
    }

    /// The API root of the server the link is on.
    #[must_use]
    pub fn server(&self) -> &str {
        &self.root
    }
}

/// A share link whose record was fetched, opened and found authentic.
pub struct SharedLink {
    client: rest::Client,
    opaque_id: String,
    reader: ShareReader,
    /// What `/s/{opaque-id}/wrapped-secret` answered, for a link with a passphrase.
    wrapped_secret: Option<Vec<u8>>,
}

impl SharedLink {
    /// Fetch and check everything `url` names except the shared files.
    ///
    /// # Errors
    ///
    /// The refusals [`OpenShareError`] names. A fragment that is not this link's is
    /// [`SharingError::Crypto`].
    #[instrument(skip_all, fields(server = %url.root))]
    pub async fn fetch(url: &ShareUrl) -> Result<Self, OpenShareError> {
        let http = crate::net::trust::http_client_for(&url.root)
            .map_err(|error| OpenShareError::Transport(error.to_string()))?;
        let client =
            crate::client::negotiated_client(http, &url.root).map_err(OpenShareError::Transport)?;
        let opaque_id = hex::encode(url.opaque_id);
        let served = client
            .share_metadata(opaque_id.as_str())
            .await
            .map_err(|error| refusal(error, metadata_code))?
            .into_inner();
        let blob = stream(&client, &opaque_id, &served.metadata_hash)
            .await?
            .collect_bounded(MAX_RECORD_BYTES)
            .await
            .map_err(|error| OpenShareError::Transport(describe_error(&error)))?;
        let reader = ShareReader::open(&blob, url.opaque_id, url.fragment.clone())?;
        let wrapped_secret = if reader.needs_passphrase() {
            let secret = client
                .share_wrapped_secret(opaque_id.as_str())
                .await
                .map_err(|error| refusal(error, secret_code))?;
            Some(secret.into_inner().to_vec())
        } else {
            None
        };
        tracing::info!(
            assets = reader.record().assets.len(),
            passphrase = wrapped_secret.is_some(),
            "share link fetched"
        );
        Ok(Self {
            client,
            opaque_id,
            reader,
            wrapped_secret,
        })
    }

    /// The record: what the link covers.
    #[must_use]
    pub fn record(&self) -> &ShareMetadata {
        self.reader.record()
    }

    /// Whether [`unlock`](Self::unlock) needs a passphrase.
    #[must_use]
    pub fn needs_passphrase(&self) -> bool {
        self.reader.needs_passphrase()
    }

    /// Open the link's keys. A passphrase link runs its Argon2id here, on this thread.
    ///
    /// # Errors
    ///
    /// What [`ShareReader::unlock`] returns; after a wrong passphrase, call it with another.
    pub fn unlock(&self, passphrase: Option<&str>) -> Result<OpenShare, SharingError> {
        self.reader
            .unlock(self.wrapped_secret.as_deref(), passphrase)
    }

    /// Fetch and decrypt `asset` of this link into `out`, as it arrives.
    ///
    /// `out` is the listed file only once this returns `Ok`, which is when the bytes hashed to the
    /// address the record names: discard it otherwise. Everyone with the link holds the file's key,
    /// so a chunk that decrypts may still be another file's.
    ///
    /// # Errors
    ///
    /// The refusals [`OpenShareError`] names; [`SharingError::NotAuthentic`] when the bytes are not
    /// the file the issuer listed, and [`SharingError::Unsupported`] when it is of a newer format.
    #[instrument(skip_all, fields(asset_id = %asset.asset_id))]
    pub async fn download<W: Write>(
        &self,
        share: &OpenShare,
        asset: &SharedAsset,
        out: W,
    ) -> Result<W, OpenShareError> {
        let mut decryptor = share.decryptor(&asset.asset_id, out)?;
        let expected = ciphertext_len(asset.size);
        let mut received = 0_u64;
        let mut address = Sha256Hasher::new();
        let mut body = stream(&self.client, &self.opaque_id, &asset.content_hash.to_hex()).await?;
        while let Some(piece) = body.next().await {
            let piece = piece.map_err(|error| OpenShareError::Transport(describe_error(&error)))?;
            received += piece.len() as u64;
            if received > expected {
                break;
            }
            address.update(&piece);
            decryptor.update(&piece).map_err(decryption)?;
        }
        if received != expected {
            tracing::warn!(
                received,
                expected,
                "a shared file is not of its listed length"
            );
            return Err(SharingError::NotAuthentic.into());
        }
        if address.finalize() != asset.content_hash {
            tracing::warn!("a shared file is not the one at its address");
            return Err(SharingError::NotAuthentic.into());
        }
        decryptor.finish().map_err(decryption)
    }
}

fn decryption(error: StreamError) -> OpenShareError {
    match error {
        StreamError::Io(error) => OpenShareError::Write(error),
        error => SharingError::of_stream(&error, AddressCheck::NotChecked).into(),
    }
}

/// The body of the link's blob at `hash`.
async fn stream(
    client: &rest::Client,
    opaque_id: &str,
    hash: &str,
) -> Result<rest::ByteStream, OpenShareError> {
    let answer = client
        .share_blob_stream(opaque_id, hash, None)
        .await
        .map_err(|error| refusal(error, blob_code))?;
    match answer.into_inner() {
        rest::ShareBlobStreamResponse::Status200(body)
        | rest::ShareBlobStreamResponse::Status206(body) => Ok(body),
    }
}

/// Map a generated-client failure; `code` reads the stable code out of a declared refusal.
fn refusal<E: std::error::Error + 'static>(
    error: rest::Error<E>,
    code: fn(E) -> Option<String>,
) -> OpenShareError {
    let Some(status) = error.status().map(|status| status.as_u16()) else {
        return OpenShareError::Transport(describe_error(&error));
    };
    tracing::info!(status, "the server refused a share link request");
    if status == 404 {
        return OpenShareError::NotFound;
    }
    let code = match error {
        rest::Error::Api(refused) => code(refused.into_inner()),
        _ => None,
    };
    OpenShareError::Refused { status, code }
}

fn metadata_code(refused: rest::ShareMetadataError) -> Option<String> {
    use rest::ShareMetadataError as Refusal;
    Some(match refused {
        Refusal::Status400(problem)
        | Refusal::Status404(problem)
        | Refusal::Status413(problem)
        | Refusal::Status503(problem) => problem.code,
        Refusal::Status429(problem) => problem.code,
    })
}

fn secret_code(refused: rest::ShareWrappedSecretError) -> Option<String> {
    use rest::ShareWrappedSecretError as Refusal;
    Some(match refused {
        Refusal::Status400(problem)
        | Refusal::Status404(problem)
        | Refusal::Status413(problem)
        | Refusal::Status503(problem) => problem.code,
        Refusal::Status429(problem) => problem.code,
    })
}

fn blob_code(refused: rest::ShareBlobError) -> Option<String> {
    use rest::ShareBlobError as Refusal;
    match refused {
        Refusal::Status304 | Refusal::Status412 => None,
        Refusal::Status400(problem)
        | Refusal::Status404(problem)
        | Refusal::Status413(problem)
        | Refusal::Status416(problem)
        | Refusal::Status503(problem) => Some(problem.code),
        Refusal::Status429(problem) => Some(problem.code),
    }
}

#[cfg(test)]
mod tests;
