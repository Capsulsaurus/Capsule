//! What is read first, what is kept, and why there is no picture.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use capsule_core::media::RawshiftDecoder;
use capsule_library::decoder::{Place, UnfitFfmpeg};
use tempfile::TempDir;

use super::*;
use crate::library::{self, Opened, Step};

fn key(photo: u128) -> Key {
    let photo = Uuid::from_u128(photo);
    let size = Size::Tile;
    Key { photo, size }
}

fn picture(bytes: usize) -> PreviewImage {
    PreviewImage {
        width: 1,
        height: 1,
        rgba: vec![0; bytes].into(),
    }
}

#[test]
fn a_small_photo_is_whole_and_a_thumbnail_that_stands_for_a_large_one_is_not() {
    let is_whole = |size: Size, width, height| {
        let rgba = Vec::new().into();
        size.is_whole(&PreviewImage {
            width,
            height,
            rgba,
        })
    };
    let screen = Size::Screen(1536);
    assert!(is_whole(screen, 300, 150));
    assert!(is_whole(screen, 100, 200));
    assert!(!is_whole(screen, 1536, 768));
    assert!(!is_whole(screen, 256, 128));
    assert!(!is_whole(screen, 128, 256));
    assert!(is_whole(Size::Tile, 100, 50));
    assert!(!is_whole(Size::Tile, 256, 128));
}

/// Photos from this one on have a stored picture.
const STORED: u128 = 1000;

/// Photos from this one on have a large original, of 25 pixels.
const LARGE: u128 = 500;

/// Pictures of ten bytes, and large ones of a hundred. Reading an original waits for a word, so that a test decides what is
/// waiting.
struct Fake {
    asked: Sender<Vec<Key>>,
    starts: Sender<Key>,
    gate: Mutex<Receiver<()>>,
}

impl Read for Fake {
    type Found = ();

    fn find(&self, keys: &[Key]) -> Vec<Result<(), Unreadable>> {
        let _ = self.asked.send(keys.to_vec());
        keys.iter().map(|_| Ok(())).collect()
    }

    fn stored(&self, key: Key, (): &()) -> Option<Outcome> {
        (key.photo.as_u128() >= STORED).then(|| Ok(picture(10)))
    }

    fn pixels(&self, key: Key, (): &()) -> u64 {
        if (LARGE..STORED).contains(&key.photo.as_u128()) {
            25
        } else {
            0
        }
    }

    fn original(&self, key: Key, found: &()) -> Outcome {
        self.starts.send(key).unwrap();
        let _ = lock(&self.gate).recv();
        let bytes = self.pixels(key, found) * 4;
        Ok(picture(if bytes > 0 { bytes as usize } else { 10 }))
    }
}

struct Bench {
    pictures: Pictures<Fake>,
    /// The keys, as the library is asked for them.
    asked: Receiver<Vec<Key>>,
    /// The keys, as the reading of their originals starts.
    started: Receiver<Key>,
    /// One word lets one reading end.
    go: Sender<()>,
    ready: Receiver<Key>,
}

const SOON: Duration = Duration::from_secs(30);

impl Bench {
    fn new(limit: usize) -> Self {
        Self::with_spare(limit, Arc::new(AtomicU64::new(1 << 20)))
    }

    /// With this much memory to spare.
    fn with_spare(limit: usize, spare: Arc<AtomicU64>) -> Self {
        let (asks, asked) = channel();
        let (starts, started) = channel();
        let (go, gate) = channel::<()>();
        let (done, ready) = channel();
        let pictures = Pictures::start(
            Budget {
                kept: limit,
                large: 100,
                spare: Box::new(move || Some(spare.load(Ordering::SeqCst))),
            },
            Arc::new(Fake {
                asked: asks,
                starts,
                gate: Mutex::new(gate),
            }),
            move |key, _| {
                let _ = done.send(key);
            },
        );
        let pictures = pictures.unwrap();
        Self {
            pictures,
            asked,
            started,
            go,
            ready,
        }
    }

    /// Until all that is wanted waits for an original or is read from one.
    fn settle(&self) {
        let is_settled = || {
            let desk = lock(&self.pictures.shared.desk);
            desk.wanted().all(|key| {
                matches!(
                    desk.stages.get(&key),
                    Some(
                        Stage::Lacking((), _)
                            | Stage::Reading(Origin::Original | Origin::LargeOriginal)
                    )
                )
            })
        };
        while !is_settled() {
            thread::yield_now();
        }
    }

    fn next(&self) -> u128 {
        let key = self.started.recv_timeout(SOON).expect("one is read");
        key.photo.as_u128()
    }

    /// Let `count` readings end.
    fn end(&self, count: usize) {
        for _ in 0..count {
            self.go.send(()).unwrap();
            self.ready.recv_timeout(SOON).expect("one is ready");
        }
    }

    /// Let one reading end, and tell which key is read after it.
    fn then(&self) -> u128 {
        self.end(1);
        self.next()
    }
}

#[test]
fn the_single_view_comes_first_then_the_cells_on_the_screen_then_what_is_ahead() {
    let bench = Bench::new(1000);
    // Every reader is busy.
    let mut busy: Vec<u128> = Vec::new();
    for at in 1..=READERS as u128 {
        bench.pictures.want(key(at));
        busy.push(bench.next());
    }
    assert_eq!(busy, [1, 2, 3]);
    for at in [10, 11, 12, 13] {
        bench.pictures.want(key(at));
    }
    // Asked for twice is read once, and a cell that left the screen is not read at all.
    bench.pictures.want(key(10));
    bench.pictures.want(key(1));
    bench.pictures.forget(key(11));
    bench.pictures.look_at(Some(key(19)), [key(18)]);
    bench.pictures.look_at(Some(key(20)), [key(10), key(21)]);
    bench.settle();
    assert_eq!([(); 4].map(|()| bench.then()), [20, 10, 12, 13]);
    // One reader is kept free of what is only ahead.
    bench.end(2);
    assert_eq!(bench.next(), 21);
}

#[test]
fn what_is_ahead_never_takes_the_last_reader() {
    let bench = Bench::new(1000);
    let ahead = [key(1), key(2), key(3), key(4)];
    // One after the other, as several threads find out at once which have no stored picture.
    for at in 1..=2 {
        bench.pictures.look_at(None, ahead[..at].iter().copied());
        assert_eq!(bench.next(), at as u128);
    }
    // The other two wait although a reader is free.
    bench.pictures.look_at(None, ahead);
    bench.settle();
    // So a key press is answered at once.
    bench.pictures.look_at(Some(key(5)), ahead);
    assert_eq!(bench.next(), 5);
    bench.settle();
    bench.end(2);
    assert_eq!(bench.next(), 3);
}

#[test]
fn an_original_that_takes_long_holds_up_no_stored_picture() {
    let bench = Bench::new(1000);
    for at in 1..=10 {
        bench.pictures.want(key(at));
    }
    bench.settle();
    for at in STORED..STORED + 40 {
        bench.pictures.want(key(at));
    }
    // No original was let go on.
    let ready = (0..40).map(|_| bench.ready.recv_timeout(SOON).expect("one is ready"));
    let ready: HashSet<u128> = ready.map(|key| key.photo.as_u128()).collect();
    assert_eq!(ready, (STORED..STORED + 40).collect());
}

/// During an import the library answers between two files.
#[test]
fn the_library_is_asked_for_all_cells_at_once_and_for_a_window_s_picture_alone() {
    let bench = Bench::new(1000);
    let screen = Key {
        size: Size::Screen(1536),
        ..key(STORED)
    };
    let cells = (STORED..STORED + 100).map(key);
    bench.pictures.look_at(Some(screen), cells);
    let asked: Vec<Vec<Key>> = (0..3)
        .map(|_| bench.asked.recv_timeout(SOON).unwrap())
        .collect();
    assert_eq!(asked[0], [screen]);
    assert_eq!(
        [asked[1].len(), asked[2].len()],
        [ASKED_AT_ONCE, 100 - ASKED_AT_ONCE]
    );
}

/// Zoom into the photo `at`, and wait until its original is read.
fn zoom(bench: &Bench, at: u128) {
    bench.pictures.look_at(Some(key(at)), []);
    assert_eq!(bench.next(), at);
    bench.end(1);
}

impl Bench {
    /// Which of the large originals `of` are there, without using them.
    fn large(&self, of: impl IntoIterator<Item = u128>) -> Vec<u128> {
        let desk = lock(&self.pictures.shared.desk);
        of.into_iter().filter(|at| desk.has(key(*at))).collect()
    }
}

#[test]
fn the_last_two_large_originals_are_kept_and_push_no_other_picture_out() {
    let bench = Bench::new(20);
    // All that the other budget takes.
    for at in [1, 2] {
        bench.pictures.want(key(at));
        bench.next();
        bench.end(1);
    }
    for at in [LARGE, LARGE + 1] {
        zoom(&bench, at);
    }
    assert_eq!(bench.large([1, 2, LARGE, LARGE + 1]).len(), 4);
    // Going back to the first takes no reading, and makes the other the older one.
    assert!(bench.pictures.get(key(LARGE)).is_some());
    bench.pictures.look_at(Some(key(LARGE)), []);
    zoom(&bench, LARGE + 2);
    assert_eq!(bench.large(LARGE..LARGE + 3), [LARGE, LARGE + 2]);
    assert_eq!(bench.large([1, 2]), [1, 2]);
}

#[test]
fn large_originals_are_let_go_with_the_single_view() {
    let bench = Bench::new(1000);
    zoom(&bench, LARGE);
    zoom(&bench, 1);
    // One is still read when the user goes back to the grid.
    bench.pictures.look_at(Some(key(LARGE + 1)), []);
    bench.next();
    bench.pictures.look_at(None, [key(1)]);
    assert!(bench.large(LARGE..LARGE + 2).is_empty());
    bench.end(1);
    assert!(bench.large(LARGE..LARGE + 2).is_empty());
    assert_eq!(bench.large([1]), [1]);
}

#[test]
fn room_is_made_before_the_next_large_original_is_read() {
    let spare = Arc::new(AtomicU64::new(1 << 20));
    let bench = Bench::with_spare(1000, Arc::clone(&spare));
    for at in [LARGE, LARGE + 1] {
        zoom(&bench, at);
    }
    let all = LARGE..LARGE + 4;
    bench.pictures.look_at(Some(key(LARGE + 2)), []);
    bench.next();
    assert_eq!(bench.large(all.clone()), [LARGE + 1]);
    bench.end(1);
    // Less than reading the next one takes beside what stays.
    spare.store(25 * READING_BYTES - 1, Ordering::SeqCst);
    bench.pictures.look_at(Some(key(LARGE + 3)), []);
    bench.next();
    assert!(bench.large(all.clone()).is_empty());
    bench.end(1);
    // A quarter of 399 bytes and the 100 that it has itself is enough for one.
    assert_eq!(bench.large(all.clone()), [LARGE + 3]);
    // And of 200 it is not.
    spare.store(100, Ordering::SeqCst);
    zoom(&bench, LARGE);
    assert!(bench.large(all).is_empty());
}

#[test]
fn one_large_original_is_read_at_a_time_and_holds_up_no_other_picture() {
    let bench = Bench::new(1000);
    bench.pictures.want(key(LARGE));
    assert_eq!(bench.next(), LARGE);
    bench.pictures.want(key(LARGE + 1));
    bench.settle();
    bench.pictures.want(key(1));
    assert_eq!(bench.next(), 1, "the large one before it waits");
    // The gate lets either go first.
    bench.go.send(()).unwrap();
    bench.go.send(()).unwrap();
    assert_eq!(bench.next(), LARGE + 1);
}

#[test]
fn a_picture_that_was_read_is_there_without_another_reading() {
    let bench = Bench::new(1000);
    assert!(bench.pictures.get(key(1)).is_none());
    bench.pictures.want(key(1));
    bench.next();
    bench.end(1);
    assert_eq!(bench.pictures.get(key(1)), Some(Ok(picture(10))));
    bench.pictures.want(key(1));
    bench.pictures.look_at(Some(key(1)), [key(1)]);
    bench.pictures.want(key(2));
    assert_eq!(bench.next(), 2, "the first is not read again");
}

#[test]
fn the_cache_lets_go_of_the_longest_unused_and_never_exceeds_its_limit() {
    let mut cache = Cache {
        limit: 100,
        ..Cache::default()
    };
    for at in 0..10 {
        cache.keep(key(at), Ok(picture(10)));
    }
    assert!(cache.get(key(0)).is_some());
    cache.keep(key(10), Ok(picture(15)));
    let gone: Vec<u128> = (0..=10)
        .filter(|at| cache.get(key(*at)).is_none())
        .collect();
    assert_eq!((gone, cache.bytes), (vec![1, 2], 95));

    // The same one again is counted once, and a too large one changes nothing.
    cache.keep(key(10), Ok(picture(20)));
    assert_eq!(cache.bytes, 100);
    cache.keep(key(11), Ok(picture(101)));
    assert!(cache.get(key(11)).is_none() && cache.kept.len() == 9);

    // Refusals count too, or a library full of them would have no limit.
    let mut cache = Cache {
        limit: 100 * REFUSAL_COST,
        ..Cache::default()
    };
    for at in 0..300_000 {
        cache.keep(key(at), Err(Unreadable::Video));
        assert!(cache.bytes <= cache.limit);
    }
    assert_eq!(cache.kept.len(), 100);
}

#[test]
fn a_window_gets_no_more_pixels_than_the_next_of_a_few_sizes() {
    for (pixels, edge) in [
        (0, 1536),
        (1536, 1536),
        (1537, 2304),
        (2560, 3072),
        (3840, 3072),
    ] {
        assert_eq!(edge_for(pixels), Size::Screen(edge));
    }
}

/// A library with the files at `files`, and their ids.
fn with(scratch: &Path, files: Vec<PathBuf>) -> (Opened, Vec<Uuid>) {
    let opened = library::enter(&scratch.join("Photos"), Step::Create, "correct horse").unwrap();
    let (answer, ids) = channel();
    let import = move |ws: &mut capsule_library::lifecycle::Workspace| {
        let album = ws.default_album_id();
        let ids = files.iter().map(|file| ws.import_asset(album, file));
        answer.send(ids.map(Result::unwrap).collect()).unwrap();
    };
    opened.session.run(import).unwrap();
    (opened, ids.recv().unwrap())
}

/// A picture of `width` by `height` with a colour that changes from left to right.
fn photo(path: &Path, width: u32, height: u32) {
    let shade = |x: u32, _| image::Rgb([u8::try_from(x * 255 / width).unwrap(), 80, 160]);
    let image = image::RgbImage::from_fn(width, height, shade);
    image.save(path).unwrap();
}

/// All the steps, one after the other.
fn read_through(reader: &Reader, key: Key) -> Outcome {
    let found = reader.find(&[key]).pop().expect("an answer for each")?;
    let stored = reader.stored(key, &found);
    stored.unwrap_or_else(|| reader.original(key, &found))
}

#[test]
fn a_photo_is_read_at_each_size_and_one_that_cannot_be_says_why() {
    let scratch = TempDir::new().unwrap();
    let file = |name: &str| scratch.path().join(name);
    photo(&file("wide.png"), 2000, 1000);
    std::fs::write(file("clip.mov"), "a video").unwrap();
    std::fs::write(file("phone.heic"), "a phone's photo").unwrap();
    std::fs::write(file("torn.jpg"), b"\xFF\xD8\xFF torn").unwrap();
    let names = ["wide.png", "clip.mov", "phone.heic", "torn.jpg"];
    let (opened, ids) = with(scratch.path(), names.map(file).to_vec());
    let session = Arc::new(opened.session);
    let reader = Reader::new(Arc::clone(&session), RawshiftDecoder);
    let read = |photo: Uuid, size| read_through(&reader, Key { photo, size });

    for (size, width) in [
        (Size::Tile, 256),
        (Size::Screen(1536), 1536),
        (Size::Actual, 2000),
    ] {
        let picture = read(ids[0], size).unwrap();
        assert_eq!((picture.width, picture.height), (width, width / 2));
    }
    for size in [Size::Tile, Size::Screen(1536), Size::Actual] {
        assert_eq!(read(ids[1], size), Err(Unreadable::Video));
        let heic = Err(Unreadable::Format("HEIC".to_owned()));
        assert_eq!(read(ids[2], size), heic);
        assert!(matches!(read(ids[3], size), Err(Unreadable::Other(_))));
        assert!(matches!(read(Uuid::nil(), size), Err(Unreadable::Other(_))));
    }

    // The stored tiers stand in for an original that is gone, but never as its pixels.
    let (answer, original) = channel();
    let id = ids[0];
    session
        .run(move |ws| answer.send(ws.original_path(&id).unwrap()).unwrap())
        .unwrap();
    std::fs::remove_file(original.recv().unwrap()).unwrap();
    assert_eq!(read(id, Size::Tile).unwrap().width, 256);
    assert_eq!(read(id, Size::Actual), Err(Unreadable::NotHere));

    // Nothing is read once the library is let go, and nobody else holds it then.
    reader.let_go();
    assert!(matches!(
        read_through(&reader, key(1)),
        Err(Unreadable::Other(reason)) if reason.contains("closed")
    ));
    assert!(Arc::into_inner(session).is_some());
}

/// A field of `/proc/self/status`, in megabytes.
#[cfg(target_os = "linux")]
fn memory(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with(field)).unwrap();
    let kib = line.split_whitespace().nth(1).unwrap();
    kib.parse::<u64>().unwrap() / 1000
}

/// Zooms into photos of 200 megapixels and goes back to one. Printed and never asserted, because a
/// machine under load is no judge. GTK is not in it.
///
/// ```sh
/// cargo test --release -p capsule-desktop --lib -- --ignored --nocapture measures_large_originals
/// ```
#[cfg(target_os = "linux")]
#[test]
#[ignore = "a measurement, run by hand"]
fn measures_large_originals() {
    use std::time::Instant;

    let scratch = TempDir::new().unwrap();
    let files: Vec<PathBuf> = (0..4_u32)
        .map(|at| {
            let path = scratch.path().join(format!("{at}.jpg"));
            let mut state = 0x9E37_79B9_u32 ^ at;
            let image = image::RgbImage::from_fn(16_320, 12_240, |x, y| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (state >> 29) as u8;
                let shade = |at: u32, of: u32| (at * 200 / of) as u8 + noise;
                image::Rgb([shade(x, 16_320), shade(y, 12_240), 90 + noise])
            });
            image.save(&path).unwrap();
            path
        })
        .collect();
    let (opened, ids) = with(scratch.path(), files);
    let reader = Arc::new(Reader::new(Arc::new(opened.session), RawshiftDecoder));
    let (done, ready) = channel();
    let pictures = Pictures::start(Budget::default(), reader, move |key, outcome| {
        let _ = done.send((key, outcome.is_ok()));
    });
    let pictures = pictures.unwrap();
    // The peak from here on: making the files took more.
    std::fs::write("/proc/self/clear_refs", "5").unwrap();
    println!("open: {} MB", memory("VmRSS"));
    for at in [0, 1, 2, 3, 2, 3, 0] {
        let size = Size::Actual;
        let key = Key {
            photo: ids[at],
            size,
        };
        let asked = Instant::now();
        pictures.look_at(Some(key), []);
        let is_there = pictures.get(key).is_some();
        if !is_there {
            assert_eq!(ready.recv().unwrap(), (key, true));
        }
        println!(
            "photo {at}: kept {is_there}, {:.1} ms; {} MB now, {} MB at most",
            asked.elapsed().as_secs_f64() * 1000.0,
            memory("VmRSS"),
            memory("VmHWM")
        );
    }
    let asked = Instant::now();
    pictures.look_at(None, []);
    println!("left in {:.1} ms", asked.elapsed().as_secs_f64() * 1000.0);
    thread::sleep(Duration::from_secs(1));
    println!("in the grid: {} MB", memory("VmRSS"));
}

/// What the user can do about it differs, so each finding is told apart.
#[test]
fn what_was_found_of_a_decoder_says_why_there_is_none() {
    let library = PathBuf::from("/a/libavcodec.so.63");
    let nothing = HeicReport {
        hardware: false,
        ffmpeg: None,
        ffmpeg_missing: Some("in English".to_owned()),
        library: None,
        unfit: None,
        given_up: false,
        place: Place {
            system: String::new(),
            container: None,
        },
    };
    assert_eq!(NoDecoder::from(&nothing), NoDecoder::NoFfmpeg);
    let without = HeicReport {
        library: Some(library.clone()),
        ..nothing.clone()
    };
    let expected = NoDecoder::WithoutHevc(library.clone());
    assert_eq!(NoDecoder::from(&without), expected);
    let unfit = HeicReport {
        unfit: Some(UnfitFfmpeg {
            library,
            version: 6,
        }),
        ..nothing
    };
    assert_eq!(NoDecoder::from(&unfit), NoDecoder::Unfit(6));
    let given_up = HeicReport {
        given_up: true,
        ..without
    };
    assert_eq!(NoDecoder::from(&given_up), NoDecoder::GivenUp);
}
