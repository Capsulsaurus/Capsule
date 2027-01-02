//! The open library's photos: the list of what there is to go through, the grid, and the page of one
//! photo.
//!
//! [`Browser`] knows the photos and which is the current one, and [`Pictures`] has their pixels. The
//! gallery is what draws the two. Nothing here waits: a picture that is not there yet is asked for,
//! and drawn when it comes ([`Gallery::picture_ready`]). A flag is shown at once and written by the
//! library's session, which tells when it is on disk ([`Gallery::hear`]).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::channel;
use std::sync::{Arc, Weak};
use std::time::Instant;

use capsule_app::pass::{Give, Verb};
use capsule_app::session::{Event, Session, Sweep};
use capsule_i18n::Value;
use capsule_library::decoder::SystemDecoder;
use capsule_library::lifecycle::BULK_CAP;
use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{gio, glib};
use jiff::civil::Date;
use libadwaita as adw;
use libadwaita::prelude::*;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{Window, notice, show_notice};
use crate::browse::{self, Browser, Choice, Filter, Found, Shelves, Step};
use crate::keys;
use crate::pictures::{self, Key, Outcome, Pictures, Reader, Size, edge_for};
use crate::strings::Strings;

mod bar;
mod canvas;
mod facts;
mod filters;
mod photos;
mod places;
mod player;
mod shortcuts;
mod tile;
mod viewer;

pub(super) use bar::labelled;
use bar::{Bar, Shown};
use filters::Filters;
pub(super) use filters::{choice, name_parts};
use photos::PhotoCount;
use places::Place;
use player::Playing;
pub(super) use shortcuts::CLOSE;
use shortcuts::{HELP, Press};
use tile::Tile;
pub(super) use viewer::name;
use viewer::{Ask, Viewer};

/// The pages of what the grid shows.
const PHOTOS: &str = "photos";
const NOTHING: &str = "nothing";

/// The string that says that a decision is not on disk, or not all of it.
const NOT_SAVED: &str = "app.culling.error.save";

/// The photos of the open library, and the widgets that show them.
#[derive(Debug)]
pub(super) struct Gallery {
    /// What the library's page shows.
    pub(super) view: adw::BreakpointBin,
    /// The lists beside the grid.
    split: adw::OverlaySplitView,
    strings: Strings,
    /// Turns a day into text, and knows the size of the screen.
    window: glib::WeakRef<Window>,
    session: Weak<Session>,
    reader: Arc<Reader>,
    pictures: Pictures<Reader>,
    browser: RefCell<Browser>,

    count: PhotoCount,
    selection: gtk4::MultiSelection,
    /// The list is being replaced, so what the selection says is of neither.
    is_replacing: Cell<bool>,
    grid: gtk4::GridView,
    /// The cells on the screen, by their photo.
    tiles: RefCell<HashMap<Uuid, (Tile, gtk4::ListItem)>>,
    /// The first photo of the grid's cells when it last looked further, which tells the way that
    /// the user scrolls.
    first_cell: Cell<usize>,
    /// Whether it is about to look further.
    is_to_look: Cell<bool>,
    title: adw::WindowTitle,
    stack: gtk4::Stack,
    nothing: adw::StatusPage,
    position: gtk4::Label,
    /// When the current photo was taken.
    day: gtk4::Label,
    /// Says that nobody else has these photos, where that is so.
    only_here: gtk4::Label,
    /// The title of the list, and the string for one without photos.
    heading: RefCell<(String, &'static str)>,
    /// The lists that the user went away from, and can go back to.
    places: RefCell<Vec<Place>>,
    /// The rejects of a list are shown, on a page of their own.
    is_review: Cell<bool>,
    review: Review,
    /// Counts the lists that were shown, so that an answer for an older one is dropped.
    shown_lists: Cell<u64>,

    /// Culls what is selected.
    culling: Bar,
    filters: Filters,
    /// The newest key that is down and is not repeated, by its place on the keyboard: a sign can be
    /// another one by the time its key is let go.
    held: Cell<Option<u32>>,
    /// Something was decided since the library was opened.
    is_begun: Cell<bool>,
    /// A decision was not saved in full, and none was given since that was told.
    is_lost: Cell<bool>,

    /// Counts the times that photos went to the trash.
    sweeps: Cell<u64>,

    lists: gtk4::ListBox,
    /// What each row of `lists` shows.
    rows: RefCell<Vec<Row>>,
    search: gtk4::SearchEntry,
    search_notice: gtk4::Label,
    /// What was searched for last. Its notice stays until something else is typed.
    searched: RefCell<String>,
    /// The newest search, so that the answer of an older one is dropped.
    searches: Cell<u64>,
    /// The answer of the newest search, with what was searched for, when it came while one photo was
    /// shown. The list stays as it is under that page.
    answered: RefCell<Option<(String, Result<Found, String>)>>,

    /// The video that is opened in the system's player.
    playing: Playing,

    /// The page of one photo, while it is shown.
    viewer: RefCell<Option<Rc<Viewer>>>,
    /// The next page of one photo has its details open, as the last one had.
    is_detailed: Cell<bool>,
}

/// What the page of the rejects has beside the grid.
#[derive(Debug)]
struct Review {
    back: gtk4::Button,
    /// Below the title: what the page is for, and the sweep.
    root: gtk4::Box,
    explanation: gtk4::Label,
    sweep: gtk4::Button,
}

impl Review {
    fn new(strings: &Strings) -> Self {
        let back = labelled("go-previous-symbolic", &strings.get("app.viewer.back"));
        let explanation = gtk4::Label::builder()
            .hexpand(true)
            .wrap(true)
            .xalign(0.0)
            .build();
        let sweep = gtk4::Button::builder()
            .css_classes(["destructive-action"])
            .valign(gtk4::Align::Center)
            .halign(gtk4::Align::Start)
            .build();
        let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        for side in ["margin-start", "margin-end", "margin-top", "margin-bottom"] {
            root.set_property(side, 12);
        }
        root.append(&explanation);
        root.append(&sweep);
        Self {
            back,
            root,
            explanation,
            sweep,
        }
    }
}

impl Gallery {
    /// The gallery of the library of `session`, with `below` under the lists. `name` is the
    /// library's.
    ///
    /// # Errors
    ///
    /// The system gave no thread to decode on.
    pub(super) fn new(
        window: &Window,
        name: &str,
        session: &Arc<Session>,
        shelves: Shelves,
        below: &impl IsA<gtk4::Widget>,
    ) -> std::io::Result<Rc<Self>> {
        let strings = window.strings().clone();
        let reader = Arc::new(Reader::new(Arc::clone(session), SystemDecoder));
        let pictures = Pictures::start(pictures::Budget::default(), Arc::clone(&reader), {
            let window = glib::SendWeakRef::from(window.downgrade());
            move |key, outcome| {
                let window = window.clone();
                // Before what is idle, because a user waits for it.
                let context = glib::MainContext::default();
                context.invoke_with_priority(glib::Priority::DEFAULT, move || {
                    let window = window.upgrade();
                    let gallery = window.and_then(|w| w.imp().gallery.borrow().clone());
                    if let Some(gallery) = gallery {
                        gallery.picture_ready(key, &outcome);
                    }
                });
            }
        })?;

        let count = PhotoCount::new();
        let selection = gtk4::MultiSelection::new(Some(count.clone()));
        let grid = gtk4::GridView::builder()
            .model(&selection)
            .min_columns(1)
            .max_columns(24)
            .build();
        let lists = gtk4::ListBox::builder()
            .css_classes(["navigation-sidebar"])
            .build();
        let search = gtk4::SearchEntry::builder()
            .placeholder_text(strings.get("app.sidebar.search"))
            .build();
        let gallery = Rc::new(Self {
            view: adw::BreakpointBin::builder()
                // The least that libadwaita makes a window for.
                .width_request(360)
                .height_request(294)
                .build(),
            split: adw::OverlaySplitView::new(),
            window: window.downgrade(),
            session: Arc::downgrade(session),
            reader,
            pictures,
            browser: RefCell::new(Browser::new(shelves)),
            count,
            selection,
            is_replacing: Cell::default(),
            grid,
            tiles: RefCell::default(),
            first_cell: Cell::default(),
            is_to_look: Cell::default(),
            title: adw::WindowTitle::new("", ""),
            stack: gtk4::Stack::builder().vexpand(true).build(),
            nothing: adw::StatusPage::builder()
                .icon_name("image-x-generic-symbolic")
                .build(),
            position: gtk4::Label::builder()
                .css_classes(["numeric", "dim-label"])
                .build(),
            day: gtk4::Label::builder().css_classes(["dim-label"]).build(),
            only_here: gtk4::Label::builder()
                .label(strings.get("app.timeline.only_here"))
                .ellipsize(gtk4::pango::EllipsizeMode::End)
                .visible(false)
                .build(),
            heading: RefCell::default(),
            places: RefCell::default(),
            is_review: Cell::default(),
            review: Review::new(&strings),
            shown_lists: Cell::default(),
            culling: Bar::new(&strings),
            filters: Filters::new(&strings),
            held: Cell::default(),
            is_begun: Cell::default(),
            is_lost: Cell::default(),
            sweeps: Cell::default(),
            lists,
            rows: RefCell::default(),
            search,
            search_notice: notice(),
            searched: RefCell::default(),
            searches: Cell::default(),
            answered: RefCell::default(),
            playing: Playing::new(),
            viewer: RefCell::default(),
            is_detailed: Cell::default(),
            strings,
        });
        gallery.lay_out(name, below);
        gallery.connect();
        gallery.connect_culling();
        viewer::name(&gallery.lists, &gallery.strings.get("app.sidebar.library"));
        viewer::name(&gallery.search, &gallery.strings.get("app.sidebar.search"));
        gallery.draw_rows();
        gallery.choose_row(0);
        Ok(gallery)
    }

    /// The photos that somebody looks at: the one that is shown alone, and those of the grid.
    pub(super) fn on_screen(&self) -> Vec<Uuid> {
        let viewer = self.viewer.borrow();
        let alone = viewer.as_ref().and_then(|viewer| viewer.wanted.get());
        let grid = self.tiles.borrow();
        alone
            .map(|key| key.photo)
            .into_iter()
            .chain(grid.keys().copied())
            .collect()
    }

    /// Hold the library no longer, so that it can be closed.
    pub(super) fn let_go(&self) {
        self.reader.let_go();
        self.playing.let_go();
    }

    fn lay_out(&self, name: &str, below: &impl IsA<gtk4::Widget>) {
        let side = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        for (widget, margin) in [
            (self.search.upcast_ref::<gtk4::Widget>(), 6),
            (self.search_notice.upcast_ref(), 6),
            (self.lists.upcast_ref(), 0),
            (below.upcast_ref(), 0),
        ] {
            widget.set_margin_start(margin);
            widget.set_margin_end(margin);
            side.append(widget);
        }
        let side = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .child(&side)
            .build();
        let sidebar = adw::ToolbarView::new();
        let bar = adw::HeaderBar::new();
        bar.set_title_widget(Some(&adw::WindowTitle::new(name, "")));
        sidebar.add_top_bar(&bar);
        sidebar.set_content(Some(&side));

        let grid = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .child(&self.grid)
            .build();
        self.stack.add_named(&grid, Some(PHOTOS));
        self.stack.add_named(&self.nothing, Some(NOTHING));
        let toggle = gtk4::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .tooltip_text(self.strings.get("app.viewer.sidebar"))
            .build();
        toggle.update_property(&[gtk4::accessible::Property::Label(
            &self.strings.get("app.viewer.sidebar"),
        )]);
        self.split
            .bind_property("show-sidebar", &toggle, "active")
            .bidirectional()
            .sync_create()
            .build();
        let bar = adw::HeaderBar::new();
        bar.pack_start(&toggle);
        bar.pack_start(&self.review.back);
        let close = self.strings.get("app.open_library.close");
        let hint = self.strings.get("app.open_library.close.hint");
        let close = gtk4::Button::builder()
            .label(&close)
            .tooltip_text(&hint)
            .action_name("win.close-library")
            .build();
        close.update_property(&[gtk4::accessible::Property::Description(&hint)]);
        bar.pack_end(&self.main_menu());
        bar.pack_end(&close);
        bar.pack_end(&self.filters.button);
        bar.set_title_widget(Some(&self.title));
        let content = adw::ToolbarView::new();
        content.add_top_bar(&bar);
        content.add_top_bar(&self.review.root);
        content.set_content(Some(&self.stack));
        let below = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        below.append(&self.playing.notice);
        let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 18);
        line.set_halign(gtk4::Align::Center);
        line.set_margin_top(6);
        line.set_margin_bottom(6);
        line.append(&self.position);
        line.append(&self.day);
        line.append(&self.only_here);
        below.append(&line);
        below.append(&self.culling.root);
        content.add_bottom_bar(&below);
        self.split.set_sidebar(Some(&sidebar));
        self.split.set_content(Some(&content));
        // In a narrow window the buttons go below each other. In a narrower one the lists go over the
        // grid, and what closes the library is in the menu alone.
        let below = gtk4::Orientation::Vertical.to_value();
        let widths = [1200.0, 600.0].map(viewer::breakpoint);
        for narrow in &widths {
            narrow.add_setter(&self.culling.groups, "orientation", Some(&below));
            narrow.add_setter(&self.review.root, "orientation", Some(&below));
        }
        let [narrow, narrower] = widths;
        narrower.add_setter(&self.split, "collapsed", Some(&true.to_value()));
        narrower.add_setter(&close, "visible", Some(&false.to_value()));
        self.view.add_breakpoint(narrow);
        self.view.add_breakpoint(narrower);
        self.view.set_child(Some(&self.split));
    }

    /// What is asked of the library as a whole.
    fn main_menu(&self) -> gtk4::MenuButton {
        let say = |key: &str| self.strings.get(key);
        let item = |key: &str, action: &str, accelerator: &str| {
            let item = gio::MenuItem::new(Some(&say(key)), Some(action));
            if !accelerator.is_empty() {
                // Shown only. The window and the pages answer the keys.
                item.set_attribute_value("accel", Some(&accelerator.to_variant()));
            }
            item
        };
        let first = gio::Menu::new();
        first.append_item(&item("app.import_folders.open", "win.import", ""));
        first.append_item(&item("app.culling.shortcuts", "win.keys", HELP));
        let last = gio::Menu::new();
        let forget = item("app.remember.forget", "win.forget", "");
        // There is nothing to forget of the others.
        forget.set_attribute_value("hidden-when", Some(&"action-disabled".to_variant()));
        last.append_item(&forget);
        last.append_item(&item("app.open_library.close", "win.close-library", CLOSE));
        let menu = gio::Menu::new();
        menu.append_section(None, &first);
        menu.append_section(None, &last);
        let label = say("app.main_menu");
        let button = gtk4::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text(&label)
            .primary(true)
            .menu_model(&menu)
            .build();
        viewer::name_menu(&button, &label);
        button
    }

    /// Say whether another copy of the photos is known of.
    pub(super) fn tell_only_here(&self, is_only_here: bool) {
        self.only_here.set_visible(is_only_here);
    }

    /// Have the keys go to the photos, or to the one that is shown.
    pub(super) fn take_keys(&self) {
        if let Some(viewer) = &*self.viewer.borrow() {
            viewer.frame.grab_focus();
        } else if !self.browser.borrow().is_empty() {
            self.grid.grab_focus();
        }
    }

    /// Make the widgets answer. The gallery holds them, and what they call holds the gallery weakly.
    fn connect(self: &Rc<Self>) {
        let factory = gtk4::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            if let Some(item) = item.downcast_ref::<gtk4::ListItem>() {
                item.set_child(Some(&Tile::new()));
            }
        });
        factory.connect_bind(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |_, item| {
                if let Some(item) = item.downcast_ref::<gtk4::ListItem>() {
                    gallery.bind(item);
                }
            }
        ));
        factory.connect_unbind(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |_, item| {
                if let Some(item) = item.downcast_ref::<gtk4::ListItem>() {
                    gallery.unbind(item);
                }
            }
        ));
        self.grid.set_factory(Some(&factory));
        self.grid.connect_activate(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |_, at| gallery.open(at as usize)
        ));
        self.selection.connect_selection_changed(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |_, _, _| {
                if !gallery.is_replacing.get() {
                    // Of several, none is where the user is until they are decided on.
                    if let [at] = gallery.selected()[..] {
                        gallery.browser.borrow_mut().go_to(at);
                    }
                    gallery.tell_position();
                }
            }
        ));
        self.lists.connect_row_activated(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |_, row| {
                if let Ok(row) = usize::try_from(row.index()) {
                    gallery.empty_search();
                    gallery.choose_row(row);
                }
            }
        ));
        // Not at every letter: the library remembers what was searched for.
        self.search.connect_activate(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |search| gallery.find(search.text().to_string())
        ));
        self.search.connect_search_changed(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |search| {
                // This comes a moment after the typing, and so after a quick press of Enter.
                if *gallery.searched.borrow() != search.text().as_str() {
                    show_notice(&gallery.search_notice, None);
                }
                if search.text().is_empty() {
                    gallery.leave_search();
                }
            }
        ));
        // Escape in the field.
        self.search.connect_stop_search(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |search| {
                search.set_text("");
                gallery.leave_search();
                show_notice(&gallery.search_notice, None);
                gallery.take_keys();
            }
        ));
    }

    /// List what there is to go through, with how much there is of each.
    fn draw_rows(&self) {
        let rows = rows(&self.strings, self.browser.borrow().shelves());
        self.lists.remove_all();
        for row in &rows {
            self.lists.append(&draw_row(row));
        }
        self.rows.replace(rows);
    }

    /// Show the photos of the row at `row`.
    fn choose_row(&self, row: usize) {
        let (choice, name) = match self.rows.borrow().get(row) {
            Some(Row::Photos { choice, name, .. }) => (choice.clone(), name.clone()),
            _ => return,
        };
        self.select_row(row);
        // The answer of a search that still runs is for a list that is left.
        self.forget_search();
        self.choose(choice, name, "app.timeline.empty.title");
        self.places.borrow_mut().clear();
    }

    /// The row of the list that is shown. A search has none, and neither have the rejects.
    fn row_shown(&self) -> Option<usize> {
        if self.is_review.get() {
            return None;
        }
        let browser = self.browser.borrow();
        self.rows.borrow().iter().position(|row| match row {
            Row::Photos { choice, .. } => choice == browser.choice(),
            Row::Heading(_) => false,
        })
    }

    fn select_row(&self, row: usize) {
        let at = i32::try_from(row).ok();
        let at = at.and_then(|at| self.lists.row_at_index(at));
        self.lists.select_row(at.as_ref());
    }

    /// Drop the answer of the newest search, whether it came or not.
    fn forget_search(&self) {
        self.searches.set(self.searches.get() + 1);
        self.answered.take();
    }

    /// Show the photos of `choice`, under `title`, or the string at `nothing` where there are none.
    fn choose(&self, choice: Choice, title: String, nothing: &'static str) {
        self.heading.replace((title, nothing));
        let filter = self.next_filter();
        self.browser.borrow_mut().choose(choice, filter);
        self.filters.show(filter);
        self.show_list(true);
    }

    /// Show another part of the list that is shown.
    fn sift(&self, filter: Filter) {
        let choice = self.browser.borrow().choice().clone();
        self.browser.borrow_mut().choose(choice, filter);
        self.filters.show(filter);
        // Not to the grid, because the choice of a filter may still be open.
        self.show_list(false);
    }

    /// Draw the browser's list, which is another one or has other places now, and with `focus` have
    /// the keys go to the current photo in it.
    fn show_list(&self, focus: bool) {
        self.shown_lists.set(self.shown_lists.get() + 1);
        let (count, at, filter) = {
            let browser = self.browser.borrow();
            (browser.len(), browser.at(), browser.filter())
        };
        // The cells ask the browser while they change, so it is free to be read by now.
        self.is_replacing.set(true);
        self.count.replace(count);
        self.is_replacing.set(false);
        let is_review = self.is_review.get();
        let (mut title, nothing) = self.heading.borrow().clone();
        let explanation = self.strings.review(&title);
        self.review.explanation.set_label(&explanation);
        self.review.root.set_visible(is_review && count > 0);
        self.review.back.set_visible(is_review);
        self.filters.button.set_visible(!is_review);
        let mut below = vec![self.strings.photo_count(count)];
        if is_review {
            title = self.strings.get("app.culling.review.title");
        } else {
            below.extend(self.strings.filter(filter));
        }
        self.title.set_title(&title);
        viewer::name(&self.grid, &title);
        self.title.set_subtitle(&below.join(" · "));
        let nothing = if is_review {
            "app.culling.review.empty"
        } else if filter == Filter::default() {
            nothing
        } else {
            "app.culling.empty.title"
        };
        self.nothing.set_title(&self.strings.get(nothing));
        let shown = if count == 0 { NOTHING } else { PHOTOS };
        self.stack.set_visible_child_name(shown);
        self.select(at, focus);
        self.tell_position();
    }

    /// Select the photo at `at` in the grid and no other, scroll to it, and with `focus` have the keys
    /// go there.
    fn select(&self, at: usize, focus: bool) {
        let (count, filter) = {
            let browser = self.browser.borrow();
            (browser.len(), browser.filter())
        };
        // An empty grid takes no keys. What emptied it does, unless that was a search, whose field has
        // them already.
        if count == 0 && focus && self.viewer.borrow().is_none() {
            if self.is_review.get() {
                self.review.back.grab_focus();
            } else if filter != Filter::default() {
                self.filters.button.grab_focus();
            }
        }
        if at < count
            && let Ok(at) = u32::try_from(at)
        {
            let mut flags = gtk4::ListScrollFlags::SELECT;
            // The page of one photo keeps the keys while it is shown.
            if focus && self.viewer.borrow().is_none() {
                flags |= gtk4::ListScrollFlags::FOCUS;
            }
            self.grid.scroll_to(at, flags, None);
        }
    }

    fn find(self: &Rc<Self>, text: String) {
        if text.trim().is_empty() {
            self.leave_search();
            return;
        }
        let Some(session) = self.session.upgrade() else {
            return;
        };
        self.forget_search();
        let search = self.searches.get();
        let (answer, found) = channel();
        let title = text.clone();
        self.searched.replace(text.clone());
        // An ended session answers nobody, which is read below.
        let _ = session.run(move |ws| {
            let _ = answer.send(browse::search(ws, &text));
        });
        // Not across the wait: the window's handle is the last one when the library is closed.
        drop(session);
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            async move {
                let found = gio::spawn_blocking(move || found.recv()).await;
                if gallery.searches.get() != search {
                    return;
                }
                let Ok(Ok(found)) = found else {
                    return;
                };
                if gallery.viewer.borrow().is_some() {
                    gallery.answered.replace(Some((title, found)));
                } else {
                    gallery.show_found(&title, found);
                }
            }
        ));
    }

    /// Show what the search for `title` found, or why it failed.
    fn show_found(&self, title: &str, found: Result<Found, String>) {
        let trouble = match found {
            Ok(found) => {
                self.keep_place();
                self.lists.unselect_all();
                let choice = Choice::Found(found.ids);
                self.choose(choice, title.to_owned(), "app.search.empty.title");
                found
                    .more
                    .then(|| self.strings.get("app.viewer.search.more"))
            }
            Err(detail) => {
                let detail = [("detail", Value::Str(&detail))];
                Some(self.strings.with("app.viewer.search.failed", &detail))
            }
        };
        show_notice(&self.search_notice, trouble.as_deref());
    }

    /// Say below the grid where its current photo is, and there and below one photo what it was given.
    fn tell_position(&self) {
        self.keep_playing();
        let (position, day) = {
            let browser = self.browser.borrow();
            let current = browser.current();
            let told = current.map(|photo| {
                let day = photo.day.and_then(|day| text_of(day, "%x"));
                let day = day.unwrap_or_else(|| self.strings.get("app.viewer.grid.undated"));
                (self.strings.position(browser.at(), browser.len()), day)
            });
            told.unwrap_or_default()
        };
        self.position.set_label(&position);
        self.day.set_label(&day);
        if self.is_review.get() {
            let rejects = self.browser.borrow().pass().sweep_candidates().len();
            let sweep = self.strings.sweep_these(rejects);
            self.review.sweep.set_label(&sweep);
            self.review.sweep.set_sensitive(rejects > 0);
            self.title.set_subtitle(&self.strings.photo_count(rejects));
        }
        self.culling.show(&self.shown(self.selected().len()));
        if let Some(viewer) = &*self.viewer.borrow() {
            viewer.culling.show(&self.shown(1));
            viewer.grade(&self.graded());
        }
    }

    // ── The cells ──────────────────────────────────────────────────────────────────────────────

    /// Give a cell that came on the screen its photo.
    fn bind(self: &Rc<Self>, item: &gtk4::ListItem) {
        let at = item.position() as usize;
        let (photo, count) = {
            let browser = self.browser.borrow();
            (browser.photo(at).copied(), browser.len())
        };
        let tile = item.child().and_downcast::<Tile>();
        let (Some(photo), Some(tile)) = (photo, tile) else {
            return;
        };
        let day = photo.day.and_then(|day| text_of(day, "%x"));
        let label = self.strings.cell(&photo, day.as_deref(), at, count);
        item.set_accessible_label(&label);
        tile.stand_for(Some(photo.id));
        self.grade(&tile, item);
        let cell = (tile, item.clone());
        let key = Key {
            photo: photo.id,
            size: Size::Tile,
        };
        match self.pictures.get(key) {
            Some(outcome) => self.fill(&cell, &outcome),
            None => self.pictures.want(key),
        }
        self.tiles.borrow_mut().insert(photo.id, cell);
        self.look_further();
    }

    /// Have the pictures read that come on the screen next, once all cells of this step of the
    /// scrolling have their photos.
    fn look_further(self: &Rc<Self>) {
        if self.is_to_look.replace(true) {
            return;
        }
        let look = glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move || {
                gallery.is_to_look.set(false);
                // What is ahead of one photo is more urgent, and `show_current` asks for it.
                if gallery.viewer.borrow().is_none() {
                    let ahead = gallery.beyond_the_cells();
                    gallery.pictures.look_at(None, ahead);
                }
            }
        );
        glib::idle_add_local_full(glib::Priority::HIGH_IDLE, move || {
            look();
            glib::ControlFlow::Break
        });
    }

    /// As many cells again as there are, the way that the user scrolls.
    fn beyond_the_cells(&self) -> Vec<Key> {
        let cells = self.tiles.borrow();
        let positions = cells.values().map(|(_, item)| item.position() as usize);
        let (Some(first), Some(last)) = (positions.clone().min(), positions.max()) else {
            return Vec::new();
        };
        let is_down = first >= self.first_cell.replace(first);
        let ahead = self.browser.borrow().past(first..=last, is_down);
        let size = Size::Tile;
        ahead.into_iter().map(|photo| Key { photo, size }).collect()
    }

    fn unbind(&self, item: &gtk4::ListItem) {
        let Some(tile) = item.child().and_downcast::<Tile>() else {
            return;
        };
        if let Some(photo) = tile.photo() {
            let mut tiles = self.tiles.borrow_mut();
            // Another cell may stand for the photo by now.
            if tiles.get(&photo).is_some_and(|(shown, _)| *shown == tile) {
                tiles.remove(&photo);
                self.pictures.forget(Key {
                    photo,
                    size: Size::Tile,
                });
            }
        }
        tile.stand_for(None);
    }

    /// Show on a cell what its photo was given, and tell it to a screen reader with why there is no
    /// picture.
    fn grade(&self, tile: &Tile, item: &gtk4::ListItem) {
        let browser = self.browser.borrow();
        let (at, pass) = (item.position() as usize, browser.pass());
        let (Some(flag), Some(photo)) = (pass.flag_at(at), pass.photo(at)) else {
            return;
        };
        tile.grade(flag, photo.grade.stars);
        let mut told = vec![self.strings.graded(flag, photo.grade.stars)];
        told.extend(Some(tile.reason()).filter(|reason| !reason.is_empty()));
        item.set_accessible_description(&told.join(". "));
    }

    fn grade_all(&self) {
        for (tile, item) in self.tiles.borrow().values() {
            self.grade(tile, item);
        }
    }

    fn fill(&self, (tile, item): &(Tile, gtk4::ListItem), outcome: &Outcome) {
        match outcome {
            Ok(picture) => tile.show(picture),
            Err(reason) => {
                let is_video = *reason == pictures::Unreadable::Video;
                let reason = self.strings.unreadable(reason);
                tile.refuse(is_video, &reason);
                self.grade(tile, item);
            }
        }
    }

    /// A picture was read.
    fn picture_ready(self: &Rc<Self>, key: Key, outcome: &Outcome) {
        if key.size == Size::Tile
            && let Some(cell) = self.tiles.borrow().get(&key.photo)
        {
            self.fill(cell, outcome);
        }
        let viewer = self.viewer.borrow().clone();
        if let Some(viewer) = viewer
            && viewer.wanted.get() == Some(key)
        {
            self.draw(&viewer, key, outcome);
        }
    }

    // ── One photo ──────────────────────────────────────────────────────────────────────────────

    /// Show the photo at `at` on a page of its own.
    fn open(self: &Rc<Self>, at: usize) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if self.viewer.borrow().is_some() || !self.browser.borrow_mut().go_to(at) {
            return;
        }
        let viewer = Rc::new(Viewer::new(&self.strings, &self.title.title()));
        for (button, ask) in &viewer.buttons {
            let ask = *ask;
            button.connect_clicked(glib::clone!(
                #[weak(rename_to = gallery)]
                self,
                move |_| gallery.answer(ask)
            ));
        }
        self.connect_canvas(&viewer);
        self.connect_bar(&viewer.culling);
        viewer.split.set_show_sidebar(self.is_detailed.get());
        viewer.split.connect_show_sidebar_notify(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |split| {
                gallery.is_detailed.set(split.shows_sidebar());
                let viewer = gallery.viewer.borrow().clone();
                if let Some(viewer) = viewer {
                    gallery.tell_details(&viewer);
                }
            }
        ));
        let keys = self.keys(|gallery, press| {
            let ask = press.ask();
            if let Some(ask) = ask {
                gallery.answer(ask);
            }
            ask.is_some()
        });
        // Before the scrolled picture, which would take the arrows for itself.
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        viewer.page.add_controller(keys);
        viewer.page.connect_shown(glib::clone!(
            #[weak(rename_to = frame)]
            viewer.frame,
            move |_| {
                frame.grab_focus();
            }
        ));
        self.playing.repeat_on(&viewer.player);
        viewer.asked.set(Some(Instant::now()));
        self.viewer.replace(Some(Rc::clone(&viewer)));
        self.show_current(&viewer);
        window.imp().pages.push(&viewer.page);
    }

    /// The page of one photo was left. The grid is where the user went.
    pub(super) fn left(self: &Rc<Self>, page: &adw::NavigationPage) {
        if self
            .viewer
            .borrow()
            .as_ref()
            .is_none_or(|viewer| viewer.page != *page)
        {
            return;
        }
        self.viewer.take();
        self.pictures.look_at(None, []);
        self.look_further();
        let at = self.browser.borrow().at();
        self.select(at, true);
        self.tell_position();
        let answered = self.answered.take();
        if let Some((title, found)) = answered {
            self.show_found(&title, found);
        }
    }

    // ── Culling ────────────────────────────────────────────────────────────────────────────────

    fn connect_culling(self: &Rc<Self>) {
        self.connect_bar(&self.culling);
        self.review.back.connect_clicked(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |_| gallery.leave_rejects()
        ));
        self.review.sweep.connect_clicked(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |_| gallery.cull(Verb::Sweep)
        ));
        self.filters.connect(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move || gallery.sift(gallery.filters.chosen())
        ));
        self.filters.button.connect_active_notify(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |button| {
                if !button.is_active() {
                    let at = gallery.browser.borrow().at();
                    gallery.select(at, true);
                }
            }
        ));
        // After the grid, which has keys of its own, and on the bars too: they have the keys when the
        // list is empty, and an undo may be what is wanted then.
        if let Some(content) = self.split.content() {
            content.add_controller(self.keys(|gallery, press| {
                // The other keys of the page of one photo mean nothing here.
                let is_play = press.ask() == Some(Ask::Play);
                if is_play {
                    gallery.play();
                }
                is_play
            }));
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        // On the window, because a question may have come up while a key was down.
        let released = gtk4::EventControllerKey::new();
        released.set_propagation_phase(gtk4::PropagationPhase::Capture);
        released.connect_key_released(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |_, _, place, _| {
                // A fast hand is on the next key before it leaves this one.
                if gallery.held.get() == Some(place) {
                    gallery.held.set(None);
                }
            }
        ));
        // The window outlives the library, and shows others after it.
        self.view.connect_destroy(glib::clone!(
            #[weak]
            window,
            #[weak]
            released,
            move |_| window.remove_controller(&released)
        ));
        window.add_controller(released);
        window.connect_is_active_notify(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |_| gallery.held.set(None)
        ));
    }

    fn connect_bar(self: &Rc<Self>, bar: &Bar) {
        for (button, verb) in &bar.buttons {
            let verb = *verb;
            button.connect_clicked(glib::clone!(
                #[weak(rename_to = gallery)]
                self,
                move |_| gallery.cull(verb)
            ));
        }
    }

    /// What answers the keys of the pass, and has `others` answer the rest.
    fn keys(
        self: &Rc<Self>,
        others: impl Fn(&Rc<Self>, Press) -> bool + 'static,
    ) -> gtk4::EventControllerKey {
        let keys = gtk4::EventControllerKey::new();
        keys.connect_key_pressed(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, place, held| {
                // The list of a filter is over the photos, and they are not what is looked at.
                if gallery.filters.button.is_active() {
                    return glib::Propagation::Proceed;
                }
                let press = Press::new(key, held);
                let is_right_to_left = gallery.grid.direction() == gtk4::TextDirection::Rtl;
                let is_answered = if press.is_for_help() {
                    gallery.show_keys();
                    true
                } else if let Some(verb) = press.verb(is_right_to_left) {
                    if keys::repeats(verb) || gallery.held.replace(Some(place)) != Some(place) {
                        gallery.cull(verb);
                    }
                    true
                } else {
                    others(&gallery, press)
                };
                if is_answered {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
        ));
        keys
    }

    pub(super) fn show_keys(&self) {
        if let Some(window) = self.window.upgrade() {
            shortcuts::window(&self.strings, &window).present();
        }
    }

    /// The places that are selected in the grid, in order.
    fn selected(&self) -> Vec<usize> {
        let selected = self.selection.selection();
        let count = u32::try_from(selected.size()).unwrap_or(u32::MAX);
        (0..count).map(|at| selected.nth(at) as usize).collect()
    }

    /// What the current photo was given.
    fn graded(&self) -> String {
        let browser = self.browser.borrow();
        let (at, pass) = (browser.at(), browser.pass());
        let graded = pass.flag_at(at).zip(pass.photo(at));
        graded.map_or_default(|(flag, photo)| self.strings.graded(flag, photo.grade.stars))
    }

    /// What a bar says while `selected` photos are.
    fn shown(&self, selected: usize) -> Shown {
        let status = if selected > 1 {
            self.strings.selected(selected)
        } else {
            self.graded()
        };
        let browser = self.browser.borrow();
        let pass = browser.pass();
        let saved = if pass.unsaved() > 0 {
            self.strings.get("common.saving")
        } else if self.is_lost.get() {
            self.strings.get(NOT_SAVED)
        } else if self.is_begun.get() {
            self.strings.get("app.culling.saved")
        } else {
            String::new()
        };
        let is_review = self.is_review.get();
        let sweep = if !is_review {
            Some(self.strings.get("app.culling.action.review"))
        } else if self.viewer.borrow().is_some() {
            Some(self.strings.sweep_these(pass.sweep_candidates().len()))
        } else {
            None
        };
        let can = Verb::ALL.into_iter().filter(|verb| match verb {
            // Elsewhere it leads to the list of the rejects, whether there are some or not.
            Verb::Sweep => !is_review || pass.accepts(Verb::Sweep),
            verb => pass.accepts(*verb),
        });
        Shown {
            status,
            saved,
            sweep,
            versions: self.strings.show_versions(browser.versions()),
            can: can.collect(),
        }
    }

    /// Do what a key or a button of the pass asks.
    fn cull(self: &Rc<Self>, verb: Verb) {
        tracing::debug!(?verb, "culling");
        let is_moved = match verb {
            Verb::Next => self.browser.borrow_mut().step(Step::Next),
            Verb::Previous => self.browser.borrow_mut().step(Step::Previous),
            Verb::ExpandStack | Verb::CollapseStack => {
                let is_done = {
                    let mut browser = self.browser.borrow_mut();
                    if verb == Verb::ExpandStack {
                        browser.pass_mut().expand_stack()
                    } else {
                        browser.pass_mut().collapse_stack()
                    }
                };
                if is_done {
                    self.show_list(true);
                }
                is_done
            }
            Verb::Undo => {
                self.undo();
                false
            }
            Verb::Sweep => {
                self.review();
                false
            }
            Verb::Pick | Verb::Neutral | Verb::Reject | Verb::Stars(_) => {
                if let Some(give) = verb.give() {
                    self.give(give);
                }
                false
            }
        };
        if is_moved {
            self.arrived();
        }
    }

    /// The current photo is another one, or was given something else: draw it where the user is.
    fn arrived(self: &Rc<Self>) {
        self.grade_all();
        let viewer = self.viewer.borrow().clone();
        if let Some(viewer) = viewer {
            viewer.asked.set(Some(Instant::now()));
            viewer.say(None);
            self.show_current(&viewer);
        } else {
            let at = self.browser.borrow().at();
            self.select(at, true);
        }
        self.tell_position();
    }

    /// Say something to a screen reader, wherever the user is.
    fn announce(&self, text: &str) {
        let priority = gtk4::AccessibleAnnouncementPriority::Medium;
        match &*self.viewer.borrow() {
            Some(viewer) => viewer.announce(text),
            None => self.grid.announce(text, priority),
        }
    }

    /// Give what is selected, or the one photo that is shown, a flag or stars. More photos than one
    /// word of the user may change are asked about first.
    fn give(self: &Rc<Self>, give: Give) {
        let mut places = Vec::new();
        if self.viewer.borrow().is_none() {
            places = self.selected();
        }
        if places.is_empty() {
            places.push(self.browser.borrow().at());
        }
        let changes = self.browser.borrow().pass().would_change(&places, give);
        if changes <= BULK_CAP {
            self.decide(&places, give, false);
            return;
        }
        let list = self.shown_lists.get();
        self.ask(
            &self.strings.change_many(changes),
            "app.culling.many.message",
            (
                "app.culling.many.confirm",
                adw::ResponseAppearance::Suggested,
            ),
            move |gallery| {
                // The places are those of the list that was asked about.
                if gallery.shown_lists.get() == list {
                    gallery.decide(&places, give, true);
                }
            },
        );
    }

    /// Ask `question`, with the string at `body` below it, and do `then` when the answer is `yes`.
    fn ask(
        self: &Rc<Self>,
        question: &str,
        body: &str,
        (yes, appearance): (&str, adw::ResponseAppearance),
        then: impl FnOnce(&Rc<Self>) + 'static,
    ) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let answered = glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move || then(&gallery)
        );
        super::ask(
            &window,
            &self.strings,
            question,
            body,
            (yes, appearance),
            answered,
        );
    }

    fn decide(self: &Rc<Self>, places: &[usize], give: Give, confirmed: bool) {
        let verdict = self.browser.borrow_mut().give(places, give);
        let Some(verdict) = verdict else {
            return;
        };
        self.is_begun.set(true);
        self.is_lost.set(false);
        let serial = verdict.serial;
        let session = self.session.upgrade();
        if session.is_none_or(|session| session.flag(verdict, confirmed).is_err()) {
            self.not_saved(serial);
        }
        self.announce(&self.strings.given(give));
        self.arrived();
    }

    fn undo(self: &Rc<Self>) {
        let list = {
            let browser = self.browser.borrow();
            (browser.choice().clone(), browser.filter())
        };
        let undone = self.browser.borrow_mut().undo();
        let Some(undo) = undone else {
            return;
        };
        self.is_lost.set(false);
        let serial = undo.serial;
        let session = self.session.upgrade();
        if session.is_none_or(|session| session.undo(undo).is_err()) {
            self.not_saved(serial);
        }
        let is_same = {
            let browser = self.browser.borrow();
            list == (browser.choice().clone(), browser.filter())
        };
        // The photo was not in that list, so it is shown in another one, without a filter.
        if !is_same {
            self.is_review.set(false);
            self.filters.show(Filter::default());
            self.empty_search();
            if let Some(row) = self.row_shown() {
                self.choose_row(row);
            }
        }
        self.arrived();
    }

    /// Show the rejects, and from their list ask whether they go to the trash.
    fn review(self: &Rc<Self>) {
        let is_one = self.viewer.borrow().is_some();
        if is_one && let Some(window) = self.window.upgrade() {
            window.imp().pages.pop();
        }
        if !self.is_review.get() {
            self.show_rejects();
            return;
        }
        let ids = self.browser.borrow().pass().sweep_candidates();
        if ids.is_empty() {
            return;
        }
        self.ask(
            &self.strings.sweep(ids.len()),
            "app.culling.sweep.command",
            (
                "app.culling.sweep.confirm",
                adw::ResponseAppearance::Destructive,
            ),
            move |gallery| {
                let sweep = Sweep {
                    ids,
                    retain_days: None,
                    confirmed: true,
                };
                let session = gallery.session.upgrade();
                if session.is_none_or(|session| session.sweep(sweep).is_err()) {
                    gallery.trouble("app.culling.error.sweep");
                }
            },
        );
    }

    fn trouble(&self, key: &str) {
        if let Some(window) = self.window.upgrade() {
            window.tell_trouble(&self.strings.get(key));
        }
    }

    /// The session is over, so nothing will write the decision.
    fn not_saved(&self, serial: u64) {
        self.browser.borrow_mut().pass_mut().revert(serial, &[]);
        self.lost();
    }

    /// A decision is not on disk, or not all of it. The bar says so until the next one is given.
    fn lost(&self) {
        self.is_lost.set(true);
        self.trouble(NOT_SAVED);
    }

    /// Take in what the library's session tells.
    pub(super) fn hear(self: &Rc<Self>, event: Event) {
        let is_trouble = match event {
            Event::Saved {
                serial,
                stored,
                refused,
            } => {
                let left_out: Vec<_> = refused.iter().map(|photo| photo.asset_id).collect();
                let mut browser = self.browser.borrow_mut();
                browser
                    .pass_mut()
                    .settle_without(serial, &stored, &left_out);
                !refused.is_empty()
            }
            Event::NotSaved {
                serial,
                stored,
                error,
            } => {
                tracing::error!(serial, %error, "a decision was not saved");
                self.browser.borrow_mut().pass_mut().revert(serial, &stored);
                true
            }
            Event::Swept {
                ids,
                refused,
                error,
            } => {
                self.swept(&ids);
                if error.is_some() || !refused.is_empty() {
                    self.trouble("app.culling.error.sweep");
                }
                return;
            }
            Event::Ended => {
                let mut browser = self.browser.borrow_mut();
                let is_lost = browser.pass().unsaved() > 0;
                browser.pass_mut().revert_unsaved();
                is_lost
            }
            // For the pages of the import and of the edit folder, and for nobody yet.
            Event::ImportPlanned(_)
            | Event::ImportProgress(_)
            | Event::ImportFinished { .. }
            | Event::EditFolder(_)
            | Event::PicturesProgress(_)
            | Event::PicturesMade { .. } => {
                return;
            }
        };
        if is_trouble {
            self.lost();
        }
        self.grade_all();
        self.tell_position();
    }

    /// Photos went to the trash: they are in no list any more.
    fn swept(self: &Rc<Self>, ids: &[Uuid]) {
        if ids.is_empty() {
            return;
        }
        self.sweeps.set(self.sweeps.get() + 1);
        self.browser.borrow_mut().remove(ids);
        self.draw_again(true);
        if let Some(window) = self.window.upgrade() {
            window.tell(&self.strings.swept(ids.len()));
        }
    }

    /// What an edit folder can get: the photos that are selected, and all of the list.
    pub(super) fn chosen(&self) -> (Vec<Uuid>, Vec<Uuid>) {
        let places = self.selected();
        let browser = self.browser.borrow();
        (browser.chosen(&places), browser.all_chosen())
    }

    /// Show `photos` as a list called `title`.
    pub(super) fn show_these(&self, title: &str, photos: Vec<Uuid>) {
        self.empty_search();
        let found = Found {
            ids: photos,
            more: false,
        };
        self.show_found(title, Ok(found));
    }

    /// Whether the library has no photo to show.
    pub(super) fn is_library_empty(&self) -> bool {
        self.browser.borrow().shelves().is_empty()
    }

    /// Read what the library has now, and show it in the list that is shown. With `focus` the keys go
    /// to the current photo.
    pub(super) fn read_again(self: &Rc<Self>, focus: bool) {
        let Some(session) = self.session.upgrade() else {
            return;
        };
        let sweeps = self.sweeps.get();
        let (answer, shelves) = oneshot::channel();
        // An ended session answers nobody, which is read below.
        let _ = session.run(move |ws| {
            let _ = answer.send(Shelves::read(ws));
        });
        // Not across the wait: the window's handle is the last one when the library is closed.
        drop(session);
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            async move {
                let Ok(shelves) = shelves.await else {
                    return;
                };
                if gallery.sweeps.get() != sweeps {
                    // It may have photos that went to the trash since.
                    gallery.read_again(focus);
                    return;
                }
                gallery.browser.borrow_mut().take_in(shelves);
                gallery.draw_again(focus);
            }
        ));
    }

    /// Draw the lists and the one that is shown, which have other photos now.
    fn draw_again(self: &Rc<Self>, focus: bool) {
        self.draw_rows();
        // By what it shows, because a month that is empty now has no row.
        if let Some(row) = self.row_shown() {
            self.select_row(row);
        }
        self.show_list(focus);
        let is_one = self.viewer.borrow().is_some();
        let is_empty = self.browser.borrow().is_empty();
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if is_one && is_empty {
            window.imp().pages.pop();
        } else if is_one {
            if let Some(viewer) = &*self.viewer.borrow() {
                viewer.detailed.set(None);
            }
            self.arrived();
        }
    }

    // ── Its picture ────────────────────────────────────────────────────────────────────────────

    /// Do what a key or a button asks.
    fn answer(self: &Rc<Self>, ask: Ask) {
        let Some(viewer) = self.viewer.borrow().clone() else {
            return;
        };
        let asked = Instant::now();
        let is_new = match ask {
            Ask::Play => {
                self.play();
                false
            }
            Ask::Details => {
                let is_shown = viewer.split.shows_sidebar();
                viewer.split.set_show_sidebar(!is_shown);
                false
            }
            Ask::Step(step) => self.browser.borrow_mut().step(step),
            Ask::Whole | Ask::Pixels | Ask::Closer | Ask::Farther => {
                viewer.say(None);
                viewer.zoom(ask);
                self.sharpen(&viewer);
                false
            }
        };
        if !is_new {
            return;
        }
        viewer.asked.set(Some(asked));
        viewer.say(None);
        self.show_current(&viewer);
    }

    /// The size of picture that fills the window.
    fn filling(&self) -> Size {
        let Some(window) = self.window.upgrade() else {
            return edge_for(0);
        };
        let (width, height) = match (window.width(), window.height()) {
            // Not laid out yet.
            (0, _) | (_, 0) => window.default_size(),
            shown => shown,
        };
        let pixels = f64::from(width.max(height)) * self.scale();
        // A window is some thousand pixels wide.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        edge_for(pixels.ceil() as u32)
    }

    fn scale(&self) -> f64 {
        let window = self.window.upgrade();
        let surface = window.and_then(|window| window.surface());
        surface.map_or(1.0, |surface| surface.scale())
    }

    /// Have the gestures on the photo answered.
    fn connect_canvas(self: &Rc<Self>, viewer: &Rc<Viewer>) {
        let is_due = Rc::new(Cell::new(false));
        viewer.canvas.connect(
            glib::clone!(
                #[weak(rename_to = gallery)]
                self,
                move || {
                    // Not while the window is being laid out, and once for all that a frame changes.
                    if is_due.replace(true) {
                        return;
                    }
                    let is_due = Rc::clone(&is_due);
                    glib::idle_add_local_once(glib::clone!(
                        #[weak]
                        gallery,
                        move || {
                            is_due.set(false);
                            let viewer = gallery.viewer.borrow().clone();
                            if let Some(viewer) = viewer {
                                viewer.catch_up();
                                gallery.sharpen(&viewer);
                            }
                        }
                    ));
                }
            ),
            glib::clone!(
                #[weak(rename_to = gallery)]
                self,
                move |step| gallery.answer(Ask::Step(step))
            ),
        );
        let click = gtk4::GestureClick::new();
        click.connect_released(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |_, presses, x, y| {
                let viewer = gallery.viewer.borrow().clone();
                if let Some(viewer) = viewer.filter(|_| presses == 2) {
                    viewer.say(None);
                    viewer.toggle(Some((x, y)));
                    gallery.sharpen(&viewer);
                }
            }
        ));
        viewer.canvas.add_controller(click);
    }

    /// Read a larger picture if the photo is drawn larger than the one that is there. That one stays
    /// until the other comes.
    fn sharpen(self: &Rc<Self>, viewer: &Rc<Viewer>) {
        let size = viewer.needs(self.filling());
        let (Some(size), Some(now)) = (size, viewer.wanted.get()) else {
            return;
        };
        if size != now.size {
            self.read(viewer, Key { size, ..now });
        }
    }

    /// Draw the picture at `key`, at once or when it comes.
    fn read(self: &Rc<Self>, viewer: &Rc<Viewer>, key: Key) {
        viewer.wanted.set(Some(key));
        match self.pictures.get(key) {
            Some(outcome) => self.draw(viewer, key, &outcome),
            None => self.pictures.look_at(Some(key), self.ahead()),
        }
    }

    /// What is read ahead of the user.
    fn ahead(&self) -> Vec<Key> {
        let size = self.filling();
        let ahead = self.browser.borrow().ahead().into_iter();
        ahead.map(|photo| Key { photo, size }).collect()
    }

    /// Show the current photo: at once if its picture is there, and otherwise the best that is, until
    /// it comes. Another photo than before is shown whole.
    fn show_current(self: &Rc<Self>, viewer: &Rc<Viewer>) {
        let (photo, at, count) = {
            let browser = self.browser.borrow();
            let Some(photo) = browser.current().copied() else {
                return;
            };
            (photo, browser.at(), browser.len())
        };
        self.keep_playing();
        let of = |size| Key {
            photo: photo.id,
            size,
        };
        // An undo may have led to another list.
        viewer.page.set_title(&self.title.title());
        let position = self.strings.position(at, count);
        viewer.tell_position(&position, |ask| match ask {
            Ask::Step(step) => self.browser.borrow().can(step),
            Ask::Play => photo.is_video,
            _ => true,
        });
        let filling = self.filling();
        let is_moved = viewer.wanted.get().map(|key| key.photo) != Some(photo.id);
        // The name counts the places, and a stack that is opened or closed changes how many there are
        // while the photo stays.
        let day = photo.day.and_then(|day| text_of(day, "%x"));
        let said = self.strings.cell(&photo, day.as_deref(), at, count);
        viewer.stand_for(&said);
        if is_moved {
            viewer.announce(&self.strings.announcement(&self.graded(), &said));
        }
        self.tell_position();
        self.tell_details(viewer);
        if !is_moved {
            self.sharpen(viewer);
            return;
        }
        viewer.start_over();
        let wanted = of(filling);
        if self.pictures.get(wanted).is_none() {
            match self.pictures.get(of(Size::Tile)) {
                Some(Ok(picture)) => viewer.draw(&picture, Size::Tile.is_whole(&picture)),
                _ => viewer.wait(),
            }
        }
        self.read(viewer, wanted);
        // Also when it was there already.
        self.pictures.look_at(Some(wanted), self.ahead());
    }

    /// Draw the picture that was wanted.
    fn draw(self: &Rc<Self>, viewer: &Rc<Viewer>, key: Key, outcome: &Outcome) {
        match outcome {
            // What a zoom read is better than what fills the window, which may come after it.
            Ok(picture) if viewer.has_better_than(picture) => {}
            Ok(picture) => {
                let is_whole = key.size == Size::Actual || key.size.is_whole(picture);
                viewer.draw(picture, is_whole);
            }
            Err(reason) if key.size == Size::Actual => {
                viewer.keep_to_stored(&self.strings.unreadable(reason));
                // It may not have come yet when the original was asked for.
                let size = viewer.needs(self.filling()).unwrap_or(self.filling());
                self.read(viewer, Key { size, ..key });
                return;
            }
            Err(reason) => {
                let can_be_had = matches!(reason, pictures::Unreadable::NoDecoder(_));
                let reason = self.strings.unreadable(reason);
                viewer.refuse(&reason, can_be_had);
                viewer.announce(&reason);
            }
        }
        if let Some(asked) = viewer.asked.take() {
            let took = asked.elapsed().as_secs_f64() * 1000.0;
            tracing::debug!(
                ?key,
                took_ms = took,
                "the picture that was asked for is drawn"
            );
        }
    }
}

/// `day` as the user's region writes it. The region is the system's, and need not be the language's.
fn text_of(day: Date, format: &str) -> Option<String> {
    let (year, month) = (i32::from(day.year()), i32::from(day.month()));
    let day = glib::DateTime::from_utc(year, month, i32::from(day.day()), 0, 0, 0.0).ok()?;
    day.format(format).ok().map(Into::into)
}

/// A row of the list of what there is to go through.
#[derive(Debug)]
enum Row {
    Heading(String),
    Photos {
        choice: Choice,
        name: String,
        count: usize,
    },
}

/// All photos, the albums and the months.
fn rows(strings: &Strings, shelves: &Shelves) -> Vec<Row> {
    let mut rows = vec![Row::Photos {
        choice: Choice::Everything,
        name: strings.get("app.timeline.level.all"),
        count: shelves.len(),
    }];
    if !shelves.albums().is_empty() {
        rows.push(Row::Heading(strings.get("app.albums.title")));
        rows.extend(shelves.albums().iter().map(|album| Row::Photos {
            choice: Choice::Album(album.id),
            name: album.name.clone(),
            count: shelves.count(&Choice::Album(album.id)),
        }));
    }
    let months = shelves.months();
    if !months.is_empty() {
        rows.push(Row::Heading(strings.get("app.timeline.level.months")));
        rows.extend(months.into_iter().map(|month| {
            let name = month.first.and_then(|first| text_of(first, "%OB %Y"));
            Row::Photos {
                choice: Choice::Month(month.first),
                name: name.unwrap_or_else(|| strings.get("app.viewer.grid.undated")),
                count: month.photos,
            }
        }));
    }
    rows
}

fn draw_row(row: &Row) -> gtk4::ListBoxRow {
    let label = |text: &str| {
        gtk4::Label::builder()
            .label(text)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .build()
    };
    match row {
        Row::Heading(text) => {
            let heading = label(text);
            heading.add_css_class("heading");
            gtk4::ListBoxRow::builder()
                .child(&heading)
                .selectable(false)
                .activatable(false)
                .focusable(false)
                .build()
        }
        Row::Photos { name, count, .. } => {
            let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
            line.append(&label(name));
            let count = gtk4::Label::new(Some(&count.to_string()));
            count.set_css_classes(&["numeric", "dim-label"]);
            line.append(&count);
            gtk4::ListBoxRow::builder().child(&line).build()
        }
    }
}

#[cfg(test)]
mod tests;
