//! `capsule library check` and `capsule library quarantine`: what is damaged in a library, what
//! was put back, and what is set aside (design/filesystem/maintenance).
//!
//! The library finds and repairs ([`Workspace::check`], [`Workspace::repair`]), a lost original that
//! is under another name or in another folder included. What this module adds is the one repair that
//! needs the server, for what is still lost then. A damaged or missing original, or one the cache
//! sweep took (`capsule cache fetch`), is restored through [`crate::restore`], which verifies it end to end, into `.library/fetch/`, and handed
//! to [`Workspace::put_back_original`]. A cut-off fetch resumes there on the next run.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use capsule_library::lifecycle::{Damage, Finding, LifecycleError, Quarantined, Stray, Workspace};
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
    /// The name the photo was imported with, where it is known.
    pub file_name: Option<String>,
    /// For an original: the file that holds it, in the library under another name or in the folder
    /// that was searched.
    pub found_at: Option<PathBuf>,
    /// For files in another folder: the records that are there, by file name.
    pub records: Vec<String>,
    /// For files in several folders: the one whose history is the longest, where one is.
    pub longer_history: Option<PathBuf>,
    /// Whether the photo is shown nowhere because of this.
    pub hidden: bool,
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
    /// Every file under `media/` that belongs to nothing. They are no damage, and they stay.
    pub strays: Vec<Stray>,
    /// Files and folders of the searched folder that could not be read.
    pub unread_in_folder: usize,
    /// Folders under `media/` that could not be read, and files there that may be a lost original and
    /// could not. What is in them is not known, so the run fails.
    pub unread: Vec<PathBuf>,
}

/// What a check does besides looking.
#[derive(Debug, Clone, Copy, Default)]
pub struct CheckOptions<'a> {
    /// Hash every original.
    pub content: bool,
    /// Settle what is found.
    pub repair: bool,
    /// With `repair`, a folder to look for lost originals in. It is only read.
    pub from: Option<&'a Path>,
}

impl CheckReport {
    /// The damaged originals that nothing held, or that were not looked for: what the folder and then
    /// the server are asked for. One that was found and could not be put here failed on this device,
    /// and would fail again.
    pub fn originals_wanted(&self) -> BTreeSet<Uuid> {
        self.findings
            .iter()
            .filter(|found| found.damage.is_original() && !found.repaired && found.reason.is_none())
            .map(|found| found.asset_id)
            .collect()
    }

    /// Record that no original could be fetched, and why.
    pub fn originals_unavailable(&mut self, reason: &str) {
        for found in &mut self.findings {
            if found.damage.is_original() && !found.repaired && found.reason.is_none() {
                found.reason = Some(reason.to_owned());
            }
        }
    }

    /// Record what became of each original that was asked for.
    pub fn settle_originals(&mut self, fetched: &FetchedOriginals) {
        for found in &mut self.findings {
            if !found.damage.is_original() || found.repaired {
                continue;
            }
            match fetched.get(&found.asset_id) {
                Some(Ok(())) => found.repaired = true,
                Some(Err(reason)) => found.reason = Some(reason.clone()),
                None => {}
            }
        }
    }

    /// Look in the folder `from` for the originals that are still lost, and copy them in.
    fn look_in(&mut self, workspace: &Workspace, from: &Path) {
        let mut wanted = self.originals_wanted();
        if wanted.is_empty() {
            return;
        }
        let mut copied = workspace.copy_originals_from(from, &wanted);
        self.unread_in_folder = copied.unread;
        for finding in &mut self.findings {
            if !finding.damage.is_original() || !wanted.remove(&finding.asset_id) {
                continue;
            }
            if let Some((path, outcome)) = copied.found.remove(&finding.asset_id) {
                finding.found_at = Some(path);
                finding.repaired = outcome.is_ok();
                finding.reason = outcome.err().map(|error| error.to_string());
            }
        }
    }

    fn unrepaired(&self) -> impl Iterator<Item = &CheckedFinding> {
        self.findings.iter().filter(|found| !found.repaired)
    }
}

/// Check `workspace`, and with [`repair`](CheckOptions::repair) settle whatever needs no server.
///
/// The records are repaired first, because a photo that opens again may lack its original too. Then
/// the lost originals are looked for in the library, and only what is still lost in the folder.
///
/// # Errors
///
/// The index or I/O failure that stopped the removal of stale cache entries. A finding whose
/// repair fails carries its reason instead.
pub fn check(
    workspace: &mut Workspace,
    options: CheckOptions<'_>,
) -> Result<CheckReport, LifecycleError> {
    let CheckOptions {
        content,
        repair,
        from,
    } = options;
    let mut found = workspace.check(content);
    let mut settled = HashMap::new();
    if repair {
        for finding in found.findings.clone() {
            if finding.damage.is_original() || finding.damage == Damage::OriginalWithoutRecord {
                continue;
            }
            let was_hidden = workspace.asset(&finding.asset_id).is_none();
            let outcome = settle(workspace, &finding);
            if outcome.is_ok() && was_hidden {
                workspace.check_original(&finding.asset_id, content, &mut found);
            }
            settled.insert((finding.path, finding.damage), outcome);
        }
    }
    let located = workspace.locate_originals(&mut found);
    if repair {
        let mut returned = workspace.return_originals(located);
        for finding in &found.findings {
            let outcome = match finding.damage {
                Damage::OriginalWithoutRecord if !found.unread.is_empty() => Err(
                    "a folder could not be read, and the records of this photo may be in it"
                        .to_owned(),
                ),
                Damage::OriginalWithoutRecord => settle(workspace, finding),
                damage if damage.is_original() => match returned.remove(&finding.asset_id) {
                    Some(outcome) => outcome.map_err(|error| error.to_string()),
                    None => continue,
                },
                _ => continue,
            };
            settled.insert((finding.path.clone(), finding.damage), outcome);
        }
    }
    let mut report = CheckReport {
        assets: found.assets,
        originals_hashed: found.originals_hashed,
        strays: found.strays,
        unread: found.unread,
        ..CheckReport::default()
    };
    for finding in found.findings {
        let outcome = settled.remove(&(finding.path.clone(), finding.damage));
        report
            .findings
            .push(checked(workspace, finding, outcome.as_ref()));
    }
    if let Some(from) = from.filter(|_| repair) {
        report.look_in(workspace, from);
    }
    // What cannot be seen may hold the files of an asset whose entries would go.
    if repair && report.unread.is_empty() {
        report.cache_pruned = workspace.prune_cache_entries()?;
    }
    Ok(report)
}

/// `finding` with what became of it, or without `outcome` as it was found.
fn checked(
    workspace: &Workspace,
    finding: Finding,
    outcome: Option<&Result<(), String>>,
) -> CheckedFinding {
    let repaired = matches!(outcome, Some(Ok(())));
    CheckedFinding {
        asset_id: finding.asset_id,
        path: finding.path,
        damage: finding.damage,
        server_copy: finding.server_copy,
        file_name: finding.file_name,
        found_at: finding.found_at,
        records: finding.records,
        longer_history: finding.longer_history,
        hidden: !repaired
            && finding.damage != Damage::OriginalWithoutRecord
            && workspace.asset(&finding.asset_id).is_none(),
        repaired,
        reason: outcome.and_then(|outcome| outcome.as_ref().err().cloned()),
    }
}

fn settle(workspace: &mut Workspace, finding: &Finding) -> Result<(), String> {
    match workspace.repair(finding) {
        Ok(true) => Ok(()),
        Ok(false) => Err("nothing in this library can repair it; it was left".to_owned()),
        Err(error) => Err(error.to_string()),
    }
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
        Damage::MetadataLost => "the sealed metadata is missing or damaged",
        Damage::OriginalCorrupt => "the original's bytes have changed",
        Damage::OriginalMissing => "the original is missing",
        Damage::OriginalUnreadable => "the original cannot be read",
        Damage::RecordUnreadable => "a record cannot be read",
        Damage::Misplaced => "its files are in another folder",
        Damage::FilesTwice => "it has files in several folders",
        Damage::FilesMissing => "the index knows it, and none of its files is here",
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
        if !matches!(found.damage, Damage::Misplaced | Damage::FilesTwice) {
            render_finding(&mut out, found);
        }
    }
    render_misplaced(&mut out, &report.findings);
    render_twice(&mut out, &report.findings);
    render_strays(&mut out, &report.strays);
    let hidden: BTreeSet<Uuid> = report
        .findings
        .iter()
        .filter(|found| found.hidden)
        .map(|found| found.asset_id)
        .collect();
    if !hidden.is_empty() {
        let _ = writeln!(
            out,
            "{} photo(s) stay hidden, marked HIDDEN above. Their files are untouched.",
            hidden.len()
        );
    }
    for path in &report.unread {
        let _ = writeln!(
            out,
            "COULD NOT BE READ: {}. What is in it was not checked.",
            path.display()
        );
    }
    if report.unread_in_folder > 0 {
        let _ = writeln!(
            out,
            "{} file(s) or folder(s) of the folder given with --from could not be read.",
            report.unread_in_folder
        );
    }
    if !repair && !report.findings.is_empty() {
        out.push_str("Run again with --repair to put back what can be.\n");
    }
    if !report.originals_wanted().is_empty() && report.findings.iter().any(is_nowhere) {
        out.push_str(
            "If you may have a lost photo in another folder or on another disk, run again with \
             --repair --from <FOLDER>. It is found there whatever it is called.\n",
        );
    }
    out
}

/// Whether `found` is a lost original that no file is known to hold.
fn is_nowhere(found: &CheckedFinding) -> bool {
    found.damage.is_original() && !found.repaired && found.found_at.is_none()
}

fn render_finding(out: &mut String, found: &CheckedFinding) {
    let state = if found.repaired {
        "repaired"
    } else if found.hidden {
        "DAMAGED, HIDDEN"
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
    if let Some(name) = &found.file_name {
        let _ = writeln!(out, "  imported as {name}");
    }
    if let Some(at) = &found.found_at {
        let what = if found.repaired {
            "found"
        } else {
            "the original is"
        };
        let _ = writeln!(out, "  {what} at {}", at.display());
    }
    if let Some(reason) = &found.reason {
        let _ = writeln!(out, "  not repaired: {reason}");
    }
    if found.repaired {
        return;
    }
    if is_nowhere(found) && !found.server_copy {
        out.push_str(
            "  THIS MAY HAVE BEEN THE ONLY COPY: no server receipt is held for it. Look for \
             it in a backup or on another device.\n",
        );
    }
    match found.damage {
        Damage::ChainMissing => out.push_str(
            "  Its history is lost: which album it was in, who changed it, and whether it was in \
             the trash. So it is not shown. Put this file back from a backup of the library:\n",
        ),
        Damage::OriginalUnreadable => {
            out.push_str(
                "  Nothing was put in its place, because it may be sound. Check the disk and the \
                 file's permissions first. If the disk cannot read it any more, or it is a link that \
                 leads nowhere, move it out of the library's folder and run this again with --repair \
                 --from <FOLDER>, where <FOLDER> has another copy of the photo.\n",
            );
            return;
        }
        Damage::RecordUnreadable => {
            out.push_str(
                "  It was left as it is, because it may be sound. Check the disk and the file's \
                 permissions first. If the disk cannot read it any more, or it is a link that leads \
                 nowhere, move it out of the library's folder and put this one file back from a \
                 backup of the library.\n",
            );
            return;
        }
        Damage::FilesMissing => {
            out.push_str(
                "  They may be there under another name: look at the files that belong to nothing, \
                 below. Otherwise put them back from a backup of the library.\n",
            );
            return;
        }
        Damage::MetadataLost => out.push_str(
            "  It cannot be made again, and without it the photo cannot be backed up or sent to a \
             server. If somebody renamed it, it is among the files that belong to nothing, below. \
             Otherwise put this file back from a backup of the library:\n",
        ),
        _ => return,
    }
    let lost = match found.damage {
        Damage::ChainMissing => found
            .path
            .with_file_name(format!("{}.provenance.cbor", found.asset_id.simple())),
        _ => found.path.clone(),
    };
    let _ = writeln!(out, "    {}", lost.display());
}

/// How many records make a whole set: the sidecar, the chain and the sealed metadata.
const WHOLE_SET: usize = 3;

/// The photos whose files are in another folder, by folder: when one was renamed they are many.
fn render_misplaced(out: &mut String, findings: &[CheckedFinding]) {
    let mut folders: BTreeMap<(&Path, &Path), Vec<&CheckedFinding>> = BTreeMap::new();
    for found in findings {
        if let (Damage::Misplaced, Some(at)) = (found.damage, &found.found_at) {
            folders.entry((at, &found.path)).or_default().push(found);
        }
    }
    for ((at, belongs), photos) in folders {
        let (whole, parts): (Vec<_>, Vec<_>) = photos
            .into_iter()
            .partition(|photo| photo.records.len() >= WHOLE_SET);
        if !whole.is_empty() {
            let _ = writeln!(
                out,
                "MISPLACED: the files of {} photo(s) are in {} and belong in {}. They were left as \
                 they are, and their originals were not checked. These photos can be seen and \
                 exported, and not changed or deleted. Move or rename the folder back, with all that \
                 is in it.",
                whole.len(),
                at.display(),
                belongs.display()
            );
            if let [only] = whole.as_slice() {
                let _ = writeln!(out, "  the photo is {}", only.asset_id);
            }
        }
        for photo in parts {
            let _ = writeln!(
                out,
                "MISPLACED: a part of the files of photo {} is in {} and belongs in {}. Its original \
                 was not checked. Move these back:",
                photo.asset_id,
                at.display(),
                belongs.display()
            );
            for record in &photo.records {
                let _ = writeln!(out, "    {}", at.join(record).display());
            }
        }
    }
}

/// The photos with the same files in several folders, by folder and by which history is longer. No
/// advice here moves one set onto another: what is replaced is gone.
fn render_twice(out: &mut String, findings: &[CheckedFinding]) {
    let mut folders: BTreeMap<(&Path, &Path, Option<&Path>), Vec<Uuid>> = BTreeMap::new();
    for found in findings {
        if let (Damage::FilesTwice, Some(at)) = (found.damage, &found.found_at) {
            let longer = found.longer_history.as_deref();
            let photos = folders.entry((at, &found.path, longer)).or_default();
            photos.push(found.asset_id);
        }
    }
    for ((at, belongs, longer), photos) in folders {
        let _ = writeln!(
            out,
            "TWO SETS: {} photo(s) have files in {} and also in another folder; they belong in {}. \
             They can be seen and exported, and not changed or deleted, and their originals were not \
             checked.",
            photos.len(),
            at.display(),
            belongs.display()
        );
        if let [only] = photos.as_slice() {
            let _ = writeln!(out, "  the photo is {only}");
        }
        let _ = match longer {
            Some(longer) => writeln!(
                out,
                "  The history in {} is the longer one, so that set is the newer.",
                longer.display()
            ),
            None => writeln!(
                out,
                "  Neither history is longer, so nothing here says which set is newer."
            ),
        };
        out.push_str(
            "  Do not move one set onto the other: that replaces its files. Move the set you do not \
             want out of the library's folder, keep it, and run this again.\n",
        );
    }
}

/// How many files that belong to nothing are named to a person. `--json` names all.
const STRAYS_SHOWN: usize = 20;

fn render_strays(out: &mut String, strays: &[Stray]) {
    if strays.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "{} file(s) in the library's media folder belong to nothing. They stay where they are:",
        strays.len()
    );
    for stray in strays.iter().take(STRAYS_SHOWN) {
        let _ = writeln!(out, "  {} ({} bytes)", stray.path.display(), stray.bytes);
    }
    if let Some(more) = strays.len().checked_sub(STRAYS_SHOWN).filter(|n| *n > 0) {
        let _ = writeln!(out, "  and {more} more, which --json lists");
    }
}

/// Why the run fails, when damage is left.
#[must_use]
pub fn failed_run_reason(report: &CheckReport) -> Option<String> {
    let (left, unread) = (report.unrepaired().count(), report.unread.len());
    match (left, unread) {
        (0, 0) => None,
        (left, 0) => Some(format!("{left} damaged file(s) left")),
        (0, unread) => Some(format!("{unread} folder(s) or file(s) could not be read")),
        (left, unread) => Some(format!(
            "{left} damaged file(s) left, and {unread} folder(s) or file(s) could not be read"
        )),
    }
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
