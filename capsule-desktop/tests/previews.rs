//! The app makes the previews that a library lacks, on a window that is no screen
//! (`mise run test-desktop`).
//!
//! The process that reads a HEIC is a shell script here, which takes its time. It is set for the
//! whole test process, and `nextest` gives each test one of its own.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use base64::Engine as _;
use capsule_app::open::sync_store_path;
use capsule_core::crypto::provenance::DerivativeRole;
use capsule_desktop::library::{self, Step};
use capsule_desktop::pictures::NoDecoder;
use capsule_library::decoder::{Helper, start_with};
use gtk4::gdk::Key;
use gtk4::prelude::*;
use tempfile::TempDir;

use self::common::{App, PASSPHRASE, change, filled, make_library};

#[allow(dead_code, reason = "the other tests of the window use the rest")]
mod common;

const PHONE: &[u8] = include_bytes!("../../capsule-core/src/media/decode/heic/fixtures/phone.heic");

/// Answers with CBOR: what was found, and a picture of 800 by 600. It takes its time once there is a
/// file `slow`.
const READS: &str = r#"
if [ "$1" = look ]; then
    printf '\241eFound\244hhardware\364fffmpeg\241bOka9glibrary\366eunfit\366'
    exit
fi
cat > /dev/null
if [ -e "$0/slow" ]; then sleep 0.5; fi
printf '\241fPixels\242ewidth\031\003\040fheight\031\002\130'
head -c 1920000 /dev/zero
"#;

/// Finds an FFmpeg that leaves HEVC out.
const READS_NOTHING: &str = r"
printf '\241eFound\244hhardware\364fffmpeg\241cErrdnoneglibraryf/a/libeunfit\366'
";

/// Read with `script`, which gets `scratch` as its name.
fn read_with(script: &str, scratch: &Path) {
    let arguments = ["-c".into(), script.into(), scratch.into()];
    let limit = Duration::from_secs(60);
    start_with(Helper::new("sh".into(), arguments.into(), limit));
}

/// A library of so many photos of a phone without a stored picture.
fn without_previews(scratch: &Path, count: usize) -> PathBuf {
    let path = scratch.join("Library");
    let files: Vec<_> = (0..count)
        .map(|at| {
            let file = scratch.join(format!("{at}.heic"));
            // Two files of one content are one photo.
            let photo = [PHONE, &[0, 0, 0, 9], b"free", &[at as u8]].concat();
            std::fs::write(&file, photo).expect("a file");
            file
        })
        .collect();
    change(&make_library(&path), move |ws| {
        let album = ws.default_album_id();
        for file in &files {
            ws.import_asset(album, file).expect("an import");
        }
    });
    // Nothing in the library tells it from one whose Capsule had no decoder.
    drop(std::fs::remove_dir_all(path.join("derivatives")));
    take_records(&path.join("media"));
    std::fs::write(scratch.join("slow"), "").expect("a file");
    assert_eq!(stored(&path), 0);
    path
}

fn take_records(folder: &Path) {
    for entry in std::fs::read_dir(folder).expect("a folder") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            take_records(&path);
        } else if path.to_string_lossy().ends_with(".derivatives.cbor") {
            std::fs::remove_file(path).expect("it goes");
        }
    }
}

/// How many thumbnails are on the disk, while the library is open.
fn thumbnails_in(folder: &Path) -> usize {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .map(|entry| entry.path())
        .map(|path| {
            if path.is_dir() {
                return thumbnails_in(&path);
            }
            usize::from(path.to_string_lossy().contains(".thumbnail."))
        })
        .sum()
}

/// How many photos have a thumbnail.
fn stored(path: &Path) -> usize {
    let opened = library::enter(path, Step::Unlock, PASSPHRASE).expect("nobody holds it");
    change(&opened, |ws| {
        let ids = ws.asset_ids().into_iter();
        let of = |id: &_| ws.stored_derivative(id, DerivativeRole::Thumbnail);
        ids.filter(|id| of(id).expect("a record").is_some()).count()
    })
}

impl App {
    fn pictures_say(&self, key: &str) -> String {
        self.strings.get(&format!("app.pictures.{key}"))
    }

    /// Wait until so many of the photos are said to be done.
    fn wait_for_done(&self, at_least: u32) {
        let making = self.pictures_say("making");
        self.wait_until("how far it is", || {
            self.texts().iter().any(|text| {
                let numbers = text.strip_prefix(&making);
                let numbers = numbers.map(|text| text.trim_start_matches(" · "));
                let done = numbers.and_then(|text| text.split(' ').next()?.parse().ok());
                done.is_some_and(|done: u32| done >= at_least)
            })
        });
    }

    /// Wait until the closed window has let the library at `path` go. A window that is still making
    /// previews hides first, and lets go once the photo in hand is done.
    fn wait_for_release(&self, path: &Path) {
        self.wait_until("the library is free", || {
            library::enter(path, Step::Unlock, PASSPHRASE).is_ok()
        });
    }
}

/// Nobody has to ask for them, and nobody waits for them either.
#[gtk4::test]
fn missing_previews_are_made_while_photos_are_culled_and_can_be_stopped() {
    let scratch = TempDir::new().unwrap();
    read_with(READS, scratch.path());
    let path = without_previews(scratch.path(), 40);

    let app = App::open(&path);
    app.wait_for_done(1);
    app.key(Key::p);
    app.wait_for(&app.strings.get("app.culling.saved"));
    let stop = app.pictures_say("stop");
    app.press(&stop);
    let make = app.pictures_say("make");
    app.wait_until("the end of it", || {
        !app.texts().contains(&stop)
            && app.texts().contains(&make)
            && app.button(&make).is_sensitive()
    });
    assert!(thumbnails_in(&path.join("derivatives")) < 40);
    app.press(&make);
    app.wait_until("all of them", || {
        thumbnails_in(&path.join("derivatives")) == 40
    });
    app.wait_until("nothing to go on with", || {
        !app.texts().contains(&stop) && !app.texts().contains(&make)
    });
    app.window.close();
    app.wait_for_release(&path);
    assert_eq!(stored(&path), 40);
}

/// Set in the process of its own that the test below runs in: where its files are.
const OWN_DATA: &str = "CAPSULE_TEST_DATA";

/// Others have the first manifests of a photo that was sent, and refuse a second chain. Only the
/// CLI's database knows here that one was: it was synced, and its record of pictures is lost.
#[gtk4::test]
fn nothing_is_made_for_a_photo_that_was_sent_and_lost_its_record() {
    let Some(scratch) = std::env::var_os(OWN_DATA).map(PathBuf::from) else {
        let scratch = TempDir::new().unwrap();
        let name = "nothing_is_made_for_a_photo_that_was_sent_and_lost_its_record";
        let run = Command::new(std::env::current_exe().expect("this program"))
            .args(["--exact", name, "--nocapture"])
            .env(OWN_DATA, scratch.path())
            .env("XDG_DATA_HOME", scratch.path().join("data"))
            .status()
            .expect("it runs");
        assert!(run.success(), "{run}");
        return;
    };
    read_with(READS, &scratch);
    let path = without_previews(&scratch, 3);
    let opened = library::enter(&path, Step::Unlock, PASSPHRASE).expect("nobody holds it");
    let sent = change(&opened, |ws| ws.asset_ids()[0]);
    drop(opened);
    let database = sync_store_path().expect("a place");
    assert!(database.starts_with(&scratch));
    std::fs::create_dir_all(database.parent().expect("a folder")).expect("it is made");
    let database = rusqlite::Connection::open(database).expect("a database");
    let id = base64::engine::general_purpose::STANDARD.encode(sent.as_bytes());
    let listed = "CREATE TABLE synced_assets (asset_id TEXT)";
    database.execute(listed, []).expect("a table");
    let row = "INSERT INTO synced_assets VALUES (?1)";
    database.execute(row, [id]).expect("a row");

    let app = App::open(&path);
    app.wait_until("the others", || {
        thumbnails_in(&path.join("derivatives")) == 2
    });
    let stop = app.pictures_say("stop");
    app.wait_until("the end of it", || !app.texts().contains(&stop));
    app.window.close();
    app.wait_for_release(&path);
    let opened = library::enter(&path, Step::Unlock, PASSPHRASE).expect("nobody holds it");
    let has = change(&opened, move |ws| {
        ws.stored_derivative(&sent, DerivativeRole::Thumbnail)
    });
    assert!(has.expect("a record").is_none());
}

/// The window is gone at once, and the library is free once the photo in hand is done.
#[gtk4::test]
fn a_window_that_is_closed_meanwhile_lets_the_library_go() {
    let scratch = TempDir::new().unwrap();
    read_with(READS, scratch.path());
    let path = without_previews(scratch.path(), 40);
    let app = App::open(&path);
    app.wait_for_done(1);
    app.window.close();
    assert!(!app.window.is_visible());
    app.wait_for_release(&path);
    let thumbnails = stored(&path);
    assert!((1..40).contains(&thumbnails), "{thumbnails}");
}

/// What is missing is said, on the page of a photo and beside all of them, with the way out.
#[gtk4::test]
fn a_computer_without_a_decoder_is_told_what_it_lacks() {
    let scratch = TempDir::new().unwrap();
    read_with(READS_NOTHING, scratch.path());
    let path = without_previews(scratch.path(), 2);
    let app = App::open(&path);
    let told = NoDecoder::WithoutHevc("/a/lib".into());
    let told = app.strings.no_decoder(&told);
    let how = app.pictures_say("how");
    app.wait_for(&told);
    app.button(&how);
    app.grid().emit_by_name::<()>("activate", &[&0u32]);
    app.wait_until("the page of the photo", || {
        app.shown::<gtk4::GridView>().is_empty()
    });
    app.wait_for(&told);
    app.button(&how);
    app.window.close();
}

/// A damaged photo has no use for a decoder.
#[gtk4::test]
fn a_photo_that_is_damaged_is_counted_and_offers_nothing() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.jpg"], common::write_photo);
    let app = App::open(&path);
    app.wait_for(&app.strings.pictures_left_out(1));
    assert!(!app.texts().contains(&app.pictures_say("how")));
    app.window.close();
}
