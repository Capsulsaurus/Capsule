//! `capsule album`: making albums and putting photos in them.

pub mod late;

use capsule_library::lifecycle::{LifecycleError, Workspace};
use capsule_sdk::albums::{AlbumClient, AlbumError, AlbumTransport};
use capsule_sdk::auth::Session;
use colored::*;
use eyre::Result;
use serde::Serialize;
use uuid::Uuid;

use crate::cli::{AlbumArgs, AlbumCommands};
use crate::failure::{Failure, failed};
use crate::left_behind::{self, LeftFile};
use crate::output::{self, Done, finish, print_json};
use crate::remote::{self, RemoteConfig, RemoteError};
use crate::session::SessionStore;
use crate::{describe_remote_error, open_workspace, session_store};

/// What became of one photo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    /// It has an entry in the album now.
    Added {
        /// The entry.
        entry: Uuid,
    },
    /// The album had it already, and nothing changed.
    AlreadyThere {
        /// The entry.
        entry: Uuid,
    },
    /// The album had it already, from elsewhere, so the one that was to be moved went to the trash.
    Trashed {
        /// The entry the album has, which is as it was.
        entry: Uuid,
        /// The fields in which the one in the trash says something the entry does not.
        not_taken: Vec<&'static str>,
    },
    /// Nothing changed.
    Failed {
        /// A stable word for the reason.
        kind: &'static str,
        /// The reason, in English.
        reason: String,
    },
}

impl Outcome {
    fn placed(entry: Uuid, created: bool) -> Self {
        if created {
            Self::Added { entry }
        } else {
            Self::AlreadyThere { entry }
        }
    }
}

/// One photo of a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Placed {
    /// The asset that was named.
    pub asset_id: Uuid,
    /// What became of it.
    #[serde(flatten)]
    pub outcome: Outcome,
}

/// What `capsule album add` or `capsule album move` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    /// The album.
    pub album_id: Uuid,
    /// How many photos were not put in it.
    pub failed: usize,
    /// Every photo, in the order it was named.
    pub assets: Vec<Placed>,
    /// The files that are not where their photo is.
    pub left_behind: Vec<LeftFile>,
}

impl output::Report for Report {
    fn shortfall(&self) -> Option<Failure> {
        (self.failed > 0)
            .then(|| {
                Failure::partial(format!(
                    "{} of {} photos are not in the album",
                    self.failed,
                    self.assets.len()
                ))
            })
            .or_else(|| left_behind::sentence(&self.left_behind).map(Failure::partial))
    }
}

/// Put each of `assets` in `album`. One that cannot be does not stop the others.
pub fn add(ws: &mut Workspace, album: Uuid, assets: &[Uuid]) -> Report {
    let mut report = each(album, assets, |asset| {
        let added = ws.add_to_album(asset, album)?;
        Ok(Outcome::placed(added.asset_id, added.created))
    });
    report.left_behind = left_after(ws, &report);
    report
}

/// The files that the photos of `report` left behind, where they were and where they are.
fn left_after(ws: &Workspace, report: &Report) -> Vec<LeftFile> {
    let mut photos: Vec<Uuid> = Vec::new();
    for placed in &report.assets {
        photos.push(placed.asset_id);
        match placed.outcome {
            Outcome::Added { entry }
            | Outcome::AlreadyThere { entry }
            | Outcome::Trashed { entry, .. } => photos.push(entry),
            Outcome::Failed { .. } => {}
        }
    }
    photos.sort_unstable();
    photos.dedup();
    left_behind::of(ws, &photos)
}

/// Move each of `assets` to `album`. One that cannot be does not stop the others.
pub fn relocate(ws: &mut Workspace, album: Uuid, assets: &[Uuid]) -> Report {
    let mut report = each(album, assets, |asset| {
        let moved = ws.move_to_album(asset, album)?;
        Ok(match moved.trashed {
            Some(fields) => Outcome::Trashed {
                entry: moved.asset_id,
                not_taken: fields.iter().map(|field| field.as_str()).collect(),
            },
            None => Outcome::placed(moved.asset_id, moved.created),
        })
    });
    report.left_behind = left_after(ws, &report);
    report
}

fn each(
    album: Uuid,
    assets: &[Uuid],
    mut place: impl FnMut(&Uuid) -> Result<Outcome, LifecycleError>,
) -> Report {
    let placed: Vec<Placed> = assets
        .iter()
        .map(|asset_id| Placed {
            asset_id: *asset_id,
            outcome: match place(asset_id) {
                Ok(outcome) => outcome,
                Err(error) => {
                    tracing::warn!(%asset_id, %album, %error, "a photo was not put in the album");
                    Outcome::Failed {
                        kind: kind(&error),
                        reason: error.to_string(),
                    }
                }
            },
        })
        .collect();
    Report {
        album_id: album,
        failed: placed
            .iter()
            .filter(|placed| matches!(placed.outcome, Outcome::Failed { .. }))
            .count(),
        assets: placed,
        left_behind: Vec::new(),
    }
}

/// The stable word for `error`.
pub(crate) fn kind(error: &LifecycleError) -> &'static str {
    match error {
        LifecycleError::NotFound(_) => "not_found",
        LifecycleError::InTrash(_) => "in_trash",
        LifecycleError::AlbumReadOnly(_) => "read_only",
        LifecycleError::OriginalNotHere(_) => "original_not_here",
        LifecycleError::CiphertextMismatch(_) => "original_changed",
        LifecycleError::NewerVersion(_) => "newer_version",
        _ => "other",
    }
}

/// Run a `capsule album` command.
pub(crate) async fn run(command: AlbumCommands) -> Result<()> {
    match command {
        AlbumCommands::Create {
            name,
            keep_deleted_days,
            args,
        } => {
            let mut ws = open(&args)?;
            let album = match keep_deleted_days {
                Some(days) => ws.create_album_keeping(&name, days)?,
                None => ws.create_album(&name)?,
            };
            let name = ws.album_name(&album).unwrap_or_default();
            if args.json {
                print_json(&Done(serde_json::json!({
                    "album_id": album,
                    "name": name,
                    "keep_deleted_days": ws.album_retention_secs(&album) / 86_400,
                })))
            } else {
                println!("{}", format!("Album '{name}' created: {album}").green());
                Ok(())
            }
        }
        AlbumCommands::Add { album, asset, args } => {
            let mut ws = open(&args)?;
            finish(args.json, &add(&mut ws, album, &asset), show)
        }
        AlbumCommands::Move { album, asset, args } => {
            let mut ws = open(&args)?;
            finish(args.json, &relocate(&mut ws, album, &asset), show)
        }
        AlbumCommands::Late { admit, args } => late::run(&args, admit).await,
        AlbumCommands::Default { set, args } => {
            let ws = open(&args)?;
            if let Some(album) = set {
                choose_default(&RemoteConfig::from_env(), &session_store()?, &ws, album)
                    .await
                    .map_err(|error| failed(&error, describe_remote_error(&error)))?;
            }
            show_default(&ws, args.json)
        }
    }
}

fn show_default(ws: &Workspace, json: bool) -> Result<()> {
    let chosen = ws.chosen_default_album();
    let album = chosen.unwrap_or_else(|| ws.default_album_id());
    let name = ws.album_name(&album);
    if json {
        return print_json(&Done(serde_json::json!({
            "album_id": album,
            "name": name,
            "chosen": chosen.is_some(),
        })));
    }
    println!("New photos go to {} ({album}).", name.unwrap_or("album"));
    Ok(())
}

fn album_client(remote: &RemoteConfig, session: Session) -> AlbumClient {
    AlbumClient::new(AlbumTransport::with_session(
        session,
        &remote.albums_endpoint,
    ))
}

/// Point the owner's imports at `album`, on the server and here.
///
/// # Errors
///
/// Any [`RemoteError`] of the calls, and [`LifecycleError::NotFound`] for an album the library
/// does not hold.
pub async fn choose_default(
    remote: &RemoteConfig,
    store: &SessionStore,
    ws: &Workspace,
    album: Uuid,
) -> Result<(), RemoteError> {
    if !ws.has_album(&album) {
        return Err(LifecycleError::NotFound(format!("album {album}")).into());
    }
    let session = remote::resume_session(remote, store).await?;
    let client = album_client(remote, session.clone());
    let chosen = async {
        // An album made since the last push is not on the server yet.
        client
            .provision(album, Some(ws.album_retention_secs(&album)))
            .await?;
        client.set_default_album(album).await
    };
    let chosen = chosen.await;
    remote::checkpoint(store, &session).await;
    chosen?;
    Ok(ws.keep_chosen_default_album(Some(album))?)
}

/// Read the album the owner chose on any device, and keep it here. What was kept stands when it
/// cannot be read, and the next sync asks again.
pub(crate) async fn take_default(remote: &RemoteConfig, session: Session, ws: &Workspace) {
    let chosen = album_client(remote, session).default_album().await;
    match chosen {
        Ok(album) => {
            if let Err(error) = ws.keep_chosen_default_album(album) {
                tracing::warn!(%error, "sync: the default album was not kept");
            }
        }
        // A server that does not have it yet has none chosen.
        Err(AlbumError::Status { status: 404, .. }) => {
            tracing::debug!("sync: the server keeps no default album");
        }
        Err(error) => tracing::warn!(%error, "sync: the default album was not read"),
    }
}

pub(crate) fn open(args: &AlbumArgs) -> Result<Workspace> {
    open_workspace(&args.library, args.passphrase_stdin)
}

/// Print `report` for a person.
fn show(report: &Report) {
    for placed in &report.assets {
        let asset = placed.asset_id;
        match &placed.outcome {
            Outcome::Added { entry } => println!("{asset}: added as {entry}"),
            Outcome::AlreadyThere { entry } => println!("{asset}: already there as {entry}"),
            Outcome::Trashed { entry, not_taken } => {
                println!("{asset}: in the trash, because the album had the photo as {entry}");
                if !not_taken.is_empty() {
                    println!(
                        "  that one does not say what the one in the trash does: {}",
                        not_taken.join(", ")
                    );
                }
            }
            Outcome::Failed { reason, .. } => {
                eprintln!("{}", format!("{asset}: {reason}").red());
            }
        }
    }
    left_behind::show(&report.left_behind);
    if report.failed < report.assets.len() {
        println!("Run `capsule push` to send the change to the server.");
    }
}
