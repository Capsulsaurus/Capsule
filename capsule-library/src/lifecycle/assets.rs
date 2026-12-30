//! The assets a workspace holds, by id.
//!
//! A library has hundreds of thousands, and what a screen does for each stack or each key press must
//! not go through them all. Going through them is counted where tests are built, so that a test can
//! say how often it happens.

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};

use uuid::Uuid;

use super::AssetState;

/// A map of the assets, in which each asset that is gone through is counted.
#[derive(Default)]
pub(super) struct Assets {
    held: HashMap<Uuid, AssetState>,
    #[cfg(any(test, feature = "test-support"))]
    visits: std::sync::atomic::AtomicUsize,
}

impl Assets {
    /// Every asset. The three hide the methods of the map that go around the count.
    pub(super) fn values(&self) -> impl Iterator<Item = &AssetState> {
        self.iter().map(|(_, asset)| asset)
    }

    /// The id of every asset.
    pub(super) fn keys(&self) -> impl Iterator<Item = &Uuid> {
        self.iter().map(|(id, _)| id)
    }

    /// Every asset with its id.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&Uuid, &AssetState)> {
        self.held.iter().inspect(|_| self.visit())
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
}

impl Deref for Assets {
    type Target = HashMap<Uuid, AssetState>;

    fn deref(&self) -> &Self::Target {
        &self.held
    }
}

impl DerefMut for Assets {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.held
    }
}
