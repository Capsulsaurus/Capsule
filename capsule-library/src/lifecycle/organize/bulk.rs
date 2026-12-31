//! Changes to many photos at once, each photo with its whole stack: planned first, so a person can
//! see what they would change, then written as one.
//!
//! Culling flags and the sweep of rejects can take in a whole library, so they are written in
//! batches instead ([`CULL_BATCH`]): a run that is cut off leaves whole batches behind, and the same
//! run again does the rest.

use std::collections::{BTreeMap, BTreeSet};

use capsule_core::crypto::provenance::Action;
use capsule_core::domain::CaptureTime;
use capsule_core::sidecar::sidecar_v1::CullFlag;
use jiff::Timestamp;
use jiff::civil::{Date, Time};
use uuid::Uuid;

use super::super::held_assets::marked_hidden;
use super::super::provenance::Deletion;
use super::super::search::{Places, SearchScope};
use super::super::{AssetState, LifecycleError, MAX_RATING, Result, Workspace, asset_is_deleted};
use super::trash::until_in;

/// How many photos one bulk change touches before it waits for a person to confirm the number.
pub const BULK_CAP: usize = 200;

/// How many photos one batch of culling flags or of a sweep writes as one. A larger stack is a batch
/// of its own, because a stack is never split.
pub const CULL_BATCH: usize = 64;

/// Which photos to flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CullSelection<'a> {
    /// These, hidden ones too.
    Assets(Vec<Uuid>),
    /// Those of these albums.
    Albums(Vec<Uuid>),
    /// Those a search of the library finds.
    Search(&'a str),
    /// Those taken from the first day to the last, both included, as the clock there showed it.
    Dates(Option<Date>, Option<Date>),
    /// Those an import run added. A photo that was moved to another album since is found there.
    Imported(Vec<Uuid>),
}

/// One flag a cull writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CullChange {
    /// The photo.
    pub asset_id: Uuid,
    /// The stack it is in.
    pub stack_id: Option<Uuid>,
    /// Its flag now.
    pub from: CullFlag,
    /// The flag it gets.
    pub to: CullFlag,
    /// Whether it was selected, or is flagged because another member of its stack was.
    pub named: bool,
}

/// A photo this build may not edit: a newer version wrote it, or its album is read-only here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uneditable {
    /// The photo.
    pub asset_id: Uuid,
    /// Why.
    pub reason: String,
}

/// What flagging a selection would do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CullPlan {
    /// The flags to write.
    pub changes: Vec<CullChange>,
    /// How many photos have the flag already.
    pub already: usize,
    /// How many have the other flag, which stays.
    pub kept: usize,
    /// How many selected photos are in the trash, and stay as they are.
    pub in_trash: usize,
    /// Those that cannot be flagged here.
    pub uneditable: Vec<Uneditable>,
}

/// What a bulk change does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkVerb {
    /// Hide.
    Hide,
    /// Show again.
    Unhide,
    /// Move to the trash for this many days, or for as long as each album keeps deleted photos.
    Trash(Option<i64>),
    /// Take out of the trash.
    Restore,
}

/// One photo a bulk change touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BulkChange {
    /// The photo.
    pub asset_id: Uuid,
    /// The stack it is in.
    pub stack_id: Option<Uuid>,
    /// Whether it was named, or is touched because another member of its stack was.
    pub named: bool,
}

impl Workspace {
    /// What `verb` on `named` would change, stacks whole, without changing anything. A photo that
    /// is already as asked is left out, and so is a stack member whose time in the trash is over or
    /// that another album took.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an unknown photo, and [`LifecycleError::RetentionElapsed`]
    /// for a named one that can no longer be restored.
    pub fn plan_bulk(&self, named: &[Uuid], verb: BulkVerb) -> Result<Vec<BulkChange>> {
        let now = Timestamp::now();
        let named: BTreeSet<Uuid> = named.iter().copied().collect();
        let mut stacks = BTreeSet::new();
        for id in &named {
            let asset = self
                .assets
                .get(id)
                .ok_or_else(|| LifecycleError::NotFound(format!("asset {id}")))?;
            stacks.extend(self.membership_stack_id(asset));
            if verb == BulkVerb::Restore
                && let Some(entry) = self.trash_entry(id)
                && !entry.is_restorable_at(now)
            {
                return Err(LifecycleError::RetentionElapsed {
                    asset_id: *id,
                    retention_until: entry.retention_until.unwrap_or_default().to_string(),
                });
            }
        }
        let mut changes: Vec<BulkChange> = self
            .assets
            .values()
            .filter_map(|asset| {
                let (asset_id, stack_id) = (asset.asset_id, self.membership_stack_id(asset));
                let is_named = named.contains(&asset_id);
                let touched = is_named || stack_id.is_some_and(|stack| stacks.contains(&stack));
                let trashed = asset_is_deleted(asset);
                let changes = match verb {
                    BulkVerb::Hide => !marked_hidden(asset) && !self.has_departed(&asset_id),
                    BulkVerb::Unhide => marked_hidden(asset) && !self.has_departed(&asset_id),
                    BulkVerb::Trash(_) => !trashed,
                    BulkVerb::Restore => self.trash_entry(&asset_id).is_some_and(|entry| {
                        entry.is_restorable_at(now) && (is_named || !entry.departed)
                    }),
                };
                (touched && changes).then_some(BulkChange {
                    asset_id,
                    stack_id,
                    named: is_named,
                })
            })
            .collect();
        changes.sort_by_key(|change| (change.stack_id, change.asset_id));
        Ok(changes)
    }

    /// Do what [`plan_bulk`](Self::plan_bulk) answers, one signed record per photo, all written as
    /// one: a failure or a crash leaves every photo as it was. Returns what changed. A named photo that
    /// is as asked already takes the files along that it [left behind](Self::left_behind).
    ///
    /// # Errors
    ///
    /// As [`plan_bulk`](Self::plan_bulk), and [`LifecycleError::BulkOverCap`] for more than
    /// [`BULK_CAP`] photos when `confirmed` is false.
    #[tracing::instrument(skip(self, named), fields(named = named.len()))]
    pub fn apply_bulk(
        &mut self,
        named: &[Uuid],
        verb: BulkVerb,
        confirmed: bool,
    ) -> Result<Vec<BulkChange>> {
        let cap = if confirmed { usize::MAX } else { BULK_CAP };
        self.apply_bulk_within(named, verb, cap)
    }

    /// [`apply_bulk`](Self::apply_bulk), refusing more than `cap` changes.
    fn apply_bulk_within(
        &mut self,
        named: &[Uuid],
        verb: BulkVerb,
        cap: usize,
    ) -> Result<Vec<BulkChange>> {
        let changes = self.plan_bulk(named, verb)?;
        if changes.len() > cap {
            tracing::info!(
                changes = changes.len(),
                "bulk change: over the cap, not confirmed"
            );
            return Err(LifecycleError::BulkOverCap {
                changes: changes.len(),
                cap,
            });
        }
        if matches!(verb, BulkVerb::Trash(_) | BulkVerb::Restore) {
            // Those that are as asked already change nothing, and may have files that are not.
            for id in named {
                if self.is_trashed(id) == matches!(verb, BulkVerb::Trash(_)) {
                    self.bring_left_behind(id)?;
                }
            }
        }
        let mut next = Vec::with_capacity(changes.len());
        for BulkChange { asset_id, .. } in &changes {
            next.push(match verb {
                BulkVerb::Hide | BulkVerb::Unhide => {
                    let stamp = self.next_stamp(asset_id)?;
                    self.next_state(asset_id, Action::MetadataUpdate, None, |s, _| {
                        s.hidden.set(verb == BulkVerb::Hide, stamp);
                    })?
                }
                BulkVerb::Trash(retain_days) => {
                    let deletion = Deletion {
                        until: until_in(self.retention_window(asset_id, retain_days)),
                        departed: None,
                    };
                    self.next_state(asset_id, Action::Delete, Some(deletion), |_, _| {})?
                }
                BulkVerb::Restore => {
                    self.next_state(asset_id, Action::TrashRestore, None, |_, _| {})?
                }
            });
        }
        if !next.is_empty() {
            self.commit_states(next)?;
        }
        tracing::info!(changed = changes.len(), "bulk change: written");
        Ok(changes)
    }

    /// The photos of `selection`, and what has to be said about how a search was read. Only
    /// photos named one by one can be hidden or in the trash: no wider selection takes them in.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an unknown photo or album, and [`LifecycleError::Db`] when
    /// the index cannot be read.
    pub fn select_to_cull(
        &self,
        selection: &CullSelection<'_>,
        places: Places<'_>,
    ) -> Result<(Vec<Uuid>, Vec<String>)> {
        let shown = |keep: &dyn Fn(&AssetState) -> bool| -> Vec<Uuid> {
            let assets = self.assets.values();
            assets
                .filter(|asset| !asset_is_deleted(asset) && !self.is_hidden(&asset.asset_id))
                .filter(|asset| keep(asset) && self.photo_of(&asset.asset_id).is_none())
                .map(|asset| asset.asset_id)
                .collect()
        };
        let mut remarks = Vec::new();
        let ids = match selection {
            CullSelection::Assets(ids) => {
                if let Some(id) = ids.iter().find(|id| !self.assets.contains_key(id)) {
                    return Err(LifecycleError::NotFound(format!("asset {id}")));
                }
                ids.clone()
            }
            CullSelection::Albums(albums) => {
                for album in albums {
                    self.album(album)?;
                }
                shown(&|asset| albums.contains(&asset.album_id))
            }
            CullSelection::Search(text) => {
                let (ids, said) = self.select_by_search(text, SearchScope::Library, places)?;
                remarks = said;
                ids
            }
            CullSelection::Dates(from, to) => {
                let clock =
                    |day: &Date, time| CaptureTime::Floating(day.to_datetime(time)).local_seconds();
                let from = from.as_ref().map(|day| clock(day, Time::MIN));
                let to = to.as_ref().map(|day| clock(day, Time::MAX));
                shown(&|asset| {
                    asset.sidecar.effective_capture_time().is_some_and(|taken| {
                        let taken = taken.local_seconds();
                        from.is_none_or(|from| from <= taken) && to.is_none_or(|to| taken <= to)
                    })
                })
            }
            CullSelection::Imported(ids) => {
                let mut run: BTreeSet<Uuid> = BTreeSet::new();
                for id in ids {
                    if self.trash_entry(id).is_some_and(|entry| entry.departed) {
                        run.extend(self.photo_entries(id).iter().map(|entry| entry.asset_id));
                    } else {
                        run.insert(*id);
                    }
                }
                shown(&|asset| run.contains(&asset.asset_id))
            }
        };
        tracing::debug!(
            selected = ids.len(),
            remarks = remarks.len(),
            "cull: selected"
        );
        Ok((ids, remarks))
    }

    /// What giving `selected` the flag `to` would write, stacks whole, without writing anything. A
    /// photo that has the other flag keeps it unless `overwrite`. A stack member that is hidden or
    /// in the trash is not part of it, and neither is a photo of `apart`, whose flag is given on its
    /// own: nothing in the plan tells of it, and the rest of its stack stays in.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an unknown photo.
    pub fn plan_cull(
        &self,
        selected: &[Uuid],
        apart: &BTreeSet<Uuid>,
        to: CullFlag,
        overwrite: bool,
    ) -> Result<CullPlan> {
        let selected: BTreeSet<Uuid> = selected.iter().copied().collect();
        let mut stacks = BTreeSet::new();
        for id in &selected {
            let asset = self
                .assets
                .get(id)
                .ok_or_else(|| LifecycleError::NotFound(format!("asset {id}")))?;
            stacks.extend(self.membership_stack_id(asset));
        }
        let mut plan = CullPlan::default();
        for asset in self.assets.values() {
            let (asset_id, stack_id) = (asset.asset_id, self.membership_stack_id(asset));
            let named = selected.contains(&asset_id);
            let trashed = asset_is_deleted(asset);
            let beside = !trashed
                && !self.is_hidden(&asset_id)
                && stack_id.is_some_and(|stack| stacks.contains(&stack));
            if apart.contains(&asset_id) || (!named && !beside) {
                continue;
            }
            let from = self.cull_flag(&asset_id);
            if trashed {
                plan.in_trash += 1;
            } else if from == to {
                plan.already += 1;
            } else if from != CullFlag::Neutral && !overwrite {
                plan.kept += 1;
            } else if let Err(error) = self.ensure_writable(&asset_id) {
                plan.uneditable.push(Uneditable {
                    asset_id,
                    reason: error.to_string(),
                });
            } else {
                plan.changes.push(CullChange {
                    asset_id,
                    stack_id,
                    from,
                    to,
                    named,
                });
            }
        }
        plan.changes
            .sort_by_key(|change| (change.stack_id, change.asset_id));
        plan.uneditable.sort_by_key(|photo| photo.asset_id);
        tracing::debug!(
            changes = plan.changes.len(),
            already = plan.already,
            kept = plan.kept,
            in_trash = plan.in_trash,
            uneditable = plan.uneditable.len(),
            "cull: planned"
        );
        Ok(plan)
    }

    /// `ids` without those that cannot be written here, and those.
    pub fn split_editable(
        &self,
        ids: impl IntoIterator<Item = Uuid>,
    ) -> (Vec<Uuid>, Vec<Uneditable>) {
        let (mut editable, mut uneditable) = (Vec::new(), Vec::new());
        for asset_id in ids {
            match self.ensure_writable(&asset_id) {
                Ok(()) => editable.push(asset_id),
                Err(error) => uneditable.push(Uneditable {
                    asset_id,
                    reason: error.to_string(),
                }),
            }
        }
        (editable, uneditable)
    }

    /// Give each photo its flag, one signed record per photo, in batches of [`CULL_BATCH`].
    /// `written` hears of each batch once it is durable.
    ///
    /// # Errors
    ///
    /// The first batch that fails, which leaves its photos as they were. Those before it are
    /// written.
    #[tracing::instrument(skip_all, fields(flags = flags.len()))]
    pub fn write_cull(
        &mut self,
        flags: &BTreeMap<Uuid, CullFlag>,
        written: impl FnMut(&[Uuid]),
    ) -> Result<()> {
        let ids: Vec<Uuid> = flags.keys().copied().collect();
        self.in_batches(&ids, written, |ws, id| {
            let stamp = ws.next_stamp(id)?;
            let flag = flags[id];
            ws.next_state(id, Action::MetadataUpdate, None, |s, _| {
                s.cull.set(flag, stamp);
            })
        })
    }

    /// Give each photo its stars, 0 for none, in batches as [`write_cull`](Self::write_cull) does.
    ///
    /// # Errors
    ///
    /// As [`write_cull`](Self::write_cull), and [`LifecycleError::InvalidRating`] for more stars than
    /// the scale has, before anything is written.
    #[tracing::instrument(skip_all, fields(photos = stars.len()))]
    pub fn write_ratings(
        &mut self,
        stars: &BTreeMap<Uuid, u8>,
        written: impl FnMut(&[Uuid]),
    ) -> Result<()> {
        if let Some(stars) = stars.values().find(|stars| **stars > MAX_RATING) {
            return Err(LifecycleError::InvalidRating(*stars));
        }
        let ids: Vec<Uuid> = stars.keys().copied().collect();
        self.in_batches(&ids, written, |ws, id| {
            let stamp = ws.next_stamp(id)?;
            let stars = stars[id];
            ws.next_state(id, Action::MetadataUpdate, None, |s, _| {
                s.rating.set(stars, stamp);
            })
        })
    }

    /// Move `ids` to the trash for `retain_days`, or for as long as each album keeps deleted
    /// photos, in batches as [`write_cull`](Self::write_cull) does.
    ///
    /// # Errors
    ///
    /// As [`write_cull`](Self::write_cull).
    #[tracing::instrument(skip_all, fields(photos = ids.len()))]
    pub fn sweep(
        &mut self,
        ids: &[Uuid],
        retain_days: Option<i64>,
        swept: impl FnMut(&[Uuid]),
    ) -> Result<()> {
        self.in_batches(ids, swept, |ws, id| {
            let deletion = Deletion {
                until: until_in(ws.retention_window(id, retain_days)),
                departed: None,
            };
            ws.next_state(id, Action::Delete, Some(deletion), |_, _| {})
        })
    }

    fn in_batches(
        &mut self,
        ids: &[Uuid],
        mut written: impl FnMut(&[Uuid]),
        mut next: impl FnMut(&mut Self, &Uuid) -> Result<AssetState>,
    ) -> Result<()> {
        for batch in self.batches(ids) {
            let states = batch
                .iter()
                .map(|id| next(self, id))
                .collect::<Result<Vec<_>>>()?;
            self.commit_states(states)?;
            tracing::info!(photos = batch.len(), "cull: batch written");
            written(&batch);
        }
        Ok(())
    }

    /// `ids` in batches of at most [`CULL_BATCH`], each stack whole in one of them.
    fn batches(&self, ids: &[Uuid]) -> Vec<Vec<Uuid>> {
        let mut stacks: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
        for id in ids {
            let stack = self
                .assets
                .get(id)
                .and_then(|asset| self.membership_stack_id(asset));
            // A photo in no stack is a group of its own, under its own id.
            stacks.entry(stack.unwrap_or(*id)).or_default().push(*id);
        }
        let mut batches: Vec<Vec<Uuid>> = Vec::new();
        for group in stacks.into_values() {
            match batches.last_mut() {
                Some(last) if last.len() + group.len() <= CULL_BATCH => last.extend(group),
                _ => batches.push(group),
            }
        }
        batches
    }
}

#[cfg(test)]
mod tests;
