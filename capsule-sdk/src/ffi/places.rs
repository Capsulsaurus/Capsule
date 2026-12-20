//! The **place-name verbs** of the `capsule_sdk` uniffi namespace: name a point, name a library's
//! places, and plan, fetch and credit the datasets names come from
//! ([Places — Place Names]).
//!
//! [`FfiPlaces`] is one device's datasets and the geocoder over them, shared by every library.
//! Naming opens no connection; only [`FfiPlaces::fetch`] does, to public mirrors and without a
//! session, so it is not a verb of `FfiSession`.
//!
//! [Places — Place Names]: https://docs/design/places/#place-names

use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, PoisonError};

use capsule_library::lifecycle::StoredPlace;
use capsule_library::places::datasets::{Catalogue, Credit, DatasetStore, Plan, Selection};
use capsule_library::places::{
    Languages, OfflineGeocoder, PlaceError, PlaceName, PlaceResolver as _,
};

use super::FfiError;
use super::path::{FfiPathCost, FfiPathSnapshot};
use super::workspace::{FfiWorkspace, parse_uuid};
use crate::net::ConnectionClass;
use crate::places::{DatasetError, fetch_datasets};

/// Why a place-name call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiPlacesFailure {
    /// A language tag, country code or coordinate is not one.
    Argument,
    /// The link is metered: ask the user, then call again with `metered_confirmed`.
    Metered,
    /// The app is in the background. A fetch runs only while the user has the app open.
    Background,
    /// There is no connection.
    Offline,
    /// Another fetch is running.
    Busy,
    /// No mirror gave the data. What arrived is kept for the next fetch.
    Unavailable,
    /// The data could not be read or written on this device.
    Storage,
}

/// A failed place-name call. It never carries a coordinate or a name.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum FfiPlacesError {
    /// The call failed for `failure`, which an app words for itself.
    #[error("place names ({failure:?}): {detail}")]
    Failed {
        /// Why.
        failure: FfiPlacesFailure,
        /// English detail (developer/log message).
        detail: String,
    },
}

impl FfiPlacesError {
    fn new(failure: FfiPlacesFailure, error: impl std::fmt::Display) -> Self {
        Self::Failed {
            failure,
            detail: error.to_string(),
        }
    }
}

impl From<PlaceError> for FfiPlacesError {
    fn from(error: PlaceError) -> Self {
        let failure = match &error {
            PlaceError::Language(_) | PlaceError::Region(_) | PlaceError::Refused => {
                FfiPlacesFailure::Argument
            }
            PlaceError::Dataset(_) => FfiPlacesFailure::Storage,
        };
        Self::new(failure, error)
    }
}

impl From<DatasetError> for FfiPlacesError {
    fn from(error: DatasetError) -> Self {
        let failure = match &error {
            DatasetError::Metered { .. } => FfiPlacesFailure::Metered,
            DatasetError::Offline => FfiPlacesFailure::Offline,
            DatasetError::Busy => FfiPlacesFailure::Busy,
            DatasetError::Unavailable { .. } => FfiPlacesFailure::Unavailable,
            DatasetError::Storage(_) | DatasetError::Place(_) => FfiPlacesFailure::Storage,
        };
        Self::new(failure, error)
    }
}

/// Where something is, in words.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiPlaceName {
    /// The whole name, to show as it is.
    pub label: String,
    /// The country.
    pub country: Option<String>,
    /// The state, province or region.
    pub admin1: Option<String>,
    /// The city; absent on the water.
    pub city: Option<String>,
}

/// No name: it says where the user has been, and `Debug` output reaches logs.
impl std::fmt::Debug for FfiPlaceName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FfiPlaceName(redacted)")
    }
}

impl From<PlaceName> for FfiPlaceName {
    fn from(name: PlaceName) -> Self {
        Self {
            label: name.label,
            country: name.country,
            admin1: name.admin1,
            city: name.city,
        }
    }
}

/// The credit a source of the data asks for.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiPlaceCredit {
    /// The source's name.
    pub title: String,
    /// Its page.
    pub url: String,
    /// Its licence, as an SPDX identifier.
    pub licence: String,
    /// The licence's page.
    pub licence_url: Option<String>,
    /// The line to show, as the source words it.
    pub credit: String,
    /// What the licence wants shown besides the line.
    pub notice: Option<String>,
    /// What users must know about the data taken from it.
    pub caveats: Vec<String>,
}

impl From<Credit> for FfiPlaceCredit {
    fn from(credit: Credit) -> Self {
        Self {
            title: credit.title,
            url: credit.url,
            licence: credit.licence,
            licence_url: credit.licence_url,
            credit: credit.credit,
            notice: credit.notice,
            caveats: credit.caveats,
        }
    }
}

/// What a fetch would transfer, to show before it starts.
#[derive(Debug, uniffi::Object)]
pub struct FfiPlacesPlan {
    plan: Plan,
}

#[uniffi::export]
impl FfiPlacesPlan {
    /// The bytes to transfer; zero when everything is here.
    pub fn download_bytes(&self) -> u64 {
        self.plan.download_bytes()
    }

    /// How many files that is.
    pub fn files(&self) -> u32 {
        u32::try_from(self.plan.missing.len()).unwrap_or(u32::MAX)
    }

    /// What was asked for that no dataset has, in English, for the log.
    pub fn gaps(&self) -> Vec<String> {
        self.plan.gaps.clone()
    }
}

/// Hears how far a fetch has come.
#[uniffi::export(with_foreign)]
pub trait FfiPlacesFetchObserver: Send + Sync {
    /// `received` of `total` bytes are on this device. Called from a background thread.
    fn on_progress(&self, received: u64, total: u64);
}

/// The device's place-name datasets and the offline geocoder over them.
#[derive(uniffi::Object)]
pub struct FfiPlaces {
    store: DatasetStore,
    /// Opened at the first lookup, and again after a fetch.
    geocoder: Mutex<Option<Arc<OfflineGeocoder>>>,
}

impl FfiPlaces {
    pub(super) fn geocoder(&self) -> Result<Arc<OfflineGeocoder>, PlaceError> {
        let mut slot = self.geocoder.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(geocoder) = slot.as_ref() {
            return Ok(Arc::clone(geocoder));
        }
        let geocoder = Arc::new(self.store.geocoder()?);
        *slot = Some(Arc::clone(&geocoder));
        Ok(geocoder)
    }

    async fn fetch_from(
        &self,
        plan: &FfiPlacesPlan,
        mirrors: &[String],
        path: FfiPathSnapshot,
        metered_confirmed: bool,
        observer: Option<Arc<dyn FfiPlacesFetchObserver>>,
    ) -> Result<(), FfiPlacesError> {
        if path.background_deadline_ms.is_some() {
            return Err(FfiPlacesError::new(
                FfiPlacesFailure::Background,
                "a fetch runs only in the foreground",
            ));
        }
        let class = match (path.reachable, path.cost) {
            (false, _) => ConnectionClass::Offline,
            (true, FfiPathCost::Unmetered) => ConnectionClass::Unmetered,
            (true, FfiPathCost::Metered) => ConnectionClass::Metered,
            (true, FfiPathCost::Constrained) => ConnectionClass::Constrained,
        };
        let result = fetch_datasets(
            &plan.plan,
            mirrors,
            &self.store,
            class,
            metered_confirmed,
            |progress| {
                if let Some(observer) = &observer {
                    observer.on_progress(progress.received, progress.total);
                }
            },
        )
        .await;
        // Also after a failure: the files that did arrive may be in use already.
        *self.geocoder.lock().unwrap_or_else(PoisonError::into_inner) = None;
        Ok(result?)
    }
}

#[uniffi::export]
impl FfiPlaces {
    /// The datasets kept in `directory`, which need not exist yet. Keep it outside every library
    /// and out of the device's backup: anything in it can be fetched again.
    #[uniffi::constructor]
    pub fn new(directory: String) -> Arc<Self> {
        Arc::new(Self {
            store: DatasetStore::new(directory),
            geocoder: Mutex::new(None),
        })
    }

    /// The name of a WGS-84 point in the first of `languages` that has one, then in the place's
    /// own, then in English; `None` where there is none. It reads memory-mapped files, so call it
    /// off the main thread.
    pub fn name_at(
        &self,
        latitude: f64,
        longitude: f64,
        languages: Vec<String>,
    ) -> Result<Option<FfiPlaceName>, FfiPlacesError> {
        let languages = Languages::new(languages)?;
        let name = self.geocoder()?.point(latitude, longitude, &languages)?;
        Ok(name.map(FfiPlaceName::from))
    }

    /// What it takes to name the world's cities, with the countries `regions` (two-letter ISO
    /// 3166-1 codes) in full detail and names in `languages`. It reads every file already here
    /// to check it, so call it off the main thread.
    pub fn plan(
        &self,
        regions: Vec<String>,
        languages: Vec<String>,
    ) -> Result<Arc<FfiPlacesPlan>, FfiPlacesError> {
        let selection = Selection {
            regions,
            languages: Languages::new(languages)?,
        };
        let plan = Catalogue::pinned().plan(&selection, &self.store)?;
        Ok(Arc::new(FfiPlacesPlan { plan }))
    }

    /// The credits to show for the data on this device (required by its licences).
    pub fn credits(&self) -> Result<Vec<FfiPlaceCredit>, FfiPlacesError> {
        let credits = self.store.credits(Catalogue::pinned())?;
        Ok(credits.into_iter().map(FfiPlaceCredit::from).collect())
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl FfiPlaces {
    /// Fetch what `plan` is missing from the public mirrors. `path` is the link as the app sees
    /// it now: on one that counts bytes, or with the data saver on, the fetch is refused as
    /// [`FfiPlacesFailure::Metered`] until the user agrees and `metered_confirmed` is true.
    /// Names then change with the next [`FfiWorkspace::name_places`].
    pub async fn fetch(
        &self,
        plan: Arc<FfiPlacesPlan>,
        path: FfiPathSnapshot,
        metered_confirmed: bool,
        observer: Option<Arc<dyn FfiPlacesFetchObserver>>,
    ) -> Result<(), FfiPlacesError> {
        let mirrors = Catalogue::pinned().mirrors();
        self.fetch_from(&plan, mirrors, path, metered_confirmed, observer)
            .await
    }
}

/// How far naming a library's places has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct FfiNamingProgress {
    /// The places this call named.
    pub named: u64,
    /// The places still without a current name. Call again until it is zero.
    pub remaining: u64,
}

#[uniffi::export]
impl FfiWorkspace {
    /// Name the next batch of places with no current name in `languages`. One call is one batch,
    /// so that the app checks power, heat and the user between calls and no other workspace call
    /// waits for long.
    pub fn name_places(
        &self,
        places: Arc<FfiPlaces>,
        languages: Vec<String>,
    ) -> Result<FfiNamingProgress, FfiError> {
        let failed = |e: PlaceError| FfiError::Workspace {
            detail: e.to_string(),
        };
        let languages = Languages::new(languages).map_err(failed)?;
        let geocoder = places.geocoder().map_err(failed)?;
        self.with(|workspace| {
            let batch =
                workspace.name_places(&*geocoder, &languages, |_| ControlFlow::Break(()))?;
            Ok(FfiNamingProgress {
                named: batch.resolved,
                remaining: batch.cells - batch.resolved,
            })
        })
    }

    /// The name of where an asset was taken, from this device's cache, in the `languages` given
    /// to [`name_places`](Self::name_places). `None` until that has reached it, and for a hidden
    /// or trashed asset.
    pub fn asset_place(
        &self,
        asset_id: String,
        languages: Vec<String>,
    ) -> Result<Option<FfiPlaceName>, FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        let languages = Languages::new(languages).map_err(|e| FfiError::InvalidArgument {
            detail: e.to_string(),
        })?;
        self.with(|workspace| {
            let place = workspace.place_of(&asset_id, &languages)?;
            Ok(place.map(|StoredPlace { name, .. }| name.into()))
        })
    }
}

#[cfg(test)]
mod tests;
