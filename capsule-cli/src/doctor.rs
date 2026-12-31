//! `capsule doctor`: what is wrong with a library and its account, who acts on it, and what to run.
//!
//! It runs the checks other commands make and changes nothing. What each finding is called, whose
//! it is and what resolves it is [`capsule_core::doctor`]'s table, which `capsule-server doctor`
//! reads too (SSoT: failure matrix). It names assets by their id, never by a file name.

use std::path::Path;

use capsule_app::open::Credential;
use capsule_core::crypto::CryptoError;
use capsule_core::doctor::{Code, Found, Report, Verdict};
use capsule_core::notify::AlertClass;
use capsule_library::library::LibraryError;
use capsule_library::lifecycle::{LifecycleError, Workspace};
use eyre::{Result, eyre};
use jiff::Timestamp;

use crate::alerts::{AlertReport, sentence};
use crate::db::LocalDb;
use crate::failure::{Failure, Kind, usage};
use crate::output::{self, finish};
use crate::remote::RemoteConfig;
use crate::status::{ConnectionStatus, ServerStatus};
use crate::syncstore::{self, Unverified};
use crate::syncverify::{Hold, HoldState};
use crate::{integrity, repair};

/// How many bytes of originals `--deep` hashes when no budget is given: one gibibyte.
const DEFAULT_BUDGET: u64 = 1024 * 1024 * 1024;

/// What the command was asked.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Options {
    /// Also hash originals, and compare capture times with the originals' own.
    pub deep: bool,
    /// The most bytes a deep run hashes.
    pub budget: Option<u64>,
    /// One JSON document on stdout.
    pub json: bool,
}

/// Check `library` and the account signed in to, print the report, and exit by its verdict.
#[tracing::instrument(skip(credential))]
pub(crate) async fn run(
    library: &Path,
    credential: Credential<'_>,
    options: Options,
) -> Result<()> {
    let mut report = Report::default();
    let workspace = match crate::open_as_it_is(library, credential) {
        Ok(workspace) => Some(workspace),
        Err(error) => {
            let (reason, found) = unopened(library, error)?;
            report.could_not_run("library", reason, found);
            None
        }
    };
    if let Some(workspace) = &workspace {
        check_library(&mut report, workspace, options);
    }

    let db = crate::db::init_sqlite()
        .await
        .map_err(|error| eyre!("Failed to open the local sync store: {error}"))?;
    let unverified = syncstore::unverified(&db).await;
    check_account(&mut report, &db, workspace.as_ref(), unverified).await?;

    finish(options.json, &report, |report| print!("{report}"))
}

impl output::Report for Report {
    fn shortfall(&self) -> Option<Failure> {
        let kind = match self.verdict() {
            Verdict::Clean => return None,
            Verdict::Findings => Kind::Findings,
            Verdict::Unchecked => Kind::Unchecked,
        };
        Some(Failure::new(kind, self.summary()))
    }
}

/// Why a library that did not open was not checked, with the finding it is, if it is one. An
/// invocation that names no library, or gives the wrong passphrase, is refused instead: it says
/// nothing about any library.
fn unopened(library: &Path, error: LifecycleError) -> Result<(&'static str, Option<Found>)> {
    tracing::error!(%error, "doctor: the library did not open");
    match error {
        LifecycleError::Crypto(CryptoError::Auth(_)) => {
            Err(usage("The passphrase does not open this library."))
        }
        _ if !library.join(".library").is_dir() => Err(usage(format!(
            "There is no Capsule library at {}.",
            library.display()
        ))),
        LifecycleError::Library(LibraryError::CatalogTooNew { found, supported }) => Ok((
            "a newer version of Capsule wrote it",
            Some(Found::new(
                Code::CatalogNewer,
                "the library",
                format!("its index is version {found}, and this Capsule reads {supported}"),
            )),
        )),
        LifecycleError::Library(LibraryError::IndexMissing(_)) => Ok((
            "its index folder is missing",
            Some(Found::new(
                Code::IndexInconsistent,
                "the library",
                "its index folder is missing; its photos are not in it",
            )),
        )),
        LifecycleError::Library(LibraryError::Locked { .. }) => {
            Ok(("another process has it open", None))
        }
        LifecycleError::Library(LibraryError::ConfigUnreadable { .. }) => Ok((
            "its config, .library/config.cbor, is missing or damaged; no photo is in it, and \
             `capsule library repair-config` writes it again",
            None,
        )),
        LifecycleError::Library(LibraryError::ConfigTooNew { .. }) => {
            Ok(("a newer version of Capsule wrote its config", None))
        }
        LifecycleError::Library(LibraryError::Unfinished(_)) => Ok((
            "its creation was cut off, and nothing was imported into it; remove the folder and run \
             `capsule library init` again",
            None,
        )),
        LifecycleError::Library(LibraryError::VersionMissing(_)) => Ok((
            "its version file, .library/version.cbor, is missing; delete nothing in it, and put \
             that file back from a copy",
            None,
        )),
        LifecycleError::AccountFileMissing(_) => Ok((
            "its account file, .library/account.cbor, is missing; put it back from a backup",
            None,
        )),
        LifecycleError::AlbumKeysMissing(_) => Ok((
            "the keys of its albums, .library/albums.cbor, are missing; put the file back from a \
             backup",
            None,
        )),
        _ => Ok(("it did not open; the log says why", None)),
    }
}

/// The files of the library.
fn check_library(report: &mut Report, workspace: &Workspace, options: Options) {
    let budget = options
        .deep
        .then(|| options.budget.unwrap_or(DEFAULT_BUDGET));
    let checked = workspace.check_within(budget);
    let found = checked.findings.iter().map(|finding| {
        let mut evidence = integrity::describe(finding.damage).to_owned();
        let code = finding.damage.code();
        if matches!(code, Code::OriginalCorrupt | Code::OriginalMissing) && !finding.server_copy {
            evidence.push_str("; no receipt says that the server holds it");
        }
        Found::new(code, finding.asset_id, evidence)
    });
    if checked.cut_short {
        let reason = format!(
            "the budget was spent after {} original(s); give a larger --budget to hash more",
            checked.originals_hashed
        );
        report.cut_short("library", reason, found);
    } else if !checked.unread.is_empty() {
        let reason = format!(
            "{} folder(s) or file(s) of the library could not be read",
            checked.unread.len()
        );
        report.cut_short("library", reason, found);
    } else {
        report.completed("library", found);
    }
    if options.deep {
        capture_times(report, &repair::detect(workspace));
    }
}

/// The capture times, compared with the originals' own.
fn capture_times(report: &mut Report, detected: &repair::Detection) {
    let found = detected.affected.iter().map(|affected| {
        Found::new(
            Code::CaptureTimeFault,
            affected.asset_id,
            "it disagrees with the original's own",
        )
    });
    match detected.unreadable.len() {
        0 => report.completed("capture_time", found),
        unread => report.cut_short(
            "capture_time",
            format!("{unread} original(s) could not be read"),
            found,
        ),
    }
}

/// What the sync left unsettled, and what needs the account holder.
async fn check_account(
    report: &mut Report,
    db: &LocalDb,
    workspace: Option<&Workspace>,
    unverified: Result<Vec<Unverified>, syncstore::SyncStoreError>,
) -> Result<()> {
    let remote = RemoteConfig::from_env();
    let store = crate::session_store()?;
    let signed_in = store.load()?.is_some();
    let answers = signed_in
        && matches!(
            ServerStatus::check(&remote).await?.connection,
            ConnectionStatus::Connected
        );
    let now = Timestamp::now();
    let alerts = AlertReport::collect(db, workspace, &remote, &store, answers, now).await;

    let raised = |check: &'static str| {
        alerts.raised.iter().filter_map(move |alert| {
            let (of, code) = place(alert.class)?;
            (of == check).then(|| Found::new(code, "the account", sentence(alert)))
        })
    };
    let blind = |check: &'static str| {
        alerts
            .unchecked
            .iter()
            .any(|&class| place(class).is_some_and(|(of, _)| of == check))
    };

    // Without a session a library that was never synced has no server to be behind of.
    let nowhere_to_sync = !signed_in
        && workspace.is_some()
        && matches!(syncstore::last_completed_sync(db).await, Ok(None));

    match unverified {
        Ok(unverified) => {
            let held = unverified
                .iter()
                .map(|entry| Found::new(held_code(entry), &entry.asset, entry.reason.clone()));
            let found = held.chain(raised("sync"));
            if blind("sync") && !nowhere_to_sync {
                let reason = "nothing says how long changes have waited to be sent; 'capsule sync' \
                              has to end once on this device";
                report.could_not_run("sync", reason, found);
            } else {
                report.completed("sync", found);
            }
        }
        Err(error) => {
            tracing::error!(%error, "doctor: the sync store was not read");
            report.could_not_run("sync", "the local store could not be read", raised("sync"));
        }
    }
    for check in ["recovery", "quarantine"] {
        if blind(check) {
            report.could_not_run(check, "it could not be read from the library", []);
        } else {
            report.completed(check, raised(check));
        }
    }
    if !signed_in {
        report.not_applicable("account", "nobody is signed in on this device");
    } else if blind("account") {
        let reason = "the server did not say how the account stands";
        report.could_not_run("account", reason, raised("account"));
    } else {
        report.completed("account", raised("account"));
    }
    Ok(())
}

/// The check an alert belongs to and the finding it is, or `None` for one that reports no fault.
///
/// Without a fallback: a new class does not compile until it has a place.
fn place(class: AlertClass) -> Option<(&'static str, Code)> {
    match class {
        AlertClass::SyncStale => Some(("sync", Code::SyncStale)),
        AlertClass::RecoveryCheckDue => Some(("recovery", Code::RecoveryCheckDue)),
        AlertClass::QuotaSoft => Some(("account", Code::QuotaLow)),
        AlertClass::QuotaGraceExpiring => Some(("account", Code::QuotaExceeded)),
        AlertClass::QuarantinePending => Some(("quarantine", Code::QuarantinePending)),
        // Somebody sent a file. `capsule status` says so, and nothing is wrong.
        AlertClass::DropPending => None,
    }
}

/// Which finding an entry of the feed that is not settled is.
fn held_code(entry: &Unverified) -> Code {
    let reason = entry.reason.as_str();
    if entry.needs_an_update() {
        Code::AlbumVersionNewer
    } else if reason == Hold::SERVER_BEHIND {
        Code::SyncServerBehind
    } else if entry.overdue {
        Code::KeyOverdue
    } else if [Hold::AWAITING_KEYS, Hold::UNKNOWN_ALBUM].contains(&reason) {
        Code::KeyPending
    } else if reason == Hold::STALE {
        Code::StaleRevival
    } else if entry.state == HoldState::Quarantined {
        Code::SyncRefused
    } else {
        Code::SyncUnverified
    }
}

#[cfg(test)]
mod tests;
