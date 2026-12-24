//! `capsule backup export|verify|restore`: a library in one encrypted file.
//!
//! The file opens with the account's recovery secret alone, so `export` takes no other passphrase:
//! it proves the secret against the recovery backup in force before it writes anything. `verify`
//! and `restore` try the secret on the file itself, because an older file needs the secret of its
//! day.

use std::path::Path;

use capsule_core::backup::BackupError;
use capsule_library::lifecycle::{BackupImport, LifecycleError, Workspace};
use colored::Colorize as _;
use eyre::{Result, WrapErr as _};
use serde::Serialize;
use tracing::instrument;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::cli::commands::{BackupArgs, BackupCommands};
use crate::failure::{Failure, Kind, failed, of_kind};
use crate::output::{Report, complete, finish, print_json};
use crate::remote::{RemoteConfig, RemoteError, recovery_kit, recovery_secret_candidates};
use crate::{describe_remote_error, open_workspace, progress, read_password, session_store};

/// Run one `capsule backup` command.
pub(crate) async fn run(command: BackupCommands) -> Result<()> {
    match command {
        BackupCommands::Export(args) => export(&args).await,
        BackupCommands::Verify(args) => verify(&args),
        BackupCommands::Restore { args, commit } => restore(&args, commit),
    }
}

/// The library `args` names and the recovery secret, in the order they are read.
fn open(args: &BackupArgs) -> Result<(Workspace, Zeroizing<String>)> {
    let workspace = open_workspace(&args.library, args.passphrase_stdin)?;
    let secret = read_password(
        args.recovery_secret_stdin
            .then_some("--recovery-secret-stdin"),
        "Recovery secret".to_owned(),
    )?;
    Ok((workspace, Zeroizing::new(secret)))
}

/// What `capsule backup export --json` prints.
#[derive(Debug, Serialize)]
struct Exported<'a> {
    path: &'a Path,
    bytes: u64,
    /// How many assets are in the file.
    assets: usize,
    /// Whether the server confirmed which recovery secret is in force. When it could not be asked,
    /// this library's copy of the recovery backup decided.
    checked_with_server: bool,
}

#[instrument(skip_all, fields(file = %args.file.display()))]
async fn export(args: &BackupArgs) -> Result<()> {
    let (mut workspace, typed) = open(args)?;
    let (secret, checked_with_server) = recovery_kit::secret_in_force(
        &RemoteConfig::from_env(),
        &session_store()?,
        &mut workspace,
        &typed,
    )
    .await
    .map_err(|error| {
        let reason = match &error {
            RemoteError::WrongRecoverySecret => {
                "that is not the recovery secret in force. A backup takes no other passphrase, \
                 because whoever has the file could guess a weak one"
                    .to_owned()
            }
            RemoteError::NoRecoveryCopy => {
                "recovery is not set up, or this library has not seen it yet. Run 'capsule auth \
                 escrow' to set it up, or 'capsule sync' to fetch it"
                    .to_owned()
            }
            other => describe_remote_error(other),
        };
        failed(&error, format!("No backup was written: {reason}."))
    })?;
    progress(
        args.json,
        format!("Writing the backup to {}...", args.file.display()),
    );
    workspace
        .export_backup(&args.file, &secret)
        .map_err(|error| failed(&error, not_exported(&workspace, &error)))?;
    let bytes = std::fs::metadata(&args.file)
        .wrap_err("The backup was written, and its size could not be read")?
        .len();
    let exported = Exported {
        path: &args.file,
        bytes,
        assets: workspace.asset_ids().len(),
        checked_with_server,
    };
    tracing::info!(assets = exported.assets, bytes, "backup written");
    if args.json {
        return print_json(&exported);
    }
    println!(
        "{}",
        format!(
            "The backup is in {}: {} photo(s), {bytes} bytes.",
            args.file.display(),
            exported.assets
        )
        .green()
    );
    if !checked_with_server {
        println!("{}", NOT_ASKED.yellow());
    }
    println!("{KEEP}");
    Ok(())
}

const NOT_ASKED: &str = "The server could not be asked, so your recovery secret was checked against \
                         what this library last saw. If you replaced it on another device, export \
                         again once you are signed in.";

const KEEP: &str = "It opens with your recovery secret as it is today. If you replace the secret, \
                    export again or destroy this file.";

/// Why nothing was exported. Each photo whose original is missing is on a line of its own, with the
/// command that fetches it.
fn not_exported(workspace: &Workspace, error: &LifecycleError) -> String {
    let LifecycleError::OriginalsNotHere(missing) = error else {
        return format!("No backup was written: {error}");
    };
    let mut lines = vec![format!(
        "No backup was written: the originals of {} photo(s) are not on this device. Fetch them \
         with 'capsule cache fetch --library {}', then export again.",
        missing.len(),
        workspace.root().display()
    )];
    lines.extend(missing.iter().map(|id| format!("  {id}")));
    lines.join("\n")
}

/// One photo a backup carries that did not verify.
#[derive(Debug, Serialize)]
struct Refused {
    asset_id: Uuid,
    /// English detail.
    reason: String,
}

/// What `capsule backup verify --json` and `restore --json` print.
#[derive(Debug, Serialize)]
struct Checked<'a> {
    path: &'a Path,
    /// Whether the library was changed.
    committed: bool,
    /// How many assets the file carries.
    assets: usize,
    /// How many were added, or would be.
    added: usize,
    /// How many the library already holds as the file has them.
    held: usize,
    /// How many the library holds with another history. They stay as they are.
    differing: usize,
    refused: Vec<Refused>,
    /// The device that wrote the file, when it was removed from the account since.
    revoked_exporter: Option<Uuid>,
}

impl<'a> Checked<'a> {
    fn new(path: &'a Path, committed: bool, import: BackupImport) -> Self {
        Self {
            path,
            committed,
            assets: import.carried,
            added: import.added,
            held: import.held,
            differing: import.differing,
            refused: import
                .refused
                .into_iter()
                .map(|refused| Refused {
                    asset_id: refused.asset_id,
                    reason: refused.reason,
                })
                .collect(),
            revoked_exporter: import.revoked_exporter,
        }
    }
}

impl Report for Checked<'_> {
    fn shortfall(&self) -> Option<Failure> {
        let refused = self.refused.len();
        (refused > 0).then(|| {
            if self.committed {
                Failure::partial(format!(
                    "{refused} photo(s) of the backup were not restored."
                ))
            } else {
                // A file with a photo that does not open is a damaged one.
                Failure::new(
                    Kind::Integrity,
                    format!("{refused} photo(s) of the backup do not open."),
                )
            }
        })
    }
}

complete!(Exported<'_>);

/// `act` under each reading of `typed`, until one opens the file.
fn with_secret(
    typed: &str,
    mut act: impl FnMut(&[u8]) -> std::result::Result<BackupImport, LifecycleError>,
) -> Result<BackupImport> {
    let mut last = None;
    for candidate in recovery_secret_candidates(typed) {
        match act(&Zeroizing::new(candidate)) {
            Err(error @ LifecycleError::Backup(BackupError::Auth(_) | BackupError::Crypto(_))) => {
                last = Some(error);
            }
            outcome => {
                return outcome.map_err(|error| failed(&error, format!("Backup refused: {error}")));
            }
        }
    }
    let detail = last.map_or_else(String::new, |error| format!(" ({error})"));
    Err(of_kind(
        Kind::Integrity,
        format!(
            "Backup refused: that recovery secret does not open it, or the file was changed \
             since it was written{detail}. A file opens with the recovery secret that was in force \
             when it was made."
        ),
    ))
}

#[instrument(skip_all, fields(file = %args.file.display()))]
fn verify(args: &BackupArgs) -> Result<()> {
    let (workspace, typed) = open(args)?;
    let checked = with_secret(&typed, |secret| workspace.check_backup(&args.file, secret))?;
    let checked = Checked::new(&args.file, false, checked);
    finish(args.json, &checked, |checked| {
        println!("The backup holds {} photo(s).", checked.assets);
        notes(checked);
        if checked.refused.is_empty() {
            println!("{}", "The file is whole and every original opens.".green());
        }
    })
}

#[instrument(skip_all, fields(file = %args.file.display(), commit))]
fn restore(args: &BackupArgs, commit: bool) -> Result<()> {
    let (mut workspace, typed) = open(args)?;
    let import = with_secret(&typed, |secret| {
        if commit {
            workspace.import_backup(&args.file, secret)
        } else {
            workspace.check_backup(&args.file, secret)
        }
    })?;
    let restored = Checked::new(&args.file, commit, import);
    finish(args.json, &restored, |restored| {
        println!(
            "{} {} of {} photo(s). Already here: {}. Here with another history, and left as they \
             are: {}.",
            if commit { "Added" } else { "Would add" },
            restored.added,
            restored.assets,
            restored.held,
            restored.differing
        );
        notes(restored);
        if !commit {
            println!(
                "{}",
                "Nothing was changed. Run it again with --commit to add them.".yellow()
            );
        }
    })
}

/// The lines about a removed exporter and each refused photo.
fn notes(checked: &Checked<'_>) {
    if let Some(device) = checked.revoked_exporter {
        println!(
            "{}",
            format!(
                "The device that wrote it, {device}, was removed from your account since. Each \
                 photo is checked on its own."
            )
            .yellow()
        );
    }
    for refused in &checked.refused {
        println!("{}  {}", refused.asset_id, refused.reason.red());
    }
}
