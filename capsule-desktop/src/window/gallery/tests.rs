//! What the user sees when the library does not do what was asked. `tests/smoke.rs` has the rest, from
//! outside; here the session is held back, and what it would tell is said in its place.

use std::path::Path;
use std::sync::mpsc::Sender;

use capsule_app::cull::Refused;
use capsule_app::pass::{Grade, StepFlag, Stored};
use capsule_app::session::WriteError;
use capsule_core::sidecar::CullFlag;
use capsule_library::lifecycle::Workspace;
use tempfile::TempDir;

use super::*;
use crate::library::{self, Step as Asked};
use crate::window::WELCOME;

const PASSPHRASE: &str = "correct horse";

/// A window with a library of two photos.
struct App {
    window: Window,
    gallery: Rc<Gallery>,
    _scratch: TempDir,
}

impl App {
    fn open() -> Self {
        adw::init().unwrap();
        let scratch = TempDir::new().unwrap();
        let path = scratch.path().join("Library");
        let made = library::enter(&path, Asked::Create, PASSPHRASE).unwrap();
        let files = ["one.heic", "two.heic"].map(|name| scratch.path().join(name));
        let (tell, done) = channel();
        let import = made.session.run(move |ws| {
            let album = ws.default_album_id();
            for file in &files {
                std::fs::write(file, file.to_string_lossy().as_bytes()).unwrap();
                ws.import_asset(album, file).unwrap();
            }
            tell.send(()).unwrap();
        });
        import.unwrap();
        done.recv().unwrap();
        drop(made);

        let window = Window::new(Strings::for_languages(["en"]));
        window.link_with(None);
        window.present();
        let opened = library::enter(&path, Asked::Unlock, PASSPHRASE).unwrap();
        window.show_library(opened).unwrap();
        let gallery = window.imp().gallery.borrow().clone().unwrap();
        let app = Self {
            window,
            gallery,
            _scratch: scratch,
        };
        app.wait_until(|| app.gallery.tiles.borrow().len() == 2);
        app
    }

    /// The test runner ends one that waits for too long.
    fn wait_until(&self, is_so: impl Fn() -> bool) {
        while !is_so() {
            glib::MainContext::default().iteration(true);
        }
    }

    /// Have the session do nothing until the answer is sent to or dropped, and then `work`.
    fn hold(&self, work: impl FnOnce(&mut Workspace) + Send + 'static) -> Sender<()> {
        let (go_on, held) = channel();
        let session = self.window.imp().session.borrow();
        let task = session.as_ref().unwrap().run(move |ws| {
            let _ = held.recv();
            work(ws);
        });
        task.unwrap();
        go_on
    }

    fn photo(&self, at: usize) -> Uuid {
        self.gallery.browser.borrow().photo(at).unwrap().id
    }

    /// What the cell of `photo` says that it was given. Why it has no picture may follow.
    fn told_on(&self, photo: Uuid) -> String {
        let tiles = self.gallery.tiles.borrow();
        let (_, item) = &tiles[&photo];
        let told = item.accessible_description();
        told.split(". ").next().unwrap_or_default().to_owned()
    }

    fn graded(&self, flag: CullFlag) -> String {
        self.gallery.strings.graded(StepFlag::Photo(flag), 0)
    }

    /// What the bar says of the decisions.
    fn saved(&self) -> String {
        self.gallery.shown(1).saved
    }

    fn say(&self, key: &str) -> String {
        self.gallery.strings.get(key)
    }

    /// Whether the string at `key` is over the pages. It stays there until it is read.
    fn is_told(&self, key: &str) -> bool {
        fn has(widget: &gtk4::Widget, text: &str) -> bool {
            let label = widget.downcast_ref::<gtk4::Label>();
            if label.is_some_and(|label| label.text() == text) {
                return true;
            }
            let children = std::iter::successors(widget.first_child(), WidgetExt::next_sibling);
            let mut children = children.filter(|child| !child.is::<adw::NavigationView>());
            children.any(|child| has(&child, text))
        }
        has(self.window.imp().toasts.upcast_ref(), &self.say(key))
    }
}

fn stored(asset_id: Uuid, now: CullFlag) -> Stored {
    let now = Grade {
        flag: now,
        stars: 0,
    };
    Stored {
        asset_id,
        before: Grade::default(),
        now,
    }
}

fn refused(asset_id: Uuid) -> Vec<Refused> {
    let reason = "it is not this device's".to_owned();
    vec![Refused { asset_id, reason }]
}

fn stopped() -> WriteError {
    WriteError::OverCap { changes: 1 }
}

#[gtk4::test]
fn a_flag_that_failed_is_taken_back_and_not_called_saved() {
    let app = App::open();
    let _held = app.hold(|_| {});
    let (one, two) = (app.photo(0), app.photo(1));
    app.gallery.cull(Verb::Pick);
    app.gallery.cull(Verb::Reject);
    assert_eq!(app.told_on(one), app.graded(CullFlag::Pick));
    assert_eq!(app.saved(), app.say("common.saving"));

    app.gallery.hear(Event::NotSaved {
        serial: 1,
        stored: Vec::new(),
        error: stopped(),
    });
    assert_eq!(app.told_on(one), app.graded(CullFlag::Neutral));
    assert_eq!(app.told_on(two), app.graded(CullFlag::Reject));
    assert!(app.is_told(NOT_SAVED));
    assert_eq!(app.saved(), app.say("common.saving"));

    // The one after it is saved, and the failure is not forgotten over that.
    app.gallery.hear(Event::Saved {
        serial: 2,
        stored: vec![stored(two, CullFlag::Reject)],
        refused: Vec::new(),
    });
    assert_eq!(app.saved(), app.say(NOT_SAVED));

    // The next decision is one that the user gives knowing of it.
    app.gallery.cull(Verb::Neutral);
    assert_eq!(app.saved(), app.say("common.saving"));
    app.gallery.hear(Event::Saved {
        serial: 3,
        stored: vec![stored(two, CullFlag::Neutral)],
        refused: Vec::new(),
    });
    assert_eq!(app.saved(), app.say("app.culling.saved"));
}

#[gtk4::test]
fn a_flag_that_was_refused_is_taken_back_and_not_called_saved() {
    let app = App::open();
    let _held = app.hold(|_| {});
    let one = app.photo(0);
    app.gallery.cull(Verb::Pick);
    app.gallery.hear(Event::Saved {
        serial: 1,
        stored: vec![stored(one, CullFlag::Neutral)],
        refused: refused(one),
    });
    assert_eq!(app.told_on(one), app.graded(CullFlag::Neutral));
    assert_eq!(app.saved(), app.say(NOT_SAVED));
    assert!(app.is_told(NOT_SAVED));
}

#[gtk4::test]
fn the_end_of_the_session_is_told_when_a_decision_is_lost_with_it() {
    let app = App::open();
    app.gallery.hear(Event::Ended);
    assert!(!app.is_told(NOT_SAVED), "nothing was asked of it");
    assert_eq!(app.saved(), "");

    let _held = app.hold(|_| {});
    let one = app.photo(0);
    app.gallery.cull(Verb::Pick);
    app.gallery.hear(Event::Ended);
    assert_eq!(app.told_on(one), app.graded(CullFlag::Neutral));
    assert_eq!(app.saved(), app.say(NOT_SAVED));
    assert!(app.is_told(NOT_SAVED));
}

#[gtk4::test]
fn a_flag_and_an_undo_after_the_session_ended_are_not_called_saved() {
    let app = App::open();
    let one = app.photo(0);
    app.gallery.cull(Verb::Pick);
    app.wait_until(|| app.saved() == app.say("app.culling.saved"));
    app.gallery.let_go();
    drop(app.window.imp().session.take());

    app.gallery.cull(Verb::Undo);
    assert_eq!(app.told_on(one), app.graded(CullFlag::Pick));
    assert_eq!(app.saved(), app.say(NOT_SAVED));
    assert!(app.is_told(NOT_SAVED));
    app.gallery.cull(Verb::Reject);
    assert_eq!(app.told_on(one), app.graded(CullFlag::Pick));
    assert_eq!(app.saved(), app.say(NOT_SAVED));
}

#[gtk4::test]
fn a_sweep_that_stopped_is_told_and_what_it_moved_is_gone() {
    let app = App::open();
    let (one, two) = (app.photo(0), app.photo(1));
    app.gallery.hear(Event::Swept {
        ids: vec![one],
        refused: Vec::new(),
        error: Some(stopped()),
    });
    assert!(app.is_told("app.culling.error.sweep"));
    assert_eq!(app.gallery.browser.borrow().len(), 1);
    assert_eq!(app.photo(0), two);
}

#[gtk4::test]
fn a_sweep_that_was_refused_is_told() {
    let app = App::open();
    app.gallery.hear(Event::Swept {
        ids: Vec::new(),
        refused: refused(app.photo(0)),
        error: None,
    });
    assert!(app.is_told("app.culling.error.sweep"));
    assert_eq!(app.gallery.browser.borrow().len(), 2);
}

/// A write that fails for real, while the library is being closed.
#[gtk4::test]
fn a_flag_that_fails_while_the_library_closes_is_told_on_the_first_page() {
    let app = App::open();
    let one = app.photo(0);
    let go_on = app.hold(move |ws| {
        // Nothing can take the place of a folder.
        let original = ws.original_path(&one).unwrap();
        let sidecar = original.parent().map(Path::to_owned).unwrap();
        let sidecar = sidecar.join(format!("{}.cbor", one.simple()));
        std::fs::remove_file(&sidecar).unwrap();
        std::fs::create_dir(&sidecar).unwrap();
    });
    app.gallery.cull(Verb::Pick);
    app.window.close_library();
    go_on.send(()).unwrap();
    let is_on_first_page = || {
        let page = app.window.imp().pages.visible_page();
        page.and_then(|page| page.tag()).as_deref() == Some(WELCOME)
    };
    app.wait_until(is_on_first_page);
    assert!(app.is_told(NOT_SAVED));
}
