//! HEIC photos through the real program: it starts itself again to read one
//! ([#2113](https://github.com/Capsulsaurus/Capsule/issues/2113)).
//!
//! Whether pictures come out depends on the decoders of the machine. The tests that run everywhere
//! hold for any, and the one that needs an FFmpeg with HEVC is run by hand with
//! `cargo nextest run -p capsule-cli --test heic --run-ignored all`.
#![cfg(target_os = "linux")]
#![expect(
    clippy::unwrap_used,
    reason = "a failed step names itself by its line, and the test ends there"
)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::media::{RawshiftDecoder, decode_guarded};
use capsule_library::lifecycle::Workspace;
use serde_json::Value;
use tempfile::TempDir;

const PASSPHRASE: &str = "heic-passphrase";

fn fixture(name: &str) -> PathBuf {
    let folder = "../capsule-core/src/media/decode/heic/fixtures";
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(folder)
        .join(name)
}

fn capsule(home: &Path, switch: &str, args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_capsule"))
        .args(args)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "warn")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("CAPSULE_HEIC", switch)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // One that reads no passphrase may be gone.
    drop(writeln!(child.stdin.take().unwrap(), "{PASSPHRASE}"));
    child.wait_with_output().unwrap()
}

fn document(output: &Output) -> Value {
    let said = String::from_utf8_lossy(&output.stderr);
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{error}: {said}"))
}

/// A home with a library and a folder of the two photos.
fn home_with_library() -> TempDir {
    let home = tempfile::tempdir().unwrap();
    let library = home.path().join("library");
    std::fs::create_dir(&library).unwrap();
    let fast = Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let mut ws = Workspace::create_with_params(&library, PASSPHRASE.as_bytes(), fast).unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Imports").unwrap();
    drop(ws);
    let photos = home.path().join("photos");
    std::fs::create_dir(&photos).unwrap();
    for name in ["large.heic", "large-ten-bit.heic"] {
        std::fs::copy(fixture(name), photos.join(name)).unwrap();
    }
    home
}

fn with_library(home: &Path, switch: &str, args: &[&str]) -> Output {
    let library = home.join("library");
    let library = [
        "--library",
        library.to_str().unwrap(),
        "--passphrase-stdin",
        "--json",
    ];
    capsule(home, switch, &[args, &library].concat())
}

#[test]
fn the_program_looks_for_a_decoder_in_a_process_of_its_own() {
    let home = tempfile::tempdir().unwrap();
    let found = capsule(home.path(), "", &["decoders", "--json"]);
    assert!(found.status.success());
    let heic = &document(&found)["heic"];
    let has_one = heic["hardware"] == true || heic["ffmpeg"].is_string();
    assert_eq!(heic["readable"], has_one, "{heic}");
    assert_ne!(
        heic["ffmpeg"].is_string(),
        heic["ffmpeg_missing"].is_string()
    );
    let missing = heic["ffmpeg_missing"].as_str().unwrap_or("libavcodec");
    assert!(
        missing.contains("libavcodec") || missing.contains("HEVC"),
        "{heic}"
    );

    let off = capsule(home.path(), "off", &["decoders", "--json"]);
    assert_eq!(document(&off)["heic"], Value::Null);
}

/// What is asked first of a phone's photos: the originals are there, and it is said once that they
/// have no pictures, and why.
#[test]
fn without_a_decoder_the_originals_are_imported() {
    let home = home_with_library();
    let photos = home.path().join("photos");
    let imported = with_library(home.path(), "off", &["import", photos.to_str().unwrap()]);
    let report = document(&imported);
    assert_eq!(report["imported"], 2, "{report}");
    assert_eq!(report["derivatives_deferred"], 2);
    assert!(imported.status.success());
}

/// Only a command that left a photo without a picture says so, and only where nothing reads one.
#[test]
fn what_is_missing_is_said_after_an_import_and_not_after_a_look() {
    let home = home_with_library();
    let found = document(&capsule(home.path(), "", &["decoders", "--json"]));
    let has_none = found["heic"]["readable"] == false;
    let photos = home.path().join("photos");
    let photos = photos.to_str().unwrap();
    let says_so = |args: &[&str]| {
        let done = with_library(home.path(), "", args);
        document(&done);
        String::from_utf8_lossy(&done.stderr).contains("HEIC photos got no pictures")
    };
    assert!(!says_so(&["import", photos, "--dry-run"]));
    assert_eq!(says_so(&["import", photos]), has_none);
    assert!(!says_so(&["library", "check"]));
    assert_eq!(says_so(&["library", "previews"]), has_none);
}

#[test]
#[ignore = "needs an FFmpeg 7, 8 or 9 with HEVC on this machine"]
fn a_phones_photo_gets_its_pictures() {
    let home = home_with_library();
    let photo = fixture("large-ten-bit.heic");
    let tried = capsule(
        home.path(),
        "",
        &["decoders", photo.to_str().unwrap(), "--json"],
    );
    let tried = document(&tried);
    assert_eq!(
        tried["file"]["dimensions"],
        serde_json::json!([3024, 4032]),
        "{tried}"
    );

    // Imported by a program without a decoder, and then given the pictures by one that has it.
    let photos = home.path().join("photos");
    with_library(home.path(), "off", &["import", photos.to_str().unwrap()]);
    let made = with_library(home.path(), "", &["library", "previews"]);
    let made = document(&made);
    assert_eq!(
        (&made["thumbnails"], &made["previews"]),
        (&2.into(), &2.into()),
        "{made}"
    );

    assert_pictures(home.path());

    // And imported by one that has it from the start.
    let home = home_with_library();
    let photos = home.path().join("photos");
    let args = ["import", photos.to_str().unwrap()];
    let imported = document(&with_library(home.path(), "", &args));
    assert_eq!(
        (&imported["imported"], &imported["derivatives_deferred"]),
        (&2.into(), &0.into()),
        "{imported}"
    );
    assert_pictures(home.path());
}

/// The photo of 12 megapixels made into one of 200, which is as many as phones write: its 48 tiles
/// stand in the grid sixteen times over.
fn photo_of_200_megapixels() -> Vec<u8> {
    const TIMES: usize = 16;
    let (width, height) = (16_320_u32, 12_240_u32);
    let mut photo = std::fs::read(fixture("large.heic")).unwrap();
    let find = |photo: &[u8], what: &[u8]| {
        let mut at = photo.windows(what.len());
        at.position(|it| it == what).unwrap()
    };
    let grow = |photo: &mut [u8], name: &[u8], by: usize| {
        let at = find(photo, name) - 4;
        let size: [u8; 4] = photo[at..at + 4].try_into().unwrap();
        let size = u32::from_be_bytes(size) + u32::try_from(by).unwrap();
        photo[at..at + 4].copy_from_slice(&size.to_be_bytes());
    };

    // The size the file states of the whole.
    let stated = find(
        &photo,
        &[4032_u32.to_be_bytes(), 3024_u32.to_be_bytes()].concat(),
    );
    photo[stated..stated + 8]
        .copy_from_slice(&[width.to_be_bytes(), height.to_be_bytes()].concat());

    // The grid: 24 rows and 32 columns, for 6 and 8.
    let old = [
        &[0, 0, 5, 7][..],
        &4032_u16.to_be_bytes(),
        &3024_u16.to_be_bytes(),
    ]
    .concat();
    let grid = find(&photo, &old);
    let sides = [width, height].map(|side| u16::try_from(side).unwrap().to_be_bytes());
    photo[grid..grid + 8].copy_from_slice(&[&[0, 0, 23, 31][..], &sides.concat()].concat());

    // The tiles in it, each of them named by a number of two bytes.
    let names = find(&photo, b"dimg") + 8;
    let tiles = photo[names..names + 48 * 2].to_vec();
    let more = tiles.repeat(TIMES - 1);
    let count = u16::try_from(48 * TIMES).unwrap();
    photo[names - 2..names].copy_from_slice(&count.to_be_bytes());
    for around in [&b"dimg"[..], b"iref", b"meta"] {
        grow(&mut photo, around, more.len());
    }

    // What comes after them has moved: where the bytes of each item are.
    let places = find(&photo, b"iloc") + 10;
    let items = u16::from_be_bytes([photo[places], photo[places + 1]]);
    for item in 0..usize::from(items) {
        let at = places + 2 + item * 14 + 6;
        let offset: [u8; 4] = photo[at..at + 4].try_into().unwrap();
        let offset = u32::from_be_bytes(offset) + u32::try_from(more.len()).unwrap();
        photo[at..at + 4].copy_from_slice(&offset.to_be_bytes());
    }
    let end = names + tiles.len();
    photo.splice(end..end, more);
    photo
}

/// With `CAPSULE_LARGE_PHOTOS` naming a folder, the photo is left there.
#[test]
#[ignore = "needs an FFmpeg 7, 8 or 9 with HEVC on this machine, and 4 GB of memory"]
fn a_photo_of_200_megapixels_gets_its_pictures() {
    let home = home_with_library();
    let photo = photo_of_200_megapixels();
    if let Some(folder) = std::env::var_os("CAPSULE_LARGE_PHOTOS") {
        std::fs::write(Path::new(&folder).join("photo.heic"), &photo).unwrap();
    }
    let photos = home.path().join("large");
    std::fs::create_dir(&photos).unwrap();
    std::fs::write(photos.join("photo.heic"), &photo).unwrap();
    let args = ["import", photos.to_str().unwrap()];
    let imported = document(&with_library(home.path(), "", &args));
    assert_eq!(imported["imported"], 1, "{imported}");
    assert_eq!(
        imported["outcomes"][0]["derivatives"], "generated",
        "{imported}"
    );

    let mut pictures = Vec::new();
    files_under(&home.path().join("library/derivatives"), &mut pictures);
    pictures.retain(|path| path.extension().is_some_and(|ext| ext == "jpg"));
    let mut edges: Vec<u32> = pictures
        .iter()
        .map(|path| {
            let picture = std::fs::read(path).unwrap();
            let picture = decode_guarded(&RawshiftDecoder, &picture, "jpg").unwrap();
            picture.width().max(picture.height())
        })
        .collect();
    edges.sort_unstable();
    assert_eq!(edges, [256, 3072]);
}

/// The thumbnail and the preview of both photos are there, upright and in their colours.
fn assert_pictures(home: &Path) {
    let mut pictures = Vec::new();
    files_under(&home.join("library/derivatives"), &mut pictures);
    pictures.retain(|path| path.extension().is_some_and(|ext| ext == "jpg"));
    assert_eq!(pictures.len(), 4, "{pictures:?}");
    for path in pictures {
        let picture = decode_guarded(&RawshiftDecoder, &std::fs::read(&path).unwrap(), "jpg");
        let picture = picture.unwrap();
        let (width, height) = (picture.width() as usize, picture.height() as usize);
        assert!(
            [(192, 256), (2304, 3072)].contains(&(width, height)),
            "{width} x {height}"
        );
        let at = |x: usize, y: usize| {
            let start = (y * height / 4 * width + x * width / 4) * 4;
            <[u8; 3]>::try_from(&picture.image.rgba[start..start + 3]).unwrap()
        };
        // Red above, blue below on the left, green below on the right. In sRGB each is stronger than
        // the 200 and 40 it has in Display P3.
        let strongest = |[r, g, b]: [u8; 3]| [(r, 'r'), (g, 'g'), (b, 'b')].into_iter().max();
        let seen = [at(2, 1), at(1, 3), at(3, 3)];
        assert_eq!(
            seen.map(|c| strongest(c).unwrap().1),
            ['r', 'b', 'g'],
            "{seen:?}"
        );
        assert!(seen[0][0] > 210, "not converted from Display P3: {seen:?}");
    }
}

fn files_under(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_under(&path, found);
        } else {
            found.push(path);
        }
    }
}
