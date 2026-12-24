//! `capsule device`: the account's devices. What a command does is in [`crate::remote::devices`]; this
//! module asks, prints and words the refusals.

use std::io::BufRead;
use std::path::Path;

use capsule_core::crypto::primitives::DeviceTier;
use colored::*;
use dialoguer::{Confirm, Password};
use eyre::{Result, eyre};
use serde::Serialize;
use uuid::Uuid;

use crate::cli::commands::DeviceCommands;
use crate::remote::devices::{self, Comparison, DeviceAdded, JoinCode, ListedDevice};
use crate::remote::{RemoteConfig, RemoteError};
use crate::{
    NOT_AUTHENTICATED, as_capsule_cli, describe_remote_error, open_workspace, read_password,
    session_store,
};

/// One line of `--json` output of a ceremony.
#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event<'a> {
    /// The code to join with.
    Code(&'a JoinCode),
    /// The safety code to compare. The next line of stdin is what the other device shows.
    Compare(&'a Comparison),
    /// The device was added.
    Added(DeviceAdded),
    /// This device joined.
    Joined {
        /// This device.
        device_id: Uuid,
    },
}

/// Run a `capsule device` command.
pub(crate) async fn run(command: DeviceCommands) -> Result<()> {
    match command {
        DeviceCommands::Add {
            library,
            passphrase_stdin,
            json,
        } => add(&library, passphrase_stdin, json).await,
        DeviceCommands::Join {
            code,
            library,
            passphrase_stdin,
            json,
        } => join(&code, &library, passphrase_stdin, json).await,
        DeviceCommands::List {
            library,
            passphrase_stdin,
            json,
        } => list(&library, passphrase_stdin, json).await,
        DeviceCommands::Remove {
            device_id,
            library,
            passphrase_stdin,
            yes,
            json,
        } => remove(device_id, &library, passphrase_stdin, yes, json).await,
    }
}

fn print_event(event: &Event<'_>) {
    match serde_json::to_string(event) {
        Ok(line) => println!("{line}"),
        Err(error) => tracing::error!(%error, "an event could not be printed"),
    }
}

/// Have the user compare the safety code. With `json` the caller types what the other device
/// shows, so a script that does not know it cannot agree.
fn compare(comparison: &Comparison, json: bool) -> bool {
    if json {
        print_event(&Event::Compare(comparison));
        let mut line = String::new();
        return std::io::stdin().lock().read_line(&mut line).is_ok()
            && same_code(&line, &comparison.safety_code);
    }
    println!(
        "Both devices now show a code. This one shows:\n\n    {}\n",
        comparison.safety_code.bold()
    );
    Confirm::new()
        .with_prompt("Does the other device show exactly the same code?")
        .default(false)
        .interact()
        .unwrap_or(false)
}

/// Whether `typed` is `code`, however its digits are spaced.
fn same_code(typed: &str, code: &str) -> bool {
    let digits = |text: &str| -> String { text.chars().filter(|c| !c.is_whitespace()).collect() };
    digits(typed) == digits(code)
}

async fn add(library: &Path, passphrase_stdin: bool, json: bool) -> Result<()> {
    // The passphrase is this device's own proof that its owner is the one adding a device.
    let mut workspace = open_workspace(library, passphrase_stdin)?;
    let show = |code: &JoinCode| {
        if json {
            print_event(&Event::Code(code));
        } else {
            println!(
                "Sign in on the other device, then run there:\n\n    capsule device join {} \
                 --library <PATH>\n\nTo type less, use the digits {} as the code. Either works \
                 once, for 10 minutes.",
                code.code,
                code.digits.bold()
            );
        }
    };
    let added = devices::device_add(
        &RemoteConfig::from_env(),
        &session_store()?,
        &mut workspace,
        show,
        |comparison| compare(comparison, json),
    )
    .await
    .map_err(|error| eyre!("No device was added: {}", reason(&error)))?;
    if json {
        print_event(&Event::Added(added));
        return Ok(());
    }
    if added.joined {
        println!(
            "{}",
            format!(
                "The other device is part of your account ({}).",
                added.device_id
            )
            .green()
        );
    } else {
        println!(
            "{}",
            format!(
                "The other device ({}) is listed in your account, and did not say that it has its \
                 library. If it shows an error, remove it with 'capsule device remove {}' and add \
                 it again.",
                added.device_id, added.device_id
            )
            .yellow()
        );
    }
    Ok(())
}

async fn join(code: &str, library: &Path, passphrase_stdin: bool, json: bool) -> Result<()> {
    let passphrase = zeroize::Zeroizing::new(if passphrase_stdin {
        read_password(Some("--passphrase-stdin"), String::new())?
    } else {
        Password::new()
            .with_prompt("New library passphrase")
            .with_confirmation(
                "Repeat the library passphrase",
                "The passphrases do not match.",
            )
            .interact()?
    });
    let workspace = devices::device_join(
        &RemoteConfig::from_env(),
        &session_store()?,
        library,
        passphrase.as_bytes(),
        DeviceTier::Normal.params(),
        code,
        |comparison| compare(comparison, json),
    )
    .await
    .map_err(|error| eyre!("This device did not join: {}", reason(&error)))?;
    let workspace = as_capsule_cli(workspace);
    if json {
        print_event(&Event::Joined {
            device_id: workspace.device_id(),
        });
    } else {
        println!(
            "{}",
            format!(
                "This device is part of your account ({}). Run 'capsule sync --library {}' next.",
                workspace.device_id(),
                library.display()
            )
            .green()
        );
    }
    Ok(())
}

async fn list(library: &Path, passphrase_stdin: bool, json: bool) -> Result<()> {
    let workspace = open_workspace(library, passphrase_stdin)?;
    let listed = devices::device_list(&RemoteConfig::from_env(), &session_store()?, &workspace)
        .await
        .map_err(|error| eyre!("The devices could not be listed: {}", reason(&error)))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&listed)?);
        return Ok(());
    }
    for device in &listed {
        println!("{}", device_line(device));
    }
    Ok(())
}

/// One line of `capsule device list`.
fn device_line(device: &ListedDevice) -> String {
    let state = match (&device.removed_at, device.this_device) {
        (Some(at), _) => format!("removed {at}"),
        (None, true) => "this device".to_owned(),
        (None, false) => "active".to_owned(),
    };
    format!("{}  added {}  {state}", device.device_id, device.added_at)
}

async fn remove(
    device_id: Uuid,
    library: &Path,
    passphrase_stdin: bool,
    yes: bool,
    json: bool,
) -> Result<()> {
    let mut workspace = open_workspace(library, passphrase_stdin)?;
    let confirmed = yes
        || Confirm::new()
            .with_prompt("What that device has not pushed stays only there. Remove it?")
            .default(false)
            .interact()?;
    if !confirmed {
        println!("Nothing changed.");
        return Ok(());
    }
    let done = devices::device_remove(
        &RemoteConfig::from_env(),
        &session_store()?,
        &mut workspace,
        device_id,
    )
    .await
    .map_err(|error| eyre!("The device was not removed: {}", reason(&error)))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&done)?);
        return Ok(());
    }
    if done.removed {
        println!("{}", "The device is removed from your account.".green());
        if done.new_album_keys {
            println!("Run 'capsule push' to give your albums new keys.");
        }
    } else {
        println!("That device was removed before.");
    }
    println!("{}", NOT_LOCKED_OUT.yellow());
    Ok(())
}

/// What removing a device does not do.
const NOT_LOCKED_OUT: &str = "If somebody else has that device or a copy of it, they still have \
                              your account's keys. Run 'capsule auth rotate-keys' to replace them.";

/// Why a command stopped, in words for the person at one of the two devices.
fn reason(error: &RemoteError) -> String {
    match error {
        RemoteError::NotAuthenticated => NOT_AUTHENTICATED.to_owned(),
        RemoteError::CodeNotConfirmed => {
            "the codes were not confirmed to match. Say no on the other device too. If the codes \
             really differed, somebody may be between the two devices: try again on another \
             network."
                .to_owned()
        }
        RemoteError::OtherAccount => {
            "the other device belongs to another account than the one signed in here.".to_owned()
        }
        other => describe_remote_error(other),
    }
}

#[cfg(test)]
mod tests;
