//! `capsule backup export|verify|restore`: a library in one encrypted file.
//!
//! The file opens with the account's recovery secret alone, so `export` takes no other passphrase:
//! it proves the secret against the recovery backup in force before it writes anything. `verify`
//! and `restore` try the secret on the file itself, because an older file needs the secret of its
//! day.

use std::path::Path;

use capsule_core::backup::BackupError;
use capsule_library::lifecycle::{
    BackupImport, LifecycleError, RestoreVerdict, SetAside, Workspace,
};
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

/// One photo a backup carries that is not restored: it does not open or verify, or it needs a newer
/// version of Capsule.
#[derive(Debug, Serialize)]
struct Refused {
    asset_id: Uuid,
    /// English detail.
    reason: String,
}

/// What became of one photo of a backup, or would.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    /// Added, with its caption, labels, rating and the rest of its metadata.
    Added,
    /// Added, and its metadata did not come with it.
    AddedWithoutMetadata,
    /// The library holds it as the file does.
    Held,
    /// The library holds a later version, which stays.
    Older,
    /// The library holds an earlier version, which stays.
    Newer,
    /// The library and the file each hold a change the other lacks. The library's stays.
    Divergent,
    /// It was removed from the library for good, and stays removed.
    Purged,
    /// Not added: it does not open, its history does not verify, or a newer version of Capsule wrote
    /// something of it that this one cannot read.
    Refused,
}

/// One photo of a backup.
#[derive(Debug, Serialize)]
struct Photo {
    asset_id: Uuid,
    outcome: Outcome,
    /// English detail, for every outcome but `added` and `held`.
    reason: Option<String>,
}

impl Photo {
    fn new(asset_id: Uuid, verdict: RestoreVerdict) -> Self {
        let set_aside = |outcome, reason: &str| (outcome, Some(reason.to_owned()));
        let (outcome, reason) = match verdict {
            RestoreVerdict::Added => (Outcome::Added, None),
            RestoreVerdict::AddedBare { reason } => (Outcome::AddedWithoutMetadata, Some(reason)),
            RestoreVerdict::Held => (Outcome::Held, None),
            RestoreVerdict::SetAside(SetAside::Older) => set_aside(
                Outcome::Older,
                "the library holds a later version of it than the backup",
            ),
            RestoreVerdict::SetAside(SetAside::Newer) => set_aside(
                Outcome::Newer,
                "the backup holds a later version of it than the library",
            ),
            RestoreVerdict::SetAside(SetAside::Divergent) => set_aside(
                Outcome::Divergent,
                "it was changed both in the library and in the backup",
            ),
            RestoreVerdict::SetAside(SetAside::Purged) => {
                set_aside(Outcome::Purged, "it was deleted from the library for good")
            }
            RestoreVerdict::Refused { reason } => (Outcome::Refused, Some(reason)),
        };
        Self {
            asset_id,
            outcome,
            reason,
        }
    }
}

/// What `capsule backup verify --json` and `restore --json` print.
#[derive(Debug, Serialize)]
struct Checked<'a> {
    path: &'a Path,
    /// Whether the library was changed.
    committed: bool,
    /// How many assets the file carries.
    assets: usize,
    /// How many were added, or would be, those without their metadata included.
    added: usize,
    /// How many were added, or would be, without their metadata.
    without_metadata: usize,
    /// How many the library already holds as the file has them.
    held: usize,
    /// How many the library holds with another history, or has purged. They stay as they are.
    differing: usize,
    /// Every photo of the file, with what was done with it, or would be.
    photos: Vec<Photo>,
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
            without_metadata: import.stand_ins,
            held: import.held,
            differing: import.differing,
            photos: import
                .verdicts
                .into_iter()
                .map(|(asset_id, verdict)| Photo::new(asset_id, verdict))
                .collect(),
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
        let mut lines = Vec::new();
        for (count, done, would) in [
            (
                self.refused.len(),
                "were not restored",
                "do not open, do not verify, or need a newer version of Capsule",
            ),
            (
                self.without_metadata,
                "were restored without their metadata",
                "have no metadata that can be restored",
            ),
        ] {
            if count > 0 {
                let what = if self.committed { done } else { would };
                lines.push(format!("{count} photo(s) of the backup {what}."));
            }
        }
        // This version cannot restore the file whole, because it is damaged or because a newer
        // version wrote it. The reason beside each photo says which.
        (!lines.is_empty()).then(|| {
            let kind = if self.committed {
                Kind::Partial
            } else {
                Kind::Integrity
            };
            Failure::new(kind, lines.join(" "))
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
        notes(checked, &[Outcome::AddedWithoutMetadata, Outcome::Refused]);
        if checked.shortfall().is_none() {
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
        notes(
            restored,
            &[
                Outcome::AddedWithoutMetadata,
                Outcome::Older,
                Outcome::Newer,
                Outcome::Divergent,
                Outcome::Purged,
                Outcome::Refused,
            ],
        );
        if !commit {
            println!(
                "{}",
                "Nothing was changed. Run it again with --commit to add them.".yellow()
            );
        }
    })
}

/// The lines about a removed exporter and each photo that came to one of `outcomes`.
fn notes(checked: &Checked<'_>, outcomes: &[Outcome]) {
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
    for photo in &checked.photos {
        let Some(reason) = photo
            .reason
            .as_deref()
            .filter(|_| outcomes.contains(&photo.outcome))
        else {
            continue;
        };
        match photo.outcome {
            Outcome::Refused => println!("{}  {}", photo.asset_id, reason.red()),
            Outcome::AddedWithoutMetadata => println!(
                "{}  {}",
                photo.asset_id,
                format!("without its metadata: {reason}").yellow()
            ),
            _ => println!("{}  left as it is: {reason}", photo.asset_id),
        }
    }
}

#[cfg(test)]
mod tests;
