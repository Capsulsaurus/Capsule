//! Putting a group together again that a relocating run was cut in (SSoT: import/pipeline §
//! Relocating).
//!
//! A run that copies leaves every source, so the next scan finds a pair as it was and joins the new
//! file to the asset of the other. A file that was relocated is not there to be found. The record of
//! its run says what it was with, so here it is put back into the candidate, as a file that the
//! library holds. The files are then stacked and attached as after any other import that took a part.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use capsule_core::domain::MemberRole;
use capsule_core::import::scan::ImportCandidate;
use uuid::Uuid;

use crate::import::planner::{ImportActionPlan, ImportDecision};
use crate::import::record::{ImportRecords, PartedGroup, SeenSource, recorded_path};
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

/// `plan` with each group whole again that an earlier relocating run took a part of.
///
/// Only a file that is unchanged since then is joined, and only to an asset that `workspace` still
/// has and shows. Records that cannot be read join nothing: the files are then imported by
/// themselves.
pub(crate) fn rejoin<'p>(
    plan: &'p ImportActionPlan,
    workspace: &Workspace,
) -> (Cow<'p, ImportActionPlan>, Rejoined) {
    let nothing = || (Cow::Borrowed(plan), Rejoined::default());
    let groups = match ImportRecords::of(workspace.root()).parted_groups() {
        Ok(groups) if groups.is_empty() => return nothing(),
        Ok(groups) => groups,
        Err(error) => {
            tracing::warn!(%error, "import: the records could not be listed; no cut group is joined");
            return nothing();
        }
    };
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
        let Some(candidate) = join(&groups[at], &of, &present, workspace, &mut rejoined) else {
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
    let plan = ImportActionPlan {
        actions: actions.collect(),
        counts: plan.counts.clone(),
        notes: plan.notes.clone(),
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
    group: &PartedGroup,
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
    let mut has_primary = false;
    for (_, role) in &mut members {
        if *role == MemberRole::Primary && std::mem::replace(&mut has_primary, true) {
            *role = MemberRole::Alternate;
        }
    }
    members.sort_by_key(|(_, role)| *role == MemberRole::Sidecar);
    rejoined.0.extend(gone);
    Some(ImportCandidate {
        source_paths: members.iter().map(|(path, _)| path.clone()).collect(),
        stack_type: group.stack_type,
        members,
        ..parts[0].clone()
    })
}
