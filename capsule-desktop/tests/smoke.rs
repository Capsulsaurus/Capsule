//! The app's window on a display that is no screen (`mise run test-desktop`), used as a person does:
//! what is on it is read, a passphrase is typed, and a button is pressed.
//!
//! The folder chooser is the one of GTK. The desktop's own, which the app gets where there is one, is
//! left out: it is a window of the desktop, not of the app.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use capsule_app::edit_folder::Memory;
use capsule_app::pass::{StepFlag, Verb};
use capsule_app::recent::{Place, Recent};
use capsule_app::remember::testing::{MockKeyStore, State};
use capsule_app::remember::{KeyStore, KeyStoreError, NotOpened, Notes};
use capsule_core::culling::GroupCullState;
use capsule_core::sidecar::CullFlag;
use capsule_desktop::library::{self, Intent, Refusal, Step};
use capsule_desktop::link::{self, Account, Linker, Status};
use capsule_desktop::pictures::Unreadable;
use capsule_desktop::play;
use capsule_desktop::remember::Keys;
use capsule_e2e::Server;
use capsule_i18n::Value;
use capsule_library::lifecycle::Workspace;
use gtk4::gdk::{Key, ModifierType};
use gtk4::glib::translate::IntoGlib;
use gtk4::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;
use tempfile::TempDir;

use self::common::{
    App, CONTROL, PASSPHRASE, change, filled, keys_of, make_library, photo, with_a_stack,
    with_many, write_photo,
};

mod common;

impl App {
    fn link_say(&self, key: &str) -> String {
        self.strings.get(&format!("app.link_library.{key}"))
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

    fn pages(&self) -> adw::NavigationView {
        self.shown::<adw::NavigationView>().remove(0)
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
        self.icon_named(&self.strings.get(key))
    }

    /// Press the button that a screen reader calls `name`.
    fn press_named(&self, name: &str) {
        self.icon_named(name).emit_clicked();
    }

    fn icon_named(&self, name: &str) -> gtk4::Button {
        let buttons = self.shown::<gtk4::Button>();
        let mut found = buttons.into_iter();
        let found = found.find(|button| button.tooltip_text().as_deref() == Some(name));
        found.unwrap_or_else(|| panic!("no button {name:?}"))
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

/// A picture of 300 by 150 pixels.
fn write_small(path: &Path) {
    let shade = |x: u32, y: u32| image::Rgb([(x % 251) as u8, (y % 241) as u8, 7]);
    image::RgbImage::from_fn(300, 150, shade)
        .save(path)
        .expect("a picture");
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
    let closed = app
        .strings
        .with("app.open_library.closed", &[("name", Value::Str(name))]);
    app.wait_for(&closed);
    drop(library::enter(&path, Step::Unlock, PASSPHRASE).expect("nobody holds it"));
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

/// The app on a computer with a key store, and a library that is there already.
struct Remembering {
    app: App,
    store: Arc<MockKeyStore>,
    scratch: TempDir,
}

impl Remembering {
    fn start() -> Self {
        let scratch = TempDir::new().expect("a folder");
        drop(make_library(&scratch.path().join("Photos")));
        let app = App::start("en");
        app.window.link_with(None);
        app.window.note_edit_folders_in(None);
        let store = Arc::new(MockKeyStore::new());
        let notes = Notes::new(scratch.path().join("notes"));
        let keys = Keys::new(Arc::clone(&store) as Arc<dyn KeyStore>, notes);
        app.window.remember_with(Some(keys));
        Self {
            app,
            store,
            scratch,
        }
    }

    fn path(&self) -> PathBuf {
        self.scratch.path().join("Photos")
    }

    fn choose(&self) {
        self.app.window.choose(self.path(), Intent::Open);
    }

    /// Remember the library, as a user who types its passphrase once.
    fn remember(&self) {
        self.choose();
        self.is_asked().expect("it is offered").set_active(true);
        self.app.unlock_with(PASSPHRASE);
        self.app.wait_for(&self.named("done"));
        self.close();
    }

    /// Have the page of the passphrase, and the switch on it if there is one.
    fn is_asked(&self) -> Option<adw::SwitchRow> {
        self.app.wait_for(&self.app.say("unlock.title"));
        self.app.shown().pop()
    }

    /// Wait for `text`, and see that no passphrase was asked for until then.
    fn wait_unasked_for(&self, text: &str) {
        self.app.wait_until(text, || {
            assert!(!self.asks(), "no passphrase is asked for before {text:?}");
            self.app.texts().iter().any(|shown| shown == text)
        });
        assert!(!self.asks());
    }

    fn asks(&self) -> bool {
        !self.app.shown::<adw::PasswordEntryRow>().is_empty()
    }

    fn can_go_back(&self) -> bool {
        let page = self.app.pages().visible_page().expect("a page");
        adw::prelude::NavigationPageExt::can_pop(&page)
    }

    fn say(&self, key: &str) -> String {
        self.app.strings.get(&format!("app.remember.{key}"))
    }

    fn named(&self, key: &str) -> String {
        let name = [("name", Value::Str("Photos"))];
        self.app.strings.with(&format!("app.remember.{key}"), &name)
    }

    fn act(&self, action: &str) {
        gtk4::prelude::WidgetExt::activate_action(&self.app.window, action, None)
            .expect("the action");
    }

    fn close(&self) {
        self.act("win.close-library");
        self.app.wait_for(&self.app.say("welcome.description"));
    }

    /// Go back from the page of the passphrase, and see it gone.
    fn leave(&self) {
        assert!(self.app.escape());
        self.app.wait_until("the first page", || {
            self.app.shown::<adw::PasswordEntryRow>().is_empty()
        });
    }

    fn can_forget(&self) -> bool {
        gio::prelude::ActionGroupExt::is_action_enabled(&self.app.window, "forget")
    }

    fn forget(&self) {
        self.act("win.forget");
        self.app.wait_for(&self.named("forget.title"));
        self.app.press(&self.say("forget.confirm"));
    }

    fn items(&self) -> usize {
        self.store.state().items.len()
    }
}

/// A file of the library's that is slow: it comes out of a pipe, once somebody writes into that.
struct HeldUp {
    file: PathBuf,
    kept: PathBuf,
}

impl HeldUp {
    fn at(it: &Remembering, name: &str) -> Self {
        let file = it.path().join(".library").join(name);
        let kept = it.scratch.path().join(name);
        std::fs::rename(&file, &kept).expect("the file is there");
        let made = Command::new("mkfifo")
            .arg(&file)
            .status()
            .expect("mkfifo runs");
        assert!(made.success());
        Self { file, kept }
    }

    /// Have whoever reads it go on, and everybody after that find the file as it was.
    fn let_go(self) {
        let bytes = std::fs::read(&self.kept).expect("it was kept");
        let mut pipe = std::fs::OpenOptions::new()
            .write(true)
            .open(&self.file)
            .expect("the pipe is read");
        std::fs::rename(&self.kept, &self.file).expect("it is back");
        std::io::Write::write_all(&mut pipe, &bytes).expect("it is read whole");
    }
}

#[gtk4::test]
fn a_library_that_is_remembered_opens_by_itself_until_it_is_forgotten() {
    use adw::prelude::PreferencesRowExt as _;
    let it = Remembering::start();
    it.choose();
    let offer = it.is_asked().expect("it is offered");
    assert_eq!(offer.title(), it.say("offer"));
    assert!(it.app.texts().contains(&it.say("cost")));
    assert!(!offer.is_active(), "nobody has asked for it");
    it.app.unlock_with(PASSPHRASE);
    it.app.wait_for(&it.app.photos(0));
    assert!(!it.can_forget());
    it.close();
    assert_eq!(it.items(), 0);

    it.choose();
    it.is_asked().expect("it is offered").set_active(true);
    // A passphrase that is wrong is not kept, and the choice stays.
    it.app.unlock_with("wrong");
    it.app
        .wait_for(&it.app.strings.refusal(&Refusal::WrongPassphrase));
    assert_eq!(it.items(), 0);
    it.app.unlock_with(PASSPHRASE);
    it.app.wait_for(&it.named("done"));
    assert_eq!(it.items(), 1);
    assert!(it.can_forget());

    // Closed is closed. It opens when it is asked for.
    let calls = it.store.state().calls;
    it.close();
    assert_eq!(it.store.state().calls, calls);
    it.choose();
    it.wait_unasked_for(&it.app.photos(0));

    it.forget();
    it.app.wait_for(&it.named("forgotten"));
    assert_eq!(it.items(), 0);
    assert!(!it.can_forget());
    it.close();
    it.choose();
    assert!(it.is_asked().is_some());
}

/// Choose `folder` in the folder chooser that is open.
#[expect(deprecated, reason = "it is what GTK shows where the desktop has none")]
fn choose_in_the_chooser(app: &App, folder: &Path) {
    let chooser = || {
        let windows = gtk4::Window::list_toplevels().into_iter();
        let mut choosers = windows.filter_map(|w| w.downcast::<gtk4::FileChooserDialog>().ok());
        choosers.find(gtk4::prelude::WidgetExt::is_visible)
    };
    app.wait_until("the folder chooser", || chooser().is_some());
    let chooser = chooser().expect("it is there");
    let file = gio::File::for_path(folder);
    chooser.set_file(&file).expect("the folder is there");
    app.wait_until("the folder is selected", || {
        chooser.file().is_some_and(|chosen| chosen.equal(&file))
    });
    chooser.response(gtk4::ResponseType::Accept);
}

/// `capsule library remember`, and then the app, on each way that a folder comes to it.
#[gtk4::test]
fn a_library_that_the_cli_remembers_opens_without_a_question_however_it_is_named() {
    let bus = std::env::var("DBUS_SESSION_BUS_ADDRESS");
    assert_eq!(
        bus.as_deref(),
        Ok("disabled:"),
        "the chooser of a real desktop would come up: use `mise run test-desktop`"
    );
    let it = Remembering::start();
    let library = it.scratch.path().join("library");
    drop(make_library(&library));
    capsule_cli::remember_as_typed(
        &library,
        PASSPHRASE,
        Box::new(Arc::clone(&it.store)),
        Notes::new(it.scratch.path().join("notes")),
    )
    .expect("the CLI remembers it");
    assert_eq!(it.items(), 1);

    let opens = |way: &str| {
        it.wait_unasked_for(&it.app.photos(0));
        assert!(it.can_forget(), "{way}: it is known to be remembered");
        it.close();
    };
    // `capsule-desktop library`, as GTK reads an argument.
    let typed = |argument: &std::ffi::OsStr| {
        let folder = gio::File::for_commandline_arg_and_cwd(argument, it.scratch.path());
        it.app.window.choose_folder(&folder, Intent::Open);
    };
    typed("library".as_ref());
    opens("a name");
    typed(library.as_os_str());
    opens("a whole path");
    it.app.press(&it.app.say("open"));
    choose_in_the_chooser(&it.app, &library);
    opens("the folder chooser");
}

#[gtk4::test]
fn a_key_that_does_not_fit_is_replaced_only_when_the_user_wants_it() {
    use adw::prelude::PreferencesRowExt as _;
    let it = Remembering::start();
    let id = {
        let opened = library::enter(&it.path(), Step::Unlock, PASSPHRASE).unwrap();
        opened.id
    };
    let old = it.store.add(id, &[7; 32]);
    for wanted in [false, true] {
        it.choose();
        let offer = it.is_asked().expect("it is offered");
        assert_eq!(offer.title(), it.say("replace"));
        assert!(it.app.texts().contains(&it.say("outdated")));
        assert!(!offer.is_active());
        offer.set_active(wanted);
        it.app.unlock_with(PASSPHRASE);
        it.app.wait_for(&it.app.photos(0));
        if wanted {
            it.app.wait_for(&it.named("done"));
        }
        assert_eq!(it.store.state().items.contains_key(&old), !wanted);
        assert_eq!(it.items(), 1);
        it.close();
    }
}

#[gtk4::test]
fn a_key_store_that_fails_is_told_only_to_whom_it_concerns() {
    let it = Remembering::start();
    it.store.state().down = Some(KeyStoreError::Absent);
    it.choose();
    assert!(it.is_asked().is_none(), "nothing can be offered");
    let why = NotOpened::KeyStore(KeyStoreError::Absent);
    let why = it.app.strings.not_opened(&why).unwrap();
    assert!(!it.app.texts().contains(&why));
    it.leave();

    it.store.state().down = None;
    it.choose();
    it.is_asked().expect("it is offered").set_active(true);
    it.app.unlock_with(PASSPHRASE);
    it.app.wait_for(&it.named("done"));
    it.store.state().down = Some(KeyStoreError::Absent);
    it.forget();
    let failed = Err(KeyStoreError::Absent);
    it.app
        .wait_for(&it.app.strings.forgotten("Photos", &failed));
    assert!(it.can_forget(), "it is remembered still");
    it.close();

    it.choose();
    it.app.wait_for(&why);
    assert!(it.is_asked().is_none());
    it.app.unlock_with(PASSPHRASE);
    it.app.wait_for(&it.app.photos(0));
}

#[gtk4::test]
fn a_slow_key_store_is_not_waited_for_by_who_types_or_goes_back() {
    let it = Remembering::start();
    it.remember();

    // It answers nothing while its state is held.
    let held = it.store.state();
    it.choose();
    it.wait_unasked_for(&it.say("asking"));
    it.app.press(&it.say("instead"));
    assert!(it.is_asked().is_none(), "nothing is known to be offered");
    let why = NotOpened::KeyStore(KeyStoreError::TimedOut);
    let why = it.app.strings.not_opened(&why).unwrap();
    assert!(!it.app.texts().contains(&why), "nothing went wrong");
    it.app.unlock_with(PASSPHRASE);
    it.app.wait_for(&it.app.photos(0));
    drop(held);
    it.close();

    // What was asked instead leads back to the first page, and the late answer opens nothing.
    let held = it.store.state();
    it.choose();
    it.wait_unasked_for(&it.say("asking"));
    it.app.press(&it.say("instead"));
    it.is_asked();
    it.leave();
    it.choose();
    it.wait_unasked_for(&it.say("asking"));
    assert!(it.can_go_back());
    assert!(it.app.escape());
    it.app.wait_until("the first page", || {
        !it.app.texts().contains(&it.say("asking"))
    });
    drop(held);
    // A second library is chosen after the late answer, and that alone opens.
    let other = it.scratch.path().join("Other");
    drop(make_library(&other));
    it.app.window.choose(other, Intent::Open);
    it.is_asked();
    drop(library::enter(&it.path(), Step::Unlock, PASSPHRASE).expect("nobody holds it"));
    it.leave();

    // The key store that answers late opens the library where it is still waited for.
    let held = it.store.state();
    it.choose();
    it.wait_unasked_for(&it.say("asking"));
    drop(held);
    it.wait_unasked_for(&it.app.photos(0));
}

#[gtk4::test]
fn a_slow_key_store_that_opens_nothing_is_followed_by_the_question_and_the_reason() {
    let it = Remembering::start();
    let after = |change: &dyn Fn(&mut State)| {
        let mut held = it.store.state();
        change(&mut held);
        it.choose();
        it.wait_unasked_for(&it.say("asking"));
        drop(held);
        let offer = it.is_asked();
        assert!(!it.app.texts().contains(&it.say("asking")));
        offer
    };
    let why = |why| {
        let why = it.app.strings.not_opened(&NotOpened::KeyStore(why));
        why.expect("it is said")
    };
    assert!(
        after(&|_| {}).is_some(),
        "it has nothing, and it is offered"
    );
    it.leave();
    it.remember();

    for reason in [
        KeyStoreError::Absent,
        KeyStoreError::TimedOut,
        KeyStoreError::Locked,
    ] {
        let offer = after(&|state| {
            // A locked one asks the person, who does not unlock it.
            state.locked = reason == KeyStoreError::Locked;
            state.down = (!state.locked).then(|| reason.clone());
        });
        assert!(offer.is_none(), "nothing can be offered");
        assert!(it.app.texts().contains(&why(reason)));
        it.leave();
    }
    assert_eq!(it.store.state().asked, 1);
}

/// Nor is it asked for while the key that was found opens the library, which its disk makes slow.
#[gtk4::test]
fn a_slow_library_is_waited_for_without_a_question() {
    let it = Remembering::start();
    it.remember();
    let held = HeldUp::at(&it, "albums.cbor");
    it.choose();
    it.wait_unasked_for(&it.app.say("working"));
    assert!(
        !it.app.texts().contains(&it.say("asking")),
        "it has answered"
    );
    assert!(!it.app.texts().contains(&it.say("instead")));
    assert!(!it.can_go_back(), "the library is opening");

    held.let_go();
    it.wait_unasked_for(&it.app.photos(0));
}

/// The folder chooser can be open when the page comes up that waits for the choice before, or asks for
/// its passphrase, and then has a folder that is refused or another library.
#[gtk4::test]
fn another_choice_takes_down_the_page_of_the_one_before() {
    let it = Remembering::start();
    it.remember();
    let empty = it.scratch.path().join("Empty");
    std::fs::create_dir(&empty).unwrap();
    let refused = it.app.strings.refusal(&Refusal::NoLibrary);
    let is_refused = || {
        it.app.wait_for(&refused);
        it.app.wait_for(&it.app.say("welcome.description"));
        assert!(!it.app.texts().contains(&it.app.say("working")));
        assert!(!it.asks());
    };

    let held = HeldUp::at(&it, "albums.cbor");
    it.choose();
    it.wait_unasked_for(&it.app.say("working"));
    it.app.window.choose(empty.clone(), Intent::Open);
    is_refused();
    // The library that nobody wants any more opens, and is let go without being shown.
    held.let_go();
    it.app.wait_until("the library is free", || {
        library::enter(&it.path(), Step::Unlock, PASSPHRASE).is_ok()
    });
    is_refused();

    // A place that the system does not mount is refused without a look at it.
    let held = it.store.state();
    it.choose();
    it.wait_unasked_for(&it.say("asking"));
    let phone = gio::File::for_uri("mtp://phone/DCIM");
    it.app.window.choose_folder(&phone, Intent::Open);
    is_refused();
    drop(held);

    let other = it.scratch.path().join("Other");
    drop(make_library(&other));
    it.app.window.choose(other, Intent::Open);
    it.is_asked();
    it.app.window.choose(empty, Intent::Open);
    is_refused();
    it.choose();
    it.wait_unasked_for(&it.app.photos(0));
}

/// The key store has the key that fits, and the keys are locked anew before it is used.
#[gtk4::test]
fn a_key_that_fits_no_more_when_the_library_opens_is_offered_to_be_replaced() {
    use adw::prelude::PreferencesRowExt as _;
    let it = Remembering::start();
    it.remember();
    let other = it.scratch.path().join("Other");
    drop(make_library(&other));
    // Read after the key was tried, and before the account is.
    let held = HeldUp::at(&it, "version.cbor");
    it.choose();
    it.wait_unasked_for(&it.app.say("working"));
    let account = it.path().join(".library/account.cbor");
    let kept = std::fs::read(&account).unwrap();
    std::fs::copy(other.join(".library/account.cbor"), &account).unwrap();
    held.let_go();

    let offer = it.is_asked().expect("it is offered");
    assert_eq!(offer.title(), it.say("replace"));
    assert!(it.app.texts().contains(&it.say("outdated")));
    assert!(!offer.is_active());
    std::fs::write(&account, kept).unwrap();
    it.app.unlock_with(PASSPHRASE);
    it.app.wait_for(&it.app.photos(0));
}

/// The first page and no other, while a key opens the library fast or not at all.
#[gtk4::test]
fn a_library_that_no_passphrase_opens_says_so_on_the_first_page() {
    let it = Remembering::start();
    it.remember();
    let other = library::enter(&it.path(), Step::Unlock, PASSPHRASE).expect("nobody holds it");
    let in_use = it.app.strings.refusal(&Refusal::InUseHere);
    it.choose();
    it.wait_unasked_for(&in_use);
    it.app.wait_for(&it.app.say("welcome.description"));

    // Also from the page that waits.
    let held = it.store.state();
    it.choose();
    it.wait_unasked_for(&it.say("asking"));
    drop(held);
    it.wait_unasked_for(&in_use);
    it.app.wait_until("the first page alone", || {
        !it.app.texts().contains(&it.app.say("working"))
    });
    drop(other);
    it.choose();
    it.wait_unasked_for(&it.app.photos(0));
}

/// The app with a list of the libraries that were opened, on a computer with a key store.
fn with_a_list() -> (Remembering, Recent) {
    let it = Remembering::start();
    let recent = Recent::new(it.scratch.path().join("recent.json"));
    it.app.window.list_libraries_in(Some(recent.clone()));
    (it, recent)
}

impl Remembering {
    /// The rows of the libraries that were opened before: each name, and what is below it.
    fn listed(&self) -> Vec<(String, String)> {
        use adw::prelude::{ActionRowExt as _, PreferencesRowExt as _};
        let rows = self.app.shown::<adw::ActionRow>().into_iter();
        let rows = rows.filter(|row| !row.is::<adw::SwitchRow>());
        rows.map(|row| {
            (
                row.title().into(),
                row.subtitle().unwrap_or_default().into(),
            )
        })
        .collect()
    }

    fn wait_for_list(&self, expected: &[(&str, &Path, Place)]) {
        let expected: Vec<_> = expected
            .iter()
            .map(|(name, path, place)| {
                let path = self.app.strings.opened_before(path, *place);
                ((*name).to_owned(), path)
            })
            .collect();
        self.app
            .wait_until(&format!("{expected:?}"), || self.listed() == expected);
    }

    fn open_listed(&self, name: &str) {
        adw::prelude::ActionRowExt::activate(&self.row(name));
    }

    fn row(&self, name: &str) -> adw::ActionRow {
        use adw::prelude::PreferencesRowExt as _;
        let mut rows = self.app.shown::<adw::ActionRow>().into_iter();
        let row = rows.find(|row| row.title() == name);
        row.expect("the library is listed")
    }

    fn choice(&self, key: &str) -> adw::SwitchRow {
        use adw::prelude::PreferencesRowExt as _;
        let title = self.app.strings.get(&format!("app.recent.{key}.title"));
        let mut rows = self.app.shown::<adw::SwitchRow>().into_iter();
        rows.find(|row| row.title() == title).expect("the switch")
    }
}

#[gtk4::test]
fn the_libraries_that_were_opened_are_on_the_first_page_and_one_click_opens_each() {
    let (it, recent) = with_a_list();
    let scratch = it.scratch.path().canonicalize().unwrap();
    assert!(
        it.app.shown::<adw::SwitchRow>().is_empty(),
        "none was opened"
    );
    it.remember();
    let photos = scratch.join("Photos");
    it.wait_for_list(&[("Photos", &photos, Place::Here)]);

    // One that is not remembered is listed too, and asks for its passphrase.
    let other = scratch.join("Other");
    drop(make_library(&other));
    it.app.window.choose(other.clone(), Intent::Open);
    it.app.unlock_with(PASSPHRASE);
    it.app.wait_for(&it.app.photos(0));
    it.close();
    it.wait_for_list(&[
        ("Other", &other, Place::Here),
        ("Photos", &photos, Place::Here),
    ]);
    it.open_listed("Photos");
    it.wait_unasked_for(&it.app.photos(0));
    it.close();
    it.wait_for_list(&[
        ("Photos", &photos, Place::Here),
        ("Other", &other, Place::Here),
    ]);
    it.open_listed("Other");
    assert!(it.is_asked().is_some());
    it.leave();

    // A moved one is found where it is opened, and is there once.
    let moved = scratch.join("Moved");
    std::fs::rename(&photos, &moved).unwrap();
    it.app.window.choose(moved.clone(), Intent::Open);
    it.wait_unasked_for(&it.app.photos(0));
    it.close();
    it.wait_for_list(&[
        ("Moved", &moved, Place::Here),
        ("Other", &other, Place::Here),
    ]);

    let remove = [("name", Value::Str("Other"))];
    it.app
        .press_named(&it.app.strings.with("app.recent.remove", &remove));
    it.wait_for_list(&[("Moved", &moved, Place::Here)]);
    it.app.press(&it.app.strings.get("app.recent.clear"));
    it.wait_for_list(&[]);
    assert!(recent.read().unwrap().libraries.is_empty());
    assert!(moved.exists() && other.exists(), "no library is touched");
}

/// Enter pressed twice, or a click on the library that opens at start.
#[gtk4::test]
fn a_listed_library_that_is_chosen_again_while_it_opens_opens_once() {
    let (it, _) = with_a_list();
    it.remember();
    it.app.wait_until("the list", || it.listed().len() == 1);
    let calls = it.store.state().calls;
    it.open_listed("Photos");
    it.open_listed("Photos");
    it.wait_unasked_for(&it.app.photos(0));
    let once = it.store.state().calls - calls;
    it.close();
    it.app.wait_until("the list", || it.listed().len() == 1);

    // Also when the first has the library's lock.
    let held = HeldUp::at(&it, "albums.cbor");
    let row = it.row("Photos");
    let calls = it.store.state().calls;
    adw::prelude::ActionRowExt::activate(&row);
    it.wait_unasked_for(&it.app.say("working"));
    adw::prelude::ActionRowExt::activate(&row);
    held.let_go();
    it.wait_unasked_for(&it.app.photos(0));
    assert_eq!(it.store.state().calls - calls, once);
}

#[gtk4::test]
fn a_listed_library_that_is_gone_or_replaced_says_so_and_opens_no_other() {
    let (it, _) = with_a_list();
    let scratch = it.scratch.path().canonicalize().unwrap();
    it.remember();
    let photos = scratch.join("Photos");
    let away = scratch.join("Unplugged");
    std::fs::rename(&photos, &away).unwrap();
    let name = "Photos".to_owned();
    it.app.wait_until("the list", || it.listed().len() == 1);
    it.open_listed("Photos");
    it.wait_unasked_for(
        &it.app
            .strings
            .refusal(&Refusal::Away { name: name.clone() }),
    );
    assert!(!photos.exists(), "no library is made");

    // Another is there, which this computer remembers too.
    let other = make_library(&photos);
    let id = other.id;
    drop(other);
    let key = Workspace::unlock_key(&photos, PASSPHRASE.as_bytes()).unwrap();
    it.store.add(id, key.as_bytes());
    let calls = it.store.state().calls;
    it.open_listed("Photos");
    it.wait_unasked_for(&it.app.strings.refusal(&Refusal::Another { name }));
    assert_eq!(it.store.state().calls, calls, "no key is looked for");
    assert!(!it.app.texts().contains(&it.app.photos(0)));

    // The list is looked at again when the page comes back.
    it.app.window.choose(away.clone(), Intent::Open);
    it.wait_unasked_for(&it.app.photos(0));
    it.close();
    it.wait_for_list(&[("Unplugged", &away, Place::Here)]);
}

#[gtk4::test]
fn the_last_library_opens_at_start_only_when_that_is_chosen() {
    let (it, recent) = with_a_list();
    let scratch = it.scratch.path().canonicalize().unwrap();
    it.remember();
    let photos = scratch.join("Photos");
    it.wait_for_list(&[("Photos", &photos, Place::Here)]);
    let choice = it.choice("open_last");
    assert!(!choice.is_active(), "it is off until it is chosen");
    choice.set_active(true);
    it.app.wait_until("the choice is kept", || {
        recent.read().is_ok_and(|list| list.opens_last)
    });

    // As `main` starts it: with a key that opens it, and after that was forgotten.
    it.app.window.open_last();
    it.wait_unasked_for(&it.app.photos(0));
    it.forget();
    it.app.wait_for(&it.named("forgotten"));
    it.close();
    it.app.window.open_last();
    assert!(it.is_asked().is_some());
    it.leave();

    // Its disk is away: that is said, and everything else can be done.
    std::fs::rename(&photos, scratch.join("Unplugged")).unwrap();
    it.app.window.open_last();
    let name = "Photos".to_owned();
    it.wait_unasked_for(&it.app.strings.refusal(&Refusal::Away { name }));
    it.app.window.list_libraries_in(Some(recent.clone()));
    it.wait_for_list(&[("Photos", &photos, Place::NotHere)]);
    assert!(it.app.button(&it.app.say("open")).is_sensitive());

    // Without a list there is no last library, and it can be kept again.
    it.choice("keep").set_active(false);
    it.wait_for_list(&[]);
    assert_eq!(recent.to_open(), None);
    it.choice("keep").set_active(true);
    it.app.wait_until("a list is kept", || {
        recent.read().is_ok_and(|list| list.keeps)
    });
}

#[gtk4::test]
fn a_list_that_cannot_be_read_is_told_and_can_be_cleared() {
    let (it, recent) = with_a_list();
    let file = it.scratch.path().join("recent.json");
    std::fs::write(&file, "no list").unwrap();
    it.app.window.list_libraries_in(Some(recent.clone()));
    let clear = it.app.strings.get("app.recent.clear");
    it.app.wait_for(&clear);
    let detail = recent.read().unwrap_err().to_string();
    let detail = [("detail", Value::Str(&detail))];
    let told = it.app.strings.with("app.recent.failed", &detail);
    assert!(it.app.texts().contains(&told), "{:?}", it.app.texts());
    it.app.press(&clear);
    it.app.wait_until("nothing is told any more", || {
        !it.app.texts().contains(&told)
    });
    assert!(recent.read().is_ok());
}

#[gtk4::test]
fn a_change_of_the_list_that_is_not_kept_is_told_and_what_is_kept_is_shown() {
    let (it, recent) = with_a_list();
    it.remember();
    it.app.wait_until("the list", || it.listed().len() == 1);
    let before = recent.read().unwrap();
    // It is read still, and nobody gets a turn to write it.
    let turn = it.scratch.path().join("recent.lock");
    std::fs::remove_file(&turn).unwrap();
    std::fs::create_dir(&turn).unwrap();
    let why = std::fs::File::create(&turn).unwrap_err().to_string();
    let told = [("detail", Value::Str(&why))];
    let told = it.app.strings.with("app.recent.failed", &told);

    let remove = [("name", Value::Str("Photos"))];
    let remove = it.app.strings.with("app.recent.remove", &remove);
    let clear = it.app.strings.get("app.recent.clear");
    let changes: [&dyn Fn(); 4] = [
        &|| it.choice("open_last").set_active(true),
        &|| it.choice("keep").set_active(false),
        &|| it.app.press_named(&remove),
        &|| it.app.press(&clear),
    ];
    for change in changes {
        let row = it.row("Photos");
        change();
        it.app.wait_until("the list is read again", || {
            it.listed().len() == 1 && it.row("Photos") != row
        });
        it.app.wait_for(&told);
        assert!(!it.choice("open_last").is_active());
        assert!(it.choice("keep").is_active());
        assert_eq!(recent.read().unwrap(), before);
    }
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
    let only_here = app.strings.get("app.timeline.only_here");
    app.wait_for(&only_here);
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
    assert!(!app.texts().contains(&only_here));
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
    let is_large = |width: i32| (picture.width(), picture.height()) == (width, width / 2);
    app.wait_until("its own pixels", || is_large(2000));
    let icon = app.icon("app.viewer.zoom_actual");
    app.wait_until("the button that says so", || !icon.is_sensitive());
    app.key(Key::plus);
    app.wait_until("a step closer", || is_large(3000));
    app.press_icon("app.viewer.zoom_out");
    app.wait_until("a step back", || is_large(2000));
    app.key_with(Key::_0, ModifierType::CONTROL_MASK);
    app.wait_until("the whole photo", || picture.width() <= 1100);
    // The next photo is shown whole, whatever this one was.
    app.key(Key::plus);
    app.wait_until("a step closer", || picture.width() > 1100);
    app.key(Key::Right);
    app.wait_for(&app.strings.position(1, 3));
    app.wait_until("the whole of the next one", || {
        picture.width() <= 1100 && !app.icon("app.viewer.zoom_out").is_sensitive()
    });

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
    app.key(Key::Left);
    app.wait_for(&app.strings.position(1, 3));
    app.wait_until("the whole photo", || {
        app.icon("app.viewer.zoom_in").is_sensitive() && picture.width() <= 1100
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
    let is_wide = |from: i32, to: i32| (from..=to).contains(&picture.width());
    // Once it is asked for the original's pixels, the picture for the window was read as well.
    app.key_with(Key::_1, ModifierType::CONTROL_MASK);
    let reason = app.strings.unreadable(&Unreadable::NotHere);
    app.wait_for(&reason);
    app.wait_for_picture(256, 128);
    app.wait_until("the thumbnail that fills the window", || is_wide(600, 1100));
    assert!(app.icon("app.viewer.zoom_in").is_sensitive());
    assert!(!app.icon("app.viewer.zoom_out").is_sensitive());

    // Its thumbnail can be looked at closer all the same.
    app.key(Key::plus);
    app.wait_until("a step closer", || is_wide(1101, 2000));

    // The next one is no larger than it is, which is its own pixels.
    app.key(Key::Right);
    app.wait_until("the small photo", || {
        app.pictures().contains(&(300, 150)) && is_wide(300, 300)
    });
    assert!(!app.texts().contains(&reason));
    app.wait_until("nothing to go back from", || {
        !app.icon("app.viewer.zoom_out").is_sensitive()
            && !app.icon("app.viewer.zoom_actual").is_sensitive()
    });
    app.key(Key::Left);
    app.wait_for_picture(256, 128);
    app.wait_until("the thumbnail that fills the window", || is_wide(600, 1100));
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
        app.shown::<gtk4::GridView>().is_empty() && app.has_keys_in_photo()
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
    app.wait_for(&app.strings.get("app.culling.review.title"));
    app.wait_for(&app.photos(3));
    let all = app.strings.get("app.timeline.level.all");
    app.wait_for(&app.strings.review(&all));
    app.wait_for(&app.strings.sweep_these(3));
    app.selection().select_item(1, true);
    app.key(Key::u);
    app.key_with(Key::BackSpace, CONTROL);
    let question = app.strings.sweep(2);
    app.wait_for(&question);
    app.press(&app.strings.get("common.cancel"));
    app.wait_until("no question", || !app.texts().contains(&question));
    app.press(&app.strings.sweep_these(2));
    app.wait_for(&question);
    app.press(&app.strings.get("app.culling.sweep.confirm"));
    app.wait_for(&app.strings.swept(2));
    // Back to the photos, of which the filter from before is shown.
    assert!(app.escape());
    app.wait_for(
        &[
            app.photos(2),
            app.strings.get("app.search.filter.media.photo"),
        ]
        .join(" · "),
    );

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
    app.wait_for(&app.strings.get("app.culling.review.empty"));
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
    let path = with_many(scratch.path());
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

/// By their tooltips. What a screen reader is told of them is in `tests/accessibility.rs`.
#[gtk4::test]
fn every_verb_has_a_button_with_its_name_on_both_pages() {
    let scratch = TempDir::new().unwrap();
    let path = with_a_stack(scratch.path());
    let app = App::open(&path);
    app.wait_for(&app.photos(4));
    let check = || {
        let verbs = [Verb::Pick, Verb::Neutral, Verb::Reject, Verb::Undo];
        let mut names: Vec<String> = verbs.map(|verb| app.strings.verb(verb)).into();
        names.push(app.strings.get("app.culling.action.review"));
        names.push(app.strings.show_versions(2));
        for name in names {
            let mut buttons = app.shown::<gtk4::Button>().into_iter();
            let button = buttons.find(|b| b.tooltip_text().as_deref() == Some(&name));
            let button = button.unwrap_or_else(|| panic!("no {name:?}"));
            let role = gtk4::AccessibleRole::Button;
            assert!(gtk4::test_accessible_has_role(&button, role), "{name:?}");
            // It says so too, and not only when it is pointed at.
            let content = button.child().and_downcast::<adw::ButtonContent>();
            assert_eq!(content.expect("a text").label(), name);
        }
    };
    // Only a photo with versions offers to show them.
    let versions = app.strings.show_versions(2);
    assert!(!app.texts().contains(&versions));
    app.selection().select_item(2, true);
    app.wait_for(&versions);
    check();
    app.grid().emit_by_name::<()>("activate", &[&2u32]);
    app.wait_until("the page", || app.shown::<gtk4::GridView>().is_empty());
    check();

    app.key_with(Key::question, CONTROL);
    let mut windows = gtk4::Window::list_toplevels().into_iter();
    let list = windows.find_map(|window| window.downcast::<gtk4::ShortcutsWindow>().ok());
    list.expect("the list of the keys").close();
}

// ── The way back ─────────────────────────────────────────────────────────────

impl App {
    /// Press a key where only the window answers it, as when nothing else took it.
    fn key_of_window(&self, key: Key, held: ModifierType) -> bool {
        let code: u32 = key.into_glib();
        keys_of(self.window.upcast_ref())
            .into_iter()
            .any(|keys| keys.emit_by_name::<bool>("key-pressed", &[&code, &code, &held]))
    }

    /// Press Escape. Whether there was a level to go back to.
    fn escape(&self) -> bool {
        self.key_of_window(Key::Escape, ModifierType::empty())
    }

    /// Whether the widget with the keys is a `T` or in one.
    fn has_keys_in<T: IsA<gtk4::Widget>>(&self) -> bool {
        let focus = gtk4::prelude::GtkWindowExt::focus(&self.window);
        let mut above = std::iter::successors(focus, WidgetExt::parent);
        above.any(|widget| widget.is::<T>())
    }

    /// Whether the keys go to what a screen reader calls the photo.
    fn has_keys_in_photo(&self) -> bool {
        let focus = gtk4::prelude::GtkWindowExt::focus(&self.window);
        focus.is_some_and(|focus| focus.accessible_role() == gtk4::AccessibleRole::Img)
    }

    fn open_photo(&self, at: u32) {
        self.grid().emit_by_name::<()>("activate", &[&at]);
        self.wait_until("the page", || self.shown::<gtk4::GridView>().is_empty());
    }
}

/// The keys have to be somewhere on the page, or no key does anything there: also where there is no
/// picture.
#[gtk4::test]
fn a_photo_a_video_and_a_damaged_file_have_the_keys_and_lead_back() {
    let scratch = TempDir::new().unwrap();
    let path = filled(
        scratch.path(),
        &["one.png", "clip.mp4", "bad.heic"],
        write_photo,
    );
    let app = App::open(&path);
    app.wait_for(&app.photos(3));
    app.wait_until("the keys in the grid", || {
        app.has_keys_in::<gtk4::GridView>()
    });
    assert!(!app.escape(), "this is the first level");
    for at in 0..3 {
        app.open_photo(at);
        app.wait_until("the keys on the page", || app.has_keys_in_photo());
        app.wait_for(&app.strings.position(at as usize, 3));
        if at.is_multiple_of(2) {
            assert!(app.escape());
        } else {
            app.press_icon("app.viewer.back");
        }
        app.wait_until("the keys in the grid", || {
            app.has_keys_in::<gtk4::GridView>()
        });
        app.wait_for(&app.strings.position(at as usize, 3));
    }
    // Stepped to, they keep them as well.
    app.open_photo(0);
    for at in [1, 2] {
        app.key(Key::Right);
        app.wait_for(&app.strings.position(at, 3));
        app.wait_until("the reason", || app.has_keys_in_photo());
    }
    assert!(app.escape());
}

#[gtk4::test]
fn escape_leaves_the_rejects_for_the_photos_as_they_were() {
    let scratch = TempDir::new().unwrap();
    let names = ["one.png", "two.png", "three.png", "clip.mp4"];
    let path = filled(scratch.path(), &names, write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(4));
    app.key(Key::x);
    app.filter("app.culling.filter.type", 1);
    let photos = [
        app.photos(3),
        app.strings.get("app.search.filter.media.photo"),
    ]
    .join(" · ");
    app.wait_for(&photos);
    app.selection().select_item(1, true);
    app.selection().select_item(2, false);
    app.wait_for(&app.strings.selected(2));

    let title = app.strings.get("app.culling.review.title");
    for leave in ["escape", "button"] {
        app.key_with(Key::BackSpace, CONTROL);
        app.wait_for(&title);
        app.wait_for(&app.photos(1));
        app.wait_for(&app.strings.position(0, 1));
        if leave == "escape" {
            assert!(app.escape());
        } else {
            app.press_icon("app.viewer.back");
        }
        app.wait_for(&photos);
        assert!(!app.texts().contains(&title));
        app.wait_for(&app.strings.selected(2));
        assert!(app.selection().is_selected(1) && app.selection().is_selected(2));
    }
    // Then the selection goes, and after that there is nothing to leave.
    assert!(app.escape());
    app.wait_until("one photo", || app.selection().selection().size() == 1);
    assert!(!app.escape());

    // A list that is chosen from there has the filter of before, and not the rejects alone.
    app.key_with(Key::BackSpace, CONTROL);
    app.wait_for(&title);
    app.choose_list(&app.strings.get("app.timeline.level.all"));
    app.wait_for(&photos);
    assert!(!app.escape(), "it was chosen, so it is the first level");
}

#[gtk4::test]
fn escape_leaves_a_search_for_the_list_it_was_made_in() {
    let scratch = TempDir::new().unwrap();
    let path = filled(
        scratch.path(),
        &["one.png", "two.png", "three.png"],
        write_photo,
    );
    let app = App::open(&path);
    app.wait_for(&app.photos(3));
    app.selection().select_item(2, true);
    app.wait_for(&app.strings.position(2, 3));
    app.search("one");
    app.wait_for(&app.photos(1));
    app.search("two");
    app.wait_for(&app.strings.position(0, 1));
    app.key(Key::x);
    app.key_with(Key::BackSpace, CONTROL);
    app.wait_for(&app.strings.get("app.culling.review.title"));
    let field = app.shown::<gtk4::SearchEntry>().remove(0);
    assert_eq!(field.text(), "");
    assert!(app.escape());
    app.wait_for("two");
    assert_eq!(field.text(), "two");
    field.emit_by_name::<()>("stop-search", &[]);
    app.wait_for(&app.strings.position(2, 3));
    app.wait_until("the keys in the grid", || {
        app.has_keys_in::<gtk4::GridView>()
    });
    assert_eq!(field.text(), "");
    // The field tells of its change a moment later, which must not lead anywhere else.
    app.selection().select_item(1, true);
    let was_heard = std::rc::Rc::new(std::cell::Cell::new(false));
    glib::timeout_add_local_once(Duration::from_millis(500), {
        let was_heard = std::rc::Rc::clone(&was_heard);
        move || was_heard.set(true)
    });
    app.wait_until("a moment", || was_heard.get());
    app.wait_for(&app.strings.position(1, 3));
}

#[gtk4::test]
fn an_undo_on_the_page_of_a_reject_names_the_list_it_leads_to() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png", "two.png"], write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(2));
    app.key(Key::p);
    app.key(Key::x);
    app.key_with(Key::BackSpace, CONTROL);
    let rejects = app.strings.get("app.culling.review.title");
    app.wait_for(&rejects);
    app.open_photo(0);
    app.wait_until("the page's title", || app.texts().contains(&rejects));
    // The reject is in this list, and the pick before it is not.
    app.key_with(Key::z, CONTROL);
    app.key_with(Key::z, CONTROL);
    app.wait_for(&app.strings.position(0, 2));
    app.wait_until("the other title", || !app.texts().contains(&rejects));
}

/// A search from the rejects of a search takes the place of that search.
#[gtk4::test]
fn an_emptied_search_from_the_rejects_of_a_search_leads_to_the_list() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png", "two.png"], write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(2));
    app.search("one");
    app.wait_for(&app.photos(1));
    app.key(Key::x);
    app.key_with(Key::BackSpace, CONTROL);
    app.wait_for(&app.strings.get("app.culling.review.title"));
    app.search("two");
    app.wait_for("two");
    let field = app.shown::<gtk4::SearchEntry>().remove(0);
    field.set_text("");
    app.wait_for(&app.photos(2));
    assert_eq!(field.text(), "");
    assert!(!app.escape());
}

#[gtk4::test]
fn the_menu_and_a_key_close_the_library_from_every_page() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png"], write_photo);
    for way in ["key", "action"] {
        let app = App::open(&path);
        app.wait_for(&app.photos(1));
        if way == "key" {
            app.open_photo(0);
            assert!(app.key_of_window(Key::w, CONTROL));
        } else {
            gtk4::prelude::WidgetExt::activate_action(&app.window, "win.close-library", None)
                .expect("the action");
        }
        app.wait_for(&app.say("welcome.description"));
        drop(library::enter(&path, Step::Unlock, PASSPHRASE).expect("nobody holds it"));
        // Without a library there is nothing to close but the window.
        assert!(app.key_of_window(Key::w, CONTROL));
        assert!(!app.window.is_visible());
    }
}

#[gtk4::test]
fn the_details_are_beside_a_photo_and_a_video_until_they_are_hidden() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png", "clip.mp4"], write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(2));
    app.open_photo(0);
    assert!(!app.texts().contains(&"one.png".to_owned()));
    app.key(Key::i);
    app.wait_for("one.png");
    app.wait_for("2000 × 1000");
    app.wait_for(&app.strings.get("app.viewer.details.none"));
    app.key(Key::Right);
    app.wait_for("clip.mp4");
    app.wait_for("video/mp4");
    assert!(!app.texts().contains(&"one.png".to_owned()));
    // They stay open for the next photo that is opened.
    assert!(app.escape());
    app.wait_until("the grid", || !app.shown::<gtk4::GridView>().is_empty());
    app.open_photo(0);
    app.wait_for("one.png");
    app.key(Key::i);
    app.wait_until("no details", || {
        !app.texts().contains(&"one.png".to_owned())
    });
}

#[gtk4::test]
fn the_window_can_be_as_narrow_as_a_phone() {
    let scratch = TempDir::new().unwrap();
    let path = with_a_stack(scratch.path());
    let app = App::open(&path);
    app.wait_for(&app.photos(4));
    app.window.set_default_size(360, 640);
    app.wait_until("a narrow window", || app.window.width() == 360);
    app.open_photo(2);
    app.wait_for(&app.strings.show_versions(2));
    assert_eq!(app.window.width(), 360);
    app.key(Key::i);
    app.wait_for("three.png");
    assert_eq!(app.window.width(), 360);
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
    let open = app.strings.get("app.viewer.player.open");
    assert!(!app.texts().contains(&open));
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

/// A folder of `count` pictures, which take a moment each to import.
fn pictures_in(folder: &Path, count: usize) {
    std::fs::create_dir_all(folder).expect("a folder");
    for at in 0..count {
        // Each of another colour, because two files of one content are one photo.
        let shade = |x: u32, y: u32| image::Rgb([(x % 251) as u8, (y % 241) as u8, at as u8]);
        image::RgbImage::from_fn(2000, 1000, shade)
            .save(folder.join(format!("{at:02}.png")))
            .expect("a picture");
    }
}

impl App {
    fn import_say(&self, key: &str) -> String {
        self.strings.get(&format!("app.import_folders.{key}"))
    }

    /// Whether a sentence of the report ends with this count.
    fn reports(&self, key: &str) -> Option<usize> {
        let key = format!("app.import_folders.count.{key}");
        let before = self.strings.with(&key, &[("count", Value::Str(""))]);
        let mut counts = self.texts().into_iter();
        counts.find_map(|text| text.strip_prefix(&before)?.parse().ok())
    }

    /// Wait until the first files of the import that was just started are in the library.
    fn wait_for_first_files(&self) {
        // Files that are only read are counted before, behind other words.
        let importing = self.strings.get("app.progress.importing");
        self.wait_until("the first files", || {
            self.texts().iter().any(|text| {
                let count = text.strip_prefix(&importing);
                let count = count.and_then(|rest| rest.strip_prefix(" · "));
                let done = count.and_then(|count| count.split(' ').next()?.parse::<u32>().ok());
                done.is_some_and(|done| done > 0)
            })
        });
    }
}

#[gtk4::test]
fn photos_are_flagged_while_an_import_runs_which_is_stopped_and_continued() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png", "two.png"], write_photo);
    let new = scratch.path().join("new");
    pictures_in(&new, 24);
    let app = App::open(&path);
    app.wait_for(&app.photos(2));

    app.press(&app.import_say("open"));
    app.wait_for(&app.import_say("description"));
    assert!(!app.button(&app.import_say("start")).is_sensitive());
    app.window.import([new]);
    app.press(&app.import_say("start"));
    app.wait_for_first_files();

    // Back to the photos, which are culled as ever. What is new is not among them yet.
    let stop = app.strings.get("app.import.run.cancel");
    app.button(&stop);
    app.pages().pop();
    app.wait_for(&app.photos(2));
    app.wait_for_flag(CullFlag::Neutral, 0);
    app.key(Key::p);
    app.wait_for_saved();
    app.wait_for(&app.strings.position(1, 2));
    app.press(&app.import_say("show_new"));
    app.wait_until("more photos", || {
        !app.texts().contains(&app.photos(2)) && app.signs("object-select-symbolic") <= 1
    });

    // The import still runs, and stops after a file.
    app.press(&app.import_say("open"));
    app.wait_until("the import's page", || app.texts().contains(&stop));
    app.press(&stop);
    app.wait_for(&app.strings.get("app.import.run.cancelled.title"));
    app.wait_until("its report", || app.reports("imported").is_some());
    let first = app.reports("imported").unwrap();
    let rest = app.reports("not_reached").expect("some are left");
    assert_eq!(first + rest, 24);

    app.press(&app.strings.get("app.import.scan.continue"));
    app.wait_until("the rest", || app.reports("imported") == Some(rest));
    assert_eq!(app.reports("duplicates"), Some(first));
    assert_eq!(app.reports("by_file"), Some(rest), "they have no date");
    app.window.close();
    assert_eq!(stored(&path, &["one"]), [(CullFlag::Pick, 0, false)]);
}

#[gtk4::test]
fn an_import_whose_source_disappears_says_so_and_goes_on_when_it_is_back() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Library");
    drop(make_library(&path));
    let (new, away) = (scratch.path().join("share"), scratch.path().join("away"));
    pictures_in(&new, 10);
    let app = App::open(&path);
    app.window.import([new.clone()]);
    app.wait_for(&app.import_say("description"));
    app.press(&app.import_say("start"));
    // Before all is read, which is ahead of the photo that is imported. The library's own tests take a
    // source away at each step (`a_source_that_disappears_stops_the_run_and_the_next_goes_on`).
    std::fs::rename(&new, &away).unwrap();
    let gone = new.display().to_string();
    let gone = [("path", Value::Str(&gone))];
    let gone = app
        .strings
        .with("app.import_folders.stopped.source_gone", &gone);
    // The file at which it went away may follow.
    app.wait_until(&gone, || {
        app.texts().iter().any(|shown| shown.starts_with(&gone))
    });
    let first = app.reports("imported").unwrap_or_default();
    assert!(first < 10, "{first}");

    std::fs::rename(&away, &new).unwrap();
    app.press(&app.strings.get("app.import.scan.continue"));
    app.wait_for(&app.strings.get("app.import.run.done.title"));
    app.wait_until("the rest", || app.reports("imported") == Some(10 - first));
    // A library without photos shows them as they come, and the rest when it is asked.
    app.pages().pop();
    app.wait_until("every photo", || {
        let show_new = app.import_say("show_new");
        let buttons = app.shown::<gtk4::Button>().into_iter();
        let mut buttons = buttons.filter(|b| b.label().as_deref() == Some(&show_new));
        if let Some(button) = buttons.next() {
            button.emit_clicked();
        }
        app.texts().contains(&app.photos(10))
    });
}

/// Pipeline S12, in the window: by a check and by an import, with each of the two answers.
#[gtk4::test]
fn an_export_among_the_folders_is_asked_about_before_anything_is_imported() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Library");
    drop(make_library(&path));
    let new = scratch.path().join("new");
    std::fs::create_dir_all(new.join("Takeout/Trip")).unwrap();
    write_photo(&new.join("own.png"));
    write_photo(&new.join("Takeout/Trip/a.png"));
    let record = r#"{"photoTakenTime":{"timestamp":"1000000000"}}"#;
    std::fs::write(new.join("Takeout/Trip/a.png.json"), record).unwrap();
    let app = App::open(&path);
    app.window.import([new.clone()]);
    app.wait_for(&app.import_say("description"));

    let folder = new.join("Takeout").display().to_string();
    app.press(&app.import_say("check.action"));
    app.wait_until("the question", asked_in(&app, &folder));
    app.press(&app.import_say("export.leave_out"));
    app.press(&app.import_say("start"));
    app.wait_until("the photo beside it", || app.reports("imported") == Some(1));

    // Named by itself, it is asked about again, and is imported at the user's word.
    let app = {
        app.window.close();
        App::open(&path)
    };
    app.wait_for(&app.photos(1));
    app.window.import([new.join("Takeout")]);
    app.wait_for(&app.import_say("description"));
    app.press(&app.import_say("start"));
    app.wait_until("the question", asked_in(&app, &folder));
    assert_eq!(app.reports("imported"), None);
    app.press(&app.import_say("export.as_files"));
    // The photo, and its record as a file like any other.
    app.wait_until("both files", || app.reports("imported") == Some(2));
}

fn asked_in<'a>(app: &'a App, folder: &'a str) -> impl Fn() -> bool + 'a {
    let is_it = move |text: &String| text.contains(folder) && text.contains("--provider takeout");
    move || app.texts().iter().any(is_it)
}

#[gtk4::test]
fn a_check_says_what_it_does_at_once_and_is_left_at_once() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Library");
    drop(make_library(&path));
    let new = scratch.path().join("new");
    std::fs::create_dir_all(&new).unwrap();
    write_photo(&new.join("one.png"));
    let app = App::open(&path);
    app.window.import([new]);
    app.wait_for(&app.import_say("description"));

    // Its end cannot have been heard yet, but it may be past its first step.
    app.press(&app.import_say("check.action"));
    let steps = [
        "app.import_folders.planning",
        "app.progress.pairing",
        "app.import_folders.check.running",
        "app.progress.dating",
    ];
    let steps = steps.map(|key| app.strings.get(key));
    let texts = app.texts();
    let is_a_step = |text: &String| steps.iter().any(|step| text.starts_with(step));
    assert!(texts.iter().any(is_a_step), "it says nothing: {texts:?}");
    app.press(&app.import_say("check.stop"));
    assert!(app.button(&app.import_say("check.action")).is_sensitive());

    // The next one is not taken for the one that was left.
    app.press(&app.import_say("check.action"));
    app.wait_for(&app.import_say("by_type"));
    app.wait_for(&app.import_say("description"));
}

#[gtk4::test]
fn a_check_shows_what_an_import_would_do_and_what_it_should_leave_out() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Library");
    drop(make_library(&path));
    let new = scratch.path().join("new");
    std::fs::create_dir_all(new.join("Trip")).unwrap();
    for name in ["loose.png", "Trip/a.png", "Trip/clip.mov"] {
        write_photo(&new.join(name));
    }
    let app = App::open(&path);
    app.window.import([new]);
    app.wait_for(&app.import_say("description"));
    let switches = app.shown::<adw::SwitchRow>();
    switches[0].set_active(true);
    let flags = &app.shown::<adw::ComboRow>()[0];
    {
        use adw::prelude::ComboRowExt as _;
        flags.set_selected(1);
    }
    app.press(&app.import_say("check.action"));
    app.wait_for(&app.import_say("by_type"));
    let album = app.strings.with(
        "app.import_folders.album.new",
        &[("name", Value::Str("Trip"))],
    );
    app.wait_for(&album);

    // The videos are left out by a button beside them, and what was found is of another choice.
    let rows = app.shown::<adw::ActionRow>().into_iter();
    let mut rows = rows.filter(|row| {
        use adw::prelude::PreferencesRowExt as _;
        row.title() == "mov"
    });
    fn button_in(widget: &gtk4::Widget) -> Option<gtk4::Button> {
        let parts = std::iter::successors(widget.first_child(), WidgetExt::next_sibling);
        parts.into_iter().find_map(|part| {
            let button = part.clone().downcast().ok();
            button.or_else(|| button_in(&part))
        })
    }
    let row = rows.next().expect("the videos");
    button_in(row.upcast_ref())
        .expect("a button")
        .emit_clicked();
    app.wait_for(&app.import_say("check.stale"));

    // A pattern that is none is told, and starts nothing.
    app.type_in(&app.import_say("exclude.field"), "a[");
    app.press(&app.import_say("start"));
    app.wait_until("why not", || {
        let bad = app.import_say("exclude.bad");
        let bad = bad.split('{').next().unwrap_or_default().to_owned();
        app.texts().iter().any(|text| text.starts_with(&bad))
    });
    app.type_in(&app.import_say("exclude.field"), "loose.*");
    app.press(&app.import_say("start"));
    app.wait_for(&app.strings.get("app.import.run.done.title"));
    app.wait_until("its report", || app.reports("imported") == Some(1));
    assert_eq!(app.reports("excluded"), Some(2));
    app.window.close();
    let opened = library::enter(&path, Step::Unlock, PASSPHRASE).expect("nobody holds it");
    let held = change(&opened, |ws| {
        let id = ws.asset_ids()[0];
        let albums = ws.photo_albums(&id);
        let album = albums.first().and_then(|id| ws.album_name(id));
        (ws.cull_flag(&id), album.map(str::to_owned))
    });
    assert_eq!(held, (CullFlag::Pick, Some("Trip".to_owned())));
}

#[gtk4::test]
fn a_damaged_video_is_listed_and_stays_until_it_is_asked_for() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Library");
    drop(make_library(&path));
    let new = scratch.path().join("new");
    std::fs::create_dir_all(&new).unwrap();
    write_photo(&new.join("one.png"));
    // Its data goes on for 40,000 bytes, by what it says of itself.
    let mut video = b"\0\0\0\x10ftypisom\0\0\0\0\0\0\x9C\x48mdat".to_vec();
    video.resize(30_000, 7);
    std::fs::write(new.join("cut.mp4"), video).unwrap();
    let cut = new.join("cut.mp4").display().to_string();
    let app = App::open(&path);
    app.window.import([new]);
    app.wait_for(&app.import_say("description"));
    let is_listed = || {
        let texts = app.texts();
        let times = texts.iter().filter(|text| **text == cut).count();
        texts.contains(&app.import_say("damaged.alone")) && times == 1
    };

    app.press(&app.import_say("check.action"));
    app.wait_until("it in the check", is_listed);
    app.press(&app.import_say("start"));
    app.wait_for(&app.strings.get("app.import.run.done.title"));
    app.wait_until("it in the report", is_listed);
    assert_eq!(app.reports("imported"), Some(1));
    assert_eq!(app.reports("left_damaged"), Some(1));

    let title = app.import_say("damaged.title");
    let switches = app.shown::<adw::SwitchRow>().into_iter();
    let mut switches = switches.filter(|row| {
        use adw::prelude::PreferencesRowExt as _;
        row.title() == title
    });
    switches.next().expect("the switch").set_active(true);
    app.press(&app.import_say("start"));
    app.wait_until("it is imported", || {
        app.reports("imported") == Some(1) && app.reports("duplicates") == Some(1)
    });
    assert!(!is_listed());
}

#[gtk4::test]
fn a_window_that_is_closed_during_an_import_finishes_its_file() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Library");
    drop(make_library(&path));
    let new = scratch.path().join("new");
    pictures_in(&new, 30);
    let app = App::open(&path);
    app.window.import([new]);
    app.wait_for(&app.import_say("description"));
    app.press(&app.import_say("start"));
    app.wait_for_first_files();
    app.window.close();
    assert!(!app.window.is_visible());
    app.wait_until("the library is free", || {
        library::enter(&path, Step::Unlock, PASSPHRASE).is_ok()
    });
    let opened = library::enter(&path, Step::Unlock, PASSPHRASE).expect("nobody holds it");
    let held = change(&opened, |ws| ws.asset_ids().len());
    assert!((1..30).contains(&held), "{held}");
}

impl App {
    fn edit_say(&self, key: &str) -> String {
        self.strings.get(&format!("app.edit_folder.{key}"))
    }

    /// A sentence of the summary, or the text of a button, with its number.
    fn edit_count(&self, key: &str, count: i64) -> String {
        let count = [("count", Value::Int(count))];
        self.strings.with(&format!("app.edit_folder.{key}"), &count)
    }
}

#[gtk4::test]
fn photos_go_to_an_edit_folder_and_what_was_made_of_them_comes_back() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png", "two.png"], write_photo);
    let edits = scratch.path().join("edits");
    let memory = Memory::new(scratch.path().join("edit-folders.json"));
    let app = App::open_with(&path, Some(memory.clone()));
    app.wait_for(&app.photos(2));

    app.press(&app.edit_say("open"));
    app.wait_for(&app.edit_say("folder.none"));
    let send = app.edit_count("send.shown", 2);
    assert!(!app.button(&send).is_sensitive());
    assert!(!app.button(&app.edit_say("collect")).is_sensitive());
    app.window.edit_in(edits.clone());
    app.wait_for(&edits.display().to_string());
    app.press(&send);
    app.wait_for(&app.edit_count("count.sent", 4));
    assert!(edits.join("one.png").is_file() && edits.join("two.xmp").is_file());

    // Another program makes a picture of the first, and the user puts another file there.
    write_photo(&edits.join("one_DxO.png"));
    write_photo(&edits.join("holiday.png"));
    app.press(&app.edit_say("check"));
    app.wait_for(&app.edit_say("taken.check"));
    for text in ["one_DxO.png", "holiday.png", &app.edit_say("why.no_photo")] {
        assert!(app.texts().iter().any(|shown| shown == text), "{text}");
    }
    app.press(&app.edit_say("collect"));
    app.wait_for(&app.edit_say("taken.collect"));
    assert!(app.texts().contains(&app.edit_count("count.pictures", 1)));
    assert!(
        app.texts()
            .contains(&app.edit_count("count.not_collected", 1))
    );

    // The other one is still out, and the list of those is a list like any other.
    app.press(&app.edit_say("out.show"));
    app.wait_for(&app.edit_say("out.title"));
    app.wait_for(&app.photos(1));
    app.press(&app.edit_say("open"));
    app.wait_for(&app.edit_count("send.selected", 1));
    app.press(&app.edit_count("send.selected", 1));
    app.wait_for(&app.edit_count("count.already_there", 1));
    app.window.close();

    let opened = library::enter(&path, Step::Unlock, PASSPHRASE).expect("nobody holds it");
    let stacked = change(&opened, |ws| {
        let id = photo(ws, "one");
        let held = ws.asset(&id).expect("a photo");
        held.sidecar.stack_membership.get().is_some()
    });
    assert!(stacked);
    drop(opened);
    let app = App::open_with(&path, Some(memory));
    app.press(&app.edit_say("open"));
    app.wait_for(&edits.display().to_string());
}

/// The record is written last: what came in before that failed is offered all the same.
#[gtk4::test]
fn pictures_of_a_collect_that_failed_can_be_shown() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png"], write_photo);
    let edits = scratch.path().join("edits");
    let app = App::open(&path);
    app.wait_for(&app.photos(1));
    app.press(&app.edit_say("open"));
    app.window.edit_in(edits.clone());
    app.press(&app.edit_count("send.shown", 1));
    app.wait_for(&app.edit_count("count.sent", 2));
    write_photo(&edits.join("one_DxO.png"));
    std::fs::create_dir_all(edits.join(".capsule-edit.json.tmp/full")).unwrap();
    app.press(&app.edit_say("collect"));
    app.pages().pop();
    let show_new = app.import_say("show_new");
    app.wait_until("the button", || {
        let buttons = app.shown::<gtk4::Button>().into_iter();
        let mut labels = buttons.filter_map(|button| button.label());
        labels.any(|label| label.as_str() == show_new)
    });
    app.window.close();
}

#[gtk4::test]
fn a_collect_is_stopped_and_a_window_that_is_closed_ends_one() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png"], write_photo);
    let edits = scratch.path().join("edits");
    let app = App::open(&path);
    app.wait_for(&app.photos(1));
    app.press(&app.edit_say("open"));
    app.window.edit_in(edits.clone());
    // Nothing was sent there.
    app.press(&app.edit_say("collect"));
    app.wait_for(&app.edit_say("refused.no_record"));
    app.press(&app.edit_count("send.shown", 1));
    app.wait_for(&app.edit_count("count.sent", 2));

    // It watches the new file for a while, in which it is stopped.
    write_photo(&edits.join("one_DxO.png"));
    app.press(&app.edit_say("collect"));
    app.press(&app.edit_say("stop"));
    app.wait_for(&app.edit_say("stopped"));
    app.press(&app.edit_say("collect"));
    app.window.close();
    assert!(!app.window.is_visible());
    app.wait_until("the library is free", || {
        library::enter(&path, Step::Unlock, PASSPHRASE).is_ok()
    });
    let opened = library::enter(&path, Step::Unlock, PASSPHRASE).expect("nobody holds it");
    assert_eq!(change(&opened, |ws| ws.asset_ids().len()), 1);
}
