//! `capsule contact`: showing and confirming another account's identity key ([`contacts`]).

use std::path::Path;

use capsule_library::lifecycle::{ContactStanding, LifecycleError};
use colored::*;
use eyre::{Result, eyre};
use uuid::Uuid;

use crate::cli::commands::ContactCommands;
use crate::remote::contacts::{self, Contact};
use crate::remote::{RemoteConfig, RemoteError};
use crate::{NOT_AUTHENTICATED, describe_remote_error, open_workspace, session_store};

/// Run a `capsule contact` command.
pub(crate) async fn run(command: ContactCommands) -> Result<()> {
    match command {
        ContactCommands::Show {
            user_id,
            library,
            passphrase_stdin,
            json,
        } => look(user_id, None, &library, passphrase_stdin, json).await,
        ContactCommands::Verify {
            user_id,
            number,
            library,
            passphrase_stdin,
            json,
        } => look(user_id, Some(&number), &library, passphrase_stdin, json).await,
    }
}

async fn look(
    user_id: Uuid,
    number: Option<&str>,
    library: &Path,
    passphrase_stdin: bool,
    json: bool,
) -> Result<()> {
    let mut workspace = open_workspace(library, passphrase_stdin)?;
    let contact = contacts::contact(
        &RemoteConfig::from_env(),
        &session_store()?,
        &mut workspace,
        user_id,
        number,
    )
    .await
    .map_err(|error| eyre!("{}", reason(&error)))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&contact)?);
        return Ok(());
    }
    println!("{}\n", lay_out(&contact).bold());
    let line = standing_line(contact.standing);
    match contact.standing {
        ContactStanding::Verified => println!("{}", line.green()),
        ContactStanding::Changed => println!("{}", line.red()),
        ContactStanding::Unknown | ContactStanding::Unverified => println!("{}", line.yellow()),
    }
    Ok(())
}

/// The number on three lines of four groups.
fn lay_out(contact: &Contact) -> String {
    let groups: Vec<_> = contact.safety_number.split(' ').collect();
    groups
        .chunks(4)
        .map(|line| format!("    {}", line.join(" ")))
        .collect::<Vec<_>>()
        .join("\n")
}

fn standing_line(standing: ContactStanding) -> &'static str {
    match standing {
        ContactStanding::Unknown | ContactStanding::Unverified => {
            "You have not compared this number. Have the other person read theirs to you, in \
             person or on a call, then run 'capsule contact verify' with it."
        }
        ContactStanding::Verified => "You compared this number before, and it is the same.",
        ContactStanding::Changed => {
            "This person's key changed since you compared it, and the new one is refused. They may \
             have replaced their keys, or somebody may be between you. Ask them, and compare the \
             new number before you go on."
        }
    }
}

fn reason(error: &RemoteError) -> String {
    match error {
        RemoteError::NotAuthenticated => NOT_AUTHENTICATED.to_owned(),
        RemoteError::Lifecycle(LifecycleError::SafetyNumberDiffers) => {
            "The numbers differ, so nothing was confirmed. Check that you both read the number for \
             each other. If it still differs, somebody may be between you: do not share with this \
             account."
                .to_owned()
        }
        other => describe_remote_error(other),
    }
}

#[cfg(test)]
mod tests;
