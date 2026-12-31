//! The page of one photo: the picture, or why there is none, how to go on, to zoom and to cull, and
//! what is known of the photo.
//!
//! It draws what [`super::Gallery`] tells it to and decides nothing.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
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
use super::facts;
use super::tile::texture;
use crate::browse::Step;
use crate::details::Group;
use crate::pictures::Key;
use crate::strings::Strings;
use crate::zoom::Zoom;

/// What the user asks of the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ask {
    Step(Step),
    /// Open the video in the system's player.
    Play,
    Zoom(Zoom),
    Closer,
    Farther,
    /// Show or hide what is known of the photo.
    Details,
}

/// The page's parts.
#[derive(Debug)]
pub(super) struct Viewer {
    pub(super) page: adw::NavigationPage,
    /// Around the stack and not only the picture, so that something has the keys at every photo.
    pub(super) scroller: gtk4::ScrolledWindow,
    /// The picture, the reason or the spinner.
    stack: gtk4::Stack,
    picture: gtk4::Picture,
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
    /// The zoom that was chosen, which is kept from photo to photo.
    chosen: Cell<Zoom>,
    /// The current photo has no larger picture, so it is shown whole whatever was chosen.
    pub(super) is_only_whole: Cell<bool>,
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
        let picture = gtk4::Picture::builder()
            .accessible_role(gtk4::AccessibleRole::Presentation)
            .build();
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
        stack.add_named(&picture, Some(PICTURE));
        stack.add_named(&refusal, Some(REFUSAL));
        stack.add_named(&waiting, Some(WAITING));
        // It has the keys, so to a screen reader it is the photo.
        let scroller = gtk4::ScrolledWindow::builder()
            .child(&stack)
            .vexpand(true)
            .focusable(true)
            .accessible_role(gtk4::AccessibleRole::Img)
            .build();

        let button = |icon: &str, key: &str, ask: Ask| {
            let label = strings.get(key);
            if matches!(ask, Ask::Play | Ask::Zoom(_)) {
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
            (
                "zoom-fit-best-symbolic",
                "app.viewer.zoom_fit",
                Ask::Zoom(Zoom::Fit),
            ),
            (
                "zoom-original-symbolic",
                "app.viewer.zoom_actual",
                Ask::Zoom(Zoom::Pixels(1)),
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
        body.append(&scroller);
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
            scroller,
            stack,
            picture,
            refusal,
            notice: trouble,
            player,
            position,
            culling,
            buttons: buttons.into(),
            chosen: Cell::default(),
            is_only_whole: Cell::default(),
            wanted: Cell::default(),
            asked: Cell::default(),
            drawn: RefCell::default(),
            split,
            facts,
            detailed: Cell::default(),
            nothing: strings.get("app.viewer.details.none"),
        }
    }

    /// The zoom that the current photo is shown at.
    pub(super) fn zoom(&self) -> Zoom {
        if self.is_only_whole.get() {
            Zoom::Fit
        } else {
            self.chosen.get()
        }
    }

    /// Choose a zoom, for the photos after this one too. Whether that is another than the current
    /// photo is shown at.
    pub(super) fn zoom_to(&self, zoom: Zoom) -> bool {
        let is_new = self.zoom() != zoom;
        // A photo that is only shown whole may hide another choice, which this replaces as well.
        self.chosen.set(zoom);
        if is_new {
            self.is_only_whole.set(false);
        }
        is_new
    }

    /// Say where the user is, also to a screen reader.
    pub(super) fn tell_position(&self, position: &str, can: impl Fn(Ask) -> bool) {
        self.position.set_label(position);
        for (button, ask) in &self.buttons {
            button.set_sensitive(can(*ask));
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
        name(&self.scroller, photo);
    }

    /// Say what the photo was given.
    pub(super) fn grade(&self, graded: &str) {
        let graded = gtk4::accessible::Property::Description(graded);
        self.scroller.update_property(&[graded]);
    }

    pub(super) fn announce(&self, text: &str) {
        let priority = gtk4::AccessibleAnnouncementPriority::Medium;
        self.scroller.announce(text, priority);
    }

    /// Say what could not be done, or take that away.
    pub(super) fn say(&self, text: Option<&str>) {
        show_notice(&self.notice, text);
    }

    /// There is nothing to show yet.
    pub(super) fn wait(&self) {
        self.drawn.take();
        self.picture.set_paintable(gtk4::gdk::Paintable::NONE);
        self.stack.set_visible_child_name(WAITING);
    }

    /// Say why there is no picture, once, and take away what zooms one. `can_be_had` when a decoder
    /// can be installed.
    pub(super) fn refuse(&self, reason: &str, can_be_had: bool) {
        self.wait();
        self.say(None);
        for (button, ask) in &self.buttons {
            if !matches!(ask, Ask::Step(_) | Ask::Play) {
                button.set_sensitive(false);
            }
        }
        // A description is markup.
        let reason = glib::markup_escape_text(reason);
        self.refusal.set_description(Some(&reason));
        if let Some(how) = self.refusal.child() {
            how.set_visible(can_be_had);
        }
        self.stack.set_visible_child_name(REFUSAL);
    }

    /// Draw `picture` to fill the window, or no larger than it is when it is the `whole` of a small
    /// photo.
    pub(super) fn draw_fitting(&self, picture: &PreviewImage, whole: bool) {
        self.picture.set_content_fit(if whole {
            gtk4::ContentFit::ScaleDown
        } else {
            gtk4::ContentFit::Contain
        });
        self.picture.set_halign(Align::Fill);
        self.picture.set_valign(Align::Fill);
        self.picture.set_size_request(-1, -1);
        self.draw(picture);
    }

    /// Draw `picture` at `size`, with what was in the middle of the window in the middle still.
    pub(super) fn draw_at(&self, picture: &PreviewImage, size: (i32, i32)) {
        let middles = self.adjustments().map(|side| middle(&side));
        self.picture.set_content_fit(gtk4::ContentFit::Fill);
        self.picture.set_halign(Align::Center);
        self.picture.set_valign(Align::Center);
        self.picture.set_size_request(size.0, size.1);
        self.draw(picture);
        // The new size is known after the next frame is laid out.
        let was_laid_out = Cell::new(false);
        self.scroller.add_tick_callback(move |scroller, _| {
            if !was_laid_out.replace(true) {
                return glib::ControlFlow::Continue;
            }
            let sides = [scroller.hadjustment(), scroller.vadjustment()];
            for (side, middle) in sides.iter().zip(middles) {
                side.set_value(middle * side.upper() - side.page_size() / 2.0);
            }
            glib::ControlFlow::Break
        });
    }

    fn draw(&self, picture: &PreviewImage) {
        // A zoom step draws the same pixels, which are on the graphics card already.
        let mut drawn = self.drawn.borrow_mut();
        let is_drawn = drawn
            .as_ref()
            .is_some_and(|drawn| Arc::ptr_eq(&drawn.rgba, &picture.rgba));
        if !is_drawn {
            self.picture.set_paintable(Some(&texture(picture)));
            *drawn = Some(picture.clone());
        }
        self.stack.set_visible_child_name(PICTURE);
    }

    fn adjustments(&self) -> [gtk4::Adjustment; 2] {
        [self.scroller.hadjustment(), self.scroller.vadjustment()]
    }

    /// Let the pointer pull a picture that is larger than the window, and have `toggle` called on a
    /// double click.
    pub(super) fn connect_pointer(&self, toggle: impl Fn() + 'static) {
        let drag = gtk4::GestureDrag::new();
        let scroller = self.scroller.downgrade();
        let start = Rc::new(Cell::new((0.0, 0.0)));
        drag.connect_drag_begin(glib::clone!(
            #[strong]
            start,
            #[strong]
            scroller,
            move |_, _, _| {
                if let Some(scroller) = scroller.upgrade() {
                    let (x, y) = (scroller.hadjustment(), scroller.vadjustment());
                    start.set((x.value(), y.value()));
                }
            }
        ));
        drag.connect_drag_update(move |_, x, y| {
            if let Some(scroller) = scroller.upgrade() {
                let from = start.get();
                scroller.hadjustment().set_value(from.0 - x);
                scroller.vadjustment().set_value(from.1 - y);
            }
        });
        self.scroller.add_controller(drag);
        let click = gtk4::GestureClick::new();
        click.connect_released(move |_, presses, _, _| {
            if presses == 2 {
                toggle();
            }
        });
        self.scroller.add_controller(click);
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

/// Where the middle of the window is on a side of the picture, from 0 to 1.
fn middle(side: &gtk4::Adjustment) -> f64 {
    if side.upper() <= side.page_size() {
        return 0.5;
    }
    (side.value() + side.page_size() / 2.0) / side.upper()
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
