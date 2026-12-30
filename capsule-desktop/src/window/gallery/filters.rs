//! Which photos of the list are shown: a button that opens a choice of flag, stars and type.

use std::cell::Cell;
use std::rc::Rc;

use capsule_core::sidecar::CullFlag;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;

use super::super::boxed_list;
use super::viewer::{name, name_menu};
use crate::browse::{Filter, Kind};
use crate::strings::Strings;

const FLAGS: [Option<CullFlag>; 4] = [
    None,
    Some(CullFlag::Neutral),
    Some(CullFlag::Pick),
    Some(CullFlag::Reject),
];
const STARS: [u8; 6] = [0, 1, 2, 3, 4, 5];
const KINDS: [Option<Kind>; 3] = [None, Some(Kind::Photo), Some(Kind::Video)];

/// The button, and what is chosen behind it.
#[derive(Debug)]
pub(super) struct Filters {
    pub(super) button: gtk4::MenuButton,
    flag: adw::ComboRow,
    stars: adw::ComboRow,
    kind: adw::ComboRow,
    /// What is chosen is being replaced, row by row.
    is_showing: Rc<Cell<bool>>,
}

impl Filters {
    pub(super) fn new(strings: &Strings) -> Self {
        let row = |title: &str, choices: &[String]| choice(&strings.get(title), choices);
        let any = || strings.get("app.culling.filter.any");
        let flags = FLAGS.map(|flag| flag.map_or_else(any, |flag| strings.flag(flag)));
        let stars = STARS.map(|stars| match stars {
            0 => any(),
            stars => strings.stars_at_least(stars),
        });
        let kinds = KINDS.map(|kind| kind.map_or_else(any, |kind| strings.kind(kind)));
        let flag = row("app.culling.filter.flag", &flags);
        let stars = row("app.culling.filter.stars", &stars);
        let kind = row("app.culling.filter.type", &kinds);
        let list = boxed_list();
        for row in [&flag, &stars, &kind] {
            list.append(row);
        }
        list.set_width_request(280);
        let label = strings.get("app.culling.filter.title");
        let button = gtk4::MenuButton::builder()
            .label(&label)
            .popover(&gtk4::Popover::builder().child(&list).build())
            .build();
        name(&list, &label);
        name_menu(&button, &label);
        Self {
            button,
            flag,
            stars,
            kind,
            is_showing: Rc::default(),
        }
    }

    /// Call `changed` whenever the user chooses something else.
    pub(super) fn connect(&self, changed: impl Fn() + Clone + 'static) {
        for row in [&self.flag, &self.stars, &self.kind] {
            let (changed, is_showing) = (changed.clone(), Rc::clone(&self.is_showing));
            row.connect_selected_notify(move |_| {
                if !is_showing.get() {
                    changed();
                }
            });
        }
    }

    pub(super) fn chosen(&self) -> Filter {
        let at = |row: &adw::ComboRow| row.selected() as usize;
        Filter {
            flag: FLAGS.get(at(&self.flag)).copied().flatten(),
            stars: STARS.get(at(&self.stars)).copied().unwrap_or_default(),
            kind: KINDS.get(at(&self.kind)).copied().flatten(),
        }
    }

    pub(super) fn show(&self, filter: Filter) {
        self.is_showing.set(true);
        choose(&self.flag, &FLAGS, filter.flag);
        choose(&self.stars, &STARS, filter.stars);
        choose(&self.kind, &KINDS, filter.kind);
        self.is_showing.set(false);
    }
}

/// A row to choose one of `choices` in.
pub(in crate::window) fn choice(title: &str, choices: &[String]) -> adw::ComboRow {
    let choices: Vec<&str> = choices.iter().map(String::as_str).collect();
    let row = adw::ComboRow::builder()
        .title(title)
        // A screen reader says the subtitle beside the title, and not the choice elsewhere on the
        // row. It is filled only by a model that is set after this.
        .use_subtitle(true)
        .model(&gtk4::StringList::new(&choices))
        .build();
    name_parts::<gtk4::ListView>(row.upcast_ref(), title);
    row
}

/// Name each `T` in `widget`, a row: libadwaita leaves the list of its choices and its switch without a
/// name.
pub(in crate::window) fn name_parts<T: IsA<gtk4::Widget>>(widget: &gtk4::Widget, label: &str) {
    for part in std::iter::successors(widget.first_child(), WidgetExt::next_sibling) {
        if part.is::<T>() {
            name(&part, label);
        } else {
            name_parts::<T>(&part, label);
        }
    }
}

fn choose<T: PartialEq>(row: &adw::ComboRow, choices: &[T], choice: T) {
    let at = choices.iter().position(|held| *held == choice);
    if let Some(at) = at.and_then(|at| u32::try_from(at).ok()) {
        row.set_selected(at);
    }
}
