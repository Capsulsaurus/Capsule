//! The bar of the culling pass, under the grid and under one photo: a button for each verb, what the
//! current photo was given, and whether that is saved.
//!
//! GTK has no actions for a screen reader beside a widget's own, so each verb is a button with a name.
//! Each also shows its name, because a picture alone does not say what a verdict or a sweep does.

use capsule_app::pass::Verb;
use gtk4::pango::EllipsizeMode;
use gtk4::prelude::*;
use gtk4::{Align, glib};
use libadwaita as adw;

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
    /// What the button of the sweep does here. `None` where the page has another button for it.
    pub(super) sweep: Option<String>,
    /// What the button does that opens the stack here.
    pub(super) versions: String,
    /// The verbs that would do something.
    pub(super) can: Vec<Verb>,
}

/// The bar.
#[derive(Debug)]
pub(super) struct Bar {
    pub(super) root: gtk4::Box,
    /// The buttons, in two groups that go below each other where the window is narrow.
    pub(super) groups: gtk4::Box,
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
    ("view-more-symbolic", Verb::ExpandStack),
    ("view-restore-symbolic", Verb::CollapseStack),
    ("edit-undo-symbolic", Verb::Undo),
    ("user-trash-symbolic", Verb::Sweep),
];

impl Bar {
    pub(super) fn new(strings: &Strings) -> Self {
        let mut buttons = Vec::new();
        let [start, end] = [(); 2].map(|()| gtk4::Box::new(gtk4::Orientation::Horizontal, 6));
        for (side, verbs) in [(&start, &FLAGS[..]), (&end, &OTHERS[..])] {
            for (icon, verb) in verbs {
                let button = labelled(icon, &strings.verb(*verb));
                // The keys go on working where they did.
                button.set_focus_on_click(false);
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
        let told = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        told.set_halign(Align::Center);
        told.append(&status);
        told.append(&saved);
        // A `CenterBox` would let the two lie on each other where both have to shrink.
        let groups = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        groups.add_css_class("toolbar");
        start.set_hexpand(true);
        start.set_halign(Align::Start);
        end.set_halign(Align::Start);
        groups.append(&start);
        groups.append(&end);
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.append(&told);
        root.append(&groups);
        Self {
            root,
            groups,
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
            let can = shown.can.contains(verb);
            button.set_sensitive(can);
            match verb {
                // Most photos have one version, and a button for more would only be a riddle there.
                Verb::ExpandStack => {
                    button.set_visible(can);
                    relabel(button, &shown.versions);
                }
                Verb::CollapseStack => button.set_visible(can),
                Verb::Sweep => {
                    button.set_visible(shown.sweep.is_some());
                    if let Some(sweep) = &shown.sweep {
                        relabel(button, sweep);
                    }
                }
                _ => {}
            }
        }
        self.stars
            .set_sensitive(shown.can.contains(&Verb::Stars(0)));
    }
}

/// A button with an icon and a text. Where there is no room the text is cut, and its tooltip has it.
pub(in crate::window) fn labelled(icon: &str, text: &str) -> gtk4::Button {
    let button = gtk4::Button::builder()
        .child(&content(icon, text))
        .css_classes(["flat"])
        .build();
    relabel(&button, text);
    button
}

/// What such a button shows.
pub(super) fn content(icon: &str, text: &str) -> adw::ButtonContent {
    adw::ButtonContent::builder()
        .icon_name(icon)
        .label(text)
        .can_shrink(true)
        .build()
}

fn relabel(button: &gtk4::Button, text: &str) {
    if let Some(content) = button.child().and_downcast::<adw::ButtonContent>() {
        content.set_label(text);
    }
    button.set_tooltip_text(Some(text));
    name(button, text);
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
        .child(&content("starred-symbolic", &label))
        .tooltip_text(&label)
        .focus_on_click(false)
        .css_classes(["flat"])
        .popover(&popover)
        .build();
    name_menu(&stars, &label);
    stars
}
