//! The bar of the culling pass, under the grid and under one photo: a button for each verb, what the
//! current photo was given, and whether that is saved.
//!
//! GTK has no actions for a screen reader beside a widget's own, so each verb is a button with a name.

use capsule_app::pass::Verb;
use gtk4::glib;
use gtk4::pango::EllipsizeMode;
use gtk4::prelude::*;

use super::tile::{PICKED, REJECTED};
use super::viewer::{name, name_menu};
use crate::strings::Strings;

/// What the bar shows.
#[derive(Debug, Default)]
pub(super) struct Shown {
    /// What the current photo was given, or how many are selected.
    pub(super) status: String,
    /// Whether the decisions are on disk. Empty before the first one.
    pub(super) saved: String,
    /// What the button of the sweep does here.
    pub(super) sweep: String,
    /// The verbs that would do something.
    pub(super) can: Vec<Verb>,
}

/// The bar.
#[derive(Debug)]
pub(super) struct Bar {
    pub(super) root: gtk4::CenterBox,
    pub(super) buttons: Vec<(gtk4::Button, Verb)>,
    /// Opens the buttons of the stars.
    stars: gtk4::MenuButton,
    status: gtk4::Label,
    saved: gtk4::Label,
}

const FLAGS: [(&str, Verb); 3] = [
    (PICKED, Verb::Pick),
    ("edit-clear-symbolic", Verb::Neutral),
    (REJECTED, Verb::Reject),
];

const OTHERS: [(&str, Verb); 4] = [
    ("go-down-symbolic", Verb::ExpandStack),
    ("go-up-symbolic", Verb::CollapseStack),
    ("edit-undo-symbolic", Verb::Undo),
    ("user-trash-symbolic", Verb::Sweep),
];

impl Bar {
    pub(super) fn new(strings: &Strings) -> Self {
        let mut buttons = Vec::new();
        let [start, end] = [(); 2].map(|()| gtk4::Box::new(gtk4::Orientation::Horizontal, 6));
        for (side, verbs) in [(&start, &FLAGS[..]), (&end, &OTHERS[..])] {
            for (icon, verb) in verbs {
                let label = strings.verb(*verb);
                let button = gtk4::Button::builder()
                    .icon_name(*icon)
                    .tooltip_text(&label)
                    // The keys go on working where they did.
                    .focus_on_click(false)
                    .css_classes(["flat"])
                    .build();
                name(&button, &label);
                side.append(&button);
                buttons.push((button, *verb));
            }
        }
        let stars = stars(strings, &mut buttons);
        start.append(&stars);

        let status = gtk4::Label::builder().ellipsize(EllipsizeMode::End).build();
        let saved = gtk4::Label::builder()
            .css_classes(["caption", "dim-label"])
            .ellipsize(EllipsizeMode::End)
            .build();
        let middle = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        middle.append(&status);
        middle.append(&saved);
        let root = gtk4::CenterBox::new();
        root.add_css_class("toolbar");
        root.set_start_widget(Some(&start));
        root.set_center_widget(Some(&middle));
        root.set_end_widget(Some(&end));
        Self {
            root,
            buttons,
            stars,
            status,
            saved,
        }
    }

    pub(super) fn show(&self, shown: &Shown) {
        self.status.set_label(&shown.status);
        self.saved.set_label(&shown.saved);
        for (button, verb) in &self.buttons {
            button.set_sensitive(shown.can.contains(verb));
            if *verb == Verb::Sweep {
                button.set_tooltip_text(Some(&shown.sweep));
                name(button, &shown.sweep);
            }
        }
        self.stars
            .set_sensitive(shown.can.contains(&Verb::Stars(0)));
    }
}

/// The button that opens a list of the stars, whose buttons are added to `buttons`.
fn stars(strings: &Strings, buttons: &mut Vec<(gtk4::Button, Verb)>) -> gtk4::MenuButton {
    let choices = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    let popover = gtk4::Popover::builder().child(&choices).build();
    for stars in (0..=5).rev() {
        let verb = Verb::Stars(stars);
        let button = gtk4::Button::builder()
            .label(strings.verb(verb))
            .css_classes(["flat"])
            .build();
        button.connect_clicked(glib::clone!(
            #[weak]
            popover,
            move |_| popover.popdown()
        ));
        choices.append(&button);
        buttons.push((button, verb));
    }
    let label = strings.get("app.culling.stars.give");
    let stars = gtk4::MenuButton::builder()
        .icon_name("starred-symbolic")
        .tooltip_text(&label)
        .focus_on_click(false)
        .css_classes(["flat"])
        .popover(&popover)
        .build();
    name_menu(&stars, &label);
    stars
}
