use std::cell::{Cell, RefCell};
use std::fs;

use tempfile::TempDir;

use super::*;
use crate::lifecycle::derivative_fixtures::jpeg;

const JPEG: &[u8] = b"\xFF\xD8\xFF\xE0\0\x10JFIF\0";
const TIFF: &[u8] = b"II\x2A\0\x08\0\0\0";
const MP4: &[u8] = b"\0\0\0\x18ftypisom\0\0\0\0";
const HEIC: &[u8] = b"\0\0\0\x18ftypheic\0\0\0\0heicmif1";

fn seen(head: &[u8], ext: &str) -> (Support, Option<&'static str>, bool) {
    let it = recognise(head, ext);
    (it.support, it.format, it.name_differs)
}

#[test]
fn a_file_is_what_it_starts_like_and_a_wrong_name_is_told() {
    use Support::{MakesPreviews, NoDecoder};
    let raw = Some("image/x-sony-arw");
    for (head, ext, is) in [
        (JPEG, "jpg", (MakesPreviews, Some("image/jpeg"), false)),
        (JPEG, "png", (MakesPreviews, Some("image/jpeg"), true)),
        (JPEG, "mp4", (MakesPreviews, Some("image/jpeg"), true)),
        // No extension, which says nothing.
        (JPEG, "bin", (MakesPreviews, Some("image/jpeg"), false)),
        (TIFF, "arw", (MakesPreviews, raw, false)),
        // A RAW that Capsule does not know is read as the TIFF it starts like.
        (TIFF, "pef", (MakesPreviews, Some("image/tiff"), true)),
        (
            b"FUJIFILMCCD-RAW 0201",
            "raf",
            (MakesPreviews, Some("image/x-fuji-raf"), false),
        ),
        // Nothing decodes a HEIC in a program that did not start the helper.
        (HEIC, "heic", (NoDecoder, Some("image/heic"), false)),
        (HEIC, "jpg", (NoDecoder, Some("image/heic"), true)),
        (MP4, "mp4", (NoDecoder, Some("video/mp4"), false)),
        (MP4, "mov", (NoDecoder, Some("video/quicktime"), false)),
        (MP4, "avi", (NoDecoder, Some("video/mp4"), true)),
        (
            b"\x1A\x45\xDF\xA3\x01\0\0\0\0\0\0\x23",
            "webm",
            (NoDecoder, Some("video/webm"), false),
        ),
    ] {
        assert_eq!(seen(head, ext), is, "{ext}");
    }
}

#[test]
fn a_name_alone_is_no_recognition() {
    use Support::{NameOnly, Unrecognised};
    for (head, ext, is) in [
        (
            &b"garbage"[..],
            "jpg",
            (NameOnly, Some("image/jpeg"), false),
        ),
        (
            b"garbage",
            "raf",
            (NameOnly, Some("image/x-fuji-raf"), false),
        ),
        (b"garbage", "mp4", (NameOnly, Some("video/mp4"), false)),
        (MP4, "jpg", (NameOnly, Some("video/mp4"), true)),
        // A brand of HEIF that is not known.
        (
            b"\0\0\0\x18ftypheim\0\0\0\0",
            "heic",
            (NameOnly, Some("image/heic"), false),
        ),
        (b"IIRO\x08\0\0\0", "orf", (Unrecognised, None, false)),
        (b"%PDF-1.4", "pdf", (Unrecognised, None, false)),
        (MP4, "3gp", (Unrecognised, Some("video/mp4"), true)),
        // Text, and a small box of the same name.
        (b"The free software", "md", (Unrecognised, None, false)),
        (
            b"\0\0\0\x08free\0\0\0\0",
            "bin",
            (Unrecognised, Some("video/mp4"), false),
        ),
        // Sound that says it is an MP4.
        (
            b"\0\0\0\x18ftypmp42\0\0\0\0",
            "m4a",
            (Unrecognised, None, false),
        ),
        (
            b"\0\0\0\x18ftypM4A \0\0\0\0",
            "m4a",
            (Unrecognised, None, false),
        ),
        (b"", "jpg", (NameOnly, Some("image/jpeg"), false)),
    ] {
        assert_eq!(seen(head, ext), is, "{ext}");
    }
}

fn source() -> (TempDir, Vec<u8>) {
    let (src, jpeg) = (TempDir::new().unwrap(), jpeg(64, 32, None));
    fs::create_dir(src.path().join("deep")).unwrap();
    for (name, bytes) in [
        ("cut.jpg", &jpeg[..jpeg.len() * 3 / 4]),
        ("deep/whole.jpg", &jpeg[..]),
        ("empty.jpg", b""),
        ("notes.txt", b"text"),
        ("raw.orf", b"IIRO\x08\0\0\0"),
        ("whole.png", &jpeg[..]),
        ("whole.png.xmp", b"<x/>"),
    ] {
        fs::write(src.path().join(name), bytes).unwrap();
    }
    (src, jpeg)
}

fn run(src: &TempDir, exclude: &[&str], decode: bool) -> Vec<(String, Found)> {
    let exclusions = Exclusions::new(exclude).unwrap();
    let progress = Progress::default();
    let inspection = inspect(&[src.path().into()], &exclusions, decode, &progress).unwrap();
    let files = inspection.files.into_iter().map(|file| {
        let name = file.path.strip_prefix(src.path()).unwrap();
        (name.display().to_string(), file.found)
    });
    files.collect()
}

#[test]
fn each_file_is_told_once_and_nothing_is_decoded_unasked() {
    let (src, _) = source();
    let words: Vec<(String, &str)> = run(&src, &["deep"], false)
        .into_iter()
        .map(|(name, found)| {
            let word = match found {
                Found::File { tried: Some(_), .. } => "tried",
                Found::File { recognised, .. } => match recognised.support {
                    Support::MakesPreviews => "previews",
                    Support::Unrecognised => "unrecognised",
                    other => panic!("{other:?}"),
                },
                Found::Sidecar => "sidecar",
                Found::Empty | Found::Zeros(_) => "empty",
                Found::Unreadable(error) => panic!("{error}"),
            };
            (name, word)
        })
        .collect();
    let expected = [
        ("cut.jpg", "previews"),
        ("empty.jpg", "empty"),
        ("notes.txt", "unrecognised"),
        ("raw.orf", "unrecognised"),
        ("whole.png", "previews"),
        ("whole.png.xmp", "sidecar"),
    ];
    assert_eq!(words, expected.map(|(name, word)| (name.to_owned(), word)));
}

#[test]
fn decoding_finds_what_the_start_does_not_show_and_writes_nothing() {
    let (src, jpeg) = source();
    let tried: Vec<(String, Tried)> = run(&src, &[], true)
        .into_iter()
        .filter_map(|(name, found)| match found {
            Found::File { tried, .. } => Some((name, tried?)),
            _ => None,
        })
        .collect();
    let of = |wanted: &str| {
        let found = tried.iter().find(|(name, _)| name == wanted);
        found.map(|(_, tried)| tried.clone())
    };
    let whole = Tried {
        decoded: Decoded::Picture(64, 32),
        judgement: Judgement::Sound,
    };
    assert_eq!(of("whole.png"), Some(whole.clone()));
    assert_eq!(of("deep/whole.jpg"), Some(whole));
    let cut = of("cut.jpg").unwrap();
    assert!(matches!(cut.decoded, Decoded::Failed(_)), "{cut:?}");
    assert!(matches!(cut.judgement, Judgement::Damaged(_)), "{cut:?}");
    assert_eq!(of("raw.orf").unwrap().decoded, Decoded::NotTried);
    assert_eq!(of("notes.txt"), None);
    assert_eq!(fs::read(src.path().join("whole.png")).unwrap(), jpeg);
    assert_eq!(fs::read_dir(src.path()).unwrap().count(), 7);
}

#[test]
fn a_source_that_is_not_there_is_a_file_that_cannot_be_read() {
    let src = TempDir::new().unwrap();
    let missing = src.path().join("missing.jpg");
    let progress = Progress::default();
    let found = inspect(&[missing], &Exclusions::default(), true, &progress).unwrap();
    assert!(matches!(
        found.files[..],
        [Inspected {
            found: Found::Unreadable(_),
            ..
        }]
    ));
}

/// Both are what an import says of them.
#[test]
fn a_failed_copy_and_a_picture_named_like_a_sidecar_are_not_hidden() {
    let (src, jpeg) = (TempDir::new().unwrap(), jpeg(64, 32, None));
    let zeros = vec![0; 70_000];
    for (name, bytes) in [
        ("a.jpg", &jpeg[..]),
        ("a.txt", &jpeg[..]),
        ("zeros.jpg", &zeros[..500]),
        ("zeros.mp4", &zeros[..]),
    ] {
        fs::write(src.path().join(name), bytes).unwrap();
    }
    let found = run(&src, &[], true);
    for at in 0..2 {
        let Found::File {
            tried: Some(tried), ..
        } = &found[at].1
        else {
            panic!("{found:?}")
        };
        assert_eq!(tried.decoded, Decoded::Picture(64, 32), "{at}");
    }
    assert_eq!(found[2].1, Found::Zeros(500));
    assert_eq!(found[3].1, Found::Zeros(70_000));
}

/// A picture is not read into memory, and not decoded, before its share of the allowance is given.
#[test]
fn a_picture_waits_for_memory_before_it_is_read_and_before_it_is_decoded() {
    struct Asked(Cell<usize>, RefCell<Vec<u64>>);
    impl Allowance for Asked {
        fn take(&self, bytes: u64) -> bool {
            self.1.borrow_mut().push(bytes);
            self.1.borrow().len() <= self.0.get()
        }
        fn give_back(&self, _: u64) {}
        fn take_staging(&self, _: u64) -> bool {
            true
        }
        fn is_over(&self) -> bool {
            false
        }
    }
    let (src, jpeg) = (TempDir::new().unwrap(), jpeg(64, 32, None));
    let path = src.path().join("a.jpg");
    fs::write(&path, &jpeg).unwrap();
    let size = jpeg.len() as u64;
    for allowed in 0..=2 {
        let asked = Asked(Cell::new(allowed), RefCell::default());
        let read = try_one(&path, size, &asked, &Progress::default());
        assert_eq!(read.is_some(), allowed == 2);
        let expected = [size, 64 * 32 * 16];
        assert_eq!(*asked.1.borrow(), expected[..(allowed + 1).min(2)]);
    }
}

/// A picture that is too large is no picture in a format that nothing here reads.
#[test]
fn a_picture_too_large_to_decode_is_told_with_the_reason() {
    let tiff = Some(StillFormat::Tiff);
    assert_eq!(undecoded(tiff, MAX_HELD_STILL_BYTES), None);
    assert_eq!(
        undecoded(tiff, MAX_HELD_STILL_BYTES + 1),
        Some(Decoded::Failed(
            "the file is too large to decode".to_owned()
        ))
    );
    assert_eq!(undecoded(None, 1), Some(Decoded::NotTried));
}
