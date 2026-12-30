//! `capsule library check` and `capsule library quarantine`: what is damaged in a library, what
//! was put back, and what is set aside (design/filesystem/maintenance).
//!
//! The library finds and repairs ([`Workspace::check`], [`Workspace::repair`]); what this module
//! adds is the one repair that needs the server. A damaged or missing original, or one the cache
//! sweep took (`capsule cache fetch`), is restored through [`crate::restore`], which verifies it end to end, into `.library/fetch/`, and handed
//! to [`Workspace::put_back_original`]. A cut-off fetch resumes there on the next run.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::PathBuf;

use capsule_library::lifecycle::{
    Damage, DerivativesToMake, Finding, LifecycleError, LostRecords, Quarantined, Workspace,
};
use capsule_sdk::fetch::BlobSource;
use capsule_sdk::sync::FeedEntry;
use serde::Serialize;
use uuid::Uuid;

use crate::restore::{self, AssetRestoreStatus, RestoreOptions};

/// One damaged file and what became of it, as `--json` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedFinding {
    /// The asset, by its files' name.
    pub asset_id: Uuid,
    /// The damaged file, or where the missing one belongs.
    pub path: PathBuf,
    /// What is wrong.
    pub damage: Damage,
    /// Whether this library holds the server's receipt for the asset.
    pub server_copy: bool,
    /// Whether this run settled it.
    pub repaired: bool,
    /// Why a repair that was asked for did not settle it.
    pub reason: Option<String>,
}

/// The outcome of a `capsule library check` run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CheckReport {
    /// Assets whose files were looked at.
    pub assets: usize,
    /// Originals whose bytes were hashed.
    pub originals_hashed: usize,
    /// Assets unknown to the library whose cache entries were removed.
    pub cache_pruned: usize,
    /// Every damaged file.
    pub findings: Vec<CheckedFinding>,
    /// Records the library should hold and does not. No repair brings one back.
    pub lost_records: LostRecords,
    /// Thumbnails and previews that `capsule library previews` makes. No damage.
    pub derivatives_to_make: DerivativesToMake,
    /// Files that nothing needs and that harm nothing.
    pub harmless_leftovers: Vec<PathBuf>,
}

fn is_original(damage: Damage) -> bool {
    matches!(damage, Damage::OriginalCorrupt | Damage::OriginalMissing)
}

impl CheckReport {
    /// The damaged originals not yet put back: what the server is asked for.
    pub fn originals_wanted(&self) -> BTreeSet<Uuid> {
        self.findings
            .iter()
            .filter(|found| is_original(found.damage) && !found.repaired)
            .map(|found| found.asset_id)
            .collect()
    }

    /// Record that no original could be fetched, and why.
    pub fn originals_unavailable(&mut self, reason: &str) {
        for found in &mut self.findings {
            if is_original(found.damage) && !found.repaired {
                found.reason = Some(reason.to_owned());
            }
        }
    }

    /// Record what became of each original that was asked for.
    pub fn settle_originals(&mut self, fetched: &FetchedOriginals) {
        for found in &mut self.findings {
            if !is_original(found.damage) || found.repaired {
                continue;
            }
            match fetched.get(&found.asset_id) {
                Some(Ok(())) => found.repaired = true,
                Some(Err(reason)) => found.reason = Some(reason.clone()),
                None => {}
            }
        }
    }

    fn unrepaired(&self) -> impl Iterator<Item = &CheckedFinding> {
        self.findings.iter().filter(|found| !found.repaired)
    }
}

/// Check `workspace`, and with `repair` settle whatever needs no server.
///
/// # Errors
///
/// The index or I/O failure that stopped the removal of stale cache entries. A finding whose
/// repair fails carries its reason instead.
pub fn check(
    workspace: &mut Workspace,
    content: bool,
    repair: bool,
) -> Result<CheckReport, LifecycleError> {
    let found = workspace.check(content);
    let mut report = CheckReport {
        assets: found.assets,
        originals_hashed: found.originals_hashed,
        lost_records: workspace.lost_records(),
        derivatives_to_make: workspace.derivatives_to_make(content),
        harmless_leftovers: workspace.harmless_leftovers(),
        ..CheckReport::default()
    };
    for finding in &found.findings {
        report.findings.push(if repair {
            settle(workspace, finding)
        } else {
            reported(finding)
        });
    }
    if repair {
        report.cache_pruned = workspace.prune_cache_entries()?;
    }
    Ok(report)
}

fn reported(finding: &Finding) -> CheckedFinding {
    CheckedFinding {
        asset_id: finding.asset_id,
        path: finding.path.clone(),
        damage: finding.damage,
        server_copy: finding.server_copy,
        repaired: false,
        reason: None,
    }
}

fn settle(workspace: &mut Workspace, finding: &Finding) -> CheckedFinding {
    let mut checked = reported(finding);
    if is_original(finding.damage) {
        return checked;
    }
    match workspace.repair(finding) {
        Ok(true) => checked.repaired = true,
        Ok(false) => {
            checked.reason = Some("nothing in this library can repair it; it was left".to_owned());
        }
        Err(error) => checked.reason = Some(error.to_string()),
    }
    checked
}

/// What became of each original asked for: `Err` holds why it did not come back.
pub type FetchedOriginals = HashMap<Uuid, Result<(), String>>;

/// Fetch each `wanted` original from the server behind `source` and put it in its place in the
/// library, an asset in trash included. `entries` is a drain of the sync feed.
///
/// # Errors
///
/// Only when the fetch directory cannot be created. What goes wrong for one asset is its answer.
pub async fn fetch_originals<B: BlobSource + Sync>(
    workspace: &Workspace,
    source: &B,
    mut entries: Vec<FeedEntry>,
    options: &RestoreOptions,
    wanted: &BTreeSet<Uuid>,
) -> std::io::Result<FetchedOriginals> {
    entries.retain(|entry| {
        std::str::from_utf8(&entry.asset_id)
            .ok()
            .and_then(|id| Uuid::parse_str(id).ok())
            .is_some_and(|id| wanted.contains(&id))
    });
    let summary = restore::restore_entries_and_trash(workspace, source, entries, options).await?;
    let place = |id: &Uuid| {
        let named = id.to_string();
        let outcome = summary
            .outcomes
            .iter()
            .find(|outcome| outcome.asset_id == named)
            .ok_or_else(|| "the server does not list it".to_owned())?;
        let (AssetRestoreStatus::Restored | AssetRestoreStatus::AlreadyPresent, Some(path)) =
            (outcome.status, outcome.path.as_ref())
        else {
            return Err(outcome.error.as_ref().map_or_else(
                || "it was not fetched".to_owned(),
                |error| error.message.clone(),
            ));
        };
        let placed = workspace.put_back_original(id, path.as_ref());
        if let Err(error) = std::fs::remove_file(path) {
            tracing::warn!(path, %error, "a fetched original was not cleaned up");
        }
        placed.map(|_| ()).map_err(|error| error.to_string())
    };
    Ok(wanted.iter().map(|id| (*id, place(id))).collect())
}

pub(crate) fn describe(damage: Damage) -> &'static str {
    match damage {
        Damage::OriginalWithoutRecord => "an original with no record",
        Damage::SidecarUnreadable => "the sidecar cannot be read",
        Damage::SidecarRefused => "the sidecar does not verify",
        Damage::ChainMissing => "the provenance chain is missing",
        Damage::ChainUnreadable => "the provenance chain cannot be read",
        Damage::ChainRefused => "the provenance chain does not verify",
        Damage::OriginalCorrupt => "the original's bytes have changed",
        Damage::OriginalMissing => "the original is missing",
    }
}

/// The report as people read it: a summary line, then a line per damaged file.
#[must_use]
pub fn render(report: &CheckReport, repair: bool) -> String {
    let mut out = format!(
        "{} assets checked, {} originals hashed, {} damaged files\n",
        report.assets,
        report.originals_hashed,
        report.findings.len()
    );
    for found in &report.findings {
        let state = if found.repaired {
            "repaired"
        } else {
            "DAMAGED"
        };
        let _ = writeln!(
            out,
            "{state} {}: {} ({})",
            found.asset_id,
            describe(found.damage),
            found.path.display()
        );
        if let Some(reason) = &found.reason {
            let _ = writeln!(out, "  not repaired: {reason}");
        }
        if is_original(found.damage) && !found.repaired && !found.server_copy {
            out.push_str(
                "  THIS MAY HAVE BEEN THE ONLY COPY: no server receipt is held for it. Look for \
                 it in a backup or on another device.\n",
            );
        }
    }
    if !repair && !report.findings.is_empty() {
        out.push_str("Run again with --repair to put back what can be.\n");
    }
    out.push_str(&crate::lost_records::render(&report.lost_records));
    out.push_str(&crate::lost_records::render_leftovers(
        &report.harmless_leftovers,
    ));
    out
}

/// Why the run fails, when damage is left or a record is lost.
#[must_use]
pub fn failed_run_reason(report: &CheckReport) -> Option<String> {
    let damaged = report.unrepaired().count();
    let lost = report.lost_records.certain();
    let reasons = [
        (damaged > 0).then(|| format!("{damaged} damaged file(s) left")),
        (lost > 0).then(|| format!("{lost} record(s) lost")),
    ];
    let reasons: Vec<String> = reasons.into_iter().flatten().collect();
    (!reasons.is_empty()).then(|| reasons.join(", "))
}

/// The quarantine as people read it.
#[must_use]
pub fn render_quarantine(held: &[Quarantined]) -> String {
    if held.is_empty() {
        return "Nothing is in quarantine.\n".to_owned();
    }
    let mut out = String::new();
    for entry in held {
        let _ = writeln!(
            out,
            "{}  {}  {}\n  was {}\n  now {}",
            entry.id,
            entry.at,
            describe(entry.damage),
            entry.origin.display(),
            entry.file.display()
        );
    }
    out
}
