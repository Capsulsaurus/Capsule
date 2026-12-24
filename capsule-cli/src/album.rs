//! `capsule album`: making albums and putting photos in them.

use capsule_library::lifecycle::{LifecycleError, Workspace};
use colored::*;
use eyre::{Result, eyre};
use serde::Serialize;
use uuid::Uuid;

use crate::cli::{AlbumArgs, AlbumCommands};
use crate::open_workspace;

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
    /// Nothing changed.
    Failed {
        /// A stable word for the reason.
        kind: &'static str,
        /// The reason, in English.
        reason: String,
    },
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

/// What `capsule album add` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    /// The album.
    pub album_id: Uuid,
    /// How many photos were not put in it.
    pub failed: usize,
    /// Every photo, in the order it was named.
    pub assets: Vec<Placed>,
}

/// Put each of `assets` in `album`. One that cannot be does not stop the others.
pub fn add(ws: &mut Workspace, album: Uuid, assets: &[Uuid]) -> Report {
    let placed: Vec<Placed> = assets
        .iter()
        .map(|asset_id| Placed {
            asset_id: *asset_id,
            outcome: match ws.add_to_album(asset_id, album) {
                Ok(added) if added.created => Outcome::Added {
                    entry: added.asset_id,
                },
                Ok(added) => Outcome::AlreadyThere {
                    entry: added.asset_id,
                },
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
    }
}

/// The stable word for `error`.
fn kind(error: &LifecycleError) -> &'static str {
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
pub(crate) fn run(command: AlbumCommands) -> Result<()> {
    match command {
        AlbumCommands::Create { name, args } => {
            let mut ws = open(&args)?;
            let album = ws.create_album(&name)?;
            let name = ws.album_name(&album).unwrap_or_default();
            if args.json {
                print_json(&serde_json::json!({ "album_id": album, "name": name }))
            } else {
                println!("Created {name} ({album}).");
                Ok(())
            }
        }
        AlbumCommands::Add { album, asset, args } => {
            let mut ws = open(&args)?;
            finish(&add(&mut ws, album, &asset), args.json)
        }
    }
}

fn open(args: &AlbumArgs) -> Result<Workspace> {
    open_workspace(&args.library, args.passphrase_stdin)
}

fn print_json(document: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(document)?);
    Ok(())
}

/// Print `report`, and fail when a photo was left out.
fn finish(report: &Report, json: bool) -> Result<()> {
    if json {
        print_json(report)?;
    } else {
        for placed in &report.assets {
            let asset = placed.asset_id;
            match &placed.outcome {
                Outcome::Added { entry } => println!("{asset}: added as {entry}"),
                Outcome::AlreadyThere { entry } => println!("{asset}: already there as {entry}"),
                Outcome::Failed { reason, .. } => {
                    eprintln!("{}", format!("{asset}: {reason}").red());
                }
            }
        }
        if report.failed < report.assets.len() {
            println!("Run `capsule push` to send the change to the server.");
        }
    }
    if report.failed > 0 {
        return Err(eyre!(
            "{} of {} photos were not put in the album",
            report.failed,
            report.assets.len()
        ));
    }
    Ok(())
}
