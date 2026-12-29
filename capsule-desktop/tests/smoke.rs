//! The app's window on a display that is no screen (`mise run test-desktop`), used as a person does:
//! what is on it is read, a passphrase is typed, and a button is pressed.
//!
//! The folder chooser alone is left out. It is a window of the desktop, not of the app.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;

use capsule_app::pass::{StepFlag, Verb};
use capsule_core::culling::GroupCullState;
use capsule_core::domain::StackType;
use capsule_core::sidecar::{CullFlag, StackMembership, StackRole};
use capsule_desktop::library::{self, Intent, Refusal, Step};
use capsule_desktop::link::{self, Account, Linker, Status};
use capsule_desktop::pictures::Unreadable;
use capsule_desktop::strings::Strings;
use capsule_desktop::window::Window;
use capsule_desktop::{browse, play};
use capsule_e2e::Server;
use capsule_i18n::Value;
use capsule_library::lifecycle::Workspace;
use gtk4::gdk::{Key, ModifierType};
use gtk4::glib;
use gtk4::glib::translate::IntoGlib;
use gtk4::prelude::*;
use libadwaita as adw;
use tempfile::TempDir;

const PASSPHRASE: &str = "correct horse";

struct App {
    window: Window,
    strings: Strings,
}

impl App {
    fn start(language: &str) -> Self {
        adw::init().expect("libadwaita starts");
        let strings = Strings::for_languages([language]);
        let window = Window::new(strings.clone());
        window.present();
        Self { window, strings }
    }

    fn say(&self, key: &str) -> String {
        self.strings.get(&format!("app.open_library.{key}"))
    }

    /// Every widget of type `T` that is shown.
    fn shown<T: IsA<gtk4::Widget>>(&self) -> Vec<T> {
        fn collect<T: IsA<gtk4::Widget>>(widget: &gtk4::Widget, found: &mut Vec<T>) {
            if !widget.is_child_visible() || !widget.is_visible() {
                return;
            }
            if let Some(wanted) = widget.downcast_ref::<T>() {
                found.push(wanted.clone());
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                collect(&widget, found);
                child = widget.next_sibling();
            }
        }
        let mut found = Vec::new();
        collect(self.window.upcast_ref(), &mut found);
        found
    }

    fn texts(&self) -> Vec<String> {
        let labels = self.shown::<gtk4::Label>();
        labels.iter().map(|label| label.text().into()).collect()
    }

    /// Let the app work until `text` is on the window.
    fn wait_for(&self, text: &str) {
        self.wait_until(text, || self.texts().iter().any(|shown| shown == text));
    }

    /// Let the app work until `is_so`, which `what` describes.
    fn wait_until(&self, what: &str, is_so: impl Fn() -> bool) {
        let late = Rc::new(Cell::new(false));
        let timer = glib::timeout_add_local_once(Duration::from_secs(60), {
            let late = Rc::clone(&late);
            move || late.set(true)
        });
        while !is_so() {
            assert!(!late.get(), "no {what:?} in {:?}", self.texts());
            glib::MainContext::default().iteration(true);
        }
        if !late.get() {
            timer.remove();
        }
    }

    fn button(&self, label: &str) -> gtk4::Button {
        let buttons = self.shown::<gtk4::Button>();
        let found = buttons
            .into_iter()
            .find(|button| button.label().as_deref() == Some(label));
        found.unwrap_or_else(|| panic!("no button {label:?} in {:?}", self.texts()))
    }

    fn press(&self, label: &str) {
        let button = self.button(label);
        assert!(button.is_sensitive(), "{label:?} cannot be pressed");
        button.emit_clicked();
    }

    fn type_in(&self, title: &str, text: &str) {
        // The fields for a password are entry rows too.
        let fields = self.shown::<adw::EntryRow>();
        let field = fields.iter().find(|field| {
            use adw::prelude::PreferencesRowExt as _;
            field.title() == title
        });
        field.expect("the field").set_text(text);
    }

    fn link_say(&self, key: &str) -> String {
        self.strings.get(&format!("app.link_library.{key}"))
    }

    /// Type the passphrase of an existing library and try it.
    fn unlock_with(&self, passphrase: &str) {
        self.wait_for(&self.say("unlock.title"));
        self.type_in(&self.say("passphrase.field"), passphrase);
        self.press(&self.say("unlock.action"));
    }

    fn photos(&self, count: i64) -> String {
        let key = "app.open_library.photo_count";
        self.strings.with(key, &[("count", Value::Int(count))])
    }

    /// Open the library at `path`, with nothing that asks for a server.
    fn open(path: &Path) -> Self {
        let app = Self::start("en");
        app.window.link_with(None);
        app.window.choose(path.to_owned(), Intent::Open);
        app.unlock_with(PASSPHRASE);
        app.wait_for(&app.strings.get("app.sidebar.albums"));
        app
    }

    /// Choose the row of the sidebar that says `text`.
    fn choose_list(&self, text: &str) {
        let rows = self.shown::<gtk4::ListBoxRow>();
        let row = rows.iter().find(|row| {
            let line = row.child().and_then(|line| line.first_child());
            line.and_downcast::<gtk4::Label>()
                .is_some_and(|label| label.text() == text)
        });
        let row = row.unwrap_or_else(|| panic!("no row {text:?} in {:?}", self.texts()));
        let list = row
            .parent()
            .and_downcast::<gtk4::ListBox>()
            .expect("a list");
        list.emit_by_name::<()>("row-activated", &[row]);
    }

    fn search(&self, text: &str) {
        let field = &self.shown::<gtk4::SearchEntry>()[0];
        field.set_text(text);
        field.emit_by_name::<()>("activate", &[]);
    }

    fn grid(&self) -> gtk4::GridView {
        self.shown::<gtk4::GridView>().remove(0)
    }

    /// The pictures on the window, by their size in pixels.
    fn pictures(&self) -> Vec<(i32, i32)> {
        let pictures = self.shown::<gtk4::Picture>();
        let drawn = pictures.iter().filter_map(gtk4::Picture::paintable);
        drawn
            .map(|picture| (picture.intrinsic_width(), picture.intrinsic_height()))
            .collect()
    }

    fn wait_for_picture(&self, width: i32, height: i32) {
        self.wait_until(&format!("picture of {width} by {height}"), || {
            self.pictures().contains(&(width, height))
        });
    }

    /// Press the button that a screen reader calls `key`.
    fn press_icon(&self, key: &str) {
        let button = self.icon(key);
        assert!(button.is_sensitive(), "{key:?} cannot be pressed");
        button.emit_clicked();
    }

    fn icon(&self, key: &str) -> gtk4::Button {
        let name = self.strings.get(key);
        let buttons = self.shown::<gtk4::Button>();
        let mut found = buttons.into_iter();
        let found = found.find(|button| button.tooltip_text().as_deref() == Some(&name));
        found.unwrap_or_else(|| panic!("no button {name:?}"))
    }

    /// Press a key and let it go, on the page of one photo or else in the grid.
    fn key(&self, key: Key) {
        self.key_with(key, ModifierType::empty());
    }

    fn key_with(&self, key: Key, held: ModifierType) {
        self.hold(key, held);
        self.let_go_of(key);
    }

    fn let_go_of(&self, key: Key) {
        let key: u32 = key.into_glib();
        for keys in keys_of(self.window.upcast_ref()) {
            keys.emit_by_name::<()>("key-released", &[&key, &key, &ModifierType::empty()]);
        }
    }

    /// Press a key and keep it down. Its sign stands for its place on the keyboard too.
    fn hold(&self, key: Key, held: ModifierType) {
        let pages = self.shown::<adw::NavigationPage>().into_iter();
        let grids = self.shown::<adw::ToolbarView>().into_iter();
        let mut keys = pages
            .map(Cast::upcast::<gtk4::Widget>)
            .chain(grids.map(Cast::upcast))
            .flat_map(|widget| keys_of(&widget));
        let taken = keys.any(|keys| {
            let key: u32 = key.into_glib();
            keys.emit_by_name::<bool>("key-pressed", &[&key, &key, &held])
        });
        assert!(taken, "nobody answers {key:?}");
    }

    fn selection(&self) -> gtk4::MultiSelection {
        let selection = self.grid().model().expect("a model");
        selection.downcast().expect("several can be selected")
    }

    /// Choose the entry at `at` in the row called `key` of the filter.
    fn filter(&self, key: &str, at: u32) {
        let name = self.strings.get("app.culling.filter.title");
        let buttons = self.shown::<gtk4::MenuButton>().into_iter();
        let mut buttons = buttons.filter(|button| button.label().as_deref() == Some(&name));
        let button = buttons.next().expect("the filter");
        button.popup();
        let title = self.strings.get(key);
        let rows = self.shown::<adw::ComboRow>();
        let row = rows.iter().find(|row| {
            use adw::prelude::PreferencesRowExt as _;
            row.title() == title
        });
        use adw::prelude::ComboRowExt as _;
        row.expect("the row").set_selected(at);
        button.popdown();
    }

    fn wait_for_flag(&self, flag: CullFlag, stars: u8) {
        self.wait_for(&self.strings.graded(StepFlag::Photo(flag), stars));
    }

    fn wait_for_saved(&self) {
        self.wait_for(&self.strings.get("app.culling.saved"));
    }

    /// How many cells of the grid have the sign `icon`.
    fn signs(&self, icon: &str) -> usize {
        let images = self.shown::<gtk4::Image>().into_iter();
        let signs = images.filter(|image| {
            let is_in_grid = image.ancestor(gtk4::GridView::static_type()).is_some();
            is_in_grid && image.icon_name().as_deref() == Some(icon)
        });
        signs.count()
    }
}

/// What answers the keys that reach `widget`.
fn keys_of(widget: &gtk4::Widget) -> Vec<gtk4::EventControllerKey> {
    let controllers = widget.observe_controllers();
    let controllers = controllers.into_iter().flatten();
    controllers.filter_map(|c| c.downcast().ok()).collect()
}

/// A library at `path` with the files that `make` writes into a folder, each a day older than the
/// one before.
fn filled(scratch: &Path, names: &[&str], make: impl Fn(&Path)) -> std::path::PathBuf {
    let path = scratch.join("Library");
    let files: Vec<_> = names.iter().map(|name| scratch.join(name)).collect();
    for file in &files {
        make(file);
    }
    change(&make_library(&path), move |ws| {
        let album = ws.default_album_id();
        for (at, file) in (0i64..).zip(&files) {
            let id = ws.import_asset(album, file).expect("an import");
            let taken = jiff::Timestamp::from_second(1_700_000_000 - at * 86_400);
            ws.set_capture_timestamp(&id, taken.expect("a time"))
                .expect("its date");
            let name = file.file_stem().expect("a name").to_string_lossy();
            ws.set_caption(&id, &name).expect("a caption");
        }
    });
    path
}

/// Do `work` in the open library, and wait for its end.
fn change<T: Send + 'static>(
    opened: &library::Opened,
    work: impl FnOnce(&mut Workspace) -> T + Send + 'static,
) -> T {
    let (answer, done) = std::sync::mpsc::channel();
    let run = opened.session.run(move |ws| {
        answer.send(work(ws)).expect("it is waited for");
    });
    run.expect("the library is open");
    done.recv().expect("the work is done")
}

/// The one photo that a search for `text` finds.
fn photo(ws: &Workspace, text: &str) -> uuid::Uuid {
    let found = browse::search(ws, text).expect("a search").ids;
    assert_eq!(found.len(), 1, "{text:?}");
    found[0]
}

/// A photo by its extension: a picture of 2000 by 1000 pixels, or a few bytes that are none. Each
/// name has another content, because two files of one content are one photo.
fn write_photo(path: &Path) {
    if path.extension().is_some_and(|ext| ext == "png") {
        let name = path.file_name().expect("a name").as_encoded_bytes();
        let blue = name.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        let shade = |x: u32, y: u32| image::Rgb([(x % 251) as u8, (y % 241) as u8, blue]);
        image::RgbImage::from_fn(2000, 1000, shade)
            .save(path)
            .expect("a picture");
    } else {
        std::fs::write(path, path.to_string_lossy().as_bytes()).expect("a file");
    }
}

/// A picture of 300 by 150 pixels.
fn write_small(path: &Path) {
    let shade = |x: u32, y: u32| image::Rgb([(x % 251) as u8, (y % 241) as u8, 7]);
    image::RgbImage::from_fn(300, 150, shade)
        .save(path)
        .expect("a picture");
}

/// Make a library at `path` without the app's window.
fn make_library(path: &Path) -> library::Opened {
    library::enter(path, Step::Create, PASSPHRASE).expect("a library is made")
}

#[gtk4::test]
fn a_library_is_made_closed_and_opened_again() {
    let scratch = TempDir::new().unwrap();
    // A name that would be markup, if it were read as such.
    let name = "Photos & <b>Vidéos";
    let path = scratch.path().join(name);
    let app = App::start("fr_FR.UTF-8");
    app.wait_for(&app.say("welcome.description"));

    app.window.choose(path.clone(), Intent::Create);
    app.wait_for(&app.say("new.title"));
    let create = app.say("new.action");
    assert!(!app.button(&create).is_sensitive(), "nothing is typed yet");
    app.type_in(&app.say("passphrase.field"), PASSPHRASE);
    assert!(!app.button(&create).is_sensitive(), "nor is it repeated");
    app.type_in(&app.say("passphrase.repeat"), "correct house");
    app.press(&create);
    app.wait_for(&app.say("new.mismatch"));
    assert!(!path.exists(), "a passphrase nobody knows locks nothing");

    app.type_in(&app.say("passphrase.repeat"), PASSPHRASE);
    app.press(&create);
    app.wait_for(&app.photos(0));
    let texts = app.texts();
    let named = texts.iter().filter(|text| text.contains("Photos"));
    assert!(
        named.clone().count() > 0 && named.clone().all(|text| text == name),
        "{texts:?}"
    );

    app.press(&app.say("close"));
    app.wait_for(&app.say("welcome.description"));
    app.window.choose(path.clone(), Intent::Open);
    app.unlock_with("wrong");
    app.wait_for(&app.strings.refusal(&Refusal::WrongPassphrase));
    app.unlock_with(PASSPHRASE);
    app.wait_for(&app.photos(0));

    // The window lets the library go with it.
    app.window.close();
    library::enter(&path, Step::Unlock, PASSPHRASE).expect("nobody holds it");
}

#[gtk4::test]
fn a_library_that_does_not_open_is_told_why() {
    let scratch = TempDir::new().unwrap();
    let app = App::start("en");
    app.window.choose(scratch.path().to_owned(), Intent::Open);
    app.wait_for(&app.strings.refusal(&Refusal::NoLibrary));

    let path = scratch.path().join("Photos");
    let held = make_library(&path);
    app.window.choose(path.clone(), Intent::Open);
    app.unlock_with(PASSPHRASE);
    app.wait_for(&app.strings.refusal(&Refusal::InUseHere));

    // It can be tried again on the same page.
    drop(held);
    app.unlock_with(PASSPHRASE);
    app.wait_for(&app.photos(0));
}

#[gtk4::test]
fn enter_goes_through_the_fields_and_opens_the_library() {
    let scratch = TempDir::new().unwrap();
    let app = App::start("en");
    app.window
        .choose(scratch.path().join("Photos"), Intent::Create);
    app.wait_for(&app.say("new.title"));
    let fields = app.shown::<adw::PasswordEntryRow>();
    let enter = |at: usize| fields[at].emit_by_name::<()>("entry-activated", &[]);
    fields[0].set_text(PASSPHRASE);
    enter(0);
    enter(1);
    assert!(!scratch.path().join("Photos").exists(), "one is empty");
    fields[1].set_text(PASSPHRASE);
    enter(1);
    app.wait_for(&app.photos(0));
}

#[gtk4::test]
fn a_library_is_linked_to_a_server_after_the_window_was_closed_half_way() {
    const PASSWORD: &str = "a long enough password";
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime.block_on(Box::pin(Server::boot()));
    let account = Account::typed(server.base_url(), "me@capsule.test").unwrap();

    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Photos");
    let linker = Linker::new(scratch.path().join("accounts"));
    drop(make_library(&path));
    let open = || {
        let app = App::start("en");
        app.window.link_with(Some(linker.clone()));
        app.window.choose(path.clone(), Intent::Open);
        app.unlock_with(PASSPHRASE);
        app
    };

    let app = open();
    app.wait_for(&app.link_say("status.unlinked"));
    app.press(&app.link_say("offer"));
    let create = app.link_say("form.action");
    app.wait_for(&create);
    app.type_in(&app.link_say("form.server"), "ftp://nowhere");
    app.type_in(&app.link_say("form.email"), &account.email);
    app.type_in(&app.link_say("form.password"), PASSWORD);
    assert!(!app.button(&create).is_sensitive(), "it is not repeated");
    app.type_in(&app.link_say("form.repeat"), "a long enough passwort");
    app.press(&create);
    app.wait_for(&app.link_say("form.mismatch"));
    app.type_in(&app.link_say("form.repeat"), PASSWORD);
    app.press(&create);
    app.wait_for(&app.strings.link_refusal(&link::Refusal::BadServer));
    app.type_in(&app.link_say("form.server"), server.base_url());
    app.press(&create);
    app.wait_for(&app.link_say("key.description"));
    app.window.close();

    let app = open();
    let unfinished = Status::Unfinished {
        account: account.clone(),
        left: None,
    };
    app.wait_for(&app.strings.link_status(&unfinished)[0]);
    app.press(&app.link_say("continue"));
    app.wait_for(&app.strings.whose_password(&account));
    app.type_in(&app.link_say("form.password"), PASSWORD);
    app.press(&app.link_say("resume.action"));
    app.wait_for(&app.link_say("key.description"));

    let texts = app.texts();
    let is_key = |text: &&String| text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit());
    let key = texts.iter().find(is_key).expect("the key is shown");
    let finish = app.link_say("key.action");
    assert!(!app.button(&finish).is_sensitive(), "nothing is typed yet");
    app.type_in(&app.link_say("key.field"), &key.replace(&key[..1], "x"));
    app.press(&finish);
    app.wait_for(&app.link_say("key.mismatch"));
    app.type_in(&app.link_say("key.field"), key);
    app.press(&finish);
    let linked = Status::Linked(Some(account));
    app.wait_for(&app.strings.link_status(&linked)[0]);
    app.window.close();

    let app = open();
    app.wait_for(&app.strings.link_status(&linked)[0]);
}

#[gtk4::test]
fn an_account_with_no_time_left_can_be_left_for_another() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Photos");
    let accounts = scratch.path().join("accounts");
    let opened = make_library(&path);
    let (hold, device) = link::on_session(&opened.session, async |ws| Ok(ws.device_id()));
    let device = device.recv().unwrap().unwrap();
    drop((hold, opened));
    std::fs::create_dir(&accounts).unwrap();
    let note = r#"{
        "account": { "server": "http://127.0.0.1:1", "email": "me@capsule.test" },
        "asked_at": "2020-01-01T00:00:00Z",
        "registered": true,
        "published": false
    }"#;
    std::fs::write(accounts.join(format!("{device}.link.json")), note).unwrap();

    let app = App::start("en");
    app.window.link_with(Some(Linker::new(&accounts)));
    app.window.choose(path, Intent::Open);
    app.unlock_with(PASSPHRASE);
    app.wait_for(&app.link_say("left.nothing"));
    app.press(&app.link_say("continue"));
    let go_on = app.link_say("resume.action");
    app.wait_for(&go_on);
    app.type_in(&app.link_say("form.password"), "a long enough password");
    app.press(&go_on);
    app.wait_for(&app.strings.link_refusal(&link::Refusal::Unreachable));
    app.press(&app.link_say("resume.start_over"));
    app.wait_for(&app.link_say("form.action"));
    assert_eq!(std::fs::read_dir(&accounts).unwrap().count(), 0);
}

#[gtk4::test]
fn photos_are_gone_through_by_album_by_month_and_as_a_search_finds_them() {
    let scratch = TempDir::new().unwrap();
    let names = ["harbour.png", "clip.mp4", "phone.heic"];
    let path = filled(scratch.path(), &names, write_photo);
    let opened = library::enter(&path, Step::Unlock, PASSPHRASE).unwrap();
    change(&opened, |ws| {
        let trip = ws.create_album("Trip").expect("an album");
        let clip = photo(ws, "clip");
        ws.move_to_album(&clip, trip).expect("it is moved");
    });
    drop(opened);
    let app = App::open(&path);
    app.wait_for(&app.photos(3));
    app.wait_for(&app.strings.position(0, 3));
    app.wait_for_picture(256, 128);
    // The others say why there is no picture, and can be selected all the same.
    for reason in [Unreadable::Video, Unreadable::Format("HEIC".to_owned())] {
        let reason = app.strings.unreadable(&reason);
        app.wait_until(&reason, || {
            let cells = app.shown::<adw::Bin>();
            let mut told = cells.iter().filter_map(WidgetExt::tooltip_text);
            told.any(|told| told == reason)
        });
    }
    for at in [2, 1] {
        app.selection().select_item(at, true);
        app.wait_for(&app.strings.position(at as usize, 3));
    }

    app.choose_list("Trip");
    app.wait_for(&app.photos(1));
    app.wait_for(&app.strings.position(0, 1));
    app.choose_list(&app.strings.get("app.timeline.level.all"));
    app.wait_for(&app.photos(3));

    app.search("harbour");
    app.wait_for(&app.photos(1));
    app.wait_for(&app.strings.position(0, 1));
    app.search("submarine");
    app.wait_for(&app.strings.get("app.search.empty.title"));
    app.wait_for(&app.photos(0));
    // The three were taken on three days in a row, in one month.
    let month = gtk4::glib::DateTime::from_utc(2023, 11, 1, 0, 0, 0.0).unwrap();
    let month = month.format("%OB %Y").unwrap();
    for list in [month.as_str(), &app.strings.get("app.timeline.level.all")] {
        app.choose_list(list);
        app.wait_for(list);
        app.wait_for(&app.strings.position(0, 3));
        app.search("harbour");
        app.wait_for(&app.strings.position(0, 1));
    }
    // An emptied search goes back to all photos.
    app.shown::<gtk4::SearchEntry>()[0].set_text("");
    app.wait_for(&app.photos(3));
}

#[gtk4::test]
fn one_photo_is_shown_stepped_from_and_zoomed_by_key_and_button() {
    let scratch = TempDir::new().unwrap();
    let names = ["one.png", "two.png", "clip.mp4"];
    let path = filled(scratch.path(), &names, write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(3));
    app.wait_for_picture(256, 128);

    app.grid().emit_by_name::<()>("activate", &[&0u32]);
    // The window is 1100 wide, and has a picture that fills it on any screen of its scale.
    app.wait_for_picture(1536, 768);
    app.wait_for(&app.strings.position(0, 3));
    assert!(!app.icon("app.viewer.previous_photo").is_sensitive());
    assert!(!app.icon("app.viewer.zoom_out").is_sensitive());

    // Actual size is every pixel of the original, and twice that is the same picture.
    app.key_with(Key::_1, ModifierType::CONTROL_MASK);
    app.wait_for_picture(2000, 1000);
    let picture = app.shown::<gtk4::Picture>().into_iter().find(|picture| {
        picture
            .paintable()
            .is_some_and(|p| p.intrinsic_width() == 2000)
    });
    let picture = picture.unwrap();
    assert_eq!(picture.size_request(), (2000, 1000));
    app.key(Key::plus);
    assert_eq!(picture.size_request(), (4000, 2000));
    app.press_icon("app.viewer.zoom_out");
    assert_eq!(picture.size_request(), (2000, 1000));
    // The zoom stays for the next photo.
    app.key(Key::Right);
    app.wait_for(&app.strings.position(1, 3));
    app.wait_until("the next one's pixels", || {
        picture.size_request() == (2000, 1000)
    });
    app.key_with(Key::_0, ModifierType::CONTROL_MASK);
    app.wait_until("the whole photo", || picture.size_request() == (-1, -1));

    // A video says why it is not shown, and the way on and back is open.
    app.press_icon("app.viewer.next_photo");
    app.wait_for(&app.strings.position(2, 3));
    let reason = app.strings.unreadable(&Unreadable::Video);
    app.wait_for(&reason);
    assert!(!app.icon("app.viewer.next_photo").is_sensitive());
    // There is nothing to zoom, and asking for it tells the reason once and not twice.
    assert!(!app.icon("app.viewer.zoom_in").is_sensitive());
    app.key_with(Key::_1, ModifierType::CONTROL_MASK);
    app.wait_until("the reason, once", || {
        let told = app.texts().iter().filter(|text| **text == reason).count();
        told == 1 && !app.icon("app.viewer.zoom_in").is_sensitive()
    });
    // The zoom that was chosen is there again at the next photo that has one.
    app.key(Key::Left);
    app.wait_until("the photo's own pixels", || {
        picture.size_request() == (2000, 1000)
    });
    // The whole photo can be asked for at the video too, though nothing changes there.
    app.key(Key::Right);
    app.wait_for(&app.strings.position(2, 3));
    app.wait_for(&reason);
    app.key_with(Key::_0, ModifierType::CONTROL_MASK);
    app.key(Key::Left);
    app.wait_for(&app.strings.position(1, 3));
    app.wait_until("the whole photo again", || {
        picture.size_request() == (-1, -1)
    });

    // Back in the grid, the photo that was left is the selected one.
    app.wait_until("the page", || app.shown::<adw::NavigationView>()[0].pop());
    app.wait_until("the grid", || !app.shown::<gtk4::GridView>().is_empty());
    let selected = app.selection().selection();
    assert_eq!((selected.size(), selected.nth(0)), (1, 1));

    // The window lets the library go, whatever is still being read.
    app.grid().emit_by_name::<()>("activate", &[&0u32]);
    app.window.close();
    library::enter(&path, Step::Unlock, PASSPHRASE).expect("nobody holds it");
}

#[gtk4::test]
fn a_photo_without_its_original_and_a_small_one_are_drawn_at_the_size_they_have() {
    let scratch = TempDir::new().unwrap();
    let names = ["gone.png", "small.png"];
    let path = filled(scratch.path(), &names, |path| {
        if path.ends_with("small.png") {
            write_small(path);
        } else {
            write_photo(path);
        }
    });
    let opened = library::enter(&path, Step::Unlock, PASSPHRASE).unwrap();
    let original = change(&opened, |ws| ws.original_path(&photo(ws, "gone")));
    drop(opened);
    std::fs::remove_file(original.expect("a place")).unwrap();
    let app = App::open(&path);
    app.wait_for(&app.photos(2));

    // The thumbnail is all there is, and it stands for a larger photo: it fills the window.
    app.grid().emit_by_name::<()>("activate", &[&0u32]);
    app.wait_for(&app.strings.position(0, 2));
    app.wait_for_picture(256, 128);
    let of_the_page = || {
        // The grid stays on the window while the page comes over it.
        let mut pictures = app.shown::<gtk4::Picture>().into_iter();
        pictures.find(|picture| picture.ancestor(gtk4::GridView::static_type()).is_none())
    };
    app.wait_until("the page's picture", || of_the_page().is_some());
    let picture = of_the_page().unwrap();
    let is_let_be =
        |fit: gtk4::ContentFit| picture.content_fit() == fit && picture.size_request() == (-1, -1);
    // Once it is asked for the original's pixels, the picture for the window was read as well.
    app.key_with(Key::_1, ModifierType::CONTROL_MASK);
    let reason = app.strings.unreadable(&Unreadable::NotHere);
    app.wait_for(&reason);
    app.wait_for_picture(256, 128);
    assert!(is_let_be(gtk4::ContentFit::Contain));
    assert!(app.icon("app.viewer.zoom_in").is_sensitive());
    assert!(!app.icon("app.viewer.zoom_out").is_sensitive());

    // The next one has its pixels, and they are shown as was chosen.
    app.key(Key::Right);
    app.wait_until("the small photo's pixels", || {
        picture.size_request() == (300, 150)
    });
    assert!(!app.texts().contains(&reason));
    // Whole, it is no larger than it is.
    app.key_with(Key::_0, ModifierType::CONTROL_MASK);
    app.wait_until("the small photo", || {
        app.pictures().contains(&(300, 150)) && is_let_be(gtk4::ContentFit::ScaleDown)
    });
    app.key(Key::Left);
    app.wait_for_picture(256, 128);
    app.wait_until("the thumbnail that fills the window", || {
        is_let_be(gtk4::ContentFit::Contain)
    });
}

#[gtk4::test]
fn the_answer_of_a_search_waits_for_the_grid_and_is_dropped_with_an_emptied_field() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png", "two.png"], write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(2));
    // The library answers in the order it is asked, so the answer is there when the picture is.
    let look_at_the_first = || {
        app.grid().emit_by_name::<()>("activate", &[&0u32]);
        app.wait_for_picture(1536, 768);
        app.press_icon("app.viewer.next_photo");
        app.wait_for(&app.strings.position(1, 2));
        app.press_icon("app.viewer.previous_photo");
        app.wait_for(&app.strings.position(0, 2));
        app.wait_until("the page", || app.shown::<adw::NavigationView>()[0].pop());
        app.wait_until("the grid", || !app.shown::<gtk4::GridView>().is_empty());
    };

    app.search("two");
    app.shown::<gtk4::SearchEntry>()[0].set_text("");
    look_at_the_first();
    assert!(app.texts().contains(&app.photos(2)), "{:?}", app.texts());

    app.search("two");
    look_at_the_first();
    app.wait_for(&app.photos(1));
    app.wait_for(&app.strings.position(0, 1));
}

// ── Culling ──────────────────────────────────────────────────────────────────

const CONTROL: ModifierType = ModifierType::CONTROL_MASK;

/// What the library at `path` has of each photo named: its flag, its stars, and whether it is in the
/// trash.
fn stored(path: &Path, names: &'static [&'static str]) -> Vec<(CullFlag, u8, bool)> {
    let opened = library::enter(path, Step::Unlock, PASSPHRASE).expect("nobody holds it");
    change(&opened, move |ws| {
        // A search leaves out what is in the trash.
        let named = |name: &str| {
            let mut ids = ws.asset_ids().into_iter();
            let id = ids.find(|id| {
                let asset = ws.asset(id).expect("it is listed");
                asset.sidecar.caption.get().is_some_and(|c| *c == name)
            });
            id.expect("the photo")
        };
        let of = |name: &&str| {
            let id = named(name);
            let stars = ws.asset(&id).and_then(|a| a.sidecar.rating.get().copied());
            (
                ws.cull_flag(&id),
                stars.unwrap_or_default(),
                ws.is_trashed(&id),
            )
        };
        names.iter().map(of).collect()
    })
}

#[gtk4::test]
fn photos_are_culled_by_key_in_the_grid_and_one_at_a_time() {
    let scratch = TempDir::new().unwrap();
    let names = ["one.png", "two.png", "three.png"];
    let path = filled(scratch.path(), &names, write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(3));
    app.wait_for_flag(CullFlag::Neutral, 0);

    // In the grid. A key that stays down flags one photo and not all of them.
    app.hold(Key::p, ModifierType::empty());
    app.hold(Key::p, ModifierType::empty());
    app.key(Key::p);
    app.wait_for(&app.strings.position(1, 3));
    app.wait_until("one pick", || app.signs("object-select-symbolic") == 1);
    app.wait_for_saved();

    // One at a time, by key and by button. A verdict goes on, and the last photo stays.
    app.grid().emit_by_name::<()>("activate", &[&1u32]);
    app.wait_until("the page", || {
        app.shown::<gtk4::GridView>().is_empty() && !app.shown::<gtk4::ScrolledWindow>().is_empty()
    });
    app.wait_for(&app.strings.position(1, 3));
    app.key(Key::X);
    app.wait_for(&app.strings.position(2, 3));
    app.key(Key::KP_3);
    app.wait_for_flag(CullFlag::Neutral, 3);
    app.press_icon("app.culling.action.pick");
    app.wait_for_flag(CullFlag::Pick, 3);
    app.key_with(Key::z, CONTROL);
    app.wait_for_flag(CullFlag::Neutral, 3);
    app.press_icon("app.culling.action.undo");
    app.wait_for_flag(CullFlag::Neutral, 0);
    app.key_with(Key::z, CONTROL);
    app.wait_for(&app.strings.position(1, 3));
    app.wait_for_flag(CullFlag::Neutral, 0);
    app.key(Key::x);
    app.key(Key::_4);
    app.wait_for_flag(CullFlag::Neutral, 4);
    app.wait_for_saved();
    app.window.close();
    let expected = [
        (CullFlag::Pick, 0, false),
        (CullFlag::Reject, 0, false),
        (CullFlag::Neutral, 4, false),
    ];
    assert_eq!(stored(&path, &["one", "two", "three"]), expected);

    // They are there when the library is opened again.
    let app = App::open(&path);
    app.wait_for_flag(CullFlag::Pick, 0);
    app.selection().select_item(2, true);
    app.wait_for_flag(CullFlag::Neutral, 4);
}

/// A library of five files, of which `three` and `four` are a stack.
fn with_a_stack(scratch: &Path) -> std::path::PathBuf {
    let names = ["one.png", "two.png", "three.png", "four.png", "clip.mp4"];
    let path = filled(scratch, &names, write_photo);
    let opened = library::enter(&path, Step::Unlock, PASSPHRASE).expect("nobody holds it");
    change(&opened, |ws| {
        let stack_id = uuid::Uuid::now_v7();
        let members = [("three", StackRole::Primary), ("four", StackRole::Member)];
        for (at, (name, role)) in (0u32..).zip(members) {
            let membership = StackMembership {
                stack_id,
                stack_type: StackType::Burst,
                role,
                member_index: Some(at),
                unknown: Default::default(),
            };
            let id = photo(ws, name);
            ws.set_stack_membership(&id, Some(membership))
                .expect("a stack");
        }
    });
    path
}

#[gtk4::test]
fn a_range_is_rejected_at_once_and_the_rejects_are_looked_through_before_they_go() {
    let scratch = TempDir::new().unwrap();
    let path = with_a_stack(scratch.path());
    let app = App::open(&path);
    // The stack is one place.
    app.wait_for(&app.photos(4));
    app.filter("app.culling.filter.type", 1);
    let photos = app.strings.get("app.search.filter.media.photo");
    app.wait_for(&[app.photos(3), photos].join(" · "));

    app.selection().select_all();
    app.wait_for(&app.strings.selected(3));
    app.key(Key::x);
    let stack = |state| {
        let flag = StepFlag::Stack { state, members: 2 };
        app.strings.graded(flag, 0)
    };
    app.wait_for(&stack(GroupCullState::AllRejected));
    app.wait_until("three rejects", || app.signs("window-close-symbolic") == 3);

    // An open stack is gone through photo by photo, and closed again.
    app.key(Key::e);
    app.wait_for(&app.strings.position(2, 4));
    app.wait_for_flag(CullFlag::Reject, 0);
    app.key(Key::p);
    app.key(Key::c);
    app.wait_for(&stack(GroupCullState::AnyPick));

    // The sweep leads to the rejects first, each on its own, and one of them is taken back.
    app.key_with(Key::BackSpace, CONTROL);
    let rejects = app.strings.flag(CullFlag::Reject);
    app.wait_for(&[app.photos(3), rejects].join(" · "));
    app.selection().select_item(1, true);
    app.key(Key::u);
    app.key_with(Key::BackSpace, CONTROL);
    let question = app.strings.sweep(2);
    app.wait_for(&question);
    app.press(&app.strings.get("common.cancel"));
    app.wait_until("no question", || !app.texts().contains(&question));
    app.press_icon("app.culling.action.sweep");
    app.wait_for(&question);
    app.press(&app.strings.get("app.culling.sweep.confirm"));
    app.wait_for(&app.strings.swept(2));
    app.filter("app.culling.filter.flag", 0);
    app.wait_for(&app.photos(3));

    app.window.close();
    let expected = [
        (CullFlag::Reject, 0, true),
        (CullFlag::Neutral, 0, false),
        (CullFlag::Pick, 0, false),
        (CullFlag::Reject, 0, true),
        (CullFlag::Neutral, 0, false),
    ];
    let names = &["one", "two", "three", "four", "clip"];
    assert_eq!(stored(&path, names), expected);
}

#[gtk4::test]
fn a_fast_hand_loses_no_verdict() {
    let scratch = TempDir::new().unwrap();
    let names = ["one.png", "two.png", "three.png"];
    let path = filled(scratch.path(), &names, write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(3));
    let none = ModifierType::empty();
    // The next key is down before the one before it is up, and then stays down.
    app.hold(Key::p, none);
    app.hold(Key::x, none);
    app.let_go_of(Key::p);
    app.hold(Key::x, none);
    app.let_go_of(Key::x);
    app.wait_for(&app.strings.position(2, 3));
    app.wait_for_flag(CullFlag::Neutral, 0);
    app.wait_for_saved();
    app.window.close();
    let expected = [
        (CullFlag::Pick, 0, false),
        (CullFlag::Reject, 0, false),
        (CullFlag::Neutral, 0, false),
    ];
    assert_eq!(stored(&path, &["one", "two", "three"]), expected);
}

#[gtk4::test]
fn an_empty_list_has_the_keys_still() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png", "two.png"], write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(2));
    app.key(Key::p);
    app.key_with(Key::BackSpace, CONTROL);
    app.wait_for(&app.strings.get("app.culling.empty.title"));
    let focus = gtk4::prelude::GtkWindowExt::focus(&app.window).expect("something has the keys");
    let mut above = std::iter::successors(Some(focus), WidgetExt::parent);
    assert!(above.any(|widget| widget.is::<adw::ToolbarView>() && !keys_of(&widget).is_empty()));
    app.key_with(Key::z, CONTROL);
    app.wait_for(&app.photos(2));
    app.wait_for(&app.strings.position(0, 2));
    app.wait_for_flag(CullFlag::Neutral, 0);
}

#[gtk4::test]
fn an_undo_leads_back_to_the_photo_from_another_list() {
    let scratch = TempDir::new().unwrap();
    let path = with_a_stack(scratch.path());
    let app = App::open(&path);
    app.wait_for(&app.photos(4));
    app.selection().select_item(1, true);
    app.key(Key::p);
    app.search("clip");
    app.wait_for(&app.photos(1));
    app.key_with(Key::z, CONTROL);
    app.wait_for(&app.photos(4));
    app.wait_for(&app.strings.position(1, 4));
    app.wait_for_flag(CullFlag::Neutral, 0);
    app.wait_for_saved();
}

#[gtk4::test]
fn more_photos_than_one_word_may_change_are_asked_about() {
    let scratch = TempDir::new().unwrap();
    let names: Vec<String> = (0..201).map(|at| format!("n{at}.heic")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let path = filled(scratch.path(), &names, write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(201));
    let question = app.strings.change_many(201);
    app.selection().select_all();
    app.key(Key::p);
    app.wait_for(&question);
    app.press(&app.strings.get("common.cancel"));
    app.wait_until("no question", || !app.texts().contains(&question));
    assert_eq!(app.signs("object-select-symbolic"), 0);
    app.key(Key::p);
    app.wait_for(&question);
    app.press(&app.strings.get("app.culling.many.confirm"));
    app.wait_for_saved();
    app.wait_for_flag(CullFlag::Pick, 0);
    app.window.close();
    let expected = [(CullFlag::Pick, 0, false); 2];
    assert_eq!(stored(&path, &["n0", "n200"]), expected);
}

/// The name for a screen reader is not read back: GTK keeps it only with `GTK_A11Y=test`, and an
/// announcement then calls a function that this backend does not have.
#[gtk4::test]
fn every_verb_has_a_button_with_its_name_on_both_pages() {
    let scratch = TempDir::new().unwrap();
    let path = with_a_stack(scratch.path());
    let app = App::open(&path);
    app.wait_for(&app.photos(4));
    let check = || {
        let verbs = [
            Verb::Pick,
            Verb::Neutral,
            Verb::Reject,
            Verb::ExpandStack,
            Verb::CollapseStack,
            Verb::Undo,
        ];
        let mut names: Vec<String> = verbs.map(|verb| app.strings.verb(verb)).into();
        names.push(app.strings.get("app.culling.action.review"));
        for name in names {
            let mut buttons = app.shown::<gtk4::Button>().into_iter();
            let button = buttons.find(|b| b.tooltip_text().as_deref() == Some(&name));
            let button = button.unwrap_or_else(|| panic!("no {name:?}"));
            let role = gtk4::AccessibleRole::Button;
            assert!(gtk4::test_accessible_has_role(&button, role), "{name:?}");
        }
    };
    check();
    app.grid().emit_by_name::<()>("activate", &[&0u32]);
    app.wait_until("the page", || app.shown::<gtk4::GridView>().is_empty());
    check();

    app.key_with(Key::question, CONTROL);
    let mut windows = gtk4::Window::list_toplevels().into_iter();
    let list = windows.find_map(|window| window.downcast::<gtk4::ShortcutsWindow>().ok());
    list.expect("the list of the keys").close();
}

// ── The system's player ──────────────────────────────────────────────────────

/// The folder of the run of a test that knows which players there are.
const PLAYERS: &str = "CAPSULE_TEST_PLAYERS";

/// Run the test called `name` again, in a process that finds the default apps in a folder of its own
/// and no other: one that runs `player` for videos, or none. `keys` are more lines of its entry. In
/// that process, its folder.
///
/// GTK reads where the apps are from the environment, once.
fn with_player(name: &str, player: Option<&str>, keys: &str) -> Option<PathBuf> {
    if let Some(scratch) = std::env::var_os(PLAYERS) {
        return Some(scratch.into());
    }
    let scratch = TempDir::new().expect("a folder");
    let at = |path: &str| {
        let path = scratch.path().join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("it is written");
        path
    };
    // What tells a video by its name is the system's.
    std::os::unix::fs::symlink("/usr/share/mime", at("system/mime")).expect("it is written");
    if let Some(player) = player {
        let script = at("player.sh");
        std::fs::write(&script, player).expect("it is written");
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=Player\nMimeType=video/mp4;\nExec=sh {} %f\n{keys}\n",
            script.display()
        );
        std::fs::write(at("data/applications/player.desktop"), entry).expect("it is written");
        let default = "[Default Applications]\nvideo/mp4=player.desktop\n";
        std::fs::write(at("config/mimeapps.list"), default).expect("it is written");
    }
    let run = Command::new(std::env::current_exe().expect("this program"))
        .args(["--exact", name, "--nocapture"])
        .env(PLAYERS, scratch.path())
        .env("XDG_DATA_HOME", at("data"))
        .env("XDG_DATA_DIRS", at("system"))
        .env("XDG_CONFIG_HOME", at("config"))
        .env("XDG_CONFIG_DIRS", at("system"))
        .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
        .status()
        .expect("it runs");
    assert!(run.success(), "{run}");
    None
}

/// The library of `filled`, and where the original of the photo that `text` finds is.
fn original_in(path: &Path, text: &'static str) -> PathBuf {
    let opened = library::enter(path, Step::Unlock, PASSPHRASE).expect("it opens");
    let original = change(&opened, move |ws| ws.original_path(&photo(ws, text)));
    original.expect("a place")
}

fn copies_in(library: &Path) -> usize {
    std::fs::read_dir(library.join(".library/staging")).map_or(0, Iterator::count)
}

#[gtk4::test]
fn a_video_opens_in_a_player_that_cannot_change_the_original() {
    // It does what it can to the file it is given, and then tells which that was.
    let player = r#"chmod u+w "$1" && printf XXXX > "$1" && : > "$1.beside"
rm "$1.beside" && printf %s "$1" > "$0.new" && mv "$0.new" "$0.saw""#;
    let name = "a_video_opens_in_a_player_that_cannot_change_the_original";
    let Some(scratch) = with_player(name, Some(player), "") else {
        return;
    };
    let path = filled(&scratch, &["clip.mp4", "one.png"], write_photo);
    let original = original_in(&path, "clip");
    let before = std::fs::read(&original).unwrap();
    let app = App::open(&path);
    app.wait_for(&app.photos(2));

    let saw = scratch.join("player.sh.saw");
    let wait_for_player = || {
        // Another process does not wake this one.
        let tick =
            glib::timeout_add_local(Duration::from_millis(20), || glib::ControlFlow::Continue);
        app.wait_until("a word of the player", || saw.exists());
        tick.remove();
        let copy = PathBuf::from(std::fs::read_to_string(&saw).unwrap());
        std::fs::remove_file(&saw).unwrap();
        assert_eq!(
            std::fs::read(&copy).unwrap(),
            b"XXXX",
            "the player can write"
        );
        assert_ne!(copy, original);
        assert_eq!(std::fs::read(&original).unwrap(), before);
        copy
    };
    app.key(Key::o);
    let first = wait_for_player();

    app.grid().emit_by_name::<()>("activate", &[&0u32]);
    app.wait_for(&app.strings.unreadable(&Unreadable::Video));
    app.key(Key::o);
    let second = wait_for_player();
    assert!(!first.exists(), "one copy at a time");
    app.press_icon("app.viewer.player.open");
    let third = wait_for_player();
    assert!(!second.exists() && third.exists());
    let opening = app.strings.get("app.viewer.player.opening");
    app.wait_until("no notice", || !app.texts().contains(&opening));

    // A photo is not for a player.
    app.key(Key::Right);
    app.wait_for(&app.strings.position(1, 2));
    assert!(!app.icon("app.viewer.player.open").is_sensitive());
    app.key(Key::o);
    assert!(!app.texts().contains(&opening));

    app.window.close();
    assert_eq!(copies_in(&path), 0, "the copy goes with the window");
    assert_eq!(std::fs::read(&original).unwrap(), before);
}

#[gtk4::test]
fn a_video_that_cannot_be_opened_is_told_why() {
    let name = "a_video_that_cannot_be_opened_is_told_why";
    let Some(scratch) = with_player(name, None, "") else {
        return;
    };
    let path = filled(&scratch, &["clip.mp4", "gone.mp4"], write_photo);
    std::fs::remove_file(original_in(&path, "gone")).unwrap();
    let app = App::open(&path);
    app.wait_for(&app.photos(2));
    let no_player = app.strings.unopened(&play::Refusal::NoPlayer);
    let not_here = app.strings.unopened(&play::Refusal::NotHere);
    let told = |text: &String| app.texts().iter().filter(|told| *told == text).count();

    // Below the grid, and on the page that is opened over it.
    app.key(Key::o);
    app.wait_for(&no_player);
    app.grid().emit_by_name::<()>("activate", &[&0u32]);
    app.wait_until("the reason on the page", || {
        app.shown::<gtk4::GridView>().is_empty() && told(&no_player) == 1
    });
    assert_eq!(copies_in(&path), 0, "nothing is copied for nobody");

    // What was said of one video is not said of the next.
    app.key(Key::Right);
    app.wait_for(&app.strings.position(1, 2));
    assert_eq!(told(&no_player), 0);
    app.key(Key::o);
    app.wait_for(&not_here);
}

#[gtk4::test]
fn a_player_that_does_not_start_is_told_and_its_copy_goes() {
    let name = "a_player_that_does_not_start_is_told_and_its_copy_goes";
    // The system finds the player, and cannot start it in a folder that is not there.
    let Some(scratch) = with_player(name, Some(""), "Path=/nowhere/at/all") else {
        return;
    };
    let path = filled(&scratch, &["clip.mp4"], write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(1));
    let failed = app.strings.unopened(&play::Refusal::Other(String::new()));
    let is_told = || app.texts().iter().any(|text| text.starts_with(&failed));

    app.key(Key::o);
    app.wait_until("why it did not start", is_told);
    assert_eq!(copies_in(&path), 1);

    // It can be tried again. The window is closed before that is done.
    app.key(Key::o);
    assert!(!is_told());
    app.window.close();
    assert_eq!(copies_in(&path), 0);
}
