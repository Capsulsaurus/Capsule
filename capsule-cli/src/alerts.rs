//! What needs the user's attention, for `capsule status`.
//!
//! The decision is the one every client asks, [`capsule_core::notify::evaluate`]. This module only
//! gathers what it decides from: the sync store and the library say what is behind, what waits in
//! quarantine and when the recovery secret is to be checked; the server says how the quota stands
//! and what waits in the inbox. A class whose facts could not be read is named, so that silence is
//! never taken for "nothing is wrong".

use std::time::Duration;

use capsule_core::notify::{
    Alert, AlertClass, NotifyInput, QuotaAdvisory, QuotaFacts, SyncFacts, evaluate,
};
use capsule_library::lifecycle::Workspace;
use capsule_sdk::auth::Session;
use capsule_sdk::client::AuthenticatedClient;
use capsule_sdk::drop_inbox::DropInboxClient;
use capsule_sdk::rest;
use colored::Colorize as _;
use eyre::{Result, WrapErr as _, eyre};
use jiff::Timestamp;
use serde::Serialize;

use crate::db::LocalDb;
use crate::peer::{PeerState, quarantined};
use crate::peering_state::feed_asset_uuid;
use crate::remote::{self, RemoteConfig, recovery_kit};
use crate::session::SessionStore;
use crate::syncstore;
use crate::syncverify::HoldState;

/// How long one question to the server may take. The status is worth having without the answer.
const ASK_TIMEOUT: Duration = Duration::from_secs(10);

/// The conditions that hold now, and the ones that could not be judged.
#[derive(Debug, Serialize)]
pub(crate) struct AlertReport {
    /// Every alert that is true, by class.
    pub raised: Vec<Alert>,
    /// The classes whose facts were not read: no library was named, nobody is signed in, or the
    /// server did not answer.
    pub unchecked: Vec<AlertClass>,
}

impl AlertReport {
    /// Judge every class it can at `now`. `server_answers` is whether the server is worth asking.
    #[tracing::instrument(skip_all, fields(library = library.is_some(), server_answers))]
    pub(crate) async fn collect(
        db: &LocalDb,
        library: Option<&Workspace>,
        remote: &RemoteConfig,
        store: &SessionStore,
        server_answers: bool,
        now: Timestamp,
    ) -> Self {
        let mut input = NotifyInput::default();
        let mut unchecked = Vec::new();
        let mut read = |classes: &[AlertClass], outcome: Result<()>| {
            if let Err(error) = outcome {
                tracing::warn!(?classes, "alerts: not judged: {error:#}");
                unchecked.extend(classes);
            }
        };

        let no_library = || eyre!("no library was named");
        let sync = match library {
            Some(library) => sync_facts(db, library).await,
            None => Err(no_library()),
        };
        read(
            &[AlertClass::SyncStale],
            sync.map(|facts| input.sync = Some(facts)),
        );
        let recovery = library.ok_or_else(no_library).and_then(|library| {
            recovery_kit::facts(library, now).wrap_err("the schedule of recovery checks")
        });
        read(
            &[AlertClass::RecoveryCheckDue],
            recovery.map(|facts| input.recovery = facts),
        );

        let session = if server_answers {
            remote::resume_session(remote, store)
                .await
                .wrap_err("no session to ask the server with")
        } else {
            Err(eyre!("the server did not answer"))
        };
        match session {
            Ok(session) => {
                read(
                    &[AlertClass::QuotaSoft, AlertClass::QuotaGraceExpiring],
                    in_time(quota(remote, session.clone()))
                        .await
                        .map(|state| input.quota = Some(QuotaFacts { state })),
                );
                read(
                    &[AlertClass::DropPending],
                    in_time(waiting(remote, session.clone()))
                        .await
                        .map(|count| input.drops_pending = count),
                );
                remote::checkpoint(store, &session).await;
            }
            Err(error) => read(
                &[
                    AlertClass::QuotaSoft,
                    AlertClass::QuotaGraceExpiring,
                    AlertClass::DropPending,
                ],
                Err(error),
            ),
        }

        let held = match library {
            Some(library) => quarantine(db, library).await,
            None => Err(no_library()),
        };
        read(
            &[AlertClass::QuarantinePending],
            held.map(|count| input.quarantine_pending = count),
        );

        unchecked.sort_unstable();
        Self {
            raised: evaluate(&input, now),
            unchecked,
        }
    }

    pub(crate) fn display(&self) {
        println!("{}", "Needs Your Attention:".bright_yellow().bold());
        for alert in &self.raised {
            println!("  {}", sentence(alert).yellow());
        }
        if self.raised.is_empty() {
            println!("  {}", "Nothing.".dimmed());
        }
        if !self.unchecked.is_empty() {
            let names: Vec<_> = self.unchecked.iter().map(|class| class.as_str()).collect();
            println!("  {} {}", "Not checked:".dimmed(), names.join(", "));
            println!(
                "  {}",
                "To check everything, name the library with --library, sign in, and run 'capsule \
                 sync' once."
                    .dimmed()
            );
        }
    }
}

/// What frees storage. Trash counts in full, so it does not do so at once (design/quota A3).
const MAKE_ROOM: &str = "Delete photos you do not need with 'capsule trash delete': their space is \
                         free once their time in the trash ends. Or ask whoever runs the server \
                         for more.";

/// What a person is told, and the command that settles it.
pub(crate) fn sentence(alert: &Alert) -> String {
    let param = |name: &str| alert.params.get(name).map_or("", String::as_str);
    match alert.class {
        AlertClass::SyncStale => format!(
            "{} change(s) have not reached the server, and the last sync was {} days ago. Run \
             'capsule push' and 'capsule sync'.",
            param("count"),
            param("days_behind")
        ),
        AlertClass::RecoveryCheckDue if param("recovery") == "rewrap" => {
            "Your recovery secret failed several checks. Store a new one with 'capsule auth escrow \
             --replace'."
                .to_owned()
        }
        AlertClass::RecoveryCheckDue => "It is time to check that you still have your recovery \
             secret: run 'capsule auth recovery --check'."
            .to_owned(),
        AlertClass::QuotaSoft => format!("Your storage is almost full. {MAKE_ROOM}"),
        AlertClass::QuotaGraceExpiring if param("grace") == "expired" => format!(
            "Your storage is full, and the server now refuses edits as well as uploads. {MAKE_ROOM}"
        ),
        AlertClass::QuotaGraceExpiring => {
            format!("Your storage is full, and the server refuses new uploads. {MAKE_ROOM}")
        }
        AlertClass::QuarantinePending => format!(
            "{} item(s) are in quarantine and wait for your decision. See 'capsule library \
             quarantine', 'capsule sync' and 'capsule peer status'.",
            param("count")
        ),
        AlertClass::DropPending => format!(
            "{} file(s) sent through your upload links wait for you: run 'capsule drop list'.",
            param("count")
        ),
    }
}

async fn in_time<T>(asking: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(ASK_TIMEOUT, asking)
        .await
        .map_err(|_| eyre!("the server did not answer in {}s", ASK_TIMEOUT.as_secs()))?
}

/// When the last sync ended, and how many assets of `library` the server is not known to hold as
/// they are here.
///
/// # Errors
///
/// The store cannot be read, or no sync has ended on this device since it keeps that date, so
/// nothing says how long the changes have waited.
async fn sync_facts(db: &LocalDb, library: &Workspace) -> Result<SyncFacts> {
    let last_completed_sync = syncstore::last_completed_sync(db)
        .await?
        .ok_or_else(|| eyre!("no sync has ended on this device"))?;
    let served: std::collections::HashMap<_, _> = syncstore::verified_heads(db)
        .await?
        .into_iter()
        .filter_map(|(asset, head)| Some((feed_asset_uuid(&asset)?, head.record)))
        .collect();
    let behind = library
        .local_heads()
        .into_iter()
        .filter(|(asset, head)| match served.get(asset) {
            Some(served) => served != head,
            // The feed has not shown it since it was pushed. A receipt proves that it was, and only
            // for the asset as it was created.
            None => !library.create_is_receipted(asset),
        })
        .count();
    Ok(SyncFacts {
        last_completed_sync,
        unsynced_changes: behind as u64,
    })
}

/// Everything set aside for a person: files a repair moved, entries of the feed that were refused,
/// and hand-offs the server refused.
async fn quarantine(db: &LocalDb, library: &Workspace) -> Result<u64> {
    let refused = syncstore::unverified(db)
        .await?
        .iter()
        .filter(|entry| entry.state == HoldState::Quarantined)
        .count();
    let peers = PeerState::for_device(library.device_id())?;
    let handed_off = quarantined(&peers.inbox())?.len();
    Ok((library.quarantined().len() + refused + handed_off) as u64)
}

/// How the account's storage stands.
async fn quota(remote: &RemoteConfig, session: Session) -> Result<QuotaAdvisory> {
    let client = AuthenticatedClient::new(&remote.sync_endpoint, session)?;
    let answer = client
        .get_quota(rest::GetQuotaParamsRequired {
            x_capsule_protocol: capsule_core::crypto::primitives::PROTOCOL_VERSION.into(),
        })
        .await
        .map_err(|error| eyre!("the quota was not read: {error}"))?
        .into_inner();
    serde_json::from_value(serde_json::Value::String(answer.state))
        .wrap_err("the server names a quota state this version does not know")
}

/// How many guest files wait in the inbox.
async fn waiting(remote: &RemoteConfig, session: Session) -> Result<u64> {
    let inbox = DropInboxClient::new(session, &remote.sync_endpoint)?;
    Ok(inbox.list().await?.len() as u64)
}

#[cfg(test)]
mod tests;
