//! What is left in the library of the photo that a source file is a copy of (SSoT: import/pipeline
//! § Plan & Confirm).
//!
//! A row of the index says that the library had the bytes, not that it has them. A file is called a
//! copy only after a look at the original, because whoever reads that word may delete the file. For the
//! same reason one whose photo is in the trash is told apart: that copy goes with the trash.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::Hash32;
use capsule_core::domain::MemberRole;
use capsule_core::import::scan::ImportCandidate;
use uuid::Uuid;

use crate::import::archive::archive_of;
use crate::import::planner::{HeldMember, Holder, ImportDecision, decision_of, import_size};
use crate::import::progress::ImportOutcome;
use crate::import::staging::{Kept, Staging};
use crate::import::{ImportActionPlan, PlanCounts};
use crate::lifecycle::{HeldOriginal, Unopened, Workspace};

/// A member whose photo the library knows, and whose original it does not have, or has in its trash.
pub(crate) struct LostMember {
    pub(crate) path: PathBuf,
    asset: Uuid,
    state: HeldOriginal,
    in_trash: bool,
}

/// Whether `asset` is in the trash. The index says it of one that does not open.
fn is_in_trash(workspace: &Workspace, asset: &Uuid) -> Result<bool, rusqlite::Error> {
    if workspace.asset(asset).is_some() {
        return Ok(workspace.is_trashed(asset));
    }
    let row = workspace.db().find_by_uuid(&asset.to_string())?;
    Ok(row.is_some_and(|row| row.is_deleted))
}

/// Looks at the originals that the files of one run are copies of.
#[derive(Default)]
pub(crate) struct HeldCheck {
    /// The files of assets that did not open, listed once one is asked for.
    unopened: OnceCell<Unopened>,
    /// The file that is imported in place of a photo of which nothing is left, by its bytes.
    replaced: HashMap<Hash32, PathBuf>,
    /// The bytes of photos of which nothing is left.
    gone: HashSet<Hash32>,
}

impl HeldCheck {
    fn state(&self, workspace: &Workspace, asset: &Uuid) -> HeldOriginal {
        workspace.held_original(asset, || {
            self.unopened.get_or_init(|| workspace.list_unopened())
        })
    }

    /// `decision` over `candidate` by what the library has, and the members whose original is lost or
    /// in the trash.
    /// `hash` is that of a member, and one that `is_settled` is not looked at.
    ///
    /// # Errors
    ///
    /// The index could not be read.
    pub(crate) fn look(
        &mut self,
        workspace: &Workspace,
        candidate: &ImportCandidate,
        decision: ImportDecision,
        hash: impl Fn(&Path) -> Option<Hash32>,
        is_settled: impl Fn(&Path) -> bool,
    ) -> Result<(ImportDecision, Vec<LostMember>), rusqlite::Error> {
        if matches!(
            decision,
            ImportDecision::SkipError(_) | ImportDecision::Undecided
        ) || (decision.held().is_empty() && self.replaced.is_empty())
        {
            return Ok((decision, Vec::new()));
        }
        let mut held: Vec<HeldMember> = Vec::new();
        let mut lost = Vec::new();
        for (path, role) in &candidate.members {
            let holder = decision.holder(path).cloned();
            let bytes = hash(path);
            let is_photo = *role != MemberRole::Sidecar;
            let by = match (holder, bytes) {
                (Some(Holder::Asset(id)), Some(bytes)) if !is_settled(path) => {
                    self.holder(workspace, &id, path, bytes, is_photo, &mut lost)?
                }
                (None, Some(bytes)) if is_photo => self.earlier(&bytes),
                (holder, _) => holder,
            };
            held.extend(by.map(|by| HeldMember {
                path: path.clone(),
                by,
            }));
        }
        Ok((decision_of(candidate, held), lost))
    }

    /// The file that is imported in place of a photo with these `bytes`, if there is one.
    fn earlier(&self, bytes: &Hash32) -> Option<Holder> {
        self.replaced.get(bytes).map(|path| Holder::EarlierFile {
            path: path.clone(),
            hash: *bytes,
        })
    }

    /// What holds the member at `path`, whose bytes the index has under `id`.
    fn holder(
        &mut self,
        workspace: &Workspace,
        id: &str,
        path: &Path,
        bytes: Hash32,
        is_photo: bool,
        lost: &mut Vec<LostMember>,
    ) -> Result<Option<Holder>, rusqlite::Error> {
        let Ok(asset) = Uuid::parse_str(id) else {
            return Ok(Some(Holder::Asset(id.to_owned())));
        };
        let mut found = (asset, self.state(workspace, &asset));
        if matches!(found.1, HeldOriginal::Gone) {
            self.gone.insert(bytes);
            if let Some(earlier) = self.earlier(&bytes).filter(|_| is_photo) {
                return Ok(Some(earlier));
            }
            // It may have been imported again since.
            let others = if is_photo {
                workspace.db().ids_by_hash(&bytes.to_hex())?
            } else {
                Vec::new()
            };
            let others = others.iter().filter_map(|id| Uuid::parse_str(id).ok());
            let other = others
                .map(|id| (id, self.state(workspace, &id)))
                .find(|(_, state)| !matches!(state, HeldOriginal::Gone));
            let Some(other) = other else {
                tracing::warn!(path = %path.display(), asset_id = %asset, "import: nothing is left of the photo this is a copy of; importing it");
                if is_photo {
                    self.replaced.insert(bytes, path.to_path_buf());
                }
                return Ok(None);
            };
            found = other;
        }
        let mut in_trash = is_in_trash(workspace, &found.0)?;
        if in_trash
            && is_photo
            && let Some(kept) = self.outside_trash(workspace, bytes)?
        {
            (found, in_trash) = (kept, false);
        }
        let (asset, state) = found;
        if in_trash || !matches!(state, HeldOriginal::Here | HeldOriginal::Away) {
            lost.push(LostMember {
                path: path.to_path_buf(),
                asset,
                state,
                in_trash,
            });
        }
        Ok(Some(Holder::Asset(asset.to_string())))
    }

    /// A photo with these `bytes` that is not in the trash, such as the entry in another album of one
    /// that was moved there. One that lost its original is taken only if no other has it.
    fn outside_trash(
        &self,
        workspace: &Workspace,
        bytes: Hash32,
    ) -> Result<Option<(Uuid, HeldOriginal)>, rusqlite::Error> {
        let mut lost = None;
        for id in workspace.db().ids_by_hash(&bytes.to_hex())? {
            let Ok(id) = Uuid::parse_str(&id) else {
                continue;
            };
            let state = self.state(workspace, &id);
            let has_it = matches!(state, HeldOriginal::Here | HeldOriginal::Away);
            if !(has_it || state == HeldOriginal::Lost) || is_in_trash(workspace, &id)? {
                continue;
            }
            if has_it {
                return Ok(Some((id, state)));
            }
            lost.get_or_insert((id, state));
        }
        Ok(lost)
    }

    /// Take the photos of which nothing is left out of the index, where a photo with their bytes is
    /// in the library now. Called once what the run imported is on disk. Returns how many photos the
    /// run imported in place of such ones.
    pub(crate) fn settle(&self, workspace: &Workspace) -> usize {
        let mut imported = 0;
        for bytes in &self.gone {
            let ids = match workspace.db().ids_by_hash(&bytes.to_hex()) {
                Ok(ids) => ids,
                Err(error) => {
                    tracing::warn!(%error, "import: could not look for rows of lost photos");
                    return imported;
                }
            };
            let ids = ids.iter().filter_map(|id| Uuid::parse_str(id).ok());
            let (gone, others): (Vec<_>, Vec<_>) = ids
                .map(|id| (id, self.state(workspace, &id)))
                .partition(|(_, state)| matches!(state, HeldOriginal::Gone));
            if !others
                .iter()
                .any(|(_, state)| matches!(state, HeldOriginal::Here | HeldOriginal::Away))
            {
                continue;
            }
            imported += usize::from(self.replaced.contains_key(bytes));
            for (id, _) in gone {
                match workspace.db().purge_asset(&id.to_string()) {
                    Ok(()) => {
                        tracing::info!(asset_id = %id, "import: a lost photo is there again under another id; its row is gone");
                    }
                    Err(error) => {
                        tracing::warn!(asset_id = %id, %error, "import: the row of a lost photo stays");
                    }
                }
            }
        }
        imported
    }
}

impl LostMember {
    /// What the library cannot do about it by itself, if so.
    fn refused(&self) -> Option<ImportOutcome> {
        let (why, needs_repair) = match &self.state {
            HeldOriginal::Unopened => (
                "the library has lost its original of this photo, and the records of the photo have \
                 to be repaired first"
                    .to_owned(),
                true,
            ),
            HeldOriginal::Unknown(why) => (
                format!("the library's original of this photo cannot be looked at: {why}"),
                false,
            ),
            _ => return None,
        };
        Some(ImportOutcome::OriginalLost {
            asset_id: self.asset,
            why,
            needs_repair,
        })
    }

    /// What an import would do.
    fn foretell(&self) -> ImportOutcome {
        self.refused().unwrap_or_else(|| self.held_again())
    }

    /// What is said of the file once the library has the original.
    fn held_again(&self) -> ImportOutcome {
        let asset_id = self.asset;
        if self.in_trash {
            ImportOutcome::DuplicateInTrash { asset_id }
        } else {
            ImportOutcome::OriginalPutBack { asset_id }
        }
    }

    /// Put a copy of the source file in the place of the original if that is lost, and if the file has
    /// the signed bytes. The source stays where it is, in every mode. A photo in the trash stays there.
    pub(crate) fn put_back(&self, workspace: &Workspace) -> ImportOutcome {
        if let Some(refused) = self.refused() {
            return refused;
        }
        if matches!(self.state, HeldOriginal::Here | HeldOriginal::Away) {
            tracing::info!(path = %self.path.display(), asset_id = %self.asset, "import: the library's copy of this file is in the trash; the file is not imported and stays");
            return self.held_again();
        }
        let put_back = if archive_of(&self.path).is_none() {
            workspace
                .put_back_original(&self.asset, &self.path)
                .map_err(|error| error.to_string())
        } else {
            // A file in an archive has no path of its own.
            let staged = Staging::of(workspace.root()).read(&self.path, true);
            let staged = staged.map_err(|error| error.to_string());
            staged.and_then(|staged| {
                let copy = staged.copy.map_err(|error| error.to_string())?;
                workspace
                    .put_back_original(&self.asset, Kept::path(&copy))
                    .map_err(|error| error.to_string())
            })
        };
        match put_back {
            Ok(_) => {
                tracing::info!(path = %self.path.display(), asset_id = %self.asset, "import: a lost original is back from its copy");
                self.held_again()
            }
            Err(error) => {
                tracing::error!(path = %self.path.display(), asset_id = %self.asset, %error, "import: a lost original could not be put back");
                ImportOutcome::OriginalLost {
                    asset_id: self.asset,
                    why: format!(
                        "the library has lost its original of this photo, and this file could not be \
                         put in its place: {error}"
                    ),
                    needs_repair: true,
                }
            }
        }
    }
}

impl ImportActionPlan {
    /// Look at the originals that this plan, which read the files, takes files for copies of. What it
    /// says of a photo that `workspace` lost is then what the import does.
    ///
    /// # Errors
    ///
    /// The index could not be read.
    pub fn look_at_held(&mut self, workspace: &Workspace) -> Result<(), rusqlite::Error> {
        let mut check = HeldCheck::default();
        let mut counts = PlanCounts::default();
        for (candidate, decision) in &mut self.actions {
            let undecided = std::mem::replace(decision, ImportDecision::Undecided);
            let hash = |path: &Path| self.seen.get(path)?.hash;
            let (looked, lost) = check.look(workspace, candidate, undecided, hash, |_| false)?;
            *decision = looked;
            counts.add(decision, import_size(candidate, decision, &self.seen));
            let lost = lost.into_iter();
            self.lost
                .extend(lost.map(|lost| (lost.path.clone(), lost.foretell())));
        }
        counts.lost_before = check.replaced.len();
        self.counts = counts;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
