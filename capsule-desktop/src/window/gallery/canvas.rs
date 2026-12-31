//! The photo of the single view, drawn as large as the user has it and where they moved it, and the
//! gestures that do both: the wheel, two fingers on a touchpad or a screen, and a drag.
//!
//! [`crate::zoom`] has the geometry.

use std::cell::Cell;
use std::rc::Rc;

use capsule_app::preview::PreviewImage;
use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{gdk, glib};
use libadwaita as adw;
use libadwaita::prelude::*;

use super::tile::texture;
use crate::browse::Step;
use crate::zoom::View;

/// How much closer one notch of a wheel goes.
const NOTCH: f64 = 1.2;

/// The same for two fingers that move by one of the window's units with Ctrl held down.
const SLIDE: f64 = 1.01;

/// How far a swipe has to go for another photo, in the window's units.
const SWIPE: f64 = 80.0;

/// How far a drag goes before it is one, in the window's units. Below that it is the trembling of a
/// click, which a drag would take away from a double click.
const DRAG: f64 = 8.0;

/// How long a step of a button or a key takes, in milliseconds. The system's setting for less motion
/// takes it away.
const GLIDE: u32 = 200;

/// What a scroll event came from, and what was held down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scroll {
    /// A wheel, or two fingers with Ctrl: it zooms.
    Zoom {
        /// It counts notches, and not the window's units.
        is_wheel: bool,
    },
    /// Two fingers on a touchpad: they move the photo.
    Move,
}

mod imp {
    use std::cell::{Cell, RefCell};

    use adw::subclass::prelude::*;
    use gtk4::prelude::*;
    use gtk4::{self as gtk, glib, graphene, gsk};
    use libadwaita as adw;

    use crate::browse::Step;
    use crate::zoom::{Pixels, View};

    /// What is called with the way that the user swiped.
    pub(super) type Swipe = Box<dyn Fn(Step)>;

    #[derive(Default)]
    pub struct Canvas {
        pub(super) picture: gtk::Picture,
        pub(super) view: Cell<View>,
        pub(super) drawn: Cell<(u32, u32)>,
        pub(super) own: Cell<Option<(u32, u32)>>,
        /// The step that is under way, and where it leads.
        pub(super) glide: RefCell<Option<adw::TimedAnimation>>,
        pub(super) goal: Cell<Option<f64>>,
        /// Where the pointer is.
        pub(super) pointer: Cell<Option<(f64, f64)>>,
        /// How far the fingers went since they touched the pad. `None` once that was a swipe.
        pub(super) swiped: Cell<Option<(f64, f64)>>,
        pub(super) on_change: RefCell<Option<Box<dyn Fn()>>>,
        pub(super) on_swipe: RefCell<Option<Swipe>>,
    }

    impl Canvas {
        pub(super) fn pixels(&self) -> Pixels {
            Pixels {
                drawn: self.drawn.get(),
                own: self.own.get(),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Canvas {
        const NAME: &'static str = "CapsuleCanvas";
        type Type = super::Canvas;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Canvas {
        fn constructed(&self) {
            self.parent_constructed();
            // What is around it has the name of the photo.
            self.picture
                .set_accessible_role(gtk::AccessibleRole::Presentation);
            self.picture.set_content_fit(gtk::ContentFit::Fill);
            self.picture.set_parent(&*self.obj());
            self.obj().set_overflow(gtk::Overflow::Hidden);
            self.swiped.set(Some((0.0, 0.0)));
        }

        fn dispose(&self) {
            self.picture.unparent();
        }
    }

    impl WidgetImpl for Canvas {
        /// The window decides how large it is, and not the photo.
        fn measure(&self, _: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            (0, 0, -1, -1)
        }

        // A picture on a screen has some thousand units, and at the largest zoom some hundred thousand.
        #[allow(clippy::cast_possible_truncation)]
        fn size_allocate(&self, width: i32, height: i32, _: i32) {
            let mut view = self.view.get();
            let window = (f64::from(width), f64::from(height));
            view.lay_out(window, self.pixels(), self.obj().scale());
            let before = self.view.replace(view);
            let (size, corner) = (view.size(), view.corner());
            // GTK wants to be asked before it is told.
            let _ = self.picture.measure(gtk::Orientation::Horizontal, -1);
            let corner = graphene::Point::new(corner.0 as f32, corner.1 as f32);
            self.picture.allocate(
                (size.0.round() as i32).max(1),
                (size.1.round() as i32).max(1),
                -1,
                Some(gsk::Transform::new().translate(&corner)),
            );
            if before != view {
                self.obj().tell_change();
            }
        }
    }
}

glib::wrapper! {
    /// The photo.
    pub struct Canvas(ObjectSubclass<imp::Canvas>)
        @extends gtk4::Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
}

impl std::fmt::Debug for imp::Canvas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Canvas")
            .field("view", &self.view)
            .field("pixels", &self.pixels())
            .finish_non_exhaustive()
    }
}

impl Canvas {
    pub(super) fn new() -> Self {
        let canvas: Self = glib::Object::builder()
            .property("hexpand", true)
            .property("vexpand", true)
            .build();
        canvas.connect_pointer();
        canvas.connect_scroll();
        let pinch = canvas.connect_pinch();
        // The fingers of a pinch do not land at once: the first one may drag until the other is there,
        // and without this it would then be lost to the pinch.
        canvas.connect_drag().group_with(&pinch);
        canvas
    }

    /// Have `on_change` called after the size or the place of the photo changed, also while it is laid
    /// out, and `on_swipe` when the user swipes to another photo.
    pub(super) fn connect(
        &self,
        on_change: impl Fn() + 'static,
        on_swipe: impl Fn(Step) + 'static,
    ) {
        self.imp().on_change.replace(Some(Box::new(on_change)));
        self.imp().on_swipe.replace(Some(Box::new(on_swipe)));
    }

    // ── The photo ──────────────────────────────────────────────────────────────────────────────

    /// Draw `picture`, of a photo that has `own` pixels, if that is known. The photo stays as large as
    /// it is, and where it is.
    pub(super) fn draw(&self, picture: &PreviewImage, own: Option<(u32, u32)>) {
        self.imp().picture.set_paintable(Some(&texture(picture)));
        self.imp().drawn.set((picture.width, picture.height));
        self.learn(own);
    }

    /// The photo has `own` pixels, if that is known.
    pub(super) fn learn(&self, own: Option<(u32, u32)>) {
        self.imp().own.set(own);
        // Before the next frame, so that a zoom to the photo's pixels goes by them.
        self.change(|_| {});
    }

    /// Draw nothing, and the next photo whole.
    pub(super) fn clear(&self) {
        let imp = self.imp();
        self.halt();
        imp.picture.set_paintable(gdk::Paintable::NONE);
        imp.drawn.set((0, 0));
        imp.own.set(None);
        imp.view.take();
        self.queue_allocate();
    }

    /// Draw the next photo whole. What is on the screen stays until then, and is nothing that is known
    /// of the next one.
    pub(super) fn start_over(&self) {
        self.halt();
        self.imp().drawn.set((0, 0));
        self.imp().own.set(None);
        self.imp().view.take();
        self.queue_allocate();
    }

    pub(super) fn own(&self) -> Option<(u32, u32)> {
        self.imp().own.get()
    }

    /// How many pixels the picture has that is drawn. None of them where there is none.
    pub(super) fn drawn(&self) -> (u32, u32) {
        self.imp().drawn.get()
    }

    /// Where its upper left corner is, before that is laid out.
    #[cfg(test)]
    pub(super) fn corner(&self) -> (f64, f64) {
        self.imp().view.get().corner()
    }

    /// How many pixels of the screen the photo takes along its longer side, once a step is over.
    pub(super) fn needed(&self) -> f64 {
        let view = self.imp().view.get();
        let (width, height) = view.size();
        width.max(height) * self.goal() / view.times() * self.scale()
    }

    /// How many pixels of the screen there are to one of the window's units.
    pub(super) fn scale(&self) -> f64 {
        let surface = self.native().and_then(|native| native.surface());
        surface.map_or(1.0, |surface| surface.scale())
    }

    // ── Its zoom ───────────────────────────────────────────────────────────────────────────────

    /// The zoom that it has, or will have once the step that is under way is over.
    fn goal(&self) -> f64 {
        let imp = self.imp();
        imp.goal.get().unwrap_or_else(|| imp.view.get().times())
    }

    pub(super) fn is_whole(&self) -> bool {
        self.goal() <= 1.0
    }

    pub(super) fn can_be_closer(&self) -> bool {
        self.imp().view.get().can_be_closer(self.goal())
    }

    /// The zoom at which the photo has its own pixels. `None` while nobody knows how many it has, or how
    /// large the window is.
    pub(super) fn actual(&self) -> Option<f64> {
        let (width, _) = self.imp().own.get()?;
        let view = self.imp().view.get();
        (view.size().0 > 0.0).then(|| view.actual(width, self.scale()))
    }

    pub(super) fn is_actual(&self) -> bool {
        let actual = self.actual();
        actual.is_some_and(|actual| (actual - self.goal()).abs() < 0.001)
    }

    /// Go one step closer.
    pub(super) fn closer(&self) {
        let view = self.imp().view.get();
        self.glide_to(view.closer(self.goal(), self.actual()), None);
    }

    /// Go one step back.
    pub(super) fn farther(&self) {
        let view = self.imp().view.get();
        self.glide_to(view.farther(self.goal(), self.actual()), None);
    }

    /// Where the pointer is, for a double click, or else the middle of the window.
    pub(super) fn pointer(&self) -> Option<(f64, f64)> {
        self.imp().pointer.get()
    }

    /// Go to the zoom `times`, with what is `at` this place there still. Without one that is the middle
    /// of the window.
    pub(super) fn glide_to(&self, times: f64, at: Option<(f64, f64)>) {
        self.halt();
        let imp = self.imp();
        let from = imp.view.get().times();
        let at = at.unwrap_or_else(|| imp.view.get().middle());
        imp.goal.set(Some(times));
        let step = adw::CallbackAnimationTarget::new(glib::clone!(
            #[weak(rename_to = canvas)]
            self,
            move |done| {
                // Each part of the time makes it larger by the same part.
                canvas.change(|view| view.zoom_to(from * (times / from).powf(done), at));
            }
        ));
        let glide = adw::TimedAnimation::new(self, 0.0, 1.0, GLIDE, step);
        glide.connect_done(glib::clone!(
            #[weak(rename_to = canvas)]
            self,
            move |_| {
                canvas.imp().goal.set(None);
                canvas.tell_change();
            }
        ));
        imp.glide.replace(Some(glide.clone()));
        glide.play();
        self.tell_change();
    }

    /// Stop a step where it is.
    fn halt(&self) {
        let glide = self.imp().glide.take();
        if let Some(glide) = glide {
            glide.pause();
        }
        self.imp().goal.set(None);
    }

    fn zoom_by(&self, by: f64, at: Option<(f64, f64)>) {
        self.halt();
        self.change(|view| {
            let at = at.unwrap_or_else(|| view.middle());
            view.zoom_to(view.times() * by, at);
        });
    }

    /// Change where it is drawn, by the window and the pixels that it has now.
    fn change(&self, change: impl FnOnce(&mut View)) {
        let imp = self.imp();
        let mut view = imp.view.get();
        let window = (f64::from(self.width()), f64::from(self.height()));
        view.lay_out(window, imp.pixels(), self.scale());
        change(&mut view);
        imp.view.set(view);
        self.queue_allocate();
        self.tell_change();
    }

    fn tell_change(&self) {
        if let Some(told) = &*self.imp().on_change.borrow() {
            told();
        }
    }

    fn swipe(&self, x: f64) {
        // The photos go the way the text does.
        let is_forward = (x < 0.0) == (self.direction() != gtk4::TextDirection::Rtl);
        if let Some(told) = &*self.imp().on_swipe.borrow() {
            told(if is_forward {
                Step::Next
            } else {
                Step::Previous
            });
        }
    }

    // ── The gestures ───────────────────────────────────────────────────────────────────────────

    fn connect_pointer(&self) {
        let motion = gtk4::EventControllerMotion::new();
        let seen = glib::clone!(
            #[weak(rename_to = canvas)]
            self,
            move |_: &gtk4::EventControllerMotion, x: f64, y: f64| {
                canvas.imp().pointer.set(Some((x, y)));
            }
        );
        motion.connect_enter(seen.clone());
        motion.connect_motion(seen);
        motion.connect_leave(glib::clone!(
            #[weak(rename_to = canvas)]
            self,
            move |_| canvas.imp().pointer.set(None)
        ));
        self.add_controller(motion);
    }

    fn connect_scroll(&self) {
        let scroll = gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::BOTH_AXES);
        scroll.connect_scroll_begin(glib::clone!(
            #[weak(rename_to = canvas)]
            self,
            move |_| canvas.imp().swiped.set(Some((0.0, 0.0)))
        ));
        scroll.connect_scroll(glib::clone!(
            #[weak(rename_to = canvas)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |scroll, x, y| {
                let is_wheel = scroll.unit() == gdk::ScrollUnit::Wheel;
                let held = scroll.current_event_state();
                let is_zoom = is_wheel || held.contains(gdk::ModifierType::CONTROL_MASK);
                canvas.scrolled(
                    x,
                    y,
                    if is_zoom {
                        Scroll::Zoom { is_wheel }
                    } else {
                        Scroll::Move
                    },
                );
                // The page around it would go back at a swipe.
                glib::Propagation::Stop
            }
        ));
        self.add_controller(scroll);
    }

    /// The wheel or two fingers went `x` and `y`. A plain wheel zooms, as in Loupe.
    pub(super) fn scrolled(&self, x: f64, y: f64, what: Scroll) {
        let imp = self.imp();
        match what {
            Scroll::Zoom { is_wheel } => {
                let by = if is_wheel { NOTCH } else { SLIDE };
                self.zoom_by(by.powf(-y), self.pointer());
            }
            Scroll::Move if !self.is_whole() => {
                // What moves the photo is not the start of a swipe.
                imp.swiped.set(None);
                self.halt();
                self.change(|view| view.pan(-x, -y));
            }
            Scroll::Move => {
                let Some(so_far) = imp.swiped.get() else {
                    return;
                };
                let (x, y) = (so_far.0 + x, so_far.1 + y);
                let is_swipe = is_swipe(x, y);
                imp.swiped.set((!is_swipe).then_some((x, y)));
                if is_swipe {
                    // The page moves against the fingers.
                    self.swipe(-x);
                }
            }
        }
    }

    /// Two fingers on a screen, or a pinch on a touchpad.
    fn connect_pinch(&self) -> gtk4::GestureZoom {
        let pinch = gtk4::GestureZoom::new();
        // The zoom at the start, and where the fingers were last.
        let start = Rc::new(Cell::new((1.0, None)));
        pinch.connect_begin(glib::clone!(
            #[weak(rename_to = canvas)]
            self,
            #[strong]
            start,
            move |pinch, _| {
                pinch.set_state(gtk4::EventSequenceState::Claimed);
                canvas.halt();
                let middle = pinch.bounding_box_center();
                start.set((canvas.imp().view.get().times(), middle));
            }
        ));
        pinch.connect_scale_changed(glib::clone!(
            #[weak(rename_to = canvas)]
            self,
            move |pinch, by| {
                let (times, last) = start.get();
                let now = pinch.bounding_box_center().or(last);
                start.set((times, now));
                canvas.pinched(times * by, last.zip(now));
            }
        ));
        self.add_controller(pinch.clone());
        pinch
    }

    /// The fingers went to the zoom `times`, and what is between them from the first place to the
    /// second. The photo goes with them.
    pub(super) fn pinched(&self, times: f64, between: Option<((f64, f64), (f64, f64))>) {
        self.change(|view| {
            let at = between.map_or_else(|| view.middle(), |(_, to)| to);
            if let Some((from, to)) = between {
                view.pan(to.0 - from.0, to.1 - from.1);
            }
            view.zoom_to(times, at);
        });
    }

    /// A drag moves a photo that is larger than the window. With a finger on a whole one it is a swipe.
    fn connect_drag(&self) -> gtk4::GestureDrag {
        let drag = gtk4::GestureDrag::new();
        // Where the photo followed it to, once it is a drag.
        let last = Rc::new(Cell::new(None));
        // The first finger may stand for the mouse, and then it has that device and no sequence.
        let is_finger = |drag: &gtk4::GestureDrag| {
            use gdk::EventType::{TouchBegin, TouchEnd, TouchUpdate};
            let event = drag.current_event().map(|event| event.event_type());
            matches!(event, Some(TouchBegin | TouchUpdate | TouchEnd))
        };
        drag.connect_drag_begin(glib::clone!(
            #[strong]
            last,
            move |_, _, _| last.set(None)
        ));
        drag.connect_drag_update(glib::clone!(
            #[weak(rename_to = canvas)]
            self,
            move |drag, x, y| {
                if last.get().is_none() && x.hypot(y) <= DRAG {
                    return;
                }
                // Also while it is whole, because a wheel can zoom it during the drag.
                let from = last.replace(Some((x, y))).unwrap_or_default();
                if !canvas.is_whole() {
                    drag.set_state(gtk4::EventSequenceState::Claimed);
                    canvas.halt();
                    canvas.change(|view| view.pan(x - from.0, y - from.1));
                } else if is_finger(drag) && x.abs() > y.abs() {
                    // Before the page around it takes this for the way back.
                    drag.set_state(gtk4::EventSequenceState::Claimed);
                }
            }
        ));
        drag.connect_drag_end(glib::clone!(
            #[weak(rename_to = canvas)]
            self,
            move |drag, x, y| {
                if is_finger(drag) {
                    canvas.finger_left(x, y);
                }
            }
        ));
        self.add_controller(drag.clone());
        drag
    }

    /// A finger that went `x` and `y` over the screen left it.
    pub(super) fn finger_left(&self, x: f64, y: f64) {
        if self.is_whole() && is_swipe(x, y) {
            self.swipe(x);
        }
    }
}

/// Whether a way of `x` and `y` is one to the side.
fn is_swipe(x: f64, y: f64) -> bool {
    x.abs() >= SWIPE && x.abs() > 2.0 * y.abs()
}
