//! `capsule drop list|adopt|reject` — the files people sent through an upload link — and
//! `capsule drop send`, the sender's side of one.
//!
//! What waits in the inbox is a stranger's word about a file: its type, its size and the name
//! sealed beside its key. `list` shows that, and says when a drop does not open. `adopt` fetches
//! the sealed bytes into a file, has the library check and open them and sign the asset they
//! become (`DropAdopter::adopt`), has the server make them that asset's original, and pushes the
//! asset's metadata, without which no other device sees it. Every one of those steps can be
//! repeated: an adoption cut short after the library made its asset goes on with that asset.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use capsule_core::drop::{DropAdopter as _, DropError, seal_drop_from};
use capsule_library::lifecycle::{Workspace, guess_content_type};
use capsule_sdk::albums::{AlbumClient, AlbumTransport};
use capsule_sdk::drop_guest::{DropGuest, GuestError, UploadUrl};
use capsule_sdk::drop_inbox::{DropInboxClient, WaitingDrop};
use capsule_sdk::drop_links::{DropLinkClient, DropLinkError, ListedDropKey};
use colored::Colorize as _;
use eyre::{Result, WrapErr as _, eyre};
use jiff::ZonedDateTime;
use serde::Serialize;
use tracing::instrument;
use uuid::Uuid;

use crate::cli::commands::DropCommands;
use crate::failure::{Failure, failed, usage};
use crate::i18n::error_message;
use crate::output::{Report, finish, print_json_list};
use crate::remote::{self, RemoteConfig};
use crate::{open_workspace, progress, push_options, server_wait, session_store};

/// Run one `capsule drop` command but `link`.
pub(crate) async fn run(command: DropCommands) -> Result<()> {
    match command {
        DropCommands::Link { .. } => unreachable!("dispatched by the caller"),
        DropCommands::List {
            library,
            passphrase_stdin,
            json,
        } => list(open_workspace(&library, passphrase_stdin)?, json).await,
        DropCommands::Adopt {
            drops,
            all,
            library,
            album,
            passphrase_stdin,
            json,
        } => {
            let workspace = open_workspace(&library, passphrase_stdin)?;
            let album = album.unwrap_or_else(|| {
                workspace
                    .chosen_default_album()
                    .unwrap_or_else(|| workspace.default_album_id())
            });
            if !workspace.has_album(&album) {
                return Err(usage(format!("This library has no album {album}.")));
            }
            let which = (!all).then_some(drops);
            Box::pin(adopt(workspace, which.as_deref(), album, json)).await
        }
        DropCommands::Reject { drops, yes, json } => {
            let what = match drops.as_slice() {
                [one] => format!("Delete the file {one} for good?"),
                many => format!("Delete {} files for good?", many.len()),
            };
            crate::ask::confirm(yes, what)?;
            reject(&drops, json).await
        }
        DropCommands::Send {
            url,
            files,
            link_passphrase_stdin,
            json,
        } => send(&url, &files, link_passphrase_stdin, json).await,
    }
}

/// The signed-in clients an inbox command calls through.
struct Inbox {
    remote: RemoteConfig,
    store: crate::session::SessionStore,
    session: capsule_sdk::auth::Session,
    drops: DropInboxClient,
}

impl Inbox {
    async fn sign_in() -> Result<Self> {
        let remote = RemoteConfig::from_env();
        let store = session_store()?;
        let session = remote::resume_session(&remote, &store)
            .await
            .map_err(|error| failed(&error, describe_remote(&error)))?;
        let drops = DropInboxClient::new(session.clone(), &remote.sync_endpoint)
            .map_err(|error| failed(&error, describe(&error)))?;
        Ok(Self {
            remote,
            store,
            session,
            drops,
        })
    }

    /// Store what the session became, whatever `outcome` is.
    async fn done<T>(&self, outcome: Result<T>) -> Result<T> {
        remote::checkpoint(&self.store, &self.session).await;
        outcome
    }

    async fn waiting(&self) -> Result<Vec<WaitingDrop>> {
        self.drops
            .list()
            .await
            .map_err(|error| failed(&error, format!("Inbox not read: {}", describe(&error))))
    }

    /// Give `workspace` the keys of the links `waiting` came through.
    async fn restore_links(
        &self,
        workspace: &mut Workspace,
        waiting: &[WaitingDrop],
    ) -> Result<()> {
        if waiting.is_empty() {
            return Ok(());
        }
        let refused = |error: DropLinkError| {
            failed(
                &error,
                format!("Upload links not read: {}", describe(&error)),
            )
        };
        let links = DropLinkClient::new(self.session.clone(), &self.remote.sync_endpoint)
            .map_err(refused)?
            .list()
            .await
            .map_err(refused)?;
        for link in links {
            let id = link.link;
            let ListedDropKey::Sealed(key) = link.sealed_drop_key else {
                tracing::warn!(link = %id.to_hex(), "the server keeps no key of this link that opens");
                continue;
            };
            // A revoked link takes no more files, and what came through it can still be opened.
            if let Err(error) =
                workspace.restore_upload_link(id, key, link.caps, link.created_at, None)
            {
                tracing::warn!(link = %id.to_hex(), %error, "a link's key does not open");
            }
        }
        Ok(())
    }
}

/// One file as `capsule drop list` reports it.
#[derive(Debug, Serialize)]
struct Waiting {
    /// What `adopt` and `reject` take.
    drop_id: String,
    /// The link it came through.
    link: String,
    /// The name its sender gave it: untrusted text.
    file_name: Option<String>,
    /// The type its sender stated.
    content_type: String,
    /// Its size once decrypted, as its sender stated it.
    size: u64,
    received_at: String,
    /// Whether this library holds the key that opens it. One it does not cannot be adopted.
    opens: bool,
    /// Whether an adoption began and did not end. Adopt it again to finish.
    adopting: bool,
}

/// `capsule drop list`: what waits in the inbox, oldest first.
#[instrument(skip_all)]
async fn list(mut workspace: Workspace, json: bool) -> Result<()> {
    let inbox = Inbox::sign_in().await?;
    let read = async {
        let waiting = inbox.waiting().await?;
        inbox.restore_links(&mut workspace, &waiting).await?;
        Ok(waiting)
    };
    let waiting = read.await;
    let waiting: Vec<Waiting> = inbox
        .done(waiting)
        .await?
        .into_iter()
        .map(|drop| {
            let name = workspace.drop_filename(drop.link, &drop.descriptor);
            Waiting {
                drop_id: drop.drop_id,
                link: drop.link.to_hex(),
                opens: name.is_ok(),
                file_name: name.unwrap_or_default(),
                content_type: drop.descriptor.content_type,
                size: drop.descriptor.plaintext_size,
                received_at: drop.received_at,
                adopting: drop.adopting,
            }
        })
        .collect();
    if json {
        return print_json_list("drops", &waiting);
    }
    if waiting.is_empty() {
        println!("Nobody sent you anything that is still waiting.");
    }
    for drop in &waiting {
        println!("{}", describe_waiting(drop));
    }
    Ok(())
}

/// One waiting file in one line. A stranger chose the name and the type, so neither may move the
/// cursor or hide what follows.
fn describe_waiting(drop: &Waiting) -> String {
    let name = match (&drop.file_name, drop.opens) {
        (_, false) => "(does not open with this library's keys)".to_owned(),
        (Some(name), true) => format!("\"{}\"", name.escape_debug()),
        (None, true) => "(no name)".to_owned(),
    };
    format!(
        "{}  {name}, {}, {} bytes, received {}{}",
        drop.drop_id,
        drop.content_type.escape_debug(),
        drop.size,
        drop.received_at,
        if drop.adopting {
            ". Its adoption was cut short: adopt it again to finish"
        } else {
            ""
        }
    )
}

/// What became of one file of a run.
#[derive(Debug, Serialize)]
struct Adopted {
    drop_id: String,
    /// The asset it became. Present beside an `error` when this library made the asset and the
    /// server has not confirmed it: adopt the drop again to finish.
    asset_id: Option<Uuid>,
    album_id: Uuid,
    /// Whether the server holds the asset with its metadata, so other devices see it.
    /// `capsule push` finishes one it does not.
    published: bool,
    error: Option<String>,
}

/// `capsule drop adopt`: take `which` waiting files, or all of them, into `album`.
#[instrument(skip_all, fields(album = %album))]
async fn adopt(
    mut workspace: Workspace,
    which: Option<&[String]>,
    album: Uuid,
    json: bool,
) -> Result<()> {
    let inbox = Inbox::sign_in().await?;
    let run = adopt_each(&inbox, &mut workspace, which, album, json).await;
    let mut results = inbox.done(run).await?;

    let made: Vec<Uuid> = results
        .iter()
        .filter(|result| result.error.is_none())
        .filter_map(|result| result.asset_id)
        .collect();
    let mut unpublished = None;
    if !made.is_empty() {
        let run = remote::PushRun {
            assets: Some(made),
            tell: Some(server_wait::on_stderr),
            ..remote::PushRun::default()
        };
        let options = push_options(false, false, false, crate::PathArgs::default())?;
        match remote::push_run(&inbox.remote, &inbox.store, &mut workspace, options, run).await {
            Ok(summary) => {
                for result in &mut results {
                    result.published = summary.outcomes.iter().any(|outcome| {
                        Some(&outcome.asset_id) == result.asset_id.map(|id| id.to_string()).as_ref()
                            && outcome.status != remote::AssetPushStatus::Failed
                    });
                }
            }
            Err(error) => {
                tracing::warn!(%error, "drop: the adopted assets were not pushed");
                unpublished = Some(describe_remote(&error));
            }
        }
    }

    let adoptions = Adoptions {
        drops: results,
        unpublished,
    };
    finish(json, &adoptions, |adoptions| {
        if adoptions.drops.is_empty() {
            println!("Nothing is waiting.");
        }
        for result in &adoptions.drops {
            match (&result.error, result.asset_id) {
                (Some(error), _) => eprintln!("{}", format!("{}: {error}", result.drop_id).red()),
                (None, Some(asset)) => {
                    println!(
                        "{}",
                        format!("{} is now asset {asset}.", result.drop_id).green()
                    );
                }
                (None, None) => {}
            }
        }
    })
}

/// What `capsule drop adopt --json` prints.
#[derive(Debug, Serialize)]
struct Adoptions {
    drops: Vec<Adopted>,
    /// Why nothing was pushed, for the failure's sentence.
    #[serde(skip)]
    unpublished: Option<String>,
}

impl Report for Adoptions {
    fn shortfall(&self) -> Option<Failure> {
        let left = self
            .drops
            .iter()
            .filter(|drop| drop.error.is_some() || !drop.published)
            .count();
        let reason = self
            .unpublished
            .as_ref()
            .map_or_else(String::new, |reason| format!(" {reason}"));
        (left > 0).then(|| {
            Failure::partial(format!(
                "{left} of {} files are not fully adopted.{reason} Run the command again for those \
                 still in `capsule drop list`, and `capsule push` for the rest.",
                self.drops.len()
            ))
        })
    }
}

async fn adopt_each(
    inbox: &Inbox,
    workspace: &mut Workspace,
    which: Option<&[String]>,
    album: Uuid,
    json: bool,
) -> Result<Vec<Adopted>> {
    let mut waiting = inbox.waiting().await?;
    let mut results = Vec::new();
    if let Some(wanted) = which {
        for id in wanted {
            if !waiting.iter().any(|drop| drop.drop_id == *id) {
                results.push(Adopted {
                    drop_id: id.clone(),
                    asset_id: None,
                    album_id: album,
                    published: false,
                    error: Some("it is not in the inbox".to_owned()),
                });
            }
        }
        waiting.retain(|drop| wanted.contains(&drop.drop_id));
    }
    if waiting.is_empty() {
        return Ok(results);
    }
    inbox.restore_links(workspace, &waiting).await?;
    let mut provisioned = Vec::new();
    for drop in waiting {
        progress(
            json,
            format!("Fetching {} ({} bytes)…", drop.drop_id, drop.size),
        );
        let asset = workspace.adopted_asset(&drop.descriptor.ciphertext_hash);
        let made = match asset {
            Some(asset) => Ok(asset),
            None => take(inbox, workspace, &drop, album).await,
        };
        let asset_id = made.as_ref().ok().copied();
        let settled = match made {
            Ok(asset) => settle(inbox, workspace, &drop, asset, &mut provisioned).await,
            Err(error) => Err(error),
        };
        let error = settled.as_ref().err().map(|error| {
            tracing::warn!(drop_id = %drop.drop_id, %error, "drop: not adopted");
            Failure::of(error).message
        });
        let result = Adopted {
            drop_id: drop.drop_id,
            asset_id,
            album_id: settled.unwrap_or(album),
            published: false,
            error,
        };
        results.push(result);
    }
    Ok(results)
}

/// Fetch `drop` and make it an asset of `album` in this library.
async fn take(
    inbox: &Inbox,
    workspace: &mut Workspace,
    drop: &WaitingDrop,
    album: Uuid,
) -> Result<Uuid> {
    let staging = workspace.root().join(".library").join("staging");
    std::fs::create_dir_all(&staging).wrap_err("Failed to make the staging directory")?;
    // A file without a name: nothing is left of it when this process ends, however it ends.
    let mut sealed = tempfile::tempfile_in(&staging).wrap_err("Failed to make a staging file")?;
    inbox
        .drops
        .fetch_into(drop, &mut sealed)
        .await
        .map_err(|error| failed(&error, describe(&error)))?;
    sealed.seek(SeekFrom::Start(0))?;
    let refused = |error: DropError| eyre!("it was refused: {error}");
    let received = workspace
        .receive_drop_from(drop.link, drop.descriptor.clone(), &mut sealed)
        .map_err(refused)?;
    let adopted = workspace.adopt(received, album).map_err(refused)?;
    tracing::info!(drop_id = %drop.drop_id, asset_id = %adopted.asset_id(), "drop: the library made its asset");
    Ok(adopted.asset_id())
}

/// Have the server make `drop` the original of `asset`, whose album it must know first. Returns
/// that album: an adoption that was cut short is finished in the album it began in.
async fn settle(
    inbox: &Inbox,
    workspace: &Workspace,
    drop: &WaitingDrop,
    asset: Uuid,
    provisioned: &mut Vec<Uuid>,
) -> Result<Uuid> {
    let core = workspace
        .asset(&asset)
        .and_then(|asset| asset.chain.records().first())
        .map(|create| create.manifest.core.clone())
        .ok_or_else(|| eyre!("the library lost the asset it made of it"))?;
    if !provisioned.contains(&core.album_id) {
        let transport =
            AlbumTransport::with_session(inbox.session.clone(), &inbox.remote.albums_endpoint);
        AlbumClient::new(transport)
            .provision(
                core.album_id,
                Some(workspace.album_retention_secs(&core.album_id)),
            )
            .await
            .map_err(|error| failed(&error, format!("its album was not registered: {error}")))?;
        provisioned.push(core.album_id);
    }
    inbox
        .drops
        .adopt(drop, &core)
        .await
        .map_err(|error| failed(&error, describe(&error)))?;
    Ok(core.album_id)
}

/// What became of one file `capsule drop reject` named.
#[derive(Debug, Serialize)]
struct Rejected {
    drop_id: String,
    rejected: bool,
    error: Option<String>,
}

/// `capsule drop reject`: delete the files `drops` from the inbox.
#[instrument(skip_all, fields(drops = drops.len()))]
async fn reject(drops: &[String], json: bool) -> Result<()> {
    let inbox = Inbox::sign_in().await?;
    let mut results = Vec::new();
    for id in drops {
        let error = inbox.drops.discard(id).await.err();
        results.push(Rejected {
            drop_id: id.clone(),
            rejected: error.is_none(),
            error: error.as_ref().map(describe),
        });
    }
    inbox.done(Ok(())).await?;
    finish(json, &Rejections { drops: results }, |rejections| {
        for result in &rejections.drops {
            match &result.error {
                None => println!("{}", format!("{} is deleted.", result.drop_id).green()),
                Some(error) => eprintln!("{}", format!("{}: {error}", result.drop_id).red()),
            }
        }
    })
}

/// What `capsule drop reject --json` prints.
#[derive(Debug, Serialize)]
struct Rejections {
    drops: Vec<Rejected>,
}

impl Report for Rejections {
    fn shortfall(&self) -> Option<Failure> {
        let left = self.drops.iter().filter(|drop| !drop.rejected).count();
        (left > 0).then(|| {
            Failure::partial(format!(
                "{left} of {} files were not deleted.",
                self.drops.len()
            ))
        })
    }
}

/// What became of one file `capsule drop send` was given.
#[derive(Debug, Serialize)]
struct Sent {
    path: PathBuf,
    /// Whether it is in the inbox of whoever made the link.
    sent: bool,
    error: Option<String>,
}

/// What `capsule drop send --json` prints. The link's fragment is a secret, so it is not in it.
#[derive(Debug, Serialize)]
struct SendReport {
    server: String,
    link: String,
    files: Vec<Sent>,
}

/// `capsule drop send`: seal `files` and send them through the upload link `url`.
#[instrument(skip_all, fields(files = files.len()))]
async fn send(url: &str, files: &[PathBuf], passphrase_stdin: bool, json: bool) -> Result<()> {
    let link = UploadUrl::parse(url).map_err(|error| {
        failed(
            &error,
            "That is not a complete upload link. Copy all of it, with \
             what follows the #.",
        )
    })?;
    let verifier = if link.needs_passphrase() {
        let passphrase = if passphrase_stdin {
            crate::read_password(Some("--link-passphrase-stdin"), String::new())?
        } else {
            dialoguer::Password::new()
                .with_prompt("Link passphrase (whoever sent you the link has it)")
                .interact()
                .map_err(|error| eyre!("Failed to read password: {error}"))?
        };
        Some(
            link.verifier(&passphrase)
                .ok_or_else(|| eyre!("The passphrase could not be prepared for this link."))?,
        )
    } else {
        None
    };
    let server = link.server().to_owned();
    let guest = DropGuest::new(&link, verifier)
        .map_err(|error| failed(&error, describe_guest(&error)))?
        .announcing(Box::new(move |wait, error| {
            eprintln!(
                "{}",
                waiting_line(&server, wait, error, &ZonedDateTime::now())
            );
        }));
    let mut report = SendReport {
        server: link.server().to_owned(),
        link: link.link().to_hex(),
        files: Vec::new(),
    };
    for path in files {
        progress(json, format!("Sending {}…", path.display()));
        let error = send_one(&guest, &link, path).await.err();
        if let Some(error) = &error {
            tracing::warn!(path = %path.display(), %error, "drop: a file was not sent");
        }
        report.files.push(Sent {
            path: path.clone(),
            sent: error.is_none(),
            error: error.map(|error| Failure::of(&error).message),
        });
    }
    finish(json, &report, |report| {
        for file in &report.files {
            match &file.error {
                None => println!("{}", format!("{} is sent.", file.path.display()).green()),
                Some(error) => eprintln!("{}", format!("{}: {error}", file.path.display()).red()),
            }
        }
    })
}

impl Report for SendReport {
    fn shortfall(&self) -> Option<Failure> {
        let left = self.files.iter().filter(|file| !file.sent).count();
        (left > 0).then(|| {
            Failure::partial(format!(
                "{left} of {} files were not sent.",
                self.files.len()
            ))
        })
    }
}

/// How much of a file its type is told from.
const HEAD: u64 = 4096;

/// Seal the file at `path` into a file without a name, and send that.
async fn send_one(guest: &DropGuest, link: &UploadUrl, path: &Path) -> Result<()> {
    let mut file = File::open(path)?;
    let mut head = Vec::new();
    file.by_ref().take(HEAD).read_to_end(&mut head)?;
    file.seek(SeekFrom::Start(0))?;
    let name = path.file_name().and_then(|name| name.to_str());
    let content_type = guess_content_type(&head, name.unwrap_or_default());
    let mut sealed = tempfile::tempfile().wrap_err("Failed to make a temporary file")?;
    let descriptor = seal_drop_from(
        std::io::BufReader::new(file),
        std::io::BufWriter::new(&mut sealed),
        link.drop_pubkey(),
        link.link(),
        &content_type,
        name,
    )?;
    let size = sealed.metadata()?.len();
    guest
        .send(&descriptor, size, &mut sealed)
        .await
        .map_err(|error| failed(&error, describe_guest(&error)))
}

fn describe(error: &DropLinkError) -> String {
    match error {
        DropLinkError::Unauthorized => crate::NOT_AUTHENTICATED.to_owned(),
        other => other
            .error_code()
            .map_or_else(|| other.to_string(), error_message),
    }
}

fn describe_remote(error: &remote::RemoteError) -> String {
    match error {
        remote::RemoteError::NotAuthenticated => crate::NOT_AUTHENTICATED.to_owned(),
        other => other
            .error_code()
            .map_or_else(|| other.to_string(), error_message),
    }
}

/// What whoever sends a file is told of a long wait for `server` that began at `now`.
fn waiting_line(server: &str, wait: Duration, error: &GuestError, now: &ZonedDateTime) -> String {
    let reason = match error {
        GuestError::Refused { status, code } => server_wait::reason(*status, code.as_deref()),
        _ => server_wait::reason(0, None),
    };
    server_wait::line(server, &reason, now, wait)
}

fn describe_guest(error: &GuestError) -> String {
    match error {
        GuestError::NotFound => {
            "The link takes no files: it ended, was revoked, or never existed.".to_owned()
        }
        GuestError::Unconfirmed => {
            "The server has the whole file and did not say that it kept it. Ask whoever sent you \
             the link before you send it again."
                .to_owned()
        }
        other => other
            .error_code()
            .map_or_else(|| other.to_string(), error_message),
    }
}

#[cfg(test)]
mod tests;
