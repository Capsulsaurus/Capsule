//! Makes the thumbnails and previews that the library does not have, by itself, once it is open: a
//! library whose photos were imported without a decoder shows them all the same, but reads every
//! original again each time.
//!
//! The library's session does the work ([`Session::make_pictures`]), and lets go of it for an import
//! or an edit folder. This starts it again after those, says beside the photos how far it is, and
//! says there why a photo stays without a picture.
//!
//! [`Session::make_pictures`]: capsule_app::session::Session::make_pictures

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use capsule_app::session::Event;
use capsule_library::decoder::heic_turned_away;
use capsule_library::import::CancellationToken;
use capsule_library::lifecycle::{LifecycleError, MissingDerivatives, MissingEvent};
use capsule_library::progress::{Amount, Phase};
use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{Align, glib};
use uuid::Uuid;

use super::gallery::name;
use super::{Window, column, notice, paragraph, pill, show_notice};
use crate::import::Watch;
use crate::pictures::NoDecoder;
use crate::strings::Strings;

/// How often progress is drawn, and the photos on the screen are noted.
const TICK: Duration = Duration::from_millis(250);

/// How long it runs before anything is said of it. Most libraries lack nothing.
const SOON: Duration = Duration::from_secs(1);

/// The making of what is missing, and the widgets that show it.
#[derive(Debug)]
pub(super) struct Maker {
    window: glib::WeakRef<Window>,
    strings: Strings,
    run: RefCell<Option<Run>>,
    /// The user does not want it in this window any more.
    is_stopped: Cell<bool>,
    /// The photos on the screen, for the thread that asks which come first.
    on_screen: Arc<Mutex<Vec<Uuid>>>,

    /// What the library's page says.
    pub(super) side: gtk4::Box,
    status: gtk4::Label,
    bar: gtk4::ProgressBar,
    stop: gtk4::Button,
    go_on: gtk4::Button,
    notice: gtk4::Label,
    how: gtk4::Button,
}

/// One that is going on.
#[derive(Debug)]
struct Run {
    stop: CancellationToken,
    watch: Watch,
    began: Instant,
}

impl Maker {
    pub(super) fn new(window: &Window) -> Rc<Self> {
        let strings = window.strings().clone();
        let say = |key: &str| strings.get(&format!("app.pictures.{key}"));
        let status = paragraph("");
        status.set_halign(Align::Center);
        let bar = gtk4::ProgressBar::new();
        name(&bar, &say("title"));
        let maker = Rc::new(Self {
            window: window.downgrade(),
            run: RefCell::default(),
            is_stopped: Cell::default(),
            on_screen: Arc::default(),
            side: column(),
            status,
            bar,
            stop: pill(&say("stop")),
            go_on: pill(&say("make")),
            notice: notice(),
            how: how_to(&strings),
            strings,
        });
        // Its margins are those of the box around it.
        for margin in ["margin-start", "margin-end", "margin-top", "margin-bottom"] {
            maker.side.set_property(margin, 0);
        }
        // Nothing is wrong with the library.
        maker.notice.remove_css_class("error");
        for part in [
            maker.status.upcast_ref::<gtk4::Widget>(),
            maker.bar.upcast_ref(),
            maker.stop.upcast_ref(),
            maker.go_on.upcast_ref(),
            maker.notice.upcast_ref(),
            maker.how.upcast_ref(),
        ] {
            part.set_visible(false);
            part.set_margin_start(6);
            part.set_margin_end(6);
            maker.side.append(part);
        }
        maker.stop.connect_clicked(glib::clone!(
            #[weak]
            maker,
            move |_| {
                tracing::info!("the making of previews was stopped by the user");
                maker.is_stopped.set(true);
                maker.end();
            }
        ));
        maker.go_on.connect_clicked(glib::clone!(
            #[weak]
            maker,
            move |_| {
                maker.is_stopped.set(false);
                maker.begin();
            }
        ));
        maker
    }

    /// Make what is missing, unless the user stopped that, the window is closing or something else is
    /// going on. The end of that calls this again.
    pub(super) fn begin(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if self.is_stopped.get() || self.is_running() || window.imp().is_closing.get() {
            return;
        }
        let Some(session) = window.imp().session.borrow().clone() else {
            return;
        };
        let on_screen = Arc::clone(&self.on_screen);
        let first = move || {
            on_screen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        };
        let note_sent = |ws: &_| {
            // What could not be read is in the log, and every photo then counts as sent.
            let _ = capsule_cli::sent::note_from_disk(ws);
        };
        let stop = match session.make_pictures(first, note_sent) {
            Ok(stop) => stop,
            Err(refused) => {
                tracing::debug!(%refused, "the missing previews are made later");
                return;
            }
        };
        self.run.replace(Some(Run {
            stop,
            watch: Watch::default(),
            began: Instant::now(),
        }));
        show_notice(&self.notice, None);
        self.how.set_visible(false);
        self.look_around();
        self.draw();
        let maker = Rc::downgrade(self);
        glib::timeout_add_local(TICK, move || {
            let Some(maker) = maker.upgrade().filter(|maker| maker.is_running()) else {
                return glib::ControlFlow::Break;
            };
            maker.look_around();
            maker.draw();
            glib::ControlFlow::Continue
        });
    }

    /// Whether it is going on.
    fn is_running(&self) -> bool {
        self.run.borrow().is_some()
    }

    /// Stop. The photo that is being read is not waited for by anyone who looks at the window.
    pub(super) fn end(&self) {
        if let Some(run) = &*self.run.borrow() {
            run.stop.cancel();
        }
        self.draw();
    }

    /// Note which photos are on the screen.
    fn look_around(&self) {
        let window = self.window.upgrade();
        let gallery = window.and_then(|window| window.imp().gallery.borrow().clone());
        let now = gallery.map(|gallery| gallery.on_screen());
        *self
            .on_screen
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = now.unwrap_or_default();
    }

    /// Take in what the library's session tells.
    pub(super) fn hear(&self, event: Event) {
        match event {
            Event::PicturesProgress(far) => {
                if let Some(run) = &*self.run.borrow() {
                    match far {
                        MissingEvent::Found(found) => {
                            let found = Amount::of_files(found);
                            run.watch.progress.begin(Phase::Previewing, Some(found));
                        }
                        MissingEvent::Done(_) => run.watch.progress.done(1, 0),
                    }
                }
            }
            Event::PicturesMade { outcome, .. } => {
                self.run.take();
                self.finish(outcome);
            }
            // The session is gone, and with it what was going on.
            Event::Ended => {
                self.run.take();
                self.draw();
            }
            _ => {}
        }
    }

    fn finish(&self, outcome: Result<MissingDerivatives, LifecycleError>) {
        if outcome.as_ref().is_ok_and(|report| report.remaining == 0) {
            // It was done before the stop was heard.
            self.is_stopped.set(false);
        }
        self.draw();
        let report = match outcome {
            Ok(report) => report,
            Err(error) => {
                tracing::warn!(%error, "the missing previews were not made");
                let detail = error.to_string();
                let failed = self.strings.pictures_failed(&detail);
                show_notice(&self.notice, Some(&failed));
                self.go_on.set_visible(true);
                return;
            }
        };
        for (photo, why) in &report.failed {
            tracing::warn!(%photo, why, "a photo got no preview, or not all of them");
        }
        let lacks_decoder = (report.no_codec > 0)
            .then(heic_turned_away)
            .flatten()
            .map(|report| NoDecoder::from(&report));
        if let Some(why) = &lacks_decoder {
            let told = self.strings.no_decoder(why);
            show_notice(&self.notice, Some(&told));
        } else if !report.failed.is_empty() {
            let told = self.strings.pictures_left_out(report.failed.len());
            show_notice(&self.notice, Some(&told));
        }
        self.how.set_visible(lacks_decoder.is_some());
    }

    /// Say how far it is.
    fn draw(&self) {
        let mut run = self.run.borrow_mut();
        let now = Instant::now();
        let is_ending = run.as_ref().is_some_and(|run| run.stop.is_cancelled());
        let far = run
            .as_mut()
            .filter(|run| now.duration_since(run.began) >= SOON)
            .and_then(|run| run.watch.look(now));
        let far = far.filter(|_| !is_ending);
        if let Some(far) = &far {
            self.status
                .set_label(&self.strings.far(far, |_| String::new()));
            self.bar.set_fraction(far.share().unwrap_or_default());
        }
        for part in [
            self.status.upcast_ref::<gtk4::Widget>(),
            self.bar.upcast_ref(),
            self.stop.upcast_ref(),
        ] {
            part.set_visible(far.is_some());
        }
        self.go_on
            .set_visible(self.is_stopped.get() && (run.is_none() || is_ending));
        self.go_on.set_sensitive(run.is_none());
    }
}

/// The button that leads to how a decoder is installed.
pub(super) fn how_to(strings: &Strings) -> gtk4::Button {
    let how = pill(&strings.get("app.pictures.how"));
    how.connect_clicked(|how| {
        let window = how.root().and_downcast::<gtk4::Window>();
        let page = capsule_cli::decoders::heic_guide();
        tracing::debug!(%page, "the page about decoders is opened");
        gtk4::UriLauncher::new(&page).launch(
            window.as_ref(),
            gtk4::gio::Cancellable::NONE,
            |opened| {
                if let Err(error) = opened {
                    tracing::warn!(%error, "the page about decoders did not open");
                }
            },
        );
    });
    how
}
