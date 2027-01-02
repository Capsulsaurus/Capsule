//! What the user sees when the library does not do what was asked. `tests/smoke.rs` has the rest, from
//! outside; here the session is held back, and what it would tell is said in its place.

use std::path::Path;
use std::sync::mpsc::Sender;
use std::time::{Duration, SystemTime};

use capsule_app::cull::Refused;
use capsule_app::pass::{Grade, StepFlag, Stored};
use capsule_app::session::WriteError;
use capsule_core::sidecar::CullFlag;
use capsule_library::lifecycle::Workspace;
use tempfile::TempDir;

use super::canvas::Scroll;
use super::*;
use crate::library::{self, Step as Asked};
use crate::window::WELCOME;
use crate::window::import::Importer;

const PASSPHRASE: &str = "correct horse";

/// A window with a library of two photos.
struct App {
    window: Window,
    gallery: Rc<Gallery>,
    scratch: TempDir,
}

impl App {
    fn open() -> Self {
        Self::with(["one.heic", "two.heic"], |path| {
            std::fs::write(path, path.to_string_lossy().as_bytes()).unwrap();
        })
    }

    /// A library of two files that `write` makes.
    fn with(names: [&str; 2], write: impl Fn(&Path) + Send + 'static) -> Self {
        adw::init().unwrap();
        let scratch = TempDir::new().unwrap();
        let path = scratch.path().join("Library");
        let made = library::enter(&path, Asked::Create, PASSPHRASE).unwrap();
        let files = names.map(|name| scratch.path().join(name));
        let (tell, done) = channel();
        let import = made.session.run(move |ws| {
            let album = ws.default_album_id();
            for (age, file) in (0..).zip(&files) {
                write(file);
                // The newest is the first of the list. Written one after the other, the second would
                // be that where a new second begins between them.
                let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000 - 3600 * age);
                let written = std::fs::File::options().write(true).open(file).unwrap();
                written.set_modified(time).unwrap();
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
            scratch,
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

    /// Do `work` in the library, and let the window hear of nothing until it is done.
    fn now(&self, work: impl FnOnce(&mut Workspace) + Send + 'static) {
        let (tell, done) = channel();
        let session = self.window.imp().session.borrow();
        let task = session.as_ref().unwrap().run(move |ws| {
            work(ws);
            tell.send(()).unwrap();
        });
        task.unwrap();
        done.recv().unwrap();
    }

    /// Ask for the import of a folder with one file, which the session does not come to.
    fn ask_to_import(&self) -> Rc<Importer> {
        let folder = self.scratch.path().join("new");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("three.heic"), "three").unwrap();
        self.window.import([folder]);
        self.window.imp().importer.borrow().clone().unwrap()
    }

    /// Press the button with this text on the page that is shown.
    fn press(&self, key: &str) {
        fn find(widget: &gtk4::Widget, text: &str) -> Option<gtk4::Button> {
            let button = widget.downcast_ref::<gtk4::Button>();
            if let Some(button) = button.filter(|b| b.label().as_deref() == Some(text)) {
                return Some(button.clone());
            }
            let mut children = std::iter::successors(widget.first_child(), WidgetExt::next_sibling);
            children.find_map(|child| find(&child, text))
        }
        let page = self.window.imp().pages.visible_page().unwrap();
        find(page.upcast_ref(), &self.say(key))
            .unwrap()
            .emit_clicked();
    }

    /// Whether `text` is somewhere on the window, and shown.
    fn shows(&self, text: &str) -> bool {
        fn has(widget: &gtk4::Widget, text: &str) -> bool {
            let label = widget.downcast_ref::<gtk4::Label>();
            if !widget.is_visible() || label.is_some_and(|label| label.text() == text) {
                return widget.is_visible();
            }
            let mut children = std::iter::successors(widget.first_child(), WidgetExt::next_sibling);
            children.any(|child| has(&child, text))
        }
        has(self.window.upcast_ref(), text)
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
        let sidecar = sidecar.join(format!("{}.sidecar.cbor", one.simple()));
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

/// The program ends with its last window, so that waits for what is not on disk yet.
#[gtk4::test]
fn a_window_that_is_closed_while_its_library_closes_waits_for_the_last_flag() {
    let app = App::open();
    let one = app.photo(0);
    let go_on = app.hold(|_| {});
    app.gallery.cull(Verb::Pick);
    app.window.close_library();
    app.wait_until(|| app.is_told("app.open_library.closing"));
    // GTK lists a window until it is closed, also one that is hidden.
    let is_open = || {
        let mut windows = gtk4::Window::list_toplevels().into_iter();
        windows.any(|window| window == app.window)
    };
    app.window.close();
    assert!(!app.window.is_visible() && is_open(), "it waits");
    go_on.send(()).unwrap();
    app.wait_until(|| !is_open());
    let path = app.scratch.path().join("Library");
    let opened = library::enter(&path, Asked::Unlock, PASSPHRASE).unwrap();
    let (tell, flag) = channel();
    let asked = opened
        .session
        .run(move |ws| tell.send(ws.cull_flag(&one)).unwrap());
    asked.unwrap();
    assert_eq!(flag.recv().unwrap(), CullFlag::Pick);
}

/// Photos that go to the trash between the reading of the library and its answer.
#[gtk4::test]
fn a_photo_swept_while_the_library_is_read_again_does_not_come_back() {
    let app = App::open();
    let (one, two) = (app.photo(0), app.photo(1));
    app.gallery.read_again(false);
    // After that reading, whose answer has both photos and is not taken in yet.
    app.now(move |ws| ws.soft_delete(&one, None).unwrap());
    app.gallery.hear(Event::Swept {
        ids: vec![one],
        refused: Vec::new(),
        error: None,
    });
    // The first round has that answer, the second that of the reading after it.
    for _ in 0..2 {
        app.now(|_| {});
        while glib::MainContext::default().iteration(false) {}
        assert_eq!(app.gallery.browser.borrow().len(), 1);
        assert_eq!(app.photo(0), two);
    }
}

/// The importer is told nothing more by a session that crashed.
#[gtk4::test]
fn an_import_ends_on_the_page_when_the_session_crashes() {
    let app = App::open();
    let go_on = app.hold(|_| panic!("a task that crashes"));
    let importer = app.ask_to_import();
    app.press("app.import_folders.start");
    importer.hear(Event::ImportPlanned(Default::default()));
    assert!(importer.is_writing());

    go_on.send(()).unwrap();
    app.wait_until(|| !importer.is_writing());
    let detail = [(
        "detail",
        capsule_i18n::Value::Str("the library stopped working"),
    )];
    let why = app
        .gallery
        .strings
        .with("app.import_folders.failed.other", &detail);
    assert!(app.shows(&why));
    assert!(!app.shows(&app.say("app.import.run.cancel")));
    assert!(app.is_told("app.import.run.cancelled.title"));
}

#[gtk4::test]
fn a_check_ends_on_the_page_when_the_session_crashes() {
    let app = App::open();
    let go_on = app.hold(|_| panic!("a task that crashes"));
    let _importer = app.ask_to_import();
    app.press("app.import_folders.check.action");
    let stop = app.say("app.import_folders.check.stop");
    assert!(app.shows(&stop));
    go_on.send(()).unwrap();
    app.wait_until(|| !app.shows(&stop));
}

#[gtk4::test]
fn a_window_that_waits_for_an_import_closes_when_the_session_crashes() {
    let app = App::open();
    let go_on = app.hold(|_| panic!("a task that crashes"));
    let importer = app.ask_to_import();
    app.press("app.import_folders.start");
    importer.hear(Event::ImportPlanned(Default::default()));
    app.window.close();
    assert!(!app.window.is_visible());
    assert!(app.window.imp().session.borrow().is_some(), "it waits");
    go_on.send(()).unwrap();
    app.wait_until(|| app.window.imp().session.borrow().is_none());
}

// ── The zoom ───────────────────────────────────────────────────────────────────────────────────

/// The page of the first of two photos of 2000 by 1000 pixels, which is drawn whole.
fn one_photo() -> (App, Rc<Viewer>) {
    let app = App::with(["one.png", "two.png"], |path| {
        let is_one = path.ends_with("one.png");
        let shade = |x: u32, y: u32| image::Rgb([(x % 251) as u8, (y % 241) as u8, is_one.into()]);
        image::RgbImage::from_fn(2000, 1000, shade)
            .save(path)
            .unwrap();
    });
    app.gallery.open(0);
    let viewer = app.gallery.viewer.borrow().clone().unwrap();
    app.wait_until(|| viewer.canvas.drawn() == (1536, 768) && width(&viewer) > 0);
    assert!(viewer.canvas.is_whole());
    (app, viewer)
}

fn width(viewer: &Viewer) -> i32 {
    viewer.canvas.first_child().unwrap().width()
}

/// Where the corner of the photo is in the window.
fn corner(viewer: &Viewer) -> (f32, f32) {
    let picture = viewer.canvas.first_child().unwrap();
    let bounds = picture.compute_bounds(&viewer.canvas).unwrap();
    (bounds.x(), bounds.y())
}

/// What listens to the gesture `T` on the photo.
fn listens<T: IsA<gtk4::EventController>>(viewer: &Viewer) -> T {
    let all = viewer.canvas.observe_controllers();
    let all = (0..all.n_items()).filter_map(|at| all.item(at));
    let mut all = all.filter_map(|one| one.downcast::<gtk4::EventController>().ok());
    all.find_map(|one| one.downcast().ok()).unwrap()
}

fn at(app: &App) -> usize {
    app.gallery.browser.borrow().at()
}

#[gtk4::test]
fn a_wheel_zooms_around_the_pointer_and_reads_the_originals_pixels() {
    let (app, viewer) = one_photo();
    let whole = width(&viewer);
    let (x, y) = (200.0, f64::from(viewer.canvas.height()) / 2.0);
    let motion = listens::<gtk4::EventControllerMotion>(&viewer);
    motion.emit_by_name::<()>("motion", &[&x, &y]);
    let under = (x - f64::from(corner(&viewer).0)) / f64::from(whole);
    let wheel = listens::<gtk4::EventControllerScroll>(&viewer);
    let mut widths = vec![whole];
    for _ in 0..4 {
        wheel.emit_by_name::<bool>("scroll", &[&0.0, &-1.0]);
        // The photo is not taken away for the time that a sharper one is read.
        assert!(viewer.canvas.drawn().0 >= 1536);
        let last = *widths.last().unwrap();
        app.wait_until(|| width(&viewer) > last);
        widths.push(width(&viewer));
    }
    let now = (x - f64::from(corner(&viewer).0)) / f64::from(width(&viewer));
    assert!((under - now).abs() < 0.002, "{under} {now}");
    app.wait_until(|| viewer.canvas.drawn() == (2000, 1000));
    assert_eq!(width(&viewer), widths[4], "sharper, and no larger");

    for _ in 0..9 {
        wheel.emit_by_name::<bool>("scroll", &[&0.0, &1.0]);
    }
    app.wait_until(|| width(&viewer) == whole);
    assert!(viewer.canvas.is_whole());
    assert_eq!(at(&app), 0);
}

#[gtk4::test]
fn two_fingers_with_ctrl_zoom_and_without_it_they_move_the_photo() {
    let (app, viewer) = one_photo();
    let whole = width(&viewer);
    let with_ctrl = Scroll::Zoom { is_wheel: false };
    viewer.canvas.scrolled(0.0, -80.0, with_ctrl);
    app.wait_until(|| width(&viewer) > whole * 2);
    let zoomed = width(&viewer);
    let before = corner(&viewer);
    viewer.canvas.scrolled(150.0, 0.0, Scroll::Move);
    app.wait_until(|| corner(&viewer) != before);
    assert!((before.0 - corner(&viewer).0 - 150.0).abs() < 1.0);
    assert_eq!((width(&viewer), at(&app)), (zoomed, 0));
}

#[gtk4::test]
fn a_pinch_zooms_to_any_size_and_back_to_the_whole_photo() {
    let (app, viewer) = one_photo();
    let whole = width(&viewer);
    let pinch = listens::<gtk4::GestureZoom>(&viewer);
    pinch.emit_by_name::<()>("begin", &[&None::<gtk4::gdk::EventSequence>]);
    for by in [1.1, 1.37] {
        pinch.emit_by_name::<()>("scale-changed", &[&by]);
        app.wait_until(|| (f64::from(width(&viewer)) - f64::from(whole) * by).abs() < 1.0);
    }
    // The photo goes with the fingers that move while they pinch.
    let before = corner(&viewer);
    let fingers = Some(((300.0, 200.0), (340.0, 200.0)));
    viewer.canvas.pinched(1.37, fingers);
    app.wait_until(|| (corner(&viewer).0 - before.0 - 40.0).abs() < 1.0);
    pinch.emit_by_name::<()>("scale-changed", &[&0.5]);
    app.wait_until(|| width(&viewer) == whole);
}

#[gtk4::test]
fn a_drag_moves_a_zoomed_photo_and_no_further_than_its_edge() {
    let (app, viewer) = one_photo();
    let drag = listens::<gtk4::GestureDrag>(&viewer);
    drag.emit_by_name::<()>("drag-begin", &[&5.0, &5.0]);
    drag.emit_by_name::<()>("drag-update", &[&60.0, &0.0]);
    drag.emit_by_name::<()>("drag-end", &[&-600.0, &0.0]);
    assert!(viewer.canvas.is_whole());
    assert_eq!(at(&app), 0, "a mouse does not swipe");

    // A wheel zooms it while the button is held: it goes on from there.
    drag.emit_by_name::<()>("drag-begin", &[&5.0, &5.0]);
    drag.emit_by_name::<()>("drag-update", &[&60.0, &0.0]);
    viewer.canvas.pinched(2.0, None);
    let held = viewer.canvas.corner();
    drag.emit_by_name::<()>("drag-update", &[&61.0, &0.0]);
    assert!((viewer.canvas.corner().0 - held.0 - 1.0).abs() < 0.01);

    app.wait_until(|| corner(&viewer).0 < -100.0);
    let before = corner(&viewer);
    let still = viewer.canvas.corner();
    drag.emit_by_name::<()>("drag-begin", &[&5.0, &5.0]);
    // A click that trembles is no drag, and a drag has the photo under it from its start.
    drag.emit_by_name::<()>("drag-update", &[&3.0, &-2.0]);
    assert_eq!(viewer.canvas.corner(), still);
    drag.emit_by_name::<()>("drag-update", &[&30.0, &0.0]);
    drag.emit_by_name::<()>("drag-update", &[&60.0, &0.0]);
    app.wait_until(|| (corner(&viewer).0 - before.0 - 60.0).abs() < 1.0);
    drag.emit_by_name::<()>("drag-update", &[&9000.0, &0.0]);
    app.wait_until(|| corner(&viewer).0 == 0.0);
}

#[gtk4::test]
fn a_swipe_goes_to_the_other_photos_while_one_is_whole() {
    let (app, viewer) = one_photo();
    let fingers = listens::<gtk4::EventControllerScroll>(&viewer);
    let touch = || fingers.emit_by_name::<()>("scroll-begin", &[]);
    // Up and down is no swipe, and a long one is one.
    touch();
    viewer.canvas.scrolled(30.0, 300.0, Scroll::Move);
    assert_eq!(at(&app), 0);
    touch();
    for _ in 0..30 {
        viewer.canvas.scrolled(20.0, 1.0, Scroll::Move);
    }
    assert_eq!(at(&app), 1);
    touch();
    viewer.canvas.scrolled(-100.0, 0.0, Scroll::Move);
    assert_eq!(at(&app), 0);
    // A finger on a screen pulls the next one in from the side.
    viewer.canvas.finger_left(-100.0, 5.0);
    assert_eq!(at(&app), 1);
    viewer.canvas.finger_left(100.0, 5.0);
    assert_eq!(at(&app), 0);
    viewer.canvas.set_direction(gtk4::TextDirection::Rtl);
    viewer.canvas.finger_left(100.0, 5.0);
    assert_eq!(at(&app), 1);
    viewer.canvas.pinched(2.0, None);
    viewer.canvas.finger_left(-100.0, 5.0);
    touch();
    viewer.canvas.scrolled(-100.0, 0.0, Scroll::Move);
    assert_eq!(at(&app), 1, "it is moved and not left");
}

/// A verdict would go to a photo that the user does not see.
#[gtk4::test]
fn a_photo_with_a_smaller_picture_takes_the_place_of_the_one_before_it() {
    let app = App::with(["one.png", "two.png"], |path| {
        let width = if path.ends_with("one.png") { 900 } else { 300 };
        image::RgbImage::new(width, 150).save(path).unwrap();
    });
    app.gallery.open(0);
    let viewer = app.gallery.viewer.borrow().clone().unwrap();
    // The second time, all of the pictures are there already.
    for _ in 0..2 {
        app.wait_until(|| viewer.canvas.drawn() == (900, 150));
        app.gallery.answer(Ask::Step(Step::Next));
        app.wait_until(|| viewer.canvas.drawn() == (300, 150));
        app.gallery.answer(Ask::Step(Step::Previous));
    }
}

/// Otherwise the first finger's drag takes it from the pinch, unless both land at once.
#[gtk4::test]
fn a_pinch_has_the_finger_that_began_to_drag() {
    let (_app, viewer) = one_photo();
    let drag = listens::<gtk4::GestureDrag>(&viewer);
    assert!(drag.is_grouped_with(&listens::<gtk4::GestureZoom>(&viewer)));
}

/// A picture can come before the page has its size.
#[gtk4::test]
fn the_photos_pixels_wait_for_the_page_to_be_laid_out() {
    let (app, shown) = one_photo();
    let picture = app.gallery.pictures.get(shown.wanted.get().unwrap());
    let viewer = Viewer::new(&app.gallery.strings, "");
    viewer.draw(&picture.unwrap().unwrap(), true);
    viewer.zoom(Ask::Pixels);
    assert!(viewer.awaits_pixels.get().is_some());
    let window = gtk4::Window::builder().child(&viewer.page).build();
    window.present();
    app.wait_until(|| width(&viewer) > 0);
    viewer.catch_up();
    app.wait_until(|| width(&viewer) == 1536);
    window.destroy();
}

#[gtk4::test]
fn a_double_click_goes_to_the_photos_pixels_and_back() {
    let (app, viewer) = one_photo();
    let whole = width(&viewer);
    let click = listens::<gtk4::GestureClick>(&viewer);
    let twice = || click.emit_by_name::<()>("released", &[&2, &50.0, &50.0]);
    click.emit_by_name::<()>("released", &[&1, &50.0, &50.0]);
    assert!(viewer.awaits_pixels.get().is_none());
    twice();
    app.wait_until(|| width(&viewer) == 2000);
    assert!(viewer.canvas.is_actual());
    twice();
    app.wait_until(|| width(&viewer) == whole);
}

#[gtk4::test]
fn going_back_to_the_grid_lets_the_large_originals_go() {
    let (app, _) = one_photo();
    assert!(app.gallery.pictures.keeps_large());
    app.window.imp().pages.pop();
    app.wait_until(|| app.gallery.viewer.borrow().is_none());
    assert!(!app.gallery.pictures.keeps_large());
}

#[gtk4::test]
fn a_zoomed_photo_is_culled_by_key_and_the_next_one_is_whole() {
    let (app, viewer) = one_photo();
    let whole = width(&viewer);
    viewer.canvas.pinched(2.0, None);
    app.gallery.cull(Verb::Pick);
    assert_eq!(at(&app), 1);
    app.wait_until(|| viewer.canvas.drawn() == (1536, 768) && width(&viewer) == whole);
    assert!(viewer.canvas.is_whole());
    // The last one stays, and stays as large as it is.
    viewer.canvas.pinched(2.0, None);
    app.gallery.cull(Verb::Reject);
    assert_eq!(at(&app), 1);
    assert!(!viewer.canvas.is_whole());
}
