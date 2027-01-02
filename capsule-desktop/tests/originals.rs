//! How long a zoom into photos of 200 megapixels takes, and how much memory the pictures take then.
//! Printed and never asserted, because a machine under load is no judge. The widgets are not in it.
//!
//! ```sh
//! cargo test --release -p capsule-desktop --test originals -- --ignored --nocapture
//! ```
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

use capsule_core::media::RawshiftDecoder;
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

#[test]
#[ignore = "a measurement, run by hand"]
fn measures_large_originals() {
    let scratch = TempDir::new().expect("it works");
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
            image.save(&path).expect("it works");
            path
        })
        .collect();
    let (opened, ids) = library_of(scratch.path(), files);
    let reader = Arc::new(Reader::new(Arc::new(opened.session), RawshiftDecoder));
    let (done, ready) = channel();
    let pictures = Pictures::start(Budget::default(), reader, move |key, outcome| {
        let _ = done.send((key, outcome.is_ok()));
    });
    let pictures = pictures.expect("it works");
    // The peak from here on: making the files took more.
    std::fs::write("/proc/self/clear_refs", "5").expect("it works");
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
            assert_eq!(ready.recv().expect("it works"), (key, true));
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
