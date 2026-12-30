//! The assets an open library holds in memory, by their id.
//!
//! All of them are held for as long as the library is open, so what one takes counts a few hundred
//! thousand times. What is put in is kept without the spare room that decoding and editing leave in
//! its lists and texts, and the map itself holds only a pointer for each.

use std::collections::HashMap;
use std::ops::Index;

use uuid::Uuid;

use super::AssetState;

/// A map of assets with the methods of a [`HashMap`] that a workspace uses.
#[derive(Default)]
pub(super) struct HeldAssets(HashMap<Uuid, Box<AssetState>>);

impl HeldAssets {
    /// Hold `asset`, and give back what was held under its id.
    pub(super) fn insert(&mut self, id: Uuid, asset: AssetState) -> Option<AssetState> {
        // A copy has no spare room, at any depth. The one that came goes at once.
        let kept = Box::new(asset.clone());
        drop(asset);
        self.0.insert(id, kept).map(|before| *before)
    }

    /// [`insert`](Self::insert) an asset whose files are written: its sealed metadata is left to its
    /// file.
    pub(super) fn insert_written(&mut self, mut asset: AssetState) -> Option<AssetState> {
        asset.metadata_blob = std::mem::take(&mut asset.metadata_blob).written();
        self.insert(asset.asset_id, asset)
    }

    pub(super) fn get(&self, id: &Uuid) -> Option<&AssetState> {
        self.0.get(id).map(Box::as_ref)
    }

    pub(super) fn get_mut(&mut self, id: &Uuid) -> Option<&mut AssetState> {
        self.0.get_mut(id).map(Box::as_mut)
    }

    pub(super) fn remove(&mut self, id: &Uuid) -> Option<AssetState> {
        self.0.remove(id).map(|asset| *asset)
    }

    pub(super) fn contains_key(&self, id: &Uuid) -> bool {
        self.0.contains_key(id)
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &Uuid> {
        self.0.keys()
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &AssetState> {
        self.0.values().map(Box::as_ref)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&Uuid, &AssetState)> {
        self.0.iter().map(|(id, asset)| (id, asset.as_ref()))
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}

impl Index<&Uuid> for HeldAssets {
    type Output = AssetState;

    fn index(&self, id: &Uuid) -> &AssetState {
        &self.0[id]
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
