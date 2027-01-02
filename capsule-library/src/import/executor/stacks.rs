//! The files of one photo, put together: stacks, and sidecars attached to their photo.
//!
//! The member that stands for a stack is written first, so a failure part way leaves a file too many
//! visible and never one hidden behind nothing. What a person took apart stays apart, and a stack
//! never spans two albums. A file that could not join stays imported and is told of.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::Hash32;
use capsule_core::domain::{MemberRole, StackType};
use capsule_core::import::group::stands_at;
use capsule_core::import::scan::ImportCandidate;
use capsule_core::metadata::AssetType;
use capsule_core::sidecar::sidecar_v1::{StackMembership, StackRole};
use uuid::Uuid;

use super::ExecError;
use super::copies::RunCopies;
use crate::db::rows::{AssetStackRow, StackMemberRow};
use crate::import::planner::{Holder, ImportActionPlan, ImportDecision, identifies_photo};
use crate::import::progress::{JoinKind, NotJoined};
use crate::import::rejoin::Rejoined;
use crate::import::relocate::steps::{Step, reach};
use crate::lifecycle::{AssetState, LifecycleError, Workspace};

/// The photo files of a run that are in another album than a file beside them, which one stack would
/// have held otherwise. `became` says which asset has the bytes of each file, and whether this run made
/// it. A group of which the run made nothing is not told of again.
///
/// A file that was not imported is known by its bytes, since a copy may stand in for it. One that could
/// not be read is not known, so nobody learns here that a copy of it went into another album.
pub(crate) fn in_other_albums(
    workspace: &Workspace,
    plan: &ImportActionPlan,
    copies: &RunCopies<'_>,
    rejoined: &Rejoined,
    became: &HashMap<&Path, (Uuid, bool)>,
) -> Vec<NotJoined> {
    let made: HashMap<Uuid, Hash32> = became
        .values()
        .filter(|(_, is_made)| *is_made)
        .filter_map(|(id, _)| Some((*id, workspace.asset(id)?.sidecar.hash)))
        .collect();
    let by_hash: HashMap<Hash32, Uuid> = made.iter().map(|(id, hash)| (*hash, *id)).collect();
    let mut told = HashSet::new();
    let mut apart = Vec::new();
    for (candidate, _) in &plan.actions {
        let photos = candidate.members.iter();
        let photos = photos.filter(|(_, role)| *role != MemberRole::Sidecar);
        let photos: Vec<(&Path, Uuid, Uuid)> = photos
            .filter_map(|(path, _)| {
                let id = became.get(&**path).map(|(id, _)| *id);
                let id = id.or_else(|| rejoined.asset(path));
                let id = id.or_else(|| by_hash.get(&copies.hash_of(path)?).copied())?;
                let asset = workspace
                    .asset(&id)
                    .filter(|_| !workspace.is_trashed(&id))?;
                Some((&**path, id, asset.album_id))
            })
            .collect();
        let Some((first, _, album)) = photos.first() else {
            continue;
        };
        if !photos.iter().any(|(_, id, _)| made.contains_key(id)) {
            continue;
        }
        let name = |album: &Uuid| {
            let name = workspace.album_name(album);
            name.map_or_else(|| album.to_string(), |name| format!("{name:?}"))
        };
        for (path, asset_id, other) in &photos {
            if other == album || !told.insert(*asset_id) {
                continue;
            }
            tracing::warn!(path = %path.display(), %asset_id, beside = %first.display(), "import: two files of one photo are in two albums");
            apart.push(NotJoined {
                path: path.to_path_buf(),
                asset_id: *asset_id,
                kind: JoinKind::Album,
                reason: format!(
                    "it is in the album {}, and {} is in the album {}",
                    name(other),
                    first.display(),
                    name(album)
                ),
            });
        }
    }
    apart
}

/// The assets that already hold members of one candidate, as its execution learns of them. Shared
/// with the [streaming executor](crate::import::streaming).
pub(crate) struct HeldAssets {
    by_path: Vec<(PathBuf, String)>,
    /// What the other members became in this run.
    imported: Vec<(PathBuf, Uuid)>,
    /// Those of them that this run imported.
    from_run: Vec<Uuid>,
    /// Those that could not be put with the photo beside them.
    pub(crate) not_joined: Vec<NotJoined>,
}

/// Whether, and since when, a member is held.
pub(crate) enum Held {
    /// The library held it when the plan was made, so the plan has settled it.
    Library,
    /// This run imported the file it is a copy of, as the asset with this id.
    Run(Uuid),
    /// It is to be imported.
    No,
}

impl HeldAssets {
    pub(crate) fn new(decision: &ImportDecision) -> Self {
        let settled = decision.held().iter().filter_map(|h| match &h.by {
            Holder::Asset(id) => Some((h.path.clone(), id.clone())),
            Holder::EarlierFile { .. } => None,
        });
        Self {
            by_path: settled.collect(),
            imported: Vec::new(),
            from_run: Vec::new(),
            not_joined: Vec::new(),
        }
    }

    /// Whether the member `path` is held now.
    ///
    /// A copy of an earlier file is held by the asset that very file became, not by any asset with
    /// the same bytes, because many photos can have equal sidecars. That file's import may have
    /// failed, or it may have changed since the plan. Either way no copy is reported as held while
    /// the library does not have its bytes.
    pub(crate) fn find(
        &mut self,
        workspace: &Workspace,
        copies: &RunCopies<'_>,
        decision: &ImportDecision,
        path: &Path,
    ) -> Held {
        let (earlier, hash) = match decision.holder(path) {
            None => return Held::No,
            Some(Holder::Asset(_)) => return Held::Library,
            Some(Holder::EarlierFile { path, hash }) => (path, hash),
        };
        let Some(asset_id) = copies.asset_of(workspace, earlier, hash) else {
            tracing::info!(
                path = %path.display(),
                earlier = %earlier.display(),
                "import: the copy to be imported was not; importing this one in its place"
            );
            return Held::No;
        };
        tracing::debug!(
            path = %path.display(),
            earlier = %earlier.display(),
            %asset_id,
            "import: a second copy; this run has imported these bytes"
        );
        self.by_path.push((path.to_owned(), asset_id.to_string()));
        self.from_run.push(asset_id);
        Held::Run(asset_id)
    }

    /// Note that this run imported the member `path` as `asset`.
    pub(crate) fn imported(&mut self, path: &Path, asset: Uuid) {
        self.imported.push((path.to_owned(), asset));
    }

    /// Forget the held files without a byte. Nothing says that the one in the library is this one.
    fn leave_out_empty_files(&mut self, workspace: &Workspace) {
        self.by_path.retain(|(_, id)| {
            let asset = id.parse().ok().and_then(|id| workspace.asset(&id));
            asset.is_none_or(|asset| identifies_photo(MemberRole::Primary, &asset.sidecar.hash))
        });
    }

    /// The member that `asset` holds.
    fn path_of(&self, asset: &Uuid) -> Option<&Path> {
        let new = self.imported.iter().find(|(_, id)| id == asset);
        new.map(|(path, _)| path.as_path()).or_else(|| {
            let held = |id: &str| id.parse().is_ok_and(|id: Uuid| id == *asset);
            let (path, _) = self.by_path.iter().find(|(_, id)| held(id))?;
            Some(path)
        })
    }

    fn asset_of(&self, path: &Path) -> Option<Uuid> {
        let new = self.imported.iter().find(|(p, _)| p == path);
        new.map(|(_, id)| *id).or_else(|| {
            let (_, id) = self.by_path.iter().find(|(p, _)| p == path)?;
            id.parse().ok()
        })
    }

    /// The asset of the photo that the sidecar `path` is attached to, and its album. `None` for
    /// another file, and when the photo is not in the library because its import failed: the sidecar
    /// is then imported on its own, and a later run that has the photo attaches it.
    pub(crate) fn photo_of(
        &self,
        workspace: &Workspace,
        candidate: &ImportCandidate,
        path: &Path,
    ) -> Option<(Uuid, Uuid)> {
        let photo = workspace.asset(&self.asset_of(candidate.photo_of(path)?)?)?;
        photo
            .sidecar
            .photo()
            .is_none()
            .then_some((photo.asset_id, photo.album_id))
    }

    /// Attach the held sidecar `path` to its photo, when it was imported before that one and stands
    /// for itself so far. One that cannot be attached stays as it is and is [told of](Self::not_joined).
    pub(crate) fn attach(
        &mut self,
        workspace: &mut Workspace,
        candidate: &ImportCandidate,
        path: &Path,
    ) {
        let Some((photo, _)) = self.photo_of(workspace, candidate, path) else {
            return;
        };
        let Some(asset_id) = self.asset_of(path) else {
            return;
        };
        let stands_alone = |ws: &Workspace| {
            ws.asset(&asset_id)
                .is_some_and(|file| file.sidecar.photo().is_none())
        };
        if !stands_alone(workspace) || workspace.is_trashed(&asset_id) {
            return;
        }
        match workspace.set_attachment(&asset_id, Some(photo)) {
            Ok(()) => {
                tracing::info!(%asset_id, %photo, "import: a file that came before its photo is attached to it");
            }
            // As in two albums, where a file is never attached.
            Err(error @ LifecycleError::NotAttachable { .. }) => {
                tracing::info!(%asset_id, %photo, %error, "import: a file is not of the photo beside it; it stays imported on its own");
            }
            // Its signed files say so, and the next edit, import or open writes the row.
            Err(error) if !stands_alone(workspace) => {
                tracing::warn!(%asset_id, %photo, %error, "import: a file is attached to its photo, and the index did not take it yet");
            }
            Err(error) => {
                tracing::warn!(%asset_id, %photo, %error, "import: a file could not be attached to its photo; it stays imported on its own");
                self.not_joined.push(NotJoined {
                    path: path.to_owned(),
                    asset_id,
                    kind: JoinKind::Photo,
                    reason: error.to_string(),
                });
            }
        }
    }
}

/// Put the files of `candidate` together, all of which the library holds, where an earlier run could
/// not: its files are then assets of their own that were never attached or stacked. What a person took
/// apart stays apart, and so does an empty file, which may be of another photo: its bytes are those of
/// every file that a failed copy left. Returns those that still cannot be.
///
/// # Errors
///
/// The index rows of a stack could not be written.
pub(crate) fn join_again(
    workspace: &mut Workspace,
    candidate: &ImportCandidate,
    decision: &ImportDecision,
) -> Result<Vec<NotJoined>, ExecError> {
    if candidate.members.len() < 2 {
        return Ok(Vec::new());
    }
    let mut held = HeldAssets::new(decision);
    for (path, role) in &candidate.members {
        let was_never_attached = |id: Uuid| {
            let file = workspace.asset(&id);
            file.is_some_and(|file| file.sidecar.attached_to.get().is_none())
        };
        let photo = held.photo_of(workspace, candidate, path);
        if *role == MemberRole::Sidecar
            && photo.is_some_and(|(photo, _)| !workspace.is_trashed(&photo))
            && held.asset_of(path).is_some_and(was_never_attached)
        {
            held.attach(workspace, candidate, path);
        }
    }

    held.leave_out_empty_files(workspace);
    stack_held(workspace, candidate, &mut held)?;
    Ok(held.not_joined)
}

/// Stack the files of `candidate`, all of which the library holds, unless a person took one out of a
/// stack.
///
/// # Errors
///
/// The index rows of a stack could not be written.
fn stack_held(
    workspace: &mut Workspace,
    candidate: &ImportCandidate,
    held: &mut HeldAssets,
) -> Result<(), ExecError> {
    let Some(stack_type) = candidate.stack_type else {
        return Ok(());
    };
    let members: Vec<&AssetState> = candidate
        .members
        .iter()
        .filter(|(_, role)| *role != MemberRole::Sidecar)
        .filter_map(|(path, _)| workspace.asset(&held.asset_of(path)?))
        .filter(|asset| !workspace.is_trashed(&asset.asset_id))
        .collect();
    let membership = |asset: &&AssetState| asset.sidecar.stack_membership.get().cloned();
    let was_taken_out = members.iter().any(|asset| membership(asset) == Some(None));
    if was_taken_out || members.iter().all(|asset| membership(asset).is_some()) {
        return Ok(());
    }
    let albums: std::collections::BTreeSet<Uuid> =
        members.iter().map(|asset| asset.album_id).collect();
    for album_id in albums {
        join_in_album(workspace, candidate, stack_type, held, album_id, &[])?;
    }
    Ok(())
}

/// Stack the files of `candidate`, which a record names as the assets of `decision`. Returns those that
/// could not be.
///
/// # Errors
///
/// The index rows of a stack could not be written.
pub(crate) fn join_as_recorded(
    workspace: &mut Workspace,
    candidate: &ImportCandidate,
    decision: &ImportDecision,
) -> Result<Vec<NotJoined>, ExecError> {
    let mut held = HeldAssets::new(decision);
    stack_held(workspace, candidate, &mut held)?;
    Ok(held.not_joined)
}

/// The stack an import mints for `candidate`: one per multi-file candidate none of whose members
/// is held. Where some are, the new members import standalone, so each is visible whatever
/// happens next, and [`join_held_members`] stacks them afterwards.
pub(crate) fn new_stack(
    candidate: &ImportCandidate,
    decision: &ImportDecision,
) -> Option<(Uuid, StackType)> {
    candidate
        .stack_type
        .filter(|_| decision.held().is_empty())
        .map(|st| (Uuid::now_v7(), st))
}

/// Put `edited` into the stack of `photo`, or both into a new one that `photo` stands for. Nothing is
/// written when they are in one already, and nothing when each is in a stack of its own.
///
/// # Errors
///
/// The record of one of them or the index rows of the stack could not be written.
pub(crate) fn stack_with(
    workspace: &mut Workspace,
    photo: Uuid,
    edited: Uuid,
) -> Result<(), ExecError> {
    let members = [
        (PathBuf::from("photo"), MemberRole::Primary, photo),
        (PathBuf::from("edited"), MemberRole::Processed, edited),
    ];
    let candidate = ImportCandidate {
        source_paths: members.iter().map(|(path, ..)| path.clone()).collect(),
        detected_type: AssetType::Photo,
        stack_type: Some(StackType::Custom),
        detection_method: None,
        detection_key: None,
        members: members
            .iter()
            .map(|(path, role, _)| (path.clone(), *role))
            .collect(),
    };
    let mut held = HeldAssets {
        by_path: members
            .iter()
            .map(|(path, _, id)| (path.clone(), id.to_string()))
            .collect(),
        imported: Vec::new(),
        from_run: vec![photo],
        not_joined: Vec::new(),
    };
    join_held_members(workspace, &candidate, &mut held, &[])?;
    held.not_joined
        .pop()
        .map_or(Ok(()), |apart| Err(apart.reason.into()))
}

/// Stack the members just `imported` with the members of `candidate` that were already `held`.
/// Where this run imported those too, from other folders, they are stacked although nothing is new.
/// With folders as albums, that may be in another album than the one `candidate` goes into, so each
/// album this run put a member in gets its own stack.
///
/// The held members' own stack is joined when they are in one; otherwise a stack is formed of
/// them all. Only live members of one album take part, because a stack never spans
/// two albums. A sidecar is attached to its photo and in no stack. An empty file that is in a stack
/// does not take part either: the same bytes stand beside many photos, and must not put one photo
/// behind another. The representative's register is written first, so a failure part way leaves a
/// member too visible, never hidden behind nothing. After a refused write the files that are not in
/// the stack stay imported and are told of in `held`.
///
/// # Errors
///
/// The index rows of the stack could not be written.
pub(crate) fn join_held_members(
    workspace: &mut Workspace,
    candidate: &ImportCandidate,
    held: &mut HeldAssets,
    imported: &[(String, MemberRole)],
) -> Result<(), ExecError> {
    let Some(stack_type) = candidate.stack_type else {
        return Ok(());
    };
    // Only a sidecar was new. What it lies beside is then joined as if nothing was.
    if imported.is_empty() && held.from_run.is_empty() {
        held.leave_out_empty_files(workspace);
        return stack_held(workspace, candidate, held);
    }
    let imported: Vec<(Uuid, MemberRole)> = imported
        .iter()
        .filter_map(|(id, role)| Some((Uuid::parse_str(id).ok()?, *role)))
        .collect();
    let albums: std::collections::BTreeSet<Uuid> = imported
        .iter()
        .map(|(id, _)| id)
        .chain(&held.from_run)
        .filter_map(|id| Some(workspace.asset(id)?.album_id))
        .collect();
    for album_id in albums {
        join_in_album(workspace, candidate, stack_type, held, album_id, &imported)?;
    }
    Ok(())
}

/// [`join_held_members`] for the members that are in `album_id`.
fn join_in_album(
    workspace: &mut Workspace,
    candidate: &ImportCandidate,
    stack_type: StackType,
    held: &mut HeldAssets,
    album_id: Uuid,
    imported: &[(Uuid, MemberRole)],
) -> Result<(), ExecError> {
    let membership_of = |ws: &Workspace, id: &Uuid| {
        ws.asset(id)
            .and_then(|a| a.sidecar.stack_membership.get())
            .and_then(Option::as_ref)
            .cloned()
    };
    // The held members that can take part, then the new ones, each asset once.
    let mut seen = std::collections::HashSet::new();
    let members: Vec<(Uuid, MemberRole)> = candidate
        .members
        .iter()
        .filter_map(|(path, role)| {
            let (_, id) = held.by_path.iter().find(|(held, _)| held == path)?;
            let id = Uuid::parse_str(id).ok()?;
            let asset = workspace
                .asset(&id)
                .filter(|_| *role != MemberRole::Sidecar)?;
            let says_which_photo = identifies_photo(*role, &asset.sidecar.hash);
            (asset.album_id == album_id
                && !workspace.is_trashed(&id)
                && (says_which_photo || membership_of(workspace, &id).is_none()))
            .then_some((id, *role))
        })
        .chain(imported.iter().copied().filter(|(id, _)| {
            workspace
                .asset(id)
                .is_some_and(|asset| asset.album_id == album_id)
        }))
        .filter(|(id, _)| seen.insert(*id))
        .collect();
    // Copies of a stack that is whole leave nothing to write. What follows reads every asset of the
    // library, which a backup folder of pairs must not do for each of them.
    if members
        .iter()
        .all(|(id, _)| membership_of(workspace, id).is_some())
    {
        return Ok(());
    }
    let existing: std::collections::BTreeSet<Uuid> = members
        .iter()
        .filter_map(|(id, _)| membership_of(workspace, id).map(|m| m.stack_id))
        .collect();
    if members.len() < 2 || existing.len() > 1 {
        tracing::info!(
            members = members.len(),
            stacks = existing.len(),
            "import: the new files stay outside a stack; the held ones offer no single one to join"
        );
        return Ok(());
    }

    let joins = existing.first().copied();
    let stack_id = joins.unwrap_or_else(Uuid::now_v7);
    let standing: Vec<(Uuid, StackMembership)> = match joins {
        Some(stack) => workspace
            .asset_ids()
            .into_iter()
            .filter(|id| !workspace.is_trashed(id))
            .filter_map(|id| Some((id, membership_of(workspace, &id)?)))
            .filter(|(_, m)| m.stack_id == stack)
            .collect(),
        None => Vec::new(),
    };
    let primaries: Vec<Uuid> = standing
        .iter()
        .filter(|(_, m)| m.role == StackRole::Primary)
        .map(|(id, _)| *id)
        .collect();
    let next_index = match joins {
        Some(stack) => next_member_index(workspace, stack)?,
        None => 0,
    };
    let mut writes: Vec<(Uuid, MemberRole)> = members
        .iter()
        .filter(|(id, _)| membership_of(workspace, id).is_none())
        .copied()
        .collect();
    // The representative first: the declared primary, else a held member.
    writes.sort_by_key(|(_, role)| *role != MemberRole::Primary);

    // One import of them all would have let the declared primary stand for the stack.
    let takes_over = writes
        .first()
        .filter(|(_, role)| *role == MemberRole::Primary && !primaries.is_empty())
        .filter(|_| standing.iter().all(|(_, m)| m.stack_type == stack_type))
        .is_some_and(|(id, _)| {
            primaries.iter().all(|before| {
                let beside = members.iter().any(|(member, _)| member == before);
                beside || (stack_type == StackType::RawJpeg && comes_before(workspace, id, before))
            })
        });

    let mut joined = Vec::new();
    for (offset, (id, role)) in writes.iter().enumerate() {
        let role = if offset == 0 && (primaries.is_empty() || takes_over) {
            MemberRole::Primary
        } else if *role == MemberRole::Primary {
            MemberRole::Alternate
        } else {
            *role
        };
        let membership = stack_membership(Some((stack_id, stack_type)), role, next_index + offset);
        let written = reach(Step::Join)
            .map_err(|error| LifecycleError::Io(error.to_string()))
            .and_then(|()| match membership {
                Some(membership) if offset == 0 && takes_over => {
                    workspace.stand_for_stack(id, membership, &primaries)
                }
                membership => workspace.set_stack_membership(id, membership),
            });
        if let Err(e) = written {
            tracing::warn!(
                asset_id = %id,
                stack_id = %stack_id,
                error = %e,
                "import: a file could not join the stack of the file beside it; it stays imported"
            );
            let reason = e.to_string();
            let apart = writes[offset..].iter().filter_map(|(id, _)| {
                Some(NotJoined {
                    path: held.path_of(id)?.to_owned(),
                    asset_id: *id,
                    kind: JoinKind::Stack,
                    reason: reason.clone(),
                })
            });
            let apart: Vec<NotJoined> = apart.collect();
            held.not_joined.extend(apart);
            break;
        }
        joined.push((id.to_string(), role));
    }
    if joined.is_empty() {
        return Ok(());
    }
    if joins.is_some() {
        let primary = joined.first().filter(|_| takes_over).map(|(id, _)| &**id);
        persist_members(
            workspace,
            &stack_id.to_string(),
            next_index,
            &joined,
            primary,
        )?;
    } else {
        persist_stack(workspace, candidate, &stack_id.to_string(), &joined)?;
    }
    tracing::info!(
        stack_id = %stack_id,
        joined = joined.len(),
        existing = joins.is_some(),
        takes_over,
        "import: new files stacked with the members the library already held"
    );
    Ok(())
}

/// Whether the photo `id` stands for a RAW rather than the photo `other` does, by their names.
fn comes_before(workspace: &Workspace, id: &Uuid, other: &Uuid) -> bool {
    let name = |id: &Uuid| {
        let asset = workspace.asset(id)?;
        Some(PathBuf::from(asset.sidecar.original_filename.as_ref()?))
    };
    let (Some(name), Some(other)) = (name(id), name(other)) else {
        return false;
    };
    stands_at(&name) < stands_at(&other)
}

/// The first index no member of `stack` has, those in the trash included: a trashed member keeps
/// its register and its row, and takes its place again when it is restored.
fn next_member_index(workspace: &Workspace, stack: Uuid) -> Result<usize, ExecError> {
    let registered = workspace.asset_ids().into_iter().filter_map(|id| {
        let membership = workspace.asset(&id)?.sidecar.stack_membership.get()?;
        let membership = membership.as_ref().filter(|m| m.stack_id == stack)?;
        membership.member_index.map(|index| index as usize)
    });
    let rows = workspace.db().list_stack_members(&stack.to_string())?;
    let indexed = rows
        .iter()
        .filter_map(|row| usize::try_from(row.sequence_order).ok());
    Ok(registered.chain(indexed).max().map_or(0, |index| index + 1))
}

/// Persist the `asset_stacks` row + its members once the member assets exist in the index.
/// Shared with the [streaming executor](crate::import::streaming), which groups multi-file
/// candidates the same way.
pub(crate) fn persist_stack(
    workspace: &Workspace,
    candidate: &ImportCandidate,
    stack_id: &str,
    imported: &[(String, MemberRole)],
) -> Result<(), ExecError> {
    let now = now_secs();
    let primary_uuid = imported
        .iter()
        .find(|(_, r)| *r == MemberRole::Primary)
        .or_else(|| imported.first())
        .map_or_default(|(u, _)| u.clone());

    let stack_row = AssetStackRow {
        id: stack_id.to_string(),
        stack_type: candidate.stack_type.map_or_else(
            || "custom".to_string(),
            |st| format!("{st:?}").to_lowercase(),
        ),
        primary_asset_id: primary_uuid.clone(),
        cover_asset_id: Some(primary_uuid),
        is_collapsed: true,
        is_auto_generated: true,
        created_at: now,
        modified_at: now,
    };
    // One scope: a stack row is never left without its members (or the reverse). Inside a
    // bulk batch it is a savepoint, so a failure here rolls back only the stack, never the
    // member rows already indexed.
    let db = workspace.db();
    db.with_transaction(|| {
        // Where the index refused a row, a held photo that joined has had the stack written already
        // (`Workspace::settle_index`).
        db.delete_stack(stack_id)?;
        db.insert_stack(&stack_row)?;
        insert_members(workspace, stack_id, 0, imported, now)
    })?;
    tracing::debug!(
        stack_id,
        members = imported.len(),
        "import: stack rows written"
    );
    Ok(())
}

/// Add the index rows of `members` to a stack that is already indexed, numbered from `first`, and let
/// `primary` stand for it if one of them does.
fn persist_members(
    workspace: &Workspace,
    stack_id: &str,
    first: usize,
    members: &[(String, MemberRole)],
    primary: Option<&str>,
) -> Result<(), ExecError> {
    let now = now_secs();
    let db = workspace.db();
    db.with_transaction(|| {
        insert_members(workspace, stack_id, first, members, now)?;
        primary.map_or(Ok(()), |id| db.update_stack_primary(stack_id, id))
    })?;
    Ok(())
}

fn insert_members(
    workspace: &Workspace,
    stack_id: &str,
    first: usize,
    members: &[(String, MemberRole)],
    now: i64,
) -> Result<(), rusqlite::Error> {
    for (seq, (uuid, role)) in (first..).zip(members) {
        workspace.db().insert_stack_member(&StackMemberRow {
            id: format!("{stack_id}#{seq}"),
            stack_id: stack_id.to_string(),
            asset_id: uuid.clone(),
            sequence_order: seq as i64,
            member_role: role_str(*role).to_string(),
            created_at: now,
        })?;
    }
    Ok(())
}

/// What the next file of a candidate is in its stack, after the members `imported`. The first that gets
/// into the library stands for the stack, and no other: a member behind a file that could not be
/// imported would be shown nowhere.
pub(crate) fn role_in_stack(
    is_stacked: bool,
    declared: MemberRole,
    imported: &[(String, MemberRole)],
) -> MemberRole {
    match declared {
        MemberRole::Sidecar => MemberRole::Sidecar,
        _ if is_stacked && imported.is_empty() => MemberRole::Primary,
        MemberRole::Primary if is_stacked => MemberRole::Alternate,
        role => role,
    }
}

/// The signed [`StackMembership`] one member of a multi-file candidate carries, or
/// `None` for a standalone candidate. The index shows the member whose role is primary.
pub(crate) fn stack_membership(
    stack: Option<(Uuid, StackType)>,
    role: MemberRole,
    seq: usize,
) -> Option<StackMembership> {
    // A sidecar is attached to its photo, and is in no stack.
    let (stack_id, stack_type) = stack.filter(|_| role != MemberRole::Sidecar)?;
    Some(StackMembership {
        stack_id,
        stack_type,
        role: stack_role(role),
        member_index: Some(seq as u32),
        unknown: Default::default(),
    })
}

/// Narrow the importer's [`MemberRole`] onto the sidecar's closed [`StackRole`]. The register
/// records only what a *view* needs — which member represents the stack, and which are proxies
/// — so every other role collapses to an ordinary member. The full role stays in the
/// `stack_members` index row.
fn stack_role(r: MemberRole) -> StackRole {
    match r {
        MemberRole::Primary => StackRole::Primary,
        MemberRole::Proxy => StackRole::Proxy,
        _ => StackRole::Member,
    }
}

fn role_str(r: MemberRole) -> &'static str {
    match r {
        MemberRole::Primary => "primary",
        MemberRole::Raw => "raw",
        MemberRole::Video => "video",
        MemberRole::Audio => "audio",
        MemberRole::DepthMap => "depth_map",
        MemberRole::Processed => "processed",
        MemberRole::Source => "source",
        MemberRole::Alternate => "alternate",
        MemberRole::Sidecar => "sidecar",
        MemberRole::Proxy => "proxy",
        MemberRole::Master => "master",
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
