//! The app's window on a display that is no screen (`mise run test-desktop`), used as a person does:
//! what is on it is read, a passphrase is typed, and a button is pressed.
//!
//! The folder chooser alone is left out. It is a window of the desktop, not of the app.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use capsule_desktop::library::{self, Intent, Refusal, Step};
use capsule_desktop::link::{self, Account, Linker, Status};
use capsule_desktop::strings::Strings;
use capsule_desktop::window::Window;
use capsule_e2e::Server;
use capsule_i18n::Value;
use gtk4::glib;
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
        let late = Rc::new(Cell::new(false));
        let timer = glib::timeout_add_local_once(Duration::from_secs(60), {
            let late = Rc::clone(&late);
            move || late.set(true)
        });
        while !self.texts().iter().any(|shown| shown == text) {
            assert!(!late.get(), "no {text:?} in {:?}", self.texts());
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
}

/// Make a library at `path` without the app's window.
fn make(path: &Path) -> library::Opened {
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
    let held = make(&path);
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
    drop(make(&path));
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
    let opened = make(&path);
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
