//! The app's window: choose a folder, give the passphrase, see the library, and link it to a server.
//!
//! A window shows one library, and its photos are drawn by `gallery`. The passphrase is hardened and
//! the disk is read on a thread of the pool, so the window answers while a library opens. The window
//! owns the open library, and lets it go when it is closed.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use capsule_app::edit_folder::{Memory, Told};
use capsule_app::remember::NotOpened;
use capsule_app::session::Event;
use capsule_i18n::Value;
use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{Align, gdk, gio, glib};
use libadwaita as adw;
use libadwaita::prelude::*;
use tokio::sync::mpsc::UnboundedReceiver;
use uuid::Uuid;
use zeroize::Zeroizing;

use self::edit_folder::Editor;
use self::gallery::{CLOSE, Gallery, labelled, name, name_parts};
use self::import::Importer;
use self::previews::Maker;
use crate::library::{self, Intent, Opened, Refusal, Step};
use crate::link::Linker;
use crate::remember::{Found, Keys, Offer, Question};
use crate::strings::Strings;

/// The product's name, which is the same in every language (`verbatim` in `locales/glossary.json`).
const NAME: &str = "Capsule";

/// The tags of the pages, in the order they are met.
const WELCOME: &str = "welcome";
const PASSPHRASE: &str = "passphrase";
const LIBRARY: &str = "library";

/// How long something may take before the user is told that it does.
const SOON: Duration = Duration::from_millis(500);

mod edit_folder;
mod gallery;
mod import;
mod link;
mod previews;
mod recent;

mod imp {
    use std::cell::{Cell, OnceCell, RefCell};
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::Arc;

    use adw::subclass::prelude::*;
    use capsule_app::edit_folder::Memory;
    use capsule_app::recent::Recent;
    use capsule_app::session::Session;
    use gtk4::{self as gtk, glib};
    use libadwaita as adw;
    use uuid::Uuid;

    use crate::link::{Hold, Linker};
    use crate::remember::Keys;
    use crate::strings::Strings;

    #[derive(Debug, Default)]
    pub struct Window {
        pub(super) strings: OnceCell<Strings>,
        pub(super) pages: adw::NavigationView,
        /// Over the pages: what there is to say after the user went on.
        pub(super) toasts: adw::ToastOverlay,
        /// Those that are shown, held so that it goes on telling of new ones.
        pub(super) toasts_shown: OnceCell<gtk::gio::ListModel>,
        /// The newest trouble that was told there.
        pub(super) trouble: RefCell<Option<adw::Toast>>,
        /// Why nothing was opened, on the first page.
        pub(super) notice: OnceCell<gtk::Label>,
        /// What the page holds that waits for the key store or for the library, while it is shown.
        pub(super) waiting: RefCell<Option<super::Waiting>>,
        /// The list of the libraries that were opened. `None` where the system has no place for it.
        pub(super) recent: RefCell<Option<Recent>>,
        /// What the first page shows of it.
        pub(super) opened_before: OnceCell<gtk::Box>,
        /// Counts the readings of it. Only the last is shown.
        pub(super) reading: Cell<u64>,
        /// What the passphrase page holds, while it is shown.
        pub(super) form: RefCell<Option<super::Form>>,
        /// The key store. `None` where nothing is remembered and nothing is said of it.
        pub(super) keys: RefCell<Option<Keys>>,
        /// Counts what the user did about opening a library. An answer of the key store to what was
        /// asked before comes too late.
        pub(super) turn: Cell<u64>,
        /// The folder that was chosen, until its library is open, is refused or needs its passphrase.
        pub(super) chosen: RefCell<Option<PathBuf>>,
        /// The library is opening with what the key store had.
        pub(super) is_opening: Cell<bool>,
        /// What the open library is remembered by.
        pub(super) library: Cell<Option<Uuid>>,
        /// The open library. The gallery's reader has the other handle, until it lets go.
        pub(super) session: RefCell<Option<Arc<Session>>>,
        /// Shows its photos.
        pub(super) gallery: RefCell<Option<Rc<super::gallery::Gallery>>>,
        /// Imports into it.
        pub(super) importer: RefCell<Option<Rc<super::import::Importer>>>,
        /// Sends photos out of it to be edited, and collects them.
        pub(super) editor: RefCell<Option<Rc<super::edit_folder::Editor>>>,
        /// Makes the previews that it does not have.
        pub(super) maker: RefCell<Option<Rc<super::previews::Maker>>>,
        /// Which edit folder each library had. `None` where the system has no place to note that.
        pub(super) edit_folders: RefCell<Option<Memory>>,
        /// The window is closed once the file that is being imported, sent or collected is.
        pub(super) is_closing: Cell<bool>,
        /// The library is being closed, and what was asked of it is still written.
        pub(super) is_letting_go: Cell<bool>,
        /// Has the gallery, the importer and the editor hear the session, and ends with it.
        pub(super) listening: RefCell<Option<glib::JoinHandle<()>>>,
        /// Where the open library is.
        pub(super) path: RefCell<PathBuf>,
        /// Links it to a server. `None` where the system has no place to note how far that got.
        pub(super) linker: RefCell<Option<Linker>>,
        /// What the library's page says of that.
        pub(super) link: OnceCell<gtk::Box>,
        /// What the page of a new account, or of its password, holds.
        pub(super) account: RefCell<Option<super::link::AccountForm>>,
        /// What the page of the recovery key holds, the key included.
        pub(super) key: RefCell<Option<super::link::KeyForm>>,
        /// Lets a server be waited for.
        pub(super) hold: RefCell<Option<Hold>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Window {
        const NAME: &'static str = "CapsuleWindow";
        type Type = super::Window;
        type ParentType = adw::ApplicationWindow;
    }

    impl ObjectImpl for Window {}
    impl WidgetImpl for Window {
        fn map(&self) {
            // Asked for again before it was closed.
            self.is_closing.set(false);
            self.parent_map();
        }
    }

    impl WindowImpl for Window {
        fn close_request(&self) -> glib::Propagation {
            if self.is_letting_go.get() {
                // The program ends with its last window, and what is not written yet with it. Goes on
                // when the library is closed.
                self.is_closing.set(true);
                gtk::prelude::WidgetExt::set_visible(&*self.obj(), false);
                return glib::Propagation::Stop;
            }
            if self.obj().is_busy() {
                // A file can be large and its disk slow, and nobody wants to look at that. Goes on when
                // the import, or the edit folder, is over.
                self.obj().end_work();
                self.is_closing.set(true);
                gtk::prelude::WidgetExt::set_visible(&*self.obj(), false);
                return glib::Propagation::Stop;
            }
            self.obj().next_turn();
            // Waits until what was asked of the library is on disk, for no server and no picture.
            drop(self.hold.take());
            drop(self.obj().let_gallery_go());
            drop(self.session.take());
            tracing::debug!("window closed");
            self.parent_close_request()
        }
    }

    impl ApplicationWindowImpl for Window {}
    impl AdwApplicationWindowImpl for Window {}
}

glib::wrapper! {
    /// A window of the app.
    pub struct Window(ObjectSubclass<imp::Window>)
        @extends adw::ApplicationWindow, gtk4::ApplicationWindow, gtk4::Window, gtk4::Widget,
        @implements gio::ActionGroup, gio::ActionMap, gtk4::Accessible, gtk4::Buildable,
            gtk4::ConstraintTarget, gtk4::Native, gtk4::Root, gtk4::ShortcutManager;
}

impl Window {
    /// A window with the first page, speaking `strings`.
    #[must_use]
    pub fn new(strings: Strings) -> Self {
        let window: Self = glib::Object::builder()
            .property("title", NAME)
            .property("default-width", 1100)
            .property("default-height", 720)
            .build();
        let pages = &window.imp().pages;
        window.imp().strings.get_or_init(|| strings);
        window.link_with(Linker::of_this_user());
        window.note_edit_folders_in(Memory::of_this_user());
        // Added and not pushed, so it is there to come back to.
        pages.add(&window.welcome());
        window.answer_actions();
        window.answer_keys();
        // Whoever goes back leaves no passphrase behind.
        pages.connect_popped(glib::clone!(
            #[weak]
            window,
            move |_, page| {
                window.imp().form.take();
                // Nor is the key store waited for any more.
                if window.imp().waiting.take().is_some() {
                    window.next_turn();
                }
                window.forget_link_pages();
                let gallery = window.imp().gallery.borrow().clone();
                if let Some(gallery) = gallery {
                    gallery.left(page);
                }
                if let Some(importer) = &*window.imp().importer.borrow() {
                    importer.left(page);
                }
                if let Some(editor) = &*window.imp().editor.borrow() {
                    editor.left(page);
                }
            }
        ));
        let toasts = &window.imp().toasts;
        toasts.set_child(Some(pages));
        let shown = window
            .imp()
            .toasts_shown
            .get_or_init(|| toasts.observe_children());
        have_toasts_told(shown, window.strings().get("common.close"));
        adw::prelude::AdwApplicationWindowExt::set_content(&window, Some(toasts));
        window
    }

    /// What the menu and the keys ask of the window.
    fn answer_actions(&self) {
        let action = |name: &str, answer: fn(&Self)| {
            let action = gio::SimpleAction::new(name, None);
            action.set_enabled(false);
            action.connect_activate(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_, _| answer(&window)
            ));
            self.add_action(&action);
        };
        action("import", |window| window.import([]));
        action("keys", |window| {
            if let Some(gallery) = &*window.imp().gallery.borrow() {
                gallery.show_keys();
            }
        });
        action("close-library", Self::close_library);
        action("forget", Self::ask_to_forget);
    }

    /// Whether there is a library that they can be asked of.
    fn enable_actions(&self, is_open: bool) {
        for name in ["import", "keys", "close-library"] {
            self.enable_action(name, is_open);
        }
    }

    fn enable_action(&self, name: &str, is_enabled: bool) {
        let action = self.lookup_action(name);
        if let Some(action) = action.and_downcast::<gio::SimpleAction>() {
            action.set_enabled(is_enabled);
        }
    }

    /// Escape goes back one level from wherever the keys are, and Ctrl+W closes the library, or the
    /// window when none is open.
    fn answer_keys(&self) {
        let keys = gtk4::EventControllerKey::new();
        keys.connect_key_pressed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, held| {
                let held = held & gtk4::accelerator_get_default_mod_mask();
                // A question is answered first, by itself.
                if window.visible_dialog().is_some() {
                    return glib::Propagation::Proceed;
                }
                // Nothing leads anywhere until the library is closed.
                if window.imp().is_letting_go.get() {
                    return glib::Propagation::Stop;
                }
                let is_answered = if (key, held) == (gdk::Key::Escape, gdk::ModifierType::empty()) {
                    window.go_back()
                } else if gtk4::accelerator_parse(CLOSE) == Some((key.to_lower(), held)) {
                    if window.imp().session.borrow().is_some() {
                        window.close_library();
                    } else {
                        window.close();
                    }
                    true
                } else {
                    false
                };
                if is_answered {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
        ));
        self.add_controller(keys);
        // What had the keys was hidden or went away. Without another they would go nowhere.
        self.connect_focus_widget_notify(|window| {
            if GtkWindowExt::focus(window).is_none() {
                glib::idle_add_local_once(glib::clone!(
                    #[weak]
                    window,
                    move || window.give_keys()
                ));
            }
        });
    }

    /// Have the keys go to the photos when nothing has them.
    fn give_keys(&self) {
        let is_free = GtkWindowExt::focus(self).is_none() && self.visible_dialog().is_none();
        let gallery = self.imp().gallery.borrow().clone();
        if let Some(gallery) = gallery.filter(|_| is_free) {
            gallery.take_keys();
        }
    }

    /// Go back one level. False on the first one.
    fn go_back(&self) -> bool {
        let pages = &self.imp().pages;
        let Some(page) = pages.visible_page() else {
            return false;
        };
        if page.tag().as_deref() == Some(LIBRARY) {
            let gallery = self.imp().gallery.borrow().clone();
            return gallery.is_some_and(|gallery| gallery.back());
        }
        page.can_pop() && pages.pop()
    }

    /// Tell something that is good to know, for a moment.
    fn tell(&self, text: &str) {
        let toast = adw::Toast::builder().title(text).use_markup(false).build();
        self.imp().toasts.add_toast(toast);
    }

    /// Tell what went wrong until the user has read it. It takes the place of the trouble before it.
    fn tell_trouble(&self, text: &str) {
        let toast = adw::Toast::builder()
            .title(text)
            .use_markup(false)
            .timeout(0)
            .priority(adw::ToastPriority::High)
            .build();
        if let Some(before) = self.imp().trouble.replace(Some(toast.clone())) {
            before.dismiss();
        }
        self.imp().toasts.add_toast(toast);
    }

    /// [`choose`](Self::choose) `folder`, as the folder chooser or the command line gives it.
    pub fn choose_folder(&self, folder: &gio::File, intent: Intent) {
        if let Some(path) = folder.path() {
            self.choose(path, intent);
        } else {
            // A place that the system does not mount, such as a phone.
            tracing::warn!(uri = %folder.uri(), "not a local folder");
            self.give_up(&Refusal::NoLibrary);
        }
    }

    /// Do `intent` with the folder at `path`: open the library that this computer remembers, ask for the
    /// passphrase, or say why not.
    pub fn choose(&self, path: PathBuf, intent: Intent) {
        let folder = path.clone();
        self.choose_by(path, move || library::next_step(&folder, intent));
    }

    /// [`choose`](Self::choose) the library at `path`, with what `look` says has to be asked.
    ///
    /// Nothing is begun again for the folder that is opening: the library is locked until that has
    /// ended, and would be refused as in use.
    fn choose_by(
        &self,
        path: PathBuf,
        look: impl FnOnce() -> Result<Step, Refusal> + Send + 'static,
    ) {
        if self.imp().chosen.borrow().as_ref() == Some(&path) {
            tracing::debug!("the library that is chosen is opening already");
            return;
        }
        let turn = self.turn_from_first_page();
        self.imp().chosen.replace(Some(path.clone()));
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let step = off_thread(look).await;
                if window.imp().turn.get() != turn {
                    return;
                }
                window.say(None);
                match step {
                    Ok(Step::Unlock) => window.open_remembered(path, turn).await,
                    Ok(step) => {
                        window.next_turn();
                        window.show_form(&window.passphrase(path, step));
                    }
                    Err(refusal) => window.give_up(&refusal),
                }
            }
        ));
    }

    /// Whatever was asked of a key store before is not waited for any more.
    fn next_turn(&self) -> u64 {
        let turn = self.imp().turn.get() + 1;
        self.imp().turn.set(turn);
        self.imp().is_opening.set(false);
        self.imp().chosen.take();
        turn
    }

    /// [`next_turn`](Self::next_turn) from the first page: what waits or asks for a passphrase on behalf
    /// of the choice before is taken down. It can have come up behind the folder chooser.
    fn turn_from_first_page(&self) -> u64 {
        let turn = self.next_turn();
        let is_waiting = self.imp().waiting.take().is_some();
        let is_asking = self.imp().form.take().is_some();
        if is_waiting || is_asking {
            self.imp().pages.replace_with_tags(&[WELCOME]);
        }
        turn
    }

    /// Open the library at `path` with what this computer remembers of it. Its passphrase is asked for
    /// when the key store has answered and that did not open it.
    async fn open_remembered(&self, path: PathBuf, turn: u64) {
        let keys = self.imp().keys.borrow().clone();
        let Some(keys) = keys else {
            self.next_turn();
            self.ask_for_passphrase(path, &Question::default());
            return;
        };
        self.wait_soon(path.clone(), turn);
        let folder = path.clone();
        let found = off_thread(move || Ok(keys.find(&folder))).await;
        if self.imp().turn.get() != turn {
            return;
        }
        let question = match found {
            Ok(Found::Key(key)) => {
                self.imp().is_opening.set(true);
                if let Some(waiting) = &*self.imp().waiting.borrow() {
                    waiting.put(true);
                }
                let folder = path.clone();
                let entered = off_thread(move || library::enter(&folder, Step::Unlock, &key)).await;
                if self.imp().turn.get() != turn {
                    // Nobody wants it any more, and closing it can take a moment.
                    let _ = off_thread(move || {
                        drop(entered);
                        Ok(())
                    })
                    .await;
                    return;
                }
                match entered.and_then(|opened| self.show_library(opened)) {
                    Ok(()) => {
                        self.next_turn();
                        // It is, also where the note of it was lost.
                        self.enable_action("forget", true);
                        return;
                    }
                    // Its keys were locked anew since the key was tried.
                    Err(Refusal::WrongPassphrase) => Question {
                        why: Some(NotOpened::DoesNotFit),
                        offer: Some(Offer::Replace),
                    },
                    Err(refusal) => return self.give_up(&refusal),
                }
            }
            Ok(Found::Nothing(question)) => question,
            Ok(Found::Unreadable(refusal)) => return self.give_up(&refusal),
            // The question crashed, which is in the log, and the passphrase opens the library still.
            Err(_) => Question::default(),
        };
        self.next_turn();
        self.ask_for_passphrase(path, &question);
    }

    /// Say on the first page why a library does not open, whatever passphrase is given.
    fn give_up(&self, refusal: &Refusal) {
        self.turn_from_first_page();
        self.say(Some(refusal));
    }

    /// Ask for the passphrase of the library at `path`, and say why with `question`.
    fn ask_for_passphrase(&self, path: PathBuf, question: &Question) {
        let page = self.passphrase(path, Step::Unlock);
        if let Some(form) = &*self.imp().form.borrow() {
            form.put(question, self.strings());
        }
        self.show_form(&page);
    }

    /// Show the page that asks for a passphrase, in place of the one that waits.
    fn show_form(&self, page: &adw::NavigationPage) {
        let pages = &self.imp().pages;
        let is_waiting = self.imp().waiting.take().is_some();
        match pages.find_page(WELCOME).filter(|_| is_waiting) {
            Some(welcome) => pages.replace(&[welcome, page.clone()]),
            None => pages.push(page),
        }
    }

    /// Show what is waited for when the library at `path` is not open [`SOON`], and nobody asked for
    /// something else since `turn`.
    fn wait_soon(&self, path: PathBuf, turn: u64) {
        glib::timeout_add_local_once(
            SOON,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move || {
                    if window.imp().turn.get() == turn {
                        let waiting = window.waiting(path);
                        waiting.put(window.imp().is_opening.get());
                        let page = waiting.page.clone();
                        window.imp().waiting.replace(Some(waiting));
                        window.imp().pages.push(&page);
                    }
                }
            ),
        );
    }

    /// The page that waits for the library at `path`. It asks for nothing.
    fn waiting(&self, path: PathBuf) -> Waiting {
        let strings = self.strings();
        let name = library::name_of(&path);
        let title = strings.with(
            "app.open_library.wait.title",
            &[("name", Value::Str(&name))],
        );
        let body = column();
        let asking = spinner(&strings.get("app.remember.asking"));
        body.append(&asking);
        let opening = spinner(&strings.get("app.open_library.working"));
        body.append(&opening);
        let instead = pill(&strings.get("app.remember.instead"));
        instead.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                window.next_turn();
                window.ask_for_passphrase(path.clone(), &Question::default());
            }
        ));
        body.append(&instead);
        // Without a tag, because it can be asked for again while it slides away.
        let back = strings.get("common.back");
        Waiting {
            page: page(Some(&back), None, &title, &narrow(&body)),
            asking,
            opening,
            instead,
        }
    }

    /// Have this computer remember the open library, which `passphrase` has opened, and say how that
    /// went.
    async fn remember(&self, passphrase: Zeroizing<String>) {
        let keys = self.imp().keys.borrow().clone();
        let Some((keys, id)) = keys.zip(self.imp().library.get()) else {
            return;
        };
        // Forgotten meanwhile, it would be stored after that.
        self.enable_action("forget", false);
        let path = self.imp().path.borrow().clone();
        let name = library::name_of(&path);
        let kept = off_thread(move || Ok(keys.keep(id, &path, &passphrase))).await;
        self.offer_to_forget(id);
        let Ok(done) = kept else {
            return;
        };
        let told = self.strings().remembered(&name, &done);
        if done.is_ok() {
            self.tell(&told);
        } else {
            self.tell_trouble(&told);
        }
    }

    /// Have the menu offer to forget the library `id` where that is remembered and still open.
    fn offer_to_forget(&self, id: Uuid) {
        if self.imp().library.get() == Some(id) {
            let keys = self.imp().keys.borrow();
            let is_noted = keys.as_ref().is_some_and(|keys| keys.is_noted(id));
            self.enable_action("forget", is_noted);
        }
    }

    /// Forget the open library on this computer, when the user means it.
    fn ask_to_forget(&self) {
        let keys = self.imp().keys.borrow().clone();
        let Some((keys, id)) = keys.zip(self.imp().library.get()) else {
            return;
        };
        let name = library::name_of(&self.imp().path.borrow());
        let strings = self.strings();
        let title = strings.with("app.remember.forget.title", &[("name", Value::Str(&name))]);
        let answered = glib::clone!(
            #[weak(rename_to = window)]
            self,
            move || {
                glib::spawn_future_local(async move {
                    let forgotten = off_thread(move || Ok(keys.forget(id))).await;
                    let Ok(done) = forgotten else {
                        return;
                    };
                    let told = window.strings().forgotten(&name, &done);
                    if done.is_ok() {
                        window.tell(&told);
                        window.offer_to_forget(id);
                    } else {
                        window.tell_trouble(&told);
                    }
                });
            }
        );
        ask(
            self,
            strings,
            &title,
            "app.remember.forget.message",
            (
                "app.remember.forget.confirm",
                adw::ResponseAppearance::Suggested,
            ),
            answered,
        );
    }

    fn strings(&self) -> &Strings {
        // Set before the first page is made.
        self.imp()
            .strings
            .get_or_init(|| Strings::for_languages::<&str>([]))
    }

    /// Say on the first page why nothing was opened, or take that away.
    fn say(&self, refusal: Option<&Refusal>) {
        let text = refusal.map(|refusal| self.strings().refusal(refusal));
        if let Some(notice) = self.imp().notice.get() {
            show_notice(notice, text.as_deref());
        }
    }

    fn welcome(&self) -> adw::NavigationPage {
        let strings = self.strings();
        let open = pill(&strings.get("app.open_library.open"));
        open.add_css_class("suggested-action");
        let create = pill(&strings.get("app.open_library.create"));
        for (button, intent) in [(&open, Intent::Open), (&create, Intent::Create)] {
            button.connect_clicked(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_| window.ask_for_folder(intent)
            ));
        }
        let notice = self.imp().notice.get_or_init(notice);

        let body = column();
        body.append(&open);
        body.append(&create);
        body.append(notice);
        body.append(self.imp().opened_before.get_or_init(column));
        let status = adw::StatusPage::builder()
            .title(NAME)
            .description(strings.get("app.open_library.welcome.description"))
            .child(&narrow(&body))
            .build();
        let page = page(None, Some(WELCOME), NAME, &status);
        // What was opened and which disks are there can have changed.
        page.connect_showing(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.show_opened_before()
        ));
        page
    }

    fn ask_for_folder(&self, intent: Intent) {
        let title = self.strings().get(match intent {
            Intent::Open => "app.open_library.choose.open",
            Intent::Create => "app.open_library.choose.create",
        });
        let dialog = gtk4::FileDialog::builder().title(title).modal(true).build();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                match dialog.select_folder_future(Some(&window)).await {
                    Ok(folder) => window.choose_folder(&folder, intent),
                    Err(error) if error.matches(gtk4::DialogError::Dismissed) => {}
                    Err(error) => {
                        tracing::error!(%error, "the folder chooser failed");
                        window.say(Some(&Refusal::Other(error.to_string())));
                    }
                }
            }
        ));
    }

    /// The page that asks for the passphrase of the library at `path`.
    fn passphrase(&self, path: PathBuf, step: Step) -> adw::NavigationPage {
        let strings = self.strings();
        let is_new = step != Step::Unlock;
        let (title, description, action) = if is_new {
            ("new.title", "new.description", "new.action")
        } else {
            ("unlock.title", "unlock.description", "unlock.action")
        };
        let own = |key: &str| format!("app.open_library.{key}");
        let title = strings.get(&own(title));
        let name = library::name_of(&path);
        let description = strings.with(&own(description), &[("name", Value::Str(&name))]);

        let body = column();
        body.append(&paragraph(&description));
        if is_new {
            body.append(&paragraph(&strings.get("app.open_library.new.warning")));
        }
        let first = field(&strings.get("app.open_library.passphrase.field"));
        let second = is_new.then(|| field(&strings.get("app.open_library.passphrase.repeat")));
        let list = boxed_list();
        list.update_property(&[gtk4::accessible::Property::Label(&title)]);
        list.append(&first);
        if let Some(second) = &second {
            list.append(second);
        }
        let offer = adw::SwitchRow::builder()
            .subtitle(strings.get("app.remember.cost"))
            .visible(false)
            .build();
        list.append(&offer);
        body.append(&list);
        let notice = notice();
        body.append(&notice);
        let submit = pill(&strings.get(&own(action)));
        submit.add_css_class("suggested-action");
        submit.set_sensitive(false);
        body.append(&submit);
        let working = spinner(&strings.get("app.open_library.working"));
        body.append(&working);

        let page = page(
            Some(&strings.get("common.back")),
            Some(PASSPHRASE),
            &title,
            &narrow(&body),
        );
        let form = Form {
            page: page.clone(),
            path,
            step,
            first,
            second,
            offer,
            notice,
            submit,
            working,
        };
        self.connect(&form);
        self.imp().form.replace(Some(form));
        page
    }

    /// Make the passphrase page answer. The window holds the form, and what the form's widgets call
    /// holds neither.
    fn connect(&self, form: &Form) {
        for field in form.fields() {
            field.connect_changed(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_| {
                    if let Some(form) = &*window.imp().form.borrow() {
                        form.edited();
                    }
                }
            ));
        }
        // Enter goes to the next field, and in the last one it is the button.
        if let Some(second) = &form.second {
            form.first.connect_entry_activated(glib::clone!(
                #[weak]
                second,
                move |_| {
                    second.grab_focus();
                }
            ));
        }
        let last = form.second.as_ref().unwrap_or(&form.first);
        last.connect_entry_activated(glib::clone!(
            #[weak(rename_to = submit)]
            form.submit,
            move |_| submit.emit_clicked()
        ));
        form.submit.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.submit()
        ));
        form.page.connect_shown(glib::clone!(
            #[weak(rename_to = first)]
            form.first,
            move |_| {
                first.grab_focus();
            }
        ));
    }

    /// Try the passphrase that was typed.
    fn submit(&self) {
        let Some(form) = self.imp().form.borrow().clone() else {
            return;
        };
        // Also reached by the Enter key, which does not ask whether the button is there to press.
        if !form.submit.is_sensitive() {
            return;
        }
        let passphrase = form.first.passphrase();
        if let Some(second) = &form.second
            && second.passphrase() != passphrase
        {
            let different = self.strings().get("app.open_library.new.mismatch");
            show_notice(&form.notice, Some(&different));
            second.grab_focus();
            return;
        }
        form.set_working(true);
        let to_remember = form.wants_to_remember().then(|| passphrase.clone());
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let (path, asked) = (form.path.clone(), form.step);
                let entered =
                    off_thread(move || library::enter(&path, asked, passphrase.as_str())).await;
                form.set_working(false);
                match entered.and_then(|opened| window.show_library(opened)) {
                    Ok(()) => {
                        if let Some(passphrase) = to_remember {
                            window.remember(passphrase).await;
                        }
                    }
                    Err(refusal) => {
                        show_notice(&form.notice, Some(&window.strings().refusal(&refusal)));
                        form.first.grab_focus();
                    }
                }
            }
        ));
    }

    fn show_library(&self, opened: Opened) -> Result<(), Refusal> {
        let name = library::name_of(&opened.path);

        let importer = Importer::new(self);
        let body = column();
        body.append(&importer.side);
        let memory = self.imp().edit_folders.borrow().clone();
        let editor = Editor::new(self, &opened.path, memory);
        body.append(&editor.side);
        let maker = Maker::new(self);
        body.append(&maker.side);
        let link = self.imp().link.get_or_init(column);
        // It is still on the page of the library that was open before.
        link.unparent();
        body.append(link);
        let session = Arc::new(opened.session);
        let gallery = Gallery::new(self, &name, &session, opened.shelves, &body)?;
        let listening = listen(self, &gallery, &importer, &editor, &maker, opened.events);
        self.imp().listening.replace(Some(listening));
        let page = adw::NavigationPage::new(&gallery.view, &name);
        page.set_tag(Some(LIBRARY));
        page.connect_shown(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.give_keys()
        ));

        self.imp().path.replace(opened.path);
        self.imp().session.replace(Some(session));
        self.imp().gallery.replace(Some(gallery));
        self.imp().importer.replace(Some(importer));
        self.imp().editor.replace(Some(editor));
        self.imp().maker.replace(Some(Rc::clone(&maker)));
        self.imp().form.take();
        self.imp().waiting.take();
        // Without the page that asked for the passphrase, so nothing leads back to it.
        self.imp().pages.replace(&[page]);
        self.enable_actions(true);
        self.imp().library.set(Some(opened.id));
        let keys = self.imp().keys.borrow();
        let is_noted = keys.as_ref().is_some_and(|keys| keys.is_noted(opened.id));
        self.enable_action("forget", is_noted);
        self.note_opened(opened.id);
        self.show_link_status();
        maker.begin();
        Ok(())
    }

    /// Ask for the folders to import, `folders` among them.
    ///
    /// Nothing happens while no library is open.
    pub fn import(&self, folders: impl IntoIterator<Item = PathBuf>) {
        let importer = self.imp().importer.borrow().clone();
        if let Some(importer) = importer {
            importer.add(folders);
            importer.show();
        }
    }

    /// Note the edit folder of each library in `memory`, and look there for that of a library that is
    /// opened.
    pub fn note_edit_folders_in(&self, memory: Option<Memory>) {
        self.imp().edit_folders.replace(memory);
    }

    /// Edit the photos of the open library in `folder`.
    ///
    /// Nothing happens while no library is open.
    pub fn edit_in(&self, folder: PathBuf) {
        if let Some(editor) = &*self.imp().editor.borrow() {
            editor.use_folder(folder);
        }
    }

    /// Remember libraries in `keys`, or offer nothing of that.
    pub fn remember_with(&self, keys: Option<Keys>) {
        self.imp().keys.replace(keys);
    }

    /// Whether a file is being imported, sent or collected, or a preview made.
    fn is_busy(&self) -> bool {
        let importer = self.imp().importer.borrow();
        let editor = self.imp().editor.borrow();
        importer
            .as_ref()
            .is_some_and(|importer| importer.is_writing())
            || editor.as_ref().is_some_and(|editor| editor.is_running())
            || self
                .imp()
                .session
                .borrow()
                .as_ref()
                .is_some_and(|session| session.is_reading_for_pictures())
    }

    /// Begin no other file.
    fn end_work(&self) {
        let (importer, editor) = (
            self.imp().importer.borrow().clone(),
            self.imp().editor.borrow().clone(),
        );
        if let Some(importer) = importer {
            importer.end();
        }
        if let Some(editor) = editor {
            editor.end();
        }
        let maker = self.imp().maker.borrow().clone();
        if let Some(maker) = maker {
            maker.end();
        }
    }

    /// Read no more pictures and begin no other file, so that the session is the library's only owner.
    /// The gallery is given to who wants to hear the session out.
    fn let_gallery_go(&self) -> Option<Rc<Gallery>> {
        self.end_work();
        drop(self.imp().importer.take());
        drop(self.imp().editor.take());
        drop(self.imp().maker.take());
        let gallery = self.imp().gallery.take();
        if let Some(gallery) = &gallery {
            gallery.let_go();
        }
        gallery
    }

    /// Let the library go, and show the first page once it is free to be opened again and what it did
    /// not save is told.
    fn close_library(&self) {
        self.enable_actions(false);
        self.enable_action("forget", false);
        self.imp().library.set(None);
        self.imp().is_letting_go.set(true);
        self.imp().pages.set_sensitive(false);
        let closing = adw::Toast::builder()
            .title(self.strings().get("app.open_library.closing"))
            .use_markup(false)
            .timeout(0)
            .build();
        // Most are closed at once, and then there is nothing to say.
        glib::timeout_add_local_once(
            SOON,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[strong]
                closing,
                move || {
                    if window.imp().is_letting_go.get() {
                        window.imp().toasts.add_toast(closing);
                    }
                }
            ),
        );
        drop(self.imp().hold.take());
        let gallery = self.let_gallery_go();
        let listening = self.imp().listening.take();
        let session = self.imp().session.take();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let closed = off_thread(move || {
                    drop(session);
                    Ok(())
                })
                .await;
                if let Some(listening) = listening {
                    // It ends with the session, which is over.
                    let _ = listening.await;
                }
                drop(gallery);
                closing.dismiss();
                window.imp().is_letting_go.set(false);
                window.imp().pages.set_sensitive(true);
                window.imp().pages.replace_with_tags(&[WELCOME]);
                if window.imp().is_closing.get() {
                    window.close();
                    return;
                }
                if closed.is_ok() {
                    let name = library::name_of(&window.imp().path.borrow());
                    let name = [("name", Value::Str(&name))];
                    let closed = window.strings().with("app.open_library.closed", &name);
                    window.tell(&closed);
                }
                window.say(closed.err().as_ref());
            }
        ));
    }
}

/// Ask `question` over `window`, with the string at `body` below it, and do `then` when the answer is
/// `yes`.
fn ask(
    window: &Window,
    strings: &Strings,
    question: &str,
    body: &str,
    (yes, appearance): (&str, adw::ResponseAppearance),
    then: impl FnOnce() + 'static,
) {
    const NO: &str = "no";
    const YES: &str = "yes";
    let body = strings.get(body);
    let dialog = adw::AlertDialog::new(Some(question), Some(&body));
    // An older libadwaita gives it none of the three.
    let told: &gtk4::Widget = dialog.upcast_ref();
    told.set_accessible_role(gtk4::AccessibleRole::AlertDialog);
    told.update_property(&[
        gtk4::accessible::Property::Label(question),
        gtk4::accessible::Property::Description(&body),
    ]);
    dialog.add_response(NO, &strings.get("common.cancel"));
    dialog.add_response(YES, &strings.get(yes));
    dialog.set_response_appearance(YES, appearance);
    dialog.set_default_response(Some(NO));
    dialog.set_close_response(NO);
    dialog.choose(
        Some(window),
        gio::Cancellable::NONE,
        move |answer: glib::GString| {
            if answer == YES {
                then();
            }
        },
    );
}

/// Pass on to the parts of the library's page what its session has to tell, until the session is over.
/// It holds them weakly: the gallery outlives its place in the window, to hear the session out.
fn listen(
    window: &Window,
    gallery: &Rc<Gallery>,
    importer: &Rc<Importer>,
    editor: &Rc<Editor>,
    maker: &Rc<Maker>,
    mut events: UnboundedReceiver<Event>,
) -> glib::JoinHandle<()> {
    let window = window.downgrade();
    let (gallery, importer) = (Rc::downgrade(gallery), Rc::downgrade(importer));
    let (editor, maker) = (Rc::downgrade(editor), Rc::downgrade(maker));
    glib::spawn_future_local(async move {
        while let Some(event) = events.recv().await {
            let (gallery, importer) = (gallery.upgrade(), importer.upgrade());
            let (editor, maker) = (editor.upgrade(), maker.upgrade());
            // Whatever runs now, another may start after it.
            let is_free = matches!(
                event,
                Event::ImportFinished { .. } | Event::EditFolder(Told::Done(_))
            );
            match event {
                Event::Ended => {
                    if let Some(gallery) = gallery {
                        gallery.hear(Event::Ended);
                    }
                    if let Some(importer) = importer {
                        importer.hear(Event::Ended);
                    }
                    if let Some(editor) = editor {
                        editor.lose_session();
                    }
                    if let Some(maker) = &maker {
                        maker.hear(Event::Ended);
                    }
                }
                Event::EditFolder(told) => {
                    if let Some(editor) = editor {
                        editor.hear(told);
                    }
                }
                Event::ImportPlanned(_)
                | Event::ImportProgress(_)
                | Event::ImportFinished { .. } => {
                    if let Some(importer) = importer {
                        importer.hear(event);
                    }
                }
                Event::PicturesProgress(_) | Event::PicturesMade { .. } => {
                    if let Some(maker) = &maker {
                        maker.hear(event);
                    }
                }
                Event::Saved { .. } | Event::NotSaved { .. } | Event::Swept { .. } => {
                    if let Some(gallery) = gallery {
                        gallery.hear(event);
                    }
                }
            }
            if is_free && let Some(maker) = maker {
                maker.begin();
            }
            if let Some(window) = window.upgrade()
                && window.imp().is_closing.get()
                && !window.is_busy()
            {
                window.close();
            }
        }
    })
}

/// The passphrase page's parts, and what it asks for.
#[derive(Debug, Clone)]
struct Form {
    page: adw::NavigationPage,
    path: PathBuf,
    step: Step,
    first: adw::PasswordEntryRow,
    second: Option<adw::PasswordEntryRow>,
    /// Whether this computer is to remember the library.
    offer: adw::SwitchRow,
    notice: gtk4::Label,
    submit: gtk4::Button,
    working: gtk4::Box,
}

/// The parts of the page that waits.
#[derive(Debug)]
struct Waiting {
    page: adw::NavigationPage,
    /// Shown while the key store is waited for.
    asking: gtk4::Box,
    /// Shown while the library opens.
    opening: gtk4::Box,
    /// Asks for the passphrase without the key store.
    instead: gtk4::Button,
}

impl Waiting {
    /// Say what is waited for: the library, or else the key store, whose answer need not be waited for.
    fn put(&self, is_opening: bool) {
        self.asking.set_visible(!is_opening);
        self.instead.set_visible(!is_opening);
        self.opening.set_visible(is_opening);
        self.page.set_can_pop(!is_opening);
    }
}

impl Form {
    fn fields(&self) -> impl Iterator<Item = &adw::PasswordEntryRow> {
        std::iter::once(&self.first).chain(&self.second)
    }

    /// Something was typed: what was said of the passphrase before is old.
    fn edited(&self) {
        show_notice(&self.notice, None);
        self.submit
            .set_sensitive(self.fields().all(|field| !field.text().is_empty()));
    }

    fn wants_to_remember(&self) -> bool {
        self.offer.is_visible() && self.offer.is_active()
    }

    /// Say why the passphrase is asked for, and offer what `question` has.
    fn put(&self, question: &Question, strings: &Strings) {
        let why = question.why.as_ref();
        show_notice(
            &self.notice,
            why.and_then(|why| strings.not_opened(why)).as_deref(),
        );
        if let Some(offer) = question.offer {
            let title = strings.get(match offer {
                Offer::Remember => "app.remember.offer",
                Offer::Replace => "app.remember.replace",
            });
            self.offer.set_title(&title);
            name_parts::<gtk4::Switch>(self.offer.upcast_ref(), &title);
        }
        self.offer.set_visible(question.offer.is_some());
    }

    /// Show that the library is opening. The page stays until the answer is here.
    fn set_working(&self, working: bool) {
        self.working.set_visible(working);
        self.submit.set_sensitive(!working);
        self.page.set_can_pop(!working);
        self.offer.set_sensitive(!working);
        for field in self.fields() {
            field.set_sensitive(!working);
        }
    }
}

/// Have a screen reader read each toast out, and call the button that takes it away `label`. A newer
/// libadwaita does the first by itself, and none does the second. A toast may wait for the one before
/// it, so it is met when it is shown.
fn have_toasts_told(shown: &gio::ListModel, label: String) {
    shown.connect_items_changed(move |shown, at, _, added| {
        let toasts = (at..at + added).filter_map(|at| shown.item(at));
        for toast in toasts.filter_map(|toast| toast.downcast::<gtk4::Widget>().ok()) {
            toast.set_accessible_role(gtk4::AccessibleRole::Alert);
            let parts = std::iter::successors(toast.first_child(), WidgetExt::next_sibling);
            for button in parts.filter_map(|part| part.downcast::<gtk4::Button>().ok()) {
                // The one for an action of the toast has a text, and is hidden without an action.
                if button.icon_name().is_some() {
                    button.set_tooltip_text(Some(&label));
                    button.update_property(&[gtk4::accessible::Property::Label(&label)]);
                }
            }
        }
    });
}

/// A spinner with `text` beside it, hidden until there is something to wait for.
fn spinner(text: &str) -> gtk4::Box {
    let working = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    working.set_halign(Align::Center);
    working.set_visible(false);
    let spinner = gtk4::Spinner::builder().spinning(true).build();
    name(&spinner, text);
    working.append(&spinner);
    working.append(&gtk4::Label::new(Some(text)));
    working
}

trait Passphrase {
    fn passphrase(&self) -> Zeroizing<String>;
}

impl Passphrase for adw::PasswordEntryRow {
    fn passphrase(&self) -> Zeroizing<String> {
        Zeroizing::new(self.text().into())
    }
}

/// Do `work` on a thread of the pool. A crash of it is a refusal like any other.
async fn off_thread<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    gio::spawn_blocking(work).await.unwrap_or_else(|_| {
        tracing::error!("a task of the library crashed");
        Err(Refusal::Other("internal error".to_owned()))
    })
}

/// A page. One that can be left and asked for again at once has no `tag`: the page that is still
/// sliding away would have it too, and the new one would not be shown.
///
/// `back` is the text of the button that leaves it, which a page that nothing leads to has not.
fn page(
    back: Option<&str>,
    tag: Option<&str>,
    title: &str,
    content: &impl IsA<gtk4::Widget>,
) -> adw::NavigationPage {
    page_with_bar(back, tag, title, content).0
}

/// [`page`], and its bar for more buttons.
fn page_with_bar(
    back: Option<&str>,
    tag: Option<&str>,
    title: &str,
    content: &impl IsA<gtk4::Widget>,
) -> (adw::NavigationPage, adw::HeaderBar) {
    // libadwaita's own button is an arrow without a text.
    let bar = adw::HeaderBar::builder().show_back_button(false).build();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&bar);
    view.set_content(Some(content));
    let page = adw::NavigationPage::new(&view, title);
    page.set_tag(tag);
    if let Some(back) = back {
        let back = labelled("go-previous-symbolic", back);
        page.bind_property("can-pop", &back, "sensitive")
            .sync_create()
            .build();
        back.connect_clicked(|back| {
            if back.activate_action("navigation.pop", None).is_err() {
                tracing::error!("the page is on no view");
            }
        });
        bar.pack_start(&back);
    }
    (page, bar)
}

/// `content` in the middle, no wider than is easy to read.
fn narrow(content: &impl IsA<gtk4::Widget>) -> adw::Clamp {
    adw::Clamp::builder()
        .maximum_size(460)
        .valign(Align::Center)
        .child(content)
        .build()
}

fn boxed_list() -> gtk4::ListBox {
    gtk4::ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build()
}

fn column() -> gtk4::Box {
    gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(18)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build()
}

fn pill(label: &str) -> gtk4::Button {
    gtk4::Button::builder()
        .label(label)
        .halign(Align::Center)
        .css_classes(["pill"])
        .build()
}

fn field(title: &str) -> adw::PasswordEntryRow {
    let row = adw::PasswordEntryRow::builder().title(title).build();
    name_inside(&row);
    row
}

/// Name what is inside `row` for a screen reader, which the row leaves to the app: the text, which has
/// the keys for the row, by its title, and each button, as the one that shows a passphrase, by its
/// tooltip.
fn name_inside(row: &impl IsA<adw::EntryRow>) {
    fn name_buttons(widget: &gtk4::Widget) {
        let by_tooltip = |button: &gtk4::Button| {
            if let Some(text) = button.tooltip_text() {
                name(button, &text);
            }
        };
        if let Some(button) = widget.downcast_ref::<gtk4::Button>() {
            by_tooltip(button);
            // It says another thing once it is pressed.
            button.connect_tooltip_text_notify(by_tooltip);
        }
        let children = std::iter::successors(widget.first_child(), WidgetExt::next_sibling);
        children.for_each(|child| name_buttons(&child));
    }

    let row = row.as_ref();
    let text = row.delegate();
    if let Some(text) = text.and_then(|text| text.dynamic_cast::<gtk4::Widget>().ok()) {
        name(&text, &row.title());
    }
    name_buttons(row.upcast_ref());
}

fn paragraph(text: &str) -> gtk4::Label {
    gtk4::Label::builder()
        .label(text)
        .wrap(true)
        .wrap_mode(gtk4::pango::WrapMode::WordChar)
        .justify(gtk4::Justification::Center)
        .build()
}

/// A label for what went wrong: hidden while there is nothing.
fn notice() -> gtk4::Label {
    gtk4::Label::builder()
        // Read out when it appears.
        .accessible_role(gtk4::AccessibleRole::Alert)
        .css_classes(["error"])
        .justify(gtk4::Justification::Center)
        .selectable(true)
        .visible(false)
        .wrap(true)
        .wrap_mode(gtk4::pango::WrapMode::WordChar)
        .build()
}

fn show_notice(notice: &gtk4::Label, text: Option<&str>) {
    notice.set_label(text.unwrap_or_default());
    notice.set_visible(text.is_some());
}
