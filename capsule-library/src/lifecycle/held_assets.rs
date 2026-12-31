//! The assets an open library holds in memory, by their id.
//!
//! All of them are held for as long as the library is open, so what one takes counts a few hundred
//! thousand times. What is put in is kept without the spare room that decoding and editing leave in
//! its lists and texts, and the map itself holds only a pointer for each.
//!
//! What a screen does for each stack or each key press must not go through them all. Going through them
//! is counted where tests are built, so that a test can say how often it happens.

use std::collections::{BTreeSet, HashMap};
use std::ops::Index;

use uuid::Uuid;

use super::{AssetState, asset_is_deleted};
use crate::stacks::{Member, stands_for};

/// A map of assets with the methods of a [`HashMap`] that a workspace uses.
#[derive(Default)]
pub(super) struct HeldAssets {
    held: HashMap<Uuid, Box<AssetState>>,
    /// The members of each stack, by their registers.
    stacks: HashMap<Uuid, BTreeSet<Uuid>>,
    /// The stacks that a member left since [`take_left`](Self::take_left).
    left: BTreeSet<Uuid>,
    #[cfg(any(test, feature = "test-support"))]
    visits: std::sync::atomic::AtomicUsize,
}

impl HeldAssets {
    /// Hold `asset`, and give back what was held under its id.
    pub(super) fn insert(&mut self, id: Uuid, asset: AssetState) -> Option<AssetState> {
        // A copy has no spare room, at any depth. The one that came goes at once.
        let kept = Box::new(asset.clone());
        drop(asset);
        let (stack, before) = (stack_of(&kept), self.held.insert(id, kept));
        self.moved(&id, before.as_deref().and_then(stack_of), stack);
        before.map(|before| *before)
    }

    /// Change the asset held under `id` in place, and give back what `change` does.
    pub(super) fn change<T>(
        &mut self,
        id: &Uuid,
        change: impl FnOnce(&mut AssetState) -> T,
    ) -> Option<T> {
        let asset = self.held.get_mut(id)?;
        let before = stack_of(asset);
        let changed = change(asset);
        let stack = stack_of(asset);
        self.moved(id, before, stack);
        Some(changed)
    }

    /// Note that `id` went from the stack `before` to the stack `now`.
    fn moved(&mut self, id: &Uuid, before: Option<Uuid>, now: Option<Uuid>) {
        if before == now {
            return;
        }
        self.leave(before, id);
        if let Some(stack) = now {
            self.stacks.entry(stack).or_default().insert(*id);
        }
    }

    fn leave(&mut self, stack: Option<Uuid>, id: &Uuid) {
        let Some(stack) = stack else {
            return;
        };
        self.left.insert(stack);
        if let Some(members) = self.stacks.get_mut(&stack) {
            members.remove(id);
            if members.is_empty() {
                self.stacks.remove(&stack);
            }
        }
    }

    /// The stacks that a member left since this was last asked. The one that left may have been the
    /// one that is shown.
    pub(super) fn take_left(&mut self) -> BTreeSet<Uuid> {
        std::mem::take(&mut self.left)
    }

    /// The stacks, in no order.
    pub(super) fn stacks(&self) -> impl Iterator<Item = &Uuid> {
        self.stacks.keys()
    }

    /// The ids of the members of `stack`, in the trash too.
    pub(super) fn ids_of(&self, stack: &Uuid) -> Vec<Uuid> {
        self.stacks
            .get(stack)
            .into_iter()
            .flatten()
            .copied()
            .collect()
    }

    /// The members of `stack`, in the trash too.
    pub(super) fn members_of(&self, stack: &Uuid) -> Vec<Member<'_>> {
        let held = self.stacks.get(stack).into_iter().flatten();
        held.filter_map(|id| self.get(id))
            .map(|asset| Member {
                sidecar: &asset.sidecar,
                in_trash: asset_is_deleted(asset),
            })
            .collect()
    }

    /// Whether a member of `stack` that is not in the trash is marked hidden.
    pub(super) fn has_hidden(&self, stack: &Uuid) -> bool {
        let held = self.stacks.get(stack).into_iter().flatten();
        held.filter_map(|id| self.get(id))
            .any(|asset| marked_hidden(asset) && !asset_is_deleted(asset))
    }

    /// Which member stands for `stack` ([`stands_for`]), with `newer` in place of what is held of it.
    pub(super) fn stands_for(&self, stack: &Uuid, newer: Option<&AssetState>) -> Option<Uuid> {
        let held = self.stacks.get(stack).into_iter().flatten();
        let held = held
            .filter(|id| newer.is_none_or(|newer| newer.asset_id != **id))
            .filter_map(|id| self.get(id));
        let newer = newer.filter(|newer| stack_of(newer) == Some(*stack));
        stands_for(held.chain(newer).map(|asset| Member {
            sidecar: &asset.sidecar,
            in_trash: asset_is_deleted(asset),
        }))
    }

    /// [`insert`](Self::insert) an asset whose files are written: its sealed metadata is left to its
    /// file.
    pub(super) fn insert_written(&mut self, mut asset: AssetState) -> Option<AssetState> {
        asset.metadata_blob = std::mem::take(&mut asset.metadata_blob).written();
        self.insert(asset.asset_id, asset)
    }

    pub(super) fn get(&self, id: &Uuid) -> Option<&AssetState> {
        self.held.get(id).map(Box::as_ref)
    }

    /// For a test that puts a held asset in a state no write makes. Everything else goes through
    /// [`change`](Self::change), which knows of a change of its stack.
    #[cfg(test)]
    pub(super) fn get_mut(&mut self, id: &Uuid) -> Option<&mut AssetState> {
        self.held.get_mut(id).map(Box::as_mut)
    }

    pub(super) fn remove(&mut self, id: &Uuid) -> Option<AssetState> {
        let asset = self.held.remove(id)?;
        self.leave(stack_of(&asset), id);
        Some(*asset)
    }

    pub(super) fn contains_key(&self, id: &Uuid) -> bool {
        self.held.contains_key(id)
    }

    pub(super) fn len(&self) -> usize {
        self.held.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &Uuid> {
        self.iter().map(|(id, _)| id)
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &AssetState> {
        self.iter().map(|(_, asset)| asset)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&Uuid, &AssetState)> {
        let assets = self.held.iter().inspect(|_| self.visit());
        assets.map(|(id, asset)| (id, asset.as_ref()))
    }

    #[cfg(any(test, feature = "test-support"))]
    fn visit(&self) {
        self.visits
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[expect(clippy::unused_self, reason = "it counts where tests are built")]
    fn visit(&self) {}

    /// How many assets were gone through so far, one that was twice counted twice.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn visits(&self) -> usize {
        self.visits.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.held.clear();
        self.stacks.clear();
        self.left.clear();
    }
}

/// Whether `asset` itself is marked hidden, whatever its stack is.
pub(super) fn marked_hidden(asset: &AssetState) -> bool {
    asset.sidecar.hidden.get().copied().unwrap_or_default()
}

/// The stack that the register of `asset` puts it in.
pub(super) fn stack_of(asset: &AssetState) -> Option<Uuid> {
    let stack = asset.sidecar.stack_membership.get()?.as_ref()?;
    Some(stack.stack_id)
}

impl Index<&Uuid> for HeldAssets {
    type Output = AssetState;

    fn index(&self, id: &Uuid) -> &AssetState {
        &self.held[id]
    }
}

impl Extend<(Uuid, AssetState)> for HeldAssets {
    fn extend<T: IntoIterator<Item = (Uuid, AssetState)>>(&mut self, assets: T) {
        for (id, asset) in assets {
            self.insert(id, asset);
        }
    }
}

#[cfg(test)]
mod tests;
