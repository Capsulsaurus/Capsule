//! The pictures of the grid and the single view: decoded away from the thread that draws, ahead of
//! where the user looks, and kept in a cache that has a limit.
//!
//! [`Pictures`] decides what is read next and what is kept. It knows no library: what reads one
//! picture is a function that it is given, and [`Reader`] is the one for an open library. Every
//! picture is the core's pixels (`capsule_app::preview`), so GTK is never given an encoded photo.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

use capsule_app::preview::{PreviewImage, Sources, Surface, previewable};
use capsule_app::session::Session;
use capsule_core::media::{Decoder, StillFormat};
use capsule_library::decoder::{HeicReport, heic_report};
use uuid::Uuid;

use crate::browse::is_video;

/// How large a picture is wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Size {
    /// For a cell of the grid.
    Tile,
    /// For the whole window, with a long edge of at most this many pixels: see [`edge_for`].
    Screen(u32),
    /// Every pixel of the original.
    Actual,
}

/// The long edge of a tile, which is that of the stored thumbnail.
pub const TILE_EDGE: u32 = 256;

impl Size {
    /// Whether `picture`, read at this size, is all there is of a photo smaller than that.
    ///
    /// One with the edge of the stored thumbnail is taken for that thumbnail, which stands for a
    /// larger photo where nothing else of it can be read.
    #[must_use]
    pub fn is_whole(self, picture: &PreviewImage) -> bool {
        let edge = match self {
            Self::Tile => TILE_EDGE,
            Self::Screen(edge) => edge,
            Self::Actual => u32::MAX,
        };
        let shown = picture.width.max(picture.height);
        shown < edge && shown != TILE_EDGE
    }
}

/// The long edges that a picture for the window has. Few, so that a window that is made a little
/// larger does not read its picture again; the largest is that of the stored preview.
const SCREEN_EDGES: [u32; 3] = [1536, 2304, 3072];

/// The size of a picture that fills `pixels` device pixels along its longer side.
#[must_use]
pub fn edge_for(pixels: u32) -> Size {
    let enough = SCREEN_EDGES.into_iter().find(|edge| *edge >= pixels);
    Size::Screen(enough.unwrap_or(SCREEN_EDGES[2]))
}

/// A picture of a photo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    /// The photo.
    pub photo: Uuid,
    /// How large.
    pub size: Size,
}

/// Why a photo has no picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unreadable {
    /// It is a video, and there is no still of it.
    Video,
    /// It is in a format that no decoder of this build reads: its extension, in capitals.
    Format(String),
    /// It is a HEIC, and this computer has nothing that reads one: what was found of it.
    NoDecoder(NoDecoder),
    /// Its original is not on this device, and nothing smaller is either.
    NotHere,
    /// Anything else, in English: a damaged file, say.
    Other(String),
}

/// Why nothing on this computer reads a HEIC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoDecoder {
    /// The FFmpeg library at this place leaves HEVC out.
    WithoutHevc(PathBuf),
    /// FFmpeg is there in a version that Capsule cannot use.
    Unfit(u32),
    /// No FFmpeg library is where programs look for one.
    NoFfmpeg,
    /// The decoder ended without an answer so often that it is no longer asked.
    GivenUp,
}

impl From<&HeicReport> for NoDecoder {
    fn from(report: &HeicReport) -> Self {
        match (&report.unfit, &report.library) {
            _ if report.given_up => Self::GivenUp,
            (Some(unfit), _) => Self::Unfit(unfit.version),
            (None, Some(library)) => Self::WithoutHevc(library.clone()),
            (None, None) => Self::NoFfmpeg,
        }
    }
}

/// A picture, or why there is none.
pub type Outcome = Result<PreviewImage, Unreadable>;

/// Reads the pictures of an open library.
pub struct Reader {
    /// `None` once the library is let go.
    session: Mutex<Option<Arc<Session>>>,
    decoder: Box<dyn Decoder + Send + Sync>,
}

impl std::fmt::Debug for Reader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reader").finish_non_exhaustive()
    }
}

impl Reader {
    /// Read from the library of `session` with `decoder`.
    pub fn new(session: Arc<Session>, decoder: impl Decoder + Send + Sync + 'static) -> Self {
        Self {
            session: Mutex::new(Some(session)),
            decoder: Box::new(decoder),
        }
    }

    /// Hold the library no longer. Whoever drops the last handle on the session after this waits for
    /// the library to be closed, whatever is still being decoded.
    pub fn let_go(&self) {
        lock(&self.session).take();
    }

    /// Read and decode a picture. Slow, so never on the thread that draws.
    ///
    /// # Errors
    ///
    /// Why there is none.
    #[tracing::instrument(level = "debug", skip(self))]
    pub fn read(&self, key: Key) -> Outcome {
        let sources = self.sources(key)?;
        let shown = match key.size {
            Size::Tile => sources.show(&*self.decoder, Surface::Grid, TILE_EDGE),
            Size::Screen(edge) => sources.show(&*self.decoder, Surface::Single, edge),
            Size::Actual => sources.show(&*self.decoder, Surface::Single, u32::MAX),
        };
        shown.map_err(|reason| {
            tracing::debug!(%reason, "a photo has no picture");
            why(&sources, reason)
        })
    }

    /// What the library has of the photo, asked of the thread that owns it.
    fn sources(&self, key: Key) -> Result<Sources, Unreadable> {
        let Key { photo, size } = key;
        let (answer, sources) = channel();
        let ended = || Unreadable::Other("the library is closed".to_owned());
        lock(&self.session)
            .as_ref()
            .ok_or_else(ended)?
            .run(move |ws| {
                let surface = match size {
                    // The stored preview is no use for the original's pixels.
                    Size::Tile | Size::Actual => Surface::Grid,
                    Size::Screen(_) => Surface::Single,
                };
                // Nobody waits any more when the window was closed.
                let _ = answer.send(Sources::of(ws, &photo, surface));
            })
            .map_err(|_| ended())?;
        let found = sources.recv().map_err(|_| ended())?;
        let mut sources = found.map_err(|error| Unreadable::Other(error.to_string()))?;
        if size == Size::Actual {
            sources.stored.clear();
        }
        Ok(sources)
    }
}

/// Why `sources` gave no picture, when the core's reason was `reason`.
fn why(sources: &Sources, reason: String) -> Unreadable {
    if is_video(&sources.ext) {
        return Unreadable::Video;
    }
    if previewable(&sources.ext).is_err() {
        if StillFormat::from_extension(&sources.ext) == Some(StillFormat::Heic)
            && let Some(report) = heic_report()
        {
            return Unreadable::NoDecoder(NoDecoder::from(&report));
        }
        return Unreadable::Format(sources.ext.to_uppercase());
    }
    if sources.original.is_none() {
        return Unreadable::NotHere;
    }
    Unreadable::Other(reason)
}

/// How many pictures are read at a time. A decoder of a 24 megapixel original holds some 250 MB, and
/// a photo without a stored tier needs its original, so this bounds the memory and not the cores.
const READERS: usize = 3;

/// How many bytes of pixels are kept: two dozen or so for the window, and the grid's many times
/// over.
pub const KEPT: usize = 512 << 20;

/// What a refusal counts as, so that a library full of them has a limit too.
const REFUSAL_COST: usize = 4 << 10;

/// The pictures that are read, waited for and kept.
///
/// Dropping it ends its threads, each after the picture it is at, and waits for none.
pub struct Pictures {
    shared: Arc<Shared>,
}

struct Shared {
    desk: Mutex<Desk>,
    /// Something is wanted, or the end is here.
    work: Condvar,
}

/// What is wanted, most urgent first, and what is there.
#[derive(Default)]
struct Desk {
    /// The picture in the single view.
    now: Option<Key>,
    /// The cells on the screen, in the order they came.
    shown: VecDeque<Key>,
    /// What the user is heading for, the likeliest first.
    ahead: VecDeque<Key>,
    reading: HashSet<Key>,
    cache: Cache,
    closed: bool,
}

impl std::fmt::Debug for Pictures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let desk = lock(&self.shared.desk);
        f.debug_struct("Pictures")
            .field("kept", &desk.cache.kept.len())
            .field("bytes", &desk.cache.bytes)
            .finish_non_exhaustive()
    }
}

impl Pictures {
    /// Read pictures with `read`, and keep at most `limit` bytes of them. `on_ready` is called on a
    /// thread of the reading with each one that was read, so it should pass it on and return.
    ///
    /// # Errors
    ///
    /// The system gave no thread.
    pub fn start(
        limit: usize,
        read: impl Fn(Key) -> Outcome + Send + Sync + 'static,
        on_ready: impl Fn(Key, Outcome) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let cache = Cache {
            limit,
            ..Cache::default()
        };
        let desk = Desk {
            cache,
            ..Desk::default()
        };
        // Made first, so that the threads end when one of them cannot be had.
        let pictures = Self {
            shared: Arc::new(Shared {
                desk: Mutex::new(desk),
                work: Condvar::new(),
            }),
        };
        let work = Arc::new((read, on_ready));
        for _ in 0..READERS {
            let (shared, work) = (Arc::clone(&pictures.shared), Arc::clone(&work));
            thread::Builder::new()
                .name("capsule-pictures".to_owned())
                .spawn(move || {
                    while let Some(key) = shared.next() {
                        let outcome = work.0(key);
                        shared.keep(key, &outcome);
                        work.1(key, outcome);
                    }
                })?;
        }
        Ok(pictures)
    }

    /// The picture, if it was read and is still kept.
    #[must_use]
    pub fn get(&self, key: Key) -> Option<Outcome> {
        lock(&self.shared.desk).cache.get(key)
    }

    /// Read `key` for a cell that came on the screen, after those that came before it.
    pub fn want(&self, key: Key) {
        let mut desk = lock(&self.shared.desk);
        if desk.is_open(key) && !desk.shown.contains(&key) {
            desk.shown.push_back(key);
            drop(desk);
            self.shared.work.notify_one();
        }
    }

    /// The cell that wanted `key` left the screen. A picture that is being read is still kept.
    pub fn forget(&self, key: Key) {
        lock(&self.shared.desk)
            .shown
            .retain(|wanted| *wanted != key);
    }

    /// Read `now` before all else, and `ahead` when nothing on the screen waits. Both replace what
    /// the last call asked for.
    pub fn look_at(&self, now: Option<Key>, ahead: impl IntoIterator<Item = Key>) {
        let mut desk = lock(&self.shared.desk);
        desk.now = now.filter(|key| desk.is_open(*key));
        let ahead = ahead.into_iter().filter(|key| desk.is_open(*key)).collect();
        desk.ahead = ahead;
        drop(desk);
        self.shared.work.notify_all();
    }
}

impl Drop for Pictures {
    fn drop(&mut self) {
        let mut desk = lock(&self.shared.desk);
        desk.closed = true;
        desk.cache = Cache::default();
        drop(desk);
        self.shared.work.notify_all();
    }
}

impl Shared {
    /// Wait for the most urgent key and take it. `None` at the end.
    fn next(&self) -> Option<Key> {
        let mut desk = lock(&self.desk);
        loop {
            if desk.closed {
                return None;
            }
            if let Some(key) = desk.take() {
                desk.reading.insert(key);
                return Some(key);
            }
            desk = self.work.wait(desk).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn keep(&self, key: Key, outcome: &Outcome) {
        let mut desk = lock(&self.desk);
        desk.reading.remove(&key);
        if !desk.closed {
            desk.cache.keep(key, outcome.clone());
        }
    }
}

impl Desk {
    /// Whether `key` is still to be read, and nobody is at it.
    fn is_open(&self, key: Key) -> bool {
        !self.reading.contains(&key) && !self.cache.kept.contains_key(&key)
    }

    fn take(&mut self) -> Option<Key> {
        loop {
            let urgent = self.now.take().or_else(|| self.shown.pop_front());
            // One reader stays free of what nobody looks at yet, for the next key press.
            let is_free = self.reading.len() + 1 < READERS;
            let key = match urgent {
                Some(key) => key,
                None if is_free => self.ahead.pop_front()?,
                None => return None,
            };
            // It may have been wanted twice.
            if self.is_open(key) {
                return Some(key);
            }
        }
    }
}

/// The newest used pictures, up to a number of bytes.
#[derive(Default)]
struct Cache {
    kept: HashMap<Key, (Outcome, u64)>,
    bytes: usize,
    limit: usize,
    /// Counts the uses, which gives each its age.
    clock: u64,
}

fn cost(outcome: &Outcome) -> usize {
    outcome
        .as_ref()
        .map_or(REFUSAL_COST, |picture| picture.rgba.len())
}

impl Cache {
    fn get(&mut self, key: Key) -> Option<Outcome> {
        self.clock += 1;
        let (outcome, used) = self.kept.get_mut(&key)?;
        *used = self.clock;
        Some(outcome.clone())
    }

    /// Keep `outcome`, and let go of the longest unused ones for it. One that is larger than the
    /// limit is not kept, and costs no other its place.
    fn keep(&mut self, key: Key, outcome: Outcome) {
        let added = cost(&outcome);
        if added > self.limit {
            tracing::debug!(bytes = added, "a picture is too large to keep");
            return;
        }
        self.remove(key);
        while self.bytes + added > self.limit {
            let oldest = self.kept.iter().min_by_key(|(_, (_, used))| *used);
            let Some(oldest) = oldest.map(|(key, _)| *key) else {
                break;
            };
            self.remove(oldest);
        }
        self.clock += 1;
        self.bytes += added;
        self.kept.insert(key, (outcome, self.clock));
    }

    fn remove(&mut self, key: Key) {
        if let Some((outcome, _)) = self.kept.remove(&key) {
            self.bytes -= cost(&outcome);
        }
    }
}

/// Every value behind these locks is whole between two statements, whatever thread died.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
