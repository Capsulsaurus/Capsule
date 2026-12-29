//! A video, lent to the system's player.
//!
//! A program that is given the path of an original can change it, whatever the file's mode says: it
//! runs as the user, who owns the file. So the player gets a copy ([`Loan`]). The copy is made in
//! the library's staging folder, because a filesystem that shares blocks between files (Btrfs, XFS)
//! then makes it at once and at no cost in space. Elsewhere it takes as long, and as much space, as
//! the video. A window holds one copy at a time ([`Lender`]). It is removed with the loan, and what a
//! crash leaves is removed when the library is opened next ([Maintenance](https://docs/design/filesystem/maintenance/#scrubbing), S2).

use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use capsule_app::session::Session;
use capsule_core::crypto::provenance::KeyMode;
use capsule_library::lifecycle::{AssetState, Workspace};
use thiserror::Error;
use uuid::Uuid;

/// Why a video is not opened.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Refusal {
    /// Its original is not on this device.
    #[error("the original is not on this device")]
    NotHere,
    /// It came through an upload link, from someone nobody can name.
    #[error("the video came through an upload link")]
    FromGuest,
    /// The system has no program for videos of its kind.
    #[error("there is no video player")]
    NoPlayer,
    /// Anything else, in English: a full disk, say.
    #[error("{0}")]
    Other(String),
}

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Self {
        Self::Other(error.to_string())
    }
}

/// What a copy of a video is made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    video: Uuid,
    original: PathBuf,
    /// The folder for the copy.
    staging: PathBuf,
    /// The original's extension, which says what kind of video it is.
    pub ext: String,
}

impl Source {
    /// What `ws` holds of `video`. Changes nothing.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotHere`], and [`Refusal::FromGuest`] for a stranger's file, which no codec of the
    /// system may read ([Clients](https://docs/design/clients/#sandboxed-decoder), D5).
    pub fn of(ws: &Workspace, video: &Uuid) -> Result<Self, Refusal> {
        let asset = ws.asset(video).ok_or(Refusal::NotHere)?;
        if is_from_guest(asset) {
            return Err(Refusal::FromGuest);
        }
        let original = ws.original_path(video).filter(|path| path.is_file());
        Ok(Self {
            video: *video,
            original: original.ok_or(Refusal::NotHere)?,
            staging: ws.root().join(".library").join("staging"),
            ext: asset.ext.clone(),
        })
    }

    /// Ask the library's own thread for the [`Source`] of `video`. Nothing comes when it is closed.
    #[must_use]
    pub fn ask(session: &Session, video: Uuid) -> Receiver<Result<Self, Refusal>> {
        let (answer, source) = channel();
        // An ended session answers nobody, which the receiver reads.
        let _ = session.run(move |ws| {
            let _ = answer.send(Self::of(ws, &video));
        });
        source
    }
}

/// Whether a guest sealed the file. Its key is then wrapped for the album, and its blob names no
/// epoch. The other wrapped keys are those of a photo that is in several albums, and its blob names
/// the epoch of the first.
fn is_from_guest(asset: &AssetState) -> bool {
    asset.chain.records().iter().any(|record| {
        let core = &record.manifest.core;
        core.key_mode == KeyMode::Wrapped && core.sealed_epoch.is_none()
    })
}

/// A copy of a video for a player to open. The file goes when this is dropped, and a player that has
/// it open plays on.
#[derive(Debug)]
pub struct Loan {
    video: Uuid,
    path: PathBuf,
    /// How the copy was when it was finished.
    finished: Option<Seen>,
}

type Seen = (u64, SystemTime, bool);

fn look(path: &Path) -> io::Result<Seen> {
    let file = fs::metadata(path)?;
    Ok((file.len(), file.modified()?, file.permissions().readonly()))
}

/// How much is copied between two looks at whether to stop. A multiple of every block size, because
/// only whole blocks are shared.
const PIECE: u64 = 64 << 20;

impl Loan {
    /// Copy the video of `source`, or lend `kept` again if it is a copy of the same one that nobody
    /// changed. Another `kept` is removed first. `None` once `stop` is set. Slow, so never on the
    /// thread that draws.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotHere`] when the original went away, and [`Refusal::Other`] when the copy
    /// cannot be written. Nothing of it stays.
    #[tracing::instrument(level = "debug", skip_all, fields(video = %source.video))]
    pub fn of(
        source: &Source,
        kept: Option<Self>,
        stop: &AtomicBool,
    ) -> Result<Option<Self>, Refusal> {
        if let Some(kept) = kept
            && kept.is_of(source)
        {
            tracing::debug!("the copy is lent again");
            return Ok(Some(kept));
        }
        let original = File::open(&source.original).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => Refusal::NotHere,
            _ => error.into(),
        })?;
        fs::create_dir_all(&source.staging)?;
        let name = format!("play-{}.{}", Uuid::now_v7().simple(), source.ext);
        let path = source.staging.join(name);
        let mut copy = File::create_new(&path)?;
        // From here on a failure removes the file.
        let mut loan = Self {
            video: source.video,
            path,
            finished: None,
        };
        let Some(bytes) = copy_until(&original, &mut copy, stop)? else {
            tracing::debug!("the copy was stopped");
            return Ok(None);
        };
        // The mode protects nothing, but a player that would save into the file says that it cannot.
        let mut mode = copy.metadata()?.permissions();
        mode.set_readonly(true);
        copy.set_permissions(mode)?;
        drop(copy);
        loan.finished = Some(look(&loan.path)?);
        tracing::info!(bytes, "a video was copied for the player");
        Ok(Some(loan))
    }

    /// Where the copy is.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn is_of(&self, source: &Source) -> bool {
        self.video == source.video
            && self.finished.is_some()
            && look(&self.path).ok() == self.finished
    }
}

impl Drop for Loan {
    fn drop(&mut self) {
        match fs::remove_file(&self.path) {
            Ok(()) => tracing::debug!(path = %self.path.display(), "a player's copy is removed"),
            // The program it was lent to may have removed it.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %self.path.display(), %error, "a player's copy was not removed");
            }
        }
    }
}

/// Copy `from` to `to`, and say how many bytes that were. `None` once `stop` is set.
fn copy_until(from: &File, to: &mut File, stop: &AtomicBool) -> io::Result<Option<u64>> {
    let mut bytes = 0;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        // Between two files the standard library has the kernel copy, which shares blocks if it can.
        let copied = io::copy(&mut Read::take(from, PIECE), to)?;
        if copied == 0 {
            to.flush()?;
            return Ok(Some(bytes));
        }
        bytes += copied;
    }
}

/// The videos that one window opens: one at a time, and with one copy.
#[derive(Debug, Default)]
pub struct Lender {
    /// What is being opened.
    opening: RefCell<Option<Opening>>,
    /// Kept until the next video is copied or the library is let go: nothing tells when a player is
    /// done with it.
    lent: Lent,
}

/// The copy. Locked for as long as one is being made.
type Lent = Arc<Mutex<Option<Loan>>>;

/// A crash while it was held left a copy or none, and both are in order.
fn hold(lent: &Lent) -> MutexGuard<'_, Option<Loan>> {
    lent.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Lender {
    /// Start to open `video`, and stop what else is being opened. `None` while the same one is being
    /// opened: a key that is held would start a slow copy again at every repeat.
    pub fn begin(&self, video: Uuid) -> Option<Opening> {
        let is_under_way = |opening: &Opening| opening.video == video;
        if self.opening.borrow().as_ref().is_some_and(is_under_way) {
            return None;
        }
        self.stop();
        let opening = Opening {
            video,
            stop: Arc::default(),
            lent: Arc::clone(&self.lent),
        };
        self.opening.replace(Some(opening.clone()));
        Some(opening)
    }

    /// Nothing is being opened any more. The copy that a player has stays.
    pub fn stop(&self) {
        if let Some(opening) = self.opening.take() {
            opening.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Stop, and take the copy away. Waits until one that is being made is gone, because
    /// the app may end right after this. That takes a piece of the video at most, and none is made
    /// later.
    pub fn let_go(&self) {
        self.stop();
        hold(&self.lent).take();
    }
}

/// One video being opened.
#[derive(Debug, Clone)]
pub struct Opening {
    video: Uuid,
    stop: Arc<AtomicBool>,
    lent: Lent,
}

impl Opening {
    /// Whether nobody waits for it any more.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Make the copy of `source`, which the [`Lender`] keeps, and say where it is. `None` when that
    /// was stopped. Slow, so never on the thread that draws.
    ///
    /// # Errors
    ///
    /// Those of [`Loan::of`].
    pub fn lend(&self, source: &Source) -> Result<Option<PathBuf>, Refusal> {
        let mut lent = hold(&self.lent);
        // Looked at under the lock: whoever let go has had it since, and no file may follow.
        if self.is_stopped() {
            return Ok(None);
        }
        let kept = lent.take();
        *lent = Loan::of(source, kept, &self.stop)?;
        Ok(lent.as_ref().map(|loan| loan.path().to_owned()))
    }
}

#[cfg(test)]
mod tests;
