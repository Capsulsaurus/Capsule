//! The facts an info page shows about one asset (design/clients § Asset Info Page).

use capsule_core::sidecar::info::{AssetInfo, CatalogFacts};
use uuid::Uuid;

use super::Workspace;

impl Workspace {
    /// Everything an info page shows about `asset_id`, from its sidecar and the catalog: never
    /// from its original, so the page is complete without one. `place` is the name
    /// [`place_of`](Self::place_of) has for it, in the languages the caller chose. `None` for
    /// an asset this workspace does not hold.
    #[must_use]
    pub fn asset_info(&self, asset_id: &Uuid, place: Option<String>) -> Option<AssetInfo> {
        let asset = self.asset(asset_id)?;
        Some(AssetInfo::project(
            &asset.sidecar,
            &CatalogFacts {
                album_id: asset.album_id,
                album_name: self
                    .albums
                    .get(&asset.album_id)
                    .map(|album| album.name.clone()),
                other_albums: self
                    .photo_albums(asset_id)
                    .into_iter()
                    .filter(|album| *album != asset.album_id)
                    .map(|album| {
                        self.album_name(&album)
                            .map_or_else(|| album.to_string(), str::to_owned)
                    })
                    .collect(),
                place,
                original_here: self.has_original(asset_id),
                in_trash: self.is_trashed(asset_id),
                signed_records: asset.chain.records().len() as u64,
            },
        ))
    }
}
