//! The import of one candidate: each of its files in turn, then the stack they form.
//!
//! A file is written to the run's record under the id it gets before its import begins, so a kill at
//! any point can be settled, and no source is deleted here.
//!
//! Every file ends with an outcome unless the run stops in its group. The file it stops at and those of
//! the group after it then have none, and a stop for lack of space before the first file leaves the
//! whole group so. The next run takes them. Two kinds are told all the same: what the decision settled
//! before any import, such as a duplicate, and a relocated file that could not be put back.

use std::path::{Path, PathBuf};

use capsule_core::domain::{ImportMode, MemberRole};
use capsule_core::import::scan::ImportCandidate;
use capsule_core::sidecar::sidecar_v1::CullFlag;
use uuid::Uuid;

use super::ExecError;
use super::copies::{RunCopies, member_enrichment};
use super::decided::{Decided, seen_size};
use super::space::{below_the_floor, previews_do_not_fit, trouble_behind, volume_trouble};
use super::stacks::{
    Held, HeldAssets, join_again, join_held_members, new_stack, persist_stack, role_in_stack,
    stack_membership,
};
use crate::import::attributes;
use crate::import::folders::Destinations;
use crate::import::planner::{Decider, ImportConfig};
use crate::import::progress::{ImportOutcome, ImportStop, NotJoined};
use crate::import::record::{GroupText, RunRecorder};
use crate::import::rejoin::Rejoined;
use crate::import::sources::{NotRead, Reader};
use crate::library::volume::elsewhere_full;
use crate::lifecycle::{LifecycleError, SignedImportOptions, Workspace};

/// What one candidate's execution needs of the run it is in.
pub(super) struct Run<'r, 'p> {
    /// The candidate as it was found, with the empty files that are not imported.
    pub(super) whole: &'r ImportCandidate,
    pub(super) config: &'r ImportConfig,
    pub(super) destinations: &'r mut Destinations<'p>,
    pub(super) copies: &'r mut RunCopies<'p>,
    pub(super) record: &'r mut RunRecorder,
    pub(super) reader: &'r Reader<'r>,
    pub(super) decider: &'r mut Decider<'p>,
    pub(super) rejoined: &'r Rejoined,
    /// Set when the run cannot go on after this candidate.
    pub(super) stopped: &'r mut Option<ImportStop>,
    pub(super) not_joined: &'r mut Vec<NotJoined>,
}

/// Import every member of `candidate` that is not held through the signed path, then persist its
/// stack grouping (if any), the members already held included. A copy of an earlier file of the
/// plan is held only if that file became an asset with the same bytes, and is imported if not. Move-mode source release and stack placement are handled inside the signed import.
pub(super) fn execute_candidate(
    candidate: &ImportCandidate,
    mut decided: Decided,
    workspace: &mut Workspace,
    run: Run<'_, '_>,
) -> Result<Vec<(PathBuf, ImportOutcome)>, ExecError> {
    let Run {
        whole,
        config,
        destinations,
        copies,
        record,
        reader,
        decider,
        rejoined,
        stopped,
        not_joined,
    } = run;
    let mut outcomes = decided.settled(candidate, record);
    if let Some(gone) = decided.gone.take() {
        *stopped = Some(gone);
        return Ok(outcomes);
    }
    let decision = &decided.decision.clone();
    if !decision.imports() && !decision.awaits_earlier_file() {
        not_joined.extend(join_again(workspace, candidate, decision)?);
        return Ok(outcomes);
    }
    let relocates = config.import_mode == ImportMode::Relocate;
    let lacking = if relocates {
        below_the_floor(workspace)
    } else {
        previews_do_not_fit(candidate, &decided, workspace, config)
    };
    if let Some(space) = lacking {
        // Before the first file of the group, so that this does not part it.
        *stopped = Some(ImportStop::NoSpace(space));
        return Ok(outcomes);
    }
    let move_source = matches!(config.import_mode, ImportMode::Move);
    // One stack id per multi-file candidate; the primary member stays visible, the rest hidden.
    let stack = new_stack(candidate, decision);
    let primary = decided.primary_says(candidate, copies);

    let mut imported: Vec<(String, MemberRole)> = Vec::new();
    let mut held = HeldAssets::new(decision);

    // The sidecars come after the photos of their candidate, whose assets they are attached to.
    for (seq, (path, role)) in candidate.members.iter().enumerate() {
        let role = role_in_stack(stack.is_some(), *role, &imported);
        match held.find(workspace, copies, decision, path) {
            Held::Library => {
                held.attach(workspace, candidate, path);
                continue;
            }
            Held::Run(asset_id) => {
                held.attach(workspace, candidate, path);
                let outcome = ImportOutcome::DuplicateSkipped {
                    existing_uuid: asset_id.to_string(),
                };
                record.skipped(path, decided.seen(path), &outcome);
                outcomes.push((path.clone(), outcome));
                continue;
            }
            Held::No => {}
        }
        let photo = held.photo_of(workspace, candidate, path);
        let membership = stack_membership(stack, role, seq);
        let other = path != candidate.primary_path();
        let enrichment = member_enrichment(copies, path, primary.as_ref().filter(|_| other));
        // Its reading is announced before it begins, under the id the asset gets.
        let asset_id = Uuid::now_v7();
        let in_turn = decided.read_in_turn(path);
        let is_announced = in_turn.is_some();
        if let Some(began) = in_turn {
            workspace.announce(asset_id, began);
        }
        let read = match decided.source(path, reader, workspace) {
            Err(NotRead::NoSpace(space)) => {
                if is_announced {
                    workspace.give_up(asset_id);
                }
                *stopped = Some(ImportStop::NoSpace(space));
                break;
            }
            Err(NotRead::Failed(error)) => Err(error),
            Ok(mut source) => {
                copies.date(path, &mut source, enrichment.as_ref());
                Ok(source)
            }
        };
        // It was looked at and stays, so no import of it begins.
        if let Err(LifecycleError::LeftInPlace { reason, .. }) = &read {
            if is_announced {
                workspace.give_up(asset_id);
            }
            let outcome = ImportOutcome::LeftInPlace(*reason);
            record.skipped(path, decided.seen(path), &outcome);
            outcomes.push((path.clone(), outcome));
            continue;
        }
        // A Move source is never deleted on the local commit: until the server holds the asset
        // it may be the only other copy (invariant 7). The caller releases it through
        // `Workspace::release_move_source` once the server's custody clears the gate, using the
        // asset id each `Imported` outcome carries.
        let (album_id, new_album) = match photo {
            Some((_, album_id)) => (album_id, None),
            None => match album_of_rejoined(workspace, candidate, rejoined) {
                Some(album_id) => (album_id, None),
                None => destinations.of(candidate),
            },
        };
        let opts = SignedImportOptions {
            move_source,
            defer_source_release: true,
            stack: membership,
            attached_to: photo.map(|(id, _)| id),
            enrichment,
            staged_copy: copies.are_staged(),
            cull: cull_of(config, photo.is_some()),
            hidden: false,
            new_album,
            previews: config.previews,
        };

        // Recorded first, under the id the asset gets, so a kill at any point can be settled.
        let group = if relocates {
            GroupText::of(
                whole,
                |path| decided.seen(path),
                |path| rejoined.asset(path),
            )
        } else {
            None
        };
        if let Err(e) = record.importing(path, decided.seen(path), asset_id, group) {
            tracing::error!(path = %path.display(), error = %e, "import: a file could not be recorded, so it is not imported");
            if is_announced {
                workspace.give_up(asset_id);
            }
            outcomes.push((
                path.clone(),
                ImportOutcome::CorruptUnreadable(unrecorded(workspace.root(), &e)),
            ));
            let next = seen_size(&decided, path);
            if let Some(found) = volume_trouble(workspace.root(), &e.to_string(), next) {
                outcomes.pop();
                *stopped = Some(found.into());
                break;
            }
            continue;
        }

        match workspace.import_read_asset(asset_id, album_id, path, &opts, read, is_announced) {
            Ok(receipt) => {
                decider.made(asset_id);
                if receipt.flushed {
                    let hash = workspace.asset(&asset_id).map(|a| a.sidecar.hash);
                    record.imported(asset_id, hash);
                } else {
                    record.leave_open();
                }
                copies.imported(decision, path, receipt.asset_id);
                held.imported(path, receipt.asset_id);
                if role != MemberRole::Sidecar {
                    imported.push((receipt.asset_id.to_string(), role));
                }
                outcomes.push((
                    path.clone(),
                    ImportOutcome::Imported {
                        asset_id: receipt.asset_id,
                        derivatives: receipt.derivatives,
                        deferred_formats: receipt.deferred_formats,
                        preview_to_make: receipt.preview_to_make,
                        pictures_not_written: receipt.pictures_not_written,
                        not_decoded: receipt.not_decoded,
                        left_out: receipt.left_out,
                        capture_source: photo.is_none().then_some(receipt.capture_source),
                        // A relocated file is the source itself. A staged one has no attributes of
                        // anybody's.
                        attributes: if relocates || copies.are_staged() {
                            Vec::new()
                        } else {
                            attributes::names_at(path)
                        },
                    },
                ));
            }
            Err(e) => {
                match &e {
                    // Where the file is, or that it is there for good, is for the next open to settle.
                    LifecycleError::NotPutBack(_)
                    | LifecycleError::OriginalNotSeen { .. }
                    | LifecycleError::PutBackUnfinished { .. } => {
                        record.leave_open();
                    }
                    LifecycleError::LeftInPlace { reason, .. } => record.left(asset_id, *reason),
                    _ if workspace.may_be_kept(&asset_id) => record.leave_open(),
                    _ => record.failed(asset_id, e.to_string()),
                }
                if workspace.asset(&asset_id).is_some() {
                    // Its files are in the library, so what follows takes it for imported.
                    decider.made(asset_id);
                    copies.imported(decision, path, asset_id);
                    held.imported(path, asset_id);
                }
                let next = seen_size(&decided, path);
                *stopped = trouble_behind(&e, workspace.root(), next).map(Into::into);
                // Told once, as why the run stopped. The next run takes the file. Where a file that
                // was moved is, is told all the same.
                let is_moved = matches!(
                    e,
                    LifecycleError::NotPutBack(_)
                        | LifecycleError::OriginalNotSeen { .. }
                        | LifecycleError::PutBackUnfinished { .. }
                );
                if stopped.is_none() || is_moved {
                    outcomes.push((path.clone(), import_error_outcome(workspace.root(), &e)));
                }
                if stopped.is_some() {
                    break;
                }
                // Kept with the place in the stack that it was signed with, so the next file does not
                // get the same one, in its register or in the index.
                if role != MemberRole::Sidecar && workspace.asset(&asset_id).is_some() {
                    imported.push((asset_id.to_string(), role));
                }
            }
        }
    }

    if let Some((stack_id, _)) = stack
        && !imported.is_empty()
    {
        persist_stack(workspace, candidate, &stack_id.to_string(), &imported)?;
    }
    if stack.is_none() {
        join_held_members(workspace, candidate, &mut held, &imported)?;
    }
    not_joined.append(&mut held.not_joined);

    Ok(outcomes)
}

/// The album of what an earlier run relocated of `candidate`. The rest goes there too, because a
/// stack does not span two albums.
fn album_of_rejoined(
    workspace: &Workspace,
    candidate: &ImportCandidate,
    rejoined: &Rejoined,
) -> Option<Uuid> {
    let mut assets = candidate.members.iter();
    let asset = assets.find_map(|(path, _)| rejoined.asset(path))?;
    Some(workspace.asset(&asset)?.album_id)
}

/// The culling flag a file starts with. One that is attached to a photo is not culled for itself.
pub(crate) fn cull_of(config: &ImportConfig, attached: bool) -> CullFlag {
    if attached {
        CullFlag::Neutral
    } else {
        config.cull
    }
}

/// Why a file whose line in the run's record could not be written is not imported.
pub(crate) fn unrecorded(root: &Path, error: &std::io::Error) -> String {
    let error = elsewhere_full(root, &error.to_string(), 0).unwrap_or_else(|| error.to_string());
    format!("not imported: the record of this import could not be written: {error}")
}

/// Map a signed-import failure to a per-file outcome. Permission errors surface distinctly; the
/// rest — including the "should never happen" self-verify failures — report as unreadable.
fn import_error_outcome(root: &Path, e: &LifecycleError) -> ImportOutcome {
    match e {
        LifecycleError::SourceChanged(_) => return ImportOutcome::ChangedSincePlan,
        LifecycleError::LeftInPlace { reason, .. } => return ImportOutcome::LeftInPlace(*reason),
        LifecycleError::NotPutBack(stranded) => return ImportOutcome::NotPutBack(stranded.clone()),
        _ => {}
    }
    let msg = e.to_string();
    let msg = elsewhere_full(root, &msg, 0).unwrap_or(msg);
    if msg.contains("permission") {
        ImportOutcome::PermissionDenied(msg)
    } else {
        ImportOutcome::CorruptUnreadable(msg)
    }
}
