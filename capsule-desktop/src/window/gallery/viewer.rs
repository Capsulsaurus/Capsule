//! The page of one photo: the picture, or why there is none, how to go on, to zoom and to cull, and
//! what is known of the photo.
//!
//! It draws what [`super::Gallery`] tells it to and decides nothing.

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::Instant;

use capsule_app::preview::PreviewImage;
use gtk4::prelude::*;
use gtk4::{Align, glib};
use libadwaita as adw;
use libadwaita::prelude::*;
use uuid::Uuid;

use super::super::previews::how_to;
use super::super::{notice, page_with_bar, show_notice};
use super::bar::{Bar, content, labelled};
use super::canvas::Canvas;
use super::facts;
use crate::browse::Step;
use crate::details::Group;
use crate::pictures::{Key, Size, TILE_EDGE, edge_for};
use crate::strings::Strings;

/// What the user asks of the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ask {
    Step(Step),
    /// Open the video in the system's player.
    Play,
    /// The whole photo.
    Whole,
    /// Each pixel of the photo on one of the screen.
    Pixels,
    Closer,
    Farther,
    /// Show or hide what is known of the photo.
    Details,
}

impl Ask {
    const fn is_zoom(self) -> bool {
        matches!(
            self,
            Self::Whole | Self::Pixels | Self::Closer | Self::Farther
        )
    }
}

/// The page's parts.
#[derive(Debug)]
pub(super) struct Viewer {
    pub(super) page: adw::NavigationPage,
    /// Around the stack and not only the picture, so that something has the keys at every photo.
    pub(super) frame: gtk4::Box,
    /// The picture, the reason or the spinner.
    stack: gtk4::Stack,
    pub(super) canvas: Canvas,
    refusal: adw::StatusPage,
    /// What was asked for and cannot be, while a picture is shown.
    notice: gtk4::Label,
    /// What became of opening a video in the system's player.
    pub(super) player: gtk4::Label,
    position: gtk4::Label,
    /// Culls the photo.
    pub(super) culling: Bar,
    /// Each with what it asks for.
    pub(super) buttons: Vec<(gtk4::Button, Ask)>,
    /// The photo's own pixels were asked for, around this place, and are not here yet.
    pub(super) awaits_pixels: Cell<Option<Option<(f64, f64)>>>,
    /// The photo has no larger picture than the stored one, so that is all a zoom can show.
    pub(super) has_no_more: Cell<bool>,
    /// The picture that is to be shown, once it is there.
    pub(super) wanted: Cell<Option<Key>>,
    /// When the user asked for it.
    pub(super) asked: Cell<Option<Instant>>,
    /// The texture's pixels are kept by the texture, and its size is asked of this.
    drawn: RefCell<Option<PreviewImage>>,
    /// The photo, and what is known of it at its side.
    pub(super) split: adw::OverlaySplitView,
    facts: gtk4::Box,
    /// The photo that the panel is filled for.
    pub(super) detailed: Cell<Option<Uuid>>,
    /// What a group without rows says.
    nothing: String,
}

const PICTURE: &str = "picture";
const REFUSAL: &str = "refusal";
const WAITING: &str = "waiting";

impl Viewer {
    pub(super) fn new(strings: &Strings, title: &str) -> Self {
        let canvas = Canvas::new();
        let refusal = adw::StatusPage::builder()
            .icon_name("image-missing-symbolic")
            .title(strings.get("app.viewer.unreadable.title"))
            .child(&how_to(strings))
            .build();
        let waiting = gtk4::Spinner::builder()
            .spinning(true)
            .halign(Align::Center)
            .valign(Align::Center)
            .width_request(32)
            .height_request(32)
            .build();
        name(&waiting, &strings.get("common.loading"));
        // As large as what it shows: a large picture is not to make room around the reason.
        let stack = gtk4::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .build();
        stack.add_named(&canvas, Some(PICTURE));
        stack.add_named(&refusal, Some(REFUSAL));
        stack.add_named(&waiting, Some(WAITING));
        // It has the keys, so to a screen reader it is the photo.
        let frame = gtk4::Box::builder()
            .vexpand(true)
            .focusable(true)
            .accessible_role(gtk4::AccessibleRole::Img)
            .build();
        frame.append(&stack);

        let button = |icon: &str, key: &str, ask: Ask| {
            let label = strings.get(key);
            if matches!(ask, Ask::Play | Ask::Whole | Ask::Pixels) {
                return labelled(icon, &label);
            }
            // An arrow, a plus and a minus say it by themselves.
            let button = gtk4::Button::builder()
                .icon_name(icon)
                .tooltip_text(&label)
                .css_classes(["flat"])
                .build();
            name(&button, &label);
            button
        };
        let buttons = [
            (
                "go-previous-symbolic",
                "app.viewer.previous_photo",
                Ask::Step(Step::Previous),
            ),
            (
                "go-next-symbolic",
                "app.viewer.next_photo",
                Ask::Step(Step::Next),
            ),
            (
                "media-playback-start-symbolic",
                "app.viewer.player.open",
                Ask::Play,
            ),
            ("zoom-out-symbolic", "app.viewer.zoom_out", Ask::Farther),
            ("zoom-fit-best-symbolic", "app.viewer.zoom_fit", Ask::Whole),
            (
                "zoom-original-symbolic",
                "app.viewer.zoom_actual",
                Ask::Pixels,
            ),
            ("zoom-in-symbolic", "app.viewer.zoom_in", Ask::Closer),
        ];
        let buttons = buttons.map(|(icon, key, ask)| (button(icon, key, ask), ask));
        let position = gtk4::Label::builder()
            .css_classes(["numeric"])
            .margin_start(12)
            .margin_end(12)
            .build();
        let bar = gtk4::CenterBox::new();
        bar.add_css_class("toolbar");
        let [steps, zooms] = [(); 2].map(|()| gtk4::Box::new(gtk4::Orientation::Horizontal, 6));
        for (button, ask) in &buttons {
            let side = if matches!(ask, Ask::Step(_)) {
                &steps
            } else {
                &zooms
            };
            side.append(button);
        }
        bar.set_start_widget(Some(&steps));
        bar.set_center_widget(Some(&position));
        bar.set_end_widget(Some(&zooms));

        let trouble = notice();
        let culling = Bar::new(strings);
        let body = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        body.append(&frame);
        body.append(&trouble);
        let player = notice();
        body.append(&player);
        body.append(&culling.root);
        body.append(&bar);

        let facts = gtk4::Box::new(gtk4::Orientation::Vertical, 18);
        for side in ["margin-start", "margin-end", "margin-top", "margin-bottom"] {
            facts.set_property(side, 12);
        }
        let side = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .child(&facts)
            .build();
        let bin = |child: &gtk4::Widget| {
            // The least that libadwaita makes a window for.
            adw::BreakpointBin::builder()
                .width_request(360)
                .height_request(200)
                .child(child)
                .build()
        };
        // Beside the panel there is less room for the buttons, which then go below each other.
        let photo = bin(body.upcast_ref());
        let narrow = breakpoint(850.0);
        let below = gtk4::Orientation::Vertical.to_value();
        narrow.add_setter(&culling.groups, "orientation", Some(&below));
        photo.add_breakpoint(narrow);
        let split = adw::OverlaySplitView::builder()
            .content(&photo)
            .sidebar(&side)
            .sidebar_position(gtk4::PackType::End)
            .show_sidebar(false)
            .build();
        // In a narrow window the panel goes over the photo.
        let view = bin(split.upcast_ref());
        let narrow = breakpoint(700.0);
        narrow.add_setter(&split, "collapsed", Some(&true.to_value()));
        view.add_breakpoint(narrow);

        let back = strings.get("app.viewer.back");
        let (page, header) = page_with_bar(Some(&back), None, title, &view);
        let label = strings.get("app.viewer.details");
        let toggle = gtk4::ToggleButton::builder()
            .child(&content("document-properties-symbolic", &label))
            .tooltip_text(&label)
            .build();
        name(&toggle, &label);
        split
            .bind_property("show-sidebar", &toggle, "active")
            .bidirectional()
            .sync_create()
            .build();
        header.pack_end(&toggle);
        Self {
            page,
            frame,
            stack,
            canvas,
            refusal,
            notice: trouble,
            player,
            position,
            culling,
            buttons: buttons.into(),
            awaits_pixels: Cell::default(),
            has_no_more: Cell::default(),
            wanted: Cell::default(),
            asked: Cell::default(),
            drawn: RefCell::default(),
            split,
            facts,
            detailed: Cell::default(),
            nothing: strings.get("app.viewer.details.none"),
        }
    }

    /// Say where the user is, also to a screen reader.
    pub(super) fn tell_position(&self, position: &str, can: impl Fn(Ask) -> bool) {
        self.position.set_label(position);
        for (button, ask) in &self.buttons {
            if !ask.is_zoom() {
                button.set_sensitive(can(*ask));
            }
            if *ask == Ask::Play {
                button.set_visible(can(*ask));
            }
        }
    }

    /// Fill the panel.
    pub(super) fn tell(&self, groups: &[Group]) {
        while let Some(old) = self.facts.first_child() {
            self.facts.remove(&old);
        }
        for group in groups {
            self.facts.append(&facts::draw(group, &self.nothing));
        }
    }

    /// Name the photo that is shown.
    pub(super) fn stand_for(&self, photo: &str) {
        name(&self.frame, photo);
    }

    /// Say what the photo was given.
    pub(super) fn grade(&self, graded: &str) {
        let graded = gtk4::accessible::Property::Description(graded);
        self.frame.update_property(&[graded]);
    }

    pub(super) fn announce(&self, text: &str) {
        let priority = gtk4::AccessibleAnnouncementPriority::Medium;
        self.frame.announce(text, priority);
    }

    /// Say what could not be done, or take that away.
    pub(super) fn say(&self, text: Option<&str>) {
        show_notice(&self.notice, text);
    }

    /// There is nothing to show yet.
    pub(super) fn wait(&self) {
        self.drawn.take();
        self.canvas.clear();
        self.stack.set_visible_child_name(WAITING);
        self.tell_zoom();
    }

    /// Say why there is no picture, once. `can_be_had` when a decoder can be installed.
    pub(super) fn refuse(&self, reason: &str, can_be_had: bool) {
        self.wait();
        self.say(None);
        // A description is markup.
        let reason = glib::markup_escape_text(reason);
        self.refusal.set_description(Some(&reason));
        if let Some(how) = self.refusal.child() {
            how.set_visible(can_be_had);
        }
        self.stack.set_visible_child_name(REFUSAL);
    }

    /// Draw `picture`, the `whole` of the photo or a smaller one of it.
    pub(super) fn draw(&self, picture: &PreviewImage, whole: bool) {
        let size = (picture.width, picture.height);
        let own = if whole { Some(size) } else { self.canvas.own() };
        // The same pixels are on the graphics card already.
        let mut drawn = self.drawn.borrow_mut();
        let is_drawn = drawn
            .as_ref()
            .is_some_and(|drawn| Arc::ptr_eq(&drawn.rgba, &picture.rgba));
        if is_drawn {
            self.canvas.learn(own);
        } else {
            self.canvas.draw(picture, own);
            *drawn = Some(picture.clone());
        }
        drop(drawn);
        self.stack.set_visible_child_name(PICTURE);
        self.catch_up();
    }

    // ── Its zoom ───────────────────────────────────────────────────────────────────────────────

    /// The next photo is another one: it is shown whole, and any picture of it is better than what is
    /// drawn now.
    pub(super) fn start_over(&self) {
        self.drawn.take();
        self.canvas.start_over();
        self.awaits_pixels.set(None);
        self.has_no_more.set(false);
    }

    /// The original gave no picture, for this `reason`: a zoom shows what is stored of the photo.
    pub(super) fn keep_to_stored(&self, reason: &str) {
        self.has_no_more.set(true);
        self.awaits_pixels.set(None);
        self.say(Some(reason));
        self.tell_zoom();
    }

    /// Go to the photo's own pixels if they were asked for and are here now, and say where the zoom can
    /// go.
    pub(super) fn catch_up(&self) {
        if let (Some(at), Some(actual)) = (self.awaits_pixels.get(), self.canvas.actual()) {
            self.awaits_pixels.set(None);
            self.canvas.glide_to(actual, at);
        }
        self.tell_zoom();
    }

    /// Show the photo's own pixels, one on each of the screen, around `at`. If nobody knows yet how
    /// many it has, or the page is not laid out yet, that waits.
    fn zoom_to_pixels(&self, at: Option<(f64, f64)>) {
        match self.canvas.actual() {
            Some(actual) => self.canvas.glide_to(actual, at),
            None => self.awaits_pixels.set(Some(at)),
        }
    }

    /// Do what a key or a button asks of the zoom. Nothing without a picture.
    pub(super) fn zoom(&self, ask: Ask) {
        if !self.has_picture() {
            return;
        }
        self.awaits_pixels.set(None);
        match ask {
            Ask::Whole => self.canvas.glide_to(1.0, None),
            Ask::Pixels => self.zoom_to_pixels(None),
            Ask::Closer => self.canvas.closer(),
            Ask::Farther => self.canvas.farther(),
            Ask::Step(_) | Ask::Play | Ask::Details => {}
        }
        self.tell_zoom();
    }

    /// The user clicked or tapped twice `at` this place: from the whole photo to its pixels, or back.
    pub(super) fn toggle(&self, at: Option<(f64, f64)>) {
        if !self.has_picture() {
            return;
        }
        if self.canvas.is_whole() && self.awaits_pixels.get().is_none() {
            self.zoom_to_pixels(at);
        } else {
            self.awaits_pixels.set(None);
            self.canvas.glide_to(1.0, at);
        }
        self.tell_zoom();
    }

    fn has_picture(&self) -> bool {
        self.stack.visible_child_name().as_deref() == Some(PICTURE)
    }

    /// Whether the zoom can go where `ask` says.
    fn can_zoom(&self, ask: Ask) -> bool {
        let is_waiting = self.awaits_pixels.get().is_some();
        self.has_picture()
            && match ask {
                Ask::Whole | Ask::Farther => is_waiting || !self.canvas.is_whole(),
                Ask::Pixels => !is_waiting && !self.canvas.is_actual(),
                Ask::Closer => self.canvas.can_be_closer(),
                Ask::Step(_) | Ask::Play | Ask::Details => true,
            }
    }

    /// Say on the buttons where the zoom can go.
    pub(super) fn tell_zoom(&self) {
        for (button, ask) in &self.buttons {
            if ask.is_zoom() {
                button.set_sensitive(self.can_zoom(*ask));
            }
        }
    }

    /// The size of picture that is to be read for how large the photo is drawn now, where `filling` is
    /// that for the whole of it. `None` when what is drawn is enough.
    pub(super) fn needs(&self, filling: Size) -> Option<Size> {
        if self.awaits_pixels.get().is_some() {
            return Some(Size::Actual);
        }
        let drawn = self.canvas.drawn();
        if !self.has_picture() || self.canvas.own() == Some(drawn) {
            return None;
        }
        let needed = if self.canvas.is_whole() {
            edge(filling)
        } else {
            self.canvas.needed()
        };
        // A pixel more than there are, from a fraction, is none.
        if needed <= f64::from(drawn.0.max(drawn.1)) + 1.0 {
            return None;
        }
        // Few pixels are more than a window has.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let stored = edge_for(needed.ceil() as u32);
        Some(if needed <= edge(stored) || self.has_no_more.get() {
            stored
        } else {
            Size::Actual
        })
    }

    /// Whether `picture` is no better than what is drawn of the photo.
    pub(super) fn has_better_than(&self, picture: &PreviewImage) -> bool {
        self.has_picture() && self.canvas.drawn() > (picture.width, picture.height)
    }
}

/// How many pixels a picture of `size` has along its longer side, at most.
fn edge(size: Size) -> f64 {
    match size {
        Size::Tile => f64::from(TILE_EDGE),
        Size::Screen(edge) => f64::from(edge),
        Size::Actual => f64::INFINITY,
    }
}

/// The width up to which a window is narrow, in units that grow with the text.
pub(super) fn breakpoint(width: f64) -> adw::Breakpoint {
    adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        width,
        adw::LengthUnit::Sp,
    ))
}

/// Give `widget` the name that a screen reader says.
pub(in crate::window) fn name(widget: &impl IsA<gtk4::Accessible>, label: &str) {
    widget.update_property(&[gtk4::accessible::Property::Label(label)]);
}

/// Give `button` its name. The keys go to a button inside it, which has to have one too.
pub(super) fn name_menu(button: &gtk4::MenuButton, label: &str) {
    name(button, label);
    if let Some(inner) = button.first_child() {
        name(&inner, label);
    }
}
