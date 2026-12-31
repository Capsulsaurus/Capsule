use std::cell::{Cell, RefCell};
use std::fs;

use tempfile::TempDir;

use super::*;
use crate::lifecycle::derivative_fixtures::{jpeg, png};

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
    let Decoded::Failed(why) = &cut.decoded else {
        panic!("{cut:?}");
    };
    assert!(why.starts_with("the picture could not be read"), "{why}");
    assert!(matches!(cut.judgement, Judgement::Damaged(_)), "{cut:?}");
    assert_eq!(of("raw.orf").unwrap().decoded, Decoded::NotTried);
    assert_eq!(of("notes.txt"), None);
    assert_eq!(fs::read(src.path().join("whole.png")).unwrap(), jpeg);
    assert_eq!(fs::read_dir(src.path()).unwrap().count(), 7);
}

/// A lossy WebP of 64 by 48.
const WEBP: &str = "\
    5249464650010000574542505650382044010000500a009d012a400030003f99c2d05e39333fa4ad5ccb6bf0\
    33096c00ce2ffbbff7c7726cf7b69cddc7d40615d79f06f8000d6656083a3b25be228a97e0a42d15be926cce\
    fdcc84cebc4c2cc190d066daeb8bebbb2d90431ce9d40000fed8dbfdb5baf070724c6a59da3ff5054b7a6ef5\
    bdd2d01d7a67ff3db54ec3db4770265f627125f12440174ad83e36fed36167134c4aa4896e45b3707f6979a6\
    19ce6d69a16388c0e9897ed9ed3f951f3e45d3f87d32e9a347d3c674e30dc4dd41e1bea0a03b1edc2ebd6c5a\
    eec729131601b2110d9f0d91dc9ef908cf7d09ab1c47ea857507fbd8dfe2e127f6fd06836d5439f7a4e9d195\
    30098d1e84e239cf1599e29f09099a6beaeeb6ff022b6d6113faa1c3bcb6ccfca6781a7a622ab8c240559feb\
    87b762c4e5da40f2070b1a2a0a43d6f15989e8660f177a113d23fe8badd047d0a0038000";

/// A GIF of two pictures of one pixel each, and where the second starts.
fn moving_gif() -> (Vec<u8>, usize) {
    let picture = b",\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0";
    let mut gif = b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xFF\xFF\xFF".to_vec();
    gif.extend(picture);
    let second = gif.len();
    gif.extend(picture);
    gif.push(b';');
    (gif, second)
}

/// A decoder may fill in what is missing, or stop after the first picture. Each of these files lost
/// data and decodes, so for its format that says nothing, and it is not called sound.
#[test]
fn a_file_that_decodes_is_sound_only_where_that_proves_it() {
    let still = png(64, 48);
    let data = still.windows(4).position(|it| it == b"IDAT").unwrap() - 4;
    // The checksum of this chunk is wrong, and it is no part of the picture that is decoded.
    let moves = b"\0\0\0\x08acTL\0\0\0\x02\0\0\0\0\0\0\0\0";
    let moving = [&still[..data], moves, &still[data..]].concat();
    let webp = hex::decode(WEBP).unwrap();
    let mut blank_webp = webp.clone();
    let half = webp.len() / 2;
    blank_webp[half..].fill(0);
    let (gif, second) = moving_gif();
    let mut blank_png = still.clone();
    let end = blank_png.len() - 20;
    blank_png[data + 30..end].fill(0);

    let src = TempDir::new().unwrap();
    for (name, bytes) in [
        ("whole.png", &still[..]),
        ("moving.png", &moving),
        ("blank.png", &blank_png),
        ("cut.png", &still[..still.len() - 20]),
        ("whole.webp", &webp),
        ("blank.webp", &blank_webp),
        ("whole.gif", &gif),
        ("cut.gif", &gif[..second]),
        ("cut-inside.gif", &gif[..second + 5]),
        ("blank.ppm", b"P5 8 8 255\n0123456789abcdef\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0"),
        // Its name is that of no photo.
        ("moving.dat", &moving),
    ] {
        fs::write(src.path().join(name), bytes).unwrap();
    }
    let told: Vec<(String, bool, Judgement)> = run(&src, &[], true)
        .into_iter()
        .map(|(name, found)| match found {
            Found::File {
                tried: Some(it), ..
            } => (
                name,
                matches!(it.decoded, Decoded::Picture(..)),
                it.judgement,
            ),
            other => panic!("{name}: {other:?}"),
        })
        .collect();
    let expected = [
        ("blank.png", false, Judgement::NotChecked),
        ("blank.ppm", true, Judgement::NotChecked),
        ("blank.webp", true, Judgement::NotChecked),
        ("cut-inside.gif", true, Judgement::NotChecked),
        ("cut.gif", true, Judgement::NotChecked),
        ("cut.png", false, Judgement::NotChecked),
        ("moving.dat", true, Judgement::NotChecked),
        ("moving.png", true, Judgement::NotChecked),
        ("whole.gif", true, Judgement::NotChecked),
        ("whole.png", true, Judgement::Sound),
        ("whole.webp", true, Judgement::NotChecked),
    ];
    assert_eq!(
        told,
        expected.map(|(name, is, it)| (name.to_owned(), is, it))
    );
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
