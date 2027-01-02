//! The stage events of one import, and the provisional thumbnail they announce.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tempfile::TempDir;

use super::*;
use crate::import::{StageEvent, StageObserver};
use crate::library::paths::provisional_dir;
use crate::library::provisional_thumbnail_path;
use crate::lifecycle::derivatives::tests::jpeg;
use crate::lifecycle::fast_workspace;

/// Records every event, with whether the provisional file and the finished original existed when
/// it arrived. Its clock ticks one millisecond per reading.
struct Recorder {
    root: PathBuf,
    listening: bool,
    ticks: AtomicU64,
    seen: Mutex<Vec<(StageEvent, bool, bool)>>,
}

impl Recorder {
    fn new(root: &Path, listening: bool) -> Arc<Self> {
        Arc::new(Self {
            root: root.to_path_buf(),
            listening,
            ticks: AtomicU64::new(0),
            seen: Mutex::default(),
        })
    }

    fn stages(&self) -> Vec<ImportStage> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.0.stage)
            .collect()
    }
}

impl StageObserver for Recorder {
    fn is_observed(&self) -> bool {
        self.listening
    }

    fn now(&self) -> Duration {
        Duration::from_millis(self.ticks.fetch_add(1, Ordering::Relaxed))
    }

    fn stage(&self, event: StageEvent) {
        let provisional = provisional_thumbnail_path(&self.root, &event.asset_id).is_file();
        let stem = event.asset_id.simple().to_string();
        let original = walkdir::WalkDir::new(self.root.join("media"))
            .into_iter()
            .filter_map(std::result::Result::ok)
            .any(|e| *e.file_name() == *format!("{stem}.jpg"));
        self.seen
            .lock()
            .unwrap()
            .push((event, provisional, original));
    }
}

fn photo(dir: &Path) -> PathBuf {
    let path = dir.join("a.jpg");
    fs::write(&path, jpeg(640, 480, None)).unwrap();
    path
}

/// The picture is on disk while the original is still unsealed, and only until the signed
/// derivative stands in for it. Times come from the injected clock, in order.
#[test]
fn a_thumbnail_shows_before_the_original_is_committed_and_goes_with_the_commit() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let recorder = Recorder::new(lib.path(), true);
    ws.observe_import(Some(recorder.clone()));

    let asset = ws.import_asset(album, &photo(src.path())).unwrap();

    assert_eq!(
        recorder.stages(),
        [
            ImportStage::Queued,
            ImportStage::Processing,
            ImportStage::ThumbnailReady,
            ImportStage::Encrypting,
            ImportStage::Signing,
            ImportStage::Done,
        ]
    );
    let seen = recorder.seen.lock().unwrap();
    assert!(seen.iter().all(|(e, ..)| e.asset_id == asset));
    // The first two are one moment: the file is waited for no longer, and its work begins.
    let times: Vec<u64> = seen.iter().map(|(e, ..)| e.at_us).collect();
    assert_eq!(times, [0, 0, 1000, 2000, 3000, 4000]);
    let (_, provisional, original) = seen[2];
    assert!(
        provisional && !original,
        "shown before the original is kept"
    );
    let (_, provisional, original) = seen[5];
    assert!(
        !provisional && original,
        "replaced once the asset is signed"
    );
}

/// A failed import says so and leaves no thumbnail of it behind; an unobserved one makes none.
#[test]
fn a_failure_is_a_stage_and_nothing_is_made_for_nobody() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();

    let deaf = Recorder::new(lib.path(), false);
    ws.observe_import(Some(deaf.clone()));
    ws.import_asset(album, &photo(src.path())).unwrap();
    assert!(deaf.stages().is_empty());
    assert!(!provisional_dir(lib.path()).exists());

    let recorder = Recorder::new(lib.path(), true);
    ws.observe_import(Some(recorder.clone()));
    // An album that is not there fails after the pixels were decoded.
    assert!(ws.import_asset(Uuid::now_v7(), &photo(src.path())).is_err());
    assert_eq!(recorder.stages().last(), Some(&ImportStage::Failed));
    assert!(recorder.stages().contains(&ImportStage::ThumbnailReady));
    assert_eq!(
        fs::read_dir(provisional_dir(lib.path())).unwrap().count(),
        0
    );
}

/// Whoever listens hears of a file before it is read, so a read that fails takes the time it took.
#[test]
fn a_failed_read_is_announced_before_it_and_ends_after_it() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let recorder = Recorder::new(lib.path(), true);
    ws.observe_import(Some(recorder.clone()));

    assert!(
        ws.import_asset(album, &lib.path().join("none.jpg"))
            .is_err()
    );

    assert_eq!(
        recorder.stages(),
        [
            ImportStage::Queued,
            ImportStage::Processing,
            ImportStage::Failed
        ]
    );
    let seen = recorder.seen.lock().unwrap();
    let times: Vec<u64> = seen.iter().map(|(e, ..)| e.at_us).collect();
    assert_eq!(times, [0, 0, 1000]);
}

/// What a crash leaves is swept by the next open, and an event serializes without a path.
#[test]
fn a_left_over_provisional_thumbnail_is_swept_on_open() {
    let lib = TempDir::new().unwrap();
    drop(fast_workspace(lib.path()));
    let id = Uuid::now_v7();
    let left = provisional_thumbnail_path(lib.path(), &id);
    fs::create_dir_all(left.parent().unwrap()).unwrap();
    fs::write(&left, b"pixels").unwrap();
    crate::library::scrub::scrub_import_staging(lib.path());
    assert!(!left.exists());

    let event = StageEvent {
        asset_id: id,
        at_us: 7,
        stage: ImportStage::ThumbnailReady,
    };
    assert_eq!(
        serde_json::to_value(event).unwrap(),
        serde_json::json!({ "asset_id": id, "at_us": 7, "stage": "thumbnail_ready" })
    );
}
