//! `capsule-server moderation …`: reading the report queue, and acting on it.
//!
//! Every act is a dry run without `--apply`, and leaves a signed entry in the record the account
//! reads.

use std::fmt::Write as _;

use clap::{Args, Subcommand};
use color_eyre::eyre::{Result, eyre};

use super::BackendArgs;
use super::account::{OneAccount, Outcome, RunArgs, closed, no_such_account, verb};
use crate::auth::administration::AccountAdministration;
use crate::blob::ContentAddress;
use crate::gc::Mode;
use crate::index::ServingHold;
use crate::moderation::ModerationAdministration;
use crate::moderation::administration::{HeldAsset, HoldReport, Holder};
use crate::store::AssetId;

/// The operator's moderation commands (#476, #1455).
#[derive(Debug, Subcommand)]
pub enum ModerationCommand {
    /// List every federated report on file, oldest first.
    Reports {
        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// List every asset that holds the bytes a report names.
    Holders {
        /// The content hash, 64 lowercase hex digits, as a report states it.
        #[arg(value_name = "HASH")]
        hash: String,

        /// Where state lives.
        #[command(flatten)]
        backend: BackendArgs,
    },

    /// Suspend an account: it adds and shares nothing more, and keeps reading, deleting and
    /// signing out.
    ///
    /// Its data is untouched and `reinstate` lifts it. The account reads that it happened.
    Suspend {
        /// Which account.
        #[command(flatten)]
        account: OneAccount,

        /// Why.
        #[command(flatten)]
        act: ActArgs,
    },

    /// Lift an account's suspension. The record keeps both.
    Reinstate {
        /// Which account.
        #[command(flatten)]
        account: OneAccount,

        /// Why.
        #[command(flatten)]
        act: ActArgs,
    },

    /// Stop serving one asset. The hold deletes no byte, and keeps none.
    ///
    /// An asset its owner deletes is still purged when its time in the trash ends, held or not.
    /// Copy the bytes first where you must keep them.
    ///
    /// Lists every other asset with the same bytes. None of them is held with it: decide each.
    Hold {
        /// The asset.
        #[arg(value_name = "ASSET_ID")]
        asset: String,

        /// The hold is a legal duty, which lifts only with it, rather than a takedown. It does not
        /// keep the bytes either: the owner's delete still purges them.
        #[arg(long)]
        legal: bool,

        /// Why.
        #[command(flatten)]
        act: ActArgs,
    },

    /// Serve a held asset again.
    Release {
        /// The asset.
        #[arg(value_name = "ASSET_ID")]
        asset: String,

        /// Why.
        #[command(flatten)]
        act: ActArgs,
    },
}

/// Why an act is done, and how it runs.
#[derive(Debug, Args)]
pub struct ActArgs {
    /// Why. The account reads it, so leave it out where you may not say.
    #[arg(long, value_name = "TEXT")]
    reason: Option<String>,

    /// How it runs.
    #[command(flatten)]
    run: RunArgs,
}

impl ModerationCommand {
    /// Where state lives.
    pub(super) fn backend(&self) -> &BackendArgs {
        match self {
            Self::Reports { backend } | Self::Holders { backend, .. } => backend,
            Self::Suspend { act, .. }
            | Self::Reinstate { act, .. }
            | Self::Hold { act, .. }
            | Self::Release { act, .. } => act.run.backend(),
        }
    }
}

/// Perform `command`.
pub(super) async fn perform(
    accounts: &AccountAdministration,
    moderation: &ModerationAdministration,
    command: &ModerationCommand,
) -> Result<Outcome> {
    match command {
        ModerationCommand::Reports { .. } => {
            let reports = moderation.store().pending_reports().await;
            let reports = reports
                .map_err(|error| eyre!("the moderation store could not list reports: {error}"))?;
            tracing::info!(
                reports = reports.len(),
                "an operator read the moderation queue"
            );
            Ok(Outcome::done(super::render_reports(&reports).to_string()))
        }
        ModerationCommand::Holders { hash, .. } => {
            let address = ContentAddress::parse(hash)
                .map_err(|_| eyre!("{hash:?} is not a content hash: 64 lowercase hex digits"))?;
            let holders = moderation.holders(&address).await?;
            let mut text = format!("assets with these bytes: {}\n", holders.len());
            list(&mut text, &holders);
            Ok(Outcome::done(text))
        }
        ModerationCommand::Suspend { account, act } => {
            stand(accounts, moderation, account, act, true).await
        }
        ModerationCommand::Reinstate { account, act } => {
            stand(accounts, moderation, account, act, false).await
        }
        ModerationCommand::Hold { asset, legal, act } => {
            let hold = if *legal {
                ServingHold::LegalHold
            } else {
                ServingHold::Takedown
            };
            hold_asset(moderation, asset, Some(hold), act).await
        }
        ModerationCommand::Release { asset, act } => hold_asset(moderation, asset, None, act).await,
    }
}

async fn stand(
    accounts: &AccountAdministration,
    moderation: &ModerationAdministration,
    account: &OneAccount,
    act: &ActArgs,
    suspend: bool,
) -> Result<Outcome> {
    let selector = account.selector()?;
    let found = accounts.find(&selector).await;
    let Some(found) = found.map_err(|error| eyre!("the account could not be read: {error}"))?
    else {
        return Ok(no_such_account(&selector));
    };
    let user = found.user_id;
    let mode = act.run.mode();
    let reason = act.reason.clone();
    if !moderation.suspend(&user, suspend, reason, mode).await? {
        let stands = if suspend {
            "already suspended"
        } else {
            "not suspended"
        };
        return Ok(Outcome::done(format!(
            "{stands}: {user}. Nothing was changed.\n"
        )));
    }
    let done = if suspend {
        verb(mode, "suspended", "would suspend")
    } else {
        verb(mode, "reinstated", "would reinstate")
    };
    Ok(closed(format!("{done}: {user}\n"), mode))
}

async fn hold_asset(
    moderation: &ModerationAdministration,
    asset: &str,
    hold: Option<ServingHold>,
    act: &ActArgs,
) -> Result<Outcome> {
    let mode = act.run.mode();
    let asset = AssetId::new(asset);
    let report = moderation.hold(&asset, hold, act.reason.clone(), mode);
    Ok(render_hold(&asset, hold, &report.await?, mode))
}

fn render_hold(
    asset: &AssetId,
    hold: Option<ServingHold>,
    report: &HoldReport,
    mode: Mode,
) -> Outcome {
    let of = |held: &HeldAsset| format!("{asset} of {}", held.owner_id);
    match report {
        HoldReport::NoSuchAsset => Outcome::refused(format!("no asset: {asset}\n")),
        HoldReport::Unchanged(held) => {
            let stands = hold.map_or("not held", ServingHold::as_str);
            let mut text = format!("{stands} already: {}. Nothing was changed.\n", of(held));
            others(&mut text, held);
            Outcome::done(text)
        }
        HoldReport::Applied(held) => {
            let done = match hold {
                Some(ServingHold::Takedown) => verb(mode, "taken down", "would take down"),
                Some(ServingHold::LegalHold) => {
                    verb(mode, "held for a legal duty", "would hold for a legal duty")
                }
                None => verb(mode, "released", "would release"),
            };
            let mut text = format!("{done}: {}\n", of(held));
            others(&mut text, held);
            closed(text, mode)
        }
    }
}

fn others(text: &mut String, held: &HeldAsset) {
    if !held.others.is_empty() {
        let _ = writeln!(
            text,
            "other assets with the same bytes, not changed: {}",
            held.others.len()
        );
        list(text, &held.others);
    }
}

fn list(text: &mut String, holders: &[Holder]) {
    for holder in holders {
        let hold = holder.hold.map_or("not held", ServingHold::as_str);
        let _ = writeln!(
            text,
            "  {} of {} in album {} ({hold})",
            holder.asset_id, holder.owner_id, holder.album_id
        );
    }
}
