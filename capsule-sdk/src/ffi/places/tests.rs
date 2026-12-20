use std::sync::atomic::{AtomicU64, Ordering};

use capsule_core::domain::GpsDatum;
use tempfile::TempDir;

use super::super::path::{FfiPathInterface, FfiPowerState, FfiThermalState};
use super::super::{FfiClientBuild, FfiDeviceTier};
use super::*;

fn places() -> (TempDir, Arc<FfiPlaces>) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("places").to_str().unwrap().to_owned();
    (dir, FfiPlaces::new(path))
}

fn english() -> Vec<String> {
    vec!["en".into()]
}

fn path(cost: FfiPathCost) -> FfiPathSnapshot {
    FfiPathSnapshot {
        cost,
        reachable: true,
        interface: FfiPathInterface::Wifi,
        power: FfiPowerState::External,
        thermal: FfiThermalState::Nominal,
        background_deadline_ms: None,
    }
}

fn failure(error: FfiPlacesError) -> FfiPlacesFailure {
    let FfiPlacesError::Failed { failure, .. } = error;
    failure
}

#[test]
fn a_point_is_named_before_anything_is_fetched() {
    let (_dir, places) = places();
    let name = places.name_at(43.6426, -79.3871, english()).unwrap();
    assert_eq!(name.unwrap().label, "Ontario, Canada");
    assert_eq!(places.name_at(30.0, -150.0, english()).unwrap(), None);
    for (lat, lon, language) in [(91.0, 0.0, "en"), (f64::NAN, 0.0, "en"), (0.0, 0.0, "?")] {
        let error = places.name_at(lat, lon, vec![language.into()]).unwrap_err();
        assert!(!error.to_string().contains("91"), "{error}");
        assert_eq!(failure(error), FfiPlacesFailure::Argument);
    }
    assert!(!places.credits().unwrap().is_empty());
}

/// Every refusal the app has to word comes before any request.
#[tokio::test]
async fn a_fetch_is_refused_until_the_app_may_run_it() {
    let (_dir, places) = places();
    let plan = places.plan(vec!["CA".into()], english()).unwrap();
    assert!(plan.download_bytes() > 0 && plan.files() > 0);
    let offline = FfiPathSnapshot {
        reachable: false,
        ..path(FfiPathCost::Unmetered)
    };
    let background = FfiPathSnapshot {
        background_deadline_ms: Some(1_000),
        ..path(FfiPathCost::Unmetered)
    };
    for (path, want) in [
        (path(FfiPathCost::Metered), FfiPlacesFailure::Metered),
        (path(FfiPathCost::Constrained), FfiPlacesFailure::Metered),
        (offline, FfiPlacesFailure::Offline),
        (background, FfiPlacesFailure::Background),
    ] {
        let refused = places.fetch(Arc::clone(&plan), path, false, None).await;
        assert_eq!(failure(refused.unwrap_err()), want);
    }
}

#[test]
fn a_region_that_is_no_code_is_an_argument_failure() {
    let (_dir, places) = places();
    let error = places.plan(vec!["Canada".into()], english()).unwrap_err();
    assert_eq!(failure(error), FfiPlacesFailure::Argument);
}

/// The geocoder opened before a fetch does not outlive it, and the observer hears the bytes.
#[tokio::test]
async fn a_failed_fetch_reopens_the_geocoder() {
    struct Heard(AtomicU64);
    impl FfiPlacesFetchObserver for Heard {
        fn on_progress(&self, _received: u64, total: u64) {
            self.0.store(total, Ordering::Relaxed);
        }
    }
    let (_dir, places) = places();
    places.name_at(0.0, 10.0, english()).unwrap();
    assert!(places.geocoder.lock().unwrap().is_some());
    let plan = places.plan(Vec::new(), english()).unwrap();
    let heard = Arc::new(Heard(AtomicU64::new(0)));
    // Not https, so the request fails before it is sent; the second is given up at once too
    // because the clock is paused.
    tokio::time::pause();
    let mirrors = ["http://127.0.0.1:9".to_owned()];
    let path = path(FfiPathCost::Unmetered);
    let observer: Arc<dyn FfiPlacesFetchObserver> = Arc::clone(&heard) as _;
    let error = places
        .fetch_from(&plan, &mirrors, path, false, Some(observer))
        .await
        .unwrap_err();
    assert_eq!(failure(error), FfiPlacesFailure::Unavailable);
    assert_eq!(heard.0.load(Ordering::Relaxed), plan.download_bytes());
    assert!(places.geocoder.lock().unwrap().is_none());
}

/// The pass ends, an asset with no location has no name, and the bad id is typed.
#[test]
fn a_library_is_named_batch_by_batch() {
    let (dir, places) = places();
    let workspace = FfiWorkspace::create(
        dir.path().join("library").to_str().unwrap().to_owned(),
        b"test-passphrase".to_vec(),
        FfiDeviceTier::LowRam,
        FfiClientBuild {
            client_id: "capsule-ffi-test".into(),
            semver: "0.0.1".into(),
        },
    )
    .unwrap();
    let album = workspace
        .ensure_album(workspace.default_album_id().unwrap(), "Camera Roll".into())
        .unwrap();
    let seal = |name: &str| {
        workspace
            .seal_asset(
                album.clone(),
                name.to_owned(),
                vec![0xFF, 0xD8, name.len() as u8],
            )
            .unwrap()
    };
    let (here, nowhere) = (seal("here.jpg"), seal("nowhere.jpg"));
    workspace
        .with(|ws| {
            let asset = uuid::Uuid::parse_str(&here).unwrap();
            Ok(ws.set_location(&asset, 43.6426, -79.3871, GpsDatum::Wgs84)?)
        })
        .unwrap();

    assert_eq!(
        workspace.asset_place(here.clone(), english()).unwrap(),
        None
    );
    let progress = workspace
        .name_places(Arc::clone(&places), english())
        .unwrap();
    assert_eq!((progress.named, progress.remaining), (1, 0));
    let again = workspace.name_places(places, english()).unwrap();
    assert_eq!((again.named, again.remaining), (0, 0));

    let place = workspace.asset_place(here, english()).unwrap().unwrap();
    assert_eq!(place.label, "Ontario, Canada");
    assert_eq!(format!("{place:?}"), "FfiPlaceName(redacted)");
    assert_eq!(workspace.asset_place(nowhere, english()).unwrap(), None);
    assert!(
        workspace
            .asset_place("not-an-id".into(), english())
            .is_err()
    );
}
