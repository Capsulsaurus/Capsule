//! The page that imports folders into the open library, and what the library's page says of an import
//! that runs ([`crate::import`] and the library's session do the work).
//!
//! The page can be left at any time: the photos are looked through and culled while an import runs.
//! What it imported is added to the list that is shown when the user asks for it, so that nothing
//! moves under them.

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use capsule_app::session::{Event, ImportFailure, Session};
use capsule_cli::import_report::FileImportStatus;
use capsule_cli::import_report::dry_run::{DryRunReport, DryRunStatus};
use capsule_core::sidecar::CullFlag;
use capsule_library::import::{
    CancellationToken, ExportFound, ImportExecutionSummary, ImportOutcome, ImportProgressEvent,
    KnownSources, pattern_of_folder,
};
use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{Align, glib};
use libadwaita as adw;
use libadwaita::prelude::*;
use tokio::sync::mpsc::unbounded_channel;

use super::gallery::{choice, name, name_parts};
use super::{Window, boxed_list, column, notice, page, paragraph, pill, show_notice};
use crate::import::{self, Doubtful, Request, Watch};
use crate::strings::Strings;

/// The flags of the choice, in its order.
const FLAGS: [CullFlag; 3] = [CullFlag::Neutral, CullFlag::Pick, CullFlag::Reject];

/// The most rows of a list. A collection has thousands of folders.
pub(super) const ROWS: usize = 100;

/// The strings that say how an import ended.
const DONE: &str = "app.import.run.done.title";
const STOPPED: &str = "app.import.run.cancelled.title";

/// How often it is drawn how far a check or an import is.
const TICK: Duration = Duration::from_millis(100);

/// What is going on.
#[derive(Debug)]
enum Phase {
    Idle,
    Checking {
        stop: CancellationToken,
        watch: Watch,
    },
    Importing {
        stop: CancellationToken,
        watch: Watch,
        /// The first file is about to be written, or was.
        is_writing: bool,
    },
}

/// The import of the open library: what is asked for, and the widgets that show it.
#[derive(Debug)]
pub(super) struct Importer {
    window: glib::WeakRef<Window>,
    strings: Strings,
    request: RefCell<Request>,
    /// What the newest import was asked for, to go on with it.
    begun: RefCell<Request>,
    phase: RefCell<Phase>,
    /// What the last check read, so that the next one need not.
    known: RefCell<KnownSources>,
    /// Photos were imported that the list does not show.
    is_behind: Cell<bool>,

    /// What the library's page says.
    pub(super) side: gtk4::Box,
    side_status: gtk4::Label,
    side_bar: gtk4::ProgressBar,
    show_new: gtk4::Button,
    open: gtk4::Button,

    /// What the import page shows, and the page while it is shown.
    root: gtk4::Box,
    page: RefCell<Option<adw::NavigationPage>>,
    form: gtk4::Box,
    add: gtk4::Button,
    folders: gtk4::ListBox,
    pattern: adw::EntryRow,
    left_out: gtk4::ListBox,
    albums: adw::SwitchRow,
    flag: adw::ComboRow,
    unchanged: adw::SwitchRow,
    damaged: adw::SwitchRow,
    notice: gtk4::Label,
    check: gtk4::Button,
    start: gtk4::Button,

    running: gtk4::Box,
    status: gtk4::Label,
    bar: gtk4::ProgressBar,
    /// The file in hand.
    current: gtk4::Label,
    hint: gtk4::Label,
    stop: gtk4::Button,

    /// The result of a check is of another choice than the one on the page.
    stale: gtk4::Label,
    /// What the last check found or the last import did.
    result: gtk4::Box,
    /// It is of a check.
    is_of_check: Cell<bool>,
}

impl Importer {
    pub(super) fn new(window: &Window) -> Rc<Self> {
        let strings = window.strings().clone();
        let say = |key: &str| strings.get(&format!("app.import_folders.{key}"));
        let bar = || {
            let bar = gtk4::ProgressBar::new();
            name(&bar, &strings.get("app.import.run.title"));
            bar
        };
        let switch = |key: &str| {
            let title = say(&format!("{key}.title"));
            let row = adw::SwitchRow::builder()
                .title(&title)
                .subtitle(say(&format!("{key}.description")))
                .build();
            name_parts::<gtk4::Switch>(row.upcast_ref(), &title);
            row
        };
        let list = |label: &str| {
            let list = boxed_list();
            name(&list, label);
            list
        };
        let centred = |text: &str| {
            let label = paragraph(text);
            label.set_halign(Align::Center);
            label
        };
        let flags = FLAGS.map(|flag| strings.flag(flag));
        let importer = Rc::new(Self {
            window: window.downgrade(),
            request: RefCell::default(),
            begun: RefCell::default(),
            phase: RefCell::new(Phase::Idle),
            known: RefCell::default(),
            is_behind: Cell::default(),
            side: column(),
            side_status: centred(""),
            side_bar: bar(),
            show_new: pill(&say("show_new")),
            open: pill(&say("open")),
            root: column(),
            page: RefCell::default(),
            form: gtk4::Box::new(gtk4::Orientation::Vertical, 18),
            add: pill(&say("folders.add")),
            folders: list(&say("title")),
            pattern: adw::EntryRow::builder()
                .title(say("exclude.field"))
                .show_apply_button(true)
                .build(),
            left_out: list(&say("exclude.action")),
            albums: switch("albums"),
            flag: choice(&say("flag"), &flags),
            unchanged: switch("unchanged"),
            damaged: switch("damaged"),
            notice: notice(),
            check: pill(&say("check.action")),
            start: pill(&say("start")),
            running: gtk4::Box::new(gtk4::Orientation::Vertical, 12),
            status: centred(""),
            bar: bar(),
            current: gtk4::Label::builder()
                .css_classes(["dim-label", "caption"])
                // The number and the type at the end of a name tell the files of a camera apart.
                .ellipsize(gtk4::pango::EllipsizeMode::Middle)
                .visible(false)
                .build(),
            hint: centred(&say("running.hint")),
            stop: pill(""),
            stale: centred(&say("check.stale")),
            result: gtk4::Box::new(gtk4::Orientation::Vertical, 18),
            is_of_check: Cell::default(),
            strings,
        });
        importer.lay_out();
        importer.connect();
        importer.draw_request();
        importer.draw();
        importer
    }

    fn say(&self, key: &str) -> String {
        self.strings.get(&format!("app.import_folders.{key}"))
    }

    fn lay_out(&self) {
        // Its margins are those of the box around it.
        for margin in ["margin-start", "margin-end", "margin-top", "margin-bottom"] {
            self.side.set_property(margin, 0);
        }
        self.side.append(&self.side_status);
        self.side.append(&self.side_bar);
        self.side.append(&self.show_new);
        self.side.append(&self.open);

        // The keys go to the text inside the row, which has to have the row's name.
        let typed = self.pattern.delegate();
        if let Some(text) = typed.and_then(|text| text.dynamic_cast::<gtk4::Widget>().ok()) {
            name(&text, &self.say("exclude.field"));
        }
        let options = boxed_list();
        name(&options, &self.say("title"));
        for row in [
            self.pattern.upcast_ref::<gtk4::Widget>(),
            self.albums.upcast_ref(),
            self.flag.upcast_ref(),
            self.unchanged.upcast_ref(),
            self.damaged.upcast_ref(),
        ] {
            options.append(row);
        }
        let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        buttons.set_halign(Align::Center);
        buttons.append(&self.check);
        buttons.append(&self.start);
        self.start.add_css_class("suggested-action");
        self.form.append(&paragraph(&self.say("description")));
        self.form.append(&self.folders);
        self.form.append(&self.add);
        self.form.append(&options);
        self.form.append(&self.left_out);
        self.form.append(&self.notice);
        self.form.append(&paragraph(&self.say("check.description")));
        self.form.append(&buttons);

        self.running.append(&self.status);
        self.running.append(&self.bar);
        self.running.append(&self.current);
        self.running.append(&self.hint);
        self.running.append(&self.stop);

        self.stale.set_visible(false);
        for part in [&self.running, &self.form] {
            self.root.append(part);
        }
        self.root.append(&self.stale);
        self.root.append(&self.result);
    }

    /// Make the widgets answer. What they call holds the importer weakly.
    fn connect(self: &Rc<Self>) {
        let on = |button: &gtk4::Button, act: fn(&Rc<Self>)| {
            button.connect_clicked(glib::clone!(
                #[weak(rename_to = importer)]
                self,
                move |_| act(&importer)
            ));
        };
        on(&self.open, |importer| importer.show());
        on(&self.show_new, |importer| importer.catch_up(true));
        on(&self.add, Self::ask_for_folders);
        on(&self.check, Self::begin_check);
        on(&self.start, |importer| {
            if importer.take_pattern() {
                let request = importer.request.borrow().clone();
                importer.begin(&request);
            }
        });
        on(&self.stop, |importer| {
            importer.end();
            // A check writes nothing. While it lists folders it ends only after that, which nobody has
            // to wait for.
            if matches!(*importer.phase.borrow(), Phase::Checking { .. }) {
                tracing::info!("a check was left");
                importer.enter(Phase::Idle);
            }
        });
        self.pattern.connect_apply(glib::clone!(
            #[weak(rename_to = importer)]
            self,
            move |_| {
                importer.take_pattern();
            }
        ));
        self.pattern.connect_changed(glib::clone!(
            #[weak(rename_to = importer)]
            self,
            move |_| show_notice(&importer.notice, None)
        ));
        for row in [&self.albums, &self.unchanged, &self.damaged] {
            row.connect_active_notify(glib::clone!(
                #[weak(rename_to = importer)]
                self,
                move |_| importer.choose_options()
            ));
        }
        self.flag.connect_selected_notify(glib::clone!(
            #[weak(rename_to = importer)]
            self,
            move |_| importer.choose_options()
        ));
    }

    // ── What is asked for ──────────────────────────────────────────────────────────────────────

    /// Show the page, unless it is shown.
    pub(super) fn show(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if self.page.borrow().is_some() {
            return;
        }
        // It is still on the page that was left before.
        if let Some(before) = self.root.parent().and_downcast::<adw::Clamp>() {
            before.set_child(gtk4::Widget::NONE);
        }
        let clamp = adw::Clamp::builder()
            .maximum_size(640)
            .child(&self.root)
            .build();
        let scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .child(&clamp)
            .build();
        let page = page(
            Some(&self.strings.get("common.back")),
            None,
            &self.say("title"),
            &scroller,
        );
        self.page.replace(Some(page.clone()));
        window.imp().pages.push(&page);
    }

    /// A page was left.
    pub(super) fn left(&self, page: &adw::NavigationPage) {
        self.page.borrow_mut().take_if(|shown| shown == page);
    }

    fn ask_for_folders(self: &Rc<Self>) {
        let dialog = gtk4::FileDialog::builder()
            .title(self.say("folders.choose"))
            .modal(true)
            .build();
        let window = self.window.upgrade();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = importer)]
            self,
            async move {
                match dialog.select_multiple_folders_future(window.as_ref()).await {
                    Ok(folders) => {
                        let folders = folders.into_iter().flatten();
                        let folders = folders.filter_map(|folder| {
                            // A place that the system does not mount has none.
                            folder.downcast::<gtk4::gio::File>().ok()?.path()
                        });
                        importer.add(folders);
                    }
                    Err(error) if error.matches(gtk4::DialogError::Dismissed) => {}
                    Err(error) => {
                        tracing::error!(%error, "the folder chooser failed");
                        importer.tell_failure(&ImportFailure::Other(error.to_string()));
                    }
                }
            }
        ));
    }

    /// Import `folders` too.
    pub(super) fn add(self: &Rc<Self>, folders: impl IntoIterator<Item = PathBuf>) {
        {
            let mut request = self.request.borrow_mut();
            for folder in folders {
                if !request.sources.contains(&folder) {
                    // What was said of the others says nothing of this one.
                    request.as_files = false;
                    request.sources.push(folder);
                }
            }
        }
        self.edited();
    }

    /// Take what is typed into the list of what is left out. False when it is no pattern, which is
    /// said.
    fn take_pattern(self: &Rc<Self>) -> bool {
        let typed = self.pattern.text();
        if typed.trim().is_empty() {
            return true;
        }
        self.leave_out(typed.trim().to_owned())
    }

    fn leave_out(self: &Rc<Self>, pattern: String) -> bool {
        let taken = self.request.borrow_mut().leave_out(pattern);
        match taken {
            Ok(()) => {
                self.pattern.set_text("");
                self.edited();
                true
            }
            Err(error) => {
                let detail = error.to_string();
                let detail = [("detail", capsule_i18n::Value::Str(&detail))];
                let bad = self.strings.with("app.import_folders.exclude.bad", &detail);
                show_notice(&self.notice, Some(&bad));
                self.pattern.grab_focus();
                false
            }
        }
    }

    fn choose_options(self: &Rc<Self>) {
        {
            let mut request = self.request.borrow_mut();
            request.folders_as_albums = self.albums.is_active();
            request.skip_unchanged = self.unchanged.is_active();
            request.include_damaged = self.damaged.is_active();
            let flag = FLAGS.get(self.flag.selected() as usize);
            request.flag = flag.copied().unwrap_or_default();
        }
        self.edited();
    }

    /// Something else is asked for than what a check was of.
    fn edited(self: &Rc<Self>) {
        self.stale.set_visible(self.is_of_check.get());
        self.draw_request();
    }

    /// List the folders and the patterns, each with a button that takes it off.
    fn draw_request(self: &Rc<Self>) {
        let request = self.request.borrow().clone();
        self.folders.remove_all();
        for (at, folder) in request.sources.iter().enumerate() {
            let row = self.removable(&folder.display().to_string(), move |request| {
                request.sources.remove(at);
            });
            self.folders.append(&row);
        }
        self.folders.set_visible(!request.sources.is_empty());
        self.left_out.remove_all();
        for (at, pattern) in request.left_out.iter().enumerate() {
            let row = self.removable(pattern, move |request| {
                request.left_out.remove(at);
            });
            self.left_out.append(&row);
        }
        self.left_out.set_visible(!request.left_out.is_empty());
        for button in [&self.check, &self.start] {
            button.set_sensitive(!request.sources.is_empty());
        }
    }

    fn removable(
        self: &Rc<Self>,
        text: &str,
        remove: impl Fn(&mut Request) + 'static,
    ) -> adw::ActionRow {
        let args = [("name", capsule_i18n::Value::Str(text))];
        let label = self.strings.with("app.import_folders.remove", &args);
        let button = gtk4::Button::builder()
            .icon_name("list-remove-symbolic")
            .tooltip_text(&label)
            .valign(Align::Center)
            .css_classes(["flat"])
            .build();
        name(&button, &label);
        button.connect_clicked(glib::clone!(
            #[weak(rename_to = importer)]
            self,
            move |_| {
                remove(&mut importer.request.borrow_mut());
                importer.edited();
            }
        ));
        let row = row(text, "");
        row.add_suffix(&button);
        row
    }

    // ── The check ──────────────────────────────────────────────────────────────────────────────

    fn session(&self) -> Option<Arc<Session>> {
        self.window.upgrade()?.imp().session.borrow().clone()
    }

    fn begin_check(self: &Rc<Self>) {
        if !self.take_pattern() {
            return;
        }
        let Some(session) = self.session() else {
            return;
        };
        let (stop, watch) = (CancellationToken::new(), Watch::default());
        let (tell, mut told) = unbounded_channel();
        let request = self.request.borrow().clone();
        let known = self.known.borrow().clone();
        let progress = watch.progress.clone();
        let asked = import::check(
            &session,
            request,
            known,
            stop.clone(),
            progress,
            move |end| {
                // Nobody listens any more when the library was closed.
                let _ = tell.send(end);
            },
        );
        // Not across the wait: the window's handle is the last one when the library is closed.
        drop(session);
        if asked.is_err() {
            return;
        }
        self.clear_result();
        self.enter(Phase::Checking {
            stop: stop.clone(),
            watch,
        });
        let importer = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Some(end) = told.recv().await else {
                return;
            };
            let Some(importer) = importer.upgrade() else {
                return;
            };
            // It was left, and another may run.
            if stop.is_cancelled() {
                return;
            }
            importer.enter(Phase::Idle);
            match end {
                Ok(Some(checked)) => {
                    importer.known.replace(checked.known);
                    importer.draw_checked(&checked.report);
                }
                Ok(None) => {}
                Err(failure) => {
                    importer.tell_failure(&failure);
                    if let ImportFailure::Export(found) = failure {
                        importer.ask_about_export(found, Self::begin_check);
                    }
                }
            }
        });
    }

    // ── The import ─────────────────────────────────────────────────────────────────────────────

    fn begin(self: &Rc<Self>, request: &Request) {
        let Some(session) = self.session() else {
            return;
        };
        // Every pattern was tried when it was added.
        let Ok(mut import) = request.to_import() else {
            return;
        };
        let watch = Watch::default();
        import.config.progress = watch.progress.clone();
        match session.import(import) {
            Ok(stop) => {
                tracing::info!(sources = request.sources.len(), "an import was started");
                self.begun.replace(request.clone());
                self.clear_result();
                self.enter(Phase::Importing {
                    stop,
                    watch,
                    is_writing: false,
                });
            }
            Err(refused) => self.tell_failure(&ImportFailure::Other(refused.to_string())),
        }
    }

    /// Go on with an import that stopped. What it did is known by its record, so that the source is
    /// not read again from the start.
    fn go_on(self: &Rc<Self>) {
        let request = Request {
            skip_unchanged: true,
            ..self.begun.borrow().clone()
        };
        self.begin(&request);
    }

    /// Stop what is going on, after the file in hand.
    pub(super) fn end(&self) {
        match &*self.phase.borrow() {
            Phase::Idle => {}
            Phase::Checking { stop, .. } | Phase::Importing { stop, .. } => stop.cancel(),
        }
        self.draw_status();
    }

    /// Whether a file is being written to the library, which takes as long as the file is large.
    pub(super) fn is_writing(&self) -> bool {
        matches!(
            &*self.phase.borrow(),
            Phase::Importing {
                is_writing: true,
                ..
            }
        )
    }

    /// Take in what the library's session tells of an import.
    pub(super) fn hear(self: &Rc<Self>, event: Event) {
        match event {
            Event::ImportPlanned(_) => {
                if let Phase::Importing { is_writing, .. } = &mut *self.phase.borrow_mut() {
                    *is_writing = true;
                }
            }
            Event::ImportProgress(event) => {
                // How far it is, its own numbers tell.
                if let ImportProgressEvent::CandidateCompleted { outcomes, .. } = event
                    && outcomes
                        .iter()
                        .any(|(_, outcome)| matches!(outcome, ImportOutcome::Imported { .. }))
                {
                    self.fall_behind();
                }
            }
            Event::ImportFinished { outcome, cancelled } => self.finish(outcome, cancelled),
            Event::Ended => self.lose_session(),
            // For the gallery, the page of the edit folder and the maker of previews.
            Event::Saved { .. }
            | Event::NotSaved { .. }
            | Event::Swept { .. }
            | Event::EditFolder(_)
            | Event::PicturesProgress(_)
            | Event::PicturesMade { .. } => {}
        }
    }

    /// The library's session is over while its window is still open, which only a crash does. Nothing
    /// more is told of what was going on.
    fn lose_session(self: &Rc<Self>) {
        let is_import = match &*self.phase.borrow() {
            Phase::Idle => return,
            Phase::Checking { stop, .. } => {
                stop.cancel();
                false
            }
            Phase::Importing { .. } => true,
        };
        tracing::error!(
            is_import,
            "the library's session ended during an import or a check"
        );
        let failure = ImportFailure::Other("the library stopped working".to_owned());
        if is_import {
            self.finish(Err(failure), false);
        } else {
            self.enter(Phase::Idle);
            self.tell_failure(&failure);
        }
    }

    fn finish(
        self: &Rc<Self>,
        outcome: Result<ImportExecutionSummary, ImportFailure>,
        is_cancelled: bool,
    ) {
        self.enter(Phase::Idle);
        self.clear_result();
        // Stopped while the folders were looked through, it says nothing of any file.
        let is_whole = |summary: &ImportExecutionSummary| {
            summary.stopped.is_none() && !(is_cancelled && summary.outcomes.is_empty())
        };
        let is_done = outcome.as_ref().is_ok_and(is_whole);
        let title = if is_done { DONE } else { STOPPED };
        match outcome {
            Ok(summary) => self.draw_done(title, &summary),
            Err(failure) => {
                self.tell_failure(&failure);
                if failure.can_go_on() {
                    self.offer_to_go_on();
                }
                if let ImportFailure::Export(found) = failure {
                    self.ask_about_export(found, |importer| {
                        let request = importer.request.borrow().clone();
                        importer.begin(&request);
                    });
                }
            }
        }
        if let Some(window) = self.window.upgrade() {
            window.tell(&self.strings.get(title));
        }
    }

    // ── What was imported ──────────────────────────────────────────────────────────────────────

    /// The library has photos that the list does not show. An empty list shows them at once.
    pub(super) fn fall_behind(&self) {
        if self.is_behind.replace(true) {
            return;
        }
        let window = self.window.upgrade();
        let gallery = window.and_then(|window| window.imp().gallery.borrow().clone());
        if gallery.is_some_and(|gallery| gallery.is_library_empty()) {
            // The keys stay where they are, which may be the import's page.
            self.catch_up(false);
        }
        self.draw_status();
    }

    /// Add them to it, and with `focus` have the keys go there.
    fn catch_up(&self, focus: bool) {
        self.is_behind.set(false);
        let window = self.window.upgrade();
        let gallery = window.and_then(|window| window.imp().gallery.borrow().clone());
        if let Some(gallery) = gallery {
            gallery.read_again(focus);
        }
        self.draw_status();
    }

    // ── What is drawn ──────────────────────────────────────────────────────────────────────────

    fn enter(self: &Rc<Self>, phase: Phase) {
        let was_idle = matches!(*self.phase.borrow(), Phase::Idle);
        let is_idle = matches!(phase, Phase::Idle);
        self.phase.replace(phase);
        self.draw();
        if was_idle && !is_idle {
            let importer = Rc::downgrade(self);
            glib::timeout_add_local(TICK, move || {
                let Some(importer) = importer.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if matches!(*importer.phase.borrow(), Phase::Idle) {
                    return glib::ControlFlow::Break;
                }
                importer.draw_status();
                glib::ControlFlow::Continue
            });
        }
    }

    fn draw(&self) {
        let (is_idle, is_import) = match &*self.phase.borrow() {
            Phase::Idle => (true, false),
            Phase::Checking { .. } => (false, false),
            Phase::Importing { .. } => (false, true),
        };
        self.form.set_visible(is_idle);
        self.running.set_visible(!is_idle);
        self.hint.set_visible(is_import);
        self.stop.set_label(&if is_import {
            self.strings.get("app.import.run.cancel")
        } else {
            self.say("check.stop")
        });
        if is_idle {
            self.stop.set_sensitive(true);
        }
        self.draw_status();
    }

    /// Say how far it is, on the page and beside the photos.
    fn draw_status(&self) {
        let (far, is_ending) = match &mut *self.phase.borrow_mut() {
            Phase::Idle => (None, None),
            Phase::Checking { stop, watch } | Phase::Importing { stop, watch, .. } => {
                (watch.look(Instant::now()), Some(stop.is_cancelled()))
            }
        };
        let status = match (is_ending, &far) {
            (None, _) => String::new(),
            (Some(true), _) => self.say("stopping"),
            (Some(false), Some(far)) => self.strings.far(far, size),
            // It has not begun yet, and that is how it begins.
            (Some(false), None) => self.say("planning"),
        };
        self.stop.set_sensitive(is_ending != Some(true));
        let current = far.as_ref().and_then(|far| far.now.current.as_deref());
        let current = current.filter(|_| is_ending == Some(false));
        let current = current
            .and_then(Path::file_name)
            .map(OsStr::to_string_lossy);
        self.current
            .set_label(current.as_deref().unwrap_or_default());
        self.current.set_visible(current.is_some());
        for (label, bar) in [
            (&self.status, &self.bar),
            (&self.side_status, &self.side_bar),
        ] {
            label.set_label(&status);
            label.set_visible(!status.is_empty());
            match far.as_ref().and_then(import::Far::share) {
                Some(share) => bar.set_fraction(share),
                // Something is done, and nobody knows of how much.
                None => bar.pulse(),
            }
            bar.set_visible(!status.is_empty());
        }
        self.show_new.set_visible(self.is_behind.get());
    }

    fn clear_result(&self) {
        while let Some(old) = self.result.first_child() {
            self.result.remove(&old);
        }
        self.is_of_check.set(false);
        self.stale.set_visible(false);
        show_notice(&self.notice, None);
    }

    fn tell_failure(&self, failure: &ImportFailure) {
        tracing::warn!(%failure, "nothing was imported");
        let library = self
            .window
            .upgrade()
            .map(|window| window.imp().path.borrow().clone());
        let library = library.unwrap_or_default();
        let failure = self.strings.import_failure(failure, &library, size);
        show_notice(&self.notice, Some(&failure));
    }

    fn offer_to_go_on(self: &Rc<Self>) {
        let go_on = pill(&self.strings.get("app.import.scan.continue"));
        go_on.connect_clicked(glib::clone!(
            #[weak(rename_to = importer)]
            self,
            move |_| importer.go_on()
        ));
        self.result.append(&go_on);
    }

    /// Ask what is to be done with an export that was found. `again` does what was asked for before.
    fn ask_about_export(self: &Rc<Self>, found: ExportFound, again: fn(&Rc<Self>)) {
        let answers = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        answers.set_halign(Align::Center);
        let can_leave_out = !found.exports.is_empty();
        let leave_out = pill(&self.say("export.leave_out"));
        leave_out.connect_clicked(glib::clone!(
            #[weak(rename_to = importer)]
            self,
            move |_| {
                importer.request.borrow_mut().leave_out_export(&found);
                importer.clear_result();
                importer.edited();
            }
        ));
        let as_files = pill(&self.say("export.as_files"));
        as_files.connect_clicked(glib::clone!(
            #[weak(rename_to = importer)]
            self,
            move |_| {
                importer.request.borrow_mut().as_files = true;
                again(&importer);
            }
        ));
        // Records among other files are no folder to leave out.
        if can_leave_out {
            answers.append(&leave_out);
        }
        answers.append(&as_files);
        self.result.append(&answers);
    }

    /// Show what an import did.
    fn draw_done(self: &Rc<Self>, title: &str, summary: &ImportExecutionSummary) {
        // Above what the next import is asked for, where it is seen at once.
        let before = gtk4::Widget::NONE;
        self.root.reorder_child_after(&self.result, before);
        self.result.append(&heading(&self.strings.get(title)));
        for sentence in self.strings.import_done(summary, size) {
            self.result.append(&paragraph(&sentence));
        }
        if title == STOPPED {
            self.offer_to_go_on();
        }
        self.draw_doubtful(&Doubtful::of_import(&summary.damaged));
        let changed = self.say("changed");
        let failed = summary.outcomes.iter().filter_map(|(path, outcome)| {
            let why = match outcome {
                ImportOutcome::CorruptUnreadable(why) | ImportOutcome::PermissionDenied(why) => {
                    why.clone()
                }
                ImportOutcome::Empty(why) => why.to_string(),
                // It is listed above.
                ImportOutcome::Damaged(_) if summary.damaged.contains_key(path) => return None,
                ImportOutcome::Damaged(why) => why.to_string(),
                ImportOutcome::OriginalLost { why, .. } => why.clone(),
                ImportOutcome::ChangedSincePlan => changed.clone(),
                _ => return None,
            };
            Some((path, why))
        });
        self.draw_group("not_imported", failed, |(path, why)| {
            row(&path.display().to_string(), &why)
        });
        let in_trash = summary.outcomes.iter();
        let in_trash =
            in_trash.filter(|(_, it)| matches!(it, ImportOutcome::DuplicateInTrash { .. }));
        self.draw_group("in_trash", in_trash, |(path, _)| {
            row(&path.display().to_string(), "")
        });
        self.draw_group("not_joined", summary.not_joined.iter(), |file| {
            row(&file.path.display().to_string(), &file.reason)
        });
    }

    /// Show what an import would do, with a way to leave out what it should not.
    fn draw_checked(self: &Rc<Self>, report: &DryRunReport) {
        self.is_of_check.set(true);
        self.root
            .reorder_child_after(&self.result, Some(&self.stale));
        for sentence in self.strings.dry_run(report, size) {
            self.result.append(&paragraph(&sentence));
        }
        self.draw_doubtful(&Doubtful::of_check(report));
        let albums = report.folder_albums.iter().flat_map(|found| &found.folders);
        self.draw_group("by_album", albums, |line| {
            let folder = line.folder.clone().unwrap_or_else(|| self.say("loose"));
            let key = if line.new { "album.new" } else { "album.held" };
            let album = [("name", capsule_i18n::Value::Str(&line.album))];
            let album = self
                .strings
                .with(&format!("app.import_folders.{key}"), &album);
            let row = row(&folder, &album);
            let files = gtk4::Label::new(Some(&line.files.to_string()));
            files.set_css_classes(&["numeric", "dim-label"]);
            row.add_suffix(&files);
            row
        });
        self.draw_group("by_type", report.by_extension.iter(), |tally| {
            let title = if tally.name.is_empty() {
                self.say("no_extension")
            } else {
                tally.name.clone()
            };
            let pattern = import::pattern_of_type(&tally.name);
            self.tallied(&title, tally.files, tally.bytes, pattern)
        });
        let folders = import::whole_folders(report);
        self.draw_group("by_folder", folders.iter(), |tally| {
            let pattern = pattern_of_folder(&tally.name);
            self.tallied(&tally.name, tally.files, tally.bytes, pattern)
        });
        let failed = report.outcomes.iter();
        let failed = failed.filter(|file| import::needs_attention(file.status));
        self.draw_group("not_imported", failed, |file| {
            row(&file.path, file.error.as_deref().unwrap_or_default())
        });
        let in_trash = report.outcomes.iter();
        let is_in_trash = DryRunStatus::Not(FileImportStatus::DuplicateInTrash);
        let in_trash = in_trash.filter(|file| file.status == is_in_trash);
        self.draw_group("in_trash", in_trash, |file| row(&file.path, ""));
    }

    /// List the files that are not plainly sound. Those that may be the last copy come first.
    fn draw_doubtful(&self, doubtful: &Doubtful) {
        for (key, files) in [
            ("damaged.alone", &doubtful.alone),
            ("damaged.copied", &doubtful.copied),
            ("damaged.perhaps", &doubtful.perhaps),
        ] {
            self.draw_group(key, files.iter(), |file| {
                row(&file.path, &self.strings.doubt(file))
            });
        }
    }

    /// The row of a type or a folder, with a button that leaves it out where `pattern` can say so.
    fn tallied(
        self: &Rc<Self>,
        title: &str,
        files: usize,
        bytes: u64,
        pattern: Option<String>,
    ) -> adw::ActionRow {
        let row = row(title, &self.strings.tally(files, &size(bytes)));
        let Some(pattern) = pattern else {
            return row;
        };
        let button = gtk4::Button::builder()
            .label(self.say("exclude.action"))
            .valign(Align::Center)
            .css_classes(["flat"])
            .build();
        let label = [("name", capsule_i18n::Value::Str(title))];
        let label = self.strings.with("app.import_folders.exclude.name", &label);
        // Its text, which every row has, would be said in place of this.
        button.reset_relation(gtk4::AccessibleRelation::LabelledBy);
        name(&button, &label);
        button.connect_clicked(glib::clone!(
            #[weak(rename_to = importer)]
            self,
            move |button| {
                if importer.leave_out(pattern.clone()) {
                    button.set_sensitive(false);
                }
            }
        ));
        row.add_suffix(&button);
        row
    }

    /// A list under the heading at `key`, of the rows that `draw` makes of the first `items`.
    /// Nothing where there are none.
    fn draw_group<T>(
        &self,
        key: &str,
        items: impl Iterator<Item = T>,
        draw: impl FnMut(T) -> adw::ActionRow,
    ) {
        let (rows, more) = import::draw_first(ROWS, items, draw);
        if rows.is_empty() {
            return;
        }
        let title = self.say(key);
        self.result.append(&heading(&title));
        let list = boxed_list();
        name(&list, &title);
        for row in &rows {
            list.append(row);
        }
        self.result.append(&list);
        if more > 0 {
            let more = more.to_string();
            let more = [("count", capsule_i18n::Value::Str(&more))];
            let more = self.strings.with("app.import_folders.more", &more);
            self.result.append(&paragraph(&more));
        }
    }
}

/// A number of bytes as the user's region writes it.
fn size(bytes: u64) -> String {
    glib::format_size(bytes).into()
}

/// A row that says `title`, and `subtitle` below it. Neither is markup: they are names of files.
pub(super) fn row(title: &str, subtitle: &str) -> adw::ActionRow {
    adw::ActionRow::builder()
        .use_markup(false)
        .title(title)
        .subtitle(subtitle)
        .build()
}

pub(super) fn heading(text: &str) -> gtk4::Label {
    gtk4::Label::builder()
        .label(text)
        .css_classes(["heading"])
        .accessible_role(gtk4::AccessibleRole::Heading)
        .wrap(true)
        .build()
}
