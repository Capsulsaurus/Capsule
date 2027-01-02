//! How long a zoom into photos of 200 megapixels takes, and how much memory the pictures take then.
//! Printed and never asserted, because a machine under load is no judge. The widgets are not in it.
//!
//! ```sh
//! cargo test --release -p capsule-desktop --test originals -- --ignored --nocapture
//! ```
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use capsule_app::session::Event;
use capsule_core::media::RawshiftDecoder;
use capsule_desktop::import::Request;
use capsule_desktop::library::{self, Opened, Step};
use capsule_desktop::pictures::{Budget, Key, Pictures, Reader, Size};
use capsule_library::lifecycle::Workspace;
use tempfile::TempDir;
use uuid::Uuid;

/// A field of `/proc/self/status`, in megabytes.
fn memory(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("Linux");
    let line = status.lines().find(|line| line.starts_with(field));
    let kib = line.and_then(|line| line.split_whitespace().nth(1)?.parse::<u64>().ok());
    kib.expect("a number") * 1024 / 1_000_000
}

/// A library with the files at `files`, and their ids.
fn library_of(scratch: &Path, files: Vec<PathBuf>) -> (Opened, Vec<Uuid>) {
    let opened = library::enter(&scratch.join("Photos"), Step::Create, "correct horse");
    let opened = opened.expect("a library");
    let (answer, ids) = channel();
    let import = move |ws: &mut Workspace| {
        let album = ws.default_album_id();
        let ids = files.iter().map(|file| ws.import_asset(album, file));
        let ids: Vec<Uuid> = ids.map(|id| id.expect("an import")).collect();
        answer.send(ids).expect("it is waited for");
    };
    opened.session.run(import).expect("it is open");
    let ids = ids.recv().expect("they are imported");
    (opened, ids)
}

/// Write `count` noisy JPEGs of 200 megapixels into `folder`, each different from every other `seed`.
fn write_photos(folder: &Path, count: u32, seed: u32) -> Vec<PathBuf> {
    std::fs::create_dir_all(folder).expect("a folder");
    let write = |at: u32| {
        let path = folder.join(format!("{at}.jpg"));
        let mut state = 0x9E37_79B9_u32 ^ (seed + at);
        let image = image::RgbImage::from_fn(16_320, 12_240, |x, y| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (state >> 29) as u8;
            let shade = |at: u32, of: u32| (at * 200 / of) as u8 + noise;
            image::Rgb([shade(x, 16_320), shade(y, 12_240), 90 + noise])
        });
        image.save(&path).expect("a photo");
        path
    };
    (0..count).map(write).collect()
}

/// Zoom into `photos` in turn, go back to the grid, and print what each took.
fn zoom_through(
    pictures: &Pictures<Reader>,
    ready: &Receiver<(Key, bool)>,
    photos: impl IntoIterator<Item = Uuid>,
) {
    // The peak from here on: making the files took more.
    std::fs::write("/proc/self/clear_refs", "5").expect("Linux");
    println!("the grid: {} MB", memory("VmRSS"));
    for photo in photos {
        let size = Size::Actual;
        let key = Key { photo, size };
        let asked = Instant::now();
        pictures.look_at(Some(key), []);
        let is_kept = pictures.get(key).is_some();
        if !is_kept {
            assert_eq!(ready.recv().expect("a picture"), (key, true));
        }
        println!(
            "kept {is_kept}, {:.1} ms; {} MB now, {} MB at most",
            asked.elapsed().as_secs_f64() * 1000.0,
            memory("VmRSS"),
            memory("VmHWM")
        );
    }
    pictures.look_at(None, []);
    thread::sleep(Duration::from_secs(1));
    println!("the grid again: {} MB", memory("VmRSS"));
}

#[test]
#[ignore = "a measurement, run by hand"]
fn measures_large_originals() {
    let scratch = TempDir::new().expect("a folder");
    let files = write_photos(&scratch.path().join("first"), 4, 0);
    let (opened, ids) = library_of(scratch.path(), files);
    let (session, mut events) = (Arc::new(opened.session), opened.events);
    let reader = Arc::new(Reader::new(Arc::clone(&session), RawshiftDecoder));
    let (done, ready) = channel();
    let pictures = Pictures::start(Budget::default(), reader, move |key, outcome| {
        let _ = done.send((key, outcome.is_ok()));
    });
    let pictures = pictures.expect("its threads");
    let photos = [0, 1, 2, 3, 2, 3, 0].map(|at: usize| ids[at]);
    zoom_through(&pictures, &ready, photos);

    println!("while eight more are imported:");
    let folder = scratch.path().join("second");
    write_photos(&folder, 8, 100);
    let request = Request {
        sources: vec![folder],
        ..Request::default()
    };
    let import = request.to_import().expect("no pattern");
    session.import(import).expect("no other runs");
    zoom_through(&pictures, &ready, photos);
    while !matches!(
        events.blocking_recv().expect("it ends"),
        Event::ImportFinished { .. }
    ) {}
    println!("after the import: {} MB at most", memory("VmHWM"));
}
