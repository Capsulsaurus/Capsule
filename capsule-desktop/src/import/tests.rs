//! What is asked for as patterns, the dry run beside an open library, and how far it is.

use std::path::Path;
use std::sync::mpsc::{Receiver, channel};

use capsule_app::session::Event;
use capsule_core::media::whole::Damage;
use capsule_library::import::{
    FoundExport, ImportExecutionSummary, ImportOutcome, SourceGone, pattern_of_folder,
    scan_paths_with_records,
};
use capsule_library::progress::Phase;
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

    /// The library closed, every file of the photo `asset` removed, and the library open again. Its
    /// index still has the photo.
    fn without_files_of(self, asset: &Uuid) -> Self {
        let Self {
            scratch, session, ..
        } = self;
        drop(session);
        let path = scratch.path().join("Library");
        let name = asset.simple().to_string();
        let mut folders = vec![path.join("media")];
        let mut removed = 0;
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    folders.push(entry.path());
                } else if entry.file_name().to_string_lossy().starts_with(&name) {
                    std::fs::remove_file(entry.path()).unwrap();
                    removed += 1;
                }
            }
        }
        assert!(removed > 1, "the original and its records");
        let opened = library::enter(&path, Step::Unlock, "correct horse").unwrap();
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
        let tell = move |end| tell.send(end).unwrap();
        let watch = Watch::default();
        let progress = watch.progress.clone();
        check(&self.session, request, known, stop.clone(), progress, tell).unwrap();
        Heard { told, watch }
    }

    /// Import what `request` asks for, and wait for it.
    fn import(&mut self, request: &Request) -> ImportExecutionSummary {
        self.session.import(request.to_import().unwrap()).unwrap();
        loop {
            if let Event::ImportFinished { outcome, .. } = self.events.blocking_recv().unwrap() {
                return outcome.unwrap();
            }
        }
    }

    /// What a check of `request` finds, waited for.
    fn checked(&self, request: Request, known: KnownSources) -> Checked {
        let heard = self.check(request, known, &CancellationToken::new());
        *heard.end().unwrap().expect("nobody stopped it")
    }
}

struct Heard {
    told: Receiver<End>,
    watch: Watch,
}

impl Heard {
    fn end(&self) -> End {
        self.told.recv().unwrap()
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

/// Issue #2130: it was called a duplicate, and its copy too, and then it came in.
#[test]
fn a_photo_that_is_lost_entirely_is_foretold_as_an_import_once() {
    let mut scene = Scene::new();
    let request = Request {
        folders_as_albums: true,
        ..scene.request()
    };
    let mut ordinary = scene.check(
        request.clone(),
        KnownSources::default(),
        &CancellationToken::new(),
    );
    ordinary.end().unwrap().expect("nobody stopped it");
    let ordinary = ordinary.watch.look(some_time()).unwrap().now;

    let lost = scene.new_files().join("loose.jpg");
    let summary = scene.import(&request);
    let mut outcomes = summary.outcomes.iter();
    let (_, outcome) = outcomes.find(|(path, _)| path == &lost).unwrap();
    let ImportOutcome::Imported { asset_id, .. } = *outcome else {
        panic!("{outcome:?}");
    };
    scene = scene.without_files_of(&asset_id);
    std::fs::copy(&lost, scene.new_files().join("loose copy.jpg")).unwrap();

    let mut heard = scene.check(
        request.clone(),
        KnownSources::default(),
        &CancellationToken::new(),
    );
    let report = heard.end().unwrap().expect("nobody stopped it").report;
    let size = std::fs::metadata(&lost).unwrap().len();
    assert_eq!((report.would_import, report.planned_bytes), (1, size));
    let status = |status| {
        let files = report.outcomes.iter();
        files.filter(|file| file.status == status).count()
    };
    assert_eq!(status(DryRunStatus::WouldImport), 1, "{report:?}");
    let duplicate = DryRunStatus::Not(FileImportStatus::Duplicate);
    assert_eq!(status(duplicate), 3, "two held, one copy: {report:?}");
    assert_eq!(report.outcomes.len(), 4);
    let folders = &report.folder_albums.as_ref().unwrap().folders;
    let loose = folders.iter().find(|line| line.folder.is_none()).unwrap();
    assert_eq!(loose.files, 1, "{folders:?}");

    let far = heard.watch.look(some_time()).unwrap().now;
    assert_eq!((far.phase, far.done.files), (Phase::Dating, 1));
    assert_eq!(far.turn, ordinary.turn, "the sources are read once");

    assert_eq!(scene.import(&request).imported_count(), 1);
}

/// A video of `length` bytes, or one that was cut off there. Each `kind` is another one.
fn video(kind: usize, length: usize) -> Vec<u8> {
    // The box of its data says how long it is: 40,000 bytes and its own head.
    let mut whole = b"\0\0\0\x10ftypisom\0\0\0\0\0\0\x9C\x48mdat".to_vec();
    whole.extend((0..40_000).map(|at| ((at * at + kind) % 251) as u8));
    whole.extend(b"\0\0\0\x08moov");
    whole.truncate(length);
    whole
}

#[test]
fn damaged_files_are_listed_with_their_whole_copies_and_come_in_when_it_is_asked() {
    let mut scene = Scene::new();
    let first = scene.scratch.path().join("first");
    std::fs::create_dir(&first).unwrap();
    std::fs::write(first.join("held.mp4"), video(1, usize::MAX)).unwrap();
    let of_first = Request {
        sources: vec![first],
        ..Request::default()
    };
    assert_eq!(scene.import(&of_first).imported_count(), 1);

    let new = scene.new_files();
    for (name, bytes) in [
        ("held.mp4", video(1, 30_000)),
        ("whole.mp4", video(2, usize::MAX)),
        ("part.mp4", video(2, 30_000)),
        ("alone.mp4", video(3, 30_000)),
        ("page.jpg", b"<html>not found</html>".to_vec()),
    ] {
        std::fs::write(new.join(name), bytes).unwrap();
    }
    let path = |name: &str| new.join(name).display().to_string();
    let listed = |doubts: &[Doubt]| {
        let listed = doubts.iter().map(|d| (d.path.clone(), d.whole.clone()));
        listed.collect::<Vec<_>>()
    };
    let copied = [
        (path("held.mp4"), Some(Whole::InLibrary)),
        (path("part.mp4"), Some(Whole::At(path("whole.mp4")))),
    ];

    let mut heard = scene.check(
        scene.request(),
        KnownSources::default(),
        &CancellationToken::new(),
    );
    let report = heard.end().unwrap().expect("nobody stopped it").report;
    let far = heard.watch.look(some_time()).unwrap().now;
    assert_eq!((far.phase, far.done.files), (Phase::Originals, 3));
    let found = Doubtful::of_check(&report);
    assert_eq!(listed(&found.alone), [(path("alone.mp4"), None)]);
    assert_eq!(listed(&found.copied), copied);
    assert_eq!(listed(&found.perhaps), [(path("page.jpg"), None)]);
    let all = [&found.alone, &found.copied, &found.perhaps];
    assert!(all.into_iter().flatten().all(|doubt| !doubt.why.is_empty()));
    assert_eq!((report.would_import, report.damaged), (5, 3));

    let taken = Request {
        include_damaged: true,
        ..scene.request()
    };
    let report = scene.checked(taken.clone(), KnownSources::default()).report;
    assert_eq!((report.would_import, report.damaged_included), (8, 3));
    let still = Doubtful::of_check(&report);
    assert_eq!((still.alone.len(), still.copied.len()), (1, 2));

    let summary = scene.import(&scene.request());
    let left = Doubtful::of_import(&summary.damaged);
    assert_eq!(listed(&left.alone), [(path("alone.mp4"), None)]);
    let whole: Vec<_> = left.copied.iter().map(|doubt| &doubt.whole).collect();
    // It is in the library by now.
    assert_eq!(whole, [&Some(Whole::InLibrary), &Some(Whole::InLibrary)]);
    assert_eq!((summary.imported_count(), summary.damaged_count()), (5, 3));
    let summary = scene.import(&taken);
    assert_eq!((summary.imported_count(), summary.damaged_count()), (3, 0));
}

/// The list of what is only in the trash has it, so those of damaged files do not.
#[test]
fn a_damaged_file_whose_photo_is_in_the_trash_is_in_one_list_only() {
    let mut scene = Scene::new();
    let cut = scene.new_files().join("cut.mp4");
    std::fs::write(&cut, video(1, 30_000)).unwrap();
    let taken = Request {
        include_damaged: true,
        ..scene.request()
    };
    let summary = scene.import(&taken);
    let mut outcomes = summary.outcomes.iter();
    let (_, outcome) = outcomes.find(|(path, _)| path == &cut).unwrap();
    let ImportOutcome::Imported { asset_id, .. } = *outcome else {
        panic!("{outcome:?}");
    };
    let trash = move |ws: &mut Workspace| ws.soft_delete(&asset_id, None).unwrap();
    scene.session.run(trash).unwrap();

    for request in [scene.request(), taken] {
        let report = scene
            .checked(request.clone(), KnownSources::default())
            .report;
        let mut files = report.outcomes.iter();
        let file = files.find(|file| Path::new(&file.path) == cut).unwrap();
        let in_trash = DryRunStatus::Not(FileImportStatus::DuplicateInTrash);
        assert_eq!(file.status, in_trash);
        assert!(!needs_attention(file.status));
        assert_eq!(Doubtful::of_check(&report), Doubtful::default());

        let summary = scene.import(&request);
        assert_eq!(summary.in_trash_count(), 1);
        assert_eq!(Doubtful::of_import(&summary.damaged), Doubtful::default());
    }
}

/// Files are compared for it, so a stop is heard between two, and a closed library ends it.
#[test]
fn whole_copies_are_not_looked_for_after_a_stop_or_in_a_closed_library() {
    let scene = Scene::new();
    let part = scene.new_files().join("part.mp4");
    std::fs::write(&part, video(1, 30_000)).unwrap();
    // Named by its record alone, which is not enough to rely on.
    let suspect = Suspect {
        judgement: Judgement::Damaged(Damage::Unfinished),
        copy_of: Some(CopyOf::Asset(Uuid::nil().to_string())),
    };
    let library = Arc::downgrade(&scene.session);
    let look = |library: &Weak<Session>, stop: &CancellationToken| {
        let mut watch = Watch::default();
        let mut suspects = BTreeMap::from([(part.clone(), suspect.clone())]);
        name_whole_copies(library, &mut suspects, stop, &watch.progress);
        assert_eq!(suspects[&part].copy_of, None);
        watch.look(some_time()).unwrap().now.done.files
    };
    let (go_on, stop) = (CancellationToken::new(), CancellationToken::new());
    stop.cancel();
    assert_eq!(look(&library, &go_on), 1);
    assert_eq!(look(&library, &stop), 0);
    drop(scene.session);
    assert_eq!(look(&library, &go_on), 0);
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
    let mut heard = scene.check(scene.request(), KnownSources::default(), &stop);
    assert!(heard.end().unwrap().is_none());
    let far = heard.watch.look(some_time()).unwrap();
    assert_eq!(far.now.done.bytes, 0, "no file was read: {far:?}");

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
    while heard.told.recv().is_ok() {}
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

// ── How far it is ────────────────────────────────────────────────────────────

/// A time to count from. Which one it is makes no difference.
fn some_time() -> Instant {
    Instant::now()
}

#[test]
fn a_check_tells_how_far_it_is_from_the_listing_to_the_dates() {
    let scene = Scene::new();
    let mut heard = scene.check(
        scene.request(),
        KnownSources::default(),
        &CancellationToken::new(),
    );
    assert!(heard.end().unwrap().is_some());
    let last = heard.watch.look(some_time()).unwrap();
    assert_eq!(last.now.phase, Phase::Dating, "the last thing it does");
    assert!(last.now.turn >= 2, "after the listing and the reading");
    assert_eq!(last.share(), Some(1.0), "{last:?}");
}

#[test]
fn the_share_goes_by_bytes_and_by_files_where_they_have_no_size() {
    let mut watch = Watch::default();
    let now = some_time();
    assert_eq!(watch.look(now), None, "it has not begun");

    let progress = watch.progress.clone();
    progress.begin(Phase::Listing, None);
    progress.done(3, 0);
    assert_eq!(watch.look(now).unwrap().share(), None);

    let total = Amount {
        files: 4,
        bytes: 200,
    };
    progress.begin(Phase::Checking, Some(total));
    progress.done(3, 50);
    assert_eq!(watch.look(now).unwrap().share(), Some(0.25));
    progress.begin(Phase::Dating, Some(Amount::of_files(4)));
    progress.done(3, 50);
    assert_eq!(watch.look(now).unwrap().share(), Some(0.75));
}

#[test]
fn a_check_lists_the_files_that_an_import_would_leave_with_their_reasons() {
    for listed in [
        FileImportStatus::Failed,
        FileImportStatus::OriginalLost,
        FileImportStatus::Empty,
        FileImportStatus::BesideEmpty,
        FileImportStatus::OtherEmpty,
        FileImportStatus::BesideDamaged,
    ] {
        assert!(needs_attention(DryRunStatus::Not(listed)), "{listed:?}");
    }
    assert!(!needs_attention(DryRunStatus::WouldImport));
    for counted in [
        FileImportStatus::Duplicate,
        FileImportStatus::OriginalPutBack,
        FileImportStatus::Excluded,
        // It has a list of its own.
        FileImportStatus::Damaged,
    ] {
        assert!(!needs_attention(DryRunStatus::Not(counted)), "{counted:?}");
    }
}
