//! The assets an open library holds in memory, by their id.
//!
//! All of them are held for as long as the library is open, so what one takes counts a few hundred
//! thousand times. What is put in is kept without the spare room that decoding and editing leave in
//! its lists and texts, and the map itself holds only a pointer for each.
//!
//! What a screen does for each stack or each key press must not go through them all. Going through them
//! is counted where tests are built, so that a test can say how often it happens.

use std::collections::HashMap;
use std::ops::Index;

use uuid::Uuid;

use super::AssetState;

/// A map of assets with the methods of a [`HashMap`] that a workspace uses.
#[derive(Default)]
pub(super) struct HeldAssets {
    held: HashMap<Uuid, Box<AssetState>>,
    #[cfg(any(test, feature = "test-support"))]
    visits: std::sync::atomic::AtomicUsize,
}

impl HeldAssets {
    /// Hold `asset`, and give back what was held under its id.
    pub(super) fn insert(&mut self, id: Uuid, asset: AssetState) -> Option<AssetState> {
        // A copy has no spare room, at any depth. The one that came goes at once.
        let kept = Box::new(asset.clone());
        drop(asset);
        self.held.insert(id, kept).map(|before| *before)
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

    pub(super) fn get_mut(&mut self, id: &Uuid) -> Option<&mut AssetState> {
        self.held.get_mut(id).map(Box::as_mut)
    }

    pub(super) fn remove(&mut self, id: &Uuid) -> Option<AssetState> {
        self.held.remove(id).map(|asset| *asset)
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
    }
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
