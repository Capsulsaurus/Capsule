use std::fs;

use capsule_core::import::scan::ScanResult;
use tempfile::TempDir;
use uuid::Uuid;

use super::*;
use crate::db::DatabaseDriver;
use crate::import::scanner::scan;

/// Most of these tests are of the decisions, which only the plan that reads the files has.
fn plan(
    scan: &ScanResult,
    db: &DatabaseDriver,
    config: &ImportConfig,
) -> Result<ImportActionPlan, Box<dyn std::error::Error + Send + Sync>> {
    plan_by_reading(scan, db, config, &SourceMetadataIndex::empty())
}

/// The plan of an import opens no file, so that the first is imported before the last is hashed. It
/// has the order of the one that does, and counts a file as new unless an original has its size.
#[test]
fn an_import_is_planned_without_reading_a_file() {
    use crate::import::steady::faults;

    let tmp = TempDir::new().unwrap();
    let scan = make_scan(tmp.path(), &["a.jpg", "b.jpg", "long name.jpg"]);
    let db = make_db();
    let config = ImportConfig::default();
    let read = |scan: &ScanResult| -> u64 {
        let paths = scan.candidates.iter().flat_map(|c| &c.source_paths);
        paths.map(|path| faults::bytes_read(path)).sum()
    };
    let before = read(&scan);
    let planned = super::plan(&scan, &db, &config).unwrap();
    assert_eq!(read(&scan), before, "nothing was read");
    let undecided = |(_, d): &(_, ImportDecision)| matches!(d, ImportDecision::Undecided);
    assert!(planned.actions.iter().all(undecided));
    assert_eq!(
        (planned.counts.to_import, planned.counts.total_size),
        (3, 23)
    );

    let decided = plan(&scan, &db, &config).unwrap();
    assert_eq!(read(&scan), before + 23, "each file was read once");
    let order = |plan: &ImportActionPlan| -> Vec<PathBuf> {
        let paths = plan.actions.iter().map(|(c, _)| c.primary_path().clone());
        paths.collect()
    };
    assert_eq!(order(&planned), order(&decided));
}

/// Whoever waits for a dry run hears of every file and byte, and can end it between two files.
#[test]
fn a_plan_that_reads_tells_how_far_it_is_and_can_be_stopped() {
    let tmp = TempDir::new().unwrap();
    let scan = make_scan(tmp.path(), &["a.jpg", "b.jpg", "long name.jpg"]);
    let (db, config) = (make_db(), ImportConfig::default());
    let source = SourceMetadataIndex::empty();
    let mut told = Vec::new();
    let read = |far: ReadSoFar| {
        told.push((far.files, far.bytes));
        assert_eq!((far.total_files, far.total_bytes), (3, 23));
        true
    };
    plan_by_reading_while(&scan, &db, &config, &source, read).unwrap();
    // It may be asked again while it waits for a file.
    told.dedup();
    assert_eq!(told.len(), 4);
    assert_eq!((told[0], told[3]), ((0, 0), (3, 23)));

    for last in 0..=3 {
        let go_on = |far: ReadSoFar| far.files < last;
        let stopped = plan_by_reading_while(&scan, &db, &config, &source, go_on);
        assert!(stopped.unwrap_err().is::<ReadingStopped>());
    }
}

/// A stop is heard while a file is read, and the read ends.
#[test]
fn a_plan_is_stopped_in_the_middle_of_a_file() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("long.mov");
    let size = 16 << 30;
    fs::File::create(&path).unwrap().set_len(size).unwrap();
    let scan = scan(&[tmp.path().to_path_buf()]).unwrap();
    let source = SourceMetadataIndex::empty();
    let mut asked = 0;
    let go_on = |far: ReadSoFar| {
        assert_eq!(far.files, 0);
        asked += 1;
        asked < 3
    };
    let config = ImportConfig::default();
    let stopped = plan_by_reading_while(&scan, &make_db(), &config, &source, go_on);
    assert!(stopped.unwrap_err().is::<ReadingStopped>());
}

/// Pipeline P7: what a dry run says is the same for any number of threads.
#[test]
fn a_dry_run_does_not_depend_on_the_threads() {
    use capsule_core::exif::live_photo::fixtures::{iphone_heic, iphone_mov};
    use capsule_core::media::video::fixtures::mov_recorded;

    use crate::import::dry_run::forecast;
    use crate::import::enrichment::archive_tests::contested_jpeg;
    use crate::lifecycle::jpeg;

    let tmp = TempDir::new().unwrap();
    let whole = jpeg(64, 48, None);
    let long = jpeg(1600, 1200, None);
    for at in 0..6_u32 {
        let folder = tmp.path().join(at.to_string());
        fs::create_dir(&folder).unwrap();
        let id = format!("live {at}");
        for (name, bytes) in [
            // The same in every folder.
            ("copy.jpg", whole.clone()),
            ("dated.jpg", contested_jpeg()),
            ("no end.jpg", whole[..whole.len() - 2].to_vec()),
            ("cut.jpg", long[..long.len() / 2].to_vec()),
            ("twice.jpg", [&whole[..], &whole].concat()),
            ("empty.jpg", Vec::new()),
            // One of each.
            ("pair.arw", format!("raw {at}").into_bytes()),
            ("pair.jpg", format!("jpeg {at}").into_bytes()),
            ("pair.xmp", b"<x/>".to_vec()),
            ("live.heic", iphone_heic(&id)),
            ("live.mov", iphone_mov(&id)),
            ("clip.mov", mov_recorded(3_729_215_167 + at, None)),
            ("notes.txt", vec![b'a'; 1 + at as usize * 50_000]),
        ] {
            fs::write(folder.join(name), bytes).unwrap();
        }
    }
    let scan = scan(&[tmp.path().to_path_buf()]).unwrap();
    let (db, source) = (make_db(), SourceMetadataIndex::empty());
    let config = ImportConfig::default();
    let mut reports = Vec::new();
    let mut report = |threads| {
        // Without room for two files at once, too.
        for memory in [1, 4 << 30] {
            let limits = Limits {
                threads,
                memory,
                ..Limits::default()
            };
            let plan = in_order(&scan, &config).unwrap();
            let plan = read_plan(plan, &db, &config, &source, None, limits, |_| true).unwrap();
            let forecast = forecast(&plan, &source, None, &Progress::default(), limits).unwrap();
            let seen: BTreeMap<_, _> = plan.seen.iter().collect();
            reports.push(format!(
                "{:?} {:?} {:?} {:?} {seen:?} {forecast:?}",
                plan.actions, plan.counts, plan.unfit, plan.suspects
            ));
        }
    };
    report(1);
    report(8);
    assert!(reports[0].contains("EarlierFile") && reports[0].contains("CutShort"));
    assert!(reports.iter().all(|report| *report == reports[0]));
}

/// A dry run that is made again has the same answer without reading a file twice.
#[test]
fn what_one_plan_read_the_next_does_not_read_again() {
    use crate::import::steady::faults;

    let tmp = TempDir::new().unwrap();
    let scan = make_scan(tmp.path(), &["a.jpg", "b.jpg"]);
    let db = make_db();
    let first = plan(&scan, &db, &ImportConfig::default()).unwrap();
    let changed = tmp.path().join("b.jpg");
    fs::write(&changed, "other bytes").unwrap();
    let read = |name: &str| faults::bytes_read(&tmp.path().join(name));
    let before = (read("a.jpg"), read("b.jpg"));
    let config = ImportConfig {
        known: KnownSources::read_by(&first),
        ..ImportConfig::default()
    };
    let second = plan(&scan, &db, &config).unwrap();
    assert_eq!(read("a.jpg"), before.0, "it is as it was");
    assert_eq!(read("b.jpg"), before.1 + 11, "it changed since");
    assert_eq!(second.counts.to_import, 2);

    // Of a file that both read, the newer is right.
    let known = KnownSources::read_by(&first).with(&KnownSources::read_by(&second));
    let config = ImportConfig {
        known,
        ..ImportConfig::default()
    };
    let before = (read("a.jpg"), read("b.jpg"));
    let third = plan(&scan, &db, &config).unwrap();
    assert_eq!((read("a.jpg"), read("b.jpg")), before);
    assert_eq!(third.counts.to_import, 2);
}

/// Space is refused for what is sure to be new: no size an asset has, and of files of one size one.
#[test]
fn only_sizes_that_nothing_has_are_sure_to_be_new() {
    let tmp = TempDir::new().unwrap();
    for (name, len) in [("a.jpg", 10), ("b.jpg", 10), ("c.jpg", 20), ("d.jpg", 30)] {
        fs::write(tmp.path().join(name), vec![1u8; len]).unwrap();
    }
    let scan = scan(&[tmp.path().to_path_buf()]).unwrap();
    let plan = super::plan(&scan, &make_db(), &ImportConfig::default()).unwrap();
    let sum = |held: Option<HashSet<u64>>| -> u64 {
        let sizes = plan.sure_sizes(held.as_ref());
        sizes.iter().map(|(_, size)| size).sum()
    };
    assert_eq!(sum(Some(HashSet::new())), 60);
    assert_eq!(sum(Some(HashSet::from([20]))), 40);
    assert_eq!(sum(None), 70, "with --force each file is one more");
}

fn make_db() -> DatabaseDriver {
    DatabaseDriver::open_in_memory().unwrap()
}

fn make_scan(dir: &Path, names: &[&str]) -> ScanResult {
    for name in names {
        fs::write(dir.join(name), name.as_bytes()).unwrap();
    }
    scan(&[dir.to_path_buf()]).unwrap()
}

/// A file is one error when it alone cannot be read, and none when the failure passes. A source that
/// is gone ends the plan, where every file would be an error otherwise.
#[test]
fn a_failed_read_is_retried_then_reported_and_a_gone_source_ends_the_plan() {
    use crate::import::roots::SourceGone;
    use crate::import::steady::faults::{Op, fail};

    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("share");
    fs::create_dir(&source).unwrap();
    let scan = make_scan(&source, &["a.jpg", "b.jpg", "c.jpg"]);
    let plan_now = || plan(&scan, &make_db(), &ImportConfig::default());

    fail(&source.join("a.jpg"), Op::Read, 3);
    assert_eq!(plan_now().unwrap().counts.to_import, 3);

    fail(&source.join("a.jpg"), Op::Read, 4);
    let counts = plan_now().unwrap().counts;
    assert_eq!((counts.to_import, counts.errors), (2, 1));

    fs::rename(&source, tmp.path().join("unplugged")).unwrap();
    let error = plan_now().unwrap_err();
    let SourceGone(at, file) = error.downcast_ref().unwrap();
    assert_eq!(*at, source);
    assert!(file.as_ref().unwrap().starts_with(&source));
}

#[test]
fn test_non_duplicate_gives_import() {
    let tmp = TempDir::new().unwrap();
    let db = make_db();
    let scan = make_scan(tmp.path(), &["photo.jpg"]);
    let config = ImportConfig::default();
    let plan = plan(&scan, &db, &config).unwrap();
    assert_eq!(plan.counts.to_import, 1);
    assert!(matches!(plan.actions[0].1, ImportDecision::Import));
}

#[test]
fn test_duplicate_hash_skipped() {
    let tmp = TempDir::new().unwrap();
    let db = make_db();

    // Write a file and pre-insert its hash
    let content = b"unique_photo_content";
    fs::write(tmp.path().join("photo.jpg"), content).unwrap();
    let hash = capsule_core::crypto::hash::hash_bytes(content).to_hex();

    let row = crate::db::rows::AssetRow {
        uuid: "existing-uuid".to_string(),
        asset_type: "photo".to_string(),
        capture_timestamp: 1,
        capture_utc: None,
        capture_tz_source: None,
        import_timestamp: 1,
        hash_sha256: hash,
        width: None,
        height: None,
        duration_ms: None,
        stack_id: None,
        is_stack_hidden: false,
        chromahash: None,
        dominant_color: None,
        album_id: None,
        rating: 0,
        is_deleted: false,
        deleted_at: None,
        is_hidden: false,
        caption: None,
        latitude: None,
        longitude: None,
        attached_to: None,
    };
    db.insert_asset(&row).unwrap();

    let scan = scan(&[tmp.path().to_path_buf()]).unwrap();
    let config = ImportConfig::default();
    let plan = plan(&scan, &db, &config).unwrap();

    assert_eq!(plan.counts.duplicates, 1);
    assert!(matches!(
        plan.actions[0].1,
        ImportDecision::SkipDuplicate { .. }
    ));
}

#[test]
fn total_size_sums_only_imported_candidates() {
    let tmp = TempDir::new().unwrap();
    let db = make_db();

    // Two importable files (10 + 25 bytes) and one duplicate (skipped, not counted).
    fs::write(tmp.path().join("a.jpg"), vec![1u8; 10]).unwrap();
    fs::write(tmp.path().join("b.jpg"), vec![1u8; 25]).unwrap();
    let dup_content = vec![7u8; 99];
    fs::write(tmp.path().join("dup.jpg"), &dup_content).unwrap();
    let dup_hash = capsule_core::crypto::hash::hash_bytes(&dup_content).to_hex();
    let row = crate::db::rows::AssetRow {
        uuid: "dup-uuid".to_string(),
        asset_type: "photo".to_string(),
        capture_timestamp: 1,
        capture_utc: None,
        capture_tz_source: None,
        import_timestamp: 1,
        hash_sha256: dup_hash,
        width: None,
        height: None,
        duration_ms: None,
        stack_id: None,
        is_stack_hidden: false,
        chromahash: None,
        dominant_color: None,
        album_id: None,
        rating: 0,
        is_deleted: false,
        deleted_at: None,
        is_hidden: false,
        caption: None,
        latitude: None,
        longitude: None,
        attached_to: None,
    };
    db.insert_asset(&row).unwrap();

    let scan = scan(&[tmp.path().to_path_buf()]).unwrap();
    let plan = plan(&scan, &db, &ImportConfig::default()).unwrap();

    assert_eq!(plan.counts.to_import, 2);
    assert_eq!(plan.counts.duplicates, 1);
    // Only the two imported files (10 + 25) are charged; the duplicate is not.
    assert_eq!(plan.counts.total_size, 35);
}

/// Streaming auto-detect (unit): with `available_bytes()` mocked below and above
/// `total_size + headroom`, `streaming_recommended` is set in the constrained case and clear
/// otherwise. Exercised through the pure `set_streaming_recommendation` so no real volume is
/// needed. (SSoT: pipeline doc — Validation, "Streaming auto-detect".)
#[test]
fn streaming_auto_detect_sets_recommendation_from_probe() {
    let tmp = TempDir::new().unwrap();
    let db = make_db();
    fs::write(tmp.path().join("big.jpg"), vec![1u8; 1_000]).unwrap();
    let mut plan = plan(
        &scan(&[tmp.path().to_path_buf()]).unwrap(),
        &db,
        &ImportConfig::default(),
    )
    .unwrap();
    assert_eq!(plan.counts.total_size, 1_000);
    assert_eq!(
        plan.streaming_recommended, None,
        "pure planner never sets it"
    );

    // Roomy volume: total_size + headroom (1_000 + 100) is well under available (10_000).
    assert!(!plan.set_streaming_recommendation(10_000, 100));
    assert_eq!(plan.streaming_recommended, Some(false));

    // Constrained volume: total_size + headroom (1_000 + 100) meets/exceeds available (1_050).
    assert!(plan.set_streaming_recommendation(1_050, 100));
    assert_eq!(plan.streaming_recommended, Some(true));
}

/// **Planner staged × streaming exclusion (unit).** A plan confirmed with both a
/// staged upload policy and a streaming import is rejected at confirmation; every
/// other combination is accepted. (SSoT: transfer upload doc — Upload Tiering.)
#[test]
fn staged_and_streaming_is_rejected_at_confirmation() {
    let tmp = TempDir::new().unwrap();
    let db = make_db();
    fs::write(tmp.path().join("a.jpg"), vec![1u8; 100]).unwrap();
    let plan = plan(
        &scan(&[tmp.path().to_path_buf()]).unwrap(),
        &db,
        &ImportConfig::default(),
    )
    .unwrap();

    // The one rejected combination.
    assert_eq!(
        plan.confirm_upload_policy(UploadPolicy::Staged, true),
        Err(StagedStreamingConflict)
    );
    // Every compatible combination confirms.
    assert!(
        plan.confirm_upload_policy(UploadPolicy::Staged, false)
            .is_ok()
    );
    assert!(plan.confirm_upload_policy(UploadPolicy::Full, true).is_ok());
    assert!(
        plan.confirm_upload_policy(UploadPolicy::Full, false)
            .is_ok()
    );
}

/// **Regression guard.** Codec coverage must never gate *admission*.
///
/// Capsule is a backup tool: declining to back up every HEIC because we cannot thumbnail it
/// turns a cosmetic gap into data loss. Formats with no decoder in this build —
/// HEIC/AVIF/TIFF and every RAW flavour — plan as `Import` exactly like JPEG, and so do
/// video, unrecognised extensions, extensionless and zero-byte files (issue #695), of which the
/// import finds only as it reads them that they hold nothing. There is no "unsupported" decision to
/// land in.
///
/// If someone reintroduces an admission-time codec or extension gate, this test fails.
#[test]
fn undecodable_stills_are_never_skipped_at_plan_time() {
    let tmp = TempDir::new().unwrap();
    let db = make_db();
    fs::write(tmp.path().join("empty.dat"), b"").unwrap();
    // Distinct stems: same-stem files are grouped into a single candidate.
    let scan = make_scan(
        tmp.path(),
        &[
            "a.jpg", "b.png", "c.heic", "d.avif", "e.tiff", "f.ARW", "g.dng", "h.CR2", "i.mp4",
            "j.mov", "k.pdf", "l.xyz", "README",
        ],
    );

    let plan = plan(&scan, &db, &ImportConfig::default()).unwrap();

    assert_eq!(plan.counts.errors, 0);
    assert_eq!(
        plan.counts.to_import, 13,
        "every file that holds anything is admitted regardless of codec coverage or extension"
    );
    assert!(
        plan.actions
            .iter()
            .all(|(_, d)| matches!(d, ImportDecision::Import)),
        "every candidate must plan as Import"
    );
    // Bytes that are not there are no original.
    assert!(
        matches!(&plan.unfit[..], [(path, ImportOutcome::Empty(crate::import::EmptyFile::OtherNoBytes))] if path.ends_with("empty.dat"))
    );
    // Undecodable originals are charged against the import byte total like any other file —
    // they really are being copied into the library.
    assert!(plan.counts.total_size > 0);
}

#[test]
fn test_force_reimport_duplicates() {
    let tmp = TempDir::new().unwrap();
    let db = make_db();

    let content = b"reimport_me";
    fs::write(tmp.path().join("photo.jpg"), content).unwrap();
    let hash = capsule_core::crypto::hash::hash_bytes(content).to_hex();

    let row = crate::db::rows::AssetRow {
        uuid: "existing-uuid2".to_string(),
        asset_type: "photo".to_string(),
        capture_timestamp: 1,
        capture_utc: None,
        capture_tz_source: None,
        import_timestamp: 1,
        hash_sha256: hash,
        width: None,
        height: None,
        duration_ms: None,
        stack_id: None,
        is_stack_hidden: false,
        chromahash: None,
        dominant_color: None,
        album_id: None,
        rating: 0,
        is_deleted: false,
        deleted_at: None,
        is_hidden: false,
        caption: None,
        latitude: None,
        longitude: None,
        attached_to: None,
    };
    db.insert_asset(&row).unwrap();

    let scan = scan(&[tmp.path().to_path_buf()]).unwrap();
    let config = ImportConfig {
        force_reimport_duplicates: true,
        ..ImportConfig::default()
    };
    let plan = plan(&scan, &db, &config).unwrap();

    assert_eq!(
        plan.counts.to_import, 1,
        "force_reimport should produce Import action"
    );
}

/// The planner consumes the resolution context instead of a raw album id, and
/// records **which rule fired** so a surprising destination is explainable from the plan
/// alone (SSoT: organization § The Default Album).
#[test]
fn plan_records_the_resolved_album_and_the_rule_that_chose_it() {
    use capsule_core::import::default_album::ResolutionRule;

    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("a.jpg"), b"aaa").unwrap();
    let db = DatabaseDriver::open_in_memory().unwrap();
    let scan = scan(&[tmp.path().to_path_buf()]).unwrap();

    let derived = Uuid::from_u128(0x33);
    let pick = Uuid::from_u128(0x11);

    // Bound with only the derived de facto album: the terminal rule fires.
    let mut config = ImportConfig {
        album: DefaultAlbumContext::derived(derived),
        ..ImportConfig::default()
    };
    let recorded = plan(&scan, &db, &config).unwrap().album.unwrap();
    assert_eq!(recorded.album_id, derived);
    assert_eq!(recorded.rule, ResolutionRule::DerivedDeFacto);

    // An explicit pick outranks it, and that is what the plan records.
    config.album.explicit_pick = Some(pick);
    let recorded = plan(&scan, &db, &config).unwrap().album.unwrap();
    assert_eq!(recorded.album_id, pick);
    assert_eq!(recorded.rule, ResolutionRule::ExplicitPick);

    // An unbound context records nothing — the executor binds the library's derived
    // album and runs the same resolution. Planning still succeeds.
    let plan_unbound = plan(&scan, &db, &ImportConfig::default()).unwrap();
    assert!(plan_unbound.album.is_none());
    assert_eq!(plan_unbound.counts.to_import, 1);
}

/// Planning is deterministic in the destination too: the same context yields the same
/// recorded resolution on every run.
#[test]
fn recorded_resolution_is_deterministic_across_runs() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("a.jpg"), b"aaa").unwrap();
    let db = DatabaseDriver::open_in_memory().unwrap();
    let scan = scan(&[tmp.path().to_path_buf()]).unwrap();
    let config = ImportConfig {
        album: DefaultAlbumContext {
            owner_default_album_id: Some(Uuid::from_u128(0x22)),
            ..DefaultAlbumContext::derived(Uuid::from_u128(0x33))
        },
        ..ImportConfig::default()
    };

    let first = plan(&scan, &db, &config).unwrap().album;
    for _ in 0..4 {
        assert_eq!(plan(&scan, &db, &config).unwrap().album, first);
    }
}

/// Pipeline O2: the newest file first, then the shallower, then the smaller; never scan order.
#[test]
fn candidates_run_newest_first_then_shallowest_then_smallest() {
    use std::time::{Duration, SystemTime};

    let tmp = TempDir::new().unwrap();
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let new = old + Duration::from_secs(60);
    fs::create_dir_all(tmp.path().join("deep/er")).unwrap();
    for (name, size, modified) in [
        ("a-old-large.jpg", 30, old),
        ("deep/er/b-old-tiny.jpg", 1, old),
        ("c-old-small.pdf", 10, old),
        ("deep/er/z-newest.mp4", 99, new),
    ] {
        let path = tmp.path().join(name);
        // Distinct bytes, so none is a duplicate of another.
        fs::write(&path, name.repeat(size)).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }
    let plan = plan(
        &scan(&[tmp.path().to_path_buf()]).unwrap(),
        &make_db(),
        &ImportConfig::default(),
    )
    .unwrap();
    let order: Vec<String> = plan
        .actions
        .iter()
        .map(|(c, _)| {
            c.primary_path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        order,
        [
            "z-newest.mp4",
            "c-old-small.pdf",
            "a-old-large.jpg",
            "b-old-tiny.jpg"
        ]
    );
}

/// Pipeline P2 within one run: the first copy in the order of the plan is imported and counted,
/// the others name it, and the plan is the same on every run.
#[test]
fn identical_files_are_planned_and_counted_once() {
    let tmp = TempDir::new().unwrap();
    for dir in ["", "deep/", "deep/er/"] {
        fs::create_dir_all(tmp.path().join(dir)).unwrap();
        let path = tmp.path().join(format!("{dir}a.jpg"));
        fs::write(&path, vec![7u8; 40]).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
    }
    fs::write(tmp.path().join("b.jpg"), vec![8u8; 5]).unwrap();
    let db = make_db();
    let planned = || {
        let scanned = scan(&[tmp.path().to_path_buf()]).unwrap();
        plan(&scanned, &db, &ImportConfig::default()).unwrap()
    };
    let first = planned();
    assert_eq!((first.counts.to_import, first.counts.duplicates), (2, 2));
    assert_eq!(first.counts.total_size, 45);

    let earlier = Holder::EarlierFile {
        path: tmp.path().join("a.jpg"),
        hash: hash_bytes(&[7u8; 40]),
    };
    for (candidate, decision) in &first.actions[2..] {
        assert_eq!(decision.holder(candidate.primary_path()), Some(&earlier));
        assert!(!decision.imports() && decision.awaits_earlier_file());
        assert!(
            decision.settled_outcomes(candidate).is_empty(),
            "no asset has its bytes yet"
        );
    }
    let shape = |plan: &ImportActionPlan| format!("{:?}", plan.actions);
    assert_eq!(shape(&planned()), shape(&first));
}

/// `--force` imports every file, copies included.
#[test]
fn force_imports_each_copy() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("a.jpg"), b"same").unwrap();
    fs::write(tmp.path().join("b.jpg"), b"same").unwrap();
    let config = ImportConfig {
        force_reimport_duplicates: true,
        ..ImportConfig::default()
    };
    let scanned = scan(&[tmp.path().to_path_buf()]).unwrap();
    let plan = plan(&scanned, &make_db(), &config).unwrap();
    assert_eq!((plan.counts.to_import, plan.counts.duplicates), (2, 0));
}

/// A folder named beside its parent is read twice, but each of its files is one file and no copy
/// of itself, in the scan's totals as in the plan.
#[test]
fn a_path_from_overlapping_sources_is_one_file() {
    let tmp = TempDir::new().unwrap();
    let inner = tmp.path().join("inner");
    fs::create_dir(&inner).unwrap();
    fs::write(inner.join("a.jpg"), b"jpeg").unwrap();
    fs::write(inner.join("a.arw"), b"raw").unwrap();
    fs::write(inner.join("b.jpg"), b"other").unwrap();
    let scanned = scan(&[tmp.path().to_path_buf(), inner]).unwrap();
    assert_eq!((scanned.candidates.len(), scanned.total_files()), (2, 3));
    let plan = plan(&scanned, &make_db(), &ImportConfig::default()).unwrap();
    assert_eq!((plan.counts.to_import, plan.counts.duplicates), (2, 0));
    assert_eq!(plan.counts.total_size, 12);
    let files: usize = plan.actions.iter().map(|(c, _)| c.members.len()).sum();
    assert_eq!(files, 3);
}
