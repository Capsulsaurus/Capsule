//! `capsule trash list` and `capsule trash empty`: the trash of the library on this computer, which
//! no server is asked about. `trash delete` and `trash restore` are in [`crate::remote`].

use capsule_library::lifecycle::{TrashEntry, Workspace};
use colored::Colorize as _;
use eyre::Result;
use jiff::Timestamp;
use serde::Serialize;
use uuid::Uuid;

use crate::album::open;
use crate::cli::AlbumArgs;
use crate::failure::Failure;
use crate::human_bytes;
use crate::output::{Report, finish, print_json};

/// What the bytes a purge frees may still be held by, which nothing here can see.
const MAY_STAY_IN_USE: &str = "A snapshot of the file system, or a source file that was cloned at \
                               import, can keep the space in use.";

/// One asset in the trash.
#[derive(Debug, Serialize)]
struct Listed {
    asset_id: Uuid,
    original_filename: Option<String>,
    deleted_at: String,
    /// The end of the window its delete signs, or `None` when it signs none that can be read.
    retention_until: Option<String>,
    /// Whether a restore is still in time by this computer's clock.
    restorable: bool,
    /// What purging it alone frees, or `None` when its files cannot be read.
    bytes: Option<u64>,
    /// Why `bytes` is not known.
    error: Option<String>,
    /// Whether a newer version of Capsule wrote it, so this one does not purge it.
    newer_version: bool,
}

/// What `capsule trash list` found.
#[derive(Debug, Serialize)]
struct Listing {
    /// What purging all of `assets` whose size is known frees.
    bytes: u64,
    assets: Vec<Listed>,
}

crate::output::complete!(Listing);

/// The trash of `ws` at `now`.
fn listing(ws: &Workspace, now: Timestamp) -> Listing {
    let entries = ws.trash_listing();
    let sizes = ws.purge_sizes(&ids(&entries));
    let assets = entries.iter().zip(sizes.each).map(|(entry, size)| {
        let (bytes, error) = match size {
            Ok(bytes) => (Some(bytes), None),
            Err(error) => (None, Some(error.to_string())),
        };
        Listed {
            asset_id: entry.asset_id,
            original_filename: ws
                .asset(&entry.asset_id)
                .and_then(|asset| asset.sidecar.original_filename.clone()),
            deleted_at: entry.deleted_at.to_string(),
            retention_until: entry.retention_until.map(|until| until.to_string()),
            restorable: entry.is_restorable_at(now),
            bytes,
            error,
            newer_version: ws.newer_assets().contains(&entry.asset_id),
        }
    });
    Listing {
        bytes: sizes.total,
        assets: assets.collect(),
    }
}

fn ids(entries: &[TrashEntry]) -> Vec<Uuid> {
    entries.iter().map(|entry| entry.asset_id).collect()
}

/// `1 asset`, `2 assets`.
fn counted(count: usize) -> String {
    format!("{count} {}", if count == 1 { "asset" } else { "assets" })
}

/// Run `capsule trash list`.
pub(crate) fn list(args: &AlbumArgs) -> Result<()> {
    let (ws, gate) = crate::open_gated(&args.library, args.passphrase_stdin)?;
    gate.open(&ws)?;
    let listing = listing(&ws, Timestamp::now());
    if args.json {
        return print_json(&listing);
    }
    if listing.assets.is_empty() {
        println!("The trash is empty.");
        return Ok(());
    }
    for asset in &listing.assets {
        println!("{}", listed_line(asset));
        if let Some(error) = &asset.error {
            eprintln!("{}", format!("{}: {error}", asset.asset_id).red());
        }
    }
    println!(
        "{} in the trash, {}.",
        counted(listing.assets.len()),
        human_bytes(listing.bytes)
    );
    Ok(())
}

/// One asset of the listing for a person.
fn listed_line(asset: &Listed) -> String {
    let window = match &asset.retention_until {
        Some(until) if asset.restorable => format!("can be restored until {until}"),
        Some(until) => format!("could be restored until {until}"),
        None => "can be restored".to_owned(),
    };
    let name = asset.original_filename.as_deref().unwrap_or("no file name");
    let newer = if asset.newer_version {
        "; from a newer version of Capsule, so it is never purged by this one"
    } else {
        ""
    };
    let size = asset
        .bytes
        .map_or_else(|| "size unknown".to_owned(), human_bytes);
    format!("{}  {size}  {name}  {window}{newer}", asset.asset_id)
}

/// What became of one asset when the trash was emptied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    /// It would be purged: a dry run.
    Planned,
    Purged,
    /// A newer version of Capsule wrote it, so it stays for that one to judge.
    Kept,
    Failed,
}

#[derive(Debug, Serialize)]
struct Emptied {
    asset_id: Uuid,
    outcome: Outcome,
    /// Why it was not purged.
    error: Option<String>,
    /// Whether it was purged and its thumbnails were not found, so that they may still exist.
    thumbnails_not_found: bool,
    /// What purging it alone was sized at.
    #[serde(skip)]
    bytes: u64,
}

/// What `capsule trash empty` did, or would.
#[derive(Debug, Serialize)]
struct Emptying {
    /// Whether anything was purged. A dry run purges nothing.
    applied: bool,
    /// The assets purged, or that would be.
    count: usize,
    /// The bytes that freed, or would. Where an asset failed and its files can no longer be read,
    /// what it still holds is taken to be what it was sized at.
    bytes: u64,
    failed: usize,
    assets: Vec<Emptied>,
}

impl Report for Emptying {
    fn shortfall(&self) -> Option<Failure> {
        (self.failed > 0).then(|| {
            Failure::partial(format!(
                "trash: {} could not be deleted and may still be in the trash. Run the command \
                 again",
                counted(self.failed)
            ))
        })
    }
}

/// What emptying the trash of `ws` would do. An asset whose files cannot be sized has failed
/// already and is left whole: its bytes could not be named to the user, and a purge that reads the
/// same files would stop after the original is gone.
fn plan(ws: &Workspace) -> Emptying {
    let doomed = ids(&ws.trash_to_empty());
    let sizes = ws.purge_sizes(&doomed);
    let mut assets: Vec<Emptied> = doomed
        .into_iter()
        .zip(sizes.each)
        .map(|(asset_id, size)| match size {
            Ok(bytes) => Emptied {
                asset_id,
                outcome: Outcome::Planned,
                error: None,
                thumbnails_not_found: false,
                bytes,
            },
            Err(error) => Emptied {
                asset_id,
                outcome: Outcome::Failed,
                error: Some(error.to_string()),
                thumbnails_not_found: false,
                bytes: 0,
            },
        })
        .collect();
    let failed = assets
        .iter()
        .filter(|asset| asset.outcome == Outcome::Failed)
        .count();
    let count = assets.len() - failed;
    let kept = ids(&ws.trash_listing())
        .into_iter()
        .filter(|asset_id| ws.newer_assets().contains(asset_id));
    assets.extend(kept.map(|asset_id| Emptied {
        asset_id,
        outcome: Outcome::Kept,
        error: None,
        thumbnails_not_found: false,
        bytes: 0,
    }));
    Emptying {
        applied: false,
        count,
        bytes: sizes.total,
        failed,
        assets,
    }
}

/// Purge what `plan` names. One that fails is reported, and the rest go on.
#[tracing::instrument(skip_all, fields(assets = plan.count, bytes = plan.bytes))]
fn purge(ws: &mut Workspace, mut plan: Emptying) -> Emptying {
    plan.applied = true;
    let mut left = Vec::new();
    let mut sized_at = Vec::new();
    for asset in &mut plan.assets {
        if asset.outcome != Outcome::Planned {
            continue;
        }
        match ws.purge(&asset.asset_id) {
            Ok(purged) => {
                asset.outcome = Outcome::Purged;
                asset.thumbnails_not_found = purged.pictures_not_found;
            }
            Err(error) => {
                tracing::error!(asset_id = %asset.asset_id, %error, "trash: an asset was not purged");
                asset.outcome = Outcome::Failed;
                asset.error = Some(error.to_string());
                left.push(asset.asset_id);
                sized_at.push(asset.bytes);
            }
        }
    }
    plan.failed += left.len();
    plan.count -= left.len();
    if !left.is_empty() {
        // What was purged cannot be undone, so the report of it never depends on this reading.
        let held = ws.purge_sizes(&left);
        let unread = held.each.iter().zip(sized_at);
        let unread = unread.filter(|(size, _)| size.is_err());
        let still_held = held.total + unread.map(|(_, sized_at)| sized_at).sum::<u64>();
        plan.bytes = plan.bytes.saturating_sub(still_held);
    }
    tracing::info!(
        purged = plan.count,
        failed = plan.failed,
        bytes = plan.bytes,
        "trash: emptied"
    );
    plan
}

/// Run `capsule trash empty`. The records it signs reach a server with the next `push`.
pub(crate) fn empty(args: &AlbumArgs, dry_run: bool, yes: bool) -> Result<()> {
    let mut ws = open(args)?;
    let plan = plan(&ws);
    if dry_run || plan.count == 0 {
        return finish(args.json, &plan, |plan| show(plan, dry_run));
    }
    crate::ask::confirm(yes, question(&plan))?;
    let done = purge(&mut ws, plan);
    finish(args.json, &done, |done| show(done, dry_run))
}

/// What is asked before anything is purged.
fn question(plan: &Emptying) -> String {
    let left_out = if plan.failed > 0 {
        format!(
            "\n{} cannot be read, so this leaves it out.",
            counted(plan.failed)
        )
    } else {
        String::new()
    };
    format!(
        "{MAY_STAY_IN_USE}{left_out}\nDelete {} ({}) from this library for good? This cannot be \
         undone",
        counted(plan.count),
        human_bytes(plan.bytes)
    )
}

/// Print `report` for a person.
fn show(report: &Emptying, dry_run: bool) {
    for asset in &report.assets {
        let asset_id = asset.asset_id;
        match (&asset.error, asset.outcome) {
            (Some(error), _) => eprintln!("{}", format!("{asset_id}: {error}").red()),
            (None, Outcome::Kept) => {
                println!("{asset_id}: kept, because a newer version of Capsule wrote it");
            }
            (None, Outcome::Planned) => println!("{asset_id}"),
            (None, Outcome::Purged | Outcome::Failed) => {}
        }
    }
    let count = counted(report.count);
    let bytes = human_bytes(report.bytes);
    if report.count == 0 && report.failed == 0 {
        println!("There is nothing in the trash to delete.");
    } else if !report.applied && !dry_run {
        println!("Nothing was deleted.");
    } else if dry_run {
        println!("{count} would be deleted for good, {bytes}. {MAY_STAY_IN_USE}");
    } else {
        println!("Deleted {count} for good, {bytes}. {MAY_STAY_IN_USE}");
        println!("If this library is on a server, run `capsule push` to send the change.");
        let unseen = report.assets.iter().filter(|a| a.thumbnails_not_found);
        let unseen = unseen.count();
        if unseen > 0 {
            println!(
                "The thumbnails of {unseen} of these assets were not found in the library's folder \
                 `derivatives`. If that folder is on a disk that is not connected, or was moved, they \
                 are still there and still show the photos. Put it back and run \
                 `capsule library check --repair` to delete them."
            );
        }
    }
}

#[cfg(test)]
mod tests;
