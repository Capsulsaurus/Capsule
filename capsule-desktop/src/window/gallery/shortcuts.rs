//! What a key press asks for, and the window that lists the keys.

use capsule_app::pass::Verb;
use gtk4::gdk;
use gtk4::prelude::*;

use super::viewer::{self, Ask};
use crate::keys::{KEYS, towards};
use crate::strings::Strings;

/// The keys of the page of one photo beside those of the pass, each with the string that names it.
const VIEW: [(&str, &str, Ask); 6] = [
    ("i", "app.viewer.details", Ask::Details),
    ("o", "app.viewer.player.open", Ask::Play),
    ("<Control>1", "app.viewer.zoom_actual", Ask::Pixels),
    ("<Control>0", "app.viewer.zoom_fit", Ask::Whole),
    ("plus", "app.viewer.zoom_in", Ask::Closer),
    ("minus", "app.viewer.zoom_out", Ask::Farther),
];

/// What two fingers on a touchpad do on that page, each with the string that names it.
const GESTURES: [(gtk4::ShortcutType, &str); 4] = [
    (gtk4::ShortcutType::GestureStretch, "app.viewer.zoom_in"),
    (gtk4::ShortcutType::GesturePinch, "app.viewer.zoom_out"),
    (
        gtk4::ShortcutType::GestureTwoFingerSwipeLeft,
        "app.viewer.next_photo",
    ),
    (
        gtk4::ShortcutType::GestureTwoFingerSwipeRight,
        "app.viewer.previous_photo",
    ),
];

/// The swipe to the other side where the language is written from right to left.
fn towards_text(gesture: gtk4::ShortcutType, is_right_to_left: bool) -> gtk4::ShortcutType {
    match gesture {
        gtk4::ShortcutType::GestureTwoFingerSwipeLeft if is_right_to_left => {
            gtk4::ShortcutType::GestureTwoFingerSwipeRight
        }
        gtk4::ShortcutType::GestureTwoFingerSwipeRight if is_right_to_left => {
            gtk4::ShortcutType::GestureTwoFingerSwipeLeft
        }
        gesture => gesture,
    }
}

/// What goes back one level, which the window answers.
const BACK: &str = "Escape";

/// What closes the library, which the window answers.
pub(in crate::window) const CLOSE: &str = "<Control>w";

/// What GNOME opens the list of the keys with.
pub(super) const HELP: &str = "<Control>question";

/// A key press, without what does not matter: Caps Lock, and which of two keys for one sign it was.
#[derive(Debug, Clone, Copy)]
pub(super) struct Press {
    key: gdk::Key,
    /// Ctrl, Alt and Super.
    held: gdk::ModifierType,
    is_shifted: bool,
}

impl Press {
    pub(super) fn new(key: gdk::Key, held: gdk::ModifierType) -> Self {
        let key = match key.to_lower() {
            gdk::Key::KP_0 => gdk::Key::_0,
            gdk::Key::KP_1 => gdk::Key::_1,
            gdk::Key::KP_2 => gdk::Key::_2,
            gdk::Key::KP_3 => gdk::Key::_3,
            gdk::Key::KP_4 => gdk::Key::_4,
            gdk::Key::KP_5 => gdk::Key::_5,
            gdk::Key::KP_Right => gdk::Key::Right,
            gdk::Key::KP_Left => gdk::Key::Left,
            gdk::Key::KP_Add | gdk::Key::equal => gdk::Key::plus,
            gdk::Key::KP_Subtract => gdk::Key::minus,
            key => key,
        };
        let others = gdk::ModifierType::CONTROL_MASK
            | gdk::ModifierType::ALT_MASK
            | gdk::ModifierType::SUPER_MASK;
        Self {
            key,
            held: held & others,
            is_shifted: held.contains(gdk::ModifierType::SHIFT_MASK),
        }
    }

    /// Whether it is `accelerator`. Shift is no matter: some layouts have the digits behind it.
    fn is(self, accelerator: &str) -> bool {
        gtk4::accelerator_parse(accelerator) == Some((self.key, self.held))
    }

    /// Whether it asks for the list of the keys.
    pub(super) fn is_for_help(self) -> bool {
        self.is(HELP)
    }

    /// The verb it asks the pass for.
    pub(super) fn verb(self, is_right_to_left: bool) -> Option<Verb> {
        // Ctrl+Shift+Z is known to mean the opposite of an undo.
        if self.is_shifted && !self.held.is_empty() {
            return None;
        }
        let mut keys = KEYS.iter();
        let bound = keys.find(|(key, _)| self.is(towards(key, is_right_to_left)));
        bound.map(|(_, verb)| *verb)
    }

    /// What it asks of the page of one photo.
    pub(super) fn ask(self) -> Option<Ask> {
        let mut keys = VIEW.iter();
        let bound = keys.find(|(key, ..)| self.is(key));
        bound.map(|(.., ask)| *ask)
    }
}

/// The window that lists the keys.
pub(super) fn window(strings: &Strings, parent: &impl IsA<gtk4::Window>) -> gtk4::ShortcutsWindow {
    let group = |title: &str, keys: Vec<(&str, String)>| {
        let group = gtk4::ShortcutsGroup::builder()
            .title(strings.get(title))
            .build();
        for (key, name) in keys {
            let shortcut = gtk4::ShortcutsShortcut::builder()
                .accelerator(key)
                .title(&name)
                .build();
            viewer::name(&shortcut, &name);
            if let Some((key, held)) = gtk4::accelerator_parse(key) {
                let keys = gtk4::accelerator_get_label(key, held);
                shortcut.update_property(&[gtk4::accessible::Property::KeyShortcuts(&keys)]);
            }
            group.add_shortcut(&shortcut);
        }
        group
    };
    let is_right_to_left = strings.is_right_to_left();
    let pass = KEYS.map(|(key, verb)| (towards(key, is_right_to_left), strings.verb(verb)));
    let view = VIEW.map(|(key, name, _)| (key, strings.get(name)));
    // GTK says below each what the fingers do.
    let gestures = GESTURES.map(|(gesture, name)| {
        let name = strings.get(name);
        let shortcut = gtk4::ShortcutsShortcut::builder()
            .shortcut_type(towards_text(gesture, is_right_to_left))
            .title(&name)
            .build();
        viewer::name(&shortcut, &name);
        shortcut
    });
    let others = [
        (BACK, "common.back"),
        (CLOSE, "app.open_library.close"),
        (HELP, "app.culling.shortcuts"),
    ];
    let others = others.map(|(key, name)| (key, strings.get(name)));
    let section = gtk4::ShortcutsSection::builder()
        .section_name("keys")
        .max_height(12)
        .visible(true)
        .build();
    section.add_group(&group("app.culling.title", pass.into()));
    let view = view.into_iter().chain(others).collect();
    let view = group("app.viewer.keys", view);
    for gesture in &gestures {
        view.add_shortcut(gesture);
    }
    section.add_group(&view);
    let window = gtk4::ShortcutsWindow::builder()
        .transient_for(parent)
        .modal(true)
        .build();
    window.add_section(&section);
    window
}
