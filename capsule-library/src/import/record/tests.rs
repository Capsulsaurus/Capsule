use std::collections::BTreeSet;
use std::time::Duration;

use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::import::scan::ScanNote;
use tempfile::TempDir;

use super::*;
use crate::import::{
    CancellationToken, ImportActionPlan, ImportConfig, ImportStage, SourceMetadataIndex,
    StageEvent, StageObserver, execute, plan, plan_by_reading, scan_paths,
};
use crate::lifecycle::Workspace;

thread_local! {
    /// How many more lines are written before one fails.
    static FAILS_IN: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// Make the write of one line of a record fail on this thread, after `lines` more are written.
pub(in crate::import) fn fail_write_after(lines: u32) {
    FAILS_IN.set(Some(lines));
}

/// Whether the write of this line is to fail.
pub(super) fn write_fails() -> bool {
    FAILS_IN.with(|left| {
        let now = left.get();
        left.set(now.and_then(|n| n.checked_sub(1)));
        now == Some(0)
    })
}

const KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

fn create(root: &Path) -> Workspace {
    let mut ws = Workspace::create_with_params(root, b"passphrase", KDF).unwrap();
    let default = ws.default_album_id();
    ws.create_album_with_id(default, "Imports").unwrap();
    ws
}

fn reopen(root: &Path) -> Workspace {
    Workspace::open(root, b"passphrase", KDF).unwrap()
}

fn import_with(ws: &mut Workspace, src: &Path, config: &ImportConfig, cancel: &CancellationToken) {
    let scan = scan_paths(&[src.to_path_buf()]).unwrap();
    let plan = plan(&scan, ws.db(), config).unwrap();
    execute(&plan, ws, config, |_| {}, cancel).unwrap();
}

fn import(ws: &mut Workspace, src: &Path) {
    import_with(ws, src, &ImportConfig::default(), &CancellationToken::new());
}

fn runs(root: &Path) -> Vec<RecordedRun> {
    let records = ImportRecords::of(root);
    let ids = records.run_ids().unwrap();
    ids.into_iter().map(|id| records.run(id).unwrap()).collect()
}

fn outcome_of(run: &RecordedRun, name: &str) -> (RecordedOutcome, Option<Uuid>) {
    let file = run
        .files
        .iter()
        .find(|f| f.path.ends_with(name))
        .unwrap_or_else(|| panic!("{name} is not in {run:?}"));
    (file.outcome, file.asset_id)
}

/// Every run ended, every file called imported is in the library with the recorded bytes, and
/// every asset of the library is one that a run says it imported.
fn assert_agrees(ws: &Workspace) {
    let mut named = BTreeSet::new();
    for run in runs(ws.root()) {
        assert_ne!(run.state, RunState::Running);
        for file in run.files {
            assert_ne!(file.outcome, RecordedOutcome::Pending, "{file:?}");
            if file.outcome == RecordedOutcome::Imported {
                let id = file.asset_id.unwrap();
                let hash = ws.asset(&id).expect("in the library").sidecar.hash;
                assert_eq!(file.sha256, Some(hash.to_hex()));
                named.insert(id);
            } else if file.outcome == RecordedOutcome::Duplicate {
                assert!(ws.asset(&file.asset_id.unwrap()).is_some());
            }
        }
    }
    assert_eq!(named, ws.asset_ids().into_iter().collect());
}

#[test]
fn a_run_records_every_file_with_its_asset() {
    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    fs::create_dir(src.path().join("Rome 2004")).unwrap();
    fs::write(src.path().join("Rome 2004/a.jpg"), b"one").unwrap();
    fs::write(src.path().join("a copy.jpg"), b"one").unwrap();
    fs::create_dir(src.path().join("Oslo")).unwrap();
    fs::write(src.path().join("Oslo/b.jpg"), b"four").unwrap();
    let mut ws = create(lib.path());

    import(&mut ws, src.path());

    let run = runs(lib.path()).remove(0);
    assert_eq!(run.state, RunState::Completed);
    assert_eq!(run.mode, ImportMode::Copy);
    assert!(run.ended_at.is_some());
    assert_eq!(run.damaged_lines, 0);
    assert_eq!(run.counts()[&RecordedOutcome::Imported], 2);
    assert_eq!(run.counts()[&RecordedOutcome::Duplicate], 1);
    let first = outcome_of(&run, "Rome 2004/a.jpg").1;
    assert!(first.is_some());
    assert_eq!(first, outcome_of(&run, "a copy.jpg").1);
    let oslo = run.files.iter().find(|f| f.path.ends_with("Oslo/b.jpg"));
    let oslo = oslo.unwrap();
    let meta = fs::metadata(src.path().join("Oslo/b.jpg")).unwrap();
    assert_eq!(oslo.path, src.path().join("Oslo/b.jpg"));
    assert_eq!(oslo.size, Some(4));
    assert_eq!(
        oslo.modified,
        Some(Timestamp::try_from(meta.modified().unwrap()).unwrap())
    );
    assert_agrees(&ws);

    // A run that imports nothing is recorded too: it says which asset has each file.
    import(&mut ws, src.path());
    let again = runs(lib.path()).remove(1);
    assert_eq!(again.counts()[&RecordedOutcome::Duplicate], 3);
    assert_eq!(outcome_of(&again, "Rome 2004/a.jpg").1, first);
    assert_agrees(&ws);
}

#[test]
fn a_file_that_fails_and_a_cancelled_run_are_recorded_as_such() {
    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    fs::write(src.path().join("a.jpg"), b"one").unwrap();
    fs::write(src.path().join("gone.jpg"), b"two").unwrap();
    let mut ws = create(lib.path());
    let scan = scan_paths(&[src.path().to_path_buf()]).unwrap();
    let config = ImportConfig::default();
    let plan = plan(&scan, ws.db(), &config).unwrap();
    fs::remove_file(src.path().join("gone.jpg")).unwrap();
    execute(&plan, &mut ws, &config, |_| {}, &CancellationToken::new()).unwrap();

    let cancel = CancellationToken::new();
    cancel.cancel();
    import_with(&mut ws, src.path(), &config, &cancel);

    let all = runs(lib.path());
    assert_eq!(
        outcome_of(&all[0], "gone.jpg"),
        (RecordedOutcome::Failed, None)
    );
    assert!(all[0].files.iter().any(|f| f.reason.is_some()));
    assert_eq!(all[1].state, RunState::Stopped);
    assert!(all[1].files.is_empty());
    assert_agrees(&ws);
}

/// A plan to import `a.jpg`, with a note of each kind, a file the plan could not read, and a pair
/// whose primary it could not read.
pub(in crate::import) fn plan_with_notes_and_unreadable_files(
    src: &Path,
    ws: &Workspace,
) -> ImportActionPlan {
    for name in ["a.jpg", "gone.jpg", "pair.arw", "pair.jpg"] {
        fs::write(src.join(name), name).unwrap();
    }
    let mut scan = scan_paths(&[src.to_path_buf()]).unwrap();
    // The importers make these from an export; a scan of a folder makes none.
    scan.notes = [
        ("alone.json", ScanNote::SidecarWithoutPair),
        ("ambiguous.json", ScanNote::AmbiguousSidecar),
        (
            "broken.json",
            ScanNote::UnreadableSidecar("not JSON".into()),
        ),
        (
            "manifest.json",
            ScanNote::UnreadableManifest("timed out".into()),
        ),
    ]
    .map(|(name, note)| (src.join(name), note))
    .into();
    for (path, _) in &scan.notes {
        fs::write(path, b"noted").unwrap();
    }
    // Gone before the plan, which is what reports them.
    fs::remove_file(src.join("gone.jpg")).unwrap();
    fs::remove_file(src.join("pair.jpg")).unwrap();

    let plan = plan(&scan, ws.db(), &ImportConfig::default()).unwrap();
    assert_eq!(plan.actions.len(), 3);
    plan
}

/// The one run of `ws` has a line for every file of [`plan_with_notes_and_unreadable_files`], each
/// with its own outcome, asset and reason.
pub(in crate::import) fn assert_notes_and_unreadable_files_recorded(src: &Path, ws: &Workspace) {
    let [asset] = ws.asset_ids()[..] else {
        panic!("{:?}", ws.asset_ids());
    };
    let [run] = &runs(ws.root())[..] else {
        panic!("not one run");
    };
    assert_eq!(run.state, RunState::Completed);
    assert_eq!(run.damaged_lines, 0);

    let unreadable = |name: &str| {
        let path = src.join(name);
        let error = File::open(&path).unwrap_err();
        format!("failed to read {}: {error}", path.display())
    };
    let without_primary = format!(
        "not imported: {}, the primary file of its stack, could not be read",
        src.join("pair.jpg").display()
    );
    let unparsed = "the metadata sidecar cannot be parsed: not JSON".to_owned();
    let no_manifest = "the manifest of the export could not be read, so names alone decided which \
                       XMP files are the export's own, and one that you attached may have been \
                       left out: timed out"
        .to_owned();
    let expected = [
        ("a.jpg", RecordedOutcome::Imported, Some(asset), None),
        (
            "alone.json",
            RecordedOutcome::SidecarWithoutPair,
            None,
            None,
        ),
        (
            "ambiguous.json",
            RecordedOutcome::SidecarWithoutPair,
            None,
            None,
        ),
        ("broken.json", RecordedOutcome::Failed, None, Some(unparsed)),
        (
            "gone.jpg",
            RecordedOutcome::Failed,
            None,
            Some(unreadable("gone.jpg")),
        ),
        (
            "manifest.json",
            RecordedOutcome::Failed,
            None,
            Some(no_manifest),
        ),
        (
            "pair.arw",
            RecordedOutcome::Failed,
            None,
            Some(without_primary),
        ),
        (
            "pair.jpg",
            RecordedOutcome::Failed,
            None,
            Some(unreadable("pair.jpg")),
        ),
    ]
    .map(|(name, outcome, asset, reason)| (src.join(name), outcome, asset, reason));
    let mut lines: Vec<_> = run
        .files
        .iter()
        .map(|f| (f.path.clone(), f.outcome, f.asset_id, f.reason.clone()))
        .collect();
    lines.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(lines, expected);

    // A note's line has what the plan saw of the file.
    for name in [
        "alone.json",
        "ambiguous.json",
        "broken.json",
        "manifest.json",
    ] {
        let file = run.files.iter().find(|f| f.path == src.join(name)).unwrap();
        assert_eq!(file.size, Some(5), "{name}");
        assert!(file.modified.is_some(), "{name}");
    }
}

#[test]
fn a_run_records_the_notes_and_the_unreadable_files_of_its_plan() {
    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = create(lib.path());
    let plan = plan_with_notes_and_unreadable_files(src.path(), &ws);
    let (config, cancel) = (ImportConfig::default(), CancellationToken::new());

    execute(&plan, &mut ws, &config, |_| {}, &cancel).unwrap();

    assert_notes_and_unreadable_files_recorded(src.path(), &ws);
    assert_agrees(&ws);
}

/// An asset nothing names the source of is what the record exists to prevent. A run that cannot
/// begin its record imports nothing, and a file whose line fails is not imported.
#[test]
fn a_file_that_cannot_be_recorded_is_not_imported() {
    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    fs::write(src.path().join("a.jpg"), b"one").unwrap();
    fs::write(src.path().join("b.jpg"), b"two").unwrap();
    let mut ws = create(lib.path());
    let scan = scan_paths(&[src.path().to_path_buf()]).unwrap();
    let config = ImportConfig::default();
    let plan = plan(&scan, ws.db(), &config).unwrap();
    let mut run = || execute(&plan, &mut ws, &config, |_| {}, &CancellationToken::new());

    let dir = lib.path().join(RECORDS_DIR);
    fs::remove_dir(&dir).unwrap();
    fs::write(&dir, b"in the way").unwrap();
    assert!(run().is_err());
    fs::remove_file(&dir).unwrap();

    // The first line of the first file.
    fail_write_after(0);
    let summary = run().unwrap();
    assert_eq!((summary.imported_count(), summary.error_count()), (1, 1));
    assert_eq!(ws.asset_ids().len(), 1);
    let run = runs(lib.path()).remove(0);
    assert_eq!(run.damaged_lines, 1);
    assert_eq!(run.counts()[&RecordedOutcome::Failed], 1);
    assert_eq!(run.counts()[&RecordedOutcome::Imported], 1);
    assert_agrees(&ws);
}

/// The import stands, and the record is not closed over the question: the next open answers it.
#[test]
fn an_outcome_that_could_not_be_written_is_settled_by_the_next_open() {
    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    fs::write(src.path().join("a.jpg"), b"one").unwrap();
    let mut ws = create(lib.path());
    // The second line of the file.
    fail_write_after(1);
    import(&mut ws, src.path());
    assert_eq!(ws.asset_ids().len(), 1);
    assert_eq!(runs(lib.path())[0].state, RunState::Running);

    drop(ws);
    assert_agrees(&reopen(lib.path()));
}

/// No entry of a backup is the record, or holds a path from it. The path is long enough that no
/// entry has it by chance.
#[test]
fn a_backup_does_not_carry_the_record() {
    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let folder = src.path().join("Holiday with Ada Lovelace");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("a.jpg"), b"one").unwrap();
    let mut ws = create(lib.path());
    import(&mut ws, src.path());
    let out = src.path().join("backup.tar");
    ws.export_backup_with_params(&out, b"pw", KDF).unwrap();

    let mut archive = tar::Archive::new(File::open(&out).unwrap());
    let mut entries = 0;
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        assert!(!name.contains("imports"), "{name}");
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        let found = bytes.windows(12).any(|part| part == b"Ada Lovelace");
        assert!(!found, "{name}");
        entries += 1;
    }
    assert!(entries > 0);
}

#[test]
fn a_second_copy_the_source_read_reports_names_the_asset_of_the_first() {
    let dir = TempDir::new().unwrap();
    let (first, second) = (Path::new("/part1/a.jpg"), Path::new("/part2/a.jpg"));
    let mut record = RunRecorder::start(dir.path(), ImportMode::Copy).unwrap();
    // Reported before anything is imported, so the asset is not known yet.
    record.skipped(
        second,
        SeenSource::default(),
        &ImportOutcome::CopySkipped {
            of: first.to_path_buf(),
        },
    );
    let id = Uuid::now_v7();
    record
        .importing(first, SeenSource::default(), id, None)
        .unwrap();
    record.imported(id, None);
    record.end(RunState::Completed);

    let run = runs(dir.path()).remove(0);
    assert_eq!(
        outcome_of(&run, "part2/a.jpg"),
        (RecordedOutcome::Duplicate, Some(id))
    );
}

/// The record cut at every byte, as a kill or a power cut may leave it, settles to agree with a
/// library that has the first file's asset and not the second's.
#[test]
fn a_record_cut_at_any_byte_is_settled_from_the_library() {
    let dir = TempDir::new().unwrap();
    let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
    let hash = Hash32([7; 32]);
    let mut record = RunRecorder::start(dir.path(), ImportMode::Copy).unwrap();
    let run_id = record.run_id;
    let path = record_path(dir.path(), run_id);
    // The header is renamed into place whole, so no cut falls inside it.
    let header = fs::metadata(&path).unwrap().len() as usize;
    let unseen = SeenSource::default;
    record
        .importing(Path::new("/src/a.jpg"), unseen(), a, None)
        .unwrap();
    let a_begun = fs::metadata(&path).unwrap().len() as usize;
    record.imported(a, Some(hash));
    record
        .importing(Path::new("/src/b.jpg"), unseen(), b, None)
        .unwrap();
    let b_begun = fs::metadata(&path).unwrap().len() as usize;
    drop(record);
    let whole = fs::read(&path).unwrap();
    let held = |id: &Uuid| (*id == a).then_some(hash);

    for cut in header..=whole.len() {
        fs::write(&path, &whole[..cut]).unwrap();
        settle(dir.path(), &HashSet::new(), held);
        let settled = fs::read(&path).unwrap();
        // Settled once: the next open has nothing to add.
        settle(dir.path(), &HashSet::new(), held);
        assert_eq!(fs::read(&path).unwrap(), settled, "cut at {cut}");

        let run = ImportRecords::of(dir.path()).run(run_id).unwrap();
        assert_eq!(run.state, RunState::Interrupted, "cut at {cut}");
        let outcomes: Vec<_> = run.files.iter().map(|f| (f.outcome, f.asset_id)).collect();
        let mut expected = Vec::new();
        if cut >= a_begun {
            expected.push((RecordedOutcome::Imported, Some(a)));
        }
        if cut >= b_begun {
            expected.push((RecordedOutcome::Interrupted, None));
        }
        // A line that lost only its newline is whole again once the settling adds one.
        if cut + 1 == a_begun || cut + 1 == b_begun {
            assert!(outcomes.len() >= expected.len(), "cut at {cut}");
        } else {
            assert_eq!(outcomes, expected, "cut at {cut}");
        }
        assert!(
            run.files
                .iter()
                .all(|f| f.outcome != RecordedOutcome::Pending),
            "cut at {cut}"
        );
    }
}

#[test]
fn a_record_of_a_newer_version_is_left_as_it_is() {
    let dir = TempDir::new().unwrap();
    let run_id = Uuid::now_v7();
    fs::create_dir_all(dir.path().join(RECORDS_DIR)).unwrap();
    let path = record_path(dir.path(), run_id);
    let text = "{\"event\":\"begin\",\"format\":3}\n{\"half";
    fs::write(&path, text).unwrap();

    settle(dir.path(), &HashSet::new(), |_| None);

    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    assert!(matches!(
        ImportRecords::of(dir.path()).run(run_id),
        Err(RecordError::Newer(3))
    ));
    assert!(
        ImportRecords::of(dir.path())
            .known_sources()
            .unwrap()
            .0
            .is_empty()
    );
}

#[test]
fn an_outcome_of_a_newer_version_keeps_its_path() {
    let dir = TempDir::new().unwrap();
    let record = RunRecorder::start(dir.path(), ImportMode::Copy).unwrap();
    let path = record_path(dir.path(), record.run_id);
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str(
        "{\"event\":\"file\",\"path\":\"/a\",\"size\":1,\"modified\":null,\"outcome\":\"new\"}\n",
    );
    fs::write(&path, text).unwrap();

    let run = runs(dir.path()).remove(0);
    assert_eq!(outcome_of(&run, "a"), (RecordedOutcome::Unknown, None));
}

#[cfg(unix)]
#[test]
fn a_path_that_is_not_text_is_kept_exactly() {
    use std::os::unix::ffi::OsStrExt as _;
    let dir = TempDir::new().unwrap();
    let odd = Path::new(std::ffi::OsStr::from_bytes(b"/src/caf\xe9.jpg"));
    let mut record = RunRecorder::start(dir.path(), ImportMode::Copy).unwrap();
    record
        .importing(odd, SeenSource::default(), Uuid::now_v7(), None)
        .unwrap();
    assert_eq!(runs(dir.path())[0].files[0].path, odd);
}

/// The skip is only for a path whose size and time are the recorded ones, and it changes no
/// decision: the hash it saves is looked up in the library like any other.
#[test]
fn an_unchanged_source_is_skipped_without_being_read_and_a_changed_one_is_not() {
    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let photo = src.path().join("a.jpg");
    fs::write(&photo, b"one").unwrap();
    let stamp = fs::metadata(&photo).unwrap().modified().unwrap();
    let mut ws = create(lib.path());
    import(&mut ws, src.path());
    let asset = ws.asset_ids()[0];

    let configured = |ws: &Workspace, known: bool| ImportConfig {
        known: if known {
            ImportRecords::of(ws.root()).known_sources().unwrap()
        } else {
            KnownSources::default()
        },
        ..ImportConfig::default()
    };
    let decide = |ws: &Workspace, known: bool| {
        let scan = scan_paths(&[src.path().to_path_buf()]).unwrap();
        let source = SourceMetadataIndex::empty();
        let plan = plan_by_reading(&scan, ws.db(), &configured(ws, known), &source);
        plan.unwrap()
    };
    // Other bytes behind the same size and time: only a run that reads them can tell. This is
    // what the check misses, and why it is asked for.
    fs::write(&photo, b"two").unwrap();
    let file = File::options().write(true).open(&photo).unwrap();
    file.set_modified(stamp).unwrap();
    assert_eq!(decide(&ws, true).counts.duplicates, 1);
    assert_eq!(decide(&ws, false).counts.to_import, 1);

    let read = crate::import::steady::faults::bytes_read(&photo);
    let config = configured(&ws, true);
    let scan = scan_paths(&[src.path().to_path_buf()]).unwrap();
    let planned = plan(&scan, ws.db(), &config).unwrap();
    let done = execute(
        &planned,
        &mut ws,
        &config,
        |_| {},
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(done.duplicate_count(), 1);
    let now = crate::import::steady::faults::bytes_read(&photo);
    assert_eq!(now, read, "the run itself does not read it either");

    file.set_modified(stamp + Duration::from_secs(1)).unwrap();
    assert_eq!(
        decide(&ws, true).counts.to_import,
        1,
        "another time is read"
    );
    fs::write(&photo, b"longer").unwrap();
    file.set_modified(stamp).unwrap();
    assert_eq!(
        decide(&ws, true).counts.to_import,
        1,
        "another size is read"
    );

    // An asset that is gone from the library is imported again.
    fs::write(&photo, b"one").unwrap();
    file.set_modified(stamp).unwrap();
    assert_eq!(decide(&ws, true).counts.duplicates, 1);
    ws.soft_delete(&asset, 30).unwrap();
    ws.purge(&asset).unwrap();
    // The record says nothing of damage, so the file is read again to tell.
    let read = crate::import::steady::faults::bytes_read(&photo);
    let plan = decide(&ws, true);
    assert_eq!(plan.counts.to_import, 1);
    assert_eq!(plan.suspects.len(), 1, "it is no photo");
    assert!(crate::import::steady::faults::bytes_read(&photo) > read);
}

/// The record is the history of the run, so a purge does not reach into it. A user who wants the
/// path gone too deletes the file.
#[test]
fn a_purge_leaves_the_record_as_it_was() {
    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    fs::write(src.path().join("a.jpg"), b"one").unwrap();
    fs::write(src.path().join("b.jpg"), b"four").unwrap();
    let mut ws = create(lib.path());
    import(&mut ws, src.path());
    let run = runs(lib.path()).remove(0);
    let record = record_path(lib.path(), run.run_id);
    let before = fs::read(&record).unwrap();
    let gone = outcome_of(&run, "a.jpg").1.unwrap();
    let kept = outcome_of(&run, "b.jpg").1.unwrap();
    let hash = ws.asset(&gone).unwrap().sidecar.hash.to_hex();

    ws.soft_delete(&gone, 30).unwrap();
    ws.purge(&gone).unwrap();
    drop(ws);
    let ws = reopen(lib.path());

    assert!(ws.asset(&gone).is_none());
    assert_eq!(fs::read(&record).unwrap(), before);
    let run = runs(lib.path()).remove(0);
    let file = run.files.iter().find(|f| f.asset_id == Some(gone)).unwrap();
    assert_eq!(file.path, src.path().join("a.jpg"));
    assert_eq!(file.sha256, Some(hash));
    drop(ws);

    fs::remove_file(&record).unwrap();
    let ws = reopen(lib.path());
    assert!(runs(lib.path()).is_empty());
    assert_eq!(ws.asset_ids(), [kept]);
}

/// Refuse every row of an asset from here on, as a catalog that cannot be written to does. Undone by
/// [`allow_rows`].
pub(crate) fn refuse_rows(ws: &Workspace) {
    let trigger = "CREATE TRIGGER refuse_assets BEFORE INSERT ON assets
                   BEGIN SELECT RAISE(ABORT, 'injected catalog failure'); END;";
    ws.db().connection().execute_batch(trigger).unwrap();
}

pub(crate) fn allow_rows(ws: &Workspace) {
    let undo = "DROP TRIGGER refuse_assets";
    ws.db().connection().execute_batch(undo).unwrap();
}

/// Its signed files are on disk when its row is refused, so the next open has the asset. The record is
/// left for that open to settle, and one that failed before is recorded as failed at once.
#[test]
fn a_file_that_fails_after_it_was_written_is_settled_by_the_next_open() {
    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    fs::write(src.path().join("a.jpg"), b"photo").unwrap();
    let mut ws = create(lib.path());
    refuse_rows(&ws);
    import(&mut ws, src.path());
    assert_eq!(ws.asset_ids().len(), 1, "its files are in the library");
    allow_rows(&ws);

    let run = runs(lib.path()).remove(0);
    assert_eq!(run.state, RunState::Running, "left open");
    assert_eq!(outcome_of(&run, "a.jpg").0, RecordedOutcome::Pending);
    drop(ws);

    let ws = reopen(lib.path());
    assert_agrees(&ws);
    let run = runs(lib.path()).remove(0);
    let (outcome, asset_id) = outcome_of(&run, "a.jpg");
    assert_eq!(outcome, RecordedOutcome::Imported);
    assert_eq!(ws.asset_ids(), [asset_id.unwrap()]);
}

/// Import `src` in `mode`, and count what was imported, was a duplicate and failed.
fn import_counting(ws: &mut Workspace, src: &Path, mode: ImportMode) -> [usize; 3] {
    let config = ImportConfig {
        import_mode: mode,
        ..ImportConfig::default()
    };
    let scan = crate::import::scan_paths(&[src.to_path_buf()]).unwrap();
    let plan = plan(&scan, &ws.index_reader().unwrap(), &config).unwrap();
    let done = execute(&plan, ws, &config, |_| {}, &CancellationToken::new()).unwrap();
    [
        done.imported_count(),
        done.duplicate_count(),
        done.error_count(),
    ]
}

/// Its signed files are in the library when its row is refused, so neither a copy of it in the same
/// run nor another import before the next open stores it again, whether the index takes the row by
/// then or not.
#[test]
fn a_photo_whose_row_is_refused_is_not_stored_twice() {
    for mode in [ImportMode::Copy, ImportMode::Move, ImportMode::Relocate] {
        for is_mended in [true, false] {
            let case = format!("{mode:?}, mended: {is_mended}");
            // On one volume, as a relocation needs it.
            let dir = TempDir::new().unwrap();
            let [src, again, lib] = ["src", "again", "lib"].map(|name| dir.path().join(name));
            for from in [&src, &again] {
                fs::create_dir(from).unwrap();
                fs::write(from.join("a.arw"), b"photo").unwrap();
                fs::write(from.join("a.xmp"), b"its edits").unwrap();
            }
            fs::write(src.join("b.arw"), b"photo").unwrap();
            let mut ws = create(&lib);
            refuse_rows(&ws);
            let first = import_counting(&mut ws, &src, mode);
            let is_told = mode == ImportMode::Relocate;
            let expected = if is_told { [2, 1, 0] } else { [0, 1, 2] };
            assert_eq!(first, expected, "{case}");
            let held = ws.asset_ids();
            assert_eq!(held.len(), 2, "{case}");

            if is_mended {
                allow_rows(&ws);
            }
            let second = import_counting(&mut ws, &again, mode);
            assert_eq!(second, [0, 2, 0], "{case}");
            assert_eq!(ws.asset_ids(), held, "{case}");
            let rows = ws.db().asset_ids().unwrap().len();
            assert_eq!(rows, if is_mended { 2 } else { 0 }, "{case}");
            if !is_mended {
                allow_rows(&ws);
            }

            drop(ws);
            let ws = reopen(&lib);
            assert_eq!(ws.asset_ids(), held, "{case}");
            assert_eq!(ws.db().asset_ids().unwrap().len(), 2, "{case}");
            assert_agrees(&ws);
        }
    }
}

/// Write the `files`, each a name and its bytes, to a new folder and import it.
fn import_files(ws: &mut Workspace, files: &[(&str, &[u8])]) {
    let src = TempDir::new().unwrap();
    for (name, bytes) in files {
        fs::write(src.path().join(name), bytes).unwrap();
    }
    import_counting(ws, src.path(), ImportMode::Copy);
}

/// The assets that hold `bytes`, each with the photo it is attached to.
fn holding(ws: &Workspace, bytes: &[u8]) -> Vec<(Uuid, Option<Uuid>)> {
    let hash = capsule_core::crypto::hash::hash_bytes(bytes);
    let all = ws.asset_ids().into_iter();
    let all = all.map(|id| (id, &ws.asset(&id).unwrap().sidecar));
    all.filter(|(_, sidecar)| sidecar.hash == hash)
        .map(|(id, sidecar)| (id, sidecar.photo()))
        .collect()
}

/// Issue #2086: the bytes of a sidecar or an empty file do not say which photo it is of, so what
/// lies beside it can differ between two imports. While the index refuses its row it is found as
/// it would be there: alone, and beside its photo, to which it is then attached.
#[test]
fn a_sidecar_whose_row_is_refused_is_not_stored_twice() {
    const PHOTO: (&str, &[u8]) = ("a.arw", b"photo");
    for bytes in [b"its edits".as_slice(), b""] {
        let file = ("a.xmp", bytes);
        let (alone, beside) = (vec![file], vec![PHOTO, file]);
        for first in [&alone, &beside] {
            for then in [[&alone, &beside], [&beside, &alone]] {
                let case = format!("{first:?}, then {then:?}");
                let lib = TempDir::new().unwrap();
                let mut ws = create(lib.path());
                refuse_rows(&ws);
                if first.len() == 1 && bytes.is_empty() {
                    // No import takes an empty file without its photo, and earlier versions did.
                    let album = ws.default_album_id();
                    ws.import_bytes(album, file.0, bytes).unwrap_err();
                } else {
                    import_files(&mut ws, first);
                }
                let held = holding(&ws, bytes);
                assert_eq!(held.len(), 1, "{case}");
                assert_eq!(held[0].1.is_some(), first.len() == 2, "{case}");

                for files in then {
                    import_files(&mut ws, files);
                    assert_eq!(holding(&ws, bytes).len(), 1, "{case}");
                }
                let rows = ws.db().asset_ids().unwrap();
                assert!(rows.is_empty(), "the index refused them all: {case}");
                allow_rows(&ws);
                drop(ws);

                let ws = reopen(lib.path());
                let photo = holding(&ws, PHOTO.1);
                assert_eq!(photo.len(), 1, "{case}");
                let attached = [(held[0].0, Some(photo[0].0))];
                assert_eq!(holding(&ws, bytes), attached, "{case}");
            }
        }
    }
}

/// Refuse the row of an asset with `bytes`, and take every other.
fn refuse_row_of(ws: &Workspace, bytes: &[u8]) {
    let hash = capsule_core::crypto::hash::hash_bytes(bytes).to_hex();
    let trigger = format!(
        "CREATE TRIGGER refuse_asset BEFORE INSERT ON assets WHEN NEW.hash_sha256 = '{hash}'
         BEGIN SELECT RAISE(ABORT, 'injected catalog failure'); END;"
    );
    ws.db().connection().execute_batch(&trigger).unwrap();
}

/// The index names the photo of a sidecar whose row it took, and has no bytes for a photo whose row
/// it refused.
#[test]
fn a_sidecar_of_a_photo_whose_row_is_refused_is_not_stored_twice() {
    let lib = TempDir::new().unwrap();
    let mut ws = create(lib.path());
    refuse_row_of(&ws, b"photo");
    let files: [(&str, &[u8]); 2] = [("a.arw", b"photo"), ("a.xmp", b"its edits")];
    import_files(&mut ws, &files);
    let held = ws.asset_ids();
    assert_eq!(held.len(), 2);
    assert_eq!(ws.db().asset_ids().unwrap().len(), 1, "only the sidecar");

    import_files(&mut ws, &files);
    assert_eq!(ws.asset_ids(), held);
}

/// The same where the photo is made, and its row refused, by the run that meets the sidecar again. The
/// first folder attaches the sidecar that the library had, and the others hold copies of the two.
#[test]
fn a_sidecar_of_a_photo_whose_row_is_refused_in_the_same_run_is_not_stored_twice() {
    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = create(lib.path());
    refuse_row_of(&ws, b"photo");
    import_files(&mut ws, &[("a.xmp", b"its edits")]);
    let file = ws.asset_ids()[0];
    for folder in ["x", "y", "z"].map(|name| src.path().join(name)) {
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("a.arw"), b"photo").unwrap();
        fs::write(folder.join("a.xmp"), b"its edits").unwrap();
    }

    import_counting(&mut ws, src.path(), ImportMode::Copy);
    let photo = holding(&ws, b"photo");
    assert_eq!(photo.len(), 1);
    assert_eq!(holding(&ws, b"its edits"), [(file, Some(photo[0].0))]);
    let rows = ws.db().asset_ids().unwrap();
    assert_eq!(rows, HashSet::from([file.to_string()]), "only the sidecar");
}

/// A sidecar that was thrown away is not given to a photo that comes later, without a row too.
#[test]
fn a_trashed_sidecar_without_a_row_is_not_given_to_a_photo() {
    let lib = TempDir::new().unwrap();
    let mut ws = create(lib.path());
    refuse_rows(&ws);
    let file: (&str, &[u8]) = ("a.xmp", b"its edits");
    import_files(&mut ws, &[file]);
    let trashed = ws.asset_ids()[0];
    // It is signed, and then its row is refused.
    ws.soft_delete(&trashed, 30).unwrap_err();

    import_files(&mut ws, &[("a.arw", b"photo"), file]);
    assert!(ws.db().asset_ids().unwrap().is_empty());
    assert!(ws.is_trashed(&trashed));
    let photo = holding(&ws, b"photo")[0].0;
    let held = holding(&ws, file.1);
    assert_eq!(held.len(), 2);
    assert!(held.contains(&(trashed, None)));
    assert!(held.iter().any(|(_, of)| *of == Some(photo)));
}

/// Editors write the same bytes for many photos, so without a row too a sidecar is no copy of one
/// that is attached to another photo, or that stands alone under another name.
#[test]
fn an_equal_sidecar_of_another_photo_is_kept_while_rows_are_refused() {
    let edits = b"a preset".as_slice();
    for first in [
        vec![("a.arw", b"one".as_slice()), ("a.xmp", edits)],
        vec![("a.xmp", edits)],
    ] {
        let lib = TempDir::new().unwrap();
        let mut ws = create(lib.path());
        refuse_rows(&ws);
        import_files(&mut ws, &first);
        import_files(&mut ws, &[("b.arw", b"two"), ("b.xmp", edits)]);
        let photo = holding(&ws, b"two")[0].0;
        let held = holding(&ws, edits);
        assert_eq!(held.len(), 2, "{first:?}");
        assert!(held.iter().any(|(_, of)| *of == Some(photo)), "{first:?}");
    }
}

/// Blocks the import for good when the second file reaches the stage named.
struct HangAt {
    stage: ImportStage,
    queued: std::sync::atomic::AtomicUsize,
}

impl StageObserver for HangAt {
    fn now(&self) -> Duration {
        Duration::ZERO
    }

    fn stage(&self, event: StageEvent) {
        use std::sync::atomic::Ordering;
        if event.stage == ImportStage::Queued {
            self.queued.fetch_add(1, Ordering::SeqCst);
        }
        if event.stage == self.stage && self.queued.load(Ordering::SeqCst) == 2 {
            println!("CAPSULE-RECORD-READY");
            let _ = io::stdin().read_line(&mut String::new());
        }
    }
}

const CHILD: &str = "CAPSULE_TEST_RECORD_CHILD";

fn stage_named(name: &str) -> ImportStage {
    match name {
        "queued" => ImportStage::Queued,
        "encrypting" => ImportStage::Encrypting,
        "signing" => ImportStage::Signing,
        "done" => ImportStage::Done,
        other => panic!("no stage {other}"),
    }
}

/// The child half of [`a_run_killed_at_any_stage_agrees_with_the_library_after_the_next_open`].
#[test]
fn killed_child_imports_until_the_stage_it_is_killed_at() {
    let Ok(arg) = std::env::var(CHILD) else {
        return;
    };
    let parts: Vec<&str> = arg.split('\n').collect();
    let mut ws = create(Path::new(parts[1]));
    ws.observe_import(Some(Arc::new(HangAt {
        stage: stage_named(parts[2]),
        queued: std::sync::atomic::AtomicUsize::new(0),
    })));
    import(&mut ws, Path::new(parts[0]));
}

#[cfg(unix)]
#[test]
fn a_run_killed_at_any_stage_agrees_with_the_library_after_the_next_open() {
    use std::process::{Command, Stdio};

    for stage in ["queued", "encrypting", "signing", "done"] {
        let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        // Newest first, so the duplicate of the first file is settled between the two imports.
        let now = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for (name, bytes, age) in [("a", "one", 1), ("a2", "one", 2), ("b", "two", 3)] {
            let path = src.path().join(format!("{name}.jpg"));
            fs::write(&path, bytes).unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            file.set_modified(now - Duration::from_secs(age * 60))
                .unwrap();
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "import::record::tests::killed_child_imports_until_the_stage_it_is_killed_at",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(
                CHILD,
                format!(
                    "{}\n{}\n{stage}",
                    src.path().display(),
                    lib.path().display()
                ),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let ready = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
            .any(|line| line.contains("CAPSULE-RECORD-READY"));
        assert!(ready, "the child never reached {stage}");
        child.kill().unwrap();
        child.wait().unwrap();

        let ws = reopen(lib.path());
        assert_agrees(&ws);
        let run = runs(lib.path()).remove(0);
        assert_eq!(run.state, RunState::Interrupted, "{stage}");
        assert_eq!(outcome_of(&run, "a.jpg").0, RecordedOutcome::Imported);
        assert_eq!(outcome_of(&run, "a2.jpg").0, RecordedOutcome::Duplicate);
        let last = outcome_of(&run, "b.jpg").0;
        if stage == "done" {
            assert_eq!(last, RecordedOutcome::Imported);
        } else {
            assert_eq!(last, RecordedOutcome::Interrupted, "{stage}");
        }
    }
}

/// What the run left out is in its record by name, so a photo that is missing later has a reason.
#[cfg(unix)]
#[test]
fn an_excluded_file_and_a_link_to_a_folder_are_recorded() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let elsewhere = TempDir::new().unwrap();
    fs::write(src.path().join("a.jpg"), b"photo").unwrap();
    fs::write(src.path().join("a.mov"), b"video").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), src.path().join("link")).unwrap();
    let mut ws = create(lib.path());
    let exclusions = crate::import::Exclusions::new(&["*.mov"]).unwrap();
    let scan =
        crate::import::scan_paths_excluding(&[src.path().to_path_buf()], &exclusions).unwrap();
    let config = ImportConfig::default();
    let plan = plan(&scan, ws.db(), &config).unwrap();
    execute(&plan, &mut ws, &config, |_| {}, &CancellationToken::new()).unwrap();

    let run = runs(lib.path()).remove(0);
    assert_eq!(run.files.len(), 3);
    assert_eq!(outcome_of(&run, "a.jpg").0, RecordedOutcome::Imported);
    assert_eq!(outcome_of(&run, "a.mov"), (RecordedOutcome::Excluded, None));
    assert_eq!(
        outcome_of(&run, "link"),
        (RecordedOutcome::LinkNotFollowed, None)
    );
    let excluded = run.files.iter().find(|f| f.path.ends_with("a.mov"));
    assert_eq!(excluded.unwrap().size, Some(5));
}
