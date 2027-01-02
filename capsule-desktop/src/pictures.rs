//! The pictures of the grid and the single view: decoded away from the thread that draws, ahead of
//! where the user looks, and kept in a cache that has a limit.
//!
//! [`Pictures`] decides what is read next and what is kept. It knows no library: what reads is a
//! [`Read`] that it is given, and [`Reader`] is the one for an open library. A picture is read in
//! three steps with threads of their own: the library is asked what it has, for all cells at once; a
//! stored picture is decoded, which takes milliseconds; and only a photo without one waits for its
//! original, which can take seconds and then holds up no stored picture. Every picture is the core's pixels (`capsule_app::preview`), so GTK is never given an encoded photo.

use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZero;
use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::{mem, thread};

use capsule_app::preview::{PreviewImage, Sources, Surface, previewable};
use capsule_app::session::Session;
use capsule_core::media::{Decoder, StillFormat};
use capsule_library::decoder::{HeicReport, heic_report};
use capsule_library::lifecycle::{Workspace, available_memory};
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

    /// What is shown at this size, and the longest edge it has there.
    const fn surface(self) -> (Surface, u32) {
        match self {
            Self::Tile => (Surface::Grid, TILE_EDGE),
            Self::Screen(edge) => (Surface::Single, edge),
            Self::Actual => (Surface::Single, u32::MAX),
        }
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

/// The steps of reading a picture. All are slow, so none runs on the thread that draws.
pub trait Read: Send + Sync + 'static {
    /// What there is of a photo.
    type Found: Send;

    /// What there is of each of `keys`, in their order, or why there is no picture.
    fn find(&self, keys: &[Key]) -> Vec<Result<Self::Found, Unreadable>>;

    /// The answer, where it needs no original: the stored picture, or that there can be none.
    fn stored(&self, key: Key, found: &Self::Found) -> Option<Outcome>;

    /// How many pixels the original has, or zero where nobody knows before it is read.
    fn pixels(&self, key: Key, found: &Self::Found) -> u64;

    /// The picture from the original, or from whatever else there is.
    ///
    /// # Errors
    ///
    /// Why there is none.
    fn original(&self, key: Key, found: &Self::Found) -> Outcome;
}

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
}

impl Read for Reader {
    type Found = Sources;

    /// Asks the thread that owns the library, once for all: during an import it answers between two
    /// files, so a question for each photo would wait for a file each.
    #[tracing::instrument(level = "debug", skip_all, fields(keys = keys.len()))]
    fn find(&self, keys: &[Key]) -> Vec<Result<Sources, Unreadable>> {
        let closed = || Unreadable::Other("the library is closed".to_owned());
        let (answer, found) = channel();
        let asked = keys.to_vec();
        let ask = move |ws: &mut Workspace| {
            let found = asked.into_iter().map(|key| sources(ws, key)).collect();
            // Nobody waits any more when the window was closed.
            let _ = answer.send(found);
        };
        let is_asked = lock(&self.session)
            .as_ref()
            .is_some_and(|session| session.run(ask).is_ok());
        let found = is_asked.then(|| found.recv().ok()).flatten();
        found.unwrap_or_else(|| keys.iter().map(|_| Err(closed())).collect())
    }

    #[tracing::instrument(level = "debug", skip(self, sources))]
    fn stored(&self, key: Key, sources: &Sources) -> Option<Outcome> {
        let (surface, edge) = key.size.surface();
        if let Some(picture) = sources.show_stored(&*self.decoder, surface, edge) {
            return Some(Ok(picture));
        }
        if !sources.stored.is_empty() {
            return None;
        }
        // Said at once, and not after the originals that are waited for.
        let reason = previewable(&sources.ext).err();
        let reason = reason.or_else(|| sources.original.is_none().then(String::new))?;
        Some(Err(why(sources, reason)))
    }

    fn pixels(&self, _: Key, sources: &Sources) -> u64 {
        sources.pixels.unwrap_or_default()
    }

    #[tracing::instrument(level = "debug", skip(self, sources))]
    fn original(&self, key: Key, sources: &Sources) -> Outcome {
        let (surface, edge) = key.size.surface();
        let shown = sources.show(&*self.decoder, surface, edge);
        shown.map_err(|reason| {
            tracing::debug!(%reason, "a photo has no picture");
            why(sources, reason)
        })
    }
}

/// What `ws` has of the photo of `key`.
fn sources(ws: &Workspace, key: Key) -> Result<Sources, Unreadable> {
    let surface = match key.size {
        // The stored preview is no use for the original's pixels.
        Size::Tile | Size::Actual => Surface::Grid,
        Size::Screen(_) => Surface::Single,
    };
    let found = Sources::of(ws, &key.photo, surface);
    let mut sources = found.map_err(|error| Unreadable::Other(error.to_string()))?;
    if key.size == Size::Actual {
        sources.stored.clear();
    }
    Ok(sources)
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

/// How many originals are read at a time. A decoder of a 24 megapixel original holds some 250 MB, so
/// this bounds the memory and not the cores. Of large ones ([`Budget::large`]) one is read at a time.
const READERS: usize = 3;

/// For how many cells the library is asked at once: a screen full of them.
const ASKED_AT_ONCE: usize = 64;

/// How many stored pictures are decoded at a time: half of the cores, because the thread that draws
/// and an import need theirs. Each takes 28 MB at most.
fn decoders() -> usize {
    let cores = thread::available_parallelism().map_or(1, NonZero::get);
    (cores / 2).clamp(2, 8)
}

/// What the pictures may take of the memory.
pub struct Budget {
    /// How many bytes of pixels are kept, without the large originals.
    pub kept: usize,
    /// From how many bytes of pixels on an original is a large one, which has a budget of its own
    /// and pushes no other picture out.
    pub large: usize,
    /// How many bytes of memory the computer has to spare now, if it says so.
    pub spare: Box<dyn Fn() -> Option<u64> + Send + Sync>,
}

impl Default for Budget {
    /// Two dozen pictures or so for the window, and the grid's many times over. A large original is one
    /// of 33 megapixels or more, of which three or fewer would fill that.
    fn default() -> Self {
        Self {
            kept: 512 << 20,
            large: 128 << 20,
            spare: Box::new(available_memory),
        }
    }
}

impl std::fmt::Debug for Budget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Budget")
            .field("kept", &self.kept)
            .field("large", &self.large)
            .finish_non_exhaustive()
    }
}

/// How many large originals are kept at most: 200 megapixels are 800 MB.
const LARGE_KEPT: usize = 2;

/// The part of the memory to spare that they may take: a quarter.
const LARGE_SHARE: u64 = 4;

/// What the reading of an original takes for each of its pixels, at most. A HEIC takes it in the
/// process that decodes it, and a JPEG takes half.
const READING_BYTES: u64 = 16;

/// What a refusal counts as, so that a library full of them has a limit too.
const REFUSAL_COST: usize = 4 << 10;

/// The pictures that are read, waited for and kept.
///
/// Dropping it ends its threads, each after the picture it is at, and waits for none.
pub struct Pictures<R: Read> {
    shared: Arc<Shared<R::Found>>,
}

struct Shared<F> {
    desk: Mutex<Desk<F>>,
    /// The library has something to be asked, or the end is here, as with the other two.
    asking: Condvar,
    /// A picture may be stored.
    decoding: Condvar,
    /// A picture needs its original.
    developing: Condvar,
}

/// How far the reading of a picture is.
enum Stage<F> {
    /// The library is asked what it has.
    Asked,
    /// That is known, and nobody has looked at it.
    Found(F),
    /// No stored picture serves, and the original has this many pixels.
    Lacking(F, u64),
    /// A thread is at it, with this.
    Reading(Origin),
}

/// What a picture is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Stored,
    Original,
    LargeOriginal,
}

/// What is wanted, most urgent first, and what is there. A key is wanted until its picture is there.
struct Desk<F> {
    /// The picture in the single view.
    now: Option<Key>,
    /// The cells on the screen, in the order they came.
    shown: VecDeque<Key>,
    /// What the user is heading for, the likeliest first.
    ahead: VecDeque<Key>,
    /// Those that were begun.
    stages: HashMap<Key, Stage<F>>,
    cache: Cache,
    large: Large,
    closed: bool,
}

impl<R: Read> std::fmt::Debug for Pictures<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let desk = lock(&self.shared.desk);
        f.debug_struct("Pictures")
            .field("kept", &desk.cache.kept.len())
            .field("bytes", &desk.cache.bytes)
            .field("large", &desk.large.kept.len())
            .finish_non_exhaustive()
    }
}

impl<R: Read> Pictures<R> {
    /// Read pictures with `reader`, and keep them within `budget`. `on_ready` is called on
    /// a thread of the reading with each one that was read, so it should pass it on and return.
    ///
    /// # Errors
    ///
    /// The system gave no thread.
    pub fn start(
        budget: Budget,
        reader: Arc<R>,
        on_ready: impl Fn(Key, Outcome) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let desk = Desk {
            now: None,
            shown: VecDeque::new(),
            ahead: VecDeque::new(),
            stages: HashMap::new(),
            cache: Cache {
                limit: budget.kept,
                ..Cache::default()
            },
            large: Large {
                from: budget.large as u64,
                spare: budget.spare,
                is_alone: false,
                kept: VecDeque::new(),
                gone: Vec::new(),
            },
            closed: false,
        };
        // Made first, so that the threads end when one of them cannot be had.
        let pictures = Self {
            shared: Arc::new(Shared {
                desk: Mutex::new(desk),
                asking: Condvar::new(),
                decoding: Condvar::new(),
                developing: Condvar::new(),
            }),
        };
        let on_ready = Arc::new(on_ready);
        let spawn = |work: Work<R>| {
            let shared = Arc::clone(&pictures.shared);
            let (reader, on_ready) = (Arc::clone(&reader), Arc::clone(&on_ready));
            let thread = thread::Builder::new().name("capsule-pictures".to_owned());
            thread.spawn(move || work(&shared, &reader, &*on_ready))
        };
        spawn(ask::<R>)?;
        for _ in 0..decoders() {
            spawn(decode::<R>)?;
        }
        for _ in 0..READERS {
            spawn(develop::<R>)?;
        }
        Ok(pictures)
    }

    /// The picture, if it was read and is still kept.
    #[must_use]
    pub fn get(&self, key: Key) -> Option<Outcome> {
        let mut desk = lock(&self.shared.desk);
        let large = desk.large.get(key).map(Ok);
        large.or_else(|| desk.cache.get(key))
    }

    /// Read `key` for a cell that came on the screen, after those that came before it.
    pub fn want(&self, key: Key) {
        let mut desk = lock(&self.shared.desk);
        if !desk.has(key) && !desk.shown.contains(&key) {
            desk.shown.push_back(key);
            drop(desk);
            self.shared.wake();
        }
    }

    /// Whether a photo is shown alone, so that large originals are kept.
    #[cfg(all(test, feature = "gtk"))]
    pub(crate) fn keeps_large(&self) -> bool {
        lock(&self.shared.desk).large.is_alone
    }

    /// The cell that wanted `key` left the screen. A picture that is being read is still kept.
    pub fn forget(&self, key: Key) {
        let mut desk = lock(&self.shared.desk);
        desk.shown.retain(|wanted| *wanted != key);
        desk.clear_up();
    }

    /// Read `now` before all else, and `ahead` when nothing on the screen waits. Both replace what
    /// the last call asked for. Without a `now` no photo is shown alone, and the large originals are
    /// let go.
    pub fn look_at(&self, now: Option<Key>, ahead: impl IntoIterator<Item = Key>) {
        let mut desk = lock(&self.shared.desk);
        desk.large.is_alone = now.is_some();
        if now.is_none() {
            desk.large.let_go(0);
        }
        desk.now = now.filter(|key| !desk.has(*key));
        let ahead = ahead.into_iter();
        desk.ahead = ahead.filter(|key| !desk.has(*key)).collect();
        desk.clear_up();
        drop(desk);
        self.shared.wake();
    }
}

impl<R: Read> Drop for Pictures<R> {
    fn drop(&mut self) {
        let mut desk = lock(&self.shared.desk);
        desk.closed = true;
        desk.cache = Cache::default();
        desk.large.let_go(0);
        desk.large.gone.clear();
        desk.stages.clear();
        drop(desk);
        self.shared.wake();
    }
}

/// What a thread of the reading does until the end. The last argument is told of each picture.
type Work<R> = fn(&Shared<<R as Read>::Found>, &R, &dyn Fn(Key, Outcome));

/// Ask the library what it has of what is wanted.
fn ask<R: Read>(shared: &Shared<R::Found>, reader: &R, on_ready: &dyn Fn(Key, Outcome)) {
    while let Some(keys) = shared.next(&shared.asking, Desk::take_new) {
        let found = reader.find(&keys);
        let mut refused = Vec::new();
        let mut desk = lock(&shared.desk);
        for (key, found) in keys.into_iter().zip(found) {
            match found {
                Ok(found) => {
                    desk.stages.insert(key, Stage::Found(found));
                }
                Err(reason) => refused.push((key, reason)),
            }
        }
        desk.clear_up();
        drop(desk);
        shared.decoding.notify_all();
        for (key, reason) in refused {
            shared.keep(key, Err(reason), on_ready);
        }
    }
}

/// Decode stored pictures, and pass on what has none. An original is never read here.
fn decode<R: Read>(shared: &Shared<R::Found>, reader: &R, on_ready: &dyn Fn(Key, Outcome)) {
    while let Some((key, found)) = shared.next(&shared.decoding, Desk::take_found) {
        if let Some(outcome) = reader.stored(key, &found) {
            shared.keep(key, outcome, on_ready);
        } else {
            let pixels = reader.pixels(key, &found);
            let mut desk = lock(&shared.desk);
            desk.stages.insert(key, Stage::Lacking(found, pixels));
            desk.clear_up();
            drop(desk);
            shared.developing.notify_one();
        }
    }
}

/// Read originals.
fn develop<R: Read>(shared: &Shared<R::Found>, reader: &R, on_ready: &dyn Fn(Key, Outcome)) {
    while let Some((key, found)) = shared.next(&shared.developing, Desk::take_lacking) {
        shared.keep(key, reader.original(key, &found), on_ready);
        // What is only ahead may have waited for this reader to be free.
        shared.developing.notify_one();
    }
}

impl<F> Shared<F> {
    fn wake(&self) {
        for work in [&self.asking, &self.decoding, &self.developing] {
            work.notify_all();
        }
    }

    /// Wait until `take` gives something. `None` at the end.
    fn next<T>(&self, work: &Condvar, take: fn(&mut Desk<F>) -> Option<T>) -> Option<T> {
        let mut desk = lock(&self.desk);
        loop {
            if desk.closed {
                return None;
            }
            let taken = take(&mut desk);
            let gone = mem::take(&mut desk.large.gone);
            if taken.is_some() || !gone.is_empty() {
                // Before the next one is read, and with nobody waiting for the desk.
                drop(desk);
                drop(gone);
                if taken.is_some() {
                    return taken;
                }
                desk = lock(&self.desk);
                continue;
            }
            desk = work.wait(desk).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The reading of `key` is over.
    fn keep(&self, key: Key, outcome: Outcome, on_ready: &dyn Fn(Key, Outcome)) {
        let mut desk = lock(&self.desk);
        desk.stages.remove(&key);
        desk.now.take_if(|now| *now == key);
        desk.shown.retain(|wanted| *wanted != key);
        desk.ahead.retain(|wanted| *wanted != key);
        if !desk.closed {
            match &outcome {
                Ok(picture) if desk.large.is_large(picture.rgba.len() as u64) => {
                    desk.large.keep(key, picture.clone());
                }
                _ => desk.cache.keep(key, outcome.clone()),
            }
        }
        drop(desk);
        on_ready(key, outcome);
    }
}

impl<F> Desk<F> {
    fn wanted(&self) -> impl Iterator<Item = Key> {
        let urgent = self.now.iter().chain(&self.shown);
        urgent.chain(&self.ahead).copied()
    }

    fn has(&self, key: Key) -> bool {
        self.cache.kept.contains_key(&key) || self.large.kept.iter().any(|(kept, _)| *kept == key)
    }

    /// Drop what was found of what nobody wants any more, so that it is asked again when somebody
    /// does. What a thread is at goes on.
    fn clear_up(&mut self) {
        let wanted: HashSet<Key> = self.wanted().collect();
        self.stages.retain(|key, stage| {
            matches!(stage, Stage::Asked | Stage::Reading(_)) || wanted.contains(key)
        });
    }

    /// What the library is to be asked next: many cells at once, or one picture for the window,
    /// whose stored file is a hundred times larger.
    fn take_new(&mut self) -> Option<Vec<Key>> {
        let new = |key: &Key| !self.stages.contains_key(key);
        let first = self.wanted().find(new)?;
        let mut keys = vec![first];
        if first.size == Size::Tile {
            let cells = self.wanted().filter(|key| key.size == Size::Tile);
            let mut seen = HashSet::from([first]);
            let others = cells.filter(new).filter(|key| seen.insert(*key));
            keys.extend(others.take(ASKED_AT_ONCE - 1));
        }
        let asked = keys.iter().map(|key| (*key, Stage::Asked));
        self.stages.extend(asked);
        Some(keys)
    }

    fn take_found(&mut self) -> Option<(Key, F)> {
        let is_found = |key: &Key| matches!(self.stages.get(key), Some(Stage::Found(_)));
        let key = self.wanted().find(is_found)?;
        self.begin(key)
    }

    fn take_lacking(&mut self) -> Option<(Key, F)> {
        // Each large one takes a gigabyte or more while it is read, so the others wait for it.
        let mut stages = self.stages.values();
        let is_one_read =
            stages.any(|stage| matches!(stage, Stage::Reading(Origin::LargeOriginal)));
        let is_lacking = |key: &Key| {
            matches!(self.stages.get(key), Some(Stage::Lacking(_, pixels))
                if !is_one_read || !self.large.is_large(pixels.saturating_mul(4)))
        };
        let mut urgent = self.now.iter().chain(&self.shown).copied();
        let key = urgent.find(is_lacking).or_else(|| {
            // One reader stays free of what nobody looks at yet, for the next key press.
            let stages = self.stages.values();
            let busy = stages.filter(|stage| {
                matches!(
                    stage,
                    Stage::Reading(Origin::Original | Origin::LargeOriginal)
                )
            });
            let is_free = busy.count() + 1 < READERS;
            let mut ahead = self.ahead.iter().copied();
            is_free.then(|| ahead.find(is_lacking)).flatten()
        })?;
        self.begin(key)
    }

    /// Take what was found of `key`, and note that a thread is at it. Room is made for a large original.
    fn begin(&mut self, key: Key) -> Option<(Key, F)> {
        let (found, origin) = match self.stages.remove(&key)? {
            Stage::Found(found) => (found, Origin::Stored),
            Stage::Lacking(found, pixels) if self.large.is_large(pixels.saturating_mul(4)) => {
                self.large.make_room(pixels);
                (found, Origin::LargeOriginal)
            }
            Stage::Lacking(found, _) => (found, Origin::Original),
            stage @ (Stage::Asked | Stage::Reading(_)) => {
                self.stages.insert(key, stage);
                return None;
            }
        };
        self.stages.insert(key, Stage::Reading(origin));
        Some((key, found))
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

/// The large originals that were used last, while one photo is shown alone.
struct Large {
    /// From how many bytes of pixels on an original is one.
    from: u64,
    spare: Box<dyn Fn() -> Option<u64> + Send + Sync>,
    /// One photo is shown alone. Otherwise nothing is kept.
    is_alone: bool,
    /// The one that was used last is at the end.
    kept: VecDeque<(Key, PreviewImage)>,
    /// Those let go. A thread of the reading drops them, because to give the memory of the largest
    /// back can take longer than a frame. One that is still on the screen is held there too, and its
    /// memory is given back by the thread that draws when that lets go of it last.
    gone: Vec<PreviewImage>,
}

impl Large {
    const fn is_large(&self, bytes: u64) -> bool {
        bytes >= self.from
    }

    fn get(&mut self, key: Key) -> Option<PreviewImage> {
        let at = self.kept.iter().position(|(kept, _)| *kept == key)?;
        let used = self.kept.remove(at)?;
        let picture = used.1.clone();
        self.kept.push_back(used);
        Some(picture)
    }

    /// The memory to spare. A computer that does not say counts as one with none.
    fn spare(&self) -> u64 {
        (self.spare)().unwrap_or_default()
    }

    fn held(&self) -> u64 {
        let sizes = self.kept.iter().map(|(_, picture)| picture.rgba.len());
        sizes.sum::<usize>() as u64
    }

    /// Keep `picture`, and as many of the others as there is memory for.
    fn keep(&mut self, key: Key, picture: PreviewImage) {
        if !self.is_alone {
            return;
        }
        self.kept.retain(|(kept, _)| *kept != key);
        self.kept.push_back((key, picture));
        // What is held here is not in what the computer has to spare.
        let most = (self.spare() + self.held()) / LARGE_SHARE;
        while self.kept.len() > LARGE_KEPT || self.held() > most {
            self.let_go(self.kept.len() - 1);
        }
        tracing::debug!(
            most,
            held = self.held(),
            kept = self.kept.len(),
            "the large originals that are kept"
        );
    }

    /// Keep no more than the `stay` that were used last.
    fn let_go(&mut self, stay: usize) {
        let gone = self.kept.len().saturating_sub(stay);
        let gone = self.kept.drain(..gone).map(|(_, picture)| picture);
        self.gone.extend(gone);
    }

    /// Before an original of `pixels` is read: one stays, or none where the reading would have too
    /// little memory beside it.
    fn make_room(&mut self, pixels: u64) {
        let spare = self.spare();
        let stay = usize::from(spare >= pixels.saturating_mul(READING_BYTES));
        self.let_go(stay);
        tracing::debug!(spare, pixels, stay, "room is made for a large original");
    }
}

/// Every value behind these locks is whole between two statements, whatever thread died.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
