//! `capsule share create|open|hidden|revoke` — view-only share links on a real server (#654, #1469,
//! #2164).
//!
//! The CLI is a client: every leg here is a primitive somebody else owns, and this module only
//! orders them.
//!
//! `create` runs, in this order:
//!
//! 1. **Scope check** — [`Workspace::shared_assets`] must cover at least one asset. A link over
//!    nothing opens to an empty page forever, because the record it serves is sealed at issue
//!    and never grows; refusing costs nothing, issuing it costs a dead URL.
//! 2. **Mint** — `ShareLinkIssuer::create_link` draws the opaque id and the fragment secret and
//!    encapsulates the scope (under an Argon2id layer for a `--protect` link).
//! 3. **Publish** — [`Workspace::publish_link`] seals the share metadata record and names
//!    every address the link may serve. Every covered sidecar is passed through the strict
//!    Privacy on Export strip ([`ExportPrivacy::default`]) first; the CLI offers no opt-in.
//! 4. **Custody check** — every covered ciphertext must already be held by the server, read off
//!    a fresh feed pull ([`remote::held_blobs`]). The server stores the metadata record from the
//!    issue request itself (#653), but it does not check the ciphertexts: a link registered over
//!    an original that was never pushed would answer `404` for that asset to every viewer, and
//!    the owner would have no way to tell why. So the CLI refuses and points at `capsule push`.
//! 5. **Register** — [`ShareClient::issue`], which carries the sealed record in the same request.
//! 6. **URL** — [`share_url`] against the server origin. The fragment never leaves this process
//!    except in the printed URL.
//!
//! `open` is the recipient's side, and needs neither a library nor a session: it fetches and checks
//! the record ([`SharedLink`]), asks for the passphrase only when the record says there is one, and
//! decrypts each file into the output folder. A file is named by its asset id and content type,
//! never by a name the issuer chose, and gets that name only once all of it has authenticated.
//!
//! `hidden` asks the server for the account's live links, each with the addresses of the files it
//! names, and compares them with the addresses of the library's hidden photos
//! ([`Workspace::hidden_files`]). The server cannot do it: it knows files, and not which photo one is
//! or that it is hidden. `capsule stack hide` asks the same of the photos it just hid
//! (`after_hiding`), when the photos are hidden already, so no answer of the server's undoes that.
//!
//! `revoke` checks the opaque id's shape locally and calls [`ShareClient::revoke`]. The server
//! answers `204` whether the link was the caller's, was already revoked, or never existed, so a
//! success says the link is not live for this account, which is what the user asked for.
//!
//! The library's own link record ([`capsule_core::sharing::ShareLinkRecord`]) is in-memory and
//! is not persisted by the workspace, so revocation is server-side only, by opaque id.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::time::Duration;

use capsule_core::crypto::hash::Hash32;
use capsule_core::sharing::{
    HiddenAssets, OPAQUE_ID_LEN, ScopeKind, ShareLinkIssuer as _, ShareScope, SharingError,
};
use capsule_core::sidecar::ExportPrivacy;
use capsule_library::lifecycle::Workspace;
use capsule_sdk::share::open::{OpenShareError, ShareUrl, SharedLink};
use capsule_sdk::share::{ListedShare, ShareClient, ShareError, share_url};
use colored::Colorize as _;
use thiserror::Error;
use tracing::instrument;
use uuid::Uuid;

use crate::i18n::error_message;
use crate::output::say;
use crate::remote::{self, RemoteConfig, RemoteError};
use crate::session::SessionStore;

/// One `capsule share create` invocation, independent of the argument parser so the flow is
/// drivable (and testable) without a `clap` round trip.
///
/// `Debug` is hand-written so the link passphrase never reaches a log line.
#[derive(Clone)]
pub struct CreateRequest {
    /// What the link grants: one album or one asset.
    pub scope: ShareScope,
    /// Whether a link to an album covers its hidden photos.
    pub hidden: HiddenAssets,
    /// The `--expires-at` value as typed; [`normalize_expiry`] checks it.
    pub expires_at: Option<String>,
    /// The link passphrase for a `--protect` link.
    pub passphrase: Option<String>,
}

impl std::fmt::Debug for CreateRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateRequest")
            .field("scope", &self.scope)
            .field("hidden", &self.hidden)
            .field("expires_at", &self.expires_at)
            .field(
                "passphrase",
                &self.passphrase.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// What a successful `capsule share create` registered.
///
/// `Debug` is hand-written so the link's secret never reaches a log line.
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
pub struct IssuedShare {
    /// The link's opaque id, lowercase hex — what `capsule share revoke` takes.
    pub opaque_id: String,
    /// The URL a recipient opens, fragment included.
    pub url: String,
    /// How many assets the link covers.
    pub covered: usize,
    /// How many hidden photos of the album it leaves out.
    pub hidden_left_out: usize,
    /// Whether the recipient also needs the link passphrase.
    pub passphrase_protected: bool,
    /// The normalized RFC 3339 expiry, if any.
    pub expires_at: Option<String>,
}

impl std::fmt::Debug for IssuedShare {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedShare")
            .field("opaque_id", &self.opaque_id)
            .field("url", &"<redacted>")
            .field("covered", &self.covered)
            .field("hidden_left_out", &self.hidden_left_out)
            .field("passphrase_protected", &self.passphrase_protected)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// How long the server may take to list the account's links.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);

/// Everything `capsule share` can fail with.
#[derive(Debug, Error)]
pub enum ShareCommandError {
    /// `--expires-at` is not an RFC 3339 timestamp.
    #[error("expiry {0:?} is not an RFC 3339 timestamp")]
    InvalidExpiry(String),
    /// `--expires-at` is not after now, so the link would never open.
    #[error("expiry {0} is not in the future")]
    ExpiryNotInFuture(String),
    /// The revoke argument is not 32 lowercase hex characters. It is kept without what follows a
    /// `#`: a whole link typed here has its secret there.
    #[error("{0:?} is not a share link's opaque id")]
    InvalidOpaqueId(String),
    /// The scope covers no asset outside trash.
    #[error("the share scope covers no asset")]
    EmptyScope,
    /// The album has photos outside trash, and all of them are hidden.
    #[error("every asset of the share scope is hidden")]
    OnlyHidden,
    /// Covered ciphertexts the server does not hold yet, as lowercase hex.
    #[error("{} covered ciphertext(s) are not on the server", missing.len())]
    NotHeld {
        /// The missing content addresses, in the order the record covers them.
        missing: Vec<String>,
    },
    /// The library could not mint or publish the link.
    #[error(transparent)]
    Sharing(#[from] SharingError),
    /// The server refused, or could not be reached for, the issue or the revoke.
    #[error(transparent)]
    Share(#[from] ShareError),
    /// The session or the custody check failed.
    #[error(transparent)]
    Remote(#[from] RemoteError),
    /// Somebody's link did not open.
    #[error(transparent)]
    Open(#[from] OpenShareError),
    /// The link's passphrase could not be read.
    #[error("{0}")]
    Passphrase(String),
    /// A file could not be saved.
    #[error("could not write {}: {error}", path.display())]
    Save {
        /// Where.
        path: PathBuf,
        /// Why.
        error: std::io::Error,
    },
}

impl ShareCommandError {
    /// The stable `error.*` catalog code a client localizes, when the server sent one.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::Share(error) => error.error_code(),
            Self::Remote(error) => error.error_code(),
            Self::Open(error) => error.error_code(),
            _ => None,
        }
    }
}

/// Check `raw` is an RFC 3339 timestamp after `now`, and return it in the canonical UTC form
/// the server and the sealed record both carry.
///
/// # Errors
///
/// [`ShareCommandError::InvalidExpiry`] when it does not parse, and
/// [`ShareCommandError::ExpiryNotInFuture`] when it is not after `now`.
pub fn normalize_expiry(raw: &str, now: jiff::Timestamp) -> Result<String, ShareCommandError> {
    let at: jiff::Timestamp = raw
        .trim()
        .parse()
        .map_err(|_| ShareCommandError::InvalidExpiry(raw.to_owned()))?;
    if at <= now {
        return Err(ShareCommandError::ExpiryNotInFuture(at.to_string()));
    }
    Ok(at.to_string())
}

/// Check `raw` is an opaque id this server could have issued: 32 lowercase hex characters, the
/// shape the server checks before any lookup. Surrounding whitespace is dropped.
///
/// # Errors
///
/// [`ShareCommandError::InvalidOpaqueId`] otherwise.
pub fn validate_opaque_id(raw: &str) -> Result<String, ShareCommandError> {
    let id = raw.trim();
    let well_formed = id.len() == OPAQUE_ID_LEN * 2
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if well_formed {
        Ok(id.to_owned())
    } else {
        Err(ShareCommandError::InvalidOpaqueId(without_fragment(raw)))
    }
}

/// The covered ciphertexts in `serves` the server does not hold, as lowercase hex.
///
/// `serves` is [`capsule_core::sharing::SharePublication::serves`]: the metadata record first,
/// which travels in the issue request itself and is never on the feed, then each covered
/// ciphertext. So the first entry is skipped and the rest are checked against `held`.
#[must_use]
pub fn missing_ciphertexts<S: std::hash::BuildHasher>(
    serves: &[Hash32],
    held: &HashSet<String, S>,
) -> Vec<String> {
    serves
        .iter()
        .skip(1)
        .map(Hash32::to_hex)
        .filter(|hex| !held.contains(hex))
        .collect()
}

/// `capsule share create`: mint, publish, check custody, register, and return the URL.
///
/// `now` is what `--expires-at` is checked against; the binary passes the system clock.
///
/// # Errors
///
/// [`ShareCommandError`] — a local refusal before any request, a custody refusal, or the
/// server's refusal of the issue. A refusal leaves nothing registered.
#[instrument(skip(store, workspace, request), fields(scope = ?request.scope, protected = request.passphrase.is_some()))]
pub async fn create(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    request: &CreateRequest,
    now: jiff::Timestamp,
) -> Result<IssuedShare, ShareCommandError> {
    let expires_at = request
        .expires_at
        .as_deref()
        .map(|raw| normalize_expiry(raw, now))
        .transpose()?;
    let covered = workspace
        .shared_assets(request.scope, request.hidden, ExportPrivacy::default())?
        .len();
    let hidden_left_out = workspace.hidden_left_out(request.scope, request.hidden)?;
    tracing::debug!(covered, hidden_left_out, "share: the scope is resolved");
    if covered == 0 && hidden_left_out > 0 {
        tracing::info!(
            hidden_left_out,
            "share: every asset is hidden; nothing is issued"
        );
        return Err(ShareCommandError::OnlyHidden);
    }
    if covered == 0 {
        tracing::info!("share: the scope covers no asset; nothing is issued");
        return Err(ShareCommandError::EmptyScope);
    }

    let session = remote::resume_session(remote, store).await?;
    let outcome = create_with(
        remote,
        session.clone(),
        workspace,
        request,
        expires_at,
        covered,
    )
    .await;
    remote::checkpoint(store, &session).await;
    outcome
}

async fn create_with(
    remote: &RemoteConfig,
    session: capsule_sdk::auth::Session,
    workspace: &mut Workspace,
    request: &CreateRequest,
    expires_at: Option<String>,
    covered: usize,
) -> Result<IssuedShare, ShareCommandError> {
    let link = workspace.create_link(
        request.scope,
        request.hidden,
        expires_at.clone(),
        request.passphrase.as_deref(),
    )?;
    let publication = workspace.publish_link(&link, ExportPrivacy::default())?;

    let held = remote::held_blobs(remote, session.clone(), remote::DEFAULT_SYNC_PAGE_SIZE).await?;
    let missing = missing_ciphertexts(&publication.serves, &held);
    if !missing.is_empty() {
        tracing::warn!(
            missing = missing.len(),
            covered,
            "share: covered ciphertexts are not on the server; nothing is issued"
        );
        return Err(ShareCommandError::NotHeld { missing });
    }

    // `sync_endpoint` is the bare server origin: the API root the generated operations hang
    // off, and the origin that serves `/s/{opaque_id}`.
    let origin = &remote.sync_endpoint;
    ShareClient::new(session, origin)?
        .issue(&link, &publication)
        .await?;
    let issued = IssuedShare {
        opaque_id: link.opaque_id_hex(),
        url: share_url(origin, &link),
        covered,
        hidden_left_out: workspace.hidden_left_out(request.scope, request.hidden)?,
        passphrase_protected: link.is_passphrase_protected(),
        expires_at,
    };
    tracing::info!(
        opaque_id = %issued.opaque_id,
        covered,
        hidden_left_out = issued.hidden_left_out,
        passphrase = issued.passphrase_protected,
        expires = issued.expires_at.is_some(),
        "share: link issued"
    );
    Ok(issued)
}

/// What was typed for an opaque id, without the secret of a whole link typed instead.
pub(crate) fn without_fragment(typed: &str) -> String {
    typed
        .split_once('#')
        .map_or(typed, |(link, _)| link)
        .to_owned()
}

/// `capsule share revoke`: stop the link `opaque_id` from opening.
///
/// # Errors
///
/// [`ShareCommandError::InvalidOpaqueId`] before any request, else what the session or the
/// server answered.
#[instrument(skip_all)]
pub async fn revoke(
    remote: &RemoteConfig,
    store: &SessionStore,
    opaque_id: &str,
) -> Result<String, ShareCommandError> {
    let id = validate_opaque_id(opaque_id)?;
    let session = remote::resume_session(remote, store).await?;
    let outcome = match ShareClient::new(session.clone(), &remote.sync_endpoint) {
        Ok(client) => client.revoke(&id).await.map_err(ShareCommandError::from),
        Err(error) => Err(error.into()),
    };
    remote::checkpoint(store, &session).await;
    outcome?;
    tracing::info!(opaque_id = %id, "share: link revoked");
    Ok(id)
}

/// The hidden photos of a library by the address a link names them under, as
/// [`Workspace::hidden_files`] gives them.
type HiddenFiles = BTreeMap<Hash32, BTreeMap<Uuid, Uuid>>;

/// One live link that still shows hidden photos.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LinkWithHidden {
    /// The link's opaque id: what `capsule share revoke` takes.
    pub opaque_id: String,
    /// Whether a viewer also needs the link passphrase.
    pub passphrase_protected: bool,
    /// When it stops opening, RFC 3339, if ever.
    pub expires_at: Option<String>,
    /// How many hidden photos it shows, each stack counted once and an attached file with its photo.
    pub hidden_photos: usize,
    /// The asset of each hidden file it names.
    pub asset_ids: BTreeSet<Uuid>,
}

/// What the account's links still show of a library's hidden photos.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct HiddenInLinks {
    /// The server that was asked. The links of any other are not known to it.
    pub server: String,
    /// How many live links the account has there.
    pub live_links: usize,
    /// Those with hidden photos in them.
    pub links: Vec<LinkWithHidden>,
}

// The links are a finding for the person to act on, and the check itself ran whole.
crate::output::complete!(HiddenInLinks);

/// The links among `listed` that name one of `hidden`.
#[must_use]
fn with_hidden(listed: &[ListedShare], hidden: &HiddenFiles) -> Vec<LinkWithHidden> {
    listed
        .iter()
        .filter_map(|link| {
            let found = link
                .files
                .iter()
                .filter_map(|file| hidden.get(file))
                .flatten();
            let (asset_ids, photos): (BTreeSet<Uuid>, BTreeSet<Uuid>) = found.unzip();
            (!asset_ids.is_empty()).then(|| LinkWithHidden {
                opaque_id: link.opaque_id.clone(),
                passphrase_protected: link.is_passphrase_protected,
                expires_at: link.expires_at.clone(),
                hidden_photos: photos.len(),
                asset_ids,
            })
        })
        .collect()
}

/// `capsule share hidden`: the signed-in account's live links that name one of `hidden`.
///
/// # Errors
///
/// What the session or the server answered. A list that was read in part is an error, never a
/// shorter answer.
#[instrument(skip_all, fields(addresses = hidden.len()))]
pub async fn hidden_in_links(
    remote: &RemoteConfig,
    store: &SessionStore,
    hidden: &HiddenFiles,
) -> Result<HiddenInLinks, ShareCommandError> {
    let session = remote::resume_session(remote, store).await?;
    let asking = async {
        let client = ShareClient::new(session.clone(), &remote.sync_endpoint)?;
        tokio::time::timeout(LIST_TIMEOUT, client.list())
            .await
            .map_err(|_| ShareError::Transport(format!("no answer in {LIST_TIMEOUT:?}")))?
            .map_err(ShareCommandError::from)
    };
    let listed = asking.await;
    remote::checkpoint(store, &session).await;
    let listed = listed?;
    let found = HiddenInLinks {
        server: remote.sync_endpoint.clone(),
        live_links: listed.len(),
        links: with_hidden(&listed, hidden),
    };
    tracing::info!(
        live_links = found.live_links,
        with_hidden = found.links.len(),
        "share: the account's links were compared with the hidden photos"
    );
    Ok(found)
}

/// What `capsule stack hide` reports of the links that still show what it hid.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LinksAfterHiding {
    /// Whether the server answered. When it did not, `links` is empty and says nothing.
    pub checked: bool,
    /// The links that still show one of the photos.
    pub links: Vec<LinkWithHidden>,
    /// Why the links were not checked, in English.
    pub reason: Option<String>,
}

impl LinksAfterHiding {
    /// The links were not checked, for `reason`, which is made to end as a sentence.
    pub(crate) fn unchecked(mut reason: String) -> Self {
        if !reason.ends_with(['.', '!', '?']) {
            reason.push('.');
        }
        Self {
            checked: false,
            links: Vec::new(),
            reason: Some(reason),
        }
    }
}

/// Which links still show one of `hidden`, which are hidden by now. Never an error: a hide is done
/// whether or not the server can be asked.
pub(crate) async fn after_hiding(
    remote: &RemoteConfig,
    store: &SessionStore,
    hidden: &HiddenFiles,
) -> LinksAfterHiding {
    match hidden_in_links(remote, store, hidden).await {
        Ok(found) => LinksAfterHiding {
            checked: true,
            links: found.links,
            reason: None,
        },
        Err(error) => {
            tracing::info!(%error, "the links were not checked after a hide");
            LinksAfterHiding::unchecked(describe_list_error(&error))
        }
    }
}

/// What a successful `capsule share open` found and saved.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct OpenedShare {
    /// What the link was issued over: `asset` or `album`.
    pub kind: ScopeKind,
    /// The RFC 3339 expiry the issuer set, if any.
    pub expires_at: Option<String>,
    /// Every file the link shows, in the issuer's order.
    pub files: Vec<OpenedFile>,
}

/// One file of an [`OpenedShare`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct OpenedFile {
    /// The asset's id.
    pub asset_id: uuid::Uuid,
    /// The file's media type.
    pub content_type: String,
    /// Its length in bytes.
    pub size: u64,
    /// Where it is saved.
    pub path: PathBuf,
    /// Whether this run wrote it. `false` when it was already there.
    pub written: bool,
}

/// `capsule share open`: save every file the link at `url` shows into `out`.
///
/// `passphrase` is called once, and only for a link that has one.
///
/// # Errors
///
/// [`ShareCommandError`]. Files saved before a failure stay, and running the command again goes on
/// from there.
#[instrument(skip_all)]
pub async fn open<E: std::fmt::Display>(
    url: &str,
    out: &Path,
    passphrase: impl FnOnce() -> Result<String, E>,
) -> Result<OpenedShare, ShareCommandError> {
    let url = ShareUrl::parse(url)?;
    let link = SharedLink::fetch(&url).await?;
    let passphrase = link
        .needs_passphrase()
        .then(passphrase)
        .transpose()
        .map_err(|error| ShareCommandError::Passphrase(error.to_string()))?;
    let share = link
        .unlock(passphrase.as_deref())
        .map_err(OpenShareError::from)?;

    let saving = |path: &Path, error| ShareCommandError::Save {
        path: path.to_owned(),
        error,
    };
    fs::create_dir_all(out).map_err(|error| saving(out, error))?;
    let mut files = Vec::new();
    for asset in &link.record().assets {
        let extension = capsule_core::content_type::extension_for(&asset.content_type);
        let path = out.join(format!("{}.{extension}", asset.asset_id));
        let written = !path.try_exists().map_err(|error| saving(&path, error))?;
        if written {
            let partial = out.join(format!(".{}.part", asset.asset_id));
            let file = File::create(&partial).map_err(|error| saving(&partial, error))?;
            let saved = match link.download(&share, asset, BufWriter::new(file)).await {
                Ok(_) => fs::rename(&partial, &path).map_err(|error| saving(&path, error)),
                Err(OpenShareError::Write(error)) => Err(saving(&partial, error)),
                Err(error) => Err(error.into()),
            };
            if let Err(error) = saved {
                if let Err(error) = fs::remove_file(&partial) {
                    tracing::warn!(%error, "an unfinished shared file could not be removed");
                }
                return Err(error);
            }
        }
        tracing::info!(asset_id = %asset.asset_id, size = asset.size, written, "share: file saved");
        files.push(OpenedFile {
            asset_id: asset.asset_id,
            content_type: asset.content_type.clone(),
            size: asset.size,
            path,
            written,
        });
    }
    Ok(OpenedShare {
        kind: share.kind(),
        expires_at: link.record().expires_at.clone(),
        files,
    })
}

/// Print what `capsule share open` saved: each path on a line of its own, then the counts.
pub fn render_opened(opened: &OpenedShare, out: &Path) {
    for file in &opened.files {
        println!("{}", file.path.display());
    }
    let written = opened.files.iter().filter(|file| file.written).count();
    let present = opened.files.len() - written;
    let saved = format!(
        "Saved {written} {} to {}.",
        if written == 1 { "file" } else { "files" },
        out.display()
    );
    println!("{}", saved.green());
    if present > 0 {
        println!("Already there and left alone: {present}.");
    }
}

/// What to say of the hidden photos that a link leaves out, if there are any.
#[must_use]
pub fn left_out_note(hidden: usize) -> Option<String> {
    match hidden {
        0 => None,
        1 => Some("1 hidden photo of the album is not in the link.".to_owned()),
        count => Some(format!(
            "{count} hidden photos of the album are not in the link."
        )),
    }
}

/// One link with hidden photos in it, in one line: its id, what it shows, until when.
fn describe_link(link: &LinkWithHidden) -> String {
    let photos = match link.hidden_photos {
        1 => "1 hidden photo".to_owned(),
        count => format!("{count} hidden photos"),
    };
    let until = match &link.expires_at {
        Some(at) => format!("until {at}"),
        None => "with no end".to_owned(),
    };
    format!("{}  shows {photos}, {until}", link.opaque_id)
}

/// What revoking does, and what it does not undo.
const HOW_TO_REVOKE: &str = "Stop a link with 'capsule share revoke <id>', and share the album again \
                             if you still want to. Whoever opened the link may have saved the photos.";

/// What the list of a server cannot tell.
fn beyond_the_list(server: &str) -> String {
    format!(
        "Only the links of your account on {server} were checked, and only for photos this library has \
         and knows to be hidden. Links you made with another account or on another server are not in \
         the list."
    )
}

/// Print what `capsule share hidden` found.
pub fn render_hidden(found: &HiddenInLinks) {
    for link in &found.links {
        say(describe_link(link));
    }
    match found.links.len() {
        0 => say("No live link shows a hidden photo.".green()),
        1 => say("1 live link shows hidden photos.".yellow()),
        count => say(format!("{count} live links show hidden photos.").yellow()),
    }
    if !found.links.is_empty() {
        say(HOW_TO_REVOKE);
    }
    say(beyond_the_list(&found.server));
}

/// Print what `capsule stack hide` knows of the links that still show what it hid.
pub(crate) fn render_after_hiding(found: &LinksAfterHiding) {
    if let Some(reason) = &found.reason {
        say(format!(
            "Share links were not checked: {reason} A link made before may still show these photos. \
             'capsule share hidden' lists such links."
        ));
    }
    if found.links.is_empty() {
        return;
    }
    say("Share links that still show them:".yellow());
    for link in &found.links {
        say(describe_link(link));
    }
    say(HOW_TO_REVOKE);
}

/// Print what `capsule share create` registered: the count, the URL on a line of its own so it
/// can be copied or piped, how to revoke it, and what the recipient needs besides the URL.
pub fn render_issued(issued: &IssuedShare) {
    let success = match issued.covered {
        1 => "Share link issued for 1 asset. Anyone with this URL can view it:".to_owned(),
        count => {
            format!("Share link issued for {count} assets. Anyone with this URL can view them:")
        }
    };
    println!("{}", success.green());
    println!("{}", issued.url);
    if let Some(note) = left_out_note(issued.hidden_left_out) {
        say(note.yellow());
    }
    if issued.passphrase_protected {
        println!(
            "{}",
            "The link is passphrase-protected: send the passphrase separately from the URL."
                .yellow()
        );
    }
    if let Some(expires_at) = &issued.expires_at {
        println!("The link stops opening at {expires_at}.");
    }
    println!(
        "{}",
        format!("To revoke it: capsule share revoke {}", issued.opaque_id).cyan()
    );
}

/// A human-readable reason for a `capsule share` failure: the English catalog message for a
/// server's stable `error.*` code, else the CLI's own sentence or the English detail.
#[must_use]
pub fn describe_error(error: &ShareCommandError) -> String {
    match error {
        ShareCommandError::InvalidExpiry(value) => format!(
            "--expires-at {value} is not an RFC 3339 timestamp (for example \
             2026-12-31T23:59:59Z)."
        ),
        ShareCommandError::ExpiryNotInFuture(value) => {
            format!("--expires-at {value} is not in the future, so the link would never open.")
        }
        ShareCommandError::InvalidOpaqueId(value) => format!(
            "{value} is not a share link's opaque id: expected the 32 lowercase hex characters \
             after /s/ in its URL."
        ),
        ShareCommandError::EmptyScope => {
            "Nothing to share: that album holds no assets outside trash.".to_owned()
        }
        ShareCommandError::OnlyHidden => {
            "Nothing to share: every photo of that album is hidden. To share them all the same, \
             use capsule share create with --include-hidden."
                .to_owned()
        }
        ShareCommandError::NotHeld { missing } => match missing.len() {
            1 => "1 shared asset is not on the server yet, so the link could not show it. Run \
                  capsule push for this library first."
                .to_owned(),
            count => format!(
                "{count} shared assets are not on the server yet, so the link could not show \
                 them. Run capsule push for this library first."
            ),
        },
        ShareCommandError::Sharing(SharingError::ScopeUnavailable) => {
            "This library does not hold that album or asset, or the asset is in trash.".to_owned()
        }
        ShareCommandError::Open(OpenShareError::NotALink) => {
            "That is not a complete share link. Copy the whole URL, everything after its # \
             included, and quote it. A link made by an older Capsule no longer opens: ask for a \
             new one."
                .to_owned()
        }
        ShareCommandError::Open(OpenShareError::NotFound) => {
            "The server has no such link: it expired, was revoked, or never existed.".to_owned()
        }
        ShareCommandError::Open(OpenShareError::Sharing(error)) => match error {
            SharingError::WrongPassphrase => "The passphrase is wrong.".to_owned(),
            SharingError::PassphraseRequired => "The link needs its passphrase.".to_owned(),
            SharingError::Crypto(_) => {
                "The URL does not open what the server has. Check that you copied all of it."
                    .to_owned()
            }
            SharingError::NotAuthentic => {
                "The server sent something the link's sender did not publish, so it was not saved. \
                 Tell whoever runs that server."
                    .to_owned()
            }
            SharingError::Malformed(_) => {
                "This version of capsule cannot read that link. Update capsule, or ask for a new \
                 link."
                    .to_owned()
            }
            other => other.to_string(),
        },
        ShareCommandError::Remote(RemoteError::NotAuthenticated) => {
            crate::NOT_AUTHENTICATED.to_owned()
        }
        other => match other.error_code() {
            Some(code) => error_message(code),
            None => other.to_string(),
        },
    }
}

/// [`describe_error`] for a failure to list the account's links: what a server without the list
/// answers, and a request that got no whole answer, are said for the list.
#[must_use]
pub fn describe_list_error(error: &ShareCommandError) -> String {
    match error {
        ShareCommandError::Share(ShareError::Unexpected {
            status: 404 | 405, ..
        }) => "The server cannot list share links. It may be too old.".to_owned(),
        ShareCommandError::Share(ShareError::Transport(cause)) => {
            format!("The server could not be reached, or did not answer whole: {cause}")
        }
        other => describe_error(other),
    }
}

#[cfg(test)]
mod tests;
