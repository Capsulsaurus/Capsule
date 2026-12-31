//! What the tests of the window share: the app on its window, what is read and pressed there, and
//! libraries to open.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use capsule_app::edit_folder::Memory;
use capsule_core::domain::StackType;
use capsule_core::sidecar::{StackMembership, StackRole};
use capsule_desktop::browse;
use capsule_desktop::library::{self, Intent, Step};
use capsule_desktop::strings::Strings;
use capsule_desktop::window::Window;
use capsule_i18n::Value;
use capsule_library::lifecycle::Workspace;
use gtk4::gdk::{Key, ModifierType};
use gtk4::glib;
use gtk4::glib::translate::IntoGlib;
use gtk4::prelude::*;
use libadwaita as adw;

pub(crate) const PASSPHRASE: &str = "correct horse";

pub(crate) struct App {
    pub(crate) window: Window,
    pub(crate) strings: Strings,
}

impl App {
    pub(crate) fn start(language: &str) -> Self {
        adw::init().expect("libadwaita starts");
        let strings = Strings::for_languages([language]);
        let window = Window::new(strings.clone());
        window.present();
        Self { window, strings }
    }

    pub(crate) fn say(&self, key: &str) -> String {
        self.strings.get(&format!("app.open_library.{key}"))
    }

    /// Every widget of type `T` that is shown.
    pub(crate) fn shown<T: IsA<gtk4::Widget>>(&self) -> Vec<T> {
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

    pub(crate) fn texts(&self) -> Vec<String> {
        let labels = self.shown::<gtk4::Label>();
        labels.iter().map(|label| label.text().into()).collect()
    }

    /// Let the app work until `text` is on the window.
    pub(crate) fn wait_for(&self, text: &str) {
        self.wait_until(text, || self.texts().iter().any(|shown| shown == text));
    }

    /// Let the app work until `is_so`, which `what` describes.
    pub(crate) fn wait_until(&self, what: &str, is_so: impl Fn() -> bool) {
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

    pub(crate) fn button(&self, label: &str) -> gtk4::Button {
        let buttons = self.shown::<gtk4::Button>();
        let found = buttons
            .into_iter()
            .find(|button| button.label().as_deref() == Some(label));
        found.unwrap_or_else(|| panic!("no button {label:?} in {:?}", self.texts()))
    }

    pub(crate) fn press(&self, label: &str) {
        let button = self.button(label);
        assert!(button.is_sensitive(), "{label:?} cannot be pressed");
        button.emit_clicked();
    }

    pub(crate) fn type_in(&self, title: &str, text: &str) {
        // The fields for a password are entry rows too.
        let fields = self.shown::<adw::EntryRow>();
        let field = fields.iter().find(|field| {
            use adw::prelude::PreferencesRowExt as _;
            field.title() == title
        });
        field.expect("the field").set_text(text);
    }

    /// Type the passphrase of an existing library and try it.
    pub(crate) fn unlock_with(&self, passphrase: &str) {
        self.wait_for(&self.say("unlock.title"));
        self.type_in(&self.say("passphrase.field"), passphrase);
        self.press(&self.say("unlock.action"));
    }

    pub(crate) fn photos(&self, count: i64) -> String {
        let key = "app.open_library.photo_count";
        self.strings.with(key, &[("count", Value::Int(count))])
    }

    /// Open the library at `path`, with nothing that asks for a server.
    pub(crate) fn open(path: &Path) -> Self {
        Self::open_with(path, None)
    }

    /// [`open`](Self::open) with a note of the edit folders.
    pub(crate) fn open_with(path: &Path, edit_folders: Option<Memory>) -> Self {
        let app = Self::start("en");
        app.window.link_with(None);
        app.window.note_edit_folders_in(edit_folders);
        app.window.choose(path.to_owned(), Intent::Open);
        app.unlock_with(PASSPHRASE);
        app.wait_for(&app.strings.get("app.sidebar.albums"));
        app
    }

    pub(crate) fn grid(&self) -> gtk4::GridView {
        self.shown::<gtk4::GridView>().remove(0)
    }

    /// Press a key and let it go, on the page of one photo or else in the grid.
    pub(crate) fn key(&self, key: Key) {
        self.key_with(key, ModifierType::empty());
    }

    pub(crate) fn key_with(&self, key: Key, held: ModifierType) {
        self.hold(key, held);
        self.let_go_of(key);
    }

    pub(crate) fn let_go_of(&self, key: Key) {
        let key: u32 = key.into_glib();
        for keys in keys_of(self.window.upcast_ref()) {
            keys.emit_by_name::<()>("key-released", &[&key, &key, &ModifierType::empty()]);
        }
    }

    /// Press a key and keep it down. Its sign stands for its place on the keyboard too.
    pub(crate) fn hold(&self, key: Key, held: ModifierType) {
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

    pub(crate) fn selection(&self) -> gtk4::MultiSelection {
        let selection = self.grid().model().expect("a model");
        selection.downcast().expect("several can be selected")
    }
}

/// What answers the keys that reach `widget`.
pub(crate) fn keys_of(widget: &gtk4::Widget) -> Vec<gtk4::EventControllerKey> {
    let controllers = widget.observe_controllers();
    let controllers = controllers.into_iter().flatten();
    controllers.filter_map(|c| c.downcast().ok()).collect()
}

/// A library at `path` with the files that `make` writes into a folder, each a day older than the
/// one before.
pub(crate) fn filled(scratch: &Path, names: &[&str], make: impl Fn(&Path)) -> std::path::PathBuf {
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

/// A library of so many photos that a word about all of them is asked about first. Only the first and
/// the last, `n0` and `n200`, have a caption, and none has a date: each is a write, and on a busy
/// computer those of 201 photos take minutes.
pub(crate) fn with_many(scratch: &Path) -> std::path::PathBuf {
    const LAST: usize = 200;
    let path = scratch.join("Library");
    let files: Vec<_> = (0..=LAST)
        .map(|at| scratch.join(format!("n{at}.heic")))
        .collect();
    for file in &files {
        write_photo(file);
    }
    change(&make_library(&path), move |ws| {
        let album = ws.default_album_id();
        for (at, file) in files.iter().enumerate() {
            let id = ws.import_asset(album, file).expect("an import");
            if at == 0 || at == LAST {
                ws.set_caption(&id, &format!("n{at}")).expect("a caption");
            }
        }
    });
    path
}

/// Do `work` in the open library, and wait for its end.
pub(crate) fn change<T: Send + 'static>(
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
pub(crate) fn photo(ws: &Workspace, text: &str) -> uuid::Uuid {
    let found = browse::search(ws, text).expect("a search").ids;
    assert_eq!(found.len(), 1, "{text:?}");
    found[0]
}

/// A photo by its extension: a picture of 2000 by 1000 pixels, or a few bytes that are none. Each
/// name has another content, because two files of one content are one photo.
pub(crate) fn write_photo(path: &Path) {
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

/// Make a library at `path` without the app's window.
pub(crate) fn make_library(path: &Path) -> library::Opened {
    library::enter(path, Step::Create, PASSPHRASE).expect("a library is made")
}

pub(crate) const CONTROL: ModifierType = ModifierType::CONTROL_MASK;

/// A library of five files, of which `three` and `four` are a stack.
pub(crate) fn with_a_stack(scratch: &Path) -> std::path::PathBuf {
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
