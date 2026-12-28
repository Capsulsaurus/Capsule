//! A cell of the grid: the photo, or an icon where there is no picture of it.

use capsule_app::preview::PreviewImage;
use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{gdk, glib};
use libadwaita as adw;
use uuid::Uuid;

/// The side of a cell, in the window's units.
const SIDE: i32 = 168;

mod imp {
    use std::cell::Cell;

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
            self.icon.set_pixel_size(48);
            self.icon.add_css_class("dim-label");
            let layers = gtk::Overlay::new();
            layers.set_child(Some(&self.picture));
            layers.add_overlay(&self.icon);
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
        self.set_tooltip_text(None);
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
        self.set_tooltip_text(Some(reason));
    }
}

/// The core's pixels as GTK takes them, without a copy.
pub(super) fn texture(picture: &PreviewImage) -> gdk::MemoryTexture {
    let side = |pixels: u32| i32::try_from(pixels).expect("the decoder's limit is far below");
    gdk::MemoryTexture::new(
        side(picture.width),
        side(picture.height),
        gdk::MemoryFormat::R8g8b8a8,
        &glib::Bytes::from_owned(picture.rgba.clone()),
        picture.width as usize * 4,
    )
}
