//! How long a key press takes to show the next photo, and how much memory the app has then. Printed
//! and never asserted, because a machine under load is no judge.
//!
//! ```sh
//! gtk4-broadwayd :5 &
//! GDK_BACKEND=broadway BROADWAY_DISPLAY=:5 GSETTINGS_BACKEND=memory cargo test --release \
//!     -p capsule-desktop --features gtk --test pace -- --ignored --nocapture
//! ```
//!
//! The time ends when the picture is handed to GTK. What the graphics card then takes to draw it is
//! not in it, because there is no card behind this display.

use std::path::Path;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use capsule_app::pass::Grade;
use capsule_desktop::browse::{Browser, Photo, Shelves, Step as Go};
use capsule_desktop::library::{self, Intent, Step};
use capsule_desktop::strings::Strings;
use capsule_desktop::window::Window;
use capsule_library::lifecycle::{Previews, SignedImportOptions};
use gtk4::prelude::*;
use gtk4::{gdk, glib};
use libadwaita as adw;
use tempfile::TempDir;
use uuid::Uuid;

const PASSPHRASE: &str = "correct horse";
const PHOTOS: usize = 24;

/// A field of `/proc/self/status`, in megabytes.
fn memory(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("Linux");
    let line = status.lines().find(|line| line.starts_with(field));
    let kib = line.and_then(|line| line.split_whitespace().nth(1)?.parse::<u64>().ok());
    kib.expect("a number") / 1024
}

/// A noisy JPEG of 24 megapixels, each different.
fn write_photo(path: &Path, seed: u32) {
    let mut state = 0x9E37_79B9_u32 ^ seed;
    let image = image::RgbImage::from_fn(6000, 4000, |x, y| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let noise = (state >> 29) as u8;
        let shade = |at: u32, of: u32| (at * 200 / of) as u8 + noise;
        image::Rgb([shade(x, 6000), shade(y, 4000), 90 + noise])
    });
    image.save(path).expect("a photo");
}

/// Make a library with [`PHOTOS`] photos, with or without their previews.
fn make(scratch: &Path, with_previews: bool) -> std::path::PathBuf {
    let path = scratch.join(if with_previews { "Both" } else { "Thumbnails" });
    let opened = library::enter(&path, Step::Create, PASSPHRASE).expect("a library");
    let files: Vec<_> = (0..PHOTOS)
        .map(|at| scratch.join(format!("{at}.jpg")))
        .collect();
    let (answer, done) = channel();
    let import = move |ws: &mut capsule_library::lifecycle::Workspace| {
        let album = ws.default_album_id();
        for file in &files {
            let options = SignedImportOptions {
                previews: if with_previews {
                    Previews::Now
                } else {
                    Previews::Later
                },
                ..SignedImportOptions::default()
            };
            ws.import_asset_with(album, file, &options)
                .expect("an import");
        }
        answer.send(()).expect("it is waited for");
    };
    opened.session.run(import).expect("it is open");
    done.recv().expect("it is imported");
    path
}

fn find<T: IsA<gtk4::Widget>>(widget: &impl IsA<gtk4::Widget>) -> Option<T> {
    let mut child = widget.as_ref().first_child();
    while let Some(widget) = child {
        let found = widget.downcast_ref::<T>().cloned();
        if let Some(found) = found.or_else(|| find(&widget)) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

fn work_until(is_so: impl Fn() -> bool) {
    while !is_so() {
        glib::MainContext::default().iteration(true);
    }
}

fn work_for(time: Duration) {
    let end = Instant::now() + time;
    glib::timeout_add_local_once(time, || {});
    work_until(|| Instant::now() >= end);
}

/// Go through the library at `path`, waiting `pause` at each photo, and print what a step took.
fn step_through(path: &Path, pause: Duration, what: &str) {
    // The peak from here on: making the libraries took far more.
    std::fs::write("/proc/self/clear_refs", "5").expect("Linux");
    let window = Window::new(Strings::for_languages(["en"]));
    window.link_with(None);
    window.set_default_size(1920, 1080);
    window.present();
    window.choose(path.to_owned(), Intent::Open);
    work_until(|| find::<adw::PasswordEntryRow>(&window).is_some());
    let field = find::<adw::PasswordEntryRow>(&window).expect("the field");
    field.set_text(PASSPHRASE);
    field.emit_by_name::<()>("entry-activated", &[]);
    work_until(|| find::<gtk4::GridView>(&window).is_some());
    let grid = find::<gtk4::GridView>(&window).expect("the grid");
    work_for(Duration::from_secs(3));
    println!("{what}: {} MB with the grid shown", memory("VmRSS"));

    grid.emit_by_name::<()>("activate", &[&0u32]);
    let pages = find::<adw::NavigationView>(&window).expect("the pages");
    let page = pages.visible_page().expect("the page of one photo");
    let picture = find::<gtk4::Picture>(&page).expect("the picture");
    let drawn = || picture.paintable().filter(|p| p.intrinsic_width() > 1000);
    work_until(|| drawn().is_some());
    let controllers = page.observe_controllers();
    let mut keys = controllers
        .into_iter()
        .flatten()
        .filter_map(|c| c.downcast::<gtk4::EventControllerKey>().ok());
    let keys = keys.next().expect("the keys");
    let right: u32 = glib::translate::IntoGlib::into_glib(gdk::Key::Right);

    let mut times = Vec::new();
    for _ in 1..PHOTOS {
        work_for(pause);
        let before = drawn();
        let started = Instant::now();
        let held = gdk::ModifierType::empty();
        keys.emit_by_name::<bool>("key-pressed", &[&right, &0u32, &held]);
        work_until(|| drawn().is_some_and(|now| Some(now) != before));
        times.push(started.elapsed());
    }
    times.sort();
    let at = |share: usize| times[(times.len() - 1) * share / 100].as_secs_f64() * 1000.0;
    println!(
        "{what}, {} ms at each: p50 {:.1} ms, p95 {:.1} ms, most {:.1} ms; {} MB now, {} MB at most",
        pause.as_millis(),
        at(50),
        at(95),
        at(100),
        memory("VmRSS"),
        memory("VmHWM"),
    );
    window.close();
    work_for(Duration::from_millis(500));
}

#[gtk4::test]
#[ignore = "a measurement, run by hand"]
fn measures_the_next_photo_and_the_memory() {
    let before = memory("VmRSS");
    let photos: Vec<Photo> = (0..300_000)
        .map(|at| Photo {
            id: Uuid::from_u128(at),
            day: None,
            is_video: false,
            grade: Grade::default(),
            stack: None,
        })
        .collect();
    let ids: Vec<Uuid> = photos.iter().map(|photo| photo.id).collect();
    let album = (Uuid::nil(), String::new(), ids.clone());
    let mut browser = Browser::new(Shelves::new(photos, &ids, [album]));
    assert!(browser.step(Go::Next));
    drop(ids);
    println!(
        "300,000 photos in the lists: {} MB",
        memory("VmRSS") - before
    );
    drop(browser);

    adw::init().expect("libadwaita starts");
    let scratch = TempDir::new().expect("a folder");
    for at in 0..PHOTOS {
        let seed = u32::try_from(at).expect("a few");
        write_photo(&scratch.path().join(format!("{at}.jpg")), seed);
    }
    let libraries = [
        ("previews", make(scratch.path(), true)),
        ("originals", make(scratch.path(), false)),
    ];
    for (what, path) in &libraries {
        for pause in [1000, 250, 0] {
            step_through(path, Duration::from_millis(pause), what);
        }
    }
}
