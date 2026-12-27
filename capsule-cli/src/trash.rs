//! `capsule trash list` and `capsule trash empty`: the trash of the library on this computer, which
//! no server is asked about. `trash delete` and `trash restore` are in [`crate::remote`].

use std::collections::HashSet;

use capsule_library::lifecycle::{LifecycleError, TrashEntry, Workspace};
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
    /// What purging it alone frees.
    bytes: u64,
    /// Whether a newer version of Capsule wrote it, so this one does not purge it.
    newer_version: bool,
}

/// What `capsule trash list` found.
#[derive(Debug, Serialize)]
struct Listing {
    /// What purging all of `assets` frees.
    bytes: u64,
    assets: Vec<Listed>,
}

crate::output::complete!(Listing);

/// The trash of `ws` at `now`.
fn listing(ws: &Workspace, now: Timestamp) -> Result<Listing, LifecycleError> {
    let entries = ws.trash_listing();
    let sizes = ws.purge_sizes(&ids(&entries))?;
    let assets = entries.iter().zip(sizes.each).map(|(entry, bytes)| Listed {
        asset_id: entry.asset_id,
        original_filename: ws
            .asset(&entry.asset_id)
            .and_then(|asset| asset.sidecar.original_filename.clone()),
        deleted_at: entry.deleted_at.to_string(),
        retention_until: entry.retention_until.map(|until| until.to_string()),
        restorable: entry.is_restorable_at(now),
        bytes,
        newer_version: ws.newer_assets().contains(&entry.asset_id),
    });
    Ok(Listing {
        bytes: sizes.total,
        assets: assets.collect(),
    })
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
    let listing = listing(&open(args)?, Timestamp::now())?;
    if args.json {
        return print_json(&listing);
    }
    if listing.assets.is_empty() {
        println!("The trash is empty.");
        return Ok(());
    }
    for asset in &listing.assets {
        println!("{}", listed_line(asset));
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
    format!(
        "{}  {}  {name}  {window}{newer}",
        asset.asset_id,
        human_bytes(asset.bytes)
    )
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
}

/// What `capsule trash empty` did, or would.
#[derive(Debug, Serialize)]
struct Emptying {
    /// Whether anything was purged. A dry run purges nothing.
    applied: bool,
    /// The assets purged, or that would be.
    count: usize,
    /// The bytes that freed, or would.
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

/// What emptying the trash of `ws` would do.
fn plan(ws: &Workspace) -> Result<Emptying, LifecycleError> {
    let doomed = ids(&ws.trash_to_empty());
    let bytes = ws.purge_sizes(&doomed)?.total;
    let count = doomed.len();
    let kept = ids(&ws.trash_listing())
        .into_iter()
        .filter(|asset_id| ws.newer_assets().contains(asset_id));
    let outcomes = [(doomed, Outcome::Planned), (kept.collect(), Outcome::Kept)];
    Ok(Emptying {
        applied: false,
        count,
        bytes,
        failed: 0,
        assets: outcomes
            .into_iter()
            .flat_map(|(assets, outcome)| {
                assets.into_iter().map(move |asset_id| Emptied {
                    asset_id,
                    outcome,
                    error: None,
                })
            })
            .collect(),
    })
}

/// Purge what `plan` names. One that fails is reported, and the rest go on.
#[tracing::instrument(skip_all, fields(assets = plan.count, bytes = plan.bytes))]
fn purge(ws: &mut Workspace, mut plan: Emptying) -> Result<Emptying, LifecycleError> {
    plan.applied = true;
    let mut left = HashSet::new();
    for asset in &mut plan.assets {
        if asset.outcome != Outcome::Planned {
            continue;
        }
        match ws.purge(&asset.asset_id) {
            Ok(_) => asset.outcome = Outcome::Purged,
            Err(error) => {
                tracing::error!(asset_id = %asset.asset_id, %error, "trash: an asset was not purged");
                asset.outcome = Outcome::Failed;
                asset.error = Some(error.to_string());
                left.insert(asset.asset_id);
            }
        }
    }
    plan.failed = left.len();
    plan.count -= left.len();
    if !left.is_empty() {
        let left: Vec<Uuid> = left
            .into_iter()
            .filter(|asset_id| ws.asset(asset_id).is_some())
            .collect();
        plan.bytes = plan.bytes.saturating_sub(ws.purge_sizes(&left)?.total);
    }
    tracing::info!(
        purged = plan.count,
        failed = plan.failed,
        bytes = plan.bytes,
        "trash: emptied"
    );
    Ok(plan)
}

/// Run `capsule trash empty`. The records it signs reach a server with the next `push`.
pub(crate) fn empty(args: &AlbumArgs, dry_run: bool, yes: bool) -> Result<()> {
    let mut ws = open(args)?;
    let plan = plan(&ws)?;
    if dry_run || plan.count == 0 {
        return finish(args.json, &plan, |plan| show(plan, dry_run));
    }
    crate::ask::confirm(yes, question(&plan))?;
    let done = purge(&mut ws, plan)?;
    finish(args.json, &done, |done| show(done, dry_run))
}

/// What is asked before anything is purged.
fn question(plan: &Emptying) -> String {
    format!(
        "{MAY_STAY_IN_USE}\nDelete {} ({}) from this library for good? This cannot be undone",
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
    } else if dry_run {
        println!("{count} would be deleted for good, {bytes}. {MAY_STAY_IN_USE}");
    } else {
        println!("Deleted {count} for good, {bytes}. {MAY_STAY_IN_USE}");
        println!("If this library is on a server, run `capsule push` to send the change.");
    }
}

#[cfg(test)]
mod tests;
