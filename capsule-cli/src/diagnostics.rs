//! `capsule diagnostics`: the developer page as a command.
//!
//! The transfers and the servers are this process's own, so a command that has talked to nobody
//! shows none. `--ask-server` reads the server's public record first, whose answer carries its
//! protocol window. Nothing in the document is sent anywhere.

use capsule_sdk::cache_budget::DesktopConnectionClass;
use capsule_sdk::diagnostics::{TransferTally, snapshot};
use eyre::Result;

use crate::cache::{PathFlags, path_plan, path_snapshot};
use crate::failure::failed;
use crate::output::print_json;
use crate::{describe_remote_error, remote};

/// Run `capsule diagnostics` for the path `flags` describe.
#[tracing::instrument(skip_all, fields(ask_server))]
pub(crate) async fn run(flags: PathFlags, ask_server: bool, json: bool) -> Result<()> {
    if ask_server {
        remote::sign_in_options(&remote::RemoteConfig::from_env())
            .await
            .map_err(|error| {
                let reason = describe_remote_error(&error);
                failed(&error, format!("The server was not asked: {reason}"))
            })?;
    }
    let source = DesktopConnectionClass::new();
    let snapshot = snapshot(
        &path_snapshot(&source, flags),
        &path_plan(&source, flags),
        TransferTally::default(),
    );
    if json {
        return print_json(&snapshot);
    }
    print!("{}", snapshot.to_text());
    Ok(())
}
