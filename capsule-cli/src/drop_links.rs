//! `capsule drop link create|list|revoke` — the links people without an account upload through.
//!
//! `create` runs in this order: check the expiry, let the library mint the link (its opaque id,
//! its Drop Key, and the passphrase gate of a `--protect` link), provision it with
//! [`DropLinkClient`], and assemble the URL. The Drop Key's private half goes to the server sealed
//! under the account's master key, so a later run, or another device, can open what arrives. The
//! URL's fragment never leaves this process except in what is printed, and it cannot be printed
//! again: the server does not have it.

use capsule_core::drop::{DropError, LinkCaps, UploadLinkId, UploadLinkIssuer as _};
use capsule_library::lifecycle::Workspace;
use capsule_sdk::drop_links::{DropLinkClient, DropLinkError, ProvisionedLink, upload_url};
use colored::Colorize as _;
use thiserror::Error;
use tracing::instrument;

use crate::i18n::error_message;
use crate::remote::{self, RemoteConfig, RemoteError};
use crate::session::SessionStore;
use crate::share::{self, ShareCommandError, normalize_expiry, without_fragment};

/// What `capsule drop link create` provisioned.
///
/// `Debug` is hand-written so the link's secret never reaches a log line.
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
pub struct IssuedDropLink {
    /// The link's opaque id, lowercase hex: what `capsule drop link revoke` takes.
    pub opaque_id: String,
    /// The URL a guest opens, fragment included.
    pub url: String,
    /// Whether the guest also needs the link passphrase.
    pub passphrase_protected: bool,
    /// The limits the server holds the link to.
    pub limits: LinkCaps,
}

impl std::fmt::Debug for IssuedDropLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedDropLink")
            .field("opaque_id", &self.opaque_id)
            .field("url", &"<redacted>")
            .field("passphrase_protected", &self.passphrase_protected)
            .field("limits", &self.limits)
            .finish()
    }
}

/// One link as `capsule drop link list` reports it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DropLinkEntry {
    /// The link's opaque id, lowercase hex.
    pub opaque_id: String,
    /// When it was issued, RFC 3339.
    pub created_at: String,
    /// When it was revoked, if it was.
    pub revoked_at: Option<String>,
    /// Whether a guest also needs a passphrase.
    pub passphrase_protected: bool,
    /// The limits the server holds the link to.
    pub limits: LinkCaps,
    /// How many ciphertext bytes it has taken.
    pub used_bytes: u64,
    /// How many files it has taken.
    pub used_files: u32,
}

impl From<ProvisionedLink> for DropLinkEntry {
    fn from(link: ProvisionedLink) -> Self {
        Self {
            opaque_id: link.link.to_hex(),
            created_at: link.created_at,
            revoked_at: link.revoked_at,
            passphrase_protected: link.has_passphrase,
            limits: link.caps,
            used_bytes: link.used_bytes,
            used_files: link.used_files,
        }
    }
}

/// Everything `capsule drop link` can fail with.
#[derive(Debug, Error)]
pub enum DropLinkCommandError {
    /// `--expires-at` is malformed or past.
    #[error(transparent)]
    Expiry(ShareCommandError),
    /// The revoke argument is not 32 lowercase hex characters. It is kept without what follows a
    /// `#`: a whole link typed here has its secret there.
    #[error("{0:?} is not an upload link's opaque id")]
    InvalidOpaqueId(String),
    /// The library could not mint the link.
    #[error(transparent)]
    Mint(#[from] DropError),
    /// The server refused, or could not be reached.
    #[error(transparent)]
    Link(#[from] DropLinkError),
    /// There is no usable session.
    #[error(transparent)]
    Remote(#[from] RemoteError),
}

impl DropLinkCommandError {
    /// The stable `error.*` catalog code a client localizes, when the server sent one.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::Link(error) => error.error_code(),
            Self::Remote(error) => error.error_code(),
            _ => None,
        }
    }
}

/// Run `call` against the session's client, and store what the session became either way.
async fn with_client<T, F>(
    remote: &RemoteConfig,
    store: &SessionStore,
    call: F,
) -> Result<T, DropLinkCommandError>
where
    F: AsyncFnOnce(DropLinkClient) -> Result<T, DropLinkError>,
{
    let session = remote::resume_session(remote, store).await?;
    let outcome = match DropLinkClient::new(session.clone(), &remote.sync_endpoint) {
        Ok(client) => call(client).await,
        Err(error) => Err(error),
    };
    remote::checkpoint(store, &session).await;
    Ok(outcome?)
}

/// `capsule drop link create`: mint a link with the limits `caps`, provision it, and return its
/// URL. `now` is what its expiry is checked against.
///
/// # Errors
///
/// [`DropLinkCommandError`]: a refusal leaves no link on the server.
#[instrument(skip(store, workspace, passphrase), fields(protected = passphrase.is_some()))]
pub async fn create(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    mut caps: LinkCaps,
    passphrase: Option<&str>,
    now: jiff::Timestamp,
) -> Result<IssuedDropLink, DropLinkCommandError> {
    caps.expires_at = caps
        .expires_at
        .as_deref()
        .map(|raw| normalize_expiry(raw, now))
        .transpose()
        .map_err(DropLinkCommandError::Expiry)?;
    let link = workspace.create_link(caps, passphrase)?;
    with_client(remote, store, async |client| client.provision(&link).await).await?;
    let issued = IssuedDropLink {
        opaque_id: link.link_id.to_hex(),
        url: upload_url(&remote.sync_endpoint, &link),
        passphrase_protected: link.passphrase.is_some(),
        limits: link.caps,
    };
    tracing::info!(opaque_id = %issued.opaque_id, "drop: upload link issued");
    Ok(issued)
}

/// `capsule drop link list`: the account's upload links, oldest first.
///
/// # Errors
///
/// What the session or the server answered.
#[instrument(skip(store))]
pub async fn list(
    remote: &RemoteConfig,
    store: &SessionStore,
) -> Result<Vec<DropLinkEntry>, DropLinkCommandError> {
    let links = with_client(remote, store, async |client| client.list().await).await?;
    Ok(links.into_iter().map(DropLinkEntry::from).collect())
}

/// `capsule drop link revoke`: stop the link `opaque_id` from taking files. Returns the id.
///
/// # Errors
///
/// [`DropLinkCommandError::InvalidOpaqueId`] before any request, else what the session or the
/// server answered.
#[instrument(skip_all)]
pub async fn revoke(
    remote: &RemoteConfig,
    store: &SessionStore,
    opaque_id: &str,
) -> Result<String, DropLinkCommandError> {
    let link = UploadLinkId::from_hex(opaque_id.trim())
        .ok_or_else(|| DropLinkCommandError::InvalidOpaqueId(without_fragment(opaque_id)))?;
    with_client(remote, store, async |client| client.revoke(link).await).await?;
    Ok(link.to_hex())
}

/// Print what `capsule drop link create` provisioned, the URL on a line of its own.
pub fn render_issued(issued: &IssuedDropLink) {
    println!(
        "{}",
        "Upload link issued. Anyone with this URL can send you files:".green()
    );
    println!("{}", issued.url);
    println!(
        "{}",
        "Copy it now: it cannot be shown again, and a lost link can only be replaced.".yellow()
    );
    if issued.passphrase_protected {
        println!(
            "{}",
            "The link is passphrase-protected: send the passphrase separately from the URL."
                .yellow()
        );
    }
    println!("{}", describe_limits(&issued.limits));
    println!(
        "{}",
        format!(
            "To revoke it: capsule drop link revoke {}",
            issued.opaque_id
        )
        .cyan()
    );
}

/// Print the account's links, one to a line.
pub fn render_list(links: &[DropLinkEntry], now: jiff::Timestamp) {
    if links.is_empty() {
        println!("This account has no upload links.");
    }
    for link in links {
        println!("{}", describe_entry(link, now));
    }
}

/// One link in one line: its id, whether it still takes files, what it has taken, its limits.
fn describe_entry(link: &DropLinkEntry, now: jiff::Timestamp) -> String {
    let past = |at: &String| at.parse::<jiff::Timestamp>().is_ok_and(|at| at <= now);
    let state = if link.revoked_at.is_some() {
        "revoked"
    } else if link.limits.expires_at.as_ref().is_some_and(past) {
        "expired"
    } else if link.limits.single_use && link.used_files > 0 {
        "used"
    } else {
        "open"
    };
    let files = if link.used_files == 1 {
        "file"
    } else {
        "files"
    };
    format!(
        "{}  {state}, {} {files} ({} bytes) taken since {}. {}",
        link.opaque_id,
        link.used_files,
        link.used_bytes,
        link.created_at,
        describe_limits(&link.limits)
    )
}

/// A link's limits in one sentence.
fn describe_limits(caps: &LinkCaps) -> String {
    let limits: Vec<String> = [
        caps.single_use.then(|| "one file only".to_owned()),
        caps.max_file_count.map(|n| format!("at most {n} files")),
        caps.max_total_bytes
            .map(|n| format!("at most {n} bytes in total")),
        caps.max_file_size
            .map(|n| format!("at most {n} bytes per file")),
        caps.expires_at.as_ref().map(|at| format!("until {at}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if limits.is_empty() {
        "It has no limits but your storage and stays open until you revoke it.".to_owned()
    } else {
        format!("It takes {}.", limits.join(", "))
    }
}

/// A human-readable reason for a `capsule drop link` failure.
#[must_use]
pub fn describe_error(error: &DropLinkCommandError) -> String {
    match error {
        DropLinkCommandError::Expiry(error) => share::describe_error(error),
        DropLinkCommandError::InvalidOpaqueId(value) => format!(
            "{value} is not an upload link's opaque id: expected the 32 lowercase hex characters \
             after /u/ in its URL."
        ),
        DropLinkCommandError::Remote(RemoteError::NotAuthenticated) => {
            crate::NOT_AUTHENTICATED.to_owned()
        }
        other => match other.error_code() {
            Some(code) => error_message(code),
            None => other.to_string(),
        },
    }
}

#[cfg(test)]
mod tests;
