//! An original that is relocated may be the only one there is, so what these tests ask after every
//! cut is one thing first: is each file whole, at its source path or in the library. Only a Unix
//! system relocates.

#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::domain::ImportMode;
use capsule_core::exif::live_photo::fixtures::{iphone_heic, iphone_mov};
use capsule_core::media::video::fixtures::mov_recorded;
use capsule_core::sidecar::sidecar_v1::StackRole;
use tempfile::TempDir;

use super::steps::{Cut, Fault, Step, cut_at, with_fault, without_rename_to_free};
use super::*;
use crate::import::executor::tests::{shown_for_good, shown_names};
use crate::import::executor::{RELOCATION_FLOOR, RELOCATION_PER_FILE};
use crate::import::folders::FolderAlbums;
use crate::import::progress::{ImportExecutionSummary, ImportOutcome, ImportStop, JoinKind};
use crate::import::staging::{StagedSource, Staging};
use crate::import::steady::faults::{self, Op};
use crate::import::streaming::tests::stream;
use crate::import::{
    ApartGroup, CancellationToken, ImportConfig, ImportRecords, ImportStage, NotEnoughSpace,
    RecordedOutcome, RunState, StageEvent, StageObserver, execute, plan, scan_paths,
};
use crate::library::space::room;
use crate::lifecycle::derivative_fixtures::jpeg;
use crate::lifecycle::{Unwritable, Workspace};

mod previews;

const FAST: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

fn library(dir: &Path) -> Workspace {
    let mut ws = Workspace::create_with_params(dir, b"passphrase", FAST).unwrap();
    let default = ws.default_album_id();
    ws.create_album_with_id(default, "Imports").unwrap();
    ws
}

fn reopen(dir: &Path) -> Workspace {
    Workspace::open(dir, b"passphrase", FAST).unwrap()
}

type Failure = Box<dyn std::error::Error + Send + Sync>;

fn import(
    ws: &mut Workspace,
    source: &Path,
    mode: ImportMode,
) -> Result<ImportExecutionSummary, Failure> {
    let config = ImportConfig {
        import_mode: mode,
        ..ImportConfig::default()
    };
    let scan = scan_paths(&[source.to_path_buf()])?;
    let plan = plan(&scan, ws.db(), &config)?;
    execute(&plan, ws, &config, |_| {}, &CancellationToken::new())
}

fn relocate(ws: &mut Workspace, source: &Path) -> ImportExecutionSummary {
    import(ws, source, ImportMode::Relocate).unwrap()
}

/// A source and a library on one file system.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("source")).unwrap();
        Self { dir }
    }

    fn with(files: &[(&str, Vec<u8>)]) -> Self {
        let fixture = Self::new();
        for (at, (name, bytes)) in files.iter().enumerate() {
            fixture.write(name, bytes, at as u64);
        }
        fixture
    }

    /// Write a file that was last changed `age` hours after a day in 2020, so that the order of the
    /// plan is the same in every run.
    fn write(&self, name: &str, bytes: &[u8], age: u64) -> PathBuf {
        let path = self.source().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000 + age * 3600);
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(time).unwrap();
        path
    }

    fn source(&self) -> PathBuf {
        self.dir.path().join("source")
    }

    fn library(&self) -> PathBuf {
        self.dir.path().join("library")
    }
}

/// As an iPhone writes it. Two files with another kind of text are not taken for a pair.
const LIVE_ID: &str = "2B9A1C4E-6F0D-4C52-9E1B-0A7D3C5E8F11";

/// A pair with the edits of both, a Live Photo, and a photo alone.
fn photos() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("trip/pair.arw", b"the raw file".to_vec()),
        ("trip/pair.jpg", b"the jpeg beside it".to_vec()),
        ("trip/pair.arw.xmp", b"<xmp>raw</xmp>".to_vec()),
        ("trip/pair.jpg.dop", b"the edit of the jpeg".to_vec()),
        ("live/IMG_1.heic", iphone_heic(LIVE_ID)),
        ("live/IMG_1.mov", iphone_mov(LIVE_ID)),
        ("alone.png", b"a photo alone".to_vec()),
    ]
}

/// Every plain file below `dir`.
fn files_below(dir: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().is_file())
        .map(walkdir::DirEntry::into_path)
        .collect()
}

/// Assert that each of `files` is whole, at its source path or under `media/`, and return those that
/// are in the library.
fn assert_all_whole(fixture: &Fixture, files: &[(&str, Vec<u8>)], when: &str) -> BTreeSet<String> {
    let held: Vec<Vec<u8>> = files_below(&fixture.library().join("media"))
        .into_iter()
        .map(|path| fs::read(path).unwrap())
        .collect();
    let mut moved = BTreeSet::new();
    for (name, bytes) in files {
        let at_source = fs::read(fixture.source().join(name)).ok();
        let in_library = held.contains(bytes);
        if let Some(found) = &at_source {
            assert_eq!(found, bytes, "{when}: {name} is not what it was");
        }
        assert!(at_source.is_some() || in_library, "{when}: {name} is LOST");
        if in_library {
            moved.insert((*name).to_owned());
        }
    }
    moved
}

/// What a library says of each file: the names it is stacked with and its role, and the name of the
/// photo it is attached to.
type Said = BTreeMap<String, (Vec<String>, Option<String>, Option<String>)>;

fn said(ws: &Workspace) -> Said {
    let name = |id: &Uuid| {
        ws.asset(id)
            .unwrap()
            .sidecar
            .original_filename
            .clone()
            .unwrap()
    };
    let mut stacks: BTreeMap<Uuid, Vec<String>> = BTreeMap::new();
    for id in ws.asset_ids() {
        let sidecar = &ws.asset(&id).unwrap().sidecar;
        if let Some(Some(stack)) = sidecar.stack_membership.get() {
            stacks.entry(stack.stack_id).or_default().push(name(&id));
        }
    }
    for names in stacks.values_mut() {
        names.sort();
    }
    let of = |id: Uuid| {
        let sidecar = &ws.asset(&id).unwrap().sidecar;
        let stack = sidecar.stack_membership.get().and_then(Option::as_ref);
        (
            name(&id),
            (
                stack.map_or_else(Vec::new, |stack| stacks[&stack.stack_id].clone()),
                stack.map(|stack| format!("{:?}", stack.role)),
                sidecar.photo().map(|photo| name(&photo)),
            ),
        )
    };
    ws.asset_ids().into_iter().map(of).collect()
}

/// The stack rows of the index: how many photos show, and how many files are in each stack.
fn shown(ws: &Workspace) -> (usize, Vec<usize>) {
    let timeline = ws.db().query_timeline(0, 100).unwrap().len();
    let ids: BTreeSet<Uuid> = ws
        .asset_ids()
        .iter()
        .filter_map(|id| {
            let stack = ws.asset(id)?.sidecar.stack_membership.get()?.as_ref()?;
            Some(stack.stack_id)
        })
        .collect();
    let mut sizes: Vec<usize> = ids
        .iter()
        .map(|id| ws.db().list_stack_members(&id.to_string()).unwrap().len())
        .collect();
    sizes.sort_unstable();
    (timeline, sizes)
}

fn uncut(files: &[(&str, Vec<u8>)], mode: ImportMode) -> (Said, (usize, Vec<usize>)) {
    let fixture = Fixture::with(files);
    let mut ws = library(&fixture.library());
    let summary = import(&mut ws, &fixture.source(), mode).unwrap();
    assert_eq!(summary.imported_count(), files.len(), "{summary:?}");
    (said(&ws), shown(&ws))
}

/// Open the library after a cut, run the import again, and assert that it ends as one that was never
/// cut.
fn assert_goes_on(
    fixture: &Fixture,
    files: &[(&str, Vec<u8>)],
    expected: &(Said, (usize, Vec<usize>)),
    when: &str,
) {
    let mut ws = reopen(&fixture.library());
    let moved = assert_all_whole(fixture, files, when);
    assert!(ws.stranded_originals().is_empty(), "{when}");
    assert!(ws.unanchored_sidecars().is_empty(), "{when}");
    assert_eq!(moved.len(), ws.asset_ids().len(), "{when}: {moved:?}");
    for name in &moved {
        assert!(
            !fixture.source().join(name).exists(),
            "{when}: {name} twice"
        );
    }
    let summary = relocate(&mut ws, &fixture.source());
    assert_eq!(summary.error_count(), 0, "{when}: {summary:?}");
    assert_eq!(
        summary.outcomes.len(),
        files.len() - moved.len(),
        "{when}: only what is left is told of"
    );
    assert_eq!(files_below(&fixture.source()), Vec::<PathBuf>::new());
    let ws = {
        drop(ws);
        reopen(&fixture.library())
    };
    assert_eq!(&(said(&ws), shown(&ws)), expected, "{when}");
    assert_clean(&ws, files);
}

/// `library check --content`, and the count, the size and the hashes of the originals.
fn assert_clean(ws: &Workspace, files: &[(&str, Vec<u8>)]) {
    let report = ws.check(true);
    assert_eq!(report.findings.len(), 0, "{report:?}");
    assert_eq!(report.originals_hashed, files.len());
    let mut held: Vec<_> = ws.originals().collect();
    let mut were: Vec<_> = files
        .iter()
        .map(|(_, bytes)| (hash_bytes(bytes), bytes.len() as u64))
        .collect();
    held.sort_by_key(|(hash, _)| hash.to_hex());
    were.sort_by_key(|(hash, _)| hash.to_hex());
    assert_eq!(held, were);
}

#[test]
fn every_original_is_renamed_in_and_makes_the_library_a_copy_would() {
    let files = photos();
    let fixture = Fixture::with(&files);
    let inodes = |dir: &Path| -> BTreeSet<u64> {
        use std::os::unix::fs::MetadataExt as _;
        let files = files_below(dir).into_iter();
        files
            .map(|path| fs::metadata(path).unwrap().ino())
            .collect()
    };
    let before = inodes(&fixture.source());
    let mut ws = library(&fixture.library());
    let summary = relocate(&mut ws, &fixture.source());

    assert_eq!(summary.imported_count(), files.len(), "{summary:?}");
    assert!(files_below(&fixture.source()).is_empty());
    assert!(
        fixture.source().join("trip").is_dir(),
        "an empty folder stays"
    );
    assert!(inodes(&fixture.library().join("media")).is_superset(&before));
    assert_eq!((said(&ws), shown(&ws)), uncut(&files, ImportMode::Copy));
    assert_clean(&ws, &files);
    assert_eq!(
        fs::read_dir(fixture.library().join(".library/staging"))
            .unwrap()
            .count(),
        0
    );

    let records = ImportRecords::of(ws.root());
    let run = records.run(records.run_ids().unwrap()[0]).unwrap();
    assert_eq!(
        (run.mode, run.state),
        (ImportMode::Relocate, RunState::Completed)
    );
    let first = fs::read_to_string(
        fixture
            .library()
            .join(".library/imports")
            .join(format!("{}.jsonl", run.run_id)),
    )
    .unwrap();
    // A build that knows only format 1 leaves the record alone.
    assert!(
        first.starts_with("{\"event\":\"run\",\"format\":2,"),
        "{first}"
    );
}

/// A file is read twice from its first byte to its last, once for its hash and once to be sealed,
/// and never copied.
#[test]
fn a_file_is_read_and_not_copied() {
    let bytes = vec![7; 300_000];
    let fixture = Fixture::with(&[("a.bin", bytes.clone())]);
    let mut ws = library(&fixture.library());
    // Less than the file and its copy would need.
    room::say(&fixture.library(), RELOCATION_FLOOR + RELOCATION_PER_FILE);
    let summary = relocate(&mut ws, &fixture.source());
    assert_eq!(summary.imported_count(), 1, "{summary:?}");
    // The seal reads the file that is held open, and is not counted. On top of the read for the hash
    // comes the start of the file, for what kind of file it is.
    let read = faults::bytes_read(&fixture.source().join("a.bin"));
    assert!(read < bytes.len() as u64 + (64 << 10), "{read}");
    assert!(read >= bytes.len() as u64, "{read}");
}

/// Look at the file at `path` and hash it where it is, as a run that relocates does first.
fn read_in_place(ws: &Workspace, path: &Path) -> StagedSource {
    let volume = Volume::of(ws.root()).unwrap();
    let staged = Staging::of(ws.root()).read_in_place(path, &volume, &|_| false);
    staged.unwrap().unwrap()
}

/// Nothing is copied, so the decoder reads the source as well, over a failure that passes: at the
/// start of the file, where it is held, and in the search for the end of the picture of a large one.
#[test]
fn the_read_for_the_decoder_is_tried_again() {
    let fixture = Fixture::new();
    let ws = library(&fixture.library());
    for (from, behind) in [(0, 0), (1 << 16, 1 << 20), (1 << 16, 17 << 20)] {
        let photo = [jpeg(64, 48, None), vec![7; behind]].concat();
        let path = fixture.write("a.jpg", &photo, 0);
        let staged = read_in_place(&ws, &path);
        let waited = faults::paused(&path);
        faults::fail_from(&path, Op::Read, from, 3);
        let read = ws.read_staged(staged, &path, None);
        assert!(read.is_ok(), "{from}, {behind}: {:?}", read.err());
        assert!(faults::paused(&path) > waited, "nothing was tried again");
    }
}

/// What the container of a video says is signed, so a read that fails is not one of a video that says
/// nothing (pipeline S10). A damaged container is that, and the video is imported all the same.
#[test]
fn a_video_whose_container_does_not_read_is_not_imported_without_its_facts() {
    let fixture = Fixture::new();
    let ws = library(&fixture.library());
    // 2020-01-01, in seconds since 1904.
    let video = mov_recorded(3_660_681_600, None);
    // The index comes long after the start, which is all that the EXIF step reads.
    let kind_ends = u32::from_be_bytes(video[..4].try_into().unwrap()) as usize;
    let gap = [
        &(1_u32 << 17).to_be_bytes()[..],
        b"free",
        &vec![0; (1 << 17) - 8],
    ]
    .concat();
    let video = [&video[..kind_ends], &gap, &video[kind_ends..]].concat();
    let read = |bytes: &[u8], failures: u32| {
        let path = fixture.write("a.mov", bytes, 0);
        let staged = read_in_place(&ws, &path);
        faults::fail_from(&path, Op::Read, 1 << 16, failures);
        let read = ws.read_staged(staged, &path, None);
        read.map(|source| source.container_time().cloned())
    };
    let stated = read(&video, 0).unwrap();
    assert!(stated.is_some());
    assert_eq!(read(&video, 3).unwrap(), stated);

    let endless = [&[0, 0, 0, 1][..], b"moov", &i64::MAX.to_be_bytes()].concat();
    let endless = [&video[..kind_ends], &endless, &[0; 256]].concat();
    for damaged in [
        b"no container at all".as_slice(),
        &video[..1 << 17],
        &endless,
    ] {
        assert_eq!(read(damaged, 0).unwrap(), None);
    }

    let refused = read(&video, u32::MAX).err().unwrap();
    assert!(refused.to_string().contains("a.mov"), "{refused}");
}

/// Where the identifier of one half of a Live Photo could not be read, the other half waits too, as
/// their name does not say that they belong together. The next run pairs them by identifier, or not.
#[test]
fn a_half_of_a_live_photo_waits_for_the_other_and_not_for_its_name() {
    let id = "2B9A1C4E-6F0D-4C52-9E1B-0A7D3C5E8F11";
    let other = "7F0C5D1A-93B2-4E8A-8C44-5D2E6B1F9A30";
    let video = mov_recorded(0, Some("2021-05-06T07:08:09+0200"));
    let cases = [
        (
            "the right one",
            iphone_heic(id),
            iphone_mov(id),
            (1, vec![2]),
        ),
        ("another", iphone_heic(id), iphone_mov(other), (2, vec![])),
        ("none", iphone_heic(id), video, (2, vec![])),
    ];
    for (case, still, clip, wanted) in cases {
        let files = [("IMG_1.HEIC", still), ("IMG_1.MOV", clip)];
        for lost in ["IMG_1.MOV", "IMG_1.HEIC"] {
            for mode in [ImportMode::Relocate, ImportMode::Copy] {
                let case = format!("{case}, {lost}, {mode:?}");
                let fixture = Fixture::with(&files);
                let mut ws = library(&fixture.library());
                // As often as the scan asks, so that the import itself could read it.
                faults::fail(&fixture.source().join(lost), Op::Open, 4);
                let summary = import(&mut ws, &fixture.source(), mode).unwrap();
                // A clip that says it is none belongs to no still.
                let free = usize::from(case.starts_with("none") && lost == "IMG_1.HEIC");
                assert_eq!(
                    (summary.imported_count(), summary.error_count()),
                    (free, 2 - free),
                    "{case}: {summary:?}"
                );
                assert!(fixture.source().join(lost).is_file());

                let summary = import(&mut ws, &fixture.source(), mode).unwrap();
                assert_eq!(summary.imported_count(), 2 - free, "{case}: {summary:?}");
                assert_eq!(shown(&ws), wanted, "{case}");
            }
        }
    }
}

/// A copy of a half that waits does as well. It would be moved away alone, and the half stay behind as
/// its duplicate.
#[test]
fn a_copy_of_a_half_that_waits_stays_with_it() {
    let id = "2B9A1C4E-6F0D-4C52-9E1B-0A7D3C5E8F11";
    let files = [
        ("a/IMG_1.HEIC", iphone_heic(id)),
        ("a/IMG_1.MOV", iphone_mov(id)),
        ("b/copy.HEIC", iphone_heic(id)),
    ];
    for mode in [ImportMode::Relocate, ImportMode::Copy] {
        let fixture = Fixture::with(&files);
        let mut ws = library(&fixture.library());
        faults::fail(&fixture.source().join("a/IMG_1.MOV"), Op::Open, 4);
        let summary = import(&mut ws, &fixture.source(), mode).unwrap();
        assert_eq!(summary.error_count(), 3, "{mode:?}: {summary:?}");
        for (name, _) in &files {
            assert!(fixture.source().join(name).is_file(), "{mode:?}: {name}");
        }

        import(&mut ws, &fixture.source(), mode).unwrap();
        assert_eq!(shown(&ws), (1, vec![2]), "{mode:?}");
    }
}

// ── Kills ───────────────────────────────────────────────────────────────────

const CHILD: &str = "CAPSULE_TEST_RELOCATE_CHILD";

/// The half of the kill tests that is killed: run only by them, in a process of its own.
#[test]
fn a_child_that_is_killed_at_a_step() {
    let Ok(told) = std::env::var(CHILD) else {
        return;
    };
    let told: Vec<&str> = told.split('\n').collect();
    let [source, dir, step, phase, rename] = told[..] else {
        panic!("{told:?}");
    };
    let (source, dir) = (Path::new(source), Path::new(dir));
    let step = step.parse().unwrap();
    let run = || match phase {
        "import" => {
            let mut ws = reopen(dir);
            cut_at(step, Cut::Kill, || relocate(&mut ws, source)).1
        }
        "copy" => {
            let mut ws = reopen(dir);
            let copy = || import(&mut ws, source, ImportMode::Copy).unwrap();
            cut_at(step, Cut::Kill, copy).1
        }
        "open" => cut_at(step, Cut::Kill, || drop(reopen(dir))).1,
        "copy files" | "stream files" => {
            let mut ws = reopen(dir);
            ws.observe_import(Some(Arc::new(KillAfter(AtomicUsize::new(step)))));
            if phase == "copy files" {
                import(&mut ws, source, ImportMode::Copy).unwrap();
            } else {
                stream(&mut ws, source);
            }
            Vec::new()
        }
        other => panic!("{other}"),
    };
    let reached = if rename == "without" {
        without_rename_to_free(run)
    } else {
        run()
    };
    println!("REACHED {}", reached.len());
}

/// Kills the process with `SIGKILL` once this many files are in the library.
struct KillAfter(AtomicUsize);

impl StageObserver for KillAfter {
    fn now(&self) -> Duration {
        Duration::ZERO
    }

    fn stage(&self, event: StageEvent) {
        if event.stage == ImportStage::Done && self.0.fetch_sub(1, Ordering::SeqCst) == 1 {
            println!("CUT-AT {:?}", event.stage);
            let own = std::process::id().to_string();
            let _ = Command::new("kill").args(["-KILL", &own]).status();
            unreachable!("the process was killed");
        }
    }
}

/// Run `phase` in a process that kills itself with `SIGKILL` at its step number `step`. Returns the
/// step it was killed at, or `None` when it has fewer.
fn killed(fixture: &Fixture, step: usize, phase: &str, rename: &str) -> Option<String> {
    let told = [
        &*fixture.source().to_string_lossy(),
        &*fixture.library().to_string_lossy(),
        &step.to_string(),
        phase,
        rename,
    ]
    .join("\n");
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "import::relocate::tests::a_child_that_is_killed_at_a_step",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, told)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let at = stdout.lines().find_map(|line| {
        let (_, at) = line.split_once("CUT-AT ")?;
        Some(at.to_owned())
    });
    if at.is_some() {
        assert!(was_killed(output.status), "{:?}", output.status);
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
    }
    at
}

fn was_killed(status: ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt as _;
    status.signal() == Some(9)
}

/// Run `each` with every number from 0 on several threads, until one returns `false`. Returns how
/// many returned `true`.
fn for_every_step(each: impl Fn(usize) -> bool + Sync) -> usize {
    let (next, end) = (AtomicUsize::new(0), AtomicUsize::new(usize::MAX));
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                loop {
                    let step = next.fetch_add(1, Ordering::SeqCst);
                    if step >= end.load(Ordering::SeqCst) {
                        break;
                    }
                    if !each(step) {
                        end.fetch_min(step, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    end.into_inner()
}

/// The one that matters: the process is killed at every step of a relocating run, and then no file is
/// lost, the next open leaves each at one of its two places, and the next run ends with the library
/// that an uncut one makes.
#[test]
fn a_kill_at_any_step_loses_no_file_and_the_next_run_goes_on() {
    let files = photos();
    let expected = uncut(&files, ImportMode::Relocate);
    let steps = for_every_step(|step| {
        let fixture = Fixture::with(&files);
        drop(library(&fixture.library()));
        let Some(at) = killed(&fixture, step, "import", "with") else {
            return false;
        };
        let when = format!("killed at step {step}, {at}");
        assert_all_whole(&fixture, &files, &when);
        assert_goes_on(&fixture, &files, &expected, &when);
        true
    });
    // A line, a flush, three files staged, two renamed, the original, the chain, and the flushes
    // between them, of each of the files.
    assert!(steps > 12 * files.len(), "only {steps} steps");
}

/// Where in an uncut run over `files` the first `step` is.
fn step_of(files: &[(&str, Vec<u8>)], step: Step) -> usize {
    let fixture = Fixture::with(files);
    let mut ws = library(&fixture.library());
    let import = || relocate(&mut ws, &fixture.source());
    let (_, reached) = cut_at(usize::MAX, Cut::Fail, import);
    reached.iter().position(|at| *at == step).unwrap()
}

/// A library with an original of `files` in it and no chain, as a kill right before the chain leaves
/// it.
fn cut_before_the_chain(files: &[(&str, Vec<u8>)]) -> Fixture {
    let fixture = Fixture::with(files);
    drop(library(&fixture.library()));
    let step = step_of(files, Step::Chain);
    assert_eq!(
        killed(&fixture, step, "import", "with").as_deref(),
        Some("Chain")
    );
    fixture
}

/// A pair that one kill split is put together by the next run, wherever that one is killed too: also
/// right after the second half, when neither is in the source any more (#2081).
#[test]
fn a_pair_is_joined_after_two_kills_in_a_row() {
    for pair in [["pair.jpg", "pair.arw"], ["live.heic", "live.mov"]] {
        let files: Vec<(&str, Vec<u8>)> = match pair[0] {
            "live.heic" => vec![
                (pair[0], iphone_heic(LIVE_ID)),
                (pair[1], iphone_mov(LIVE_ID)),
            ],
            _ => pair.map(|name| (name, name.as_bytes().to_vec())).to_vec(),
        };
        let expected = uncut(&files, ImportMode::Relocate);
        assert_eq!(expected.1, (1, vec![2]), "{pair:?} is one photo");
        let cut_once = |step| {
            let fixture = Fixture::with(&files);
            drop(library(&fixture.library()));
            killed(&fixture, step, "import", "with").expect("the run has this step");
            fixture
        };
        // The first step at which one half is in the library with its chain and the other is not.
        let splits = (0..100)
            .find(|step| {
                let fixture = cut_once(*step);
                reopen(&fixture.library()).asset_ids().len() == 1
            })
            .unwrap();
        let joins = std::sync::atomic::AtomicUsize::new(0);
        let steps = for_every_step(|step| {
            let fixture = cut_once(splits);
            let Some(at) = killed(&fixture, step, "import", "with") else {
                return false;
            };
            if at == "Join" {
                joins.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            let when = format!("{pair:?} killed at step {splits}, then at {step}, {at}");
            assert_all_whole(&fixture, &files, &when);
            assert_goes_on(&fixture, &files, &expected, &when);
            true
        });
        assert!(steps > 12, "only {steps} steps");
        assert!(joins.into_inner() > 0, "killed before the stack is written");
    }
}

/// A HEIC, a RAW and a JPEG of one photograph.
fn triple() -> Vec<(&'static str, Vec<u8>)> {
    ["a.heic", "a.arw", "a.jpg"]
        .map(|name| (name, name.as_bytes().to_vec()))
        .to_vec()
}

/// Three files of one photograph are one stack that the JPEG stands for, after a kill at any step of
/// the import that relocates them, and after a second one at any step of the next.
#[test]
fn a_photograph_in_three_files_is_shown_by_its_jpeg_after_kills() {
    let files = triple();
    let expected = uncut(&files, ImportMode::Relocate);
    assert_eq!(expected.1, (1, vec![3]));
    let cut_once = |step| {
        let fixture = Fixture::with(&files);
        drop(library(&fixture.library()));
        let at = killed(&fixture, step, "import", "with");
        (fixture, at)
    };
    let goes_on = |fixture: &Fixture, when: &str| {
        assert_goes_on(fixture, &files, &expected, when);
        let shown = shown_for_good(reopen(&fixture.library()));
        assert_eq!(shown, ["a.jpg"], "{when}");
    };
    // The first step at which one of the files is in the library, and the first with two.
    let firsts = std::sync::Mutex::new(BTreeMap::<usize, usize>::new());
    let steps = for_every_step(|step| {
        let (fixture, Some(at)) = cut_once(step) else {
            return false;
        };
        let held = reopen(&fixture.library()).asset_ids().len();
        let mut firsts = firsts.lock().unwrap();
        let first = firsts.entry(held).or_insert(step);
        *first = step.min(*first);
        drop(firsts);
        goes_on(&fixture, &format!("killed at step {step}, {at}"));
        true
    });
    assert!(steps > 36, "only {steps} steps");

    let firsts = firsts.into_inner().unwrap();
    for held in [1, 2] {
        let first = firsts[&held];
        let steps = for_every_step(|step| {
            let (fixture, _) = cut_once(first);
            let Some(at) = killed(&fixture, step, "import", "with") else {
                return false;
            };
            let when = format!("killed with {held} of them, then at step {step}, {at}");
            goes_on(&fixture, &when);
            true
        });
        assert!(steps > 12, "only {steps} steps with {held} held");
    }
}

/// The same for an import that copies and for one through the streaming window, killed once some of the
/// files are in the library. The JPEG may also come only after the kill.
#[test]
fn a_photograph_that_a_kill_split_is_shown_by_its_jpeg_after_the_next_import() {
    for phase in ["copy files", "stream files"] {
        for (at_first, held) in [(3, 1), (3, 2), (2, 1)] {
            let when = format!("{phase}, {held} of {at_first} held");
            let files = triple();
            let fixture = Fixture::with(&files[..at_first]);
            drop(library(&fixture.library()));
            let at = killed(&fixture, held, phase, "with");
            assert_eq!(at.as_deref(), Some("Done"), "{when}");
            for (name, bytes) in &files[at_first..] {
                fixture.write(name, bytes, 3);
            }

            let mut ws = reopen(&fixture.library());
            assert_eq!(ws.asset_ids().len(), held, "{when}");
            if phase == "copy files" {
                let summary = import(&mut ws, &fixture.source(), ImportMode::Copy).unwrap();
                assert_eq!(summary.not_joined, [], "{when}");
            } else {
                assert_eq!(stream(&mut ws, &fixture.source()).not_joined, [], "{when}");
            }
            assert_eq!(shown(&ws).0, 1, "{when}");
            assert_eq!(shown(&ws), (1, vec![3]), "{when}");
            assert_eq!(shown_for_good(ws), ["a.jpg"], "{when}");
        }
    }
}

/// Import `source` through one of the three ways in, with every row of a photo that is shown refused
/// when `is_refused`.
fn import_as(mode: &str, ws: &mut Workspace, source: &Path, is_refused: bool) {
    if is_refused {
        let refuse = "CREATE TRIGGER refuse_shown BEFORE INSERT ON assets
                      WHEN NEW.is_stack_hidden = 0
                      BEGIN SELECT RAISE(ABORT, 'injected catalog failure'); END;";
        ws.db().connection().execute_batch(refuse).unwrap();
    }
    match mode {
        "copy" => drop(import(ws, source, ImportMode::Copy).unwrap()),
        "relocate" => drop(relocate(ws, source)),
        _ => drop(stream(ws, source)),
    }
    if is_refused {
        let allow = "DROP TRIGGER refuse_shown";
        ws.db().connection().execute_batch(allow).unwrap();
    }
}

fn standing(ws: &Workspace) -> Vec<String> {
    let said = said(ws).into_iter();
    said.filter(|(_, (_, role, _))| role.as_deref() == Some("Primary"))
        .map(|(name, _)| name)
        .collect()
}

/// A file whose index row is refused is in the library all the same, and stands for its stack. The file
/// after it does not stand for it too, and the index has a row for each of them.
#[test]
fn a_file_whose_row_is_refused_stands_for_its_stack_alone() {
    for mode in ["copy", "relocate", "stream"] {
        let fixture = Fixture::with(&triple());
        let mut ws = library(&fixture.library());
        import_as(mode, &mut ws, &fixture.source(), true);
        assert_eq!(ws.asset_ids().len(), 3, "{mode}");
        assert_eq!(standing(&ws), ["a.jpg"], "{mode}");
        drop(ws);
        let mut ws = reopen(&fixture.library());
        assert_eq!(stack_rows(&ws), signed_stacks(&ws), "{mode}, opened again");

        import_as(mode, &mut ws, &fixture.source(), false);
        assert_eq!(ws.asset_ids().len(), 3, "{mode}");
        assert_eq!(shown(&ws), (1, vec![3]), "{mode}");
        assert_eq!(shown_for_good(ws), ["a.jpg"], "{mode}");
    }
}

/// A photo that the library holds alone joins the stack of a RAW, whose row is refused. The change to
/// the held photo has the index settled while the import runs, which writes the rows of the stack before
/// the import does. The import goes on all the same.
#[test]
fn a_held_photo_joins_a_file_whose_row_is_refused() {
    let content = |name: &str| (name.as_bytes().to_vec(), hash_bytes(name.as_bytes()));
    for (held, new, refused) in [
        ("a.jpg", &["a.arw"][..], "a.arw"),
        ("a.arw", &["a.jpg", "a.heic"], "a.heic"),
    ] {
        for mode in ["copy", "relocate", "stream"] {
            let fixture = Fixture::with(&[(held, content(held).0)]);
            let mut ws = library(&fixture.library());
            import_as("copy", &mut ws, &fixture.source(), false);
            for name in new {
                fixture.write(name, &content(name).0, 3);
            }
            let refuse = format!(
                "CREATE TRIGGER refuse_one BEFORE INSERT ON assets
                 WHEN lower(NEW.hash_sha256) = '{}'
                 BEGIN SELECT RAISE(ABORT, 'injected catalog failure'); END;",
                content(refused).1.to_hex()
            );
            ws.db().connection().execute_batch(&refuse).unwrap();
            import_as(mode, &mut ws, &fixture.source(), false);
            let all = 1 + new.len();
            assert_eq!(ws.asset_ids().len(), all, "{held}, {mode}");

            let allow = "DROP TRIGGER refuse_one";
            ws.db().connection().execute_batch(allow).unwrap();
            drop(ws);
            let ws = reopen(&fixture.library());
            assert_eq!(signed_stacks(&ws).len(), all, "{held}, {mode}");
            assert_eq!(stack_rows(&ws), signed_stacks(&ws), "{held}, {mode}");
            assert_eq!(shown_for_good(ws), ["a.jpg"], "{held}, {mode}");
        }
    }
}

/// Each member of a stack, and whether it is the primary, by the signed files.
fn signed_stacks(ws: &Workspace) -> BTreeSet<(Uuid, Uuid, bool)> {
    let of = |id: Uuid| {
        let stack = ws.asset(&id)?.sidecar.stack_membership.get()?.as_ref()?;
        Some((stack.stack_id, id, stack.role == StackRole::Primary))
    };
    ws.asset_ids().into_iter().filter_map(of).collect()
}

/// The same by the index.
fn stack_rows(ws: &Workspace) -> BTreeSet<(Uuid, Uuid, bool)> {
    let rows = ws.db().stack_roles().unwrap().into_iter();
    rows.map(|((stack, id), (is_primary, ..))| (stack, id, is_primary))
        .collect()
}

/// An open brings the rows of a stack in line with the signed files, whatever is wrong with them, and
/// leaves those of a sound stack as they are.
#[test]
fn an_open_brings_the_rows_of_a_stack_in_line() {
    let fixture = Fixture::with(&triple());
    let mut ws = library(&fixture.library());
    import_as("copy", &mut ws, &fixture.source(), false);
    let signed = signed_stacks(&ws);
    assert_eq!((signed.len(), stack_rows(&ws)), (3, signed.clone()));
    drop(ws);
    let left_open = |ws: &Workspace| -> i64 {
        let sql = "SELECT count(*) FROM asset_stacks WHERE is_collapsed = 0";
        let count = ws.db().connection().query_row(sql, [], |row| row.get(0));
        count.unwrap()
    };
    for damage in [
        "DELETE FROM stack_members WHERE member_role = 'primary'",
        "DELETE FROM stack_members WHERE member_role <> 'primary'",
        "DELETE FROM stack_members; DELETE FROM asset_stacks",
        // What a kill leaves between the rows of the assets and those of their stacks.
        "DELETE FROM stack_members; DELETE FROM asset_stacks;
         UPDATE assets SET is_stack_hidden = 0",
        "UPDATE stack_members SET member_role = 'primary'",
        "UPDATE stack_members SET member_role = 'alternate'",
    ] {
        let ws = reopen(&fixture.library());
        ws.db().connection().execute_batch(damage).unwrap();
        assert_ne!(stack_rows(&ws), signed, "{damage}");
        drop(ws);
        let ws = reopen(&fixture.library());
        assert_eq!(stack_rows(&ws), signed, "{damage}");
        assert_eq!(shown(&ws), (1, vec![3]), "{damage}");
        // What only the index knows of a stack.
        let open_it = "UPDATE asset_stacks SET is_collapsed = 0";
        ws.db().connection().execute_batch(open_it).unwrap();
        drop(ws);
        assert_eq!(left_open(&reopen(&fixture.library())), 1, "{damage}");
    }
}

/// A RAW whose row was refused gives its place to the JPEG that a later import finds.
#[test]
fn a_raw_whose_row_is_refused_gives_its_place_to_a_later_jpeg() {
    let files = [("a.arw", b"raw".to_vec()), ("a.jpg", b"jpeg".to_vec())];
    for mode in ["copy", "relocate", "stream"] {
        let fixture = Fixture::with(&files[..1]);
        let mut ws = library(&fixture.library());
        import_as(mode, &mut ws, &fixture.source(), true);
        assert_eq!(ws.asset_ids().len(), 1, "{mode}");

        fixture.write(files[1].0, &files[1].1, 3);
        // Beside the JPEG for the import to see that the two are one photograph.
        if mode == "relocate" {
            fixture.write(files[0].0, &files[0].1, 3);
        }
        import_as(mode, &mut ws, &fixture.source(), false);
        assert_eq!(ws.asset_ids().len(), 2, "{mode}");
        assert_eq!(standing(&ws), ["a.jpg"], "{mode}");
        assert_eq!(shown(&ws), (1, vec![2]), "{mode}");
        assert_eq!(shown_for_good(ws), ["a.jpg"], "{mode}");
    }
}

fn groups_apart(ws: &Workspace) -> Vec<ApartGroup> {
    ws.groups_apart(&ImportRecords::of(ws.root()).read())
}

/// A library with a pair whose halves were both relocated and whose stack could not be written.
fn with_a_pair_apart(fixture: &Fixture) -> Workspace {
    let split = |fixture: &Fixture| {
        let raw = fixture.source().join("pair.arw");
        let second_name = fixture.dir.path().join("second-name");
        fs::write(fixture.source().join("pair.jpg"), b"the jpeg").unwrap();
        fs::write(&raw, b"the raw").unwrap();
        fs::hard_link(&raw, &second_name).unwrap();
        let mut ws = library(&fixture.library());
        assert_eq!(relocate(&mut ws, &fixture.source()).imported_count(), 1);
        fs::remove_file(second_name).unwrap();
        ws
    };
    let probe = Fixture::with(&[]);
    let mut ws = split(&probe);
    let (_, steps) = cut_at(usize::MAX, Cut::Fail, || relocate(&mut ws, &probe.source()));
    let join = steps.iter().position(|step| *step == Step::Join).unwrap();

    let mut ws = split(fixture);
    let (summary, _) = cut_at(join, Cut::Fail, || relocate(&mut ws, &fixture.source()));
    assert_eq!(
        (summary.imported_count(), summary.not_joined.len()),
        (1, 1),
        "{summary:?}"
    );
    drop(ws);
    assert_eq!(files_below(&fixture.source()), Vec::<PathBuf>::new());
    let ws = reopen(&fixture.library());
    assert_eq!(shown(&ws).0, 2, "each half shows by itself");
    ws
}

/// Neither half is in the source, so only the record of the run says what they are.
#[test]
fn a_pair_left_apart_is_named_and_joined_from_the_record() {
    let fixture = Fixture::with(&[]);
    let mut ws = with_a_pair_apart(&fixture);
    let apart = groups_apart(&ws);
    let [group] = &apart[..] else {
        panic!("{apart:?}");
    };
    let paths: Vec<_> = group.members().iter().map(|file| &file.path).collect();
    let pair = ["pair.jpg", "pair.arw"].map(|name| fixture.source().join(name));
    assert_eq!(paths, pair.iter().collect::<Vec<_>>());

    ws.join_group(group).unwrap();
    assert_eq!(shown(&ws), (1, vec![2]));
    assert_eq!(groups_apart(&ws), []);
    drop(ws);
    let ws = reopen(&fixture.library());
    assert_eq!((shown(&ws), groups_apart(&ws)), ((1, vec![2]), vec![]));
    assert_eq!(said(&ws)["pair.jpg"].1.as_deref(), Some("Primary"));
    assert_eq!(ws.check(true).findings, []);
}

/// A line that cannot be read may name any asset, so nobody can tell which are in no record. What the
/// other lines say of a pair still holds.
#[test]
fn a_damaged_line_costs_no_group() {
    let fixture = Fixture::with(&[]);
    let ws = with_a_pair_apart(&fixture);
    let records = ImportRecords::of(ws.root());
    assert_eq!(
        records.read().assets,
        Ok(ws.asset_ids().into_iter().collect())
    );
    let folder = ws.root().join(".library/imports");
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let mut lines = fs::read(&path).unwrap();
        lines.extend(b"rot\n");
        fs::write(path, lines).unwrap();
    }
    assert!(records.read().assets.unwrap_err().contains("damaged"));
    assert_eq!(groups_apart(&ws).len(), 1);
}

/// Any import does it, also one of another folder and one that copies.
#[test]
fn the_next_import_joins_a_pair_that_was_left_apart() {
    for mode in [ImportMode::Relocate, ImportMode::Copy] {
        let fixture = Fixture::with(&[]);
        let mut ws = with_a_pair_apart(&fixture);
        let other = fixture.dir.path().join("another-folder");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("later.png"), b"a later photo").unwrap();
        let summary = import(&mut ws, &other, mode).unwrap();
        assert_eq!((summary.imported_count(), summary.not_joined.len()), (1, 0));
        assert_eq!(shown(&ws), (2, vec![2]));
    }
}

#[test]
fn a_pair_that_a_person_took_apart_or_threw_away_is_left() {
    let empty = Vec::<ApartGroup>::new();
    // Taken apart after it was whole, and only one half of it taken out.
    for taken in [1, 2] {
        let fixture = Fixture::with(&[]);
        let mut ws = with_a_pair_apart(&fixture);
        let group = groups_apart(&ws).remove(0);
        ws.join_group(&group).unwrap();
        for file in group.members().iter().rev().take(taken) {
            ws.set_stack_membership(&file.asset_id, None).unwrap();
        }
        assert_eq!(groups_apart(&ws), empty);
        let before = said(&ws);
        relocate(&mut ws, &fixture.source());
        assert_eq!(said(&ws), before);
        // Not even when it is asked for outright.
        ws.join_group(&group).unwrap();
        assert_eq!(said(&ws), before);
    }
    let fixture = Fixture::with(&[]);
    let mut ws = with_a_pair_apart(&fixture);
    let raw = groups_apart(&ws)[0].members()[1].asset_id;
    ws.soft_delete(&raw, 30).unwrap();
    assert_eq!(groups_apart(&ws), empty);
    let before = said(&ws);
    relocate(&mut ws, &fixture.source());
    assert_eq!(said(&ws), before);
}

/// Two files of one name that no import took as a pair are not made one afterwards.
#[test]
fn files_that_came_in_one_by_one_are_not_paired() {
    let fixture = Fixture::with(&[("pair.jpg", b"the jpeg".to_vec())]);
    let mut ws = library(&fixture.library());
    relocate(&mut ws, &fixture.source());
    fs::write(fixture.source().join("pair.arw"), b"the raw").unwrap();
    relocate(&mut ws, &fixture.source());
    relocate(&mut ws, &fixture.source());
    assert_eq!(groups_apart(&ws), []);
    assert_eq!(shown(&ws), (2, vec![]));
}

/// The open that puts a file back is killed at every step of that, with a rename that refuses to
/// replace and, where the file system has none, with a link in its place.
#[test]
fn a_kill_while_a_file_is_put_back_loses_nothing() {
    let files = vec![
        ("pair.jpg", b"the jpeg".to_vec()),
        ("pair.arw", b"the raw".to_vec()),
    ];
    let expected = uncut(&files, ImportMode::Relocate);
    for rename in ["with", "without"] {
        let mut reached = BTreeSet::new();
        for step in 0.. {
            let fixture = cut_before_the_chain(&files);
            assert_eq!(assert_all_whole(&fixture, &files, "before").len(), 1);
            let Some(at) = killed(&fixture, step, "open", rename) else {
                break;
            };
            let when = format!("put back {rename}, killed at step {step}, {at}");
            assert_all_whole(&fixture, &files, &when);
            assert_goes_on(&fixture, &files, &expected, &when);
            reached.insert(at);
        }
        let mut all = vec!["PutBack", "FlushBack", "RemoveRecords"];
        if rename == "without" {
            all.push("Linked");
        }
        for step in all {
            assert!(reached.contains(step), "{rename}: {step} in {reached:?}");
        }
    }
}

// ── Failures ────────────────────────────────────────────────────────────────

/// Every write, flush and rename fails once, and once for good from there on. Whatever the run
/// says, no file is lost, and once the disk works again the next run ends as an uncut one.
#[test]
fn a_failure_at_any_step_loses_no_file() {
    let files = photos()[..3].to_vec();
    let expected = uncut(&files, ImportMode::Relocate);
    for cut in [Cut::Fail, Cut::FailFromHere] {
        for without in [false, true] {
            let steps = for_every_step(|step| {
                let fixture = Fixture::with(&files);
                let mut ws = library(&fixture.library());
                let mut run = || {
                    cut_at(step, cut, || {
                        import(&mut ws, &fixture.source(), ImportMode::Relocate)
                    })
                };
                let (ended, reached) = if without {
                    without_rename_to_free(run)
                } else {
                    run()
                };
                let Some(at) = reached.get(step) else {
                    return false;
                };
                let when = format!("{cut:?} at step {step}, {at:?}");
                assert_all_whole(&fixture, &files, &when);
                if let Ok(summary) = ended {
                    assert_told_truly(&fixture, &files, &summary, &when);
                }
                drop(ws);
                assert_goes_on(&fixture, &files, &expected, &when);
                true
            });
            assert!(steps > 12 * files.len(), "only {steps} steps");
        }
    }
}

/// Every file has one outcome, and it says where the file is. Those that a run stopped by a full disk
/// did not reach are counted and lie where they were.
fn assert_told_truly(
    fixture: &Fixture,
    files: &[(&str, Vec<u8>)],
    summary: &ImportExecutionSummary,
    when: &str,
) {
    let told = summary.outcomes.len() + summary.not_reached;
    assert_eq!(told, files.len(), "{when}: {summary:?}");
    let is_full = matches!(summary.stopped, Some(ImportStop::NoSpace(_)));
    assert!(is_full || summary.not_reached == 0, "{when}: {summary:?}");
    let is_told = |path: &Path| summary.outcomes.iter().any(|(told, _)| told == path);
    for (name, _) in files {
        let path = fixture.source().join(name);
        assert!(is_told(&path) || path.is_file(), "{when}: {name}");
    }
    for (path, outcome) in &summary.outcomes {
        assert!(path.starts_with(fixture.source()));
        match outcome {
            ImportOutcome::Imported { .. } => assert!(!path.exists(), "{when}: {}", path.display()),
            ImportOutcome::NotPutBack(stranded) => {
                assert!(!path.exists(), "{when}: {}", path.display());
                assert!(stranded.library.is_file(), "{when}: {stranded:?}");
            }
            _ => assert!(path.is_file(), "{when}: {} {outcome:?}", path.display()),
        }
    }
}

/// An open whose put-back fails at any step leaves the file whole and the next one ends it.
#[test]
fn a_failure_while_a_file_is_put_back_is_made_good_by_the_next_open() {
    let files = vec![("a.jpg", b"the photo".to_vec())];
    let expected = uncut(&files, ImportMode::Relocate);
    for step in 0.. {
        let fixture = cut_before_the_chain(&files);
        let (ws, reached) = cut_at(step, Cut::FailFromHere, || reopen(&fixture.library()));
        assert_all_whole(&fixture, &files, "while the disk fails");
        if reached.get(step).is_none() {
            break;
        }
        if reached[step] == Step::PutBack {
            let [stranded] = ws.stranded_originals() else {
                panic!("{:?}", ws.stranded_originals());
            };
            assert_eq!(stranded.source, fixture.source().join("a.jpg"));
            assert_eq!(fs::read(&stranded.library).unwrap(), b"the photo");
        }
        drop(ws);
        assert_goes_on(&fixture, &files, &expected, &format!("{:?}", reached[step]));
    }
}

/// The rename of the original is done and reported as failed: the file goes back, and nothing says
/// that it is where it is not.
#[test]
fn a_rename_that_is_done_and_reported_as_failed_is_undone() {
    let files = vec![("a.jpg", b"the photo".to_vec())];
    let expected = uncut(&files, ImportMode::Relocate);
    let fixture = Fixture::with(&files);
    let mut ws = library(&fixture.library());
    let summary = with_fault(Fault::RenameReports, 1, || {
        relocate(&mut ws, &fixture.source())
    });
    let path = fixture.source().join("a.jpg");
    let ImportOutcome::CorruptUnreadable(why) = outcome_of(&summary, &path) else {
        panic!("{summary:?}");
    };
    assert!(why.contains("RenameReports"), "{why}");
    assert_eq!(fs::read(&path).unwrap(), b"the photo");
    assert!(files_below(&fixture.library().join("media")).is_empty());
    drop(ws);
    assert_goes_on(&fixture, &files, &expected, "after a rename that lied");
}

/// The rename fails, and so does the look at whether it was done. The file is where it was, so
/// nobody is told that it is in the library and that its old place can be freed.
#[test]
fn a_file_that_did_not_move_is_never_said_to_be_in_the_library() {
    let files = vec![("a.jpg", b"the photo".to_vec())];
    let expected = uncut(&files, ImportMode::Relocate);
    let fixture = Fixture::with(&files);
    let mut ws = library(&fixture.library());
    let step = step_of(&files, Step::Original);
    let (summary, _) = with_fault(Fault::Look, usize::MAX, || {
        cut_at(step, Cut::Fail, || relocate(&mut ws, &fixture.source()))
    });
    let path = fixture.source().join("a.jpg");
    let ImportOutcome::CorruptUnreadable(why) = outcome_of(&summary, &path) else {
        panic!("{summary:?}");
    };
    assert!(why.contains("injected at Original"), "{why}");
    assert_eq!(fs::read(&path).unwrap(), b"the photo");
    assert!(files_below(&fixture.library().join("media")).is_empty());
    drop(ws);
    assert_goes_on(&fixture, &files, &expected, "after a look that failed");
}

/// The rename is done, a later step fails, and the library cannot be looked at. What is said is that
/// it is not known where the file is, and the next open puts it back.
#[test]
fn an_original_that_cannot_be_looked_at_is_put_back_by_a_later_open() {
    let files = vec![("a.jpg", b"the photo".to_vec())];
    let expected = uncut(&files, ImportMode::Relocate);
    let fixture = Fixture::with(&files);
    let mut ws = library(&fixture.library());
    let step = step_of(&files, Step::FlushLibrary);
    let (summary, _) = with_fault(Fault::Look, usize::MAX, || {
        cut_at(step, Cut::Fail, || relocate(&mut ws, &fixture.source()))
    });
    drop(ws);
    let ImportOutcome::CorruptUnreadable(why) =
        outcome_of(&summary, &fixture.source().join("a.jpg"))
    else {
        panic!("{summary:?}");
    };
    assert!(why.contains("could not be looked at"), "{why}");
    assert_eq!(assert_all_whole(&fixture, &files, "unseen").len(), 1);

    let ws = with_fault(Fault::Look, usize::MAX, || reopen(&fixture.library()));
    assert!(ws.stranded_originals().is_empty(), "it was not seen");
    drop(ws);
    assert_eq!(assert_all_whole(&fixture, &files, "still").len(), 1);
    assert_goes_on(&fixture, &files, &expected, "once it can be looked at");
}

/// An open that cannot list the records puts nothing back, and closes no record either: that is what
/// the next one knows the file by.
#[test]
fn records_that_could_not_be_listed_are_not_settled() {
    let files = vec![("a.jpg", b"the photo".to_vec())];
    let expected = uncut(&files, ImportMode::Relocate);
    let fixture = cut_before_the_chain(&files);
    drop(with_fault(Fault::Listing, 1, || reopen(&fixture.library())));
    assert_eq!(assert_all_whole(&fixture, &files, "unlisted").len(), 1);
    assert_goes_on(&fixture, &files, &expected, "once they can be listed");
}

/// The index is another file than the chain, so after a power cut it can hold the row of a file whose
/// chain is lost. The file went back, and by that row it would be called a duplicate.
#[test]
fn a_file_that_went_back_is_no_duplicate_of_itself() {
    let files = vec![("a.jpg", b"the photo".to_vec())];
    let expected = uncut(&files, ImportMode::Relocate);
    let fixture = Fixture::with(&files);
    drop(library(&fixture.library()));
    relocate(&mut reopen(&fixture.library()), &fixture.source());
    let ending = |dir: &str, ending: &str| {
        let mut files = files_below(&fixture.library().join(dir)).into_iter();
        let found = files.find(|path| path.to_string_lossy().ends_with(ending));
        found.unwrap()
    };
    fs::remove_file(ending("media", ".provenance.cbor")).unwrap();
    // What the record holds until the file is settled.
    let record = ending(".library/imports", ".jsonl");
    let lines = fs::read_to_string(&record).unwrap();
    let begun = lines.split_inclusive('\n').take(2).collect::<String>();
    assert!(begun.contains("importing"), "{begun}");
    fs::write(&record, begun).unwrap();
    assert_goes_on(&fixture, &files, &expected, "after the chain was lost");
}

/// The way back was cut between the rename and its flush. The next open flushes it before it removes
/// what says where the file was.
#[test]
fn a_file_that_is_back_is_flushed_before_its_records_go() {
    let files = vec![("a.jpg", b"the photo".to_vec())];
    let fixture = cut_before_the_chain(&files);
    let (_, reached) = cut_at(usize::MAX, Cut::Fail, || {
        reopen(&cut_before_the_chain(&files).library())
    });
    let flush = reached.iter().position(|at| *at == Step::FlushBack);
    assert_eq!(
        killed(&fixture, flush.unwrap(), "open", "with").as_deref(),
        Some("FlushBack")
    );
    assert!(fixture.source().join("a.jpg").exists(), "it is back");
    let (_, reached) = cut_at(usize::MAX, Cut::Fail, || reopen(&fixture.library()));
    assert_eq!(reached[..2], [Step::FlushBack, Step::RemoveRecords]);
}

/// The chain is what puts a file in the library, so a file whose index rows could not be written is
/// imported, and the next open writes them.
#[test]
fn a_file_with_a_chain_is_in_the_library_without_its_index_rows() {
    let fixture = Fixture::with(&[("a.jpg", b"the photo".to_vec())]);
    let mut ws = library(&fixture.library());
    let step = step_of(&[("a.jpg", b"the photo".to_vec())], Step::Index);
    let (summary, _) = cut_at(step, Cut::Fail, || relocate(&mut ws, &fixture.source()));
    assert_eq!(summary.imported_count(), 1);
    assert!(ws.db().query_timeline(0, 10).unwrap().is_empty());
    drop(ws);
    let ws = reopen(&fixture.library());
    assert_eq!(ws.db().query_timeline(0, 10).unwrap().len(), 1);
}

// ── What stays ──────────────────────────────────────────────────────────────

fn outcome_of(summary: &ImportExecutionSummary, path: &Path) -> ImportOutcome {
    let found = summary.outcomes.iter().find(|(at, _)| at == path);
    found.unwrap_or_else(|| panic!("{summary:?}")).1.clone()
}

fn assert_left(summary: &ImportExecutionSummary, path: &Path, reason: LeftInPlace) {
    match outcome_of(summary, path) {
        ImportOutcome::LeftInPlace(why) => assert_eq!(why, reason, "{}", path.display()),
        other => panic!("{}: {other:?}", path.display()),
    }
}

#[test]
fn links_and_hard_links_stay_and_the_rest_goes() {
    let fixture = Fixture::with(&[
        ("a.jpg", b"plain".to_vec()),
        ("b.jpg", b"two names".to_vec()),
        ("pair.jpg", b"linked pair".to_vec()),
        ("pair.arw", b"its raw file".to_vec()),
    ]);
    let source = fixture.source();
    let outside = fixture.dir.path().join("elsewhere.jpg");
    fs::write(&outside, b"behind the link").unwrap();
    symlink(&outside, source.join("link.jpg")).unwrap();
    fs::hard_link(source.join("b.jpg"), fixture.dir.path().join("other-name")).unwrap();
    fs::hard_link(source.join("pair.jpg"), fixture.dir.path().join("third")).unwrap();

    let mut ws = library(&fixture.library());
    let summary = relocate(&mut ws, &source);
    assert_eq!(summary.imported_count(), 1, "{summary:?}");
    assert_eq!(summary.left_in_place_count(), 4);
    assert_eq!(summary.error_count(), 0);
    assert_left(&summary, &source.join("link.jpg"), LeftInPlace::Link);
    assert_left(&summary, &source.join("b.jpg"), LeftInPlace::HardLinked);
    assert_left(&summary, &source.join("pair.jpg"), LeftInPlace::HardLinked);
    assert_left(&summary, &source.join("pair.arw"), LeftInPlace::WithPrimary);
    assert_eq!(files_below(&source).len(), 3, "and the link");
    assert_eq!(fs::read(&outside).unwrap(), b"behind the link");

    let records = ImportRecords::of(ws.root());
    let run = records.run(records.run_ids().unwrap()[0]).unwrap();
    assert_eq!(run.counts()[&RecordedOutcome::LeftInPlace], 4);

    // Once the reason is gone, the next run takes the pair as one.
    fs::remove_file(fixture.dir.path().join("third")).unwrap();
    assert_eq!(relocate(&mut ws, &source).imported_count(), 2);
    assert_eq!(said(&ws)["pair.arw"].0, ["pair.arw", "pair.jpg"]);
}

/// Of identical files the earliest date is signed, as by an import that copies, also when that file
/// stays where it is. A file that can be no copy is not read for it.
#[test]
fn a_file_that_stays_dates_its_copy_that_goes() {
    let fixture = Fixture::new();
    let photo = b"a scan".to_vec();
    let kept = fixture.write("kept.jpg", &photo, 0);
    fixture.write("later.jpg", &photo, 500);
    let other = fixture.write("other.jpg", b"of another size", 1);
    fs::hard_link(&kept, fixture.dir.path().join("second-name")).unwrap();
    fs::hard_link(&other, fixture.dir.path().join("third-name")).unwrap();
    let (read, unread) = (faults::bytes_read(&kept), faults::bytes_read(&other));

    let mut ws = library(&fixture.library());
    let summary = relocate(&mut ws, &fixture.source());
    assert_eq!(summary.imported_count(), 1, "{summary:?}");
    assert_eq!(summary.duplicate_count(), 0);
    assert_left(&summary, &kept, LeftInPlace::HardLinked);
    let sidecar = &ws.asset(&ws.asset_ids()[0]).unwrap().sidecar;
    assert_eq!(sidecar.original_filename.as_deref(), Some("later.jpg"));
    assert_eq!(sidecar.capture_timestamp, "2020-09-13T12:26:40Z");
    assert_eq!(faults::bytes_read(&kept), read + photo.len() as u64);
    assert_eq!(faults::bytes_read(&other), unread, "no other has its size");
}

/// The same when the source goes before the file that stays is read: its copy does not go without the
/// date.
#[test]
fn a_copy_does_not_go_before_the_file_that_stays_was_read() {
    let fixture = Fixture::new();
    let photo = b"a scan".to_vec();
    let kept = fixture.write("kept.jpg", &photo, 0);
    let later = fixture.write("later.jpg", &photo, 500);
    fs::hard_link(&kept, fixture.dir.path().join("second-name")).unwrap();
    let mut ws = library(&fixture.library());
    let config = ImportConfig {
        import_mode: ImportMode::Relocate,
        ..ImportConfig::default()
    };
    let scan = scan_paths(&[fixture.source()]).unwrap();
    let plan = plan(&scan, ws.db(), &config).unwrap();
    faults::fail(&kept, faults::Op::Read, 4);
    faults::fail(&fixture.source(), faults::Op::Stat, 4);
    let summary = execute(&plan, &mut ws, &config, |_| {}, &CancellationToken::new()).unwrap();
    assert!(
        matches!(summary.stopped, Some(ImportStop::SourceGone(_))),
        "{summary:?}"
    );
    assert_eq!(summary.imported_count(), 0);
    assert_eq!(fs::read(&later).unwrap(), photo);

    assert_eq!(relocate(&mut ws, &fixture.source()).imported_count(), 1);
    let sidecar = &ws.asset(&ws.asset_ids()[0]).unwrap().sidecar;
    assert_eq!(sidecar.capture_timestamp, "2020-09-13T12:26:40Z");
}

/// The signed name is cleaned. The record of the run has the path as it was, bytes included.
#[cfg(target_os = "linux")]
#[test]
fn the_import_record_keeps_a_path_the_signed_name_cannot() {
    use std::os::unix::ffi::OsStrExt as _;
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.source()).unwrap();
    let names: [&[u8]; 3] = [b" b\xffd.jpg", b"back\\slash.jpg", b"line\nbreak.jpg "];
    let mut paths = names.map(|name| fixture.source().join(std::ffi::OsStr::from_bytes(name)));
    for path in &paths {
        fs::write(path, path.as_os_str().as_bytes()).unwrap();
    }
    let mut ws = library(&fixture.library());
    assert_eq!(relocate(&mut ws, &fixture.source()).imported_count(), 3);
    let mut signed: Vec<_> = ws
        .asset_ids()
        .iter()
        .map(|id| {
            ws.asset(id)
                .unwrap()
                .sidecar
                .original_filename
                .clone()
                .unwrap()
        })
        .collect();
    signed.sort();
    assert_eq!(signed, ["backslash.jpg", "b\u{fffd}d.jpg", "linebreak.jpg"]);

    let records = ImportRecords::of(ws.root());
    let run = records.run(records.run_ids().unwrap()[0]).unwrap();
    let mut recorded: Vec<_> = run.files.iter().map(|file| file.path.clone()).collect();
    recorded.sort();
    paths.sort();
    assert_eq!(recorded, paths);
}

/// Another library in the source keeps every one of its files, and is as good as before.
#[test]
fn another_library_in_the_source_is_left_whole() {
    let fixture = Fixture::with(&[("a.jpg", b"plain".to_vec())]);
    let outside = fixture.dir.path().join("b.jpg");
    fs::write(&outside, b"in the other library").unwrap();
    let other = fixture.source().join("old/rehearsal");
    fs::create_dir(fixture.source().join("old")).unwrap();
    let mut held = library(&other);
    import(&mut held, &outside, ImportMode::Copy).unwrap();
    drop(held);
    let before = files_below(&other);

    let mut ws = library(&fixture.library());
    let summary = relocate(&mut ws, &fixture.source());
    assert_eq!(summary.imported_count(), 1, "{summary:?}");
    assert_eq!(summary.left_in_place_count(), before.len());
    for path in &before {
        assert_left(&summary, path, LeftInPlace::OtherLibrary);
    }
    // A folder of it that is named as the source is no less in it.
    let summary = relocate(&mut ws, &other.join("media"));
    assert_eq!(summary.imported_count(), 0, "{summary:?}");
    assert_eq!(files_below(&other), before);
    let report = reopen(&other).check(true);
    assert_eq!((report.findings.len(), report.originals_hashed), (0, 1));
}

/// Whoever deletes the source after the run reads in its report of every file that is still there,
/// those that no import takes included.
#[test]
fn every_file_that_stays_is_told_of() {
    let fixture = Fixture::with(&[
        ("a.jpg", b"plain".to_vec()),
        ("._a.jpg", b"written by a Mac".to_vec()),
        (".DS_Store", b"1".to_vec()),
        ("trip/Thumbs.db", b"2".to_vec()),
        ("trip/desktop.ini", b"3".to_vec()),
        ("edit/.dra/project.db", b"a project".to_vec()),
        ("edit/.dra/deep/still.jpg", b"a still".to_vec()),
        ("code/.git/HEAD", b"ref".to_vec()),
    ]);
    let source = fixture.source();
    let made = Command::new("mkfifo").arg(source.join("pipe")).status();
    assert!(made.unwrap().success());
    let mut ws = library(&fixture.library());
    let summary = relocate(&mut ws, &source);
    assert_eq!((summary.imported_count(), summary.error_count()), (1, 0));
    let mut left = files_below(&source);
    left.push(source.join("pipe"));
    assert_eq!(left.len(), 8);
    for path in &left {
        assert_left(&summary, path, LeftInPlace::NeverImported);
    }
    assert_eq!(summary.left_in_place_count(), left.len());
    let records = ImportRecords::of(ws.root());
    let run = records.run(records.run_ids().unwrap()[0]).unwrap();
    assert_eq!(run.counts()[&RecordedOutcome::LeftInPlace], left.len());

    // An import that copies leaves the source to its user, and says nothing of them.
    let copied = import(&mut ws, &source, ImportMode::Copy).unwrap();
    assert!(copied.outcomes.is_empty(), "{copied:?}");
}

/// A second file of a group that cannot go is joined to the first by a later run that takes it.
#[test]
fn a_file_that_stayed_joins_its_group_later() {
    let fixture = Fixture::with(&[
        ("pair.jpg", b"the jpeg".to_vec()),
        ("pair.arw", b"the raw".to_vec()),
        ("pair.arw.xmp", b"<edit/>".to_vec()),
    ]);
    let other = fixture.dir.path().join("other-name");
    fs::hard_link(fixture.source().join("pair.arw"), &other).unwrap();
    let mut ws = library(&fixture.library());
    let summary = relocate(&mut ws, &fixture.source());
    assert_left(
        &summary,
        &fixture.source().join("pair.arw"),
        LeftInPlace::HardLinked,
    );
    assert_eq!(summary.imported_count(), 2);
    fs::remove_file(other).unwrap();
    let summary = relocate(&mut ws, &fixture.source());
    assert_eq!((summary.imported_count(), summary.outcomes.len()), (1, 1));
    assert_eq!(said(&ws)["pair.arw"].0, ["pair.arw", "pair.jpg"]);
    assert_eq!(shown(&ws), (1, vec![2]));
}

/// A second file that comes late is imported and shows, when the sealed metadata of the first, which
/// has to be written to stack them, went missing under the open library. Nothing is written in its
/// place, and the first shows too.
#[test]
fn a_late_file_shows_when_the_first_cannot_be_written() {
    let fixture = Fixture::with(&[("pair.jpg", b"the jpeg".to_vec())]);
    let mut ws = library(&fixture.library());
    import(&mut ws, &fixture.source(), ImportMode::Copy).unwrap();
    let first = ws.asset_ids()[0];
    let original = ws.original_path(&first).unwrap();
    let blob = original.with_file_name(format!("{}.metadata.bin", first.simple()));
    let sound = fs::read(&blob).unwrap();
    fs::remove_file(&blob).unwrap();

    fs::write(fixture.source().join("pair.arw"), b"the raw").unwrap();
    let summary = import(&mut ws, &fixture.source(), ImportMode::Copy).unwrap();
    assert_eq!((summary.imported_count(), summary.error_count()), (1, 0));
    assert!(!blob.exists(), "nothing is written in its place");
    let first = ws.asset(&first).unwrap();
    assert_eq!(first.chain.records().len(), 1, "the refused record is gone");
    assert_eq!(shown(&ws).0, 2, "neither is hidden");

    fs::write(&blob, sound).unwrap();
    drop(ws);
    let ws = reopen(&fixture.library());
    assert_eq!(ws.check(true).findings, []);
    assert_eq!(shown(&ws).0, 2);
}

/// The JPEG stands for a HEIC and a RAW that are relocated with it, and takes the place of the HEIC
/// when an earlier run relocated that one alone.
#[test]
fn a_relocated_jpeg_stands_for_a_heic_and_a_raw() {
    let files = [("a.heic", b"the heic".to_vec()), ("a.arw", b"raw".to_vec())];
    let jpeg = ("a.jpg", b"the jpeg".to_vec());

    let fixture = Fixture::with(&files);
    fixture.write(jpeg.0, &jpeg.1, 3);
    let mut ws = library(&fixture.library());
    assert_eq!(relocate(&mut ws, &fixture.source()).imported_count(), 3);
    assert_eq!(shown_names(&ws), ["a.jpg"]);

    let fixture = Fixture::with(&files);
    let raw = fixture.source().join("a.arw");
    let other = fixture.dir.path().join("other-name");
    fs::hard_link(&raw, &other).unwrap();
    let mut ws = library(&fixture.library());
    let summary = relocate(&mut ws, &fixture.source());
    assert_left(&summary, &raw, LeftInPlace::HardLinked);
    assert_eq!(shown_names(&ws), ["a.heic"]);
    fs::remove_file(other).unwrap();
    fixture.write(jpeg.0, &jpeg.1, 3);
    assert_eq!(relocate(&mut ws, &fixture.source()).imported_count(), 2);
    assert_eq!(shown_names(&ws), ["a.jpg"]);
    assert_eq!(shown(&ws), (1, vec![3]));
    assert_eq!(files_below(&fixture.source()), Vec::<PathBuf>::new());
}

#[test]
fn a_read_only_file_goes_and_one_in_a_read_only_folder_stays() {
    let fixture = Fixture::with(&[
        ("a.jpg", b"write protected".to_vec()),
        ("closed/b.jpg", b"in a closed folder".to_vec()),
    ]);
    let (a, closed) = (
        fixture.source().join("a.jpg"),
        fixture.source().join("closed"),
    );
    fs::set_permissions(&a, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o555)).unwrap();
    // Root may write anywhere, so nothing is closed to it.
    let is_closed = fs::write(closed.join("probe"), b"").is_err();
    let mut ws = library(&fixture.library());
    let summary = relocate(&mut ws, &fixture.source());
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
    if !is_closed {
        return;
    }
    assert_eq!(summary.imported_count(), 1);
    assert_left(
        &summary,
        &closed.join("b.jpg"),
        LeftInPlace::FolderNotWritable,
    );
    assert!(!a.exists());
}

/// What needs another user or a mount to be made is asked of the facts alone.
#[test]
fn a_file_of_another_user_mount_or_kind_stays() {
    let on = Mounted {
        dev: 1,
        mount: Some(7),
    };
    let plain = Facts {
        is_link: false,
        is_file: true,
        links: 1,
        owner: 1000,
        on,
        folder_writable: true,
    };
    assert_eq!(left_for(plain, 1000, on), None);
    let owned = Facts { owner: 0, ..plain };
    assert_eq!(left_for(owned, 1000, on), Some(LeftInPlace::OtherOwner));
    let pipe = Facts {
        is_file: false,
        ..plain
    };
    assert_eq!(left_for(pipe, 1000, on), Some(LeftInPlace::NotAFile));
    for elsewhere in [
        Mounted { dev: 2, ..on },
        // The same file system, bound to a second place.
        Mounted {
            mount: Some(8),
            ..on
        },
    ] {
        let facts = Facts {
            on: elsewhere,
            ..plain
        };
        assert_eq!(
            left_for(facts, 1000, on),
            Some(LeftInPlace::OtherFilesystem)
        );
    }
}

/// The bytes of a duplicate are in the library, and the file stays: a run deletes nothing.
#[test]
fn a_duplicate_stays_where_it_is() {
    let fixture = Fixture::with(&[
        ("a.jpg", b"the photo".to_vec()),
        ("copy/a.jpg", b"the photo".to_vec()),
        ("b.jpg", b"held before".to_vec()),
    ]);
    let mut ws = library(&fixture.library());
    let held = fixture.dir.path().join("b.jpg");
    fs::write(&held, b"held before").unwrap();
    import(&mut ws, &held, ImportMode::Copy).unwrap();
    let summary = relocate(&mut ws, &fixture.source());
    assert_eq!(
        (summary.imported_count(), summary.duplicate_count()),
        (1, 2)
    );
    assert_eq!(files_below(&fixture.source()).len(), 2);
}

// ── Changes ─────────────────────────────────────────────────────────────────

/// Saving a file while the run reads it, or between its two reads, leaves the new file where it is.
#[test]
fn a_file_that_changes_is_left_as_it_is_now() {
    let fixture = Fixture::with(&[("a.jpg", b"before".to_vec())]);
    let path = fixture.source().join("a.jpg");
    let mut ws = library(&fixture.library());
    faults::edit_during_read(&path, b"saved while it was read");
    let summary = relocate(&mut ws, &fixture.source());
    assert!(matches!(
        outcome_of(&summary, &path),
        ImportOutcome::ChangedSincePlan
    ));
    assert_eq!(fs::read(&path).unwrap(), b"saved while it was read");
    assert!(ws.asset_ids().is_empty());

    // After the first read: what was looked at is not what is there now.
    let volume = Volume::of(ws.root()).unwrap();
    let looked_at = volume.inspect(&path).unwrap();
    fs::write(&path, b"saved after it was read").unwrap();
    assert!(looked_at.open().unwrap().is_none());
    // Of the same size and time, with nothing but the time of the change to tell.
    let looked_at = volume.inspect(&path).unwrap();
    let times = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, b"saved after it was red!").unwrap();
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(times).unwrap();
    assert!(looked_at.open().unwrap().is_none());
    // While it is held open, by a write to it and by another file in its place.
    let held = volume.inspect(&path).unwrap().open().unwrap().unwrap();
    assert!(held.is_unchanged().unwrap());
    fs::write(&path, b"written again").unwrap();
    assert!(!held.is_unchanged().unwrap());
    let held = volume.inspect(&path).unwrap().open().unwrap().unwrap();
    let new = path.with_extension("new");
    fs::write(&new, b"written again").unwrap();
    fs::rename(&new, &path).unwrap();
    assert!(!held.is_unchanged().unwrap());
}

/// The EXIF of a TIFF is read by itself, after the read for the hash. A file that is saved during it
/// is not imported with what either of the two said.
#[test]
fn a_tiff_that_is_saved_while_its_metadata_is_read_is_left_as_it_is_now() {
    // One directory with `Model`, and no picture.
    let tiff = |model: &[u8; 3]| {
        let mut tiff = b"II\x2A\0\x08\0\0\0\x01\0\x10\x01\x02\0\x04\0\0\0".to_vec();
        tiff.extend(model);
        tiff.resize(1 << 20, 0);
        tiff
    };
    let fixture = Fixture::with(&[("a.tiff", tiff(b"Old"))]);
    let path = fixture.source().join("a.tiff");
    let mut ws = library(&fixture.library());
    // Past the read for the hash and the start that tells what the file is.
    let (hashed, head) = (1 << 20, 64 << 10);
    faults::edit_after(&path, hashed + head, &tiff(b"New"));
    let summary = relocate(&mut ws, &fixture.source());
    assert!(
        matches!(outcome_of(&summary, &path), ImportOutcome::ChangedSincePlan),
        "{summary:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), tiff(b"New"));
    assert!(ws.asset_ids().is_empty());

    // Saved once more in peace, it is imported as it is.
    let summary = relocate(&mut ws, &fixture.source());
    assert_eq!(summary.imported_count(), 1, "{summary:?}");
    let camera = ws
        .asset(&ws.asset_ids()[0])
        .unwrap()
        .sidecar
        .camera_id
        .clone();
    assert_eq!(camera.unwrap().model, "New");
}

/// Something is saved under the old name before the file is put back: neither is replaced, the
/// original stays in the library, both paths are told, and it goes back once the place is free.
#[test]
fn an_original_whose_place_is_taken_stays_in_the_library() {
    for rename in [true, false] {
        let files = vec![("a.jpg", b"the original".to_vec())];
        let expected = uncut(&files, ImportMode::Relocate);
        let fixture = cut_before_the_chain(&files);
        let path = fixture.source().join("a.jpg");
        fs::write(&path, b"another file").unwrap();
        for _ in 0..2 {
            let open = || reopen(&fixture.library());
            let ws = if rename {
                open()
            } else {
                without_rename_to_free(open)
            };
            let [stranded] = ws.stranded_originals() else {
                panic!("{:?}", ws.stranded_originals());
            };
            assert_eq!(stranded.source, path);
            assert_eq!(fs::read(&stranded.library).unwrap(), b"the original");
            assert_eq!(fs::read(&path).unwrap(), b"another file");
        }
        // Nor is the scrub of leftovers let near it, or a run that copies.
        let mut ws = reopen(&fixture.library());
        import(&mut ws, &path, ImportMode::Copy).unwrap();
        assert_eq!(ws.stranded_originals().len(), 1);
        drop(ws);
        fs::remove_file(&path).unwrap();
        // Its folder is gone too.
        fs::remove_dir(fixture.source()).unwrap();
        assert_eq!(reopen(&fixture.library()).stranded_originals().len(), 1);
        fs::create_dir(fixture.source()).unwrap();
        let ws = reopen(&fixture.library());
        assert!(ws.stranded_originals().is_empty());
        assert_eq!(fs::read(&path).unwrap(), b"the original");
        assert_eq!(ws.asset_ids().len(), 1, "the other file, copied");
        drop(ws);
        let _ = expected;
    }
}

/// No ending is reserved: a file that has the ending of a record or of an unfinished write goes like
/// any other, and no scrub takes it for one of the library's own.
#[test]
fn files_with_the_endings_of_records_go_and_outlive_the_scrub() {
    let files: Vec<(&str, Vec<u8>)> = [
        "x.cbor",
        "x.CBOR",
        "x.tmp",
        "Y.TMP",
        "x.new",
        "x.provenance.cbor",
        "x.sidecar.cbor",
        "x.metadata.bin",
        "a.jpg.tmp",
        "none",
        "trailing.",
    ]
    .map(|name| (name, format!("the bytes of {name}").into_bytes()))
    .to_vec();
    let fixture = Fixture::with(&files);
    let mut ws = library(&fixture.library());
    let summary = relocate(&mut ws, &fixture.source());
    assert_eq!(summary.imported_count(), files.len(), "{summary:?}");
    assert!(files_below(&fixture.source()).is_empty());
    drop(ws);

    let media = fixture.library().join("media");
    // The start of the year 2100.
    let later = std::time::UNIX_EPOCH + std::time::Duration::from_hours(24 * 47_482);
    crate::library::scrub::scrub_unfinished_before(&media, later).unwrap();
    let ws = reopen(&fixture.library());
    assert!(ws.check(true).findings.is_empty());
    for id in ws.asset_ids() {
        let name = ws
            .asset(&id)
            .unwrap()
            .sidecar
            .original_filename
            .clone()
            .unwrap();
        let held = fs::read(ws.original_path(&id).unwrap()).unwrap();
        assert_eq!(held, format!("the bytes of {name}").into_bytes());
    }
}

// ── Refusals ────────────────────────────────────────────────────────────────

fn refused(ws: &mut Workspace, source: &Path) -> CannotRelocate {
    let error = import(ws, source, ImportMode::Relocate).unwrap_err();
    *error.downcast::<CannotRelocate>().unwrap()
}

#[test]
fn a_source_that_holds_the_library_or_lies_in_it_is_refused() {
    let fixture = Fixture::with(&[("a.jpg", b"a".to_vec())]);
    let inside = fixture.source().join("library");
    let mut ws = library(&inside);
    import(&mut ws, &fixture.source().join("a.jpg"), ImportMode::Copy).unwrap();
    let before = files_below(&inside);
    assert!(matches!(
        check_relocation(&[fixture.source()], &inside),
        Err(CannotRelocate::Library(_))
    ));
    assert!(matches!(
        refused(&mut ws, &fixture.source()),
        CannotRelocate::Library(_)
    ));
    // Through a link that hides it, and from within.
    let link = fixture.dir.path().join("link");
    symlink(inside.join("media"), &link).unwrap();
    assert!(matches!(
        check_relocation(std::slice::from_ref(&link), &inside),
        Err(CannotRelocate::Library(_))
    ));
    assert!(matches!(
        refused(&mut ws, &link),
        CannotRelocate::Library(_)
    ));
    assert_eq!(files_below(&inside), before);
    // A file beside the library is not the folder that holds it.
    let file = fixture.source().join("a.jpg");
    check_relocation(std::slice::from_ref(&file), &inside).unwrap();
    assert_eq!(relocate(&mut ws, &file).duplicate_count(), 1);
}

/// The folder for media of the library can be a link to elsewhere, which is then the library too.
#[test]
fn a_source_that_holds_the_media_of_the_library_is_refused() {
    let fixture = Fixture::with(&[("a.jpg", b"a".to_vec())]);
    let mut ws = library(&fixture.library());
    import(&mut ws, &fixture.source(), ImportMode::Copy).unwrap();
    drop(ws);
    let (media, moved) = (
        fixture.library().join("media"),
        fixture.source().join("kept/media"),
    );
    fs::create_dir(fixture.source().join("kept")).unwrap();
    fs::rename(&media, &moved).unwrap();
    symlink(&moved, &media).unwrap();
    let before = files_below(&fixture.source());

    let mut ws = reopen(&fixture.library());
    for source in [fixture.source(), moved.clone(), media] {
        assert!(matches!(
            check_relocation(std::slice::from_ref(&source), &fixture.library()),
            Err(CannotRelocate::Library(_))
        ));
        assert!(matches!(
            refused(&mut ws, &source),
            CannotRelocate::Library(_)
        ));
    }
    assert_eq!(files_below(&fixture.source()), before);
}

/// A folder on another file system than the tests' own, where the machine has one.
fn elsewhere(from: &Path) -> Option<TempDir> {
    use std::os::unix::fs::MetadataExt as _;
    let dev = fs::metadata(from).unwrap().dev();
    let there = fs::metadata("/dev/shm").ok()?;
    (there.dev() != dev).then(|| TempDir::new_in("/dev/shm").ok())?
}

#[test]
fn another_file_system_is_refused_and_nothing_is_copied() {
    let fixture = Fixture::new();
    let mut ws = library(&fixture.library());
    let Some(other) = elsewhere(&fixture.library()) else {
        eprintln!("not run: every folder is on one file system");
        return;
    };
    let photo = other.path().join("a.jpg");
    fs::write(&photo, b"far away").unwrap();
    assert!(matches!(
        check_relocation(&[other.path().to_path_buf()], &fixture.library()),
        Err(CannotRelocate::OtherFilesystem { .. })
    ));
    assert!(matches!(
        refused(&mut ws, other.path()),
        CannotRelocate::OtherFilesystem { .. }
    ));
    // The rename itself refuses too, whatever was looked at before it.
    let error = rename_in(&photo, &fixture.library().join("a.jpg")).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::CrossesDevices);
    assert_eq!(fs::read(&photo).unwrap(), b"far away");
    assert_left_by_inspection(&ws, &photo);
}

/// A file of another file system deeper in the source is left there.
fn assert_left_by_inspection(ws: &Workspace, photo: &Path) {
    let volume = Volume::of(ws.root()).unwrap();
    assert!(matches!(
        volume.inspect(photo),
        Err(ReadError::Left(LeftInPlace::OtherFilesystem))
    ));
}

const MOUNTS: &str = "CAPSULE_TEST_RELOCATE_MOUNTS";

/// The half of the test of mounts that runs where it may mount: run only by that one.
#[test]
fn a_child_with_mounts_in_its_source() {
    let Some(dir) = std::env::var_os(MOUNTS).map(PathBuf::from) else {
        return;
    };
    let source = dir.join("source");
    // The one mount is an empty file system, and the other shows a folder of the library's own.
    fs::write(source.join("other/b.jpg"), b"another file system").unwrap();
    let mut ws = reopen(&dir.join("library"));
    let summary = relocate(&mut ws, &source);
    assert_eq!(summary.imported_count(), 1, "{summary:?}");
    for name in ["other/b.jpg", "bound/c.jpg"] {
        assert_left(&summary, &source.join(name), LeftInPlace::OtherFilesystem);
    }
    assert!(!source.join("a.jpg").exists());
    assert_eq!(
        fs::read(source.join("other/b.jpg")).unwrap(),
        b"another file system"
    );
    println!("MOUNTS-TESTED");
}

/// Another file system deeper in the source, and the library's own bound to a second place there,
/// are both out of the reach of a rename: their files stay.
#[cfg(target_os = "linux")]
#[test]
fn files_on_a_mount_below_the_source_stay() {
    let fixture = Fixture::with(&[("a.jpg", b"plain".to_vec())]);
    let dir = fixture.dir.path();
    for folder in ["source/other", "source/bound", "behind"] {
        fs::create_dir(dir.join(folder)).unwrap();
    }
    fs::write(dir.join("behind/c.jpg"), b"bound here").unwrap();
    drop(library(&fixture.library()));
    let script = "mount -t tmpfs none \"$1/source/other\" && \
        mount --bind \"$1/behind\" \"$1/source/bound\" || exit 77; shift; exec \"$@\"";
    let ran = Command::new("unshare")
        .args(["-rm", "sh", "-c", script, "sh"])
        .arg(dir)
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "import::relocate::tests::a_child_with_mounts_in_its_source",
            "--nocapture",
        ])
        .env(MOUNTS, dir)
        .output();
    let Ok(output) = ran else {
        eprintln!("not run: there is no unshare");
        return;
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // A system can forbid a user a namespace of their own.
    if !stdout.contains("running 1 test") {
        eprintln!("not run: no mount could be made: {stderr}");
        return;
    }
    assert!(stdout.contains("MOUNTS-TESTED"), "{stdout}\n{stderr}");
    assert_eq!(fs::read(dir.join("behind/c.jpg")).unwrap(), b"bound here");
}

#[test]
fn an_archive_is_refused() {
    let fixture = Fixture::new();
    let mut ws = library(&fixture.library());
    let archive = fixture.source().join("photos.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
    zip.start_file("a.jpg", zip::write::SimpleFileOptions::default())
        .unwrap();
    std::io::Write::write_all(&mut zip, b"a photo").unwrap();
    zip.finish().unwrap();
    let scan = scan_paths(&[fixture.source()]).unwrap();
    let config = ImportConfig {
        import_mode: ImportMode::Relocate,
        ..ImportConfig::default()
    };
    let mut plan = plan(&scan, ws.db(), &config).unwrap();
    for (candidate, _) in &mut plan.actions {
        // As the adapter that reads the archive names its files.
        let entry = archive.join("a.jpg");
        candidate.source_paths = vec![entry.clone()];
        candidate.members[0].0 = entry;
    }
    let error = execute(&plan, &mut ws, &config, |_| {}, &CancellationToken::new()).unwrap_err();
    assert!(matches!(
        *error.downcast::<CannotRelocate>().unwrap(),
        CannotRelocate::Archive(_)
    ));
    assert!(archive.is_file());
}

// ── Space ───────────────────────────────────────────────────────────────────

/// The originals need no room, what is made beside them does, and a run that has none left stops
/// before the next group.
#[test]
fn the_room_asked_for_is_that_of_the_records() {
    let files = vec![
        ("pair.jpg", vec![1; 400_000]),
        ("pair.arw", vec![2; 400_000]),
        ("z.jpg", vec![3; 400_000]),
    ];
    let fixture = Fixture::with(&files);
    let mut ws = library(&fixture.library());
    let previews = 3 * 400_000 / 8;
    let needed = RELOCATION_FLOOR + 3 * RELOCATION_PER_FILE + previews;
    room::say(&fixture.library(), needed - 1);
    let error = import(&mut ws, &fixture.source(), ImportMode::Relocate).unwrap_err();
    let space = *error.downcast::<NotEnoughSpace>().unwrap();
    assert_eq!((space.needed, space.available), (needed, needed - 1));
    assert_eq!(files_below(&fixture.source()).len(), 3);

    room::say(&fixture.library(), needed);
    let config = ImportConfig {
        import_mode: ImportMode::Relocate,
        ..ImportConfig::default()
    };
    let planned = plan(&scan_paths(&[fixture.source()]).unwrap(), ws.db(), &config).unwrap();
    let fill = |event| {
        if matches!(
            event,
            crate::import::ImportProgressEvent::CandidateCompleted { .. }
        ) {
            room::say(&fixture.library(), RELOCATION_FLOOR - 1);
        }
    };
    let summary = execute(&planned, &mut ws, &config, fill, &CancellationToken::new()).unwrap();
    assert!(matches!(summary.stopped, Some(ImportStop::NoSpace(_))));
    let left = files_below(&fixture.source()).len();
    assert_eq!(summary.not_reached, left);
    assert!(left == 1 || left == 2, "the pair is whole: {left}");
    room::say(&fixture.library(), needed);
    assert_eq!(relocate(&mut ws, &fixture.source()).imported_count(), left);
    assert_clean(&ws, &files);
}

/// A RAW that is relocated beside a JPEG the library has, and cannot be stacked with it, is named. It
/// is no longer in the source, and the next run stacks the two all the same.
#[test]
fn a_relocated_file_that_cannot_be_stacked_is_named_and_stacked_by_the_next_run() {
    let fixture = Fixture::with(&[("pair.jpg", b"the jpeg".to_vec())]);
    let mut ws = library(&fixture.library());
    import(&mut ws, &fixture.source(), ImportMode::Copy).unwrap();
    let broken = Unwritable::make(&ws, &ws.asset_ids()[0]);
    let raw = fixture.source().join("pair.arw");
    fs::write(&raw, b"the raw").unwrap();
    let summary = relocate(&mut ws, &fixture.source());
    assert_eq!((summary.imported_count(), summary.error_count()), (1, 0));
    assert!(!raw.exists(), "it is in the library");
    assert!(summary.not_joined.iter().any(|file| file.path == raw));
    assert_eq!(shown(&ws).0, 2, "neither is hidden");

    broken.mend();
    drop(ws);
    let mut ws = reopen(&fixture.library());
    assert_eq!(ws.check(true).findings, []);
    assert_eq!(relocate(&mut ws, &fixture.source()).not_joined, []);
    assert_eq!(shown(&ws), (1, vec![2]));
}

/// Relocate the sources of `fixture` with their folders as albums.
fn relocate_folders(
    ws: &mut Workspace,
    fixture: &Fixture,
) -> Result<ImportExecutionSummary, Failure> {
    let sources = [fixture.source()];
    let scan = scan_paths(&sources)?;
    let config = ImportConfig {
        import_mode: ImportMode::Relocate,
        folders: Some(FolderAlbums::new(&scan, &sources, &ws.albums())?),
        ..ImportConfig::default()
    };
    let plan = plan(&scan, ws.db(), &config)?;
    execute(&plan, ws, &config, |_| {}, &CancellationToken::new())
}

/// The names of the files in each album, and how many files each stack has.
fn in_albums(ws: &Workspace) -> (BTreeSet<(String, String)>, Vec<usize>) {
    let mut albums = BTreeSet::new();
    let mut stacks = BTreeMap::<Uuid, usize>::new();
    for id in ws.asset_ids() {
        let asset = ws.asset(&id).unwrap();
        let album = ws.album_name(&asset.album_id).unwrap().to_owned();
        albums.insert((album, asset.sidecar.original_filename.clone().unwrap()));
        if let Some(Some(stack)) = asset.sidecar.stack_membership.get() {
            *stacks.entry(stack.stack_id).or_default() += 1;
        }
    }
    (albums, stacks.into_values().collect())
}

/// #2158: a run that failed at any step inside a pair leaves a RAW alone in the source. A newer copy of
/// it elsewhere is still not taken before it.
#[test]
fn a_pair_that_was_cut_is_still_taken_before_a_newer_copy_of_its_raw() {
    let files: [(&str, &[u8], u64); 4] = [
        ("norway/1.jpg", b"jpeg", 1),
        ("norway/1.arw", b"the raw", 1),
        ("unsorted/copy.arw", b"the raw", 9),
        ("unsorted/copy.jpg", b"jpeg", 9),
    ];
    let albums = ["1.arw", "1.jpg"].map(|name| ("norway".to_owned(), name.to_owned()));
    let expected = (BTreeSet::from(albums), vec![2]);
    let mut cuts = 0;
    for step in 0.. {
        let fixture = Fixture::new();
        for (name, bytes, age) in files {
            // One folder deeper each, so that the two copies are no pair themselves.
            let name = name
                .replace("copy.arw", "raws/1.arw")
                .replace("copy.jpg", "jpegs/1.jpg");
            fixture.write(&name, bytes, age);
        }
        let mut ws = library(&fixture.library());
        let (_, reached) = cut_at(step, Cut::FailFromHere, || {
            relocate_folders(&mut ws, &fixture).map(|_| ())
        });
        drop(ws);
        let mut ws = reopen(&fixture.library());
        let first = in_albums(&ws).0.len();
        cuts += usize::from(first == 1);
        let summary = relocate_folders(&mut ws, &fixture).unwrap();
        assert_eq!(summary.not_joined, [], "failed at step {step}");
        assert_eq!(in_albums(&ws), expected, "failed at step {step}");
        if reached.len() <= step {
            break;
        }
    }
    assert!(cuts > 0, "no failure came between the two files");
}

/// The RAW of a pair stays in the source, because it has a second name, and a copy of it goes into
/// another album. The report names that the two are apart.
#[test]
fn a_copy_that_stands_in_for_a_file_that_stays_is_named() {
    let fixture = Fixture::new();
    fixture.write("norway/1.jpg", b"jpeg", 1);
    let raw = fixture.write("norway/1.arw", b"the raw", 1);
    fs::hard_link(&raw, fixture.dir.path().join("second name.arw")).unwrap();
    fixture.write("unsorted/1.arw", b"the raw", 9);
    let mut ws = library(&fixture.library());
    let summary = relocate_folders(&mut ws, &fixture).unwrap();
    assert_eq!(
        (summary.imported_count(), summary.left_in_place_count()),
        (2, 1),
        "{:?}",
        summary.outcomes
    );
    let [apart] = &summary.not_joined[..] else {
        panic!("{:?}", summary.not_joined);
    };
    assert_eq!(apart.kind, JoinKind::Album);
    assert!(apart.reason.contains("norway") && apart.reason.contains("unsorted"));
}
