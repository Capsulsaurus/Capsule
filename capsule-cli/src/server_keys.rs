//! `capsule server-keys`: the keys the server signs its receipts with, which of them this library
//! trusts, and the user's own decision to trust one no earlier key signed in.
//!
//! A library follows a server's rotation by itself, because the old key signs the new one in. A
//! server that lost its key cannot do that, and every receipt under its new key then reads as
//! unverified. The way on is here: the operator reads the new key's id out to the user, who
//! passes it to `--trust`. The record is public, so no session is needed.

use std::path::Path;

use capsule_core::crypto::attestation_keys::attestation_key_id;
use capsule_core::crypto::hash::Hash32;
use capsule_library::library::{
    KeyPinError, load_pinned_attestation_keys, pin_attestation_keys, trust_attestation_key,
};
use capsule_sdk::push::custody::server_origin;
use capsule_sdk::verify::{VerifyError, published_attestation_keys};
use serde::Serialize;
use thiserror::Error;

use crate::remote::RemoteConfig;

/// What `capsule server-keys --json` prints.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ServerKeysReport {
    /// The origin the keys are pinned under.
    server: String,
    /// Every key the server publishes, oldest first.
    keys: Vec<ServerKey>,
}

/// One published key.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct ServerKey {
    /// Its fingerprint, the `server_key_id` of the receipts it signs.
    key_id: String,
    /// When it began to sign, as the server states it.
    active_from: String,
    /// Whether this library verifies receipts under it.
    trusted: bool,
}

/// Why the keys could not be read or trusted.
#[derive(Debug, Error)]
pub(crate) enum ServerKeysError {
    /// The endpoint names no origin.
    #[error("{0}")]
    Endpoint(String),
    /// `--trust` was not given a key id.
    #[error("{0:?} is not a key id: it is 64 lowercase hex digits, as this command prints it")]
    NotAKeyId(String),
    /// The server publishes no such key, so there is nothing to trust.
    #[error("the server does not publish the key {0}")]
    NotPublished(Hash32),
    /// The record could not be read.
    #[error("could not read the server's attestation keys: {0}")]
    Fetch(#[from] VerifyError),
    /// The pin could not be read or written, or the server dropped a key it holds.
    #[error(transparent)]
    Pin(#[from] KeyPinError),
}

/// Read the server's keys, and pin the one named by `trust` for the library at `library`.
///
/// Without `trust` this writes nothing: it shows what the library trusts now.
pub(crate) async fn run(
    remote: &RemoteConfig,
    library: &Path,
    trust: Option<&str>,
) -> Result<ServerKeysReport, ServerKeysError> {
    let origin = server_origin(&remote.sync_endpoint)
        .map_err(|e| ServerKeysError::Endpoint(e.to_string()))?;
    let wanted = trust
        .map(|text| Hash32::from_hex(text).map_err(|_| ServerKeysError::NotAKeyId(text.to_owned())))
        .transpose()?;
    let history = published_attestation_keys(&remote.sync_endpoint).await?;
    if let Some(wanted) = wanted {
        let key = history
            .keys
            .iter()
            .map(|entry| &entry.key)
            .find(|key| attestation_key_id(key) == wanted)
            .ok_or(ServerKeysError::NotPublished(wanted))?;
        // The ordinary check first, so a history that dropped a pinned key is still refused.
        pin_attestation_keys(library, &origin, &history)?;
        trust_attestation_key(library, &origin, key)?;
        // What the key signed in is trusted with it.
        pin_attestation_keys(library, &origin, &history)?;
    }
    let pinned = load_pinned_attestation_keys(library, &origin)?.unwrap_or_default();
    Ok(ServerKeysReport {
        server: origin,
        keys: history
            .keys
            .iter()
            .map(|entry| ServerKey {
                key_id: attestation_key_id(&entry.key).to_hex(),
                active_from: entry.active_from.clone(),
                trusted: pinned.contains(&entry.key),
            })
            .collect(),
    })
}

/// The lines a person reads.
pub(crate) fn lines(report: &ServerKeysReport) -> Vec<String> {
    let printable = crate::printable;
    std::iter::once(format!("Server: {}", printable(&report.server)))
        .chain(report.keys.iter().map(|key| {
            format!(
                "{}  from {}  {}",
                key.key_id,
                printable(&key.active_from),
                if key.trusted {
                    "trusted"
                } else {
                    "not trusted"
                }
            )
        }))
        .collect()
}

#[cfg(test)]
mod tests;
