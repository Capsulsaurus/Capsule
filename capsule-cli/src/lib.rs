//! The Capsule CLI as a library: the command implementations and the dispatch the
//! thin `capsule` binary calls.
//!
//! The networked commands (`auth login/logout`, `sync`, `list`)
//! live in [`remote`] and are driven entirely over `capsule-sdk`; [`session`] and
//! [`syncstore`] are their durable state. Splitting the logic into a library lets
//! the real-server round-trip drive these command functions directly rather than
//! spawning the binary.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use capsule_app::open::{Credential, DEFAULT_ALBUM_NAME, OpenError, Opener};
use capsule_core::crypto::primitives::DeviceTier;
use capsule_core::domain::ImportMode;
use capsule_core::drop::LinkCaps;
use capsule_library::file_metadata::FileMetadata;
use capsule_library::import::{
    DefaultAlbumContext, Exclusions, ExportFound, ForeignExports, ImportConfig,
    ImportExecutionSummary, ImportOutcome, ImportProgressEvent, ImportRecords, ImportStop,
    KnownSources, ScanResult, SourceAdapter, SourceMetadataIndex, TakeoutAdapter,
    execute_with_source_metadata, plan, scan_paths_watched,
};
use capsule_library::library::{Library, LibraryError, available_bytes, open_library};
use capsule_library::lifecycle::time_batch::TimeCorrection;
use capsule_library::lifecycle::{
    DerivativeStatus, LifecycleError, LocationQuery, OpenProgress, Places, Previews, SearchScope,
    StrandedOriginal, Workspace,
};
use capsule_library::places::Languages;
use capsule_library::places::datasets::{Catalogue, DatasetStore, Selection};
use capsule_library::progress::Progress;
use capsule_sdk::deadline::shown_after;
use capsule_sdk::net::admission::{
    Admission, Answer, Batch, HeldReason, NotAdmitted, Permit, RequestClass,
};
use cli::{
    AuthCommands, CacheCommands, CameraCommands, Commands, DropCommands, DropLinkCommands,
    EditCommands, EditLibraryArgs, ExportCommands, ExportLibraryArgs, ExportRunArgs,
    FederationCommands, ImportProviderArg, LabelArgs, LabelCommands, LibraryCommands,
    MetadataCommands, MetadataTimeCommands, NetworkCommands, PathArgs, PeerCommands,
    PlacesCommands, ProgressArg, RegionCommands, RepairArgs, RepairCommands, SearchArgs,
    SearchCommands, ShareCommands, SyncCommands, TimeBatchArgs, TrashCommands,
};
use colored::*;
use dialoguer::{Input, Password};
use eyre::{Result, eyre};

pub use crate::decoders::tell_heic_notice;
use crate::failure::{Failure, Kind, after, failed, not_authenticated, usage};
use crate::i18n::error_message;
use crate::import_report::folders::{Filed, FolderReport, map_folders};
use crate::import_stop::ImportStopper;
use crate::import_stream::StreamFileOutcome;
use crate::kept_report::Kept;
use crate::output::{Done, finish, print_json, print_json_list, say, say_block, tell};
use crate::utils::directories::{
    get_config_dir, get_data_dir, get_session_file_path, get_sqlite_db_path,
};

pub mod album;
mod alerts;
mod ask;
mod backup;
pub mod cache;
pub mod camera_discovery;
pub mod camera_import;
pub mod camera_pairing;
pub mod cli;
mod contact;
pub mod crash;
pub mod cull;
pub mod db;
pub mod decoders;
pub mod demo;
mod device;
mod diagnostics;
mod docs;
mod doctor;
mod drop_inbox;
pub mod drop_links;
mod duplicates;
pub mod edit;
mod edit_folder;
pub mod export;
mod failure;
pub mod federation;
pub mod foreign_export;
pub mod i18n;
mod import_paths;
pub mod import_report;
pub mod import_run;
mod import_stop;
pub mod import_stream;
mod imports;
pub mod info;
mod inspect;
pub mod integrity;
mod kept_report;
mod left_behind;
mod library;
mod lost_records;
pub mod metadata_time;
pub mod moderation;
pub mod network;
pub mod oidc;
mod opening;
mod output;
pub mod peer;
pub mod peering_state;
pub mod place;
pub mod places;
mod previews;
mod progress;
pub mod reannounce;
mod recovery_kit;
pub mod remote;
pub mod repair;
mod reports;
mod reset;
pub mod restore;
mod run_log;
pub mod search;
pub mod sent;
mod server_keys;
mod server_wait;
pub mod session;
pub mod share;
pub mod show;
mod stack;
pub mod stage_log;
pub mod status;
pub mod syncapply;
pub mod syncstore;
pub mod syncverify;
mod trash;
pub mod tui;
mod two_factor;
mod unlock;
pub mod utils;
pub mod verify;

#[cfg(feature = "test-support")]
pub use unlock::remember_as_typed;

/// The stable product id this CLI reports on every manifest it authors. Combined with
/// this crate's own semver and capsule-core's build-embedded commit, it composes the
/// `client_version` grammar `capsule-cli/{semver}+{commit}[.dirty]`.
pub const CLIENT_ID: &str = "capsule-cli";

/// Tag a freshly built workspace with this CLI's build identity so every manifest and derivative
/// it produces carries `capsule-cli/{semver}+{commit}` rather than the bare
/// `capsule-core` default. Applied at every workspace construction site in the CLI.
#[must_use]
fn as_capsule_cli(ws: Workspace) -> Workspace {
    ws.with_client_id(CLIENT_ID, env!("CARGO_PKG_VERSION"))
}

/// The refusal every networked command gives before a session exists.
pub(crate) const NOT_AUTHENTICATED: &str = "Not authenticated. Run 'capsule auth login' first.";

/// The line printed when a library holds sidecars no provenance chain anchors — the assets
/// they name are hidden from every verb — or `None` when it holds none.
#[must_use]
fn unanchored_notice(unanchored: usize) -> Option<String> {
    match unanchored {
        0 => None,
        1 => Some(
            "1 sidecar in this library has no provenance chain, so its asset is hidden.".to_owned(),
        ),
        count => Some(format!(
            "{count} sidecars in this library have no provenance chain, so their assets are \
             hidden."
        )),
    }
}

/// The `capsule library info` row for the unanchored-sidecar count, plus the
/// [`unanchored_notice`] when there are any. The count comes from the keyless scan, since
/// `info` opens the library without a passphrase.
#[must_use]
fn library_info_unanchored(unanchored: usize) -> (String, Option<String>) {
    (
        format!("Unanchored sidecars: {unanchored}"),
        unanchored_notice(unanchored),
    )
}

/// Resolve the persisted-session file path, erroring if the config directory
/// cannot be determined.
fn session_store() -> Result<session::SessionStore> {
    let path =
        get_session_file_path().ok_or_else(|| eyre!("Failed to resolve config directory"))?;
    Ok(session::SessionStore::new(path))
}

/// What the CLI says when the server wants a recent credential.
const CREDENTIAL_STALE: &str = "The server wants to confirm it is you. Run 'capsule auth reauth' \
                                (with --oidc if you sign in through an identity provider), then \
                                run this command again.";

/// A human-readable reason for a networked-command failure: the English catalog message for
/// the stable `error.*` code when the error carries one, else the English detail.
fn describe_remote_error(error: &remote::RemoteError) -> String {
    match error.error_code() {
        // The one refusal whose remedy is another command.
        Some(capsule_i18n::error_codes::AUTH_CREDENTIAL_STALE) => CREDENTIAL_STALE.to_owned(),
        Some(capsule_i18n::error_codes::DIRECTORY_UNTRUSTED_SIGNATURE) => format!(
            "{} {OTHER_IDENTITY}",
            error_message(capsule_i18n::error_codes::DIRECTORY_UNTRUSTED_SIGNATURE)
        ),
        Some(code) => error_message(code),
        None => error.to_string(),
    }
}

/// What to do when the account's directory is under another identity key than the library's.
const OTHER_IDENTITY: &str = "If you replaced the account's keys on another device, run 'capsule \
                              auth recover' into a new library here. If you were replacing them on \
                              this one, run 'capsule auth rotate-keys' again.";

/// Render an opaque feed id for display: UTF-8 when the bytes are valid text
/// (nanoids), else base64 (raw UUIDs).
fn display_id(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) if text.chars().all(|c| !c.is_control()) => text.to_string(),
        _ => {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(bytes)
        }
    }
}

/// Render the import's source paths for the one line that names them: a single path verbatim,
/// several parts comma-separated (a split export imported in one run).
fn display_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Phase 1 of `capsule import`: turn the source paths into the [`ScanResult`] the pure planner
/// consumes, plus the folded exporter metadata the executor writes into each signed sidecar.
///
/// Both arms feed the *same* plan → execute path — there is one import implementation, not two.
/// Without `--provider` this is the filesystem scanner, whose metadata index holds what the sidecars
/// of Capsule's own export say and is empty for any other folder. With `--provider takeout` the Google Takeout [source adapter] walks every named part
/// into one pool instead: it pairs each media file with its JSON sidecar (reconciling Google's
/// truncated names, `(1)` duplicate counters, `-edited` renditions, and sidecars that landed in
/// a different part), reads the per-album `metadata.json` manifests, and folds the exporter's
/// record under the pipeline's precedence rule before the planner sees anything. The planner and
/// executor are unchanged by the choice; only what they are fed differs.
///
/// A source that holds Google Takeout's records is refused without `--provider`, unless `foreign` says
/// that they are ordinary files. `library` is for the commands of that message.
///
/// Either way, what `exclusions` match is not a candidate, and the scan's notes name it.
///
/// [source adapter]: capsule_library::import::TakeoutAdapter
fn read_import_source(
    provider: Option<ImportProviderArg>,
    foreign: ForeignExports,
    paths: &[PathBuf],
    library: &Path,
    exclusions: &Exclusions,
    human: bool,
    progress: &Progress,
) -> Result<(ScanResult, SourceMetadataIndex)> {
    match provider {
        None => {
            let scanned = scan_paths_watched(paths, exclusions, foreign, progress);
            let (scanned, index) = scanned.map_err(|e| {
                if let Some(found) = e.downcast_ref::<ExportFound>() {
                    usage(foreign_export::ways_on(found, paths, library))
                } else {
                    eyre!("Scanning the source files failed: {e}")
                }
            })?;
            tracing::info!(
                sources = paths.len(),
                candidates = scanned.candidates.len(),
                covered_files = index.len(),
                "import: source files scanned"
            );
            Ok((scanned, index))
        }
        Some(provider @ ImportProviderArg::Takeout) => {
            if human {
                tell(
                    format!(
                        "Reading the source as a {} export.",
                        provider.display_name()
                    )
                    .cyan(),
                );
            }
            let extracted = TakeoutAdapter::new()
                .excluding(exclusions.clone())
                .watched(progress.clone())
                .extract(paths)
                .map_err(|e| eyre!("Reading the export failed: {e}"))?;
            let index = SourceMetadataIndex::from_extracted(&extracted);
            tracing::info!(
                provider = "takeout",
                parts = paths.len(),
                entries = extracted.entries.len(),
                covered_files = index.len(),
                "import: source adapter extraction complete"
            );
            Ok((extracted.to_scan_result(), index))
        }
    }
}

/// Which album each folder of an import that has run went into, if it was to map them.
fn folder_report(
    config: &ImportConfig,
    plan: &capsule_library::import::ImportActionPlan,
    ws: &Workspace,
    files: Vec<(String, Filed)>,
) -> Option<FolderReport> {
    let folders = config.folders.as_ref()?;
    let loose = plan
        .album
        .as_ref()
        .map_or_else(|| ws.default_album_id(), |album| album.album_id);
    Some(FolderReport::of_run(folders, plan, ws, loose, files))
}

/// Which album each folder went into.
fn folder_lines(report: Option<&FolderReport>) -> impl Iterator<Item = ColoredString> {
    let lines = report.map_or_default(FolderReport::lines);
    lines.into_iter().map(|line| line.as_str().normal())
}

/// The report of an import as a person reads it.
fn import_lines(report: &import_report::ImportReport, nothing: bool) -> Vec<ColoredString> {
    let mut lines: Vec<ColoredString> = folder_lines(report.folder_albums.as_ref()).collect();
    if nothing {
        lines.push("Nothing to import.".yellow());
    }
    lines.extend(damaged_lines(&report.damaged_files));
    lines.extend(summary_lines(&import_report::summary_lines(report)));
    lines.extend(not_joined_lines(&report.not_joined));
    lines
}

/// [`import_lines`] for an import with `--stream`.
fn stream_lines(report: &import_stream::StreamImportReport) -> Vec<ColoredString> {
    let with_reason = report.outcomes.iter().filter_map(|file| {
        let reason = file.reason.as_deref()?;
        Some(format!("  {}: {reason}", file.path).yellow())
    });
    let mut lines: Vec<ColoredString> = with_reason.collect();
    lines.extend(folder_lines(report.folder_albums.as_ref()));
    lines.extend(damaged_lines(&report.damaged_files));
    lines.extend(summary_lines(&import_stream::summary_lines(report)));
    lines.extend(not_joined_lines(&report.not_joined));
    if let Some(moved) = &report.moved_duplicates {
        lines.push(remote::move_release_line(moved).green());
        let kept = moved.outcomes.iter().filter(|o| !o.released);
        lines.extend(kept.map(|outcome| remote::kept_source_line(outcome).yellow()));
    }
    lines
}

/// Keep the report of the run that ended with `summary` in the library at `root`.
fn keep_import_report(
    root: &Path,
    about: String,
    lines: &[ColoredString],
    summary: &ImportExecutionSummary,
) -> Option<std::io::Result<PathBuf>> {
    let mut files: Vec<_> = summary.outcomes.iter().collect();
    files.sort_by_key(|(path, _)| path);
    let files = files.into_iter();
    Kept {
        run_id: summary.run_id,
        about,
        lines,
        not_checked: &summary.not_checked_files,
        files: files
            .map(|(path, outcome)| (*progress_line(path, outcome)).to_owned())
            .collect(),
    }
    .keep(root)
}

/// What an import was asked for, in one line, with those of its `flags` that were given.
fn about_import(paths: &[PathBuf], library: &Path, flags: &[(&str, bool)]) -> String {
    let given = flags.iter().filter(|(_, is_given)| *is_given);
    let given: Vec<&str> = given.map(|(flag, _)| *flag).collect();
    let how = if given.is_empty() {
        String::new()
    } else {
        format!(", with {}", given.join(" "))
    };
    format!(
        "Import of {} into the library {}{how}",
        display_paths(paths),
        library.display()
    )
}

/// The offer `capsule import` makes when the import would fill the library's volume, or not fit.
fn stream_offer_line() -> &'static str {
    "The library's volume has little or no room to spare for this import. Make room, or run it again \
     with --stream if this library is on a server: it uploads each file as it is imported and keeps no \
     local original."
}

/// `capsule import --stream` ([`import_stream`]) over a confirmed plan.
async fn import_streaming(
    ws: &mut Workspace,
    plan: &capsule_library::import::ImportActionPlan,
    config: &ImportConfig,
    source: &SourceMetadataIndex,
    stopper: &ImportStopper,
    about: &str,
    json: bool,
) -> Result<()> {
    use capsule_library::import::StreamingEvent;

    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let run = import_stream::StreamRun {
        plan,
        config,
        source,
        options: push_options(false, false, false, PathArgs::default())?,
        cancel: &stopper.cancel,
    };
    let ran = import_stream::stream_import(&remote, &store, ws, run, |event| match event {
        // The first event of the window. What comes before it ends at once on Ctrl-C.
        StreamingEvent::Preflight { .. } => stopper.begin(json),
        StreamingEvent::Released { asset_id } if !json => {
            tell(format!("✓   {asset_id} uploaded and released").green());
        }
        StreamingEvent::Retained { asset_id, reason } if !json => {
            tell(format!("=   {asset_id} kept on this device ({})", reason.as_str()).yellow());
        }
        _ => {}
    })
    .await;
    stopper.end();
    let mut report = ran.map_err(|error| match error {
        import_stream::StreamImportError::Remote(error) => push_run_error(&error),
        import_stream::StreamImportError::Window(error) => {
            eyre!("The streaming import did not run: {error}")
        }
    })?;
    report.folder_albums = folder_report(config, plan, ws, report.filed());
    let lines = stream_lines(&report);
    let kept = Kept {
        run_id: report.run_id,
        about: about.to_owned(),
        lines: &lines,
        not_checked: &report.not_checked_files,
        files: report
            .outcomes
            .iter()
            .map(StreamFileOutcome::line)
            .collect(),
    };
    let kept = kept.keep(ws.root());
    report.report_file = kept_report::file_of(kept.as_ref());
    finish(json, &report, |_| {
        kept_report::print(&lines, kept.as_ref());
    })
}

/// The summary of an import, whose first line says how it ended.
fn summary_lines(lines: &[String]) -> impl Iterator<Item = ColoredString> {
    let lines = lines.iter().enumerate();
    lines.map(|(at, line)| match line.as_str() {
        line if at == 0 => line.green(),
        import_report::NEEDS_ATTENTION => line.yellow(),
        line => line.normal(),
    })
}

/// Each damaged file that an import left where it is, and its whole copy.
fn damaged_lines(files: &[import_report::DamagedFileLine]) -> impl Iterator<Item = ColoredString> {
    let lines = import_report::damaged_lines(files).into_iter();
    lines.map(|line| line.as_str().yellow())
}

/// Each file that an import could not put with the photo beside it.
fn not_joined_lines(files: &[import_report::NotJoinedFile]) -> impl Iterator<Item = ColoredString> {
    files.iter().map(|file| format!("✗ {}", file.line()).red())
}

/// The per-file line `capsule import` prints as each file lands. An original imported without
/// its derivatives says so, so a gap is visible where it happens rather than only in the total.
fn progress_line(path: &Path, outcome: &ImportOutcome) -> ColoredString {
    let msg = format!("  {}", path.display());
    match outcome {
        ImportOutcome::Imported {
            derivatives,
            capture_source,
            pictures_not_written,
            not_decoded,
            ..
        } => {
            let undecoded = not_decoded
                .as_ref()
                .map(|why| format!("original kept, without a preview: {why}"));
            let previews = match derivatives {
                _ if pictures_not_written.is_some() => {
                    Some("original kept; its thumbnail or preview could not be written")
                }
                DerivativeStatus::DeferredNoCodec => {
                    Some("no previews: nothing here reads this format")
                }
                DerivativeStatus::DecodeFailed => {
                    let unknown = "original kept; its previews did not decode";
                    Some(undecoded.as_deref().unwrap_or(unknown))
                }
                DerivativeStatus::Decoded | DerivativeStatus::NotAKnownStill => None,
            };
            let notes = [previews, import_report::stand_in_note(*capture_source)];
            let notes: Vec<&str> = notes.into_iter().flatten().collect();
            let line = if notes.is_empty() {
                format!("✓ {msg}")
            } else {
                format!("✓ {msg} ({})", notes.join("; "))
            };
            if *derivatives == DerivativeStatus::DecodeFailed || pictures_not_written.is_some() {
                line.yellow()
            } else {
                line.green()
            }
        }
        ImportOutcome::DuplicateSkipped { .. } => {
            format!("= {msg} ({})", import_report::HELD).yellow()
        }
        ImportOutcome::DuplicateInTrash { .. } => {
            format!("= {msg} ({})", import_report::IN_TRASH).yellow()
        }
        ImportOutcome::OriginalPutBack { .. } => {
            format!("✓ {msg} ({})", import_report::PUT_BACK).green()
        }
        ImportOutcome::OriginalLost {
            why, needs_repair, ..
        } => {
            let why = import_report::original_lost(path, why, *needs_repair);
            format!("✗ {msg} ({why})").red()
        }
        ImportOutcome::CopySkipped { of } => {
            format!("= {msg} ({})", import_report::copy_of(of)).yellow()
        }
        ImportOutcome::LeftInPlace(reason) => {
            format!("? {msg} (stays where it is: {reason})").yellow()
        }
        ImportOutcome::Empty(why) => format!("? {msg} (not imported: {why})").yellow(),
        ImportOutcome::Damaged(why) => format!("? {msg} (not imported: {why})").yellow(),
        ImportOutcome::NotPutBack(stranded) => {
            format!("✗ {msg} ({})", import_report::not_put_back(stranded)).red()
        }
        ImportOutcome::ChangedSincePlan => {
            format!("✗ {msg} ({})", import_report::CHANGED_SINCE_PLAN).red()
        }
        ImportOutcome::CorruptUnreadable(e) => format!("✗ {msg} (unreadable: {e})").red(),
        ImportOutcome::PermissionDenied(e) => format!("✗ {msg} (permission denied: {e})").red(),
        ImportOutcome::SidecarWithoutPair { ambiguous } => {
            format!("? {msg} ({})", import_report::unpaired(*ambiguous)).yellow()
        }
        ImportOutcome::Excluded => format!("- {msg} (left out by --exclude)").dimmed(),
        ImportOutcome::LinkNotFollowed => {
            format!("? {msg} ({})", import_report::LINK_NOT_FOLLOWED).yellow()
        }
        _ => format!("- {msg}").dimmed(),
    }
}

/// Parse the CLI arguments and dispatch the matching command.
///
/// The CLI is English-only (ADR-0011): help pages and usage errors are the derive's doc
/// comments, whatever the process locale.
///
/// Bare `capsule` on a terminal opens the TUI ([`tui`]); off a terminal it prints the help and
/// exits 2, as a missing subcommand always did.
///
/// Returns how it ended, for [`Ending::report`].
pub async fn run() -> Ending {
    let json = cli::wants_json(std::env::args_os());
    let (cli, command) = match cli::parse(tui::is_interactive(), std::env::args_os()) {
        Ok(parsed) => parsed,
        // Help that was asked for goes to stdout and is a success, as `clap` has it.
        Err(error) if json && error.use_stderr() => {
            let message = error.render().to_string().trim_end().to_owned();
            return Ending {
                json,
                failure: Some(usage(message)),
            };
        }
        Err(error) => error.exit(),
    };
    // A command line that does not parse, and help, leave no log: nothing was run.
    run_log::start(&command, cli.verbose);
    remote::RemoteConfig::from_env().trust_configured_ca();
    let outcome = if let Some(command) = cli.command {
        Box::pin(dispatch(command)).await
    } else {
        // The parser lets a bare invocation through only on a terminal.
        let closed = tui::run().await;
        run_log::tell_waiting();
        closed
    };
    Ending {
        json,
        failure: outcome.and_then(|()| output::said()).err(),
    }
}

/// How a command ended.
#[derive(Debug)]
pub struct Ending {
    json: bool,
    failure: Option<eyre::Report>,
}

impl Ending {
    /// Print what failed on stderr, and return the process's exit status: 0, or that of the
    /// kind the command failed with.
    ///
    /// Call it once the runtime is gone. A task that ends with the runtime may log, and the
    /// failure is the last line of stderr.
    pub fn report(self) -> std::process::ExitCode {
        if let Some(error) = self.failure {
            return failure::report(self.json, &error).into();
        }
        run_log::end(0);
        if let Some(notice) = crash::notice() {
            tell(notice.yellow());
        }
        std::process::ExitCode::SUCCESS
    }
}

/// Dispatch an already-parsed command.
async fn dispatch(command: Commands) -> Result<()> {
    match command {
        // ── Auth ──────────────────────────────────────────────────────────
        Commands::Auth { command } => match command {
            AuthCommands::Register {
                library,
                email,
                password_stdin,
                passphrase_stdin,
                json,
            } => auth_register(&library, email, password_stdin, passphrase_stdin, json).await?,
            AuthCommands::Login {
                oidc: true,
                device: true,
                code_stdin,
                json,
                ..
            } => auth_login_oidc_device(code_stdin, json).await?,
            AuthCommands::Login {
                oidc: true,
                no_browser,
                code_stdin,
                json,
                ..
            } => auth_login_oidc(no_browser, code_stdin, json).await?,
            AuthCommands::Login {
                email,
                password_stdin,
                code_stdin,
                json,
                ..
            } => auth_login(email, password_stdin, code_stdin, json).await?,
            AuthCommands::TwoFactor { command } => two_factor::run(command).await?,
            AuthCommands::Escrow {
                library,
                passphrase_stdin,
                replace,
                current_secret,
                current_secret_stdin,
                json,
            } => {
                let current = CurrentSecret::of(current_secret, current_secret_stdin);
                auth_escrow(&library, passphrase_stdin, replace, current, json).await?;
            }
            AuthCommands::Recovery {
                library,
                passphrase_stdin,
                cancel,
                check,
                restore,
                recovery_secret_stdin,
                json,
            } => match library.as_deref() {
                Some(library) if check => {
                    let stdin = (passphrase_stdin, recovery_secret_stdin);
                    recovery_kit::check(library, stdin, json).await?;
                }
                Some(library) if restore => {
                    recovery_kit::restore(library, passphrase_stdin, json).await?;
                }
                library => {
                    let cancel = cancel.then_some(recovery_secret_stdin);
                    auth_recovery(library, passphrase_stdin, cancel, json).await?;
                }
            },
            AuthCommands::RecoveryKit {
                library,
                out,
                passphrase_stdin,
                json,
            } => recovery_kit::write(&library, &out, passphrase_stdin, json).await?,
            AuthCommands::RotateKeys {
                library,
                passphrase_stdin,
                recovery_secret_stdin,
                yes,
                json,
            } => {
                let stdin = (passphrase_stdin, recovery_secret_stdin);
                auth_rotate_keys(&library, stdin, yes, json).await?;
            }
            AuthCommands::EndAccount {
                library,
                passphrase_stdin,
                yes,
                json,
            } => contact::end_account(&library, passphrase_stdin, yes, json).await?,
            AuthCommands::Recover {
                library,
                kit,
                recovery_secret_stdin,
                passphrase_stdin,
                json,
            } => {
                let stdin = (recovery_secret_stdin, passphrase_stdin);
                auth_recover(&library, kit.as_deref(), stdin, json).await?;
            }
            AuthCommands::Reauth {
                password_stdin,
                oidc,
                no_browser,
                json,
            } => {
                let proof = if oidc {
                    ReauthProof::Provider { no_browser }
                } else {
                    ReauthProof::Password {
                        stdin: password_stdin,
                    }
                };
                auth_reauth(proof, json).await?;
            }
            AuthCommands::Logout { json } => auth_logout(json).await?,
            AuthCommands::Activity { limit, json } => auth_activity(limit, json).await?,
            AuthCommands::Status { json } => {
                let auth_status =
                    status::AuthStatus::check(&session_store()?, jiff::Timestamp::now())
                        .map_err(|e| eyre!("Error checking auth status: {e}"))?;
                if json {
                    print_json(&auth_status)?;
                } else {
                    auth_status.display();
                }
            }
        },

        // ── Album ─────────────────────────────────────────────────────────
        // ── Backup ────────────────────────────────────────────────────────
        Commands::Backup { command } => backup::run(command).await?,

        // ── Cache ─────────────────────────────────────────────────────────
        Commands::Cache { command } => match command {
            CacheCommands::Sweep { library, json } => cache_sweep_library(&library, json)?,
            CacheCommands::Fetch {
                assets,
                library,
                passphrase_stdin,
                json,
                spend_data,
                path,
            } => {
                let ws = open_workspace(&library, passphrase_stdin)?;
                report_path(path)?;
                cache_fetch(&ws, &assets, spend_data, json).await?;
            }
            CacheCommands::Budget { set, reset, json } => cache_budget(set, reset, json)?,
        },

        // ── Network ───────────────────────────────────────────────────────
        Commands::Network { command } => network_command(command)?,

        // ── Library ───────────────────────────────────────────────────────
        Commands::Library { command } => match command {
            LibraryCommands::Init { path, name, json } => library::init(&path, &name, json)?,
            LibraryCommands::Info { path, json } => library::info(&path, json)?,
            LibraryCommands::Rebuild {
                path,
                progress,
                json,
            } => library::rebuild(&path, progress, json)?,
            LibraryCommands::Remember {
                library,
                passphrase_stdin,
                json,
            } => unlock::remember(&library, passphrase_stdin, json)?,
            LibraryCommands::Forget { library, id, json } => {
                let which = match (&library, id) {
                    (Some(library), _) => unlock::Which::At(library),
                    (None, Some(id)) => unlock::Which::Id(id),
                    (None, None) => return Err(usage("Name the library with --library or --id.")),
                };
                unlock::forget(which, json)?;
            }
            LibraryCommands::Remembered { json } => unlock::list(json)?,
            LibraryCommands::RepairConfig { path, name, json } => {
                library::repair_config(&path, name, json)?;
            }
            LibraryCommands::Check {
                library,
                content,
                repair,
                from,
                passphrase_stdin,
                progress,
                json,
            } => {
                if let Some(from) = from.as_deref().filter(|from| !from.is_dir()) {
                    return Err(usage(format!("--from: {} is no folder.", from.display())));
                }
                if let Some(from) = from.as_deref()
                    && capsule_library::lifecycle::overlaps_library(&library, from)
                        .map_err(|e| eyre!("Looking at {} failed: {e}", from.display()))?
                {
                    return Err(usage(format!(
                        "--from: {} is the library, lies in it or contains it. Name a folder apart \
                         from it; the library itself is always searched.",
                        from.display()
                    )));
                }
                let mut ws = open_workspace(&library, passphrase_stdin)?;
                let options = integrity::CheckOptions {
                    content,
                    repair,
                    from: from.as_deref(),
                };
                check_workspace(&mut ws, options, progress, json).await?;
            }
            LibraryCommands::Previews {
                library,
                passphrase_stdin,
                progress,
                json,
            } => {
                let ws = open_workspace(&library, passphrase_stdin)?;
                let unread = sent::note(&ws).await;
                previews::make(&ws, &library, unread, progress, json)?;
            }
            LibraryCommands::Quarantine {
                library,
                discard,
                passphrase_stdin,
                json,
            } => {
                let ws = open_workspace(&library, passphrase_stdin)?;
                if let Some(id) = discard {
                    ws.discard_quarantined(&id)?;
                }
                let held = ws.quarantined();
                if json {
                    print_json_list("quarantined", &held)?;
                } else {
                    say_block(integrity::render_quarantine(&held));
                }
            }
            LibraryCommands::List {
                library,
                view,
                near,
                bbox,
                passphrase_stdin,
                json,
            } => {
                use tui::library::catalogue;
                let (ws, gate) = open_gated(&library, passphrase_stdin)?;
                let mut listing = catalogue::listing(&catalogue::collect(&ws), view.into());
                if !gate.is_passed() {
                    let ids = ws.asset_ids().into_iter();
                    let gated = ids
                        .filter(|id| ws.is_hidden(id) || ws.is_trashed(id))
                        .collect();
                    let left_out = listing.leave_out(&gated);
                    if left_out > 0 {
                        tell(format_args!(
                            "Left out: {left_out} photos that are hidden or in the trash. \
                             --passphrase-stdin takes the passphrase and lists them too."
                        ));
                    }
                }
                let place = LocationQuery::new(bbox, near);
                if let Some(place) = place {
                    listing.keep(&ws.assets_at(place)?);
                }
                // The workspace holds the library's lock; the listing is owned values.
                drop(ws);
                tracing::info!(library = %library.display(), ?view, placed = place.is_some(), json, "library list");
                if json {
                    print_json(&listing)?;
                } else if place.is_some() && listing.is_empty() {
                    say("No assets in the timeline were taken there.");
                } else {
                    say_block(catalogue::render_listing(&listing));
                }
            }
        },

        // ── Import ────────────────────────────────────────────────────────
        Commands::Import {
            paths,
            provider,
            as_files,
            exclude,
            dry_run,
            library,
            album,
            folders_as_albums,
            flag,
            r#move,
            relocate,
            force,
            skip_unchanged,
            include_damaged,
            no_previews,
            passphrase_stdin,
            push,
            staged,
            stream,
            stage_log,
            progress,
            json,
        } => {
            // With `--json` stdout carries exactly one document, the report, so every progress
            // line below is for a person only.
            let human = !json;
            tracing::info!(
                ?paths,
                library = %library.display(),
                dry_run,
                r#move,
                relocate,
                stream,
                push,
                skip_unchanged,
                no_previews,
                "import: asked for"
            );
            // Before the passphrase is asked for, and before the scan, which can take long.
            import_paths::check(&paths, &library, relocate)?;
            let exclusions = Exclusions::new(&exclude).map_err(|e| usage(e.to_string()))?;
            let foreign = if as_files {
                ForeignExports::AsFiles
            } else {
                ForeignExports::Refuse
            };
            if dry_run {
                return import_report::dry_run::run(import_report::dry_run::Request {
                    paths,
                    provider,
                    foreign,
                    exclusions,
                    library,
                    album,
                    folders_as_albums,
                    flag: flag.into(),
                    r#move,
                    relocate,
                    force,
                    skip_unchanged,
                    include_damaged,
                    no_previews,
                    passphrase_stdin,
                    progress,
                    json,
                });
            }
            let about = about_import(
                &paths,
                &library,
                &[
                    ("--relocate", relocate),
                    ("--move", r#move),
                    ("--stream", stream),
                    ("--folders-as-albums", folders_as_albums),
                ],
            );
            if human {
                tell(
                    format!(
                        "Importing {} into library {}…",
                        display_paths(&paths),
                        library.to_string_lossy()
                    )
                    .green(),
                );
            }

            let mut ws = open_workspace(&library, passphrase_stdin)?;
            if let Some(album) = album.filter(|album| !ws.has_album(album)) {
                return Err(usage(format!("This library has no album {album}.")));
            }

            if let Some(path) = stage_log {
                let log = stage_log::StageLog::create(&path)
                    .map_err(|e| eyre!("Creating the stage log {} failed: {e}", path.display()))?;
                ws.observe_import(Some(Arc::new(log)));
            }

            // Phase 1: Scan (plain tree) or extract (third-party export).
            if human {
                tell("Scanning source files…".cyan());
            }
            let stopper = ImportStopper::default();
            stopper.listen(json);
            let shown = progress::Shown::begin(progress);
            let (scan_result, source_metadata) = tokio::task::block_in_place(|| {
                read_import_source(
                    provider,
                    foreign,
                    &paths,
                    &library,
                    &exclusions,
                    human,
                    shown.progress(),
                )
            })?;
            let (candidates, files) = (scan_result.candidates.len(), scan_result.total_files());
            if human {
                tell(format!("Found {candidates} candidate(s) ({files} file(s) total).").green());
            }

            // Phase 2: Plan
            let folders = map_folders(folders_as_albums, &scan_result, &paths, &ws.albums())?;
            let config = ImportConfig {
                folders,
                cull: flag.into(),
                import_mode: import_mode(r#move, relocate),
                previews: when_previews(no_previews),
                force_reimport_duplicates: force,
                include_damaged,
                known: if skip_unchanged {
                    ImportRecords::of(ws.root())
                        .known_sources()
                        .map_err(|e| eyre!("Reading the record of earlier imports failed: {e}"))?
                } else {
                    KnownSources::default()
                },
                // A pick, or else the album the owner chose, or else the derived one, bound here so
                // that the plan records the rule that fired.
                album: ws.default_albums(&DefaultAlbumContext {
                    explicit_pick: album,
                    ..DefaultAlbumContext::default()
                }),
                progress: shown.progress().clone(),
                ..Default::default()
            };

            let mut plan_result = plan(&scan_result, ws.db(), &config)
                .map_err(|e| import_run::failed("Planning the import failed", ws.root(), &e))?;

            if stream {
                // It tells of each file itself, as it is sent.
                drop(shown);
                return import_streaming(
                    &mut ws,
                    &plan_result,
                    &config,
                    &source_metadata,
                    &stopper,
                    &about,
                    json,
                )
                .await;
            }
            // Asked here, not by the planner, which stays free of anything but its inputs.
            // Relocating needs no room for the originals, so there is nothing to offer for it.
            if !relocate
                && plan_result
                    .attach_streaming_recommendation(ws.root(), import_stream::HEADROOM_MARGIN)
                    .map_err(|e| eyre!("Reading the library volume's free space failed: {e}"))?
                && plan_result.counts.total_size > 0
            {
                // On stderr, so it never disturbs the `--json` document.
                tell(stream_offer_line().yellow());
            }

            // Phase 3: Execute. Which files are new shows as each is read.
            if human {
                tell("Importing…".cyan());
            }
            stopper.begin(json);

            // The one execute path: a plain folder reaches it with an empty index, and
            // Capsule's own export with what its sidecars say; a `--provider` import reaches it with the
            // adapter's folded metadata, which lands inside each signed sidecar.
            // The live line counts what was imported, and a line for each would push all else away.
            let is_told = |outcome: &ImportOutcome| {
                !shown.is_live() || !matches!(outcome, ImportOutcome::Imported { .. })
            };
            let on_event = |event| {
                if !human {
                    return;
                }
                match event {
                    ImportProgressEvent::CandidateCompleted { outcomes, .. } => {
                        for (path, outcome) in outcomes.iter().filter(|(_, it)| is_told(it)) {
                            tell(progress_line(path, outcome));
                        }
                    }
                    ImportProgressEvent::SourceNoted { path, outcome } => {
                        tell(progress_line(&path, &outcome));
                    }
                    _ => {}
                }
            };
            // Off the runtime's own thread, so that Ctrl-C is heard meanwhile.
            let executed = tokio::task::block_in_place(|| {
                execute_with_source_metadata(
                    &plan_result,
                    &mut ws,
                    &config,
                    &source_metadata,
                    on_event,
                    &stopper.cancel,
                )
            });
            stopper.end();
            drop(shown);
            let summary =
                executed.map_err(|e| import_run::failed("The import failed", ws.root(), &e))?;
            // Whoever stopped the import does not want what comes after it either.
            let push = push && summary.stopped != Some(ImportStop::Cancelled);

            let mut report = import_report::ImportReport::new(candidates, files, &summary)
                .with_stranded(ws.stranded_originals());
            if relocate {
                report = report.relocating();
            }
            report.folder_albums = folder_report(&config, &plan_result, &ws, report.filed());
            // A Move of files the library holds may still release them, below.
            let nothing = report.planned == 0 && report.stopped.is_none() && !r#move;
            // First kept in a file, since whatever reads the output may be gone.
            let lines = import_lines(&report, nothing);
            let kept = keep_import_report(ws.root(), about, &lines, &summary);
            report.report_file = kept_report::file_of(kept.as_ref());
            // Kept for the end: what was imported is still pushed when a file was not.
            let imported = finish(json, &report, |_| {
                kept_report::print(&lines, kept.as_ref());
            });

            // The executor never deletes a Move source: the local copy is not custody
            // (invariant 7). Each one waits for the server, below.
            let moved: Vec<remote::MovedSource> = if r#move {
                summary
                    .held_sources()
                    .into_iter()
                    .map(|(source, asset_id)| remote::MovedSource { source, asset_id })
                    .collect()
            } else {
                Vec::new()
            };

            // `--push` is sugar only: import itself never touches the network (its
            // determinism suite depends on that), and the push is a separate pass over
            // the committed library — byte-for-byte the same one `capsule push` runs.
            if push {
                let pushed = push_workspace(
                    &mut ws,
                    push_options(false, false, staged, PathArgs::default())?,
                    Vec::new(),
                    false,
                )
                .await;
                // Released whether or not every asset pushed: the gate re-asks the server
                // about each source's own asset, so one failed asset keeps only its source.
                let released = release_moved(&ws, &moved).await;
                pushed?;
                released?;
            } else if !moved.is_empty() {
                tell(remote::sources_kept_offline_line(moved.len()).yellow());
            }
            imported?;
        }

        Commands::Imports { command } => imports::run(command)?,

        // ── Camera ────────────────────────────────────────────────────────
        Commands::Camera { command } => camera_command(command)?,

        // ── Push ──────────────────────────────────────────────────────────
        Commands::Push {
            library,
            passphrase_stdin,
            dry_run,
            force,
            staged,
            asset,
            json,
            spend_data,
            path,
        } => {
            let mut ws = open_workspace(&library, passphrase_stdin)?;
            if spend_data {
                // Reported first: the consent is for the path the flags describe.
                report_path(path)?.force_sync();
            }
            push_workspace(
                &mut ws,
                push_options(dry_run, force, staged, path)?,
                asset,
                json,
            )
            .await?;
        }

        // ── Restore ───────────────────────────────────────────────────────
        Commands::Restore {
            library,
            out,
            album,
            asset,
            passphrase_stdin,
            json,
        } => {
            let (ws, gate) = open_gated(&library, passphrase_stdin)?;
            // It writes every original of the scope, and which of them are hidden is not known before
            // the server's records are read.
            gate.open(&ws)?;
            let scope = match (album, asset) {
                (Some(album), _) => restore::RestoreScope::Album(album),
                (None, Some(asset)) => restore::RestoreScope::Asset(asset),
                (None, None) => restore::RestoreScope::Library,
            };
            restore_workspace(&ws, &restore_options(scope, out), json).await?;
        }

        // ── Verify ────────────────────────────────────────────────────────
        Commands::Verify {
            library,
            asset,
            signed,
            deep,
            passphrase_stdin,
            json,
        } => {
            let ws = open_workspace(&library, passphrase_stdin)?;
            let options = verify::VerifyOptions {
                assets: asset,
                signed,
                deep,
            };
            verify_workspace(&ws, &options, json).await?;
        }

        // ── Cull ──────────────────────────────────────────────────────────
        Commands::Cull {
            library,
            passphrase_stdin,
            flag,
            what,
            overwrite,
            dry_run,
            confirm_many,
            pick,
            neutral,
            reject,
            filter,
            sweep,
            retain_days,
            json,
        } => {
            let request = cull::CullRequest {
                pick,
                neutral,
                reject,
                select: flag.map(|flag| cull::Select {
                    flag: flag.into(),
                    what: what.into(),
                    overwrite,
                }),
                filter: filter.map(Into::into),
                sweep,
                retain_days,
                dry_run,
                confirm_many,
            };
            let mut ws = open_workspace(&library, passphrase_stdin)?;
            // Only a search asks for places.
            let finder: Box<dyn capsule_library::places::PlaceFinder> = if request.searches() {
                Box::new(dataset_store()?.geocoder()?)
            } else {
                Box::new(())
            };
            let languages = Languages::new::<&str>([])?;
            let places = Places {
                finder: finder.as_ref(),
                languages: &languages,
            };
            match cull::apply(&mut ws, &request, places) {
                Ok(summary) => finish(json, &summary, |summary| cull::render(&request, summary))?,
                Err(error) => {
                    return Err(failed(&error, format!("Cull failed: {error}")));
                }
            }
        }

        // ── Trash ─────────────────────────────────────────────────────────
        Commands::Trash { command } => {
            let (library, passphrase_stdin, json, request) = match command {
                TrashCommands::List { args } => return trash::list(&args),
                TrashCommands::Empty { dry_run, yes, args } => {
                    return trash::empty(&args, dry_run, yes);
                }
                TrashCommands::Delete {
                    library,
                    asset,
                    retain_days,
                    passphrase_stdin,
                    json,
                } => (
                    library,
                    passphrase_stdin,
                    json,
                    remote::TrashRequest {
                        action: remote::TrashAction::Delete,
                        assets: asset,
                        retain_days,
                    },
                ),
                TrashCommands::Restore {
                    library,
                    asset,
                    passphrase_stdin,
                    json,
                } => (
                    library,
                    passphrase_stdin,
                    json,
                    remote::TrashRequest {
                        action: remote::TrashAction::TrashRestore,
                        assets: asset,
                        retain_days: None,
                    },
                ),
            };
            let mut ws = open_workspace(&library, passphrase_stdin)?;
            trash_workspace(&mut ws, &request, json).await?;
        }

        // ── Show ──────────────────────────────────────────────────────────
        Commands::Show {
            asset,
            library,
            passphrase_stdin,
            languages,
            json,
        } => {
            let languages = Languages::new(languages)?;
            let (ws, gate) = open_gated(&library, passphrase_stdin)?;
            let failed = |error: &show::ShowError| {
                failed(
                    error,
                    format!("Show failed: {}", show::describe_error(error)),
                )
            };
            let id = show::resolve(&ws, &asset).map_err(|error| failed(&error))?;
            if ws.is_hidden_with_photo(&id) || ws.is_trashed(&id) {
                gate.open(&ws)?;
            }
            let missing = || failed(&show::ShowError::UnknownAsset(id.to_string()));
            let place = ws.place_of(&id, &languages)?.map(Into::into);
            let view = show::collect(&ws, &id, place).ok_or_else(missing)?;
            if json {
                let report = show::report(&ws, &view).ok_or_else(missing)?;
                print_json(&report)?;
            } else {
                print!("{}", info::render(&view.info, &info::region()));
                if ws.newer_assets().contains(&id) {
                    let notice = format!(
                        "This asset was {}. {}",
                        show::MADE_BY_NEWER,
                        show::NEWER_VERSION_ADVICE
                    );
                    println!("{}", notice.yellow());
                }
            }
        }

        // ── Search ────────────────────────────────────────────────────────
        Commands::Search { command } => search_command(command)?,

        // ── Export ────────────────────────────────────────────────────────
        Commands::Export { command } => Box::pin(export_command(command)).await?,
        Commands::EditFolder { command } => edit_folder::run(command)?,

        // ── Places ────────────────────────────────────────────────────────
        Commands::Places { command } => match command {
            PlacesCommands::Names {
                library,
                languages,
                passphrase_stdin,
                json,
            } => {
                let languages = Languages::new(languages)?;
                let ws = open_workspace(&library, passphrase_stdin)?;
                let geocoder = dataset_store()?.geocoder()?;
                let report = places::names(&ws, &geocoder, &languages, |line| {
                    tell(line);
                })?;
                if json {
                    print_json(&report)?;
                } else {
                    print!("{}", places::render_names(&report));
                }
            }
            PlacesCommands::Fetch {
                regions,
                languages,
                yes,
                json,
            } => {
                let selection = Selection {
                    regions,
                    languages: Languages::new(languages)?,
                };
                let catalogue = Catalogue::pinned();
                let store = dataset_store()?;
                let plan = catalogue.plan(&selection, &store)?;
                ask::confirm(yes || plan.missing.is_empty(), places::fetch_prompt(&plan))?;
                let report = places::fetch(&plan, catalogue, &store, |line| {
                    tell(line);
                })
                .await?;
                if json {
                    print_json(&report)?;
                } else {
                    print!("{}", places::render_fetch(&report));
                }
            }
            PlacesCommands::Credits { json } => {
                let credits = dataset_store()?.credits(Catalogue::pinned())?;
                if json {
                    print_json_list("credits", &credits)?;
                } else {
                    print!("{}", places::render_credits(&credits));
                }
            }
        },

        // ── Repair ────────────────────────────────────────────────────────
        Commands::Repair { command } => match command {
            RepairCommands::CaptureTime { args, json } => {
                let (mut ws, request) = open_for_repair(&args)?;
                match repair::run(&mut ws, request) {
                    Ok(summary) => finish(json, &summary, |summary| {
                        print!("{}", repair::render(request, summary));
                    })?,
                    Err(error) => return Err(repair_failed(&error)),
                }
            }
            RepairCommands::VideoInfo { args, json } => {
                let (mut ws, request) = open_for_repair(&args)?;
                match repair::video::run(&mut ws, request) {
                    Ok(summary) => finish(json, &summary, |summary| {
                        print!("{}", repair::video::render(summary));
                    })?,
                    Err(error) => return Err(repair_failed(&error)),
                }
            }
        },

        // ── Label, Region, Edit ───────────────────────────────────────────
        Commands::Label { command } => {
            let (args, add) = match command {
                LabelCommands::Add(args) => (args, true),
                LabelCommands::Remove(args) => (args, false),
            };
            let LabelArgs {
                label,
                target,
                region,
                library,
            } = args;
            edit_library(&library, |ws| {
                let target = match (target.asset, target.stack, target.album, region) {
                    (Some(asset), _, _, Some(region_id)) => edit::LabelTarget::Region {
                        asset_id: show::resolve(ws, &asset)?,
                        region_id,
                    },
                    (Some(asset), _, _, None) => {
                        edit::LabelTarget::Asset(show::resolve(ws, &asset)?)
                    }
                    (None, Some(stack), _, _) => edit::LabelTarget::Stack(stack),
                    (None, None, Some(album), _) => edit::LabelTarget::Album(album),
                    (None, None, None, _) => {
                        unreachable!("clap requires one of --asset, --stack and --album")
                    }
                };
                Ok(if add {
                    edit::Edit::AddLabel { target, label }
                } else {
                    edit::Edit::RemoveLabel { target, label }
                })
            })?;
        }
        Commands::Region { command } => match command {
            RegionCommands::Add {
                asset,
                circle,
                rect,
                label,
                library,
            } => {
                let shape = circle
                    .or(rect)
                    .ok_or_else(|| usage("give --circle or --rect"))?;
                edit_library(&library, |ws| {
                    Ok(edit::Edit::AddRegion {
                        asset_id: show::resolve(ws, &asset)?,
                        shape,
                        labels: label,
                    })
                })?;
            }
            RegionCommands::Delete {
                region,
                asset,
                library,
            } => {
                edit_library(&library, |ws| {
                    Ok(edit::Edit::DeleteRegion {
                        asset_id: show::resolve(ws, &asset)?,
                        region_id: region,
                    })
                })?;
            }
        },
        Commands::Edit { command } => match command {
            EditCommands::CaptureTime {
                time,
                asset,
                library,
            } => {
                edit_library(&library, |ws| {
                    Ok(edit::Edit::SetCaptureTime {
                        asset_id: show::resolve(ws, &asset)?,
                        capture: time,
                    })
                })?;
            }
            EditCommands::Location {
                asset,
                lat,
                lon,
                datum,
                clear,
                library,
            } => {
                edit_library(&library, |ws| {
                    let asset_id = show::resolve(ws, &asset)?;
                    Ok(match (clear, lat, lon) {
                        (true, _, _) => edit::Edit::ClearLocation { asset_id },
                        (false, Some(lat), Some(lon)) => edit::Edit::SetLocation {
                            asset_id,
                            lat,
                            lon,
                            datum,
                        },
                        (false, _, _) => {
                            unreachable!("clap requires --lat and --lon unless --clear")
                        }
                    })
                })?;
            }
            EditCommands::Caption {
                text,
                asset,
                clear: _,
                library,
            } => {
                edit_library(&library, |ws| {
                    Ok(edit::Edit::SetCaption {
                        asset_id: show::resolve(ws, &asset)?,
                        caption: text.unwrap_or_default(),
                    })
                })?;
            }
            EditCommands::Rating {
                stars,
                asset,
                library,
            } => {
                edit_library(&library, |ws| {
                    Ok(edit::Edit::SetRating {
                        asset_id: show::resolve(ws, &asset)?,
                        stars,
                    })
                })?;
            }
        },

        Commands::Metadata {
            command: MetadataCommands::Time { command },
        } => metadata_time_command(command)?,

        // ── Share ─────────────────────────────────────────────────────────
        Commands::Share { command } => match command {
            ShareCommands::Create {
                library,
                album,
                asset,
                include_hidden,
                expires_at,
                passphrase_stdin,
                protect,
                link_passphrase_stdin,
                json,
            } => {
                let scope = match (album, asset) {
                    (_, Some(asset)) => capsule_core::sharing::ShareScope::Asset(asset),
                    (Some(album), None) => capsule_core::sharing::ShareScope::Album(album),
                    (None, None) => {
                        unreachable!("clap requires --album unless --asset is present")
                    }
                };
                let hidden = if include_hidden {
                    capsule_core::sharing::HiddenAssets::Included
                } else {
                    capsule_core::sharing::HiddenAssets::LeftOut
                };
                share_create(ShareCreateRun {
                    library: &library,
                    scope,
                    hidden,
                    expires_at,
                    passphrase_stdin,
                    protect,
                    link_passphrase_stdin,
                    json,
                })
                .await?;
            }
            ShareCommands::Open {
                url,
                out,
                link_passphrase_stdin,
                json,
            } => share_open(&url, &out, link_passphrase_stdin, json).await?,
            ShareCommands::Hidden {
                library,
                passphrase_stdin,
                json,
            } => Box::pin(share_hidden(&library, passphrase_stdin, json)).await?,
            ShareCommands::Revoke { opaque_id, json } => share_revoke(&opaque_id, json).await?,
        },

        // ── Drop ──────────────────────────────────────────────────────────
        Commands::Album { command } => album::run(command).await?,
        Commands::Duplicates { command } => duplicates::run(command)?,
        Commands::Stack { command } => Box::pin(stack::run(command)).await?,
        Commands::Moderation { command } => moderation::run(command).await?,
        Commands::Contact { command } => contact::run(command).await?,
        Commands::Device { command } => device::run(command).await?,
        Commands::Drop {
            command:
                command @ (DropCommands::List { .. }
                | DropCommands::Adopt { .. }
                | DropCommands::Reject { .. }
                | DropCommands::Send { .. }),
        } => Box::pin(drop_inbox::run(command)).await?,
        Commands::Drop {
            command: DropCommands::Link { command },
        } => match command {
            DropLinkCommands::Create {
                library,
                expires_at,
                max_total_bytes,
                max_file_count,
                max_file_size,
                single_use,
                passphrase_stdin,
                protect,
                link_passphrase_stdin,
                json,
            } => {
                let caps = LinkCaps {
                    expires_at,
                    max_total_bytes,
                    max_file_count,
                    max_file_size,
                    single_use,
                };
                let mut ws = open_workspace(&library, passphrase_stdin)?;
                let passphrase = link_passphrase(protect, link_passphrase_stdin)?;
                drop_link_create(&mut ws, caps, passphrase.as_deref(), json).await?;
            }
            DropLinkCommands::List { json } => drop_link_list(json).await?,
            DropLinkCommands::Revoke { opaque_id, json } => {
                drop_link_revoke(&opaque_id, json).await?;
            }
        },

        // ── Federation ────────────────────────────────────────────────────
        Commands::Federation { command } => match command {
            FederationCommands::Subscribe { issuer, json } => {
                federation_subscribe(&issuer, &mut std::io::stdin().lock(), json).await?;
            }
            FederationCommands::List { json } => federation_list(json).await?,
            FederationCommands::Unsubscribe {
                peer,
                album_id,
                json,
            } => federation_unsubscribe(&peer, &album_id, json).await?,
            FederationCommands::Assets {
                peer,
                album_id,
                json,
            } => federation_assets(&peer, &album_id, json).await?,
            FederationCommands::Metadata {
                peer,
                album_id,
                asset_id,
                out,
                json,
            } => federation_metadata(&peer, &album_id, &asset_id, &out, json).await?,
        },

        // ── Peer ──────────────────────────────────────────────────────────
        Commands::Peer { command } => match command {
            PeerCommands::Discover { timeout, json } => {
                let window = std::time::Duration::from_secs(timeout);
                let report = tokio::task::block_in_place(|| peer::discover::discover(window))
                    .map_err(|error| peer_run_error("Discover", &error))?;
                if json {
                    print_json(&report)?;
                } else {
                    for line in report.lines() {
                        println!("{line}");
                    }
                }
            }
            PeerCommands::Delegate {
                library,
                to,
                asset,
                out,
                peer,
                deadline_hours,
                passphrase_stdin,
                json,
            } => {
                let mut options = match (peer, out, to) {
                    (Some(peer), _, to) => peer::DelegateOptions::over_peer(peer, to, asset),
                    (None, Some(out), Some(to)) => peer::DelegateOptions::new(to, asset, out),
                    _ => {
                        return Err(usage(
                            "Name where the hand-offs go: --out DIR with --to DEVICE_ID, or \
                             --peer HOST:PORT",
                        ));
                    }
                };
                options.deadline_ms = deadline_hours.saturating_mul(60 * 60 * 1000);
                let ws = open_workspace(&library, passphrase_stdin)?;
                peer_delegate(&ws, &options, json).await?;
            }
            PeerCommands::Accept {
                library,
                from,
                listen,
                listen_timeout,
                no_advertise,
                staged,
                passphrase_stdin,
                json,
            } => {
                let ws = open_workspace(&library, passphrase_stdin)?;
                let push = push_options(false, false, staged, PathArgs::default())?;
                let listen = match listen {
                    Some(address) => Some(
                        peer_listen(
                            "Accept",
                            address,
                            std::time::Duration::from_secs(listen_timeout),
                            !no_advertise,
                        )
                        .await?,
                    ),
                    None => None,
                };
                let options = peer::AcceptOptions {
                    from,
                    policy: push.policy,
                    connection: push.connection,
                    listen,
                };
                peer_accept(&ws, options, json).await?;
            }
            PeerCommands::Status {
                library,
                ack,
                passphrase_stdin,
                json,
            } => {
                let mut ws = open_workspace(&library, passphrase_stdin)?;
                peer_status(&mut ws, &ack, json).await?;
            }
            PeerCommands::Discard {
                library,
                hand_off,
                passphrase_stdin,
                json,
            } => {
                let ws = open_workspace(&library, passphrase_stdin)?;
                peer_discard(&ws, &hand_off, json)?;
            }
            PeerCommands::ForgetDelete {
                library,
                asset,
                passphrase_stdin,
                json,
            } => {
                let ws = open_workspace(&library, passphrase_stdin)?;
                peer_forget_delete(&ws, asset, json)?;
            }
            PeerCommands::Offer {
                library,
                peer,
                to,
                asset,
                passphrase_stdin,
                json,
            } => {
                let options = peer::OfferOptions {
                    peer,
                    to,
                    assets: asset.into_iter().collect(),
                };
                let ws = open_workspace(&library, passphrase_stdin)?;
                peer_offer(&ws, &options, json).await?;
            }
            PeerCommands::Pull {
                library,
                listen,
                listen_timeout,
                no_advertise,
                passphrase_stdin,
                json,
            } => {
                let mut ws = open_workspace(&library, passphrase_stdin)?;
                peer_pull(
                    &mut ws,
                    listen,
                    std::time::Duration::from_secs(listen_timeout),
                    !no_advertise,
                    json,
                )
                .await?;
            }
        },

        // ── Demo ──────────────────────────────────────────────────────────
        Commands::Demo {
            workdir,
            image,
            json,
        } => {
            demo::run(workdir, image, json)?;
        }

        // ── Sync ──────────────────────────────────────────────────────────
        Commands::Sync {
            command:
                Some(SyncCommands::Reannounce {
                    library,
                    passphrase_stdin,
                    dry_run,
                    json,
                }),
            ..
        } => {
            let ws = open_workspace(&library, passphrase_stdin)?;
            reannounce_workspace(&ws, dry_run, json).await?;
        }
        Commands::Sync {
            command: Some(SyncCommands::Forget { asset, entry, json }),
            ..
        } => sync_forget(&asset, entry.as_deref(), json).await?,
        Commands::Sync {
            command: None,
            force,
            dry_run,
            library,
            passphrase_stdin,
            json,
        } => {
            sync(SyncRun {
                dry_run,
                from_start: force,
                library: library.as_deref(),
                passphrase_stdin,
                json,
            })
            .await?;
        }

        // ── Status ────────────────────────────────────────────────────────
        Commands::Status {
            library,
            passphrase_stdin,
            json,
        } => {
            let library = library
                .map(|library| open_workspace(&library, passphrase_stdin))
                .transpose()?;
            tell("Checking Capsule status...".blue());
            let status = status::StatusInfo::collect(library.as_ref()).await?;
            finish(json, &status, status::StatusInfo::display)?;
        }

        // ── Doctor ────────────────────────────────────────────────────────
        Commands::Doctor {
            library,
            deep,
            budget,
            passphrase_stdin,
            json,
        } => {
            let unlock = unlock::unlock(&library, passphrase_stdin)?;
            let options = doctor::Options { deep, budget, json };
            doctor::run(&library, unlock.credential(), options).await?;
        }

        // ── Server info ───────────────────────────────────────────────────
        Commands::ServerInfo { json } => server_info(json).await?,
        Commands::Diagnostics {
            ask_server,
            path,
            json,
        } => diagnostics::run(path, ask_server, json).await?,
        Commands::Decoders { file, json } => {
            let report = decoders::look(file.as_deref());
            finish(json, &report, |report| {
                say_block(decoders::render(report));
            })?;
        }
        Commands::Inspect {
            paths,
            exclude,
            decode,
            all,
            progress,
            json,
        } => inspect::run(&inspect::Request {
            paths,
            exclude,
            decode,
            all,
            progress,
            json,
        })?,
        Commands::ServerKeys {
            library,
            trust,
            json,
        } => {
            let remote = remote::RemoteConfig::from_env();
            let report = server_keys::run(&remote, &library, trust.as_deref())
                .await
                .map_err(|error| failed(&error, error.to_string()))?;
            if json {
                print_json(&report)?;
            } else {
                for line in server_keys::lines(&report) {
                    println!("{line}");
                }
            }
        }
        Commands::Docs { json } => {
            let report = docs::DocsReport::current();
            tracing::debug!(url = report.url(), "documentation address for this build");
            if json {
                print_json(&report)?;
            } else {
                println!("{}", report.url());
            }
        }

        // ── List ──────────────────────────────────────────────────────────
        Commands::List {
            include_deleted,
            json,
        } => list(include_deleted, json).await?,

        // ── Match ─────────────────────────────────────────────────────────
        Commands::Match { path, json } => {
            tell(
                format!(
                    "Matching metadata for file: {}",
                    path.to_string_lossy().blue()
                )
                .green(),
            );

            if !path.exists() {
                return Err(usage(format!("File does not exist: {}", path.display())));
            }
            if !path.is_file() {
                return Err(usage(format!("Path is not a file: {}", path.display())));
            }

            let metadata = FileMetadata::from_file_path(&path)
                .await
                .map_err(|e| eyre!("Failed to get file metadata: {e}"))?;
            if json {
                print_json(&metadata)?;
            } else {
                println!("{}", "File metadata:".green());
                println!("{metadata:#?}");
            }
        }

        // ── Reset ─────────────────────────────────────────────────────────
        Commands::Reset {
            config,
            data,
            cache,
            all,
            yes,
            json,
        } => {
            let chosen = reset::Chosen {
                config: config || all,
                data: data || all,
                cache: cache || all,
            };
            reset::run(chosen, yes, json)?;
        }
    }

    Ok(())
}

// ─── Networked commands ───────────────────────────────────────────────

/// Read a value from a flag, else prompt for it. Prompting needs a terminal, so the flag is
/// what makes these commands usable from a script, a CI job, or a heredoc.
fn flag_or_prompt(value: Option<String>, prompt: String) -> Result<String> {
    match value {
        Some(v) => Ok(v),
        None => Input::new()
            .with_prompt(prompt)
            .interact_text()
            .map_err(|e| eyre!("Failed to read input: {e}")),
    }
}

/// Read a secret from stdin when `stdin_flag` names the `--*-stdin` flag that asked for it,
/// or prompt for it.
///
/// The flag is passed through so an empty stdin is reported against the flag this command
/// actually has (`--password-stdin`, `--passphrase-stdin`, `--recovery-secret-stdin`).
fn read_password(stdin_flag: Option<&str>, prompt: String) -> Result<String> {
    if let Some(flag) = stdin_flag {
        return read_stdin_secret(&mut std::io::stdin().lock(), flag);
    }
    Password::new()
        .with_prompt(prompt)
        .interact_on(&ask::terminal())
        .map_err(|error| ask::not_read(&error))
}

/// The stdin half of [`read_password`]: the first line of `reader`, with only the trailing
/// newline trimmed so a secret containing spaces survives (the convention
/// `docker login --password-stdin` uses). An empty line is refused, naming `flag`.
fn read_stdin_secret(reader: &mut impl std::io::BufRead, flag: &str) -> Result<String> {
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| eyre!("Failed to read password from stdin: {e}"))?;
    let secret = line.trim_end_matches(['\n', '\r']).to_string();
    if secret.is_empty() {
        return Err(usage(format!("{flag} was given but stdin was empty")));
    }
    Ok(secret)
}

/// What a password sign-in or registration says on a server that accepts only its identity
/// provider: the English catalog message for `error.auth.password_disabled`, and the sign-in that
/// works there.
pub(crate) fn password_disabled_refusal() -> String {
    format!(
        "{} Sign in with `capsule auth login --oidc`, or `capsule auth login --oidc --device` \
         from another device.",
        error_message(capsule_i18n::error_codes::AUTH_PASSWORD_DISABLED)
    )
}

/// Refuse a password sign-in or registration before anything is asked for, when the server's
/// `server-info` record says it refuses passwords ([`remote::password_sign_in_disabled`]: an
/// unreadable record lets the prompt through, and the server stays the authority).
///
/// Returns what the record said, for the `--json` report of a sign-in that went on.
async fn refuse_password_if_disabled(remote: &remote::RemoteConfig) -> Result<bool> {
    let disabled = remote::password_sign_in_disabled(remote).await;
    if disabled {
        tracing::info!("server refuses passwords; not asking for one");
        return Err(eyre::Report::new(Failure {
            kind: Kind::Refused,
            code: Some(capsule_i18n::error_codes::AUTH_PASSWORD_DISABLED.to_owned()),
            message: password_disabled_refusal(),
            details: None,
        }));
    }
    Ok(disabled)
}

/// `capsule auth register`: create an account for the library at `library` over the SDK, persist
/// the session, and publish the library's device directory.
///
/// The password is read before the library passphrase, which is also the order of the two stdin
/// lines when both `--*-stdin` flags are given.
async fn auth_register(
    library: &Path,
    email: Option<String>,
    password_stdin: bool,
    passphrase_stdin: bool,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    refuse_password_if_disabled(&remote)
        .await
        .map_err(|refusal| after("Could not create the account: ", &refusal))?;

    // An address and a password, and nothing else. The server takes nothing else: a
    // display name is a fact about a person, and the profile surface that would hold one is
    // owed rather than assumed. Prompting for a value the server discards would be worse than
    // not asking.
    let email = flag_or_prompt(email, EMAIL_PROMPT.to_owned())?;
    let password = if password_stdin {
        read_password(Some("--password-stdin"), String::new())?.into()
    } else {
        ask::new_secret(
            "New account password",
            "Repeat the account password",
            "The passwords do not match.",
        )?
    };

    let unlock = unlock::unlock(library, passphrase_stdin)?;
    // Before the server hears of the account: opening writes the library's keys if it has none.
    let mut workspace = open_as_it_is(library, unlock.credential()).map_err(|e| {
        let why = describe_open_error(&e);
        failed(&e, format!("Could not create the account: {why}"))
    })?;
    warn_unanchored(&workspace);

    tell("Creating your Capsule account…".green());
    let registered = match remote::auth_register(&remote, &store, &mut workspace, &email, &password)
        .await
    {
        Ok(registered) => registered,
        Err(error @ remote::RemoteError::Auth(_)) => {
            return Err(failed(
                &error,
                format!(
                    "Could not create the account: {}",
                    describe_remote_error(&error)
                ),
            ));
        }
        Err(error) => {
            return Err(failed(
                &error,
                format!(
                    "The account was created and its key is in the library at {}, but this device \
                     is not listed on the server yet: {} Run 'capsule auth escrow --library {}' to \
                     finish.",
                    library.display(),
                    describe_remote_error(&error),
                    library.display()
                ),
            ));
        }
    };
    let report = RegisterReport {
        registered: true,
        email,
        user_id: registered.user_id,
        published: registered.directory_version.is_some(),
        directory_version: registered.directory_version,
    };
    if json {
        print_json(&report)?;
    } else {
        println!(
            "{}",
            format!("Account created. Signed in as {}.", report.email).green()
        );
        if !report.published {
            println!("{}", REGISTER_UNPUBLISHED.yellow());
        }
    }
    Ok(())
}

/// What `capsule auth register` adds for a library that already holds assets.
const REGISTER_UNPUBLISHED: &str = "This library already holds photos under its own id, so \
                                    nothing can be backed up yet. Run 'capsule auth escrow' on \
                                    it next, and the server takes over that id. Do it within 7 \
                                    days: an account that publishes no device \
                                    is deleted after that.";

/// What `capsule auth register --json` prints once the account exists and its session is stored.
#[derive(Debug, serde::Serialize)]
struct RegisterReport {
    /// Always true: a registration the server refused exits non-zero and prints no document.
    registered: bool,
    /// The address the account signs in with.
    email: String,
    /// The server's id for the account.
    user_id: uuid::Uuid,
    /// Whether this device is listed in the account's directory, without which nothing can be
    /// backed up. `false` for a library that held assets already: `capsule auth escrow` is next.
    published: bool,
    /// The version of the directory that lists it.
    directory_version: Option<u64>,
}

/// The prompt for an account's email address.
const EMAIL_PROMPT: &str = "Email";

/// The prompt for an account's password.
const PASSWORD_PROMPT: &str = "Password";

/// `capsule auth login`: read credentials from flags or prompts, authenticate over the SDK,
/// and persist the session.
///
/// With `json`, stdout carries exactly one document, [`LoginReport`]; the progress lines and the
/// second-factor notice go to stderr, beside the prompts.
async fn auth_login(
    email: Option<String>,
    password_stdin: bool,
    code_stdin: bool,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let password_disabled = refuse_password_if_disabled(&remote)
        .await
        .map_err(|refusal| after(LOGIN_FAILED, &refusal))?;

    let email = flag_or_prompt(email, EMAIL_PROMPT.to_owned())?;
    let password = read_password(
        password_stdin.then_some("--password-stdin"),
        PASSWORD_PROMPT.to_owned(),
    )?;

    tell("Logging in to Capsule…".green());
    let step = match remote::auth_login(&remote, &store, &email, &password).await {
        Ok(step) => step,
        Err(error) => {
            return Err(failed(
                &error,
                format!("{LOGIN_FAILED}{}", describe_remote_error(&error)),
            ));
        }
    };

    let second_factor = finish_second_factor(&remote, &store, step, code_stdin).await?;

    if json {
        let report = LoginReport {
            signed_in: true,
            email,
            second_factor,
            password_disabled,
        };
        print_json(&report)?;
    } else {
        println!("{}", format!("Logged in as {email}.").green());
    }
    Ok(())
}

/// What `capsule auth login --json` prints once the session is stored.
#[derive(Debug, serde::Serialize)]
struct LoginReport {
    /// Always true: a sign-in that did not finish exits non-zero and prints no document.
    signed_in: bool,
    /// The account the session belongs to.
    email: String,
    /// Whether the sign-in asked for an authenticator code.
    second_factor: bool,
    /// What the server's `server-info` record said about password sign-in
    /// (`auth.password_disabled`): `false` here, since a server that said `true` is refused
    /// before the password is asked for, and an unreadable or older record reads `false`.
    password_disabled: bool,
}

/// What `capsule server-info --json` prints: how the server signs people in.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
struct ServerInfoReport {
    /// The server's canonical origin.
    server_id: String,
    /// Whether the server has an identity provider (`capsule auth login --oidc`).
    oidc: bool,
    /// Whether the server refuses password registration and sign-in. `false` for a server
    /// whose record predates the field.
    password_disabled: bool,
}

impl From<capsule_sdk::auth::SignInOptions> for ServerInfoReport {
    fn from(options: capsule_sdk::auth::SignInOptions) -> Self {
        Self {
            server_id: options.server_id,
            oidc: options.oidc,
            password_disabled: options.password_disabled,
        }
    }
}

/// The lines a person reads after `capsule server-info`.
fn server_info_lines(report: &ServerInfoReport) -> Vec<String> {
    vec![
        format!("Server: {}", printable(&report.server_id)),
        format!(
            "Identity provider: {}",
            if report.oidc {
                "available (capsule auth login --oidc)"
            } else {
                "not configured"
            }
        ),
        format!(
            "Password sign-in: {}",
            if report.password_disabled {
                "refused"
            } else {
                "accepted"
            }
        ),
    ]
}

/// `capsule server-info`: read the server's public `server-info` record and say how it signs
/// people in. Unlike the advisory read a sign-in makes, a record that cannot be read fails the
/// command: reading it is all this command does.
///
/// With `json`, stdout carries exactly one document, [`ServerInfoReport`].
async fn server_info(json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let report =
        ServerInfoReport::from(remote::sign_in_options(&remote).await.map_err(|error| {
            failed(
                &error,
                format!(
                    "Could not read the server's info: {}",
                    describe_remote_error(&error)
                ),
            )
        })?);
    if json {
        print_json(&report)?;
    } else {
        for line in server_info_lines(&report) {
            println!("{line}");
        }
    }
    Ok(())
}

/// What `capsule auth logout --json` prints.
#[derive(Debug, serde::Serialize)]
struct LogoutReport {
    /// Whether a session was stored and is now gone; false when there was nothing to sign out.
    signed_out: bool,
}

/// What `capsule auth activity --json` prints.
#[derive(Debug, serde::Serialize)]
struct ActivityReport {
    /// The account's events, newest first.
    events: Vec<remote::ActivityEntry>,
}

/// What `capsule share revoke --json` and `capsule drop link revoke --json` print.
#[derive(Debug, serde::Serialize)]
struct RevokeReport {
    /// The opaque id of the link that no longer opens.
    opaque_id: String,
    /// Always true: a refused revoke exits non-zero and prints no document.
    revoked: bool,
}

/// What `capsule sync --json` prints: the drain, and the re-announce a `--library` run made
/// after the server had rebuilt the library's index.
#[derive(Debug, serde::Serialize)]
struct SyncReport {
    #[serde(flatten)]
    sync: remote::SyncSummary,
    /// The re-announce report, when the drain met a rebuilt index and `--library` was given.
    reannounce: Option<reannounce::ReannounceSummary>,
}

/// Where this machine keeps the place-name datasets it has fetched. Every library shares them.
fn dataset_store() -> Result<DatasetStore> {
    let data = get_data_dir().ok_or_else(|| eyre!("Failed to get data directory"))?;
    Ok(DatasetStore::new(data.join("places")))
}

/// Finish a sign-in that answered a second-factor challenge, by asking for the code.
///
/// The first factor verified and the sign-in may not be finished. The code comes from a prompt, or
/// with `code_stdin` from the next line of stdin. Shared by the password and the identity-provider sign-ins, which honour the
/// same factor.
///
/// Returns whether a code was asked for.
async fn finish_second_factor(
    remote: &remote::RemoteConfig,
    store: &session::SessionStore,
    step: remote::LoginStep,
    code_stdin: bool,
) -> Result<bool> {
    let remote::LoginStep::SecondFactorRequired { mfa_token } = step else {
        return Ok(false);
    };
    tell("This account has two-factor authentication switched on.".yellow());
    let code = two_factor::read_code(code_stdin)?;
    if let Err(error) = remote::auth_verify_totp(remote, store, &mfa_token, code.trim()).await {
        return Err(failed(
            &error,
            format!("{LOGIN_FAILED}{}", describe_remote_error(&error)),
        ));
    }
    Ok(true)
}

/// Provider-authored text with its control characters dropped, so a provider cannot write
/// escape sequences into the terminal: the one filter the CLI's prints and the TUI's account
/// screen both pass that text through.
pub(crate) fn printable(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// The line a browser sign-in prints above the authorization address.
pub(crate) const OIDC_OPEN_ADDRESS: &str = "To sign in, open this address in a browser:";

/// The line a browser sign-in prints when no browser could be opened for it.
pub(crate) const OIDC_NO_BROWSER: &str =
    "No browser could be opened from here. Open the address above in any browser.";

/// The line a device sign-in prints above the verification address.
pub(crate) const DEVICE_OPEN_ADDRESS: &str = "On any device with a browser, open this address:";

/// The line a device sign-in prints above the address that already carries the code.
pub(crate) const DEVICE_OPEN_COMPLETE: &str =
    "Or open this address, which already carries the code:";

/// The line a device sign-in prints carrying the code to enter.
pub(crate) fn device_code_line(user_code: &str) -> String {
    format!("and enter this code: {user_code}")
}

/// The line a browser sign-in prints while it waits, in whole minutes rounded up.
pub(crate) fn oidc_waiting_line(waited: std::time::Duration) -> String {
    match waited.as_secs().div_ceil(60) {
        1 => "Waiting up to 1 minute for the sign-in to finish…".to_owned(),
        count => format!("Waiting up to {count} minutes for the sign-in to finish…"),
    }
}

/// The line a device sign-in prints while it waits, in whole minutes rounded up.
pub(crate) fn device_waiting_line(waited: std::time::Duration) -> String {
    match waited.as_secs().div_ceil(60) {
        1 => "Waiting up to 1 minute for you to approve the sign-in…".to_owned(),
        count => format!("Waiting up to {count} minutes for you to approve the sign-in…"),
    }
}

/// The line an identity-provider sign-in prints when it succeeds.
const OIDC_SUCCESS: &str = "Signed in through your identity provider.";

/// The pages the loopback listener shows the browser: shared by `capsule auth login --oidc` and
/// the TUI's account screen, both of which finish the sign-in in the terminal.
pub(crate) fn oidc_callback_pages() -> oidc::CallbackPages {
    oidc::CallbackPages {
        received: "Capsule received your sign-in. Return to the terminal, which finishes signing \
                   you in."
            .to_owned(),
        refused: "The sign-in did not complete. Return to the terminal to see why.".to_owned(),
    }
}

/// What `capsule auth login --oidc [--device] --json` prints once the session is stored.
#[derive(Debug, serde::Serialize)]
struct OidcLoginReport {
    /// Always true: a sign-in that did not finish exits non-zero and prints no document.
    signed_in: bool,
    /// How the identity provider was reached: `browser` (`--oidc`) or `device` (`--device`).
    flow: &'static str,
    /// Whether the sign-in asked for an authenticator code.
    second_factor: bool,
}

/// Finish an identity-provider sign-in that settled as `step`: the second factor, then the
/// success line, or under `json` the one [`OidcLoginReport`] on stdout.
async fn finish_oidc_login(
    remote: &remote::RemoteConfig,
    store: &session::SessionStore,
    step: remote::LoginStep,
    flow: &'static str,
    (code_stdin, json): (bool, bool),
) -> Result<()> {
    let second_factor = finish_second_factor(remote, store, step, code_stdin).await?;
    if json {
        let report = OidcLoginReport {
            signed_in: true,
            flow,
            second_factor,
        };
        print_json(&report)?;
    } else {
        println!("{}", OIDC_SUCCESS.green());
    }
    Ok(())
}

/// `capsule auth login --oidc`: sign in through the server's identity provider in a browser,
/// over a loopback listener, and persist the session ([`oidc`] owns the flow).
///
/// With `json`, the address and the progress lines go to stderr and stdout carries exactly one
/// document, [`OidcLoginReport`].
async fn auth_login_oidc(no_browser: bool, code_stdin: bool, json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let ceremony = oidc::SdkCeremony::new(&remote, &store).map_err(|error| {
        failed(
            &error,
            format!("{LOGIN_FAILED}{}", describe_remote_error(&error)),
        )
    })?;

    tell("Signing in to Capsule through your identity provider…".green());
    let step = oidc_in_browser(&ceremony, no_browser)
        .await
        .map_err(|error| {
            failed(
                &error,
                format!("{LOGIN_FAILED}{}", describe_oidc_error(&error)),
            )
        })?;

    finish_oidc_login(&remote, &store, step, "browser", (code_stdin, json)).await
}

/// Run `ceremony` through a browser over the loopback listener, printing its address.
async fn oidc_in_browser<C: oidc::Ceremony>(
    ceremony: &C,
    no_browser: bool,
) -> Result<C::Outcome, oidc::OidcLoginError> {
    let show = |authorization_url: &str, waited: std::time::Duration| {
        tell(OIDC_OPEN_ADDRESS);
        tell(authorization_url);
        if !no_browser && !oidc::open_in_browser(authorization_url) {
            tell(OIDC_NO_BROWSER.yellow());
        }
        tell(oidc_waiting_line(waited));
    };
    oidc::login(
        ceremony,
        show,
        &oidc_callback_pages(),
        oidc::LISTENER_TIMEOUT,
    )
    .await
}

/// What `capsule auth reauth --json` prints.
#[derive(Debug, serde::Serialize)]
struct ReauthReport {
    /// Always true: a refused credential exits non-zero and prints no document.
    reauthenticated: bool,
}

/// What `capsule auth reauth` proves.
#[derive(Debug, Clone, Copy)]
enum ReauthProof {
    /// The account's password, from stdin or a prompt.
    Password { stdin: bool },
    /// A sign-in through the identity provider.
    Provider { no_browser: bool },
}

/// `capsule auth reauth`: prove a credential again on the stored session, with the account's
/// password or through the identity provider. The session keeps its tokens.
///
/// With `json`, stdout carries exactly one document, [`ReauthReport`].
async fn auth_reauth(proof: ReauthProof, json: bool) -> Result<()> {
    let refused = |error: &remote::RemoteError| {
        failed(
            error,
            format!(
                "Could not confirm it is you: {}",
                describe_remote_error(error)
            ),
        )
    };
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    match proof {
        ReauthProof::Provider { no_browser } => {
            let ceremony = oidc::SdkReauthentication::new(&remote, &store)
                .await
                .map_err(|error| refused(&error))?;
            oidc_in_browser(&ceremony, no_browser)
                .await
                .map_err(|error| {
                    failed(
                        &error,
                        format!(
                            "Could not confirm it is you: {}",
                            describe_oidc_error(&error)
                        ),
                    )
                })?;
        }
        ReauthProof::Password { stdin } => {
            // Before the prompt: a password typed for a session that is not there is wasted.
            if store.load()?.is_none() {
                return Err(refused(&remote::RemoteError::NotAuthenticated));
            }
            let password = read_password(
                stdin.then_some("--password-stdin"),
                PASSWORD_PROMPT.to_owned(),
            )?;
            remote::auth_reauth(&remote, &store, &password)
                .await
                .map_err(|error| refused(&error))?;
        }
    }
    if json {
        let report = ReauthReport {
            reauthenticated: true,
        };
        print_json(&report)?;
    } else {
        println!("{}", "Confirmed. Run the command that asked again.".green());
    }
    Ok(())
}

/// `capsule auth login --oidc --device`: sign in through the server's identity provider from
/// another device (RFC 8628, issue #635) — print the address and the code, poll until the person
/// approves, and persist the session ([`oidc::login_device`] owns the flow).
///
/// With `json`, the address, the code and the progress lines go to stderr and stdout carries
/// exactly one document, [`OidcLoginReport`].
async fn auth_login_oidc_device(code_stdin: bool, json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let ceremony = oidc::SdkCeremony::new(&remote, &store).map_err(|error| {
        failed(
            &error,
            format!("{LOGIN_FAILED}{}", describe_remote_error(&error)),
        )
    })?;

    tell("Signing in to Capsule through your identity provider, from another device…".green());
    let show = |pending: &capsule_sdk::auth::OidcDeviceAuthorization,
                waited: std::time::Duration| {
        // Provider-authored, printed to a terminal: control characters are dropped, as the
        // server already refused any code carrying one.
        tell(DEVICE_OPEN_ADDRESS);
        tell(printable(&pending.verification_uri));
        tell(device_code_line(&printable(&pending.user_code)).bold());
        if let Some(complete) = &pending.verification_uri_complete {
            tell(DEVICE_OPEN_COMPLETE);
            tell(printable(complete));
        }
        tell(device_waiting_line(waited));
    };
    let step = oidc::login_device(&ceremony, show, oidc::DEVICE_TIMEOUT)
        .await
        .map_err(|error| {
            failed(
                &error,
                format!("{LOGIN_FAILED}{}", describe_oidc_error(&error)),
            )
        })?;

    finish_oidc_login(&remote, &store, step, "device", (code_stdin, json)).await
}

/// What a failed `capsule auth login` starts its reason with.
const LOGIN_FAILED: &str = "Login failed: ";

/// A human-readable reason for an OIDC sign-in failure.
///
/// A refused loopback redirect gets the remedy rather than only the code: the server's operator
/// has to set `OIDC_ALLOW_LOOPBACK_REDIRECT=true`, which is off by default, and nothing the person
/// at the terminal does will change that.
pub(crate) fn describe_oidc_error(error: &oidc::OidcLoginError) -> String {
    match error {
        oidc::OidcLoginError::Remote(remote::RemoteError::Auth(
            capsule_sdk::auth::AuthError::OidcRedirectInvalid,
        )) => "This server does not accept sign-ins from the command line through its identity \
               provider. Its operator can allow them by setting \
               OIDC_ALLOW_LOOPBACK_REDIRECT=true."
            .to_owned(),
        oidc::OidcLoginError::Remote(error) => describe_remote_error(error),
        oidc::OidcLoginError::Listener(error) => {
            format!("This computer could not listen for the sign-in to come back: {error}")
        }
        oidc::OidcLoginError::TimedOut { .. } => {
            "No sign-in came back in time. Run the command again to start a new one.".to_owned()
        }
        oidc::OidcLoginError::DeviceTimedOut { .. } => {
            "The sign-in was not approved in time. Run the command again to get a new code."
                .to_owned()
        }
        oidc::OidcLoginError::Denied { error, description } => {
            // Provider-authored text, printed to a terminal: control characters are dropped so
            // a provider cannot write escape sequences into it.
            let error = printable(error);
            match description {
                Some(description) => format!(
                    "The identity provider did not sign you in ({error}): {}",
                    printable(description)
                ),
                None => format!("The identity provider did not sign you in ({error})."),
            }
        }
    }
}

/// `capsule auth escrow`: set recovery up for the library at `library`, as the signed-in
/// account (#624). [`remote::auth_escrow`] owns the flow; this is its terminal: the library
/// passphrase, the one showing of the minted secret, and the type-back gate.
///
/// Without a terminal the gate reads the next line of stdin. With `json` the secret is an event
/// line on stdout, [`EscrowEvent::Secret`], and the last line is [`EscrowEvent::Stored`]. The
/// secret is never logged.
async fn auth_escrow(
    library: &Path,
    passphrase_stdin: bool,
    replace: bool,
    current: CurrentSecret,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;

    let unlock = unlock::unlock(library, passphrase_stdin)?;
    let mut workspace = open_as_it_is(library, unlock.credential())
        .map_err(|e| failed(&e, escrow_failed(&describe_open_error(&e))))?;
    warn_unanchored(&workspace);

    let current = match current {
        CurrentSecret::NotGiven => None,
        given => Some(zeroize::Zeroizing::new(read_password(
            (given == CurrentSecret::Stdin).then_some("--current-secret-stdin"),
            "Current recovery secret".to_owned(),
        )?)),
    };
    let replace = match &current {
        Some(current) => remote::Replace::AtOnce { current },
        None if replace => remote::Replace::AfterWait,
        None => remote::Replace::No,
    };

    let path = library.display().to_string();
    tell(format!("Setting up recovery for the library at {path}…").green());
    let confirm = |secret: &capsule_sdk::recovery::MintedSecret| {
        let hex = zeroize::Zeroizing::new(secret.to_hex());
        if json {
            let event = EscrowEvent::Secret {
                recovery_secret: &hex,
            };
            // A caller that never saw the secret cannot confirm it, so nothing is stored.
            return output::heard(output::print_event(&event)) && typed_back(secret);
        }
        println!(
            "Your recovery secret is shown once and never again. Write it down and keep it \
             somewhere safe:\n\n    {}\n",
            *hex
        );
        if !ask::can_ask() {
            return typed_back(secret);
        }
        match Input::<String>::new()
            .with_prompt("Type the recovery secret back to confirm you saved it")
            .interact_text()
        {
            Ok(typed) => typed_back_matches(secret, &typed),
            Err(error) => {
                tracing::warn!(%error, "escrow: the type-back prompt could not be read");
                false
            }
        }
    };
    let stored = remote::auth_escrow(
        &remote,
        &store,
        &mut workspace,
        replace,
        DeviceTier::Normal,
        confirm,
    )
    .await;
    match stored {
        Ok(setup) if json => output::print_event(&EscrowEvent::Stored {
            user_id: setup.user_id,
            replaced: setup.replaced,
            effective_in_seconds: setup.effective_in,
        }),
        Ok(remote::EscrowSetup {
            effective_in: Some(seconds),
            ..
        }) => {
            println!("{}", escrow_waits(seconds).yellow());
            Ok(())
        }
        Ok(setup) => {
            println!(
                "{}",
                format!(
                    "Recovery is set up. The library at {path} is bound to your account, and \
                     'capsule auth recover' can restore your account on a new machine with the \
                     recovery secret you saved."
                )
                .green()
            );
            if setup.replaced {
                println!("{}", ESCROW_REPLACED.yellow());
            }
            println!("{}", recovery_kit::OFFER);
            Ok(())
        }
        Err(remote::RemoteError::NotAuthenticated) => Err(not_authenticated()),
        Err(error) => Err(failed(&error, describe_escrow_error(&error))),
    }
}

/// One line of `capsule auth escrow --json`.
#[derive(serde::Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum EscrowEvent<'a> {
    /// The new recovery secret, shown this once. The next line of stdin is the secret again.
    Secret {
        /// The secret, in hex.
        recovery_secret: &'a str,
    },
    /// The backup is stored.
    Stored {
        /// The server's id for the account, which the library is bound to.
        user_id: uuid::Uuid,
        /// Whether an earlier backup was replaced.
        replaced: bool,
        /// The seconds until the backup takes effect, when it waits.
        effective_in_seconds: Option<u64>,
    },
}

/// Whether the next line of stdin is `secret`: the type-back gate for a script.
fn typed_back(secret: &capsule_sdk::recovery::MintedSecret) -> bool {
    match ask::answer() {
        Ok(typed) => typed_back_matches(secret, &typed),
        Err(error) => {
            tracing::warn!(%error, "escrow: the secret could not be read back");
            false
        }
    }
}

/// Where `capsule auth escrow --replace` reads the current recovery secret, if it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CurrentSecret {
    NotGiven,
    Prompt,
    Stdin,
}

impl CurrentSecret {
    fn of(prompt: bool, stdin: bool) -> Self {
        match (prompt, stdin) {
            (_, true) => Self::Stdin,
            (true, false) => Self::Prompt,
            (false, false) => Self::NotGiven,
        }
    }
}

/// What `capsule auth escrow --replace` prints when the new backup waits.
fn escrow_waits(seconds: u64) -> String {
    format!(
        "The new recovery secret takes effect in {}. Until then the current one keeps working, \
         and 'capsule auth recovery --cancel' with it stops the change. Keep both. If you still \
         have the current one, run this again with --current-secret to change it at once.",
        remote::approximate_wait(seconds)
    )
}

/// `capsule auth recovery`: how the account's recovery backup stands, or, with `cancel` (whether
/// its secret comes from stdin), stop a change that waits.
async fn auth_recovery(
    library: Option<&Path>,
    passphrase_stdin: bool,
    cancel: Option<bool>,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let mut workspace = library
        .map(|library| open_workspace(library, passphrase_stdin))
        .transpose()?;
    let outcome = match (cancel, workspace.as_mut()) {
        (Some(stdin), Some(workspace)) => {
            let current = zeroize::Zeroizing::new(read_password(
                stdin.then_some("--recovery-secret-stdin"),
                "Current recovery secret".to_owned(),
            )?);
            remote::auth_recovery_cancel(&remote, &store, workspace, &current, DeviceTier::Normal)
                .await
        }
        (_, library) => remote::auth_recovery(&remote, &store, library).await,
    };
    let report = outcome.map_err(|error| match error {
        remote::RemoteError::NotAuthenticated => not_authenticated(),
        remote::RemoteError::NoRecoveryChange => {
            eyre!("No change to the recovery backup is waiting; there is nothing to stop.")
        }
        other => failed(&other, describe_remote_error(&other)),
    })?;
    if json {
        return print_json(&report);
    }
    if cancel.is_some() {
        println!(
            "{}",
            "The change is stopped. Your current recovery secret still works.".green()
        );
    }
    match &report.backup {
        Some(backup) => {
            println!(
                "Recovery is set up: backup {} was stored at {}.",
                backup.generation, backup.stored_at
            );
            if let Some(checks) = &report.checks {
                println!("{}", recovery_kit::kit_line(checks.kit));
            }
        }
        None => println!(
            "{}",
            "Recovery is not set up. Run 'capsule auth escrow' to set it up.".yellow()
        ),
    }
    for warning in report.warnings() {
        println!("{}", warning.yellow());
    }
    Ok(())
}

/// `capsule auth rotate-keys`: replace the account's identity key and master key
/// ([`remote::new_keys`]). `stdin` says whether the library passphrase and the recovery secret are
/// read from there.
async fn auth_rotate_keys(
    library: &Path,
    stdin: (bool, bool),
    yes: bool,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let passphrase = ask::library_passphrase(library, stdin.0)?;
    let mut workspace =
        open_workspace_with(library, (&**passphrase).into(), &mut opening::told(library))?;
    warn_unanchored(&workspace);
    let secret = zeroize::Zeroizing::new(read_password(
        stdin.1.then_some("--recovery-secret-stdin"),
        "Recovery secret".to_owned(),
    )?);
    ask::confirm(
        yes,
        "Every other device is removed from the account, and what it has not pushed stays only \
         there. Replace the account's keys?",
    )?;
    let done = remote::new_keys::auth_rotate_keys(
        &remote,
        &store,
        &mut workspace,
        &secret,
        passphrase.as_bytes(),
        DeviceTier::Normal.params(),
    )
    .await
    .map_err(|error| {
        let reason = match &error {
            remote::RemoteError::NotAuthenticated => return not_authenticated(),
            remote::RemoteError::WrongRecoverySecret => {
                "That recovery secret does not open this account's recovery backup.".to_owned()
            }
            remote::RemoteError::NoRecoveryKey => {
                "This account's recovery backup is from an earlier version. Run 'capsule auth \
                 escrow --replace' first."
                    .to_owned()
            }
            other => describe_remote_error(other),
        };
        failed(
            &error,
            format!(
                "Replacing the account's keys stopped: {reason} Run the command again to finish it."
            ),
        )
    })?;
    if json {
        return print_json(&done);
    }
    println!("{}", keys_replaced(&done).green());
    println!("{}", OLD_UPLOAD_LINKS.yellow());
    Ok(())
}

/// The line `capsule auth rotate-keys` ends with.
fn keys_replaced(done: &remote::new_keys::KeysReplaced) -> String {
    format!(
        "The account has new keys. Devices removed: {}. Album keys sealed again: {}. Your recovery \
         secret still works.",
        done.devices_removed, done.albums_resealed
    )
}

/// What replacing the account's keys cannot do for upload links.
const OLD_UPLOAD_LINKS: &str = "Upload links made before this still use the old keys. Revoke them \
                                and make new ones.";

/// The warning `capsule auth escrow --replace` prints once it has replaced an earlier backup.
const ESCROW_REPLACED: &str = "This replaced the account's earlier recovery backup: the previous \
                               recovery secret no longer works. Re-export or destroy any backup \
                               made under it.";

/// The generic `capsule auth escrow` failure line, carrying `reason`.
fn escrow_failed(reason: &str) -> String {
    format!("Recovery setup failed: {reason}")
}

/// What to do when the account cannot take a library that already holds photos.
const ESCROW_NEEDS_A_NEW_ACCOUNT: &str = "Run 'capsule auth register' for this library with another \
                                          email address, then run this again.";

/// What to do when the server knows the library's id from another account.
const ESCROW_ID_USED: &str = "If you used this library with another account on this server, sign in to \
                              that one with 'capsule auth login' and run this again. Otherwise make a \
                              new library with 'capsule library init' and import your photos into it.";

/// What to do when the account belongs to another library.
const ESCROW_OTHER_LIBRARY: &str = "If another library set the account up, use that library, or run \
                                    'capsule auth register' for this library with another email \
                                    address.";

/// The line `capsule auth escrow` prints for a refusal: the three it names itself (an escrow
/// already stored, one the server lost, the type-back gate), and the generic failure line wrapping
/// any other reason, with what to do about an account and a library that do not fit together.
fn describe_escrow_error(error: &remote::RemoteError) -> String {
    use capsule_i18n::error_codes as codes;

    let remedy = match error.error_code() {
        Some(codes::AUTH_ACCOUNT_IN_USE) => Some(ESCROW_NEEDS_A_NEW_ACCOUNT),
        Some(codes::AUTH_ACCOUNT_ID_USED) => Some(ESCROW_ID_USED),
        Some(codes::DIRECTORY_IDENTITY_MISMATCH | codes::DIRECTORY_UNTRUSTED_SIGNATURE) => {
            Some(ESCROW_OTHER_LIBRARY)
        }
        _ => None,
    };
    if let Some(remedy) = remedy {
        return escrow_failed(&format!("{} {remedy}", describe_remote_error(error)));
    }
    match error {
        remote::RemoteError::EscrowAlreadyStored => {
            "This account already has recovery set up. Run the command again with --replace to \
             store a new recovery secret; the old one stops working seven days later, or at once \
             with --current-secret."
                .to_owned()
        }
        remote::RemoteError::RecoveryBackupLost => {
            "The server lost this account's recovery backup, so it takes only that backup back and \
             no new secret. Run 'capsule auth recovery --restore' on each device you have: one that \
             kept a copy stores it again."
                .to_owned()
        }
        remote::RemoteError::RecoverySecretNotConfirmed => {
            "That does not match the recovery secret shown above. Nothing was stored; run the \
             command again for a new secret."
                .to_owned()
        }
        other => escrow_failed(&describe_remote_error(other)),
    }
}

/// The type-back gate's compare: `typed` is the hex the user was shown, surrounding
/// whitespace dropped and either case accepted; anything that is not 64 hex characters of
/// this secret fails.
#[must_use]
pub fn typed_back_matches(secret: &capsule_sdk::recovery::MintedSecret, typed: &str) -> bool {
    hex::decode(typed.trim()).is_ok_and(|bytes| secret.matches(&bytes))
}

/// `capsule auth recover`: open a new library on this machine as the signed-in account, from
/// its escrow, its sealed identity and the recovery secret (#544).
///
/// The recovery secret is read first and the new library passphrase second, which is also
/// the order of the two stdin lines when both `--*-stdin` flags are given.
async fn auth_recover(
    library: &Path,
    kit: Option<&Path>,
    (recovery_secret_stdin, passphrase_stdin): (bool, bool),
    json: bool,
) -> Result<()> {
    let kit = kit.map(recovery_kit::read).transpose()?;

    let secret = read_password(
        recovery_secret_stdin.then_some("--recovery-secret-stdin"),
        "Recovery secret".to_owned(),
    )?;
    let passphrase = ask::new_library_passphrase(passphrase_stdin)?;

    let path = library.display().to_string();
    tell(format!("Recovering your account into {path}…").green());
    let params = DeviceTier::Normal.params();
    if let Some(kit) = kit {
        let passphrase = passphrase.as_bytes();
        return recovery_kit::recover(&kit, library, &secret, passphrase, params, json);
    }
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    match remote::auth_recover(
        &remote,
        &store,
        library,
        &secret,
        passphrase.as_bytes(),
        params,
    )
    .await
    {
        Ok(remote::Recovered {
            workspace,
            account_ended,
        }) if json => print_json(&RecoverReport {
            library,
            user_id: workspace.user_id(),
            device_id: workspace.device_id(),
            album_keys: true,
            key_replacement_unfinished: workspace.key_replacement_unfinished(),
            account_ended,
        }),
        Ok(remote::Recovered {
            workspace,
            account_ended,
        }) => {
            let device = workspace.device_id();
            println!(
                "{}",
                format!(
                    "Recovered. The library at {path} opens as your account on this device \
                     ({device})."
                )
                .green()
            );
            if workspace.key_replacement_unfinished() {
                println!("{}", remote::KEYS_UNFINISHED.yellow());
            }
            println!("{}", after_recovery(&path));
            if account_ended {
                println!("{}", RECOVERED_AFTER_THE_END.yellow());
            }
            Ok(())
        }
        Err(remote::RemoteError::NotAuthenticated) => Err(not_authenticated()),
        Err(error) => {
            let reason = match &error {
                remote::RemoteError::WrongRecoverySecret => {
                    "That recovery secret does not open this account's recovery backup.".to_owned()
                }
                other => describe_remote_error(other),
            };
            Err(failed(&error, format!("Recovery failed: {reason}")))
        }
    }
}

/// What `capsule auth recover` says once the library at `path` has the account's keys.
fn after_recovery(path: &str) -> String {
    format!(
        "It holds no photos yet. Run 'capsule sync --library {path}' to bring them in, or 'capsule \
         restore --library {path} --out DIR' to write only the originals to a folder."
    )
}

/// What `capsule auth recover --json` prints.
#[derive(Debug, serde::Serialize)]
pub(crate) struct RecoverReport<'a> {
    /// The recovered library.
    pub(crate) library: &'a Path,
    /// The account.
    pub(crate) user_id: uuid::Uuid,
    /// This device's new id.
    pub(crate) device_id: uuid::Uuid,
    /// Whether the backup had a place for album keys. The printed part of a kit has none.
    pub(crate) album_keys: bool,
    /// Whether a replacement of the account's keys was cut short and `capsule auth rotate-keys`
    /// has to finish it.
    pub(crate) key_replacement_unfinished: bool,
    /// Whether the account was ended, so this library is only for taking its photos out. A kit is
    /// read without a server, which is what would know.
    pub(crate) account_ended: bool,
}

const RECOVERED_AFTER_THE_END: &str = "This account was ended, so nothing can be added to it from \
                                       here. Run 'capsule sync --library', then 'capsule export', \
                                       and register a new account for the photos.";

/// `capsule auth logout`: revoke the session over the SDK and clear local state.
///
/// With `json`, stdout carries exactly one document, [`LogoutReport`].
async fn auth_logout(json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;

    tell("Logging out from Capsule…".yellow());
    match remote::auth_logout(&remote, &store).await {
        Ok(signed_out) if json => {
            print_json(&LogoutReport { signed_out })?;
            Ok(())
        }
        Ok(true) => {
            println!("{}", "Logged out.".green());
            Ok(())
        }
        Ok(false) => {
            println!("{}", "You are not logged in.".yellow());
            Ok(())
        }
        Err(error) => Err(failed(&error, describe_remote_error(&error))),
    }
}

/// `capsule auth activity`: the signed-in account's recent security events, newest first.
///
/// With `json`, stdout carries exactly one document, [`ActivityReport`].
async fn auth_activity(limit: Option<u32>, json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let events = remote::auth_activity(&remote, &store, limit)
        .await
        .map_err(|error| failed(&error, describe_remote_error(&error)))?;
    if json {
        print_json(&ActivityReport { events })?;
        return Ok(());
    }
    if events.is_empty() {
        println!("{}", "No recent activity.".yellow());
        return Ok(());
    }
    for event in &events {
        match &event.subject {
            Some(subject) => println!("{}  {}  {subject}", event.at, event.kind.bold()),
            None => println!("{}  {}", event.at, event.kind.bold()),
        }
    }
    Ok(())
}

/// The flags of one `capsule sync` run.
#[derive(Debug, Clone, Copy)]
struct SyncRun<'a> {
    /// Persist nothing.
    dry_run: bool,
    /// Discard the saved cursor (`--force`).
    from_start: bool,
    /// The library that verifies the entries, and re-announces after a rebuilt index.
    library: Option<&'a Path>,
    /// Read that library's passphrase from stdin.
    passphrase_stdin: bool,
    /// Print one JSON document on stdout.
    json: bool,
}

/// `capsule sync`: drain the feed over the SDK into the local store.
///
/// Only what verifies against `library` is listed. The rest is kept, and reported here with why.
///
/// When the server answers with a stale cursor, the drain starts over from zero (#697), and
/// what the library holds that the server lost is re-announced (#781): by this run when
/// `library` names the library, and otherwise by the `capsule sync reannounce` it names.
async fn sync(run: SyncRun<'_>) -> Result<()> {
    let SyncRun {
        dry_run,
        from_start,
        library,
        passphrase_stdin,
        json,
    } = run;
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let db = db::init_sqlite()
        .await
        .map_err(|e| eyre!("Failed to open local database: {e}"))?;

    tell(format!("Syncing from {}…", remote.sync_endpoint).green());
    if dry_run {
        tell("Dry run: no changes will be persisted.".yellow());
    }

    let mut workspace = library
        .map(|library| open_workspace(library, passphrase_stdin))
        .transpose()?;

    let outcome = remote::sync(
        &remote,
        &store,
        &db,
        workspace.as_mut(),
        remote::DEFAULT_SYNC_PAGE_SIZE,
        dry_run,
        from_start,
    )
    .await;
    if json {
        // One document on stdout, or a non-zero exit with nothing on it.
        let sync = outcome.map_err(|error| sync_run_error(&error))?;
        let reannounce = match &workspace {
            Some(ws) if sync.resynced || !sync.held.is_empty() => Some(
                remote::reannounce(&remote, &store, ws, dry_run)
                    .await
                    .map_err(|error| {
                        failed(
                            &error,
                            format!("Re-announce failed: {}", describe_remote_error(&error)),
                        )
                    })?,
            ),
            _ => None,
        };
        return finish(json, &SyncReport { sync, reannounce }, |_| ());
    }
    match outcome {
        Ok(summary) => {
            if summary.applied == 0 {
                println!("{}", "Already up to date.".cyan());
            } else {
                println!(
                    "{}",
                    format!(
                        "Sync complete: applied {} change(s) across {} album(s) in {} page(s).",
                        summary.applied, summary.albums, summary.pages
                    )
                    .green()
                );
            }
            for warning in summary
                .recovery
                .iter()
                .flat_map(remote::RecoveryReport::warnings)
            {
                println!("{}", warning.yellow());
            }
            print_unverified(&summary.unverified, library.is_some());
            let applied = print_applied(summary.library.as_deref());
            if !summary.resynced && summary.held.is_empty() {
                return applied;
            }
            if summary.resynced {
                println!(
                    "{}",
                    "The server rebuilt this library's index; resynced from the start.".yellow()
                );
            }
            if !summary.held.is_empty() {
                println!(
                    "{}",
                    format!(
                        "The server's copy of {} asset(s) is behind what this device holds; \
                         what this device holds was kept.",
                        summary.held.len()
                    )
                    .yellow()
                );
                for asset in &summary.held {
                    println!("  {asset}");
                }
            }
            if let Some(ws) = &workspace {
                return reannounce_workspace(ws, dry_run, false).await.and(applied);
            }
            println!(
                "{}",
                "Run `capsule sync reannounce --library PATH` to give it back what this \
                 library holds."
                    .yellow()
            );
            Ok(())
        }
        Err(error) => Err(sync_run_error(&error)),
    }
}

/// Say what a sync brought into the library, and fail when it left out something it should have
/// brought in.
fn print_applied(library: Option<&syncapply::LibrarySync>) -> Result<()> {
    let Some(library) = library else {
        return Ok(());
    };
    let (lines, waiting) = library.lines();
    for line in lines.iter().chain(&waiting) {
        println!("{line}");
    }
    for line in library.failures() {
        eprintln!("{}", line.red());
    }
    library.failed_run_reason().map_or(Ok(()), |reason| {
        Err(eyre::Report::new(Failure::partial(reason)))
    })
}

/// `capsule sync forget`: drop one held entry the feed served and nothing can settle.
async fn sync_forget(asset: &str, entry: Option<&str>, json: bool) -> Result<()> {
    let db = db::init_sqlite()
        .await
        .map_err(|error| eyre!("Failed to open local database: {error}"))?;
    let forgotten = syncstore::forget(&db, asset, entry)
        .await
        .map_err(|error| eyre!("Forget failed: {error}"))?;
    if json {
        print_json(&forgotten)?;
    } else {
        println!(
            "{}",
            format!(
                "{}: dropped the held entry {} ({}). {} more held. What verified stays as it was.",
                forgotten.asset, forgotten.entry, forgotten.reason, forgotten.left
            )
            .yellow()
        );
        if let Some(opened) = forgotten.opened() {
            println!("{}", opened.yellow());
        }
    }
    Ok(())
}

/// Say which assets are not listed and why, and what verifies them when no library was given.
fn print_unverified(unverified: &[syncstore::Unverified], library_given: bool) {
    if !library_given {
        for line in syncstore::unverified_advice(unverified) {
            println!("{}", line.yellow());
        }
        return;
    }
    if unverified.is_empty() {
        return;
    }
    println!(
        "{}",
        format!(
            "{} asset(s) did not verify; `capsule list` does not show them.",
            syncstore::assets(unverified, |_| true)
        )
        .yellow()
    );
    for asset in unverified {
        println!(
            "  {}  {}  {}  {}",
            asset.asset,
            asset.state.as_str(),
            asset.reason,
            asset.detail
        );
    }
    for line in syncstore::server_behind_advice(unverified)
        .into_iter()
        .chain(syncstore::newer_version_advice(unverified))
        .chain(syncstore::overdue_advice(unverified))
    {
        println!("{}", line.yellow());
    }
}

/// A sync that could not run — no session, an unreadable feed — as the error the command exits
/// with.
fn sync_run_error(error: &remote::RemoteError) -> eyre::Report {
    if matches!(error, remote::RemoteError::NotAuthenticated) {
        return not_authenticated();
    }
    failed(
        error,
        format!("Sync failed: {}", describe_remote_error(error)),
    )
}

/// Open a Capsule library as a signed workspace.
///
/// Imports land on the signed lifecycle path (signed sidecar + manifest + provenance +
/// derivatives), never the legacy unsigned sidecar; a first open initializes the account
/// under the given passphrase. The default album is resolved-or-created: album keys
/// are durable now, so a second run MUST resolve the album the first run minted rather than
/// replacing it — minting a fresh one per run is exactly what left a reopened library unable to
/// decrypt or extend its own prior imports (and would make a push unrepeatable).
///
/// When the open found sidecars no provenance chain anchors, the [`unanchored_notice`] goes to
/// stderr, so every verb over such a library says why some assets are missing.
///
/// What opens it is the passphrase, or what this computer remembers ([`unlock::unlock`]).
fn open_workspace(library: &Path, passphrase_stdin: bool) -> Result<Workspace> {
    open_gated(library, passphrase_stdin).map(|(ws, _)| ws)
}

/// [`open_workspace`] for a command that can show hidden photos or the trash, which are behind the
/// returned gate.
fn open_gated(library: &Path, passphrase_stdin: bool) -> Result<(Workspace, unlock::Gate)> {
    let unlock = unlock::unlock(library, passphrase_stdin)?;
    let ws = open_workspace_with(library, unlock.credential(), &mut opening::told(library))?;
    warn_unanchored(&ws);
    unlock::offer_to_replace(&ws, &unlock);
    Ok((ws, unlock::Gate::of(&unlock)))
}

/// Print the [`unanchored_notice`] of `ws` to stderr, when there is one.
fn warn_unanchored(ws: &Workspace) {
    if let Some(notice) = unanchored_notice(ws.unanchored_sidecars().len()) {
        tell(notice.yellow());
    }
    for stranded in ws.stranded_originals() {
        tell(stranded_notice(stranded).yellow());
    }
}

/// What a person reads of an original that a cut `--relocate` left in the library.
fn stranded_notice(stranded: &StrandedOriginal) -> String {
    format!(
        "An import with --relocate was cut while it moved {}. The file is whole at {} and could not \
         be moved back: {}. Nothing was deleted. {}",
        stranded.source.display(),
        stranded.library.display(),
        stranded.why,
        import_report::way_back(stranded)
    )
}

/// How an import with these flags, which exclude each other, takes its files.
fn import_mode(moves: bool, relocates: bool) -> ImportMode {
    match (relocates, moves) {
        (true, _) => ImportMode::Relocate,
        (false, true) => ImportMode::Move,
        (false, false) => ImportMode::Copy,
    }
}

/// When an import with this flag makes the previews.
fn when_previews(no_previews: bool) -> Previews {
    if no_previews {
        Previews::Later
    } else {
        Previews::Now
    }
}

/// Run `capsule export`.
async fn export_command(command: ExportCommands) -> Result<()> {
    match command {
        ExportCommands::Run {
            library,
            what,
            dry_run,
            run,
        } => {
            let (ws, gate) = open_gated(&library.library, library.passphrase_stdin)?;
            if what.include_hidden {
                gate.open(&ws)?;
            }
            let finder = dataset_store()?.geocoder()?;
            let languages = Languages::new::<&str>([])?;
            let places = Places {
                finder: &finder,
                languages: &languages,
            };
            let mut options = what.options();
            let mut plan = ws.plan_export(options.clone(), what.out.clone(), places)?;
            if what.container.is_none() && plan.entries().count() == 1 {
                options.container = capsule_library::export::Container::Folder;
                plan = ws.plan_export(options, what.out.clone(), places)?;
            }
            let existing = what.out.ancestors().find(|path| path.is_dir());
            let free = existing.and_then(|path| available_bytes(path).ok());
            let warnings = export::warnings(&plan, free);
            for warning in &warnings {
                tell(warning.yellow());
            }
            if dry_run {
                let dry = export::DryRun::new(&plan, &warnings);
                return finish(library.json, &dry, |dry| say_block(dry.render()));
            }
            run_export(&ws, &plan, &library, run).await
        }
        ExportCommands::Resume { job, library, run } => {
            let (ws, gate) = open_gated(&library.library, library.passphrase_stdin)?;
            let plan = ws.export_plan(&job)?;
            if plan.options.include_hidden {
                gate.open(&ws)?;
            }
            let existing = plan.destination.ancestors().find(|path| path.is_dir());
            let free = existing.and_then(|path| available_bytes(path).ok());
            for warning in export::warnings(&plan, free) {
                tell(warning.yellow());
            }
            run_export(&ws, &plan, &library, run).await
        }
        ExportCommands::List { library } => {
            let jobs = open_workspace(&library.library, library.passphrase_stdin)?.export_jobs()?;
            if library.json {
                let document = serde_json::json!({ "jobs": jobs });
                print_json(&Done(document))?;
            } else {
                say_block(export::render_jobs(&jobs));
            }
            Ok(())
        }
        ExportCommands::Cancel { job, library } => {
            open_workspace(&library.library, library.passphrase_stdin)?.cancel_export(&job)?;
            if library.json {
                print_json(&Done(serde_json::json!({ "cancelled": job })))?;
            } else {
                say("Cancelled. The files it finished are where it wrote them.");
            }
            Ok(())
        }
    }
}

/// Execute `plan`, fetching what is not on this device, and print the report. Ctrl-C stops it
/// where it can be resumed.
async fn run_export(
    ws: &Workspace,
    plan: &capsule_library::export::Plan,
    library: &ExportLibraryArgs,
    run: ExportRunArgs,
) -> Result<()> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    report_path(run.path)?;
    let (remote, bytes) = plan.remote();
    let missing: Vec<uuid::Uuid> = remote
        .into_iter()
        .filter(|id| !ws.has_original(id))
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    let (asked, json) = (stop.clone(), library.json);
    let cut_off = export::cut_off(&plan.id, &library.library);
    let listening = tokio::spawn(async move {
        export::interrupted_twice(&asked, tokio::signal::ctrl_c).await;
        failure::exit(json, &cut_off);
    });
    let reporter = export::Reporter::new(run.progress == ProgressArg::Json);
    let mut hear = |event: capsule_library::export::Event<'_>| {
        reporter.hear(&event, stop.load(Ordering::Relaxed))
    };
    let outcome = if missing.is_empty() || run.no_fetch {
        tokio::task::block_in_place(|| {
            ws.export(plan, &mut capsule_library::export::OriginalsHere, &mut hear)
        })
    } else {
        let batch = Batch {
            key: "export".to_owned(),
            class: RequestClass::Original,
            count: missing.len() as u64,
            estimated_bytes: bytes,
        };
        let permit = approve_spending(batch, run.spend_data, library.json)
            .await
            .map_err(|reason| after("Export failed: ", &reason))?;
        let options = restore_options(restore::RestoreScope::Library, ws.fetch_dir());
        let config = remote::RemoteConfig::from_env();
        let store = session_store()?;
        let exported = permit
            .run(remote::export(
                &config, &store, ws, plan, &missing, options, &mut hear,
            ))
            .await;
        exported.map_err(|error| {
            let why = match &error {
                remote::RemoteError::NotAuthenticated => NOT_AUTHENTICATED.to_owned(),
                error => describe_remote_error(error),
            };
            failed(
                &error,
                format!(
                    "Export failed: {} originals are not on this device: {why}. --no-fetch \
                     exports the rest",
                    missing.len()
                ),
            )
        })?
    };
    listening.abort();
    drop(reporter);
    let report = outcome.map_err(|error| {
        if ws.export_plan(&plan.id).is_ok() {
            let hint = export::resume_hint(&plan.id, &library.library);
            failed(&error, format!("Export failed: {error}; {hint}"))
        } else {
            failed(&error, format!("Export failed: {error}"))
        }
    })?;
    let ran = export::Ran {
        report: &report,
        library: &library.library,
    };
    finish(library.json, &ran, |ran| {
        say_block(export::render(ran.report));
    })
}

/// Run `capsule search`. The query is never logged.
fn search_command(command: SearchCommands) -> Result<()> {
    let print = |json: bool, document: serde_json::Value, lines: String| -> Result<()> {
        finish(json, &Done(document), |_| print!("{lines}"))
    };
    let open = |args: &SearchArgs| -> Result<_> {
        let (ws, gate) = open_gated(&args.library, args.passphrase_stdin)?;
        let scope = match args.view {
            Some(view) => search::gated(view.into(), &gate.open(&ws)?)?,
            None => SearchScope::Library,
        };
        Ok((ws, scope))
    };
    match command {
        SearchCommands::Query {
            query,
            limit,
            languages,
            args,
        } => {
            let languages = Languages::new(languages)?;
            let (ws, scope) = open(&args)?;
            let finder = dataset_store()?.geocoder()?;
            let places = Places {
                finder: &finder,
                languages: &languages,
            };
            let results = ws.search(&query, scope, places)?;
            let report = search::report(&ws, &results, limit);
            print(
                args.json,
                serde_json::to_value(&report)?,
                search::render(&report),
            )
        }
        SearchCommands::Suggest { text, limit, args } => {
            let (ws, scope) = open(&args)?;
            let found = ws.suggest(&text, &[], scope, limit)?;
            print(
                args.json,
                serde_json::to_value(&found)?,
                search::render_suggestions(&found),
            )
        }
        SearchCommands::Explain {
            query,
            languages,
            args,
        } => {
            let languages = Languages::new(languages)?;
            let (ws, scope) = open(&args)?;
            let finder = dataset_store()?.geocoder()?;
            let places = Places {
                finder: &finder,
                languages: &languages,
            };
            let (query, compiled) = ws.explain_search(&query, scope, places)?;
            let report = search::explain(query, compiled);
            print(
                args.json,
                serde_json::to_value(&report)?,
                search::render_explain(&report)?,
            )
        }
        SearchCommands::Recent {
            library,
            passphrase_stdin,
            json,
        } => {
            let recent = open_workspace(&library, passphrase_stdin)?.recent_searches()?;
            let lines = recent.iter().flat_map(|query| [query, "\n"]).collect();
            print(json, serde_json::json!({ "recent": recent }), lines)
        }
        SearchCommands::Clear {
            library,
            passphrase_stdin,
            json,
        } => {
            let cleared = open_workspace(&library, passphrase_stdin)?.clear_recent_searches()?;
            let lines = format!("Forgot {cleared} recent searches.\n");
            print(json, serde_json::json!({ "cleared": cleared }), lines)
        }
    }
}

/// Open the library `args` names, build an edit against it with `build` (which resolves the
/// asset selector), write it, and print what it did: one JSON document with `--json`, else one
/// line.
fn edit_library(
    args: &EditLibraryArgs,
    build: impl FnOnce(&Workspace) -> std::result::Result<edit::Edit, edit::EditError>,
) -> Result<()> {
    let mut ws = open_workspace(&args.library, args.passphrase_stdin)?;
    let report = build(&ws).and_then(|edit| edit::apply(&mut ws, &edit));
    match report {
        Ok(report) if args.json => print_json(&report)?,
        Ok(report) => println!("{}", edit::summary(&report).green()),
        Err(error) => {
            return Err(failed(
                &error,
                format!("Edit failed: {}", edit::describe_error(&error)),
            ));
        }
    }
    Ok(())
}

/// `capsule metadata time shift`, `zone` and `undo`.
fn metadata_time_command(command: MetadataTimeCommands) -> Result<()> {
    let batch = |run: TimeBatchArgs, correction: &TimeCorrection| {
        let mut ws = open_workspace(&run.library.library, run.library.passphrase_stdin)?;
        let selection = if run.asset.is_empty() {
            metadata_time::Selection::Matching {
                album: run.album,
                from: run.from,
                to: run.to,
            }
        } else {
            metadata_time::Selection::Assets(run.asset)
        };
        let report = metadata_time::correct(&mut ws, &selection, correction, run.dry_run);
        Ok::<_, eyre::Report>((report, run.library.json))
    };
    let (report, json) = match command {
        MetadataTimeCommands::Shift { by, run } => batch(run, &TimeCorrection::Shift(by))?,
        MetadataTimeCommands::Zone { zone, run } => batch(run, &TimeCorrection::Zone(zone))?,
        MetadataTimeCommands::Undo {
            batch,
            dry_run,
            library,
        } => {
            let mut ws = open_workspace(&library.library, library.passphrase_stdin)?;
            (metadata_time::undo(&mut ws, batch, dry_run), library.json)
        }
    };
    let report = report.map_err(|error| failed(&error, format!("Nothing was changed: {error}")))?;
    if json {
        print_json(&report)?;
    } else {
        print!("{}", metadata_time::render(&report));
    }
    Ok(())
}

/// The client-local camera pairing state, under the CLI's config directory.
fn camera_pairing_store() -> Result<camera_pairing::PairingStore> {
    let dir = get_config_dir().ok_or_else(|| eyre!("Failed to resolve config directory"))?;
    Ok(camera_pairing::PairingStore::new(
        dir.join(camera_pairing::PAIRING_FILE),
    ))
}

/// `capsule camera discover`, `capsule camera import` and `capsule camera identity`.
fn camera_command(command: CameraCommands) -> Result<()> {
    let store = camera_pairing_store()?;
    let default_name =
        || camera_pairing::default_name(sysinfo::System::host_name().ok().as_deref());
    match command {
        CameraCommands::Discover { timeout, json } => {
            let window = std::time::Duration::from_secs(timeout);
            if !json {
                println!(
                    "{}",
                    format!("Looking for cameras on the network for {timeout} s…").cyan()
                );
            }
            let report = camera_discovery::discover(window)?;
            if json {
                print_json(&report)?;
            } else {
                for line in camera_discovery::summary_lines(&report) {
                    println!("{}", line.green());
                }
            }
        }
        CameraCommands::Identity { name, json } => {
            let (pairing, created) = match name {
                Some(name) => store.rename(&name)?,
                None => store.load_or_create(default_name)?,
            };
            if json {
                let document = serde_json::json!({
                    "guid": pairing.guid,
                    "name": pairing.name,
                    "created": created,
                });
                print_json(&Done(document))?;
            } else {
                println!("Camera identity: {} ({})", pairing.name, pairing.guid);
                if created {
                    println!(
                        "{}",
                        "Created now; a camera that pairs with it will recognise this client \
                         from here on."
                            .cyan()
                    );
                }
            }
        }
        CameraCommands::Import {
            address,
            library,
            passphrase_stdin,
            json,
        } => {
            let human = !json;
            let given = address
                .as_deref()
                .map(camera_import::parse_address)
                .transpose()?;
            let mut ws = open_workspace(&library, passphrase_stdin)?;
            let (address, discovered) = if let Some(address) = given {
                (address, None)
            } else {
                let window = std::time::Duration::from_secs(camera_discovery::DEFAULT_WINDOW_SECS);
                if human {
                    println!(
                        "{}",
                        format!(
                            "No --address given; looking for a camera on the network for \
                             {} s…",
                            window.as_secs()
                        )
                        .cyan()
                    );
                }
                let report = camera_discovery::discover(window)?;
                let camera = camera_discovery::choose(report.cameras, window)?;
                if human {
                    println!(
                        "{}",
                        format!("Found {} at {}.", camera.name, camera.socket_addr()).cyan()
                    );
                }
                (camera.socket_addr(), Some(camera))
            };
            let (pairing, created) = store.load_or_create(default_name)?;
            if human {
                if created {
                    println!(
                        "{}",
                        format!(
                            "Created this client's camera identity, {} ({}).",
                            pairing.name, pairing.guid
                        )
                        .cyan()
                    );
                }
                println!(
                    "{}",
                    format!("Connecting to the camera at {address} as {}…", pairing.name).green()
                );
            }
            let report = camera_import::run(&mut ws, address, discovered, &pairing, |camera| {
                if human {
                    println!(
                        "{}",
                        format!(
                            "Connected to {} {}. Receiving every object…",
                            camera.manufacturer, camera.model
                        )
                        .cyan()
                    );
                }
            })?;
            finish(json, &report, |report| {
                for outcome in &report.import.outcomes {
                    if outcome.status != import_report::FileImportStatus::Imported {
                        let line = format!(
                            "  {} ({:?}{})",
                            outcome.path,
                            outcome.status,
                            outcome
                                .error
                                .as_deref()
                                .map_or_default(|e| format!(": {e}"))
                        );
                        println!("{}", line.yellow());
                    }
                }
                for line in camera_import::summary_lines(report) {
                    println!("{}", line.green());
                }
            })?;
        }
    }
    Ok(())
}

/// How the CLI opens a library.
fn opener() -> Opener<'static> {
    Opener {
        client_id: CLIENT_ID,
        client_version: env!("CARGO_PKG_VERSION"),
        sync_store: get_sqlite_db_path(),
    }
}

/// Why a library did not open, with what to do where the user can do something.
fn describe_open_error(error: &LifecycleError) -> String {
    match error {
        LifecycleError::AccountFileMissing(path) => format!(
            "the file that holds this library's keys is missing. Nothing was changed. Put {} back \
             from a backup of the library, then try again.",
            path.display()
        ),
        LifecycleError::AlbumKeysMissing(path) => format!(
            "the file that holds the keys of this library's albums is missing. Nothing was changed. \
             Put {} back from a backup of the library, then try again. The photos are still in the \
             library's media folder.",
            path.display()
        ),
        LifecycleError::Library(cause) => library::describe_error(cause),
        other => other.to_string(),
    }
}

/// [`open_workspace`] with what opens it already in hand and without the unanchored-sidecar
/// notice: the TUI's forms collect the passphrase themselves.
fn open_workspace_with(
    library: &Path,
    credential: Credential<'_>,
    watch: &mut dyn FnMut(OpenProgress),
) -> Result<Workspace> {
    let opened = opener().open_watched(library, credential, watch);
    opened.map_err(|e| match &e {
        OpenError::Library(cause) => {
            let why = describe_open_error(cause);
            failed(cause, format!("Failed to open signed workspace: {why}"))
        }
        OpenError::DefaultAlbum(cause) => failed(
            cause,
            format!("Failed to resolve the default album: {cause}"),
        ),
    })
}

/// [`open_workspace_with`] for the TUI, whose forms ask for the passphrase once: a library that has
/// none yet is refused, because a typing mistake would become its passphrase.
fn open_used_workspace(library: &Path, passphrase: &str) -> Result<Workspace> {
    if ask::sets_the_passphrase(library) {
        return Err(usage(format!(
            "This library has no passphrase yet. Run `capsule library list --library {}` in a \
             terminal to choose one.",
            library.display()
        )));
    }
    // Nothing may be printed over its screen.
    open_workspace_with(library, passphrase.into(), &mut |_| ())
}

/// Open the library without adding anything to it, and with the assets the sync knows a newer
/// version wrote kept from being taken for damage.
fn open_as_it_is(library: &Path, credential: Credential<'_>) -> Result<Workspace, LifecycleError> {
    opener().open_as_it_is(library, credential, &mut opening::told(library))
}

/// How a restore of `scope` into `out` runs, on the connection class the desktop source reports
/// now. A restore is a foreground request for the originals, so the class sizes its range
/// windows but never defers it.
fn restore_options(scope: restore::RestoreScope, out: PathBuf) -> restore::RestoreOptions {
    restore::RestoreOptions {
        scope,
        out,
        connection: cache::transfer_plan(Admission::process().path()).class,
        range_window: restore::RESTORE_RANGE_WINDOW,
    }
}

/// Report the path `flags` describe, over the desktop default, as the one path this process
/// transfers on. A desktop has no portable signal for what a connection costs, so without flags
/// the path is unmetered.
fn report_path(flags: PathArgs) -> Result<&'static Arc<Admission>> {
    let sample = cache::path_sample(capsule_sdk::net::ConnectionClass::Unmetered, flags.flags());
    network::report_path(&cache_settings()?, sample)
        .map_err(|e| eyre!("Failed to read the network rules: {e}"))
}

/// The push configuration behind the CLI's push flags, planned from the path they report and
/// the user's rules ([`Admission::plan`]). A
/// `--staged` run opens the tier sessions in ladder order gated by the plan; the default `Full`
/// policy opens them all eagerly unless the plan holds bulk transfers back, which stages the
/// push ([`cache::push_options`]).
fn push_options(
    dry_run: bool,
    force: bool,
    staged: bool,
    path: PathArgs,
) -> Result<remote::PushOptions> {
    let plan = report_path(path)?.plan();
    Ok(cache::push_options(&plan, dry_run, force, staged))
}

/// `capsule network`: show the rules, or change one and show them.
fn network_command(command: NetworkCommands) -> Result<()> {
    let store = cache_settings()?;
    let read = |e| eyre!("Failed to read the network rules: {e}");
    let mut policy = network::load_policy(&store).map_err(read)?;
    let json = match command {
        NetworkCommands::Policy { json } => json,
        NetworkCommands::Set {
            class,
            cost,
            rule,
            json,
        } => {
            policy.set(cost.into(), class.into(), rule.into());
            network::save_policy(&store, &policy)
                .map_err(|e| eyre!("Failed to write the network rules: {e}"))?;
            json
        }
    };
    let report = network::PolicyReport::of(&policy);
    if json {
        print_json(&report)?;
    } else {
        print!("{}", report.render());
    }
    Ok(())
}

/// Ask for `batch` on this process's path, from the terminal unless `spend_data` already said
/// yes. `Always` is kept for the next run.
async fn approve_spending(batch: Batch, spend_data: bool, json: bool) -> Result<Permit> {
    use std::io::IsTerminal as _;

    let admission = Admission::process();
    let ask = !json && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let permit = network::approve(admission, batch, |asked| {
        if spend_data {
            return Answer::Once;
        }
        if !ask {
            return Answer::NotNow;
        }
        let chosen = dialoguer::Select::new()
            .with_prompt(network::question(asked))
            .items(["Not now", "This time", "Always on this kind of connection"])
            .default(0)
            .interact_opt();
        match chosen {
            Ok(Some(1)) => Answer::Once,
            Ok(Some(2)) => Answer::Always,
            _ => Answer::NotNow,
        }
    })
    .await
    .map_err(|refusal| match refusal {
        NotAdmitted::Held(HeldReason::NeedsApproval) => usage(format!(
            "{refusal}: pass --spend-data, or allow it with 'capsule network set'"
        )),
        refusal => eyre!("{refusal}"),
    })?;
    network::save_policy(&cache_settings()?, &admission.policy())
        .map_err(|e| eyre!("Failed to write the network rules: {e}"))?;
    Ok(permit)
}

/// The CLI settings store, erroring if the config directory cannot be determined.
fn cache_settings() -> Result<cache::CacheSettingsStore> {
    let dir = get_config_dir().ok_or_else(|| eyre!("Failed to resolve config directory"))?;
    Ok(cache::CacheSettingsStore::new(
        dir.join(cache::SETTINGS_FILE_NAME),
    ))
}

/// The base cache budget from the user's setting, or the default.
fn base_cache_budget() -> Result<cache::BaseBudget> {
    cache_settings()?
        .base_budget()
        .map_err(|e| eyre!("Failed to read the cache budget setting: {e}"))
}

/// A byte count for a human: `2 GiB`.
fn human_bytes(bytes: u64) -> String {
    capsule_library::library::readable(bytes)
}

/// The plan lines `capsule cache budget` and `capsule cache sweep` print.
fn print_cache_plan(plan: &cache::PlanReport) {
    let source = match plan.base_budget_source {
        cache::BudgetSource::Default => "default",
        cache::BudgetSource::Setting => "set",
    };
    println!("  Connection class:  {}", plan.connection_class);
    println!(
        "  Base budget:       {} ({source})",
        human_bytes(plan.base_budget_bytes)
    );
    println!("  Cache budget:      {}", human_bytes(plan.budget_bytes));
    println!(
        "  Bulk transfers:    {}",
        if plan.defer_bulk {
            "deferred until an unmetered link"
        } else {
            "allowed"
        }
    );
}

/// `capsule cache sweep`: evict down to the budget the current class allows.
fn cache_sweep_library(library: &Path, json: bool) -> Result<()> {
    let base = base_cache_budget()?;
    let lib = open_library_or_err(library)?;
    let report = cache::sweep(Arc::clone(Admission::process().path()), base, |budget| {
        capsule_library::library::cache_sweep(&lib.db, &lib.root, budget)
    })
    .map_err(|e| eyre!("Cache sweep failed: {e}"))?;
    lib.close()
        .map_err(|e| eyre!("Failed to close library: {e}"))?;
    if json {
        return print_json(&report);
    }
    println!("{}", "Cache sweep:".green());
    print_cache_plan(&report.plan);
    let reclaimed = u64::try_from(report.bytes_reclaimed).unwrap_or_default();
    println!(
        "{}",
        format!(
            "Evicted {} cached representation(s), reclaiming {}.",
            report.evicted_count,
            human_bytes(reclaimed)
        )
        .cyan()
    );
    Ok(())
}

/// `capsule cache budget`: show the current plan, after storing or clearing the base budget.
fn cache_budget(set: Option<u64>, reset: bool, json: bool) -> Result<()> {
    if set.is_some() || reset {
        cache_settings()?
            .set_base_budget(set)
            .map_err(|e| eyre!("Failed to write the cache budget setting: {e}"))?;
    }
    let plan = cache::current_plan(
        Arc::clone(Admission::process().path()),
        base_cache_budget()?,
    );
    if json {
        return print_json(&plan);
    }
    println!("{}", "Cache budget:".green());
    print_cache_plan(&plan);
    Ok(())
}

/// `capsule sync reannounce`: re-announce what `workspace` holds and the server's feed does not
/// list, and report each answer; `json` prints the run as one document on stdout.
///
/// An asset the server refused, or cannot take back before its blobs are uploaded again, is one the
/// run did not give back: the run ends as a partial one.
async fn reannounce_workspace(workspace: &Workspace, dry_run: bool, json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let run_error = |error: &remote::RemoteError| {
        if matches!(error, remote::RemoteError::NotAuthenticated) {
            return not_authenticated();
        }
        failed(
            error,
            format!("Re-announce failed: {}", describe_remote_error(error)),
        )
    };

    if !json {
        println!(
            "{}",
            format!(
                "Re-announcing this library's manifests to {}…",
                remote.sync_endpoint
            )
            .green()
        );
    }
    let summary = remote::reannounce(&remote, &store, workspace, dry_run)
        .await
        .map_err(|error| run_error(&error))?;
    finish(json, &summary, show_reannounce)
}

/// What a finished re-announce did.
fn show_reannounce(summary: &reannounce::ReannounceSummary) {
    if summary.dry_run {
        println!(
            "{}",
            format!(
                "Dry run: would re-announce {} of {} asset(s).",
                summary.reannounced, summary.held
            )
            .cyan()
        );
        return;
    }
    if summary.reannounced == 0 {
        println!(
            "{}",
            "The server lists everything this library holds.".cyan()
        );
        return;
    }
    println!(
        "{}",
        format!(
            "Re-announced {} asset(s): {} restored, {} already on the server, {} missing blobs, \
             {} refused.",
            summary.reannounced,
            summary.restored,
            summary.already_indexed,
            summary.missing_blobs,
            summary.refused
        )
        .green()
    );
    for line in &summary.assets {
        if let Some(code) = &line.code {
            println!("  {}: {}", line.asset_id, error_message(code).red());
        }
    }
}

/// `capsule push`: upload every managed asset of `workspace` over the SDK.
///
/// Re-runnable by construction: the outstanding work is derived from server truth (a sync-feed
/// pull), so a second run against an unchanged library uploads nothing.
///
/// An asset that fails does not stop the run; every failure is reported once the run is done
/// and the command exits non-zero. With `json`, a run that reaches its assets prints exactly one
/// JSON document on stdout — the [`remote::PushSummary`], each asset's outcome included — and
/// nothing else. A run-level failure (no session, no feed, no attestation keys) prints nothing
/// on stdout; its error goes to stderr and the command exits non-zero.
///
/// A non-empty `only` pushes just those assets (`--asset`): the retry of a failed asset, which
/// re-imports nothing.
async fn push_workspace(
    workspace: &mut Workspace,
    options: remote::PushOptions,
    only: Vec<uuid::Uuid>,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let only = (!only.is_empty()).then(|| remote::distinct(only));
    let assets = only
        .as_ref()
        .map_or_else(|| workspace.asset_ids().len(), Vec::len);
    // An asset handed to another device and still inside its deadline is that device's to
    // upload; a re-queued one is pushed from here.
    let delegated = peer::delegated_for_push(workspace.device_id());
    workspace.note_sent(sent::known_for_push(workspace.device_id()).await);
    let run = || remote::PushRun {
        assets: only.clone(),
        delegated: delegated.clone(),
        tell: Some(server_wait::on_stderr),
        ..remote::PushRun::default()
    };

    let summary = if assets == 0 {
        remote::PushSummary {
            dry_run: options.dry_run,
            ..Default::default()
        }
    } else {
        if !json {
            announce_push(assets, &remote.upload_endpoint, &options);
        }
        remote::push_run(&remote, &store, workspace, options, run())
            .await
            .map_err(|error| push_run_error(&error))?
    };
    finish(json, &summary, |summary| {
        if assets == 0 {
            println!("{}", "The library holds no assets to push.".yellow());
        } else {
            show_push(summary);
        }
    })
}

/// What a push is about to do.
fn announce_push(assets: usize, endpoint: &str, options: &remote::PushOptions) {
    println!(
        "{}",
        format!("Pushing {assets} asset(s) to {endpoint}…").green()
    );
    if options.dry_run {
        println!("{}", "Dry run: nothing will be uploaded.".yellow());
    }
    if options.force {
        println!(
            "{}",
            "Force: re-driving every blob, ignoring what the server already holds.".yellow()
        );
    }
}

/// What a finished push did.
fn show_push(summary: &remote::PushSummary) {
    if summary.dry_run {
        println!(
            "{}",
            format!(
                "Dry run: would upload {} blob(s) across {} asset(s) ({} bytes).",
                summary.uploaded_blobs, summary.pushed_assets, summary.bytes
            )
            .cyan()
        );
    } else if summary.is_no_op() && summary.failed_assets == 0 && summary.delegated_assets == 0 {
        println!(
            "{}",
            "Everything in this library is already on the server.".cyan()
        );
    } else {
        println!(
            "{}",
            format!(
                "Push complete: {} blob(s) uploaded, {} already stored, {} already held, \
                 {} deferred ({} bytes sent).",
                summary.uploaded_blobs,
                summary.merged_blobs,
                summary.already_held_blobs,
                summary.deferred_blobs,
                summary.bytes
            )
            .green()
        );
    }
    if !summary.dry_run {
        println!("{}", remote::custody_line(summary).cyan());
    }
    for failed in summary.failures() {
        eprintln!("{}", remote::failure_line(failed).red());
    }
}

/// A push that could not run at all — no session, no feed, no attestation keys — as the error
/// the command exits with.
fn push_run_error(error: &remote::RemoteError) -> eyre::Report {
    if matches!(error, remote::RemoteError::NotAuthenticated) {
        return not_authenticated();
    }
    failed(
        error,
        format!("Push failed: {}", describe_remote_error(error)),
    )
}

/// The Move half of `capsule import --move --push`: delete each of `moved` the server holds,
/// and report every source kept.
///
/// A failure of the whole release (no session, no attestation keys) keeps every source, says
/// so, and fails the command. A source kept because its asset is not confirmed yet is reported,
/// and the run is partial: the person asked for it to go, and a re-run releases it.
async fn release_moved(workspace: &Workspace, moved: &[remote::MovedSource]) -> Result<()> {
    if moved.is_empty() {
        return Ok(());
    }
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    match remote::release_moved_sources(&remote, &store, workspace, moved).await {
        Ok(summary) => finish(false, &summary, |summary| {
            println!("{}", remote::move_release_line(summary).green());
            for outcome in summary.outcomes.iter().filter(|o| !o.released) {
                println!("{}", remote::kept_source_line(outcome).yellow());
            }
        }),
        Err(error) => {
            let line = format!(
                "Kept {} source files: the server's custody could not be checked: {error}",
                moved.len()
            );
            // Printed here as well as returned: a failed push is reported first and would
            // otherwise hide that every source was kept.
            println!("{}", line.yellow());
            Err(failed(
                &error,
                "the --move release did not run; every source was kept",
            ))
        }
    }
}

/// `capsule restore`: restore the originals in `options.scope` and report the run.
///
/// With `json`, the whole run is one JSON document on stdout. Either way every failed asset is
/// reported and the command exits non-zero when any asset was not restored.
async fn restore_workspace(
    workspace: &Workspace,
    options: &restore::RestoreOptions,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    if !json {
        println!(
            "{}",
            format!(
                "Restoring from {} into {}...",
                remote.sync_endpoint,
                options.out.display()
            )
            .green()
        );
    }
    let summary = remote::restore(&remote, &store, workspace, options)
        .await
        .map_err(|error| {
            if matches!(error, remote::RemoteError::NotAuthenticated) {
                return not_authenticated();
            }
            failed(
                &error,
                format!("restore failed: {}", describe_remote_error(&error)),
            )
        })?;
    finish(json, &summary, |summary| {
        println!("{}", restore::summary_line(summary).cyan());
        for failed in summary.failures() {
            eprintln!("{}", restore::failure_line(failed).red());
        }
    })
}

/// Fetch the `wanted` originals into `workspace`, through `.library/fetch/` where a cut-off fetch
/// resumes. The inner error is why the whole run could not reach the server, as people read it.
async fn fetch_originals(
    workspace: &Workspace,
    wanted: &std::collections::BTreeSet<uuid::Uuid>,
) -> Result<std::result::Result<integrity::FetchedOriginals, Failure>> {
    let options = restore_options(restore::RestoreScope::Library, workspace.fetch_dir());
    let remote = remote::RemoteConfig::from_env();
    let fetched =
        remote::fetch_originals(&remote, &session_store()?, workspace, &options, wanted).await;
    Ok(fetched.map_err(|error| match error {
        remote::RemoteError::NotAuthenticated => Failure::of(&not_authenticated()),
        error => Failure::of(&failed(&error, describe_remote_error(&error))),
    }))
}

/// `capsule cache fetch`: bring absent originals back, and fail while one asked for is absent.
/// A run that cannot reach the server prints nothing on stdout; one with nothing to fetch asks
/// it nothing.
async fn cache_fetch(
    workspace: &Workspace,
    assets: &[uuid::Uuid],
    spend_data: bool,
    json: bool,
) -> Result<()> {
    let mut report = cache::FetchReport::plan(workspace, assets);
    let wanted = report.wanted();
    if !wanted.is_empty() {
        let batch = Batch {
            key: "cache fetch".to_owned(),
            class: RequestClass::Original,
            count: wanted.len() as u64,
            estimated_bytes: report.wanted_bytes(workspace),
        };
        let permit = approve_spending(batch, spend_data, json)
            .await
            .map_err(|reason| after("cache fetch failed: ", &reason))?;
        let fetched = permit
            .run(fetch_originals(workspace, &wanted))
            .await?
            .map_err(|failure| after("cache fetch failed: ", &failure.into()))?;
        report.settle(&fetched);
    }
    finish(json, &report, |report| {
        println!(
            "{}",
            format!(
                "Fetched {} original(s) ({} already present, {} failed).",
                report.fetched, report.already_present, report.failed
            )
            .cyan()
        );
        for original in &report.originals {
            if let Some(reason) = &original.reason {
                eprintln!(
                    "{}",
                    format!("asset {} failed: {reason}", original.asset_id).red()
                );
            }
        }
    })
}

/// What a `capsule repair` pass asks for, and the library it is for.
fn open_for_repair(args: &RepairArgs) -> Result<(Workspace, repair::RepairRequest)> {
    // `--limit` bounds what `--apply` writes; alone it would silently do nothing.
    if args.limit.is_some() && !args.apply {
        return Err(usage(
            "--limit only bounds what --apply writes; give --apply as well, or drop \
             --limit.",
        ));
    }
    let request = repair::RepairRequest {
        apply: args.apply,
        limit: args.limit.map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
    };
    let ws = open_workspace(&args.library, args.passphrase_stdin)?;
    Ok((ws, request))
}

fn repair_failed(error: &repair::RepairError) -> eyre::Report {
    failed(
        error,
        format!("Repair failed: {}", repair::describe_error(error)),
    )
}

/// `capsule library check`: check, repair when asked, and fail while damage is left.
async fn check_workspace(
    workspace: &mut Workspace,
    options: integrity::CheckOptions<'_>,
    progress: ProgressArg,
    json: bool,
) -> Result<()> {
    let repair = options.repair;
    let library = workspace.root().to_path_buf();
    // So that the check counts what `library previews` would make. What cannot be read is logged.
    let _ = sent::note(workspace).await;
    // A repair that is cut off is gone on with by the next one, as it is after a crash.
    ImportStopper::default().listen(json);
    let shown = progress::Shown::begin(progress);
    let mut report = integrity::check(workspace, options, shown.progress())
        .map_err(|error| failed(&error, format!("library check failed: {error}")))?;
    drop(shown);
    if repair && !report.originals_wanted().is_empty() {
        match fetch_originals(workspace, &report.originals_wanted()).await? {
            Ok(fetched) => report.settle_originals(&fetched),
            Err(failure) => report.originals_unavailable(&failure.message),
        }
    }
    finish(json, &report, |report| {
        say_block(integrity::render(report, repair, &library));
    })
}

/// `capsule verify`: ask the server about the assets in `options` and report the run.
///
/// With `json`, the whole run is one JSON document on stdout. Either way every asset that is not
/// durably held, or got no answer, is reported, and the command exits non-zero when any did.
/// A run-level failure (no session, no attestation keys) prints nothing on stdout.
async fn verify_workspace(
    workspace: &Workspace,
    options: &verify::VerifyOptions,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    if !json {
        println!(
            "{}",
            format!(
                "Asking {} about {} assets{}...",
                remote.sync_endpoint,
                if options.assets.is_empty() {
                    workspace.asset_ids().len()
                } else {
                    options.assets.len()
                },
                if options.signed { " (signed)" } else { "" }
            )
            .green()
        );
    }
    let summary = remote::verify_storage(&remote, &store, workspace, options)
        .await
        .map_err(|error| {
            if matches!(error, remote::RemoteError::NotAuthenticated) {
                return not_authenticated();
            }
            failed(
                &error,
                format!("verify failed: {}", describe_remote_error(&error)),
            )
        })?;
    finish(json, &summary, |summary| {
        println!("{}", verify::summary_line(summary).cyan());
        for problem in summary.problems() {
            eprintln!("{}", verify::problem_line(problem).red());
        }
    })
}

/// Run one `capsule trash delete|restore` over `workspace` and report it: one JSON document
/// under `--json`, a summary line and one line per failed asset otherwise. A run with any
/// failed asset exits non-zero.
async fn trash_workspace(
    workspace: &mut Workspace,
    request: &remote::TrashRequest,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let summary = remote::trash(&remote, &store, workspace, request)
        .await
        .map_err(|error| {
            failed(
                &error,
                format!("trash failed: {}", describe_remote_error(&error)),
            )
        })?;
    finish(json, &summary, |summary| {
        println!("{}", remote::trash_line(summary).cyan());
        for outcome in summary.failures() {
            eprintln!("{}", remote::trash_failure_line(outcome).red());
        }
        left_behind::show(&summary.left_behind);
    })
}

/// The passphrase of a share or upload link: none without `--protect`, else read from stdin or
/// asked for twice.
fn link_passphrase(protect: bool, stdin: bool) -> Result<Option<String>> {
    Ok(if !protect {
        None
    } else if stdin {
        Some(read_password(
            Some("--link-passphrase-stdin"),
            String::new(),
        )?)
    } else {
        let typed = ask::new_secret(
            "Link passphrase (the recipient types it to open the link)",
            "Repeat the link passphrase",
            "The two link passphrases do not match.",
        )?;
        Some(typed.to_string())
    })
}

/// `capsule drop link create`: issue an upload link with the limits `caps` and print its URL.
async fn drop_link_create(
    ws: &mut Workspace,
    caps: LinkCaps,
    passphrase: Option<&str>,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    tell(format!("Issuing an upload link on {}…", remote.sync_endpoint).green());
    let now = jiff::Timestamp::now();
    let issued = drop_links::create(&remote, &store, ws, caps, passphrase, now)
        .await
        .map_err(|error| {
            failed(
                &error,
                format!(
                    "Upload link not issued: {}",
                    drop_links::describe_error(&error)
                ),
            )
        })?;
    if json {
        print_json(&issued)?;
    } else {
        drop_links::render_issued(&issued);
    }
    Ok(())
}

/// `capsule drop link list`: the account's upload links, oldest first.
async fn drop_link_list(json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let links = drop_links::list(&remote, &store).await.map_err(|error| {
        failed(
            &error,
            format!(
                "Upload links not listed: {}",
                drop_links::describe_error(&error)
            ),
        )
    })?;
    if json {
        print_json_list("links", &links)?;
    } else {
        drop_links::render_list(&links, jiff::Timestamp::now());
    }
    Ok(())
}

/// `capsule drop link revoke`: stop the link `opaque_id` from taking files.
async fn drop_link_revoke(opaque_id: &str, json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let opaque_id = drop_links::revoke(&remote, &store, opaque_id)
        .await
        .map_err(|error| {
            failed(
                &error,
                format!(
                    "Upload link not revoked: {}",
                    drop_links::describe_error(&error)
                ),
            )
        })?;
    if json {
        let report = RevokeReport {
            opaque_id,
            revoked: true,
        };
        print_json(&report)?;
    } else {
        println!(
            "{}",
            format!("Upload link {opaque_id} takes no more files.").green()
        );
    }
    Ok(())
}

/// The flags of one `capsule share create` run.
#[derive(Debug)]
struct ShareCreateRun<'a> {
    /// The library whose keys open the covered assets.
    library: &'a Path,
    /// What the link grants.
    scope: capsule_core::sharing::ShareScope,
    /// `--include-hidden`.
    hidden: capsule_core::sharing::HiddenAssets,
    /// `--expires-at` as typed.
    expires_at: Option<String>,
    /// Read the library passphrase from stdin.
    passphrase_stdin: bool,
    /// Protect the link with a passphrase.
    protect: bool,
    /// Read that link passphrase from stdin.
    link_passphrase_stdin: bool,
    /// Print one JSON document on stdout.
    json: bool,
}

/// `capsule share create`: issue a view-only link over `scope` and print its URL.
///
/// With `json`, stdout carries exactly one document, the [`share::IssuedShare`].
async fn share_create(run: ShareCreateRun<'_>) -> Result<()> {
    let ShareCreateRun {
        library,
        scope,
        hidden,
        expires_at,
        passphrase_stdin,
        protect,
        link_passphrase_stdin,
        json,
    } = run;
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let (mut ws, gate) = open_gated(library, passphrase_stdin)?;
    if ws.shares_hidden(scope, hidden) {
        gate.open(&ws)?;
    }
    let passphrase = link_passphrase(protect, link_passphrase_stdin)?;
    let request = share::CreateRequest {
        scope,
        hidden,
        expires_at,
        passphrase,
    };

    tell(format!("Issuing a share link on {}…", remote.sync_endpoint).green());
    match share::create(&remote, &store, &mut ws, &request, jiff::Timestamp::now()).await {
        Ok(issued) if json => {
            print_json(&issued)?;
            Ok(())
        }
        Ok(issued) => {
            share::render_issued(&issued);
            Ok(())
        }
        Err(error) => Err(failed(
            &error,
            format!("Share link not issued: {}", share::describe_error(&error)),
        )),
    }
}

/// `capsule share open`: save the files the link at `url` shows to the folder `out`.
///
/// With `json`, stdout carries exactly one document, the [`share::OpenedShare`].
async fn share_open(url: &str, out: &Path, passphrase_stdin: bool, json: bool) -> Result<()> {
    let passphrase = || {
        if passphrase_stdin {
            read_password(Some("--link-passphrase-stdin"), String::new())
        } else {
            Password::new()
                .with_prompt("Link passphrase (whoever sent you the link has it)")
                .interact()
                .map_err(|e| eyre!("Failed to read password: {e}"))
        }
    };
    match share::open(url, out, passphrase).await {
        Ok(opened) if json => {
            print_json(&opened)?;
            Ok(())
        }
        Ok(opened) => {
            share::render_opened(&opened, out);
            Ok(())
        }
        Err(error) => Err(failed(
            &error,
            format!("Share link not opened: {}", share::describe_error(&error)),
        )),
    }
}

/// `capsule share hidden`: list the account's links that still show a hidden photo of `library`.
///
/// With `json`, stdout carries exactly one document, the [`share::HiddenInLinks`].
async fn share_hidden(library: &Path, passphrase_stdin: bool, json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let (ws, gate) = open_gated(library, passphrase_stdin)?;
    share_hidden_of(&ws, &gate, &mut unlock::Terminal, &remote, &store, json).await
}

/// [`share_hidden`] of the opened `ws`, once `person` is through `gate`.
async fn share_hidden_of(
    ws: &Workspace,
    gate: &unlock::Gate,
    person: &mut dyn unlock::Person,
    remote: &remote::RemoteConfig,
    store: &session::SessionStore,
    json: bool,
) -> Result<()> {
    gate.open_for(ws, person)?;
    match share::hidden_in_links(remote, store, &ws.hidden_files(None)).await {
        Ok(found) if json => print_json(&found),
        Ok(found) => {
            share::render_hidden(&found);
            Ok(())
        }
        Err(error) => Err(failed(
            &error,
            format!(
                "Share links not checked: {}",
                share::describe_list_error(&error)
            ),
        )),
    }
}

/// `capsule share revoke`: stop the link `opaque_id` from opening.
///
/// With `json`, stdout carries exactly one document, [`RevokeReport`].
async fn share_revoke(opaque_id: &str, json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    match share::revoke(&remote, &store, opaque_id).await {
        Ok(opaque_id) if json => {
            let report = RevokeReport {
                opaque_id,
                revoked: true,
            };
            print_json(&report)?;
            Ok(())
        }
        Ok(id) => {
            println!(
                "{}",
                format!("Share link {id} no longer opens for anyone.").green()
            );
            Ok(())
        }
        Err(error) => Err(failed(
            &error,
            format!("Share link not revoked: {}", share::describe_error(&error)),
        )),
    }
}

/// What `capsule federation list --json` prints.
#[derive(Debug, serde::Serialize)]
struct SubscriptionsReport {
    /// Every subscription, live or lapsed, ordered by peer and then album.
    subscriptions: Vec<federation::SubscriptionEntry>,
}

/// What `capsule federation unsubscribe --json` prints.
#[derive(Debug, serde::Serialize)]
struct UnsubscribeReport {
    /// The album's home server, as given.
    peer: String,
    /// The album, as given.
    album_id: String,
    /// Always true: the album is no longer pulled for this account. A refusal exits non-zero
    /// and prints no document.
    unsubscribed: bool,
}

/// `capsule federation subscribe`: post the capability read from `stdin` for `issuer`'s album.
///
/// With `json`, stdout carries exactly one document, [`federation::Subscribed`].
async fn federation_subscribe(
    issuer: &str,
    stdin: &mut impl std::io::BufRead,
    json: bool,
) -> Result<()> {
    let token = read_stdin_secret(stdin, "the capability token")?;
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let subscribed = federation::subscribe(&remote, &store, issuer, &token)
        .await
        .map_err(|error| {
            failed(
                &error,
                format!(
                    "Subscription not recorded: {}",
                    federation::describe_error(&error)
                ),
            )
        })?;
    if json {
        return print_json(&subscribed);
    }
    let entry = &subscribed.subscription;
    let line = if subscribed.created {
        format!("Subscribed to album {} on {}.", entry.album_id, entry.peer)
    } else {
        format!(
            "Already subscribed to album {} on {}; its access now lasts until {}.",
            entry.album_id,
            entry.peer,
            shown_after(jiff::Timestamp::now(), entry.expires_in)
        )
    };
    println!("{}", line.green());
    Ok(())
}

/// `capsule federation list`: the signed-in account's subscriptions.
///
/// With `json`, stdout carries exactly one document, [`SubscriptionsReport`].
async fn federation_list(json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let subscriptions = federation::list(&remote, &store).await.map_err(|error| {
        failed(
            &error,
            format!(
                "Subscriptions not listed: {}",
                federation::describe_error(&error)
            ),
        )
    })?;
    if json {
        print_json(&SubscriptionsReport { subscriptions })?;
        return Ok(());
    }
    if subscriptions.is_empty() {
        println!(
            "{}",
            "No subscriptions to albums on other servers.".yellow()
        );
        return Ok(());
    }
    for entry in &subscriptions {
        let state = if entry.live {
            format!(
                "live until {}",
                shown_after(jiff::Timestamp::now(), entry.expires_in)
            )
            .green()
        } else {
            "lapsed: post a fresh invite to resume".yellow()
        };
        let failing = match &entry.failing_since {
            Some(since) if entry.degraded => {
                format!("  degraded: every pull has failed since {since}").red()
            }
            Some(since) => format!("  every pull has failed since {since}").yellow(),
            None => "".normal(),
        };
        println!(
            "{}  {}  {state}{failing}",
            entry.peer,
            entry.album_id.bold()
        );
    }
    Ok(())
}

/// `capsule federation unsubscribe`: stop pulling `album_id` from `peer` for this account.
///
/// With `json`, stdout carries exactly one document, [`UnsubscribeReport`].
async fn federation_unsubscribe(peer: &str, album_id: &str, json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    federation::unsubscribe(&remote, &store, peer, album_id)
        .await
        .map_err(|error| {
            failed(
                &error,
                format!("Not unsubscribed: {}", federation::describe_error(&error)),
            )
        })?;
    if json {
        let report = UnsubscribeReport {
            peer: peer.to_owned(),
            album_id: album_id.to_owned(),
            unsubscribed: true,
        };
        return print_json(&report);
    }
    println!(
        "{}",
        format!("Album {album_id} on {peer} is no longer pulled for this account.").green()
    );
    Ok(())
}

/// `capsule federation assets`: every live asset this account's server pulled for one
/// subscription.
///
/// With `json`, stdout carries exactly one document, [`federation::PulledAssets`].
async fn federation_assets(peer: &str, album_id: &str, json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let pulled = federation::assets(&remote, &store, peer, album_id)
        .await
        .map_err(|error| {
            failed(
                &error,
                format!(
                    "Pulled assets not listed: {}",
                    federation::describe_error(&error)
                ),
            )
        })?;
    if json {
        return print_json(&pulled);
    }
    if pulled.assets.is_empty() {
        println!(
            "{}",
            format!(
                "Nothing pulled yet for album {} on {}.",
                pulled.album_id, pulled.peer
            )
            .yellow()
        );
        return Ok(());
    }
    for asset in &pulled.assets {
        println!(
            "{}  {}  {} bytes  by {}",
            asset.asset_id.bold(),
            asset.timestamp,
            asset.size,
            asset.author
        );
    }
    Ok(())
}

/// What `capsule federation metadata --json` prints.
#[derive(Debug, serde::Serialize)]
struct PulledMetadataReport {
    /// The album's home server, as given.
    peer: String,
    /// The album, as given.
    album_id: String,
    /// The asset, as given.
    asset_id: String,
    /// The blob's size in bytes.
    size: usize,
    /// The blob's content hash, hex: the address the asset's record commits to.
    hash: String,
    /// The file the blob was written to.
    out: PathBuf,
}

/// `capsule federation metadata`: write one pulled asset's encrypted metadata blob to `out`.
///
/// With `json`, stdout carries exactly one document, [`PulledMetadataReport`].
async fn federation_metadata(
    peer: &str,
    album_id: &str,
    asset_id: &str,
    out: &Path,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let bytes = federation::metadata(&remote, &store, peer, album_id, asset_id)
        .await
        .map_err(|error| {
            failed(
                &error,
                format!(
                    "Pulled metadata not fetched: {}",
                    federation::describe_error(&error)
                ),
            )
        })?;
    std::fs::write(out, &bytes)
        .map_err(|error| eyre!("Pulled metadata not written to {}: {error}", out.display()))?;
    let hash = capsule_core::crypto::hash::hash_bytes(&bytes).to_hex();
    tracing::info!(%peer, %album_id, %asset_id, %hash, out = %out.display(), "wrote a pulled asset's metadata");
    if json {
        let report = PulledMetadataReport {
            peer: peer.to_owned(),
            album_id: album_id.to_owned(),
            asset_id: asset_id.to_owned(),
            size: bytes.len(),
            hash,
            out: out.to_path_buf(),
        };
        return print_json(&report);
    }
    println!(
        "{}",
        format!(
            "Wrote the {}-byte metadata of asset {asset_id} to {}.",
            bytes.len(),
            out.display()
        )
        .green()
    );
    Ok(())
}

/// A whole-run `capsule peer` failure, as the line the process exits with.
fn peer_run_error(command: &str, error: &peer::PeerError) -> eyre::Report {
    match error {
        peer::PeerError::Remote(remote::RemoteError::NotAuthenticated) => not_authenticated(),
        peer::PeerError::Remote(remote) => failed(
            remote,
            format!("{command} failed: {}", describe_remote_error(remote)),
        ),
        other => failed(other, format!("{command} failed: {other}")),
    }
}

/// The directory floor `workspace`'s device persists in the CLI database, with any floor an
/// earlier build kept in a file under `state` adopted into it. An unreadable store, or one that
/// has lost the floor while `state` survives, refuses the run rather than starting the floor over.
async fn peer_floor(
    workspace: &Workspace,
    state: &peer::PeerState,
    command: &str,
) -> Result<peering_state::DbDirectoryVersions> {
    let db = db::init_sqlite()
        .await
        .map_err(|e| eyre!("Failed to open local database: {e}"))?;
    let versions = peering_state::DbDirectoryVersions::open(db, workspace.device_id())
        .await
        .map_err(|error| eyre!("{command} failed: the directory floor: {error}"))?;
    versions
        .adopt_legacy_file(&state.legacy_floor_path())
        .await
        .map_err(|error| eyre!("{command} failed: the directory floor: {error}"))?;
    versions
        .refuse_lost_floor(state.root())
        .await
        .map_err(|error| eyre!("{command} failed: the directory floor: {error}"))?;
    Ok(versions)
}

/// `capsule peer delegate`: seal each asset for the other device and say where it went.
async fn peer_delegate(
    workspace: &Workspace,
    options: &peer::DelegateOptions,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let state = peer::PeerState::for_device(workspace.device_id())
        .map_err(|error| peer_run_error("Hand-off", &error))?;
    let versions = peer_floor(workspace, &state, "Hand-off").await?;
    let summary = peer::delegate(
        &remote,
        &store,
        workspace,
        &state,
        &versions,
        &peer::SystemBootClock::default(),
        options,
    )
    .await
    .map_err(|error| peer_run_error("Hand-off", &error))?;
    finish(json, &summary, |summary| {
        let delegate = summary.delegate.map_or_else(
            || "the other device".to_owned(),
            |id| format!("device {id}"),
        );
        for handed in &summary.handed_off {
            let via = handed.file.as_deref().map_or_else(
                || "acknowledged over the peering channel".to_owned(),
                str::to_owned,
            );
            println!(
                "{}",
                format!(
                    "{}: handed to {delegate}, awaiting server ({via})",
                    handed.asset_id
                )
                .green()
            );
        }
        for failed in &summary.failed {
            println!(
                "{}",
                format!("{}: not handed off: {}", failed.subject, failed.message).red()
            );
        }
    })
}

/// Bind `capsule peer accept --listen`, and say on stderr where it listens (stdout stays the
/// `--json` document).
async fn peer_listen(
    command: &str,
    address: std::net::SocketAddr,
    timeout: std::time::Duration,
    advertise: bool,
) -> Result<peer::PeerListener> {
    let mut listener = peer::PeerListener::bind(address, timeout)
        .await
        .map_err(|error| peer_run_error(command, &error))?;
    let bound = listener
        .local_addr()
        .map_err(|error| peer_run_error(command, &error))?;
    if advertise {
        listener
            .advertise()
            .map_err(|error| peer_run_error(command, &error))?;
    }
    eprintln!(
        "Listening for a peer on {bound} for up to {}s",
        timeout.as_secs()
    );
    Ok(listener)
}

/// `capsule peer accept`: take the files, then upload what this device holds.
async fn peer_accept(
    workspace: &Workspace,
    options: peer::AcceptOptions,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let state = peer::PeerState::for_device(workspace.device_id())
        .map_err(|error| peer_run_error("Accept", &error))?;
    let versions = peer_floor(workspace, &state, "Accept").await?;
    let summary = peer::accept(&remote, &store, workspace, &state, &versions, options)
        .await
        .map_err(|error| peer_run_error("Accept", &error))?;
    finish(json, &summary, |summary| {
        for accepted in &summary.accepted {
            let line = match (&accepted.ack_file, accepted.peer, accepted.acknowledged) {
                (Some(ack_file), _, _) => format!(
                    "{}: taken; acknowledgement written to {ack_file}",
                    accepted.ack.asset_id
                ),
                (None, Some(peer), Some(false)) => format!(
                    "{}: taken from device {peer} over the peering channel and held for upload; \
                     the device did not take the acknowledgement",
                    accepted.ack.asset_id
                ),
                (None, peer, _) => format!(
                    "{}: taken from device {} over the peering channel; acknowledged",
                    accepted.ack.asset_id,
                    peer.map_or_else(|| "?".to_owned(), |id| id.to_string())
                ),
            };
            println!("{}", line.green());
        }
        for refused in &summary.refused {
            println!(
                "{}",
                format!("{}: refused: {}", refused.subject, refused.message).red()
            );
        }
        for upload in &summary.uploads {
            let line = match upload.outcome {
                "removed" => format!(
                    "{}: the server holds it; this device's copy is deleted",
                    upload.asset_id
                ),
                "kept" => format!(
                    "{}: uploaded what this connection allows; kept until the server holds it ({})",
                    upload.asset_id,
                    upload.kind.unwrap_or_default()
                ),
                "quarantined" => format!(
                    "{}: permanently refused; this device's copy is quarantined and kept, and \
                     is not retried (see `capsule peer status`; `capsule peer discard` deletes \
                     it): {}",
                    upload.hand_off,
                    upload.message.as_deref().unwrap_or_default()
                ),
                _ => format!(
                    "{}: upload failed; kept for the next run: {}",
                    upload.hand_off,
                    upload.message.as_deref().unwrap_or_default()
                ),
            };
            println!("{line}");
        }
    })
}

/// `capsule peer status`: one line per handed-off asset.
async fn peer_status(workspace: &mut Workspace, acks: &[PathBuf], json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let state = peer::PeerState::for_device(workspace.device_id())
        .map_err(|error| peer_run_error("Status", &error))?;
    let versions = peer_floor(workspace, &state, "Status").await?;
    let summary = peer::status(
        &remote,
        &store,
        workspace,
        &state,
        &versions,
        &peer::SystemBootClock::default(),
        acks,
    )
    .await
    .map_err(|error| peer_run_error("Status", &error))?;
    finish(json, &summary, |summary| {
        if summary.delegations.is_empty() {
            println!("{}", "Nothing is handed to another device.".yellow());
        }
        for view in &summary.delegations {
            let held = view.server.as_ref().map_or_else(String::new, |server| {
                format!(
                    " (the server holds {} of {} blobs)",
                    server.members_held, server.members
                )
            });
            println!("{}: {}{held}", view.asset_id, view.status);
        }
        for refused in &summary.refused_acks {
            println!(
                "{}",
                format!(
                    "{}: acknowledgement refused: {}",
                    refused.subject, refused.message
                )
                .red()
            );
        }
        for held in &summary.quarantined {
            println!(
                "{}",
                format!(
                    "{}: quarantined hand-off for asset {} ({}): {}; kept at {}",
                    held.hand_off, held.asset_id, held.kind, held.message, held.file
                )
                .yellow()
            );
        }
        for delete in &summary.deletes {
            let line = match delete.outcome {
                "held" => format!(
                    "{}: delete held until the server holds the asset",
                    delete.asset_id
                )
                .yellow(),
                "sent" => format!(
                    "{}: {} sent",
                    delete.asset_id,
                    delete.action.as_deref().unwrap_or("delete")
                )
                .green(),
                "refused" => format!(
                    "{}: {} refused by the server, not retried; the library keeps it: {}",
                    delete.asset_id,
                    delete.action.as_deref().unwrap_or("delete"),
                    delete.message.as_deref().unwrap_or("no detail")
                )
                .red(),
                "withheld" => format!(
                    "{}: delete and restore withheld for good; the library keeps them: {}",
                    delete.asset_id,
                    delete.message.as_deref().unwrap_or("no detail")
                )
                .yellow(),
                _ => format!(
                    "{}: {} not applied, kept for the next run: {}",
                    delete.asset_id,
                    delete.action.as_deref().unwrap_or("delete"),
                    delete.message.as_deref().unwrap_or("no detail")
                )
                .red(),
            };
            println!("{line}");
        }
    })
}

/// `capsule peer discard`: delete one quarantined hand-off.
fn peer_discard(workspace: &Workspace, hand_off: &str, json: bool) -> Result<()> {
    let state = peer::PeerState::for_device(workspace.device_id())
        .map_err(|error| peer_run_error("Discard", &error))?;
    let discarded =
        peer::discard(&state, hand_off).map_err(|error| peer_run_error("Discard", &error))?;
    if json {
        print_json(&discarded)?;
    } else {
        println!(
            "{}",
            format!(
                "{}: quarantined hand-off for asset {} deleted",
                discarded.hand_off, discarded.asset_id
            )
            .green()
        );
    }
    Ok(())
}

/// `capsule peer forget-delete`: stop retrying one asset's undeliverable released delete.
fn peer_forget_delete(workspace: &Workspace, asset: uuid::Uuid, json: bool) -> Result<()> {
    let state = peer::PeerState::for_device(workspace.device_id())
        .map_err(|error| peer_run_error("Forget", &error))?;
    let forgotten = peer::forget_delete(&state, workspace, asset)
        .map_err(|error| peer_run_error("Forget", &error))?;
    if json {
        print_json(&forgotten)?;
    } else {
        println!(
            "{}",
            format!(
                "{}: released delete dropped ({} outbox entries); no longer retried",
                forgotten.asset_id, forgotten.entries
            )
            .yellow()
        );
    }
    Ok(())
}

/// `capsule peer offer`: send this library's assets to the device at `--peer`.
async fn peer_offer(workspace: &Workspace, options: &peer::OfferOptions, json: bool) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let state = peer::PeerState::for_device(workspace.device_id())
        .map_err(|error| peer_run_error("Offer", &error))?;
    let versions = peer_floor(workspace, &state, "Offer").await?;
    let summary = peer::offer(&remote, &store, workspace, &versions, options)
        .await
        .map_err(|error| peer_run_error("Offer", &error))?;
    finish(json, &summary, |summary| {
        if let (Some(receiver), Some(artifact)) = (summary.receiver, &summary.artifact) {
            println!(
                "{}",
                format!(
                    "Offered {} asset(s) to device {receiver} as {artifact} ({} bytes); it \
                     pulled {} bytes",
                    summary.assets.len(),
                    summary.bytes,
                    summary.served_bytes
                )
                .green()
            );
        }
        for failed in &summary.failed {
            println!(
                "{}",
                format!("{}: not offered: {}", failed.subject, failed.message).red()
            );
        }
    })
}

/// `capsule peer pull`: take what the device that dials in offers, against the tombstones this
/// device persisted.
async fn peer_pull(
    workspace: &mut Workspace,
    listen: std::net::SocketAddr,
    timeout: std::time::Duration,
    advertise: bool,
    json: bool,
) -> Result<()> {
    let remote = remote::RemoteConfig::from_env();
    let store = session_store()?;
    let state = peer::PeerState::for_device(workspace.device_id())
        .map_err(|error| peer_run_error("Pull", &error))?;
    let db = db::init_sqlite()
        .await
        .map_err(|e| eyre!("Failed to open local database: {e}"))?;
    // Read before anything binds or dials: a set that cannot be read refuses the run.
    peer::ingest_tombstones(&db)
        .await
        .map_err(|error| peer_run_error("Pull", &error))?;
    let versions = peer_floor(workspace, &state, "Pull").await?;
    let listener = peer_listen("Pull", listen, timeout, advertise).await?;
    let summary = peer::pull(&remote, &store, workspace, &db, &versions, &listener)
        .await
        .map_err(|error| peer_run_error("Pull", &error))?;
    finish(json, &summary, |summary| {
        let peer = summary
            .peer
            .map_or_else(|| "the peer".to_owned(), |id| format!("device {id}"));
        println!(
            "{}",
            format!(
                "From {peer}: {} applied, {} already held, {} refused as purged here, {} \
                 quarantined as stale, {} incomplete",
                summary.applied.len(),
                summary.identical.len(),
                summary.tombstoned.len(),
                summary.quarantined.len(),
                summary.incomplete.len()
            )
            .green()
        );
        for failed in summary.failed.iter().chain(&summary.refused) {
            println!(
                "{}",
                format!("{}: {}", failed.subject, failed.message).red()
            );
        }
    })
}

/// One asset as `capsule list` shows it.
#[derive(Debug, serde::Serialize)]
struct ListedAsset {
    asset_id: String,
    /// `None`, as `sync_seq`, for an asset known only from an entry this version cannot read.
    album_id: Option<String>,
    sync_seq: Option<u64>,
    /// `active`, `awaiting-original`, or `newer-version` when a newer Capsule wrote to it.
    state: &'static str,
    /// Whether the server has deleted it.
    deleted: bool,
}

/// What `capsule list --json` prints.
#[derive(Debug, serde::Serialize)]
struct ListReport<'a> {
    assets: Vec<ListedAsset>,
    /// The entries that are not settled, and why.
    unverified: &'a [syncstore::Unverified],
}

/// The assets `capsule list` shows, those a newer version wrote last.
fn listed_assets(
    rows: &[syncstore::SyncedAssetView],
    unverified: &[syncstore::Unverified],
) -> Vec<ListedAsset> {
    let mut newer: std::collections::BTreeSet<&str> = unverified
        .iter()
        .filter(|held| held.newer_version)
        .map(|held| held.asset.as_str())
        .collect();
    let mut assets: Vec<ListedAsset> = rows
        .iter()
        .map(|row| ListedAsset {
            state: if newer.remove(String::from_utf8_lossy(&row.asset_id).as_ref()) {
                "newer-version"
            } else if row.original_held {
                "active"
            } else {
                "awaiting-original"
            },
            asset_id: display_id(&row.asset_id),
            album_id: Some(display_id(&row.album_id)),
            sync_seq: Some(row.sync_seq),
            deleted: row.tombstoned,
        })
        .collect();
    assets.extend(newer.into_iter().map(|asset| ListedAsset {
        asset_id: display_id(asset.as_bytes()),
        album_id: None,
        sync_seq: None,
        state: "newer-version",
        deleted: false,
    }));
    assets
}

/// The lines of `capsule list`.
fn listed_lines(
    rows: &[syncstore::SyncedAssetView],
    unverified: &[syncstore::Unverified],
) -> Vec<String> {
    listed_assets(rows, unverified)
        .into_iter()
        .map(|asset| match (asset.album_id, asset.sync_seq) {
            (Some(album), Some(seq)) => {
                format!(
                    "  {}  album={album}  seq={seq}  {}",
                    asset.asset_id, asset.state
                )
            }
            _ => format!("  {}  {}", asset.asset_id, asset.state),
        })
        .collect()
}

/// `capsule list`: query the sync-fed local store and render it.
async fn list(include_deleted: bool, json: bool) -> Result<()> {
    let db = db::init_sqlite()
        .await
        .map_err(|e| eyre!("Failed to open local database: {e}"))?;

    let rows = match remote::list(&db, include_deleted).await {
        Ok(rows) => rows,
        Err(error) => {
            return Err(failed(
                &error,
                format!(
                    "Failed to list the library: {}",
                    describe_remote_error(&error)
                ),
            ));
        }
    };

    let unverified = syncstore::unverified(&db)
        .await
        .map_err(|error| failed(&error, format!("Failed to read the local store: {error}")))?;
    if json {
        return print_json(&ListReport {
            assets: listed_assets(&rows, &unverified),
            unverified: &unverified,
        });
    }
    for line in syncstore::unverified_advice(&unverified) {
        println!("{}", line.yellow());
    }
    let lines = listed_lines(&rows, &unverified);
    if lines.is_empty() {
        if unverified.is_empty() {
            println!("{}", "No assets have synced yet.".yellow());
        }
        return Ok(());
    }

    println!(
        "{}",
        format!("Synced library ({} asset(s)):", lines.len()).green()
    );
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

fn open_library_or_err(path: &Path) -> Result<Library> {
    open_library(path).map_err(|e| describe_library_error(path, &e))
}

fn describe_library_error(path: &Path, error: &LibraryError) -> eyre::Report {
    eyre!(
        "Failed to open library at {}: {}",
        path.display(),
        library::describe_error(error)
    )
}

#[cfg(test)]
mod library_info_tests;

#[cfg(test)]
mod escrow_tests;

#[cfg(test)]
mod oidc_login_tests;

#[cfg(test)]
mod stdin_secret_tests;

#[cfg(test)]
mod client_build_wiring_tests;

#[cfg(test)]
mod server_info_tests;

#[cfg(test)]
mod federation_report_tests;
