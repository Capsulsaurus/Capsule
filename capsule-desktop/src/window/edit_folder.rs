//! The page that sends photos to an edit folder and collects what came back
//! ([`capsule_app::edit_folder`] and the library's session do the work).
//!
//! The page can be left at any time, and the photos are culled while a run goes on. What was
//! collected is added to the list that is shown when the user asks for it, as after an import.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use capsule_app::edit_folder::{EditFolder, Memory, Report, Task, Told, Which};
use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{Align, glib};
use libadwaita as adw;
use libadwaita::prelude::*;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::gallery::name;
use super::import::{ROWS, heading, row};
use super::{Window, boxed_list, column, notice, page, paragraph, pill, show_notice};
use crate::import::{draw_first, share};
use crate::strings::Strings;

/// How often progress is drawn. It is told far more often than anyone reads.
const TICK: Duration = Duration::from_millis(250);

/// The edit folder of the open library, and the widgets that show it.
#[derive(Debug)]
pub(super) struct Editor {
    window: glib::WeakRef<Window>,
    strings: Strings,
    model: RefCell<EditFolder>,
    /// What the buttons send: the selected photos, and all of the list.
    selected: RefCell<Vec<Uuid>>,
    listed: RefCell<Vec<Uuid>>,
    /// Progress is drawn at the next tick.
    is_ticking: Cell<bool>,

    /// What the library's page says.
    pub(super) side: gtk4::Box,
    side_status: gtk4::Label,
    side_bar: gtk4::ProgressBar,
    open: gtk4::Button,

    /// What the page shows, and the page while it is shown.
    root: gtk4::Box,
    page: RefCell<Option<adw::NavigationPage>>,
    form: gtk4::Box,
    folder: adw::ActionRow,
    choose: gtk4::Button,
    send_selected: gtk4::Button,
    send_shown: gtk4::Button,
    check: gtk4::Button,
    collect: gtk4::Button,
    out: gtk4::Button,

    running: gtk4::Box,
    status: gtk4::Label,
    bar: gtk4::ProgressBar,
    stop: gtk4::Button,

    notice: gtk4::Label,
    result: gtk4::Box,
}

impl Editor {
    pub(super) fn new(
        window: &Window,
        library: &std::path::Path,
        memory: Option<Memory>,
    ) -> Rc<Self> {
        let strings = window.strings().clone();
        let say = |key: &str| strings.get(&format!("app.edit_folder.{key}"));
        let centred = |text: &str| {
            let label = paragraph(text);
            label.set_halign(Align::Center);
            label
        };
        let bar = || {
            let bar = gtk4::ProgressBar::new();
            name(&bar, &say("title"));
            bar
        };
        let editor = Rc::new(Self {
            window: window.downgrade(),
            model: RefCell::new(EditFolder::new(library, memory)),
            selected: RefCell::default(),
            listed: RefCell::default(),
            is_ticking: Cell::default(),
            side: column(),
            side_status: centred(""),
            side_bar: bar(),
            open: pill(&say("open")),
            root: column(),
            page: RefCell::default(),
            form: gtk4::Box::new(gtk4::Orientation::Vertical, 18),
            folder: row(&say("folder"), ""),
            choose: gtk4::Button::builder()
                .label(say("choose"))
                .valign(Align::Center)
                .build(),
            send_selected: pill(""),
            send_shown: pill(""),
            check: pill(&say("check")),
            collect: pill(&say("collect")),
            out: pill(&say("out.show")),
            running: gtk4::Box::new(gtk4::Orientation::Vertical, 12),
            status: centred(""),
            bar: bar(),
            stop: pill(&say("stop")),
            notice: notice(),
            result: gtk4::Box::new(gtk4::Orientation::Vertical, 18),
            strings,
        });
        editor.lay_out();
        editor.connect();
        editor.draw();
        editor
    }

    fn say(&self, key: &str) -> String {
        self.strings.get(&format!("app.edit_folder.{key}"))
    }

    fn lay_out(&self) {
        // Its margins are those of the box around it.
        for margin in ["margin-start", "margin-end", "margin-top", "margin-bottom"] {
            self.side.set_property(margin, 0);
        }
        self.side.append(&self.side_status);
        self.side.append(&self.side_bar);
        self.side.append(&self.open);

        let list = boxed_list();
        name(&list, &self.say("title"));
        self.folder.add_suffix(&self.choose);
        list.append(&self.folder);
        self.collect.add_css_class("suggested-action");
        let buttons = |parts: [&gtk4::Button; 2]| {
            let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
            buttons.set_halign(Align::Center);
            for part in parts {
                buttons.append(part);
            }
            buttons
        };
        self.form.append(&paragraph(&self.say("description")));
        self.form.append(&list);
        self.form
            .append(&buttons([&self.send_selected, &self.send_shown]));
        self.form
            .append(&paragraph(&self.say("collect.description")));
        self.form.append(&buttons([&self.check, &self.collect]));
        self.form.append(&self.out);

        self.running.append(&self.status);
        self.running.append(&self.bar);
        self.running.append(&self.stop);

        for part in [&self.running, &self.form] {
            self.root.append(part);
        }
        self.root.append(&self.notice);
        self.root.append(&self.result);
    }

    /// Make the widgets answer. What they call holds the editor weakly.
    fn connect(self: &Rc<Self>) {
        let on = |button: &gtk4::Button, act: fn(&Rc<Self>)| {
            button.connect_clicked(glib::clone!(
                #[weak(rename_to = editor)]
                self,
                move |_| act(&editor)
            ));
        };
        on(&self.open, Self::show);
        on(&self.choose, Self::ask_for_folder);
        on(&self.send_selected, |editor| {
            let photos = editor.selected.borrow().clone();
            editor.begin(Task::Send(photos));
        });
        on(&self.send_shown, |editor| {
            let photos = editor.listed.borrow().clone();
            editor.begin(Task::Send(photos));
        });
        on(&self.check, |editor| editor.begin(Task::Check));
        on(&self.collect, |editor| editor.begin(Task::Collect));
        on(&self.out, Self::show_out);
        on(&self.stop, |editor| editor.end());
    }

    // ── The page ───────────────────────────────────────────────────────────────────────────────

    /// Show the page, for the photos that are selected and shown now.
    fn show(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if self.page.borrow().is_some() {
            return;
        }
        let gallery = window.imp().gallery.borrow().clone();
        if let Some(gallery) = gallery {
            let (selected, listed) = gallery.chosen();
            self.selected.replace(selected);
            self.listed.replace(listed);
        }
        self.draw();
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

    fn ask_for_folder(self: &Rc<Self>) {
        let dialog = gtk4::FileDialog::builder()
            .title(self.say("folder"))
            .modal(true)
            .build();
        let window = self.window.upgrade();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = editor)]
            self,
            async move {
                match dialog.select_folder_future(window.as_ref()).await {
                    // A place that the system does not mount has no path.
                    Ok(folder) => match folder.path() {
                        Some(folder) => editor.use_folder(folder),
                        None => editor.tell(&editor.say("refused.no_folder")),
                    },
                    Err(error) if error.matches(gtk4::DialogError::Dismissed) => {}
                    Err(error) => {
                        tracing::error!(%error, "the folder chooser failed");
                        editor.tell(error.message());
                    }
                }
            }
        ));
    }

    /// Send to `folder` and collect from it.
    pub(super) fn use_folder(&self, folder: PathBuf) {
        self.model.borrow_mut().choose(folder);
        self.draw();
    }

    // ── A run ──────────────────────────────────────────────────────────────────────────────────

    fn begin(self: &Rc<Self>, task: Task) {
        let window = self.window.upgrade();
        let session = window.and_then(|window| window.imp().session.borrow().clone());
        let Some(session) = session else {
            return;
        };
        let begun = self.model.borrow_mut().begin(&session, task);
        self.draw();
        if let Err(refused) = begun {
            self.tell(&self.strings.edit_refused(refused));
        }
    }

    /// Whether something is being copied or collected.
    pub(super) fn is_running(&self) -> bool {
        self.model.borrow().running().is_some()
    }

    /// Stop what is going on.
    pub(super) fn end(&self) {
        self.model.borrow().stop();
        self.draw_status();
    }

    /// Take in what the library's session tells.
    pub(super) fn hear(self: &Rc<Self>, told: Told) {
        let is_done = matches!(told, Told::Done(_));
        self.model.borrow_mut().hear(told);
        if is_done {
            self.finish();
        } else if !self.is_ticking.replace(true) {
            glib::timeout_add_local_once(
                TICK,
                glib::clone!(
                    #[weak(rename_to = editor)]
                    self,
                    move || {
                        editor.is_ticking.set(false);
                        editor.draw_status();
                    }
                ),
            );
        }
    }

    /// The library's session is over.
    pub(super) fn lose_session(&self) {
        if self.is_running() {
            self.model.borrow_mut().lose_session();
            self.finish();
        }
    }

    fn finish(&self) {
        self.draw();
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let said = match self.model.borrow().last() {
            Some(Ok(report)) => self.strings.edit_done(report),
            Some(Err(error)) => vec![self.strings.edit_error(error)],
            None => return,
        };
        let has_new = self.model.borrow().may_have_new();
        // Beside the photos, where the page is not seen.
        if self.page.borrow().is_none() {
            window.tell(&said.join(" · "));
        }
        let importer = window.imp().importer.borrow().clone();
        if has_new && let Some(importer) = importer {
            importer.fall_behind();
        }
    }

    /// List the photos that nothing came back for yet.
    fn show_out(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let folder = self.model.borrow().folder().map(PathBuf::from);
        let session = window.imp().session.borrow().clone();
        let (Some(folder), Some(session)) = (folder, session) else {
            return;
        };
        let (answer, out) = oneshot::channel();
        // An ended session answers nobody, which is read below.
        let _ = session.run(move |ws| {
            let _ = answer.send(ws.out_for_editing(&folder));
        });
        // Not across the wait: the window's handle is the last one when the library is closed.
        drop(session);
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = editor)]
            self,
            #[weak]
            window,
            async move {
                let photos = match out.await {
                    Ok(Ok(photos)) if photos.is_empty() => {
                        editor.tell(&editor.say("out.none"));
                        return;
                    }
                    Ok(Ok(photos)) => photos,
                    Ok(Err(error)) => {
                        editor.tell(&editor.strings.edit_error(&error));
                        return;
                    }
                    Err(_) => return,
                };
                let gallery = window.imp().gallery.borrow().clone();
                if let Some(gallery) = gallery {
                    if editor.page.borrow().is_some() {
                        window.imp().pages.pop();
                    }
                    gallery.show_these(&editor.say("out.title"), photos);
                }
            }
        ));
    }

    // ── What is drawn ──────────────────────────────────────────────────────────────────────────

    fn tell(&self, text: &str) {
        show_notice(&self.notice, Some(text));
    }

    fn draw(&self) {
        let is_running = self.is_running();
        self.form.set_visible(!is_running);
        self.running.set_visible(is_running);
        let (has_folder, folder) = match self.model.borrow().folder() {
            Some(folder) => (true, folder.display().to_string()),
            None => (false, self.say("folder.none")),
        };
        self.folder.set_subtitle(&folder);
        let (selected, listed) = (self.selected.borrow().len(), self.listed.borrow().len());
        self.send_selected
            .set_label(&self.strings.send_selected(selected));
        self.send_shown.set_label(&self.strings.send_shown(listed));
        self.send_selected.set_sensitive(has_folder && selected > 0);
        self.send_shown.set_sensitive(has_folder && listed > 0);
        for button in [&self.check, &self.collect, &self.out] {
            button.set_sensitive(has_folder);
        }
        self.draw_status();
        self.draw_last();
    }

    /// Say how far it is, on the page and beside the photos.
    fn draw_status(&self) {
        let model = self.model.borrow();
        let is_stopping = model.is_stopping();
        let (status, done) = match model.running() {
            None => (String::new(), 0.0),
            Some(_) if is_stopping => (self.strings.get("app.import_folders.stopping"), 0.0),
            Some((which, far)) => {
                let mut status = self.strings.edit_running(which);
                if far.total_files > 0 {
                    let files = self.strings.files_done(far.files, far.total_files);
                    status = format!("{status} {files}");
                }
                (status, share(far.bytes, far.total_bytes))
            }
        };
        self.stop.set_sensitive(!is_stopping);
        for (label, bar) in [
            (&self.status, &self.bar),
            (&self.side_status, &self.side_bar),
        ] {
            label.set_label(&status);
            label.set_visible(!status.is_empty());
            bar.set_fraction(done);
            bar.set_visible(!status.is_empty());
        }
    }

    /// Show what the last run did.
    fn draw_last(&self) {
        while let Some(old) = self.result.first_child() {
            self.result.remove(&old);
        }
        show_notice(&self.notice, None);
        match self.model.borrow().last() {
            None => {}
            Some(Err(error)) => {
                tracing::warn!(%error, "the edit folder was not used");
                self.tell(&self.strings.edit_error(error));
            }
            Some(Ok(report)) => self.draw_report(report),
        }
    }

    fn draw_report(&self, report: &Report) {
        for sentence in self.strings.edit_done(report) {
            self.result.append(&paragraph(&sentence));
        }
        // What needs the user goes first.
        let left = match report.which {
            Which::Send => "left.not_sent",
            Which::Check | Which::Collect => "left.not_collected",
        };
        self.draw_group(left, &report.left, |file| {
            row(&file.name, &self.strings.edit_left(&file.why))
        });
        let taken = match report.which {
            Which::Check => "taken.check",
            Which::Send | Which::Collect => "taken.collect",
        };
        self.draw_group(taken, &report.taken, |file| {
            row(&file.path, &self.strings.edit_taken(file))
        });
    }

    /// A list under the heading at `key`. Nothing where it is empty.
    fn draw_group<T>(&self, key: &str, items: &[T], draw: impl FnMut(&T) -> adw::ActionRow) {
        if items.is_empty() {
            return;
        }
        let title = self.say(key);
        self.result.append(&heading(&title));
        let list = boxed_list();
        name(&list, &title);
        let (rows, more) = draw_first(ROWS, items.iter(), draw);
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
