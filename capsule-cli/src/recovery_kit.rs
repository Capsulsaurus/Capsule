//! `capsule auth recovery-kit`, `capsule auth recovery --check` and `--restore`, and recovering from
//! a kit ([`crate::remote::recovery_kit`]).

use std::path::Path;

use capsule_core::crypto::primitives::Argon2Params;
use colored::*;
use eyre::{Result, eyre};
use zeroize::Zeroizing;

use crate::failure::failed;
use crate::output::print_json;
use crate::remote::recovery_kit::{self, KitStanding};
use crate::remote::{RemoteConfig, RemoteError, approximate_wait};
use crate::{
    NOT_AUTHENTICATED, RecoverReport, describe_remote_error, open_workspace, read_password,
    session_store,
};

/// What `capsule auth escrow` says once recovery is set up.
pub(crate) const OFFER: &str = "The recovery secret works only with the backup on your server. To \
                                keep a copy of that backup yourself, in case the server loses it, \
                                run 'capsule auth recovery-kit'.";

/// `capsule auth recovery-kit`.
pub(crate) async fn write(
    library: &Path,
    out: &Path,
    passphrase_stdin: bool,
    json: bool,
) -> Result<()> {
    let workspace = open_workspace(library, passphrase_stdin)?;
    let written = recovery_kit::write_kit(
        &RemoteConfig::from_env(),
        &session_store()?,
        &workspace,
        out,
    )
    .await
    .map_err(|error| {
        failed(
            &error,
            format!("No recovery kit was written: {}", reason(&error)),
        )
    })?;
    if json {
        return print_json(&written);
    }
    println!(
        "{}",
        format!(
            "The recovery kit is in {}. Albums in it: {}.",
            out.display(),
            written.albums
        )
        .green()
    );
    if !written.up_to_date {
        println!("{}", FROM_THE_COPY.yellow());
    }
    println!("\nPrint this, or write it down:\n\n{}", written.printed);
    println!("{KEEP_APART}");
    Ok(())
}

const FROM_THE_COPY: &str = "The server could not be asked, so the kit holds what this library \
                             last saw. Write another one once you are signed in.";

const KEEP_APART: &str = "Neither part opens anything without your recovery secret. Do not keep \
                          them in one place with it, and keep the file off this machine. The paper \
                          brings your account back; your albums need the file, a device or the \
                          server.";

/// How the kit stands, in a line.
pub(crate) fn kit_line(kit: KitStanding) -> &'static str {
    match kit {
        KitStanding::None => {
            "No recovery kit was written from this library: see 'capsule auth recovery-kit'."
        }
        KitStanding::Current => "Your recovery kit is up to date.",
        KitStanding::Outdated => {
            "Your recovery kit is older than your backup. Write a new one with 'capsule auth \
             recovery-kit'."
        }
    }
}

/// `capsule auth recovery --check`. `stdin` says whether the library passphrase and the recovery
/// secret are read from there.
pub(crate) async fn check(library: &Path, stdin: (bool, bool), json: bool) -> Result<()> {
    let workspace = open_workspace(library, stdin.0)?;
    let secret = Zeroizing::new(read_password(
        stdin.1.then_some("--recovery-secret-stdin"),
        "Recovery secret".to_owned(),
    )?);
    let report = recovery_kit::check(
        &RemoteConfig::from_env(),
        &session_store()?,
        &workspace,
        &secret,
    )
    .await
    .map_err(|error| match &error {
        RemoteError::WrongRecoverySecret => failed(
            &error,
            "That recovery secret does not open your backup. Try again. If you lost it, store a \
             new one with 'capsule auth escrow --replace'.",
        ),
        other => failed(
            other,
            format!("The check could not be made: {}", reason(other)),
        ),
    })?;
    if json {
        return print_json(&report);
    }
    println!("{}", "Your recovery secret works.".green());
    println!("{}", kit_line(report.kit));
    Ok(())
}

/// `capsule auth recovery --restore`.
pub(crate) async fn restore(library: &Path, passphrase_stdin: bool, json: bool) -> Result<()> {
    let mut workspace = open_workspace(library, passphrase_stdin)?;
    let restored =
        recovery_kit::restore(&RemoteConfig::from_env(), &session_store()?, &mut workspace)
            .await
            .map_err(|error| {
                failed(
                    &error,
                    format!("The backup was not stored: {}", reason(&error)),
                )
            })?;
    if json {
        print_json(&restored)?;
    } else if let Some(seconds) = restored.backup_effective_in {
        println!(
            "{}",
            format!(
                "The server has your recovery backup, but it takes effect in {}. Until then the \
                 server gives out an older one, which only the recovery secret from before opens. \
                 Album keys stored: {}.",
                approximate_wait(seconds),
                restored.albums
            )
            .yellow()
        );
    } else if restored.backup || restored.albums > 0 {
        println!(
            "{}",
            format!(
                "The server has your recovery backup again. Album keys stored: {}.",
                restored.albums
            )
            .green()
        );
    } else {
        println!("The server has everything this library has a copy of.");
    }
    Ok(())
}

/// Read the file given with `--kit`.
pub(crate) fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|error| eyre!("{} could not be read: {error}", path.display()))
}

/// `capsule auth recover --kit`.
pub(crate) fn recover(
    kit: &[u8],
    library: &Path,
    secret: &str,
    passphrase: &[u8],
    params: Argon2Params,
    json: bool,
) -> Result<()> {
    let (workspace, contents) =
        recovery_kit::recover_from_kit(kit, library, secret, passphrase, params)
            .map_err(|error| failed(&error, format!("Recovery failed: {}", reason(&error))))?;
    if json {
        return print_json(&RecoverReport {
            library,
            user_id: workspace.user_id(),
            device_id: workspace.device_id(),
            album_keys: contents.albums.is_some(),
            key_replacement_unfinished: workspace.key_replacement_unfinished(),
            account_ended: false,
        });
    }
    println!(
        "{}",
        format!(
            "Recovered. The library at {} opens as your account on this device ({}).",
            library.display(),
            workspace.device_id()
        )
        .green()
    );
    if contents.albums.is_none() {
        println!("{}", NO_ALBUMS.yellow());
    }
    println!("Sign in with 'capsule auth login', then run 'capsule push' and 'capsule sync'.");
    Ok(())
}

const NO_ALBUMS: &str = "The printed part holds no album keys. They come from the kit's file or \
                         from the server.";

fn reason(error: &RemoteError) -> String {
    match error {
        RemoteError::NotAuthenticated => NOT_AUTHENTICATED.to_owned(),
        RemoteError::WrongRecoverySecret => {
            "that recovery secret does not open this backup.".to_owned()
        }
        RemoteError::NoRecoveryCopy => {
            "this library has no copy of a recovery backup. Run 'capsule auth escrow' if you never \
             set recovery up, or 'capsule sync' to fetch it."
                .to_owned()
        }
        RemoteError::Kit(error) => format!("{error}."),
        other => describe_remote_error(other),
    }
}

#[cfg(test)]
mod tests;
