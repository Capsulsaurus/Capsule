//! Changes to many photos at once, each photo with its whole stack: planned first, so a person can
//! see what they would change, then written as one.

use std::collections::BTreeSet;

use capsule_core::crypto::provenance::Action;
use jiff::Timestamp;
use uuid::Uuid;

use super::super::provenance::Deletion;
use super::super::{LifecycleError, Result, Workspace, asset_is_deleted};
use super::trash::until_in;

/// How many photos one bulk change touches before it waits for a person to confirm the number.
pub const BULK_CAP: usize = 200;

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
                    BulkVerb::Hide => !trashed && !self.is_hidden(&asset_id),
                    BulkVerb::Unhide => !trashed && self.is_hidden(&asset_id),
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
    /// one: a failure or a crash leaves every photo as it was. Returns what changed.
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
                        departed: false,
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
}

#[cfg(test)]
mod tests;
