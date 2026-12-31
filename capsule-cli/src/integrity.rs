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

use capsule_library::import::ImportRecords;
use capsule_library::lifecycle::{
    Damage, DerivativesToMake, Finding, LifecycleError, LostRecords, Quarantined, Stray, Workspace,
};
use capsule_library::progress::Progress;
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
    /// For files in several folders: the one to keep, where that is known. It has the longest history,
    /// or the only right copy of a single file.
    pub longer_history: Option<PathBuf>,
    /// For files in another folder: whether that folder also has files that do not go with them.
    pub shares_folder: bool,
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
    /// Photos that show as several, because the import that brought their files was cut before it put
    /// them in one stack.
    pub pairs_apart: Vec<PairApart>,
    /// Records the library should hold and does not. No repair brings one back, but for the document
    /// of an album in `album_documents_written`.
    pub lost_records: LostRecords,
    /// Albums without a trace of a document for which this run wrote one with their name.
    pub album_documents_written: Vec<Uuid>,
    /// Thumbnails and previews that `capsule library previews` makes. No damage.
    pub derivatives_to_make: DerivativesToMake,
    /// Files that nothing needs and that harm nothing.
    pub harmless_leftovers: Vec<PathBuf>,
    /// Thumbnails and previews of photos that were deleted for good, as this run found them.
    pub purged_pictures: Vec<Stray>,
    /// How many of `purged_pictures` this run removed.
    pub purged_pictures_removed: usize,
}

/// Files that came in as one photo, such as a RAW and its JPEG, and are not in one stack. Each is whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PairApart {
    /// The files.
    pub files: Vec<FileApart>,
    /// Whether this run stacked them.
    pub repaired: bool,
    /// Why a repair that was asked for did not.
    pub reason: Option<String>,
}

/// One file of a [`PairApart`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileApart {
    /// The asset it is.
    pub asset_id: Uuid,
    /// Where it was when it was imported.
    pub source: PathBuf,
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
            // Nothing says how large it was and what was in it, so no search can know it.
            .filter(|found| !found.hidden)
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
    progress: &Progress,
) -> Result<CheckReport, LifecycleError> {
    let CheckOptions {
        content,
        repair,
        from,
    } = options;
    let mut found = workspace.check_watched(content, progress);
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
                    "a folder could not be read, and the information about this photo may be in it"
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
    let import_records = ImportRecords::of(workspace.root()).read();
    let groups = workspace.groups_apart(&import_records);
    let pairs_apart = groups.iter().map(|group| {
        let outcome = repair.then(|| workspace.join_group(group));
        let files = group.members().iter().map(|file| FileApart {
            asset_id: file.asset_id,
            source: file.path.clone(),
        });
        PairApart {
            files: files.collect(),
            repaired: outcome == Some(Ok(())),
            reason: outcome.and_then(Result::err),
        }
    });
    let pairs_apart = pairs_apart.collect();
    let mut lost_records = workspace.lost_records(&import_records);
    let mut album_documents_written = Vec::new();
    if repair {
        lost_records.albums_without_document.retain(|album_id| {
            match workspace.write_missing_album_doc(album_id) {
                Ok(()) => album_documents_written.push(*album_id),
                Err(error) => {
                    tracing::warn!(%album_id, %error, "library check: the album's document could not be written");
                    let why = format!("the document of album {album_id} could not be written: {error}");
                    lost_records.unread.push(why);
                    return true;
                }
            }
            false
        });
    }
    let purged_pictures_removed = if repair {
        workspace.remove_purged_pictures(&found).len()
    } else {
        0
    };
    let mut report = CheckReport {
        assets: found.assets,
        purged_pictures: std::mem::take(&mut found.purged_pictures),
        purged_pictures_removed,
        pairs_apart,
        album_documents_written,
        originals_hashed: found.originals_hashed,
        lost_records,
        derivatives_to_make: workspace.derivatives_to_make(content),
        harmless_leftovers: found.take_harmless_leftovers(),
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
        shares_folder: finding.shares_folder,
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
        Ok(false) => {
            Err("nothing in this library can repair it, and it was left as it is".to_owned())
        }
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
        Damage::OriginalWithoutRecord => "a photo that Capsule has no information about",
        Damage::SidecarUnreadable => {
            "the file with its date, caption and tags is missing or damaged"
        }
        Damage::SidecarRefused => {
            "the file with its date, caption and tags is not the one Capsule wrote last"
        }
        Damage::ChainMissing => "the file with its history is missing",
        Damage::ChainUnreadable => "the file with its history is damaged",
        Damage::ChainRefused => "the file with its history does not pass its check",
        Damage::MetadataLost => "the encrypted copy of its information is missing or damaged",
        Damage::OriginalCorrupt => "the photo itself is damaged: its content has changed",
        Damage::OriginalMissing => "the photo itself is missing from its place",
        Damage::OriginalUnreadable => "the photo itself cannot be read",
        Damage::RecordUnreadable => "one of the files with its information cannot be read",
        Damage::Misplaced => "its files are in another folder",
        Damage::FilesTwice => "its files are in several folders",
        Damage::FilesMissing => {
            "Capsule knows this photo, and the photo, its information and its history are not in their place"
        }
    }
}

/// `path` as an argument of a command to be copied into a shell.
pub(crate) fn quoted(path: &Path) -> String {
    let path = path.display().to_string();
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "/._-+=:@%,".contains(c);
    if path.chars().all(is_plain) {
        path
    } else {
        format!("'{}'", path.replace('\'', r"'\''"))
    }
}

/// The command that checks this library again with `more` arguments, to be copied.
struct Commands<'a> {
    library: &'a Path,
    content: bool,
}

impl Commands<'_> {
    fn with(&self, more: &str) -> String {
        let path = quoted(self.library);
        let content = if self.content { " --content" } else { "" };
        format!("capsule library check --library {path}{content} {more}")
    }

    fn repair(&self) -> String {
        self.with("--repair")
    }

    fn repair_from(&self) -> String {
        self.with("--repair --from <FOLDER>")
    }
}

/// Whether `--repair` may mend `damage` without anything else. It only sets a photo with no record
/// aside, which nobody needs to be sent to do.
const fn is_repairable(damage: Damage) -> bool {
    damage.is_original() || matches!(damage, Damage::SidecarUnreadable | Damage::SidecarRefused)
}

/// The report on the library at `library` as people read it: a summary line, then what is wrong with
/// each photo and what to do about it.
///
/// It is read by somebody who may just have lost photos. So it says first that nothing was deleted,
/// says of each photo what happened to it in everyday words, and gives whole commands.
#[must_use]
pub fn render(report: &CheckReport, repair: bool, library: &Path) -> String {
    let commands = Commands {
        library,
        content: report.originals_hashed > 0,
    };
    let mut out = format!(
        "{} photo(s) checked, {} of them read in full, {} problem(s) found\n",
        report.assets,
        report.originals_hashed,
        report.findings.len()
    );
    if report.unrepaired().next().is_some() {
        out.push_str(if report.purged_pictures_removed > 0 {
            "This check deleted no file of a photo that you have. A damaged file that it replaced is \
             kept in quarantine.\n"
        } else if repair {
            "This check deleted nothing. A damaged file that it replaced is kept in quarantine.\n"
        } else {
            "This check changed nothing.\n"
        });
    }
    for found in &report.findings {
        if !matches!(found.damage, Damage::Misplaced | Damage::FilesTwice) {
            render_finding(&mut out, found, repair, &commands);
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
            "{} photo(s) are not shown in Capsule until this is fixed. They are marked HIDDEN above. \
             What is left of their files is untouched.",
            hidden.len()
        );
    }
    for path in &report.unread {
        let _ = writeln!(
            out,
            "COULD NOT BE READ: {}. What is in it was not checked, so photos in it are not known to \
             be lost. Check the disk and the permissions, then check again.",
            path.display()
        );
    }
    if report.unread_in_folder > 0 {
        let _ = writeln!(
            out,
            "{} file(s) or folder(s) of the folder given with --from could not be read, so a lost \
             photo may still be in there.",
            report.unread_in_folder
        );
    }
    if !repair && (report.findings.iter()).any(|found| is_repairable(found.damage)) {
        let _ = writeln!(
            out,
            "To put back what can be found in this library or on your server, run:\n    {}",
            commands.repair()
        );
    }
    if !report.originals_wanted().is_empty() && report.findings.iter().any(is_nowhere) {
        let _ = writeln!(
            out,
            "If you may have a lost photo in another folder or on another disk, put that folder in \
             place of <FOLDER> and run the line below. The photo is found there whatever it is \
             called, and copied. That folder is only read.\n    {}",
            commands.repair_from()
        );
    }
    render_pairs_apart(&mut out, &report.pairs_apart, repair, &commands);
    for id in &report.album_documents_written {
        let _ = writeln!(
            out,
            "WRITTEN {id}: this album had no document, and has one with its name again."
        );
    }
    out.push_str(&crate::lost_records::render(&report.lost_records));
    if !repair && !report.lost_records.albums_without_document.is_empty() {
        let _ = writeln!(
            out,
            "To write the missing album documents, run:\n    {}",
            commands.repair()
        );
    }
    out.push_str(&crate::lost_records::render_leftovers(
        &report.harmless_leftovers,
    ));
    render_purged_pictures(&mut out, report, repair, &commands);
    out.push_str(&crate::lost_records::render_to_make(
        report.derivatives_to_make,
        library,
    ));
    out
}

/// Whether `found` is a lost original that no file is known to hold.
fn is_nowhere(found: &CheckedFinding) -> bool {
    found.damage.is_original() && !found.repaired && found.found_at.is_none()
}

fn render_finding(out: &mut String, found: &CheckedFinding, repair: bool, commands: &Commands<'_>) {
    let state = if found.repaired {
        "repaired"
    } else if found.hidden {
        "DAMAGED, HIDDEN"
    } else if found.damage == Damage::OriginalWithoutRecord {
        "UNKNOWN PHOTO"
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
            "It was found at"
        } else {
            "It is not lost: it was found at"
        };
        let _ = writeln!(out, "  {what} {}", at.display());
    }
    if let Some(reason) = &found.reason {
        let _ = writeln!(out, "  not repaired: {reason}");
    }
    if found.repaired {
        return;
    }
    if is_nowhere(found) && !found.server_copy {
        out.push_str(
            "  THIS MAY HAVE BEEN THE ONLY COPY that Capsule knows of: no server has confirmed that \
             it holds one. Look for the photo in a backup, on another device or on the camera's card.\n",
        );
    }
    render_way_back(out, found, repair, commands);
}

/// What a person can do about `found`, which is not repaired.
fn render_way_back(
    out: &mut String,
    found: &CheckedFinding,
    repair: bool,
    commands: &Commands<'_>,
) {
    let path = found.path.display();
    let _ = match found.damage {
        Damage::OriginalWithoutRecord if repair => writeln!(
            out,
            "  The photo was left where it is. Copy it to a folder outside the library, and import \
             it from there to have it in Capsule."
        ),
        Damage::OriginalWithoutRecord => writeln!(
            out,
            "  The photo is there and is not deleted. --repair moves it to the library's quarantine \
             folder and keeps it there. To have it in Capsule, copy it to a folder outside the \
             library first, and import it from there."
        ),
        Damage::SidecarUnreadable | Damage::SidecarRefused if !repair => writeln!(
            out,
            "  --repair can usually make this file again. The photo itself is not touched."
        ),
        Damage::SidecarUnreadable | Damage::SidecarRefused => writeln!(
            out,
            "  Put this one file back from a backup of the library:\n    {path}"
        ),
        Damage::ChainMissing | Damage::ChainUnreadable | Damage::ChainRefused => writeln!(
            out,
            "  That file says which album the photo is in, what was changed, and whether it was in the trash. \
             Capsule cannot make it again. Put this one file back from a backup of the library, and \
             keep the one that is there, if any, outside the library's folder:\n    {path}"
        ),
        Damage::MetadataLost if found.hidden => writeln!(
            out,
            "  Capsule cannot make this file again. Put this one file back from a backup of the \
             library:\n    {path}"
        ),
        Damage::MetadataLost => writeln!(
            out,
            "  The photo is still there and can be seen. But this file cannot be made again, and \
             without it the photo cannot be backed up or sent to a server. If somebody renamed it, it \
             is among the files that belong to no photo, below. Otherwise put this one file back from \
             a backup of the library:\n    {path}"
        ),
        Damage::OriginalUnreadable => writeln!(
            out,
            "  It may be undamaged, so it was left as it is. Do these in order:\n    \
             1. Check that the disk is connected and that you may read the file. Then check again.\n    \
             2. If it still cannot be read, or it is a link that leads nowhere, move it out of the \
             library's folder. Do not delete it.\n    \
             3. Put a folder with another copy of the photo in place of <FOLDER>, and run:\n       {}",
            commands.repair_from()
        ),
        Damage::RecordUnreadable => writeln!(
            out,
            "  It may be undamaged, so it was left as it is. Do these in order:\n    \
             1. Check that the disk is connected and that you may read the file. Then check again.\n    \
             2. If it still cannot be read, or it is a link that leads nowhere, move it out of the \
             library's folder. Do not delete it.\n    \
             3. Put this one file back from a backup of the library."
        ),
        Damage::FilesMissing => writeln!(
            out,
            "  They may be there under other names: look at the files that belong to no photo, below, \
             and at what a repair set aside, with `capsule library quarantine`. Otherwise put them back \
             from a backup of the library. If you have the photo elsewhere, import that one file with \
             `capsule import --force <FILE>`: without `--force` it is taken for a duplicate."
        ),
        Damage::OriginalCorrupt
        | Damage::OriginalMissing
        | Damage::Misplaced
        | Damage::FilesTwice => Ok(()),
    };
}

/// How many records make a whole set: the sidecar, the chain and the sealed metadata.
const WHOLE_SET: usize = 3;

/// The files of `photos` that a person moves by hand out of a folder that others stay in.
fn render_own_files(out: &mut String, photos: &[&CheckedFinding]) {
    for photo in photos.iter().take(NAMES_SHOWN) {
        let name = photo.file_name.as_deref().unwrap_or("name not known");
        let _ = writeln!(out, "    {}  ({name})", photo.asset_id.simple());
    }
    if let Some(more) = photos.len().checked_sub(NAMES_SHOWN).filter(|n| *n > 0) {
        let _ = writeln!(out, "    and {more} more, which --json lists");
    }
}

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
                "MISPLACED: the files of {} photo(s) are in the wrong folder. Nothing was moved.\n    \
                 they are in    {}\n    they belong in {}",
                whole.len(),
                at.display(),
                belongs.display()
            );
            if whole.iter().any(|photo| photo.shares_folder) {
                out.push_str(
                    "  Do not move or rename that folder: other photos in it do not go with these. Move \
                     only the files whose names start as below. Those in its folders derivatives and \
                     create-metadata go into the folders of the same name. Replace no file that is \
                     there, and check again:\n",
                );
                render_own_files(out, &whole);
            } else {
                out.push_str(
                    "  Move or rename the folder back, with all that is in it, and check again. If the \
                     right folder is there already, move the files into it, and replace none that is \
                     there.\n",
                );
                if let [only] = whole.as_slice() {
                    let _ = writeln!(out, "  the photo is {}", only.asset_id);
                }
            }
            out.push_str(
                "  Until then you can see and export these photos, and Capsule does not change or \
                 delete them. The photos themselves were not checked.\n",
            );
        }
        for photo in parts {
            let _ = writeln!(
                out,
                "MISPLACED: some of the files of photo {} are in the wrong folder. Nothing was moved. \
                 Move these into {} and check again. The photo itself was not checked:",
                photo.asset_id,
                belongs.display()
            );
            for record in &photo.records {
                let _ = writeln!(out, "    {}", at.join(record).display());
            }
        }
    }
}

/// The one file of `found` that is there twice, when that is all: its sealed metadata, which is no
/// second set.
fn spare_file(found: &CheckedFinding) -> Option<&str> {
    match found.records.as_slice() {
        [only] if only.ends_with(".metadata.bin") => Some(only),
        _ => None,
    }
}

/// A single file that is there twice, `at` and in the folder of `found`, and which to keep.
fn render_spare(out: &mut String, found: &CheckedFinding, at: &Path, name: &str) {
    let (own, other) = (found.path.join(name), at.join(name));
    let _ = writeln!(
        out,
        "TWO COPIES OF ONE FILE: photo {} has a file with its information in two folders. Nothing was \
         changed.",
        found.asset_id
    );
    let _ = match found.longer_history.as_deref() {
        Some(right) if right == at => writeln!(
            out,
            "  The right one is in the wrong folder. Do these in order, and check again:\n    \
             1. Move this one out of the library's folder: {}\n    \
             2. Move this one to where that was: {}",
            own.display(),
            other.display()
        ),
        Some(_) => writeln!(
            out,
            "  Keep this one where it is: {}\n  Move this one out of the library's folder, and check \
             again: {}",
            own.display(),
            other.display()
        ),
        None => writeln!(
            out,
            "  Neither is known to be the right one. Move both out of the library's folder, do not \
             delete them, and put the first back from a backup of the library:\n    {}\n    {}",
            own.display(),
            other.display()
        ),
    };
}

/// The photos with the same files in several folders, by folder and by which history is longer. No
/// advice here moves one set onto another: what is replaced is gone.
fn render_twice(out: &mut String, findings: &[CheckedFinding]) {
    let mut folders: BTreeMap<(&Path, &Path, Option<&Path>), Vec<&CheckedFinding>> =
        BTreeMap::new();
    for found in findings {
        if let (Damage::FilesTwice, Some(at)) = (found.damage, &found.found_at) {
            if let Some(name) = spare_file(found) {
                render_spare(out, found, at, name);
                continue;
            }
            let longer = found.longer_history.as_deref();
            let photos = folders.entry((at, &found.path, longer)).or_default();
            photos.push(found);
        }
    }
    for ((at, belongs, longer), photos) in folders {
        let _ = writeln!(
            out,
            "TWO SETS: {} photo(s) are in this library twice, in different folders. Nothing was \
             changed.\n    one set is in  {}\n    they belong in {}",
            photos.len(),
            at.display(),
            belongs.display()
        );
        let _ = match longer {
            Some(longer) => writeln!(
                out,
                "  The set in {} has the longer history, so it is most likely the newer one. Before \
                 you move the other away, look that the photo itself is in this one too.",
                longer.display()
            ),
            None => writeln!(
                out,
                "  Neither set has a longer history, so nothing here says which one is newer."
            ),
        };
        out.push_str(
            "  Do not move one set onto the other: that replaces its files for good. Move the set you \
             do not want out of the library's folder, do not delete it yet, and check again. Until \
             then you can see and export these photos, and Capsule does not change or delete them. \
             A folder may hold other photos too, so move only the files whose names start with:\n",
        );
        render_own_files(out, &photos);
    }
}

/// How many photos whose files are to be moved one by one are named to a person. `--json` names all.
const NAMES_SHOWN: usize = 20;

/// How many files that belong to nothing are named to a person. `--json` names all.
const STRAYS_SHOWN: usize = 20;

fn render_strays(out: &mut String, strays: &[Stray]) {
    if strays.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "{} file(s) in the library's folders media and derivatives belong to no photo in Capsule. They \
         stay where they are. One may be a photo or a part of one under another name, so look before you delete any:",
        strays.len()
    );
    for stray in strays.iter().take(STRAYS_SHOWN) {
        let _ = writeln!(out, "  {} ({} bytes)", stray.path.display(), stray.bytes);
    }
    if let Some(more) = strays.len().checked_sub(STRAYS_SHOWN).filter(|n| *n > 0) {
        let _ = writeln!(out, "  and {more} more, which --json lists");
    }
}

/// The thumbnails and previews that a purge could not see.
fn render_purged_pictures(
    out: &mut String,
    report: &CheckReport,
    repair: bool,
    commands: &Commands<'_>,
) {
    let removed = report.purged_pictures_removed;
    if removed > 0 {
        let _ = writeln!(
            out,
            "REMOVED {removed} thumbnail(s) and preview(s) of photos that you deleted for good."
        );
    }
    let left = report.purged_pictures.len() - removed;
    if left == 0 {
        return;
    }
    let _ = writeln!(
        out,
        "{left} thumbnail(s) and preview(s) of photos that you deleted for good are still there."
    );
    if repair {
        out.push_str("  They could not be removed. Check the disk and the permissions.\n");
    } else {
        let _ = writeln!(out, "  To remove them, run:\n    {}", commands.repair());
    }
}

/// The photos that show as several. Nothing of them is damaged.
fn render_pairs_apart(
    out: &mut String,
    pairs: &[PairApart],
    repair: bool,
    commands: &Commands<'_>,
) {
    for pair in pairs {
        let files: Vec<_> = (pair.files.iter())
            .map(|file| format!("{} ({})", file.source.display(), file.asset_id))
            .collect();
        let files = files.join(" and ");
        let _ = match &pair.reason {
            _ if pair.repaired => writeln!(out, "PUT TOGETHER: {files} are one photo again."),
            Some(reason) => writeln!(
                out,
                "SHOWN APART: {files}. They came in as one photo and could not be put together: \
                 {reason}. Each file is whole."
            ),
            None => writeln!(
                out,
                "SHOWN APART: {files}. They came in as one photo, and the import was cut before it \
                 put them together. Each file is whole."
            ),
        };
    }
    if !repair && !pairs.is_empty() {
        let _ = writeln!(out, "To put them together, run:\n    {}", commands.repair());
    }
}

/// Why the run fails, when damage is left, a record is lost or a photo shows as several.
#[must_use]
pub fn failed_run_reason(report: &CheckReport) -> Option<String> {
    let problems = report.unrepaired().count();
    let lost = report.lost_records.certain();
    let unread = report.unread.len();
    let apart = report.pairs_apart.iter().filter(|pair| !pair.repaired);
    let left = [
        (problems, "problem(s)"),
        (lost, "lost record(s)"),
        (apart.count(), "photo(s) shown as several"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, what)| format!("{count} {what}"))
    .collect::<Vec<_>>()
    .join(" and ");
    match (left.is_empty(), unread) {
        (true, 0) => None,
        (false, 0) => Some(format!("{left} left")),
        (true, unread) => Some(format!("{unread} folder(s) or file(s) could not be read")),
        (false, unread) => Some(format!(
            "{left} left, and {unread} folder(s) or file(s) could not be read"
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

#[cfg(test)]
mod tests;
