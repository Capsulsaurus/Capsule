//! `capsule auth two-factor`: an authenticator app as the account's second factor.

use colored::Colorize as _;
use dialoguer::Input;
use eyre::Result;
use secrecy::ExposeSecret as _;
use serde::Serialize;
use zeroize::Zeroizing;

use crate::cli::TwoFactorCommands;
use crate::failure::{failed, usage};
use crate::output::{Done, print_event, print_json};
use crate::remote::{self, RemoteConfig, RemoteError};
use crate::{ask, describe_remote_error, read_password, session_store};

/// One line of `capsule auth two-factor enable --json`.
#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event<'a> {
    /// The address an authenticator app takes. It holds the shared secret and is shown once. The
    /// next line of stdin is a code from the app.
    Enrollment { provisioning_uri: &'a str },
    /// The account asks for a code at every sign-in from now on.
    Enabled,
}

/// Run a `capsule auth two-factor` command.
pub(crate) async fn run(command: TwoFactorCommands) -> Result<()> {
    match command {
        TwoFactorCommands::Enable { json } => enable(json).await,
        TwoFactorCommands::Disable { code_stdin, json } => disable(code_stdin, json).await,
    }
}

/// Read an authenticator code: from the next line of stdin with `stdin`, or by asking.
pub(crate) fn read_code(stdin: bool) -> Result<Zeroizing<String>> {
    if stdin {
        return Ok(Zeroizing::new(read_password(
            Some("--code-stdin"),
            String::new(),
        )?));
    }
    if !ask::can_ask() {
        return Err(usage(
            "This account asks for an authenticator code, and there is no terminal to ask at. \
             Give --code-stdin to read it from the next line of stdin.",
        ));
    }
    Ok(Zeroizing::new(
        Input::new()
            .with_prompt("Authenticator code")
            .interact_text()?,
    ))
}

async fn enable(json: bool) -> Result<()> {
    let (remote, store) = (RemoteConfig::from_env(), session_store()?);
    let refused = |error: &RemoteError| {
        failed(
            error,
            format!(
                "Two-factor authentication is not on: {}",
                describe_remote_error(error)
            ),
        )
    };
    let uri = remote::two_factor_begin(&remote, &store)
        .await
        .map_err(|error| refused(&error))?;
    let code = if json {
        print_event(&Event::Enrollment {
            provisioning_uri: uri.expose_secret(),
        })?;
        ask::answer()?
    } else {
        println!(
            "Add this address to your authenticator app. It is shown once:\n\n    {}\n",
            uri.expose_secret()
        );
        if ask::can_ask() {
            read_code(false)?
        } else {
            ask::answer()?
        }
    };
    remote::two_factor_confirm(&remote, &store, code.trim())
        .await
        .map_err(|error| refused(&error))?;
    if json {
        print_event(&Event::Enabled)?;
    } else {
        println!(
            "{}",
            "Two-factor authentication is on. Every sign-in asks for a code from now on.".green()
        );
    }
    Ok(())
}

async fn disable(code_stdin: bool, json: bool) -> Result<()> {
    let (remote, store) = (RemoteConfig::from_env(), session_store()?);
    let code = read_code(code_stdin)?;
    remote::two_factor_disable(&remote, &store, code.trim())
        .await
        .map_err(|error| {
            failed(
                &error,
                format!(
                    "Two-factor authentication was not turned off: {}",
                    describe_remote_error(&error)
                ),
            )
        })?;
    if json {
        return print_json(&Done(serde_json::json!({ "enabled": false })));
    }
    println!("{}", "Two-factor authentication is off.".green());
    Ok(())
}
