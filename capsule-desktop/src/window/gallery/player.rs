//! Opening the current video in the system's default player.
//!
//! The player gets a copy ([`crate::play`]), and the app decodes nothing. A large video can take a
//! while to copy, so a notice says that it is being opened. Going on to another photo stops that.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::Receiver;

use gtk4::prelude::*;
use gtk4::{gio, glib};
use uuid::Uuid;

use super::super::{notice, show_notice};
use super::Gallery;
use crate::play::{Lender, Opening, Refusal, Source};

/// The video that is opened, and what is said of it.
#[derive(Debug)]
pub(super) struct Playing {
    /// The video that the notice is about.
    video: Cell<Option<Uuid>>,
    lender: Lender,
    /// The notice below the grid. The page of one photo has its own.
    pub(super) notice: gtk4::Label,
}

impl Playing {
    pub(super) fn new() -> Self {
        Self {
            video: Cell::default(),
            lender: Lender::default(),
            notice: notice(),
        }
    }

    /// Say on `label` what the notice below the grid says, now and later.
    pub(super) fn repeat_on(&self, label: &gtk4::Label) {
        for property in ["label", "visible", "css-classes"] {
            let binding = self.notice.bind_property(property, label, property);
            binding.sync_create().build();
        }
    }

    /// Stop what is being opened. The copy that a player has stays.
    fn stop(&self) {
        self.video.take();
        self.lender.stop();
    }

    /// Stop, and take the copy away. It is gone when this returns.
    pub(super) fn let_go(&self) {
        self.video.take();
        self.lender.let_go();
    }
}

impl Gallery {
    /// Open the current photo in the system's player, if it is a video.
    pub(super) fn play(self: &Rc<Self>) {
        let video = {
            let browser = self.browser.borrow();
            browser
                .current()
                .filter(|photo| photo.is_video)
                .map(|photo| photo.id)
        };
        let (Some(video), Some(session)) = (video, self.session.upgrade()) else {
            return;
        };
        let Some(opening) = self.playing.lender.begin(video) else {
            // The key was pressed again, or held.
            return;
        };
        self.playing.video.set(Some(video));
        self.tell_player(Some(&self.strings.get("app.viewer.player.opening")), false);

        let source = Source::ask(&session, video);
        // Not across the wait: the window's handle is the last one when the library is closed.
        drop(session);
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = gallery)]
            self,
            async move {
                let opened = gallery.lend_and_launch(source, &opening).await;
                if opening.is_stopped() {
                    return;
                }
                gallery.playing.stop();
                if let Err(refusal) = &opened {
                    tracing::warn!(%video, %refusal, "a video was not opened");
                    gallery.playing.video.set(Some(video));
                }
                let trouble = opened
                    .err()
                    .map(|refusal| gallery.strings.unopened(&refusal));
                gallery.tell_player(trouble.as_deref(), true);
            }
        ));
    }

    async fn lend_and_launch(
        &self,
        source: Receiver<Result<Source, Refusal>>,
        opening: &Opening,
    ) -> Result<(), Refusal> {
        let crashed = |_| Err(Refusal::Other("internal error".to_owned()));
        let asked = opening.clone();
        let lent = gio::spawn_blocking(move || prepare(&source, &asked)).await;
        let Some((copy, kind)) = lent.unwrap_or_else(crashed)? else {
            return Ok(());
        };
        if opening.is_stopped() {
            return Ok(());
        }
        let uri = gio::File::for_path(copy).uri();
        // It was looked for on the pool, so this reads what the system keeps in memory.
        let player = gio::AppInfo::default_for_type(&kind, false).ok_or(Refusal::NoPlayer)?;
        let context = self.view.display().app_launch_context();
        let launched = player.launch_uris_future(&[&uri], Some(&context)).await;
        launched.map_err(|error| Refusal::Other(error.to_string()))?;
        tracing::info!(player = %player.name(), "a video was given to the player");
        Ok(())
    }

    /// The current photo may be another one: then what was opened or said of the last one is over.
    pub(super) fn keep_playing(&self) {
        let current = self.browser.borrow().current().map(|photo| photo.id);
        if self
            .playing
            .video
            .get()
            .is_some_and(|video| Some(video) != current)
        {
            self.playing.stop();
            self.tell_player(None, false);
        }
    }

    /// Say what became of opening a video, wherever the user is.
    fn tell_player(&self, text: Option<&str>, is_trouble: bool) {
        let class = if is_trouble { "error" } else { "dim-label" };
        self.playing.notice.set_css_classes(&[class]);
        show_notice(&self.playing.notice, text);
    }
}

/// Copy the video, and say what kind it is. `None` when that was stopped. Slow. Nothing is copied
/// when the system has no player for it.
fn prepare(
    source: &Receiver<Result<Source, Refusal>>,
    opening: &Opening,
) -> Result<Option<(PathBuf, glib::GString)>, Refusal> {
    let closed = |_| Refusal::Other("the library is closed".to_owned());
    let source = source.recv().map_err(closed)??;
    let (kind, _) = gio::content_type_guess(Some(format!("video.{}", source.ext)), None);
    if gio::AppInfo::default_for_type(&kind, false).is_none() {
        return Err(Refusal::NoPlayer);
    }
    let copy = opening.lend(&source)?;
    Ok(copy.map(|copy| (copy, kind)))
}
