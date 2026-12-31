//! The panel beside a photo that says what is known of it ([`crate::details`] has the words).

use std::rc::Rc;

use gtk4::glib;
use jiff::civil::DateTime;
use libadwaita as adw;
use libadwaita::prelude::*;
use tokio::sync::oneshot;

use super::{Gallery, Viewer, name_parts};
use crate::details::{self, Facts, Group, Region};

impl Gallery {
    /// Fill the panel for the current photo, unless it is closed or has that photo already.
    pub(super) fn tell_details(self: &Rc<Self>, viewer: &Viewer) {
        let photo = self.browser.borrow().current().map(|photo| photo.id);
        let Some(photo) = photo.filter(|_| viewer.split.shows_sidebar()) else {
            return;
        };
        if viewer.detailed.replace(Some(photo)) == Some(photo) {
            return;
        }
        // The library may be busy for a while, and the facts of the photo before are not of this one.
        viewer.tell(&[]);
        let Some(session) = self.session.upgrade() else {
            return;
        };
        let (answer, facts) = oneshot::channel();
        // An ended session answers nobody, which is read below.
        let _ = session.run(move |ws| {
            let _ = answer.send(Facts::read(ws, photo));
        });
        // Not across the wait: the window's handle is the last one when the library is closed.
        drop(session);
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            async move {
                let facts = facts.await;
                let viewer = gallery.viewer.borrow().clone();
                let Some(viewer) = viewer.filter(|v| v.detailed.get() == Some(photo)) else {
                    return;
                };
                let told = match facts {
                    Ok(Some(facts)) => details::describe(&gallery.strings, REGION, &facts),
                    _ => vec![Group {
                        title: gallery.strings.get("app.viewer.details.failed"),
                        rows: Vec::new(),
                    }],
                };
                viewer.tell(&told);
            }
        ));
    }
}

const REGION: Region = Region {
    size: |bytes| glib::format_size(bytes).into(),
    time: written,
};

/// `time` as the user's region writes it.
fn written(time: DateTime) -> Option<String> {
    let of = |part: i8| i32::from(part);
    let time = glib::DateTime::from_utc(
        time.year().into(),
        of(time.month()),
        of(time.day()),
        of(time.hour()),
        of(time.minute()),
        f64::from(time.second()),
    );
    time.ok()?.format("%x %X").ok().map(Into::into)
}

/// Draw `group`. `nothing` says that nobody recorded anything of it.
pub(super) fn draw(group: &Group, nothing: &str) -> adw::PreferencesGroup {
    // Both are markup here, and neither in a row.
    let drawn = adw::PreferencesGroup::builder()
        .title(glib::markup_escape_text(&group.title))
        .build();
    if group.rows.is_empty() {
        drawn.set_description(Some(&glib::markup_escape_text(nothing)));
    }
    for (title, value) in &group.rows {
        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(value)
            .use_markup(false)
            .subtitle_selectable(true)
            .css_classes(["property"])
            .build();
        drawn.add(&row);
    }
    name_parts::<gtk4::ListBox>(drawn.upcast_ref(), &group.title);
    drawn
}
