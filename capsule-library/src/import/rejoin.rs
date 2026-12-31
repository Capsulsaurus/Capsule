//! Putting a group together again that a relocating run was cut in (SSoT: import/pipeline §
//! Relocating).
//!
//! A run that copies leaves every source, so the next scan finds a pair as it was and joins the new
//! file to the asset of the other. A file that was relocated is not there to be found. The record of
//! its run says what it was with, so here it is put back into the candidate, as a file that the
//! library holds. The files are then stacked and attached as after any other import that took a part.
//!
//! A second cut can come after the last file of the group and before its stack is written. No file is
//! left in the source then that a scan could find, so such a group is joined from the record alone.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use capsule_core::domain::{MemberRole, StackType};
use capsule_core::import::group::keep_one_primary;
use capsule_core::import::scan::ImportCandidate;
use capsule_core::metadata::AssetType;
use uuid::Uuid;

use crate::import::executor::{ExecError, join_as_recorded};
use crate::import::folders::FolderAlbums;
use crate::import::planner::{HeldMember, Holder, ImportActionPlan, ImportDecision, import_order};
use crate::import::progress::NotJoined;
use crate::import::record::{ImportRecords, ReadRecords, RecordedGroup, SeenSource, recorded_path};
use crate::lifecycle::Workspace;

/// The files of a plan that are in the library already and no longer where their paths say. Nothing
/// reads them, and no report counts them.
#[derive(Debug, Default)]
pub(crate) struct Rejoined(HashMap<PathBuf, (Uuid, SeenSource)>);

impl Rejoined {
    /// What is known of the file that was at `path`, if it is one of these.
    pub(crate) fn seen(&self, path: &Path) -> Option<SeenSource> {
        self.0.get(path).map(|(_, seen)| *seen)
    }

    /// The asset it is.
    pub(crate) fn asset(&self, path: &Path) -> Option<Uuid> {
        self.0.get(path).map(|(id, _)| *id)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}

/// The groups in the import records of `workspace`. None when they cannot be listed: the files are then
/// imported by themselves.
pub(crate) fn recorded_groups(workspace: &Workspace) -> Vec<RecordedGroup> {
    let groups = ImportRecords::of(workspace.root()).groups();
    groups.unwrap_or_else(|error| {
        tracing::warn!(%error, "import: the records could not be listed; no cut group is joined");
        Vec::new()
    })
}

/// `plan` with each of `groups` whole again that an earlier relocating run took a part of.
///
/// Only a file that is unchanged since then is joined, and only to an asset that `workspace` still
/// has and shows. With `folders` the order is settled again, now that these are groups.
pub(crate) fn rejoin<'p>(
    plan: &'p ImportActionPlan,
    workspace: &Workspace,
    groups: &[RecordedGroup],
    folders: Option<&FolderAlbums>,
) -> (Cow<'p, ImportActionPlan>, Rejoined) {
    let nothing = || (Cow::Borrowed(plan), Rejoined::default());
    let groups: Vec<&RecordedGroup> = groups.iter().filter(|group| group.is_parted()).collect();
    if groups.is_empty() {
        return nothing();
    }
    // Of two runs that took a part of a group, the later knows of both.
    let mut group_of: HashMap<&Path, (usize, usize)> = HashMap::new();
    for (at, group) in groups.iter().enumerate() {
        let members = group.members.iter().enumerate();
        group_of.extend(members.map(|(n, member)| (member.path.as_path(), (at, n))));
    }
    let mut parts: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut present = HashSet::new();
    for (index, (candidate, _)) in plan.actions.iter().enumerate() {
        let mut part_of = None;
        for (path, _) in &candidate.members {
            let recorded = recorded_path(path);
            let found = group_of
                .get(recorded.as_path())
                .filter(|(at, n)| groups[*at].members[*n].is_still(plan.seen(path).stat));
            part_of = part_of.or(found.map(|(at, _)| *at));
            present.insert(recorded);
        }
        if let Some(at) = part_of {
            parts.entry(at).or_default().push(index);
        }
    }

    let mut rejoined = Rejoined::default();
    let mut whole: HashMap<usize, ImportCandidate> = HashMap::new();
    let mut merged: HashSet<usize> = HashSet::new();
    for (at, indices) in parts {
        let of: Vec<&ImportCandidate> = indices.iter().map(|i| &plan.actions[*i].0).collect();
        let Some(candidate) = join(groups[at], &of, &present, workspace, &mut rejoined) else {
            continue;
        };
        merged.extend(&indices);
        whole.insert(indices[0], candidate);
    }
    if whole.is_empty() {
        return nothing();
    }
    tracing::info!(
        groups = whole.len(),
        relocated = rejoined.len(),
        "import: files are joined to those that an earlier run relocated"
    );
    let actions = plan
        .actions
        .iter()
        .enumerate()
        .filter_map(|(index, action)| match whole.remove(&index) {
            Some(candidate) => Some((candidate, ImportDecision::Undecided)),
            None if merged.contains(&index) => None,
            None => Some(action.clone()),
        });
    let mut actions: Vec<_> = actions.collect();
    // The plan did not know these for groups, so a copy of a file of one could come before it.
    if folders.is_some() {
        let candidates: Vec<&ImportCandidate> = actions.iter().map(|(it, _)| it).collect();
        let order = import_order(&candidates, &plan.seen, folders);
        actions = order.into_iter().map(|at| actions[at].clone()).collect();
    }
    let plan = ImportActionPlan {
        actions,
        counts: plan.counts.clone(),
        notes: plan.notes.clone(),
        lost: plan.lost.clone(),
        unfit: plan.unfit.clone(),
        suspects: plan.suspects.clone(),
        looked: plan.looked.clone(),
        seen: plan.seen.clone(),
        roots: plan.roots.clone(),
        unread: plan.unread.clone(),
        streaming_recommended: plan.streaming_recommended,
        album: plan.album.clone(),
    };
    (Cow::Owned(plan), rejoined)
}

/// The candidate of `group`, of which `parts` were found and the rest is in the library. `None` when
/// nothing of it is there to be joined.
fn join(
    group: &RecordedGroup,
    parts: &[&ImportCandidate],
    present: &HashSet<PathBuf>,
    workspace: &Workspace,
    rejoined: &mut Rejoined,
) -> Option<ImportCandidate> {
    let found: Vec<(PathBuf, &PathBuf, MemberRole)> = parts
        .iter()
        .flat_map(|part| &part.members)
        .map(|(path, role)| (recorded_path(path), path, *role))
        .collect();
    let mut members: Vec<(PathBuf, MemberRole)> = Vec::new();
    let mut gone = Vec::new();
    for member in &group.members {
        if let Some((_, path, _)) = found.iter().find(|(at, ..)| *at == member.path) {
            members.push(((*path).clone(), member.role));
            continue;
        }
        let asset = member
            .asset_id
            .filter(|id| !workspace.is_trashed(id) && !present.contains(&member.path))
            .and_then(|id| workspace.asset(&id));
        let Some(asset) = asset else {
            continue;
        };
        // Named as the files that were found, since a sidecar goes by the name beside it.
        let beside = found.iter().find_map(|(at, path, _)| {
            (at.parent() == member.path.parent())
                .then(|| path.with_file_name(member.path.file_name().unwrap_or_default()))
        });
        let path = beside.unwrap_or_else(|| member.path.clone());
        let seen = SeenSource {
            stat: None,
            hash: Some(asset.sidecar.hash),
            only_zeros: false,
            damage: None,
        };
        members.push((path.clone(), member.role));
        gone.push((path, (asset.asset_id, seen)));
    }
    if gone.is_empty() {
        return None;
    }
    for (_, path, role) in &found {
        if !members.iter().any(|(member, _)| member == *path) {
            members.push(((*path).clone(), *role));
        }
    }
    keep_one_primary(&mut members);
    members.sort_by_key(|(_, role)| *role == MemberRole::Sidecar);
    rejoined.0.extend(gone);
    Some(ImportCandidate {
        source_paths: members.iter().map(|(path, _)| path.clone()).collect(),
        stack_type: group.stack_type,
        members,
        ..parts[0].clone()
    })
}

/// Files that one import took as one photo, such as a RAW and its JPEG, and that are in the library
/// without their stack, so that each is shown by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApartGroup {
    stack_type: StackType,
    members: Vec<ApartMember>,
}

/// One file of an [`ApartGroup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApartMember {
    /// The asset it is.
    pub asset_id: Uuid,
    /// Where it was when it was imported.
    pub path: PathBuf,
    role: MemberRole,
}

impl ApartGroup {
    /// Its files, the attached ones left out.
    #[must_use]
    pub fn members(&self) -> &[ApartMember] {
        &self.members
    }

    /// `group`, if all its files are in `workspace` and an import would stack them now.
    ///
    /// Nobody may have taken one of them out of a stack. Where one is in a stack already, as with an
    /// edited copy that came later, the others go into that one.
    fn of(group: &RecordedGroup, workspace: &Workspace) -> Option<Self> {
        let stack_type = group.stack_type?;
        let members: Vec<ApartMember> = group
            .members
            .iter()
            .filter(|member| member.role != MemberRole::Sidecar)
            .map(|member| {
                Some(ApartMember {
                    asset_id: member.asset_id?,
                    path: member.path.clone(),
                    role: member.role,
                })
            })
            .collect::<Option<_>>()?;
        let mut albums = HashSet::new();
        let mut stacks = HashSet::new();
        let mut assets = HashSet::new();
        let mut is_one_alone = false;
        for member in &members {
            let id = member.asset_id;
            let asset = (!workspace.is_trashed(&id)).then(|| workspace.asset(&id))??;
            match asset.sidecar.stack_membership.get() {
                Some(None) => return None,
                Some(Some(membership)) => {
                    stacks.insert(membership.stack_id);
                }
                None => is_one_alone = true,
            }
            albums.insert(asset.album_id);
            assets.insert(id);
        }
        // A stack is in one album, and two files with the same bytes are one asset.
        if !is_one_alone || albums.len() > 1 || assets.len() < 2 || stacks.len() > 1 {
            return None;
        }
        Some(Self {
            stack_type,
            members,
        })
    }

    /// Stack its files, as the import that was cut would have. Returns those that could not be.
    fn join(&self, workspace: &mut Workspace) -> Result<Vec<NotJoined>, ExecError> {
        let files = || self.members.iter().map(|member| member.path.clone());
        let candidate = ImportCandidate {
            source_paths: files().collect(),
            detected_type: AssetType::Photo,
            stack_type: Some(self.stack_type),
            detection_method: None,
            detection_key: None,
            members: files()
                .zip(self.members.iter().map(|member| member.role))
                .collect(),
        };
        let held = self.members.iter().map(|member| HeldMember {
            path: member.path.clone(),
            by: Holder::Asset(member.asset_id.to_string()),
        });
        let decision = ImportDecision::SkipDuplicate {
            held: held.collect(),
        };
        join_as_recorded(workspace, &candidate, &decision)
    }
}

/// Those of `groups` whose files are all in `workspace` without their stack.
fn apart(workspace: &Workspace, groups: &[RecordedGroup]) -> Vec<ApartGroup> {
    let mut seen = HashSet::new();
    let apart = groups
        .iter()
        .filter_map(|group| ApartGroup::of(group, workspace));
    apart
        .filter(|group| {
            let mut assets: Vec<Uuid> = group.members.iter().map(|m| m.asset_id).collect();
            assets.sort_unstable();
            seen.insert(assets)
        })
        .collect()
}

/// Stack those of `groups` whose last file came in right before its run was cut. Returns the files that
/// could not be.
///
/// # Errors
///
/// The index rows of a stack could not be written.
pub(crate) fn join_apart(
    workspace: &mut Workspace,
    groups: &[RecordedGroup],
) -> Result<Vec<NotJoined>, ExecError> {
    let mut not_joined = Vec::new();
    for group in apart(workspace, groups) {
        tracing::info!(
            files = group.members.len(),
            first = %group.members[0].asset_id,
            "import: files that a cut run left without their stack are stacked"
        );
        not_joined.extend(group.join(workspace)?);
    }
    Ok(not_joined)
}

impl Workspace {
    /// The groups of files that an import that relocated them left without their stack, because it was
    /// cut or could not write it.
    ///
    /// Only such an import records what belongs together. After one that copies, the next import of
    /// the same source joins the files.
    #[must_use]
    pub fn groups_apart(&self, records: &ReadRecords) -> Vec<ApartGroup> {
        apart(self, &records.groups)
    }

    /// Stack the files of `group`. Nothing is moved or deleted.
    ///
    /// # Errors
    ///
    /// Why a file could not be put in the stack.
    pub fn join_group(&mut self, group: &ApartGroup) -> Result<(), String> {
        match group.join(self) {
            Ok(not_joined) => match not_joined.first() {
                Some(file) => Err(file.reason.clone()),
                None => Ok(()),
            },
            Err(error) => Err(error.to_string()),
        }
    }
}
