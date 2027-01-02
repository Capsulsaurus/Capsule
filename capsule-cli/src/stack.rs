//! `capsule stack`: hiding, trashing and restoring photos with everything stacked with them.

use capsule_library::lifecycle::{BulkVerb, LifecycleError, Workspace};
use eyre::Result;
use serde::Serialize;
use uuid::Uuid;

use crate::cli::{StackArgs, StackCommands};
use crate::failure::{Failure, usage};
use crate::left_behind::{self, LeftFile};
use crate::output::{Report, finish};
use crate::remote::RemoteConfig;
use crate::share::{self, LinksAfterHiding};

/// One photo that changed, or would.
#[derive(Debug, Serialize)]
struct Change {
    asset_id: Uuid,
    stack_id: Option<Uuid>,
    named: bool,
}

/// What a run changed, or would.
#[derive(Debug, Serialize)]
struct Changed {
    applied: bool,
    assets: Vec<Change>,
    /// The files that did not go to the trash, or come back, with their photo.
    left_behind: Vec<LeftFile>,
    /// The links that still show what was hidden, of a run that hid something.
    #[serde(skip_serializing_if = "Option::is_none")]
    share_links: Option<LinksAfterHiding>,
}

impl Report for Changed {
    fn shortfall(&self) -> Option<Failure> {
        left_behind::sentence(&self.left_behind).map(Failure::partial)
    }
}

/// Run a `capsule stack` command. The records it signs reach the server with the next `push`.
pub(crate) async fn run(command: StackCommands) -> Result<()> {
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
    let (mut ws, gate) = crate::open_gated(&args.library, args.passphrase_stdin)?;
    if matches!(verb, BulkVerb::Unhide) {
        // Every other command shows the photo from then on.
        gate.open(&ws)?;
    }
    let mut changed = change(&mut ws, &asset, verb, dry_run, confirm_many)?;
    if changed.applied && verb == BulkVerb::Hide {
        // With the photos that were hidden already, so that the same command again asks again.
        let hidden = ws.hidden_files(Some(&asset));
        changed.share_links = Some(match crate::session_store() {
            Ok(store) => share::after_hiding(&RemoteConfig::from_env(), &store, &hidden).await,
            Err(error) => LinksAfterHiding::unchecked(format!("{error}.")),
        });
    }
    finish(args.json, &changed, |changed| {
        for change in &changed.assets {
            println!("{}", change.asset_id);
        }
        let count = changed.assets.len();
        if dry_run {
            println!("{count} photos would be {done}.");
        } else {
            println!("{count} photos {done}.");
        }
        left_behind::show(&changed.left_behind);
        if let Some(links) = &changed.share_links {
            share::render_after_hiding(links);
        }
    })
}

/// Do `verb` on `named`, or with `dry_run` tell what it would change.
fn change(
    ws: &mut Workspace,
    named: &[Uuid],
    verb: BulkVerb,
    dry_run: bool,
    confirm_many: bool,
) -> Result<Changed> {
    let changes = if dry_run {
        ws.plan_bulk(named, verb)
    } else {
        ws.apply_bulk(named, verb, confirm_many)
    }
    .map_err(|error| match error {
        LifecycleError::BulkOverCap { changes, cap } => usage(format!(
            "{changes} photos would change, more than {cap}. Look at them with --dry-run, then \
             pass --confirm-many"
        )),
        error => error.into(),
    })?;
    let mut left_behind = Vec::new();
    if !dry_run && matches!(verb, BulkVerb::Trash(_) | BulkVerb::Restore) {
        let mut photos: Vec<Uuid> = changes.iter().map(|change| change.asset_id).collect();
        photos.extend(named);
        left_behind = left_behind::of(ws, &photos);
    }
    Ok(Changed {
        applied: !dry_run,
        assets: changes
            .iter()
            .map(|change| Change {
                asset_id: change.asset_id,
                stack_id: change.stack_id,
                named: change.named,
            })
            .collect(),
        left_behind,
        share_links: None,
    })
}

#[cfg(test)]
mod tests;
