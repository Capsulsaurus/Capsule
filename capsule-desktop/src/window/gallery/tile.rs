//! A cell of the grid: the photo, or an icon where there is no picture of it, and what it was given.
//!
//! Each flag has a sign of its own, a tick or a cross, and none is told by a colour alone.

use std::sync::Arc;

use capsule_app::pass::StepFlag;
use capsule_app::preview::PreviewImage;
use capsule_core::culling::GroupCullState;
use capsule_core::sidecar::CullFlag;
use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{gdk, glib};
use libadwaita as adw;
use uuid::Uuid;

/// The side of a cell, in the window's units.
const SIDE: i32 = 168;

/// The signs of a pick and of a reject, here and on the buttons.
pub(super) const PICKED: &str = "object-select-symbolic";
pub(super) const REJECTED: &str = "window-close-symbolic";

mod imp {
    use std::cell::{Cell, RefCell};

    use adw::prelude::*;
    use adw::subclass::prelude::*;
    use gtk4::{self as gtk, glib};
    use libadwaita as adw;
    use uuid::Uuid;

    #[derive(Debug, Default)]
    pub struct Tile {
        pub(super) photo: Cell<Option<Uuid>>,
        pub(super) picture: gtk::Picture,
        pub(super) icon: gtk::Image,
        /// Why there is no picture.
        pub(super) reason: RefCell<String>,
        /// What the photo was given.
        pub(super) signs: gtk::Box,
        pub(super) flag: gtk::Image,
        pub(super) stars: gtk::Label,
        /// How many photos a stack has.
        pub(super) members: gtk::Label,
        /// The sign of a stack, before its number.
        pub(super) stack: gtk::Image,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Tile {
        const NAME: &'static str = "CapsuleTile";
        type Type = super::Tile;
        type ParentType = adw::Bin;
    }

    impl ObjectImpl for Tile {
        fn constructed(&self) {
            self.parent_constructed();
            self.picture.set_content_fit(gtk::ContentFit::Contain);
            // The cell around them has the name, and says what they mean.
            let pictures = [
                self.picture.upcast_ref::<gtk::Widget>(),
                self.icon.upcast_ref(),
                self.flag.upcast_ref(),
                self.stack.upcast_ref(),
            ];
            for picture in pictures {
                picture.set_accessible_role(gtk::AccessibleRole::Presentation);
            }
            self.stack.set_icon_name(Some("edit-copy-symbolic"));
            self.icon.set_pixel_size(48);
            self.icon.add_css_class("dim-label");
            let layers = gtk::Overlay::new();
            layers.set_child(Some(&self.picture));
            layers.add_overlay(&self.icon);
            self.signs.set_spacing(6);
            self.signs.set_halign(gtk::Align::Start);
            self.signs.set_valign(gtk::Align::End);
            self.signs.set_css_classes(&["osd", "caption"]);
            self.signs.append(&self.flag);
            self.signs.append(&self.stars);
            self.signs.append(&self.stack);
            self.signs.append(&self.members);
            layers.add_overlay(&self.signs);
            layers.set_size_request(super::SIDE, super::SIDE);
            self.obj().set_child(Some(&layers));
        }
    }

    impl WidgetImpl for Tile {}
    impl BinImpl for Tile {}
}

glib::wrapper! {
    /// A cell of the grid.
    pub struct Tile(ObjectSubclass<imp::Tile>)
        @extends adw::Bin, gtk4::Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
}

impl Tile {
    pub(super) fn new() -> Self {
        glib::Object::new()
    }

    /// The photo it stands for, while it is on the screen.
    pub(super) fn photo(&self) -> Option<Uuid> {
        self.imp().photo.get()
    }

    /// Stand for `photo`, or for none, with nothing to see yet.
    pub(super) fn stand_for(&self, photo: Option<Uuid>) {
        self.imp().photo.set(photo);
        self.imp().picture.set_paintable(gdk::Paintable::NONE);
        self.imp().icon.set_visible(false);
        self.imp().reason.take();
        self.set_tooltip_text(None);
    }

    /// Why there is no picture, or nothing.
    pub(super) fn reason(&self) -> String {
        self.imp().reason.borrow().clone()
    }

    /// Show what the photo, or the stack it stands for, was given.
    pub(super) fn grade(&self, flag: StepFlag, stars: u8) {
        let parts = self.imp();
        let (flag, members) = match flag {
            StepFlag::Photo(flag) => (flag, 0),
            StepFlag::Stack { state, members } => {
                let flag = match state {
                    GroupCullState::AnyPick => CullFlag::Pick,
                    GroupCullState::AllRejected => CullFlag::Reject,
                    GroupCullState::Mixed => CullFlag::Neutral,
                };
                (flag, members)
            }
        };
        let sign = match flag {
            CullFlag::Pick => Some(PICKED),
            CullFlag::Neutral => None,
            CullFlag::Reject => Some(REJECTED),
        };
        parts.flag.set_icon_name(sign);
        parts.flag.set_visible(sign.is_some());
        parts.stars.set_label(&"★".repeat(stars.into()));
        parts.stars.set_visible(stars > 0);
        parts.members.set_label(&members.to_string());
        parts.members.set_visible(members > 0);
        parts.stack.set_visible(members > 0);
        let is_given = sign.is_some() || stars > 0 || members > 0;
        parts.signs.set_visible(is_given);
        let is_rejected = flag == CullFlag::Reject;
        parts
            .picture
            .set_opacity(if is_rejected { 0.4 } else { 1.0 });
    }

    pub(super) fn show(&self, picture: &PreviewImage) {
        self.imp().icon.set_visible(false);
        self.imp().picture.set_paintable(Some(&texture(picture)));
    }

    /// Show that there is no picture, and `reason` to who asks.
    pub(super) fn refuse(&self, is_video: bool, reason: &str) {
        self.imp().icon.set_icon_name(Some(if is_video {
            "video-x-generic-symbolic"
        } else {
            "image-missing-symbolic"
        }));
        self.imp().icon.set_visible(true);
        self.imp().reason.replace(reason.to_owned());
        self.set_tooltip_text(Some(reason));
    }
}

/// The core's pixels as the owner that GTK is given.
struct Pixels(Arc<Vec<u8>>);

impl AsRef<[u8]> for Pixels {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// The core's pixels as GTK takes them, without a copy.
pub(super) fn texture(picture: &PreviewImage) -> gdk::MemoryTexture {
    let side = |pixels: u32| i32::try_from(pixels).expect("the decoder's limit is far below");
    gdk::MemoryTexture::new(
        side(picture.width),
        side(picture.height),
        gdk::MemoryFormat::R8g8b8a8,
        &glib::Bytes::from_owned(Pixels(Arc::clone(&picture.rgba))),
        picture.width as usize * 4,
    )
}
