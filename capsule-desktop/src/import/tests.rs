//! What is asked for as patterns, the dry run beside an open library, and the guess of the time left.

use std::path::Path;
use std::sync::mpsc::{Receiver, channel};

use capsule_app::session::Event;
use capsule_library::import::{FoundExport, SourceGone, pattern_of_folder};
use tempfile::TempDir;
use tokio::sync::mpsc::UnboundedReceiver;

use super::*;
use crate::library::{self, Step};

/// A library that is open, and a folder `new` beside it with a photo and a video of a trip.
struct Scene {
    scratch: TempDir,
    session: Arc<Session>,
    events: UnboundedReceiver<Event>,
}

impl Scene {
    fn new() -> Self {
        let scratch = TempDir::new().unwrap();
        for (name, size) in [("loose.jpg", 10), ("Trip/a.jpg", 20), ("Trip/clip.mov", 30)] {
            let path = scratch.path().join("new").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut photo = b"\xFF\xD8\xFF\xD9".to_vec();
            photo.extend(name.bytes().cycle().take(size - 4));
            std::fs::write(path, photo).unwrap();
        }
        let path = scratch.path().join("Library");
        let opened = library::enter(&path, Step::Create, "correct horse").unwrap();
        Self {
            session: Arc::new(opened.session),
            events: opened.events,
            scratch,
        }
    }

    fn new_files(&self) -> std::path::PathBuf {
        self.scratch.path().join("new")
    }

    fn request(&self) -> Request {
        Request {
            sources: vec![self.new_files()],
            ..Request::default()
        }
    }

    fn check(&self, request: Request, known: KnownSources, stop: &CancellationToken) -> Heard {
        let (tell, told) = channel();
        let tell = move |event| tell.send(event).unwrap();
        check(&self.session, request, known, stop.clone(), tell).unwrap();
        Heard(told)
    }

    /// What a check of `request` finds, waited for.
    fn checked(&self, request: Request, known: KnownSources) -> Checked {
        let heard = self.check(request, known, &CancellationToken::new());
        *heard.end().unwrap().expect("nobody stopped it")
    }
}

struct Heard(Receiver<Told>);

impl Heard {
    fn end(&self) -> Result<Option<Box<Checked>>, ImportFailure> {
        loop {
            if let Told::Done(end) = self.0.recv().unwrap() {
                return end;
            }
        }
    }
}

#[test]
fn a_check_says_what_an_import_would_do_and_writes_nothing() {
    let scene = Scene::new();
    let request = Request {
        folders_as_albums: true,
        flag: CullFlag::Pick,
        ..scene.request()
    };
    let report = scene.checked(request, KnownSources::default()).report;
    assert_eq!((report.would_import, report.planned_bytes), (3, 60));
    assert_eq!(report.flag, CullFlag::Pick);
    let folders = report.folder_albums.unwrap().folders;
    let folders: Vec<_> = folders
        .iter()
        .map(|line| (line.album.as_str(), line.files, line.new))
        .collect();
    assert_eq!(folders, [("Trip", 2, true), ("Imports", 1, false)]);
    let (answer, held) = channel();
    let look = move |ws: &mut Workspace| answer.send((ws.asset_ids().len(), ws.albums().len()));
    scene.session.run(move |ws| look(ws).unwrap()).unwrap();
    assert_eq!(held.recv().unwrap(), (0, 1));
}

/// Every type and every folder that a check lists can be left out by the pattern it gives.
#[test]
fn what_a_check_lists_can_be_left_out() {
    let scene = Scene::new();
    let all = scene.checked(scene.request(), KnownSources::default());
    let trip = scene.new_files().join("Trip").display().to_string();
    assert!(all.report.by_folder.iter().any(|tally| tally.name == trip));
    let movies = all.report.by_extension.iter().find(|t| t.name == "mov");
    for (pattern, left) in [
        (pattern_of_type(&movies.unwrap().name), 2),
        (pattern_of_folder(&trip), 1),
    ] {
        let mut request = scene.request();
        request.leave_out(pattern.unwrap()).unwrap();
        let known = all.known.clone();
        assert_eq!(scene.checked(request, known).report.would_import, left);
    }
}

/// Other bytes under the size and the time of a file show whether it was read again.
#[test]
fn a_check_that_skips_imported_files_does_not_read_twice_what_the_last_one_read() {
    let mut scene = Scene::new();
    let mut loose_only = scene.request();
    loose_only.leave_out("Trip".to_owned()).unwrap();
    scene
        .session
        .import(loose_only.to_import().unwrap())
        .unwrap();
    while !matches!(
        scene.events.blocking_recv().unwrap(),
        Event::ImportFinished { .. }
    ) {}
    let request = Request {
        skip_unchanged: true,
        ..scene.request()
    };
    let swap = |name: &str, bytes: &[u8]| {
        let path = scene.new_files().join(name);
        let before = std::fs::metadata(&path).unwrap();
        assert_eq!(before.len(), bytes.len() as u64);
        std::fs::write(&path, bytes).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(before.modified().unwrap()).unwrap();
    };
    let counts = |checked: &Checked| (checked.report.would_import, checked.report.duplicates);

    // The import's record knows this one.
    swap("loose.jpg", b"other byte");
    let first = scene.checked(request.clone(), KnownSources::default());
    assert_eq!(counts(&first), (2, 1));
    // The first check knows these, which would be one photo twice if they were read.
    std::fs::write(scene.new_files().join("Trip/b.jpg"), [7; 20]).unwrap();
    let second = scene.checked(request.clone(), first.known);
    assert_eq!(counts(&second), (3, 1));
    swap("Trip/a.jpg", &[7; 20]);
    let third = scene.checked(request.clone(), second.known);
    assert_eq!(counts(&third), (3, 1));
    let afresh = scene.checked(request, KnownSources::default());
    assert_eq!(counts(&afresh), (2, 2), "it is read when nothing knows it");
}

/// Thousands of folders do not become thousands of widgets: past the first, none is made.
#[test]
fn only_the_rows_that_are_shown_are_drawn() {
    let mut made = Vec::new();
    let (drawn, more) = draw_first(2, 0..5, |item| {
        made.push(item);
        item * 10
    });
    assert_eq!((drawn, more), (vec![0, 10], 3));
    assert_eq!(made, [0, 1], "the rest is counted, not drawn");
    assert_eq!(draw_first(2, 0..2, |item| item), (vec![0, 1], 0));
    assert_eq!(draw_first(2, 0..0, |item| item), (vec![], 0));
}

/// What a folder counts is what leaving it out takes away, its subfolders included.
#[test]
fn a_folder_counts_the_files_that_leaving_it_out_takes_away() {
    let scene = Scene::new();
    let deep = scene.new_files().join("Trip/Day 1/Morning");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("b.jpg"), [7; 40]).unwrap();
    std::fs::create_dir(scene.new_files().join("Trip 2")).unwrap();
    std::fs::write(scene.new_files().join("Trip 2/c.jpg"), [8; 5]).unwrap();
    let all = scene.checked(scene.request(), KnownSources::default());
    let whole = whole_folders(&all.report);
    let counted: Vec<_> = whole
        .iter()
        .map(|tally| {
            let path = Path::new(&tally.name);
            let name = path.strip_prefix(scene.new_files()).unwrap();
            (name.to_str().unwrap(), tally.files, tally.bytes)
        })
        .collect();
    let expected = [
        ("", 5, 105),
        ("Trip", 3, 90),
        ("Trip/Day 1/Morning", 1, 40),
        ("Trip 2", 1, 5),
    ];
    assert_eq!(counted, expected);
    for tally in whole {
        let mut request = scene.request();
        let pattern = pattern_of_folder(&tally.name).unwrap();
        request.leave_out(pattern).unwrap();
        let left = scene.checked(request, all.known.clone()).report;
        assert_eq!(left.would_import, 5 - tally.files, "{}", tally.name);
    }
}

#[test]
fn a_pattern_of_a_name_means_that_name_alone() {
    let folder = TempDir::new().unwrap();
    let odd = "100% [raw]{a,b} *?\\";
    let path = folder.path().join(odd);
    for name in [odd, "other"] {
        std::fs::create_dir(folder.path().join(name)).unwrap();
        std::fs::write(folder.path().join(name).join("a.jpg"), name).unwrap();
    }
    let mut request = Request {
        sources: vec![folder.path().to_owned()],
        ..Request::default()
    };
    let pattern = pattern_of_folder(&path.display().to_string()).unwrap();
    request.leave_out(pattern.clone()).unwrap();
    request.leave_out(pattern).unwrap();
    assert_eq!(request.left_out.len(), 1);
    let import = request.to_import().unwrap();
    let (scan, _) =
        scan_paths_with_records(&import.sources, &import.exclusions, import.foreign).unwrap();
    let left: Vec<_> = scan.candidates.iter().collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(format!("{left:?}").contains("other"));

    assert_eq!(pattern_of_type(""), None);
    assert_eq!(pattern_of_folder("/a/\u{FFFD}"), None);
    assert!(request.leave_out("a[".to_owned()).is_err());
    assert_eq!(request.left_out.len(), 1);
}

#[test]
fn an_export_is_left_out_by_its_folder_or_taken_off_the_sources() {
    let export = |path: &str| FoundExport {
        path: path.into(),
        records: 1,
        is_archive: Path::new(path).extension().is_some(),
    };
    let mut request = Request {
        sources: vec!["/mnt/a".into(), "/mnt/b".into()],
        ..Request::default()
    };
    request.leave_out_export(&ExportFound {
        exports: vec![
            export("/mnt/a/Takeout [1]"),
            export("/mnt/a/part.zip"),
            export("/mnt/b"),
        ],
        loose: vec!["/mnt/a/x.jpg.json".into()],
    });
    assert_eq!(request.sources, [Path::new("/mnt/a")]);
    assert_eq!(
        request.left_out,
        ["/mnt/a/Takeout [[]1[]]/", "/mnt/a/part.zip"]
    );
}

#[test]
fn a_check_can_be_stopped_and_outlives_no_library() {
    let scene = Scene::new();
    let stop = CancellationToken::new();
    stop.cancel();
    let heard = scene.check(scene.request(), KnownSources::default(), &stop);
    assert!(heard.end().unwrap().is_none());

    // It holds no library open: this returns, and what was asked is told nobody or in full.
    let heard = scene.check(
        scene.request(),
        KnownSources::default(),
        &CancellationToken::new(),
    );
    let Scene {
        session, scratch, ..
    } = scene;
    drop(session);
    while heard.0.recv().is_ok() {}
    let path = scratch.path().join("Library");
    library::enter(&path, Step::Unlock, "correct horse").unwrap();
}

#[test]
fn a_check_of_a_folder_that_is_gone_says_which() {
    let scene = Scene::new();
    let mut request = scene.request();
    let gone = scene.scratch.path().join("unplugged");
    request.sources.push(gone.clone());
    let heard = scene.check(request, KnownSources::default(), &CancellationToken::new());
    let Err(failure) = heard.end() else {
        panic!("a check of nothing");
    };
    assert!(matches!(failure, ImportFailure::SourceGone(SourceGone(path, None)) if path == gone));
}

// ── How far an import is ─────────────────────────────────────────────────────

/// A time to count from. Which one it is makes no difference.
fn some_time() -> Instant {
    Instant::now()
}

fn started(files: u64, bytes: u64) -> ImportProgressEvent {
    ImportProgressEvent::ImportStarted {
        total_candidates: files,
        total_files: files,
        total_bytes: bytes,
    }
}

fn done(bytes: u64, outcome: ImportOutcome) -> ImportProgressEvent {
    ImportProgressEvent::CandidateCompleted {
        index: 0,
        bytes,
        outcomes: vec![(Path::new("a").to_owned(), outcome)],
    }
}

#[test]
fn the_time_left_goes_by_the_bytes_of_the_last_minute() {
    let start = some_time();
    let at = |seconds| start + Duration::from_secs(seconds);
    let mut progress = Progress::default();
    assert_eq!((progress.share(), progress.left(start)), (0.0, None));
    progress.hear(&started(200, 20_000), start);
    for second in 1..=4 {
        progress.hear(&done(100, ImportOutcome::Excluded), at(second));
    }
    assert_eq!(progress.rate(at(4)), None, "too early to tell");
    progress.hear(&done(100, ImportOutcome::Excluded), at(5));
    assert_eq!(progress.rate(at(5)), Some(100));
    assert_eq!(progress.left(at(5)), Some(Duration::from_secs(195)));
    assert_eq!((progress.files, progress.share()), (5, 0.025));

    // A disk that got slower is seen within the minute, and one that hangs too.
    for second in 6..=100 {
        progress.hear(&done(10, ImportOutcome::Excluded), at(second));
    }
    assert_eq!(progress.rate(at(100)), Some(10));
    assert!(progress.rate(at(400)).unwrap() < 10);
}

#[test]
fn what_failed_is_counted_apart_from_what_was_imported() {
    let now = some_time();
    let mut progress = Progress::default();
    progress.hear(&started(3, 3), now);
    let imported = ImportOutcome::Imported {
        asset_id: Uuid::nil(),
        derivatives: capsule_library::lifecycle::DerivativeStatus::DeferredNoCodec,
        deferred_formats: 0,
        preview_to_make: false,
        pictures_not_written: None,
        left_out: Vec::new(),
        capture_source: None,
        attributes: Vec::new(),
    };
    for outcome in [
        imported,
        ImportOutcome::ChangedSincePlan,
        ImportOutcome::DuplicateSkipped {
            existing_uuid: String::new(),
        },
    ] {
        progress.hear(&done(1, outcome), now);
    }
    assert_eq!(
        (progress.files, progress.imported, progress.failed),
        (3, 1, 1)
    );
    assert_eq!(progress.share(), 1.0);
}
