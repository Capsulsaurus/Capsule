//! `capsule moderation`: what the server's operator did to this account, checked against what this
//! library saw before, and the accounts this one blocks (SSoT: [Moderation](https://docs/design/moderation/)).

use std::collections::BTreeSet;

use capsule_core::crypto::moderation_record::{ModerationEntry, RecordFault, RecordOf, explained};
use capsule_library::library::{
    keep_moderation_record, load_moderation_evidence, pin_attestation_keys,
};
use capsule_library::lifecycle::Workspace;
use capsule_sdk::moderation::{Blocked, ModerationClient, ModerationError, ServedRecord};
use capsule_sdk::push::custody::server_origin;
use colored::*;
use eyre::Result;
use serde::Serialize;
use uuid::Uuid;

use crate::album::open;
use crate::cli::ModerationCommands;
use crate::failure::{Failure, Kind, failed};
use crate::output::{self, Done, complete, finish, print_json, print_json_list};
use crate::remote::{self, RemoteConfig, RemoteError};
use crate::session::SessionStore;
use crate::verify::{VerifyOptions, VerifySummary};
use crate::{describe_remote_error, printable, session_store};

/// One thing the operator did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    /// Its number in the record.
    pub seq: u64,
    /// What was done.
    pub action: String,
    /// The photos it was done to. Empty when it was the account.
    pub assets: Vec<String>,
    /// Why, when the operator said.
    pub reason: Option<String>,
    /// When, by the server's clock.
    pub recorded_at: String,
}

impl From<&ModerationEntry> for Entry {
    fn from(entry: &ModerationEntry) -> Self {
        let core = &entry.core;
        Self {
            seq: core.seq,
            action: core.action.clone(),
            assets: core.assets.clone(),
            reason: core.reason.clone(),
            recorded_at: core.recorded_at.clone(),
        }
    }
}

/// Something the server does that its record does not explain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Unexplained {
    /// The account is suspended and no entry says so.
    Suspension,
    /// Actions are listed without a signed entry.
    UnsignedActions {
        /// How many.
        count: usize,
    },
    /// The server has a photo's file, does not serve it, and no entry says why.
    WithheldPhoto {
        /// The photo.
        asset_id: String,
    },
}

/// What `capsule moderation record` found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    /// Since when the account is suspended.
    pub suspended_since: Option<String>,
    /// The entries this library verified, oldest first.
    pub entries: Vec<Entry>,
    /// Why the record the server gave is not the whole one, when it is not.
    pub fault: Option<String>,
    /// What the server does that no entry explains.
    pub unexplained: Vec<Unexplained>,
}

impl output::Report for Report {
    fn shortfall(&self) -> Option<Failure> {
        let kind = if self.fault.is_some() {
            Kind::Integrity
        } else if self.unexplained.is_empty() {
            return None;
        } else {
            Kind::Findings
        };
        Some(Failure::new(
            kind,
            "The server's record does not account for everything. Ask its operator, and keep this \
             library: it holds the entries they signed.",
        ))
    }
}

/// Read the account's record, check it, and keep what is new. With `photos`, also ask whether the
/// server withholds a photo of this library.
///
/// # Errors
///
/// Any [`RemoteError`] of the calls or of the kept entries.
pub async fn record(
    remote: &RemoteConfig,
    store: &SessionStore,
    ws: &Workspace,
    photos: bool,
) -> Result<Report, RemoteError> {
    let origin = server_origin(&remote.sync_endpoint)?;
    let session = remote::resume_session(remote, store).await?;
    let served = async {
        let verify = remote::storage_verify_client(remote, session.clone());
        let published = verify.fetch_attestation_keys().await;
        let published = published.map_err(RemoteError::AttestationKeys)?;
        let keys = pin_attestation_keys(ws.root(), &origin, &published)?.keys;
        let client = ModerationClient::new(session.clone(), &remote.auth_endpoint);
        Ok::<_, RemoteError>((published.server_id, keys, client.record().await?))
    }
    .await;
    remote::checkpoint(store, &session).await;
    let (server_id, keys, served) = served?;
    let verified = if photos {
        Some(remote::verify_storage(remote, store, ws, &VerifyOptions::default()).await?)
    } else {
        None
    };

    let account = ws.user_id().to_string();
    let of = RecordOf {
        account: &account,
        server_id: &server_id,
        keys: &keys,
    };
    let checked = keep_moderation_record(ws.root(), &origin, of, &served.entries)?;
    let kept = load_moderation_evidence(ws.root(), &origin)?;
    Ok(judge(&served, checked, &kept, verified.as_ref()))
}

/// What `served` comes to, `kept` being every entry that was verified.
fn judge(
    served: &ServedRecord,
    checked: Result<(), RecordFault>,
    kept: &[ModerationEntry],
    verified: Option<&VerifySummary>,
) -> Report {
    let told = explained(kept);
    let mut unexplained = Vec::new();
    if served.suspended_since.is_some() && !told.suspended {
        unexplained.push(Unexplained::Suspension);
    }
    if served.unsigned > 0 {
        unexplained.push(Unexplained::UnsignedActions {
            count: served.unsigned,
        });
    }
    let withheld: BTreeSet<&String> = verified
        .into_iter()
        .flat_map(|summary| &summary.outcomes)
        .filter(|asset| asset.blobs.iter().any(|b| b.stored && !b.retrievable))
        .map(|asset| &asset.asset_id)
        .collect();
    unexplained.extend(
        withheld
            .into_iter()
            .filter(|asset| !told.held.contains(*asset))
            .map(|asset_id| Unexplained::WithheldPhoto {
                asset_id: asset_id.clone(),
            }),
    );
    Report {
        suspended_since: served.suspended_since.clone(),
        entries: kept.iter().map(Entry::from).collect(),
        fault: checked.err().map(|fault| fault.to_string()),
        unexplained,
    }
}

/// One account this one blocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Block {
    /// The account.
    pub user_id: Uuid,
    /// When it was first blocked, by the server's clock.
    pub since: String,
}

complete!(Block);

impl From<Blocked> for Block {
    fn from(Blocked { user_id, since }: Blocked) -> Self {
        Self { user_id, since }
    }
}

/// Run `call` as the signed-in account.
async fn as_account<T, F: Future<Output = Result<T, ModerationError>>>(
    remote: &RemoteConfig,
    store: &SessionStore,
    call: impl FnOnce(ModerationClient) -> F,
) -> Result<T, RemoteError> {
    let session = remote::resume_session(remote, store).await?;
    let answer = call(ModerationClient::new(
        session.clone(),
        &remote.auth_endpoint,
    ))
    .await;
    remote::checkpoint(store, &session).await;
    Ok(answer?)
}

/// Block `user_id`.
///
/// # Errors
///
/// Any [`RemoteError`] of the call.
pub async fn block(
    remote: &RemoteConfig,
    store: &SessionStore,
    user_id: Uuid,
) -> Result<Block, RemoteError> {
    let call = |client: ModerationClient| async move { client.block(user_id).await };
    Ok(as_account(remote, store, call).await?.into())
}

/// Lift the block on `user_id`, if there is one.
///
/// # Errors
///
/// Any [`RemoteError`] of the call.
pub async fn unblock(
    remote: &RemoteConfig,
    store: &SessionStore,
    user_id: Uuid,
) -> Result<(), RemoteError> {
    let call = |client: ModerationClient| async move { client.unblock(user_id).await };
    as_account(remote, store, call).await
}

/// Everyone this account blocks.
///
/// # Errors
///
/// Any [`RemoteError`] of the call.
pub async fn blocks(
    remote: &RemoteConfig,
    store: &SessionStore,
) -> Result<Vec<Block>, RemoteError> {
    let call = |client: ModerationClient| async move { client.blocks().await };
    let blocks = as_account(remote, store, call).await?;
    Ok(blocks.into_iter().map(Block::from).collect())
}

/// Run a `capsule moderation` command.
pub(crate) async fn run(command: ModerationCommands) -> Result<()> {
    match command {
        ModerationCommands::Record { no_photos, args } => {
            let ws = open(&args)?;
            let report = record(
                &RemoteConfig::from_env(),
                &session_store()?,
                &ws,
                !no_photos,
            )
            .await
            .map_err(|error| failed(&error, describe_remote_error(&error)))?;
            finish(args.json, &report, show)
        }
        ModerationCommands::Block { args } => {
            let block = block(&RemoteConfig::from_env(), &session_store()?, args.user_id)
                .await
                .map_err(|error| failed(&error, describe_remote_error(&error)))?;
            if args.json {
                return print_json(&block);
            }
            println!("Blocked {}.", block.user_id);
            Ok(())
        }
        ModerationCommands::Unblock { args } => {
            unblock(&RemoteConfig::from_env(), &session_store()?, args.user_id)
                .await
                .map_err(|error| failed(&error, describe_remote_error(&error)))?;
            if args.json {
                return print_json(&Done(serde_json::json!({ "unblocked": args.user_id })));
            }
            println!("Unblocked {}.", args.user_id);
            Ok(())
        }
        ModerationCommands::Blocks { json } => {
            let blocks = blocks(&RemoteConfig::from_env(), &session_store()?)
                .await
                .map_err(|error| failed(&error, describe_remote_error(&error)))?;
            if json {
                return print_json_list("blocks", &blocks);
            }
            if blocks.is_empty() {
                println!("You block nobody.");
            }
            for block in blocks {
                println!("{}  since {}", block.user_id, printable(&block.since));
            }
            Ok(())
        }
    }
}

fn show(report: &Report) {
    if report.entries.is_empty() {
        println!("The operator has done nothing to this account.");
    }
    for entry in &report.entries {
        let reason = entry.reason.as_deref().unwrap_or("no reason given");
        println!(
            "{}  {}  {}",
            printable(&entry.recorded_at),
            printable(&entry.action),
            printable(reason)
        );
        for asset in &entry.assets {
            println!("    photo {}", printable(asset));
        }
    }
    if let Some(since) = &report.suspended_since {
        println!("This account is suspended since {}.", printable(since));
    }
    if let Some(fault) = &report.fault {
        println!("{}", format!("The record is not whole: {fault}.").red());
    }
    for effect in &report.unexplained {
        let line = match effect {
            Unexplained::Suspension => "The account is suspended, and no entry says so.".to_owned(),
            Unexplained::UnsignedActions { count } => {
                format!("{count} actions have no signed entry.")
            }
            Unexplained::WithheldPhoto { asset_id } => {
                format!("Photo {asset_id} is not served, and no entry says why.")
            }
        };
        println!("{}", line.red());
    }
}

#[cfg(test)]
mod tests;
