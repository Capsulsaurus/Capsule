//! What the grid is told of its photos: how many there are. A cell asks for the rest by its place,
//! so 300,000 photos are one number here.

use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{gio, glib};

mod imp {
    use std::cell::Cell;

    use gtk4::prelude::*;
    use gtk4::subclass::prelude::*;
    use gtk4::{gio, glib};

    #[derive(Debug, Default)]
    pub struct PhotoCount(pub(super) Cell<u32>);

    #[glib::object_subclass]
    impl ObjectSubclass for PhotoCount {
        const NAME: &'static str = "CapsulePhotoCount";
        type Type = super::PhotoCount;
        type Interfaces = (gio::ListModel,);
    }

    impl ObjectImpl for PhotoCount {}

    impl ListModelImpl for PhotoCount {
        fn item_type(&self) -> glib::Type {
            glib::BoxedAnyObject::static_type()
        }

        fn n_items(&self) -> u32 {
            self.0.get()
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            (position < self.0.get()).then(|| glib::BoxedAnyObject::new(position).upcast())
        }
    }
}

glib::wrapper! {
    /// A list model that knows its length alone.
    pub struct PhotoCount(ObjectSubclass<imp::PhotoCount>) @implements gio::ListModel;
}

impl PhotoCount {
    pub(super) fn new() -> Self {
        glib::Object::new()
    }

    /// Another list of `count` photos takes the place of this one.
    pub(super) fn replace(&self, count: usize) {
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        let before = self.imp().0.replace(count);
        self.items_changed(0, before, count);
    }
}
