//! `capsule stack`: hiding, trashing and restoring photos with everything stacked with them.

use capsule_library::lifecycle::{BulkVerb, LifecycleError};
use eyre::Result;
use serde::Serialize;
use uuid::Uuid;

use crate::album::open;
use crate::cli::{StackArgs, StackCommands};
use crate::failure::usage;
use crate::output::{Done, print_json};

/// One photo that changed, or would.
#[derive(Debug, Serialize)]
struct Change {
    asset_id: Uuid,
    stack_id: Option<Uuid>,
    named: bool,
}

/// Run a `capsule stack` command. The records it signs reach the server with the next `push`.
pub(crate) fn run(command: StackCommands) -> Result<()> {
    let (verb, done, args) = match command {
        StackCommands::Hide { args } => (BulkVerb::Hide, "hidden", args),
        StackCommands::Unhide { args } => (BulkVerb::Unhide, "shown again", args),
        StackCommands::Trash { retain_days, args } => {
            (BulkVerb::Trash(retain_days), "moved to the trash", args)
        }
        StackCommands::Restore { args } => (BulkVerb::Restore, "restored", args),
    };
    let StackArgs {
        asset,
        dry_run,
        confirm_many,
        args,
    } = args;
    let mut ws = open(&args)?;
    let changes = if dry_run {
        ws.plan_bulk(&asset, verb)
    } else {
        ws.apply_bulk(&asset, verb, confirm_many)
    }
    .map_err(|error| match error {
        LifecycleError::BulkOverCap { changes, cap } => usage(format!(
            "{changes} photos would change, more than {cap}. Look at them with --dry-run, then \
             pass --confirm-many"
        )),
        error => error.into(),
    })?;
    if args.json {
        let assets: Vec<Change> = changes
            .iter()
            .map(|change| Change {
                asset_id: change.asset_id,
                stack_id: change.stack_id,
                named: change.named,
            })
            .collect();
        return print_json(&Done(
            serde_json::json!({ "applied": !dry_run, "assets": assets }),
        ));
    }
    for change in &changes {
        println!("{}", change.asset_id);
    }
    let count = changes.len();
    if dry_run {
        println!("{count} photos would be {done}.");
    } else {
        println!("{count} photos {done}.");
    }
    Ok(())
}
