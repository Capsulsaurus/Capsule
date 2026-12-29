//! The open library's photos: the list of what there is to go through, the grid, and the page of one
//! photo.
//!
//! [`Browser`] knows the photos and which is the current one, and [`Pictures`] has their pixels. The
//! gallery is what draws the two. Nothing here waits: a picture that is not there yet is asked for,
//! and drawn when it comes ([`Gallery::picture_ready`]).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::channel;
use std::sync::{Arc, Weak};
use std::time::Instant;

use capsule_app::session::Session;
use capsule_core::media::RawshiftDecoder;
use capsule_i18n::Value;
use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{gdk, gio, glib};
use jiff::civil::Date;
use libadwaita as adw;
use libadwaita::prelude::*;
use uuid::Uuid;

use super::{Window, notice, show_notice};
use crate::browse::{self, Browser, Choice, Found, Shelves, Step};
use crate::pictures::{self, Key, Outcome, Pictures, Reader, Size, edge_for};
use crate::strings::Strings;
use crate::zoom::Zoom;

mod photos;
mod player;
mod tile;
mod viewer;

use photos::PhotoCount;
use player::Playing;
use tile::Tile;
use viewer::{Ask, Viewer};

/// The pages of what the grid shows.
const PHOTOS: &str = "photos";
const NOTHING: &str = "nothing";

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
    pictures: Pictures,
    browser: RefCell<Browser>,

    count: PhotoCount,
    selection: gtk4::SingleSelection,
    /// The list is being replaced, so what the selection says is of neither.
    is_replacing: Cell<bool>,
    grid: gtk4::GridView,
    /// The cells on the screen, by their photo.
    tiles: RefCell<HashMap<Uuid, (Tile, gtk4::ListItem)>>,
    title: adw::WindowTitle,
    stack: gtk4::Stack,
    nothing: adw::StatusPage,
    position: gtk4::Label,

    lists: gtk4::ListBox,
    /// What each row of `lists` shows.
    rows: Vec<Row>,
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
        let reader = Arc::new(Reader::new(Arc::clone(session), RawshiftDecoder));
        let pictures = Pictures::start(
            pictures::KEPT,
            {
                let reader = Arc::clone(&reader);
                move |key| reader.read(key)
            },
            {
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
            },
        )?;

        let count = PhotoCount::new();
        let selection = gtk4::SingleSelection::new(Some(count.clone()));
        let grid = gtk4::GridView::builder()
            .model(&selection)
            .min_columns(1)
            .max_columns(24)
            .build();
        let rows = rows(&strings, &shelves);
        let lists = gtk4::ListBox::builder()
            .css_classes(["navigation-sidebar"])
            .build();
        for row in &rows {
            lists.append(&draw_row(row));
        }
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
            browser: RefCell::new(Browser::new(Arc::new(shelves))),
            count,
            selection,
            is_replacing: Cell::default(),
            grid,
            tiles: RefCell::default(),
            title: adw::WindowTitle::new("", ""),
            stack: gtk4::Stack::builder().vexpand(true).build(),
            nothing: adw::StatusPage::builder()
                .icon_name("image-x-generic-symbolic")
                .build(),
            position: gtk4::Label::builder()
                .css_classes(["numeric", "dim-label"])
                .margin_top(6)
                .margin_bottom(6)
                .build(),
            lists,
            rows,
            search,
            search_notice: notice(),
            searched: RefCell::default(),
            searches: Cell::default(),
            answered: RefCell::default(),
            playing: Playing::new(),
            viewer: RefCell::default(),
            strings,
        });
        gallery.lay_out(name, below);
        gallery.connect();
        gallery.choose_row(0);
        Ok(gallery)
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
        bar.set_title_widget(Some(&self.title));
        let content = adw::ToolbarView::new();
        content.add_top_bar(&bar);
        content.set_content(Some(&self.stack));
        content.add_bottom_bar(&self.playing.notice);
        content.add_bottom_bar(&self.position);
        self.split.set_sidebar(Some(&sidebar));
        self.split.set_content(Some(&content));
        // In a narrow window the lists go over the grid.
        let narrow = adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            600.0,
            adw::LengthUnit::Sp,
        );
        let narrow = adw::Breakpoint::new(narrow);
        narrow.add_setter(&self.split, "collapsed", Some(&true.to_value()));
        self.view.add_breakpoint(narrow);
        self.view.set_child(Some(&self.split));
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
        let keys = gtk4::EventControllerKey::new();
        keys.connect_key_pressed(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, held| {
                // The other keys of the page of one photo mean nothing here.
                if ask_of(key, held, false) != Some(Ask::Play) {
                    return glib::Propagation::Proceed;
                }
                gallery.play();
                glib::Propagation::Stop
            }
        ));
        self.grid.add_controller(keys);
        self.selection.connect_selected_notify(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |selection| {
                if !gallery.is_replacing.get() {
                    let at = selection.selected() as usize;
                    gallery.browser.borrow_mut().go_to(at);
                    gallery.tell_position();
                }
            }
        ));
        self.lists.connect_row_activated(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move |_, row| {
                if let Ok(row) = usize::try_from(row.index()) {
                    gallery.search.set_text("");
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
                    gallery.forget_search();
                    // Emptied while a search is shown, which has no row.
                    if gallery.lists.selected_row().is_none() {
                        gallery.choose_row(0);
                    }
                }
            }
        ));
    }

    /// Show the photos of the row at `row`.
    fn choose_row(&self, row: usize) {
        let Some(Row::Photos { choice, name, .. }) = self.rows.get(row) else {
            return;
        };
        let at = i32::try_from(row).ok();
        let at = at.and_then(|at| self.lists.row_at_index(at));
        self.lists.select_row(at.as_ref());
        // The answer of a search that still runs is for a list that is left.
        self.forget_search();
        self.choose(choice, name, "app.timeline.empty.title");
    }

    /// Drop the answer of the newest search, whether it came or not.
    fn forget_search(&self) {
        self.searches.set(self.searches.get() + 1);
        self.answered.take();
    }

    /// Show the photos of `choice`, under `title`, or the string at `nothing` where there are none.
    fn choose(&self, choice: &Choice, title: &str, nothing: &str) {
        self.browser.borrow_mut().choose(choice);
        let (count, at) = {
            let browser = self.browser.borrow();
            (browser.len(), browser.at())
        };
        // The cells ask the browser while they change, so it is free to be read by now.
        self.is_replacing.set(true);
        self.count.replace(count);
        self.is_replacing.set(false);
        self.title.set_title(title);
        self.title.set_subtitle(&self.strings.photo_count(count));
        self.nothing.set_title(&self.strings.get(nothing));
        let shown = if count == 0 { NOTHING } else { PHOTOS };
        self.stack.set_visible_child_name(shown);
        self.select(at);
        self.tell_position();
    }

    /// Select the photo at `at` in the grid, and scroll to it.
    fn select(&self, at: usize) {
        if at < self.browser.borrow().len()
            && let Ok(at) = u32::try_from(at)
        {
            let flags = gtk4::ListScrollFlags::SELECT | gtk4::ListScrollFlags::FOCUS;
            self.grid.scroll_to(at, flags, None);
        }
    }

    fn find(self: &Rc<Self>, text: String) {
        if text.trim().is_empty() {
            self.choose_row(0);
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
                self.lists.unselect_all();
                let choice = Choice::Found(found.ids);
                self.choose(&choice, title, "app.search.empty.title");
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

    /// Say below the grid where its current photo is.
    fn tell_position(&self) {
        self.keep_playing();
        let browser = self.browser.borrow();
        let text = browser
            .current()
            .map(|_| self.strings.position(browser.at(), browser.len()));
        self.position.set_label(text.as_deref().unwrap_or_default());
    }

    // ── The cells ──────────────────────────────────────────────────────────────────────────────

    /// Give a cell that came on the screen its photo.
    fn bind(&self, item: &gtk4::ListItem) {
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
        item.set_accessible_description("");
        tile.stand_for(Some(photo.id));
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

    fn fill(&self, (tile, item): &(Tile, gtk4::ListItem), outcome: &Outcome) {
        match outcome {
            Ok(picture) => tile.show(picture),
            Err(reason) => {
                let is_video = *reason == pictures::Unreadable::Video;
                let reason = self.strings.unreadable(reason);
                tile.refuse(is_video, &reason);
                item.set_accessible_description(&reason);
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
        viewer.connect_pointer(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            move || {
                let zoom = gallery.viewer.borrow().as_ref().map(|v| v.zoom());
                gallery.answer(match zoom {
                    Some(Zoom::Fit) => Ask::Closer,
                    _ => Ask::Zoom(Zoom::Fit),
                });
            }
        ));
        let keys = gtk4::EventControllerKey::new();
        // Before the scrolled picture, which would take the arrows for itself.
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        keys.connect_key_pressed(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, held| {
                let is_right_to_left = gallery.grid.direction() == gtk4::TextDirection::Rtl;
                match ask_of(key, held, is_right_to_left) {
                    Some(ask) => {
                        gallery.answer(ask);
                        glib::Propagation::Stop
                    }
                    None => glib::Propagation::Proceed,
                }
            }
        ));
        viewer.page.add_controller(keys);
        // The window was made larger, or smaller, so another size of picture may fill it.
        viewer
            .scroller
            .hadjustment()
            .connect_page_size_notify(glib::clone!(
                #[weak(rename_to = gallery)]
                self,
                move |_| {
                    // Not while the window is being laid out.
                    glib::idle_add_local_once(glib::clone!(
                        #[weak]
                        gallery,
                        move || gallery.resized()
                    ));
                }
            ));
        viewer.page.connect_shown(glib::clone!(
            #[weak(rename_to = scroller)]
            viewer.scroller,
            move |_| {
                scroller.grab_focus();
            }
        ));
        self.playing.repeat_on(&viewer.player);
        viewer.asked.set(Some(Instant::now()));
        self.viewer.replace(Some(Rc::clone(&viewer)));
        self.show_current(&viewer);
        window.imp().pages.push(&viewer.page);
    }

    /// The page of one photo was left. The grid is where the user went.
    pub(super) fn left(&self, page: &adw::NavigationPage) {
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
        let at = self.browser.borrow().at();
        self.select(at);
        let answered = self.answered.take();
        if let Some((title, found)) = answered {
            self.show_found(&title, found);
        }
    }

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
            Ask::Step(step) => self.browser.borrow_mut().step(step),
            Ask::Zoom(to) => viewer.zoom_to(to),
            Ask::Closer => viewer.zoom_to(viewer.zoom().closer()),
            Ask::Farther => viewer.zoom_to(viewer.zoom().farther()),
        };
        if !is_new {
            return;
        }
        if matches!(ask, Ask::Step(_)) {
            viewer.is_only_whole.set(false);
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

    /// How many pixels of the screen there are to one of the window's units.
    fn scale(&self) -> f64 {
        let window = self.window.upgrade();
        let surface = window.and_then(|window| window.surface());
        surface.map_or(1.0, |surface| surface.scale())
    }

    fn resized(self: &Rc<Self>) {
        let Some(viewer) = self.viewer.borrow().clone() else {
            return;
        };
        let wanted = viewer.wanted.get().map(|key| key.size);
        if matches!(wanted, Some(Size::Screen(_))) && wanted != Some(self.filling()) {
            self.show_current(&viewer);
        }
    }

    /// Show the current photo at the zoom that is chosen: at once if its picture is there, and
    /// otherwise the best that is, until it comes.
    fn show_current(self: &Rc<Self>, viewer: &Rc<Viewer>) {
        let (photo, at, count, ahead) = {
            let browser = self.browser.borrow();
            let Some(photo) = browser.current().copied() else {
                return;
            };
            (photo, browser.at(), browser.len(), browser.ahead())
        };
        self.keep_playing();
        let of = |size| Key {
            photo: photo.id,
            size,
        };
        // Known before anything is drawn, so that what follows is for one picture and not for two.
        if viewer.zoom() != Zoom::Fit
            && let Some(Err(reason)) = self.pictures.get(of(Size::Actual))
        {
            self.keep_whole(viewer, &reason);
        }
        let position = self.strings.position(at, count);
        viewer.tell_position(&position, |ask| {
            let zoom = viewer.zoom();
            match ask {
                Ask::Step(step) => self.browser.borrow().can(step),
                Ask::Play => photo.is_video,
                Ask::Zoom(to) => zoom != to,
                Ask::Closer => zoom.closer() != zoom,
                Ask::Farther => zoom.farther() != zoom,
            }
        });
        let filling = self.filling();
        let wanted = of(match viewer.zoom() {
            Zoom::Fit => filling,
            Zoom::Pixels(_) => Size::Actual,
        });
        let is_moved = viewer.wanted.replace(Some(wanted)).map(|key| key.photo) != Some(photo.id);
        if is_moved {
            let day = photo.day.and_then(|day| text_of(day, "%x"));
            let said = self.strings.cell(&photo, day.as_deref(), at, count);
            viewer.announce(&said);
        }
        match self.pictures.get(wanted) {
            Some(outcome) => self.draw(viewer, wanted, &outcome),
            None if is_moved => {
                let smaller = [filling, Size::Tile].map(|size| (size, self.pictures.get(of(size))));
                let smaller = smaller
                    .into_iter()
                    .find_map(|(size, got)| Some((size, got?.ok()?)));
                match smaller {
                    Some((size, picture)) => {
                        viewer.draw_fitting(&picture, size.is_whole(&picture));
                    }
                    None => viewer.wait(),
                }
            }
            // The picture that is there stays until a better one comes.
            None => {}
        }
        let ahead = ahead.into_iter().map(|photo| Key {
            photo,
            size: filling,
        });
        self.pictures.look_at(Some(wanted), ahead);
    }

    /// Show the current photo whole, and say why it cannot be larger. The zoom that was chosen holds
    /// for the next photo. Without any picture the page itself says why, and takes this away.
    fn keep_whole(&self, viewer: &Viewer, reason: &pictures::Unreadable) {
        viewer.is_only_whole.set(true);
        viewer.say(Some(&self.strings.unreadable(reason)));
    }

    /// Draw the picture that was wanted.
    fn draw(self: &Rc<Self>, viewer: &Rc<Viewer>, key: Key, outcome: &Outcome) {
        match (outcome, key.size) {
            (Ok(picture), size) => {
                let zoomed = viewer
                    .zoom()
                    .size(picture.width, picture.height, self.scale());
                match zoomed {
                    Some(zoomed) => viewer.draw_at(picture, zoomed),
                    None => viewer.draw_fitting(picture, size.is_whole(picture)),
                }
            }
            (Err(reason), Size::Actual) => {
                self.keep_whole(viewer, reason);
                // This draws what there is, or asks for it. Nothing is drawn yet for this key.
                self.show_current(viewer);
                return;
            }
            (Err(reason), _) => {
                let reason = self.strings.unreadable(reason);
                viewer.refuse(&reason);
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

/// What a key asks of the page of one photo.
fn ask_of(key: gdk::Key, held: gdk::ModifierType, is_right_to_left: bool) -> Option<Ask> {
    let with_others = gdk::ModifierType::CONTROL_MASK
        | gdk::ModifierType::ALT_MASK
        | gdk::ModifierType::SUPER_MASK;
    if held.intersects(with_others) {
        return None;
    }
    let (onward, back) = if is_right_to_left {
        (Step::Previous, Step::Next)
    } else {
        (Step::Next, Step::Previous)
    };
    Some(match key {
        gdk::Key::Right | gdk::Key::KP_Right => Ask::Step(onward),
        gdk::Key::Left | gdk::Key::KP_Left => Ask::Step(back),
        gdk::Key::o | gdk::Key::O => Ask::Play,
        gdk::Key::plus | gdk::Key::equal | gdk::Key::KP_Add => Ask::Closer,
        gdk::Key::minus | gdk::Key::KP_Subtract => Ask::Farther,
        gdk::Key::_0 | gdk::Key::KP_0 => Ask::Zoom(Zoom::Fit),
        gdk::Key::_1 | gdk::Key::KP_1 => Ask::Zoom(Zoom::Pixels(1)),
        _ => return None,
    })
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
            count: album.len(),
        }));
    }
    if !shelves.months().is_empty() {
        rows.push(Row::Heading(strings.get("app.timeline.level.months")));
        rows.extend(shelves.months().iter().map(|month| {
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
