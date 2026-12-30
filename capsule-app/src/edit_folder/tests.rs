//! An edit folder over a real library, as an app uses it, without a display.

use std::cell::Cell;
use std::sync::mpsc;

use capsule_core::sidecar::CullFlag;

use super::*;
use crate::catalogue::{Catalogue, View};
use crate::pass::Verdict;
use crate::session::{Event, Import};
use crate::testing::Scratch;

/// A whole picture with `salt` in it, so that a collect takes it for finished.
fn picture(salt: &str) -> Vec<u8> {
    let length = u32::try_from(salt.len()).expect("a short text");
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend(length.to_be_bytes());
    bytes.extend(b"tEXt");
    bytes.extend(salt.as_bytes());
    bytes.extend(b"....\0\0\0\0IEND....");
    bytes
}

/// An app with a library of three photos open, and an edit folder.
struct App {
    session: Session,
    events: mpsc::Receiver<Event>,
    model: EditFolder,
    photos: Vec<Uuid>,
    scratch: Scratch,
}

impl App {
    fn new() -> Self {
        Self::with(|_, _| {})
    }

    /// `prepare` gets the library before the app has it.
    fn with(prepare: impl FnOnce(&Workspace, &[Uuid])) -> Self {
        let scratch = Scratch::new();
        let (ws, photos) = scratch.with_photos(3);
        prepare(&ws, &photos);
        let (heard, events) = mpsc::channel();
        let session = Session::start(ws, move |event| {
            let _ = heard.send(event);
        });
        let mut model = EditFolder::new(&scratch.library(), None);
        model.choose(scratch.path("edit"));
        Self {
            session: session.expect("a thread"),
            events,
            model,
            photos,
            scratch,
        }
    }

    /// Do `task` to its end.
    fn run(&mut self, task: Task) -> Report {
        self.model.begin(&self.session, task).expect("a start");
        self.end()
    }

    /// Hear the run out.
    fn end(&mut self) -> Report {
        while self.model.running().is_some() {
            if let Event::EditFolder(told) = self.events.recv().expect("the session goes on") {
                self.model.hear(told);
            }
        }
        let last = self.model.last().expect("a run");
        last.as_ref().expect("a report").clone()
    }

    fn put(&self, name: &str, bytes: &[u8]) {
        fs::write(self.scratch.path("edit").join(name), bytes).expect("a file");
    }

    fn ask<T: Send + 'static>(&self, ask: impl FnOnce(&mut Workspace) -> T + Send + 'static) -> T {
        let (answer, heard) = mpsc::channel();
        let task = move |ws: &mut Workspace| answer.send(ask(ws)).expect("somebody waits");
        self.session.run(task).expect("the session goes on");
        heard.recv().expect("an answer")
    }
}

/// Nobody else wants the library.
struct Nobody;

impl Interlude for Nobody {
    fn waiting(&mut self) -> bool {
        false
    }

    fn serve(&mut self, _: &mut Workspace) {}
}

impl Company for Nobody {
    fn pass_time(&mut self, _: &mut Workspace, _: Duration, _: &CancellationToken) {}
}

#[test]
fn photos_are_sent_checked_and_collected_and_lie_with_their_originals() {
    let mut app = App::new();
    let photos = app.photos[..2].to_vec();
    let sent = app.run(Task::Send(photos.clone()));
    // Each with an XMP beside it.
    assert_eq!(
        (sent.is_finished, sent.counts),
        (true, vec![(Tally::Sent, 4)])
    );
    let again = app.run(Task::Send(photos.clone()));
    assert_eq!(again.counts, [(Tally::AlreadyThere, 2)]);

    app.put("photo-0_DxO.png", &picture("edited"));
    app.put("holiday.png", &picture("of nothing"));
    let taken = Taken {
        path: "photo-0_DxO.png".to_owned(),
        kind: Kind::Picture,
        photo: "photo-0.jpg".to_owned(),
    };
    let left = Left {
        name: "holiday.png".to_owned(),
        why: Why::Unmatched(UnmatchedReason::NoPhoto),
    };
    let count = |ws: &mut Workspace| Catalogue::read(ws).entries().len();
    let before = app.ask(count);
    let check = app.run(Task::Check);
    assert_eq!((&check.taken, &check.left), (&vec![taken], &vec![left]));
    assert!(!check.has_new());
    assert_eq!(app.ask(count), before, "a check takes nothing");

    let collected = app.run(Task::Collect);
    assert!(collected.has_new() && collected.is_finished);
    assert_eq!((collected.taken, collected.left), (check.taken, check.left));
    let first = photos[0];
    let (stacked, listed) = app.ask(move |ws| {
        let catalogue = Catalogue::read(ws);
        let stack = catalogue
            .entry(first)
            .and_then(|entry| entry.stack.as_ref())
            .map(|place| place.stack_id);
        let stack = stack.and_then(|id| catalogue.stack(id));
        let members = stack.map(|stack| stack.members.len());
        let page = catalogue.page(View::Timeline, 0, usize::MAX);
        (members, page.entries.len())
    });
    assert_eq!((stacked, listed), (Some(2), 3), "one photo more in a stack");

    let folder = app.scratch.path("edit");
    let out = app.ask(move |ws| ws.out_for_editing(&folder));
    assert_eq!(out.expect("a record"), [photos[1]]);
    let repeated = app.run(Task::Collect);
    assert!(!repeated.has_new());
    assert_eq!(repeated.left.len(), 1);
}

/// The record is written last, so the pictures are in the library when that fails.
#[test]
fn a_collect_that_fails_at_its_record_may_have_brought_something() {
    let mut app = App::new();
    app.run(Task::Send(app.photos[..2].to_vec()));
    app.put("photo-0_DxO.png", &picture("edited"));
    // Its temporary file cannot be made where a folder with something in it has the name.
    let in_the_way = app.scratch.path("edit").join(".capsule-edit.json.tmp");
    fs::create_dir_all(in_the_way.join("full")).expect("a folder");
    let count = |ws: &mut Workspace| ws.asset_ids().len();
    let before = app.ask(count);
    let fail = |app: &mut App, task: Task| {
        app.model.begin(&app.session, task).expect("a start");
        while app.model.running().is_some() {
            if let Event::EditFolder(told) = app.events.recv().expect("the session goes on") {
                app.model.hear(told);
            }
        }
        assert!(
            matches!(app.model.last(), Some(Err(_))),
            "{:?}",
            app.model.last()
        );
        app.model.may_have_new()
    };
    assert!(fail(&mut app, Task::Collect));
    assert_eq!(app.ask(count), before + 1);
    let all = app.photos.clone();
    assert!(!fail(&mut app, Task::Send(all)), "a send brings nothing");

    // The next says whether it did.
    fs::remove_dir_all(in_the_way).expect("a folder");
    app.run(Task::Collect);
    assert!(!app.model.may_have_new());
    fs::remove_file(app.scratch.path("edit").join("capsule-edit.json")).expect("a record");
    assert!(!fail(&mut app, Task::Collect), "it was refused");
}

#[test]
fn a_photo_that_cannot_be_copied_is_named_and_the_rest_is_sent() {
    let mut app = App::with(|ws, photos| {
        let original = ws.original_path(&photos[1]).expect("a photo");
        fs::remove_file(original).expect("an original");
    });
    let report = app.run(Task::Send(app.photos.clone()));
    assert!(report.is_finished);
    assert_eq!(report.counts, [(Tally::Sent, 4), (Tally::Left, 1)]);
    let [left] = &report.left[..] else {
        panic!("{:?}", report.left);
    };
    assert_eq!(left.name, "photo-1.jpg");
    assert!(matches!(left.why, Why::Failed(_)));
}

#[test]
fn a_photo_in_the_trash_is_not_sent() {
    let mut app = App::new();
    let photo = app.photos[0];
    app.ask(move |ws| ws.soft_delete(&photo, 30))
        .expect("the trash");
    let report = app.run(Task::Send(vec![photo]));
    let left = Left {
        name: "photo-0.jpg".to_owned(),
        why: Why::Refused(RefusalReason::Trashed),
    };
    assert_eq!(
        (report.counts, report.left),
        (vec![(Tally::Left, 1)], vec![left])
    );
}

#[test]
fn a_flag_is_saved_while_a_collect_watches_and_it_can_be_stopped() {
    let mut app = App::new();
    app.run(Task::Send(app.photos.clone()));
    app.put("photo-0_DxO.png", &picture("edited"));
    let run = Run {
        folder: app.scratch.path("edit"),
        task: Task::Collect,
        // Longer than any test runs: only the stop ends it.
        settle: Duration::from_hours(24),
    };
    let stop = app.session.edit_folder(run).expect("a start");
    app.model.running = Some(Running {
        which: Which::Collect,
        stop,
        far: Far::default(),
    });
    let refused = app.session.import(Import::default());
    assert!(matches!(refused, Err(ImportRefused::Running)));

    app.session
        .flag(
            Verdict {
                serial: 1,
                give: CullFlag::Pick.into(),
                stacks: vec![],
                targets: vec![app.photos[0]],
            },
            true,
        )
        .expect("the session goes on");
    let saved = app
        .events
        .iter()
        .find(|event| matches!(event, Event::Saved { .. }));
    assert!(matches!(saved, Some(Event::Saved { stored, .. }) if stored.len() == 1));
    assert!(app.model.running().is_some() && !app.model.is_stopping());

    app.model.stop();
    assert!(app.model.is_stopping());
    let report = app.end();
    assert_eq!((report.is_finished, report.has_new()), (false, false));
    let collected = app.run(Task::Collect);
    assert_eq!(collected.taken.len(), 1, "the next goes on");
}

#[test]
fn a_send_that_is_stopped_keeps_what_is_there_and_the_next_goes_on() {
    let scratch = Scratch::new();
    let (mut ws, photos) = scratch.with_photos(3);
    let run = Run {
        folder: scratch.path("edit"),
        task: Task::Send(photos),
        settle: Duration::ZERO,
    };
    let stop = CancellationToken::new();
    let seen = Cell::new(Far::default());
    let tell = |far: Far| {
        seen.set(far);
        if far.files == 2 {
            stop.cancel();
        }
    };
    let report = execute(&mut ws, &run, &stop, &mut Nobody, &tell).expect("a report");
    assert_eq!(
        (report.is_finished, report.counts),
        (false, vec![(Tally::Sent, 2)])
    );
    let far = seen.get();
    assert_eq!((far.files, far.total_files), (2, 6));
    assert!(far.bytes < far.total_bytes);

    let go = CancellationToken::new();
    let rest = execute(&mut ws, &run, &go, &mut Nobody, &|_| {}).expect("a report");
    assert!(rest.is_finished);
    assert!(rest.counts.contains(&(Tally::Sent, 4)), "{:?}", rest.counts);
}

#[test]
fn a_run_needs_a_folder_and_photos_and_a_session() {
    let mut app = App::new();
    let none = app.model.begin(&app.session, Task::Send(vec![]));
    assert_eq!(none, Err(Refused::NoPhoto));
    let mut model = EditFolder::new(&app.scratch.library(), None);
    assert_eq!(
        model.begin(&app.session, Task::Check),
        Err(Refused::NoFolder)
    );

    // Never sent to, so there is no record.
    app.model
        .begin(&app.session, Task::Collect)
        .expect("a start");
    while app.model.running().is_some() {
        if let Event::EditFolder(told) = app.events.recv().expect("the session goes on") {
            app.model.hear(told);
        }
    }
    assert!(matches!(
        app.model.last(),
        Some(Err(EditError::NoRecord(_)))
    ));

    app.model.begin(&app.session, Task::Check).expect("a start");
    app.model.lose_session();
    assert!(app.model.running().is_none());
    assert!(matches!(app.model.last(), Some(Err(_))));
}

#[test]
fn the_folder_is_remembered_for_each_library_and_outside_of_it() {
    let scratch = Scratch::new();
    for library in ["one", "two"] {
        fs::create_dir_all(scratch.path(library)).expect("a folder");
    }
    let memory = Memory::new(scratch.path("config/edit-folders.json"));
    let open = |library: &str| EditFolder::new(&scratch.path(library), Some(memory.clone()));
    let mut one = open("one");
    assert_eq!(one.folder(), None);
    one.choose(scratch.path("edits"));
    open("two").choose(scratch.path("others"));
    assert_eq!(open("one").folder(), Some(&*scratch.path("edits")));
    assert_eq!(open("two").folder(), Some(&*scratch.path("others")));
    let mut in_library = fs::read_dir(scratch.path("one")).expect("a folder");
    assert!(in_library.next().is_none());

    // A note that was damaged is asked for again.
    fs::write(scratch.path("config/edit-folders.json"), "{").expect("a file");
    assert_eq!(open("one").folder(), None);
}
