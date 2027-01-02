//! The libraries that were opened before, on the first page, and the choices about that list
//! ([`capsule_app::recent`]).

use capsule_app::recent::{Entry, List, Recent};
use capsule_i18n::Value;
use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{Align, glib};
use libadwaita as adw;
use libadwaita::prelude::*;
use uuid::Uuid;

use super::gallery::{name, name_parts};
use super::import::{heading, row};
use super::{WELCOME, Window, boxed_list, notice, off_thread, show_notice};
use crate::library::{self, Refusal};

impl Window {
    /// List the libraries that are opened in `recent`, or list none.
    pub fn list_libraries_in(&self, recent: Option<Recent>) {
        self.imp().recent.replace(recent);
        self.show_opened_before();
    }

    /// Open the library that was opened last, where the user chose that an app that starts does so.
    ///
    /// It is opened as by a click on it: with what this computer remembers, or its passphrase is asked
    /// for. Neither is the check in front of hidden photos.
    pub fn open_last(&self) {
        let Some(recent) = self.imp().recent.borrow().clone() else {
            return;
        };
        let turn = self.next_turn();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let last = off_thread(move || Ok(recent.to_open())).await;
                if let Ok(Some(entry)) = last
                    && window.imp().turn.get() == turn
                {
                    tracing::info!(library = %entry.library_id, "the last library is opened");
                    window.open_again(entry);
                }
            }
        ));
    }

    /// Open the library of `entry`, and no other that is in its folder now.
    fn open_again(&self, entry: Entry) {
        self.choose_by(entry.path.clone(), move || library::step_again(&entry));
    }

    /// Put the library `id`, which is open, at the top of the list.
    pub(super) fn note_opened(&self, id: Uuid) {
        let path = self.imp().path.borrow().clone();
        self.change_list(move |recent| {
            recent.note(id, &path);
            Ok(())
        });
    }

    /// Do `change` to the list, and show it then.
    fn change_list(&self, change: impl FnOnce(&Recent) -> std::io::Result<()> + Send + 'static) {
        let Some(recent) = self.imp().recent.borrow().clone() else {
            return;
        };
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let changed = off_thread(move || Ok(change(&recent)?)).await;
                if let Err(refusal) = changed {
                    window.tell_trouble(&window.list_failed(&refusal));
                }
                // Else it is read when the first page is shown again, and no disk is looked at before.
                let page = window.imp().pages.visible_page();
                if page.is_some_and(|page| page.tag().as_deref() == Some(WELCOME)) {
                    window.show_opened_before();
                }
            }
        ));
    }

    fn list_failed(&self, refusal: &Refusal) -> String {
        let detail = refusal.to_string();
        let detail = [("detail", Value::Str(&detail))];
        self.strings().with("app.recent.failed", &detail)
    }

    /// Read the list, and show it on the first page.
    pub(super) fn show_opened_before(&self) {
        let reading = self.imp().reading.get() + 1;
        self.imp().reading.set(reading);
        let recent = self.imp().recent.borrow().clone();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let list = match recent {
                    Some(recent) => Some(off_thread(move || Ok(recent.read()?)).await),
                    None => None,
                };
                if window.imp().reading.get() == reading {
                    window.put_list(list);
                }
            }
        ));
    }

    fn put_list(&self, list: Option<Result<List, Refusal>>) {
        let Some(place) = self.imp().opened_before.get() else {
            return;
        };
        let had_keys = place.focus_child().is_some();
        while let Some(old) = place.first_child() {
            place.remove(&old);
        }
        match list {
            // There is nothing to say before a library was opened.
            Some(Ok(list)) if !list.libraries.is_empty() || !list.keeps => {
                if !list.libraries.is_empty() {
                    self.put_libraries(place, &list);
                }
                place.append(&self.choices(&list));
            }
            Some(Err(refusal)) => {
                let trouble = notice();
                show_notice(&trouble, Some(&self.list_failed(&refusal)));
                place.append(&trouble);
                place.append(&self.clear_button());
            }
            _ => {}
        }
        // What had the keys went away. They stay in the list, or go to the first button.
        if had_keys && !place.child_focus(gtk4::DirectionType::TabForward) {
            self.child_focus(gtk4::DirectionType::TabForward);
        }
    }

    fn put_libraries(&self, place: &gtk4::Box, list: &List) {
        let title = self.strings().get("app.recent.title");
        place.append(&heading(&title));
        let rows = boxed_list();
        name(&rows, &title);
        for entry in &list.libraries {
            rows.append(&self.opened_before(entry));
        }
        place.append(&rows);
        place.append(&self.clear_button());
    }

    /// The row of `entry`. What is in its folder now is said as soon as its disk answers.
    fn opened_before(&self, entry: &Entry) -> adw::ActionRow {
        let strings = self.strings();
        let called = entry.name();
        let row = row(&called, &entry.path.display().to_string());
        row.set_activatable(true);
        let again = entry.clone();
        row.connect_activated(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.open_again(again.clone())
        ));

        let label = strings.with("app.recent.remove", &[("name", Value::Str(&called))]);
        let remove = gtk4::Button::builder()
            .icon_name("list-remove-symbolic")
            .tooltip_text(&label)
            .valign(Align::Center)
            .css_classes(["flat"])
            .build();
        name(&remove, &label);
        let id = entry.library_id;
        remove.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.change_list(move |recent| recent.remove(id).map(drop))
        ));
        row.add_suffix(&remove);

        let looked = entry.clone();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            row,
            async move {
                let path = looked.path.clone();
                if let Ok(there) = off_thread(move || Ok(looked.look())).await {
                    row.set_subtitle(&window.strings().opened_before(&path, there));
                }
            }
        ));
        row
    }

    fn clear_button(&self) -> gtk4::Button {
        let clear = gtk4::Button::builder()
            .label(self.strings().get("app.recent.clear"))
            .halign(Align::Center)
            .build();
        clear.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.change_list(Recent::clear)
        ));
        clear
    }

    /// Whether a list is kept, and whether the last library is opened at start.
    fn choices(&self, list: &List) -> gtk4::ListBox {
        let choices = boxed_list();
        name(&choices, &self.strings().get("app.recent.choices"));
        choices.append(&self.choice("app.recent.keep", list.keeps, Recent::keep));
        if list.keeps {
            choices.append(&self.choice(
                "app.recent.open_last",
                list.opens_last,
                Recent::open_last,
            ));
        }
        choices
    }

    fn choice(
        &self,
        key: &str,
        is_on: bool,
        choose: fn(&Recent, bool) -> std::io::Result<()>,
    ) -> adw::SwitchRow {
        let strings = self.strings();
        let title = strings.get(&format!("{key}.title"));
        let row = adw::SwitchRow::builder()
            .title(&title)
            .subtitle(strings.get(&format!("{key}.description")))
            .active(is_on)
            .build();
        name_parts::<gtk4::Switch>(row.upcast_ref(), &title);
        row.connect_active_notify(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |row| {
                let is_on = row.is_active();
                window.change_list(move |recent| choose(recent, is_on));
            }
        ));
        row
    }
}
