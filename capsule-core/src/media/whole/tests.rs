use std::io::Cursor;

use gamut_core::{Dimensions, EncodeImage as _, ImageRef, Rgb8};
use gamut_jpeg::JpegEncoder;

use super::*;
use crate::media::RawshiftDecoder;

fn judged(bytes: &[u8], ext: &str) -> Judgement {
    // In parts of several sizes, because what matters may lie across two of them.
    let of = |part: usize| {
        let mut passing = Passing::new(bytes.len() as u64);
        for part in bytes.chunks(part) {
            passing.see(part);
        }
        let passed = passing.end();
        assert_eq!(passed.hash, crate::crypto::hash::hash_bytes(bytes));
        let judged = passed.judge(ext, &mut Cursor::new(bytes)).unwrap();
        judged.settle(bytes, &RawshiftDecoder)
    };
    let whole = of(bytes.len().max(1));
    assert_eq!(of(7), whole);
    assert_eq!(of(4096), whole);
    whole
}

fn is_damaged(bytes: &[u8], ext: &str) -> bool {
    matches!(judged(bytes, ext), Judgement::Damaged(_))
}

fn cut_short(missing: u64) -> Judgement {
    let missing = Some(missing);
    Judgement::Damaged(Damage::CutShort { missing })
}

fn ends_at(end: usize) -> Judgement {
    let end = end as u64;
    Judgement::Noted(Note::BytesAfterEnd { end })
}

/// A picture with enough in it that its coded data takes some kilobytes.
fn jpeg() -> Vec<u8> {
    let samples: Vec<u8> = (0..160 * 120)
        .flat_map(|at: u32| {
            let grain = (at % 160 * 31 + at / 160 * 17 + at) % 251;
            [grain as u8, (at % 240) as u8, (255 - grain) as u8]
        })
        .collect();
    let picture = ImageRef::<Rgb8>::new(&samples, Dimensions::new(160, 120).unwrap()).unwrap();
    let mut bytes = Vec::new();
    let encoder = JpegEncoder::new().with_quality(90);
    encoder.encode_image(picture, &mut bytes).unwrap();
    bytes
}

/// `jpeg` with an application segment that holds `content`.
fn with_segment(jpeg: &[u8], content: &[u8]) -> Vec<u8> {
    let len = u16::try_from(content.len() + 2).unwrap().to_be_bytes();
    [&jpeg[..2], &[0xFF, 0xE1], &len, content, &jpeg[2..]].concat()
}

fn boxed(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
    let size = u32::try_from(content.len() + 8).unwrap().to_be_bytes();
    [&size, &kind[..], content].concat()
}

fn numbers(numbers: &[u32]) -> Vec<u8> {
    numbers.iter().flat_map(|n| n.to_be_bytes()).collect()
}

/// The `moov` box of a video whose chunks are at `chunks`, each of two frames of `frame` bytes. `flag`
/// is 1 when the frames are in the file itself.
fn moov_with(chunks: &[u32], frame: u32, flag: u32) -> Vec<u8> {
    moov_of(chunks, &[1, 2, 1], &vec![frame; chunks.len() * 2], flag)
}

/// One whose frames have the sizes `frames`, and lie in the chunks as `runs` says.
fn moov_of(chunks: &[u32], runs: &[u32], frames: &[u32], flag: u32) -> Vec<u8> {
    let count = chunks.len() as u32;
    let place = boxed(b"url ", &numbers(&[flag]));
    let places = [numbers(&[0, 1]), place].concat();
    let table = [
        boxed(
            b"stsc",
            &numbers(&[&[0, runs.len() as u32 / 3][..], runs].concat()),
        ),
        boxed(
            b"stsz",
            &numbers(&[&[0, 0, frames.len() as u32][..], frames].concat()),
        ),
        boxed(b"stco", &numbers(&[&[0, count][..], chunks].concat())),
    ]
    .concat();
    let info = [
        boxed(b"dinf", &boxed(b"dref", &places)),
        boxed(b"stbl", &table),
    ]
    .concat();
    let track = boxed(b"trak", &boxed(b"mdia", &boxed(b"minf", &info)));
    boxed(b"moov", &track)
}

/// Bytes that no two places of a file share.
fn frames(len: usize) -> Vec<u8> {
    (0..len as u32)
        .map(|at| (at.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect()
}

const FRAME: u32 = 3000;

fn ftyp(brand: &[u8; 4]) -> Vec<u8> {
    boxed(b"ftyp", &[&brand[..], &[0; 4], brand].concat())
}

/// A video as a camera writes it, with its index at the end.
fn video() -> Vec<u8> {
    let start = ftyp(b"isom");
    let at = start.len() as u32 + 8;
    let data = boxed(b"mdat", &frames(4 * FRAME as usize));
    [start, data, moov_with(&[at, at + 2 * FRAME], FRAME, 1)].concat()
}

/// A video with its index before the frames, whose `mdat` box starts with `header`.
fn video_index_first(header: &[u8]) -> Vec<u8> {
    let start = ftyp(b"isom");
    let index = moov_with(&[0, 0], FRAME, 1).len();
    let at = (start.len() + index + header.len()) as u32;
    let index = moov_with(&[at, at + 2 * FRAME], FRAME, 1);
    [start, index, header.to_vec(), frames(4 * FRAME as usize)].concat()
}

/// A HEIC as a phone writes it: the main picture is a grid, whose few bytes are in the index, of two
/// tiles in `mdat`.
fn heic() -> Vec<u8> {
    let short = |n: u16| n.to_be_bytes();
    let of = |at: u32| {
        let mut places = vec![1, 0, 0, 0, 0x44, 0x00];
        places.extend(short(3));
        for (item, method, offset, len) in [(1, 0, at, 5000), (2, 0, at + 5000, 6000), (3, 1, 0, 8)]
        {
            for number in [item, method, 0, 1] {
                places.extend(short(number));
            }
            places.extend(numbers(&[offset, len]));
        }
        let grid = [3, 2, 1, 2].into_iter().flat_map(short).collect::<Vec<_>>();
        let index = [
            vec![0; 4],
            boxed(b"pitm", &[0, 0, 0, 0, 0, 3]),
            boxed(b"iloc", &places),
            boxed(b"iref", &[vec![0; 4], boxed(b"dimg", &grid)].concat()),
            boxed(b"idat", &[0; 8]),
        ]
        .concat();
        [ftyp(b"heic"), boxed(b"meta", &index)].concat()
    };
    let at = of(0).len() as u32 + 8;
    [of(at), boxed(b"mdat", &frames(11_000))].concat()
}

type Field = (u16, u16, u32, u32);

/// A TIFF whose directories have these fields. The first is at 8, and each one after another.
fn tiff(directories: &[&[Field]], data: &[u8]) -> Vec<u8> {
    let mut bytes = b"II\x2A\0\x08\0\0\0".to_vec();
    for fields in directories {
        bytes.extend((fields.len() as u16).to_le_bytes());
        for (tag, kind, count, value) in *fields {
            bytes.extend(tag.to_le_bytes());
            bytes.extend(kind.to_le_bytes());
            bytes.extend(count.to_le_bytes());
            bytes.extend(value.to_le_bytes());
        }
        bytes.extend([0; 4]);
    }
    bytes.extend_from_slice(data);
    bytes
}

/// A DNG with a small picture first and its main one in a directory below, and maker notes that lead
/// nowhere.
fn dng_of(version: u16) -> Vec<u8> {
    const LONG: u16 = 4;
    let main = 8 + 2 + 6 * 12 + 4;
    let data = main + 2 + 3 * 12 + 4;
    let first: [Field; 6] = [
        (0x00FE, LONG, 1, 1),
        (0x0111, LONG, 1, data),
        (0x0117, LONG, 1, 500),
        (0x014A, LONG, 1, main),
        (0x927C, 7, 90_000, 4_000_000_000),
        (version, 1, 4, 0x0401),
    ];
    let second: [Field; 3] = [
        (0x00FE, LONG, 1, 0),
        (0x0111, LONG, 1, data + 500),
        (0x0117, LONG, 1, 40_000),
    ];
    tiff(&[&first, &second], &frames(40_500))
}

fn dng() -> Vec<u8> {
    dng_of(0xC612)
}

fn all() -> [(&'static str, Vec<u8>); 5] {
    [
        ("jpg", jpeg()),
        ("mp4", video()),
        (
            "mov",
            video_index_first(&numbers(&[4 * FRAME + 8, u32::from_be_bytes(*b"mdat")])),
        ),
        ("heic", heic()),
        ("dng", dng()),
    ]
}

#[test]
fn whole_files_are_sound_under_any_name() {
    for (ext, bytes) in all() {
        assert_eq!(judged(&bytes, ext), Judgement::Sound, "{ext}");
        assert_eq!(judged(&bytes, "jpg"), Judgement::Sound, "{ext} as a .jpg");
    }
}

#[test]
fn a_file_cut_short_is_damaged() {
    for (ext, bytes) in all() {
        for part in [3, 2] {
            let cut = &bytes[..bytes.len() * (part - 1) / part];
            assert!(is_damaged(cut, ext), "{ext}: {:?}", judged(cut, ext));
        }
        let most = &bytes[..bytes.len() - 5000];
        assert!(is_damaged(most, ext), "{ext}: {:?}", judged(most, ext));
    }
}

/// No cut of any length may be taken for something else than damage or doubt, nor break the walk.
#[test]
fn a_cut_at_any_place_is_judged() {
    for (ext, bytes) in all() {
        for len in (0..bytes.len()).step_by(211) {
            let _ = judged(&bytes[..len], ext);
        }
    }
}

#[test]
fn a_file_written_twice_is_damaged_and_gives_the_hash_of_the_first() {
    for (ext, bytes) in all() {
        let twice = [&bytes[..], &bytes].concat();
        let half = bytes.len() as u64;
        let damage = Judgement::Damaged(Damage::WrittenTwice { half });
        assert_eq!(judged(&twice, ext), damage, "{ext}");
        let mut passing = Passing::new(twice.len() as u64);
        passing.see(&twice);
        let first = crate::crypto::hash::hash_bytes(&bytes);
        assert_eq!(passing.end().twice, Some(first));
    }
}

/// Of these kinds nothing is known, however much of a file is lost.
#[test]
fn a_kind_that_is_not_checked_is_never_called_sound() {
    let matroska = [b"\x1A\x45\xDF\xA3".as_slice(), &frames(9000)].concat();
    let png = [b"\x89PNG\r\n\x1a\n".as_slice(), &frames(9000)].concat();
    let webp = [b"RIFF\0\0\0\0WEBPVP8 ".as_slice(), &frames(9000)].concat();
    let avif = [
        boxed(b"ftyp", b"avif\0\0\0\0avif"),
        boxed(b"mdat", &frames(9000)),
    ]
    .concat();
    for (ext, bytes) in [
        ("mkv", matroska),
        ("png", png),
        ("webp", webp),
        ("avif", avif),
    ] {
        for len in [bytes.len(), bytes.len() / 2] {
            let judgement = judged(&bytes[..len], ext);
            assert_eq!(judgement, Judgement::NotChecked, "{ext}, {len} bytes");
            assert_eq!(judgement.verdict(), Verdict::NotChecked);
        }
    }
}

/// A few bytes after its end are usual in a sound file. In one that has lost its index they are no
/// reason to call it sound, and neither is an index that says nothing.
#[test]
fn a_file_of_boxes_whose_index_says_nothing_is_never_called_sound() {
    let data = boxed(b"mdat", &frames(9000));
    let lost = [ftyp(b"isom"), data.clone()].concat();
    for after in [3, 4000] {
        let bytes = [&lost[..], &vec![0; after]].concat();
        assert_eq!(judged(&bytes, "mp4"), Judgement::NotChecked, "{after}");
    }
    for index in [vec![], frames(500)] {
        let bytes = [ftyp(b"isom"), data.clone(), boxed(b"moov", &index)].concat();
        assert_eq!(judged(&bytes, "mp4"), Judgement::NotChecked);
        let bytes = [&bytes[..], &[0; 4000]].concat();
        assert_eq!(judged(&bytes, "mp4"), Judgement::NotChecked);
    }
    for (ext, brand) in [("mp4", b"isom"), ("heic", b"heic")] {
        let bytes = [&ftyp(brand)[..], &[0xFE; 9000]].concat();
        assert_eq!(judged(&bytes, ext), Judgement::NotChecked, "{ext}");
    }
}

/// Without a picture, or with one in too many parts to look at, nothing was looked at.
#[test]
fn a_tiff_whose_picture_was_not_looked_at_is_never_called_sound() {
    const LONG: u16 = 4;
    let data = frames(9000);
    let without = tiff(&[&[(0x0100, LONG, 1, 64)]], &data);
    assert_eq!(judged(&without, "tif"), Judgement::NotChecked);
    let many = (1 << 20) + 1;
    let lists: [Field; 2] = [(0x0111, LONG, many, 38), (0x0117, LONG, many, 38)];
    let parts = tiff(&[&lists], &vec![1; 5 << 20]);
    assert_eq!(judged(&parts, "tif"), Judgement::NotChecked);
    let whole: [Field; 2] = [(0x0111, LONG, 1, 38), (0x0117, LONG, 1, 9000)];
    assert_eq!(judged(&tiff(&[&whole], &data), "tif"), Judgement::Sound);
    // A second picture that does not say how long it is.
    let first: [Field; 3] = [whole[0], whole[1], (0x014A, LONG, 1, 50)];
    let second: [Field; 1] = [(0x0111, LONG, 1, 50)];
    let half_told = tiff(&[&first, &second], &data);
    assert_eq!(judged(&half_told, "tif"), Judgement::NotChecked);
    // A scan of so many pages that not each is looked at.
    for (count, told) in [(64, Judgement::Sound), (65, Judgement::NotChecked)] {
        let pages: Vec<&[Field]> = vec![&whole; count];
        let mut scan = tiff(&pages, &data);
        for page in 1..count {
            // Each directory of two fields has 30 bytes and ends with where the next one is.
            let next = 8 + 30 * page;
            scan[next - 4..next].copy_from_slice(&(next as u32).to_le_bytes());
        }
        assert_eq!(judged(&scan, "tif"), told, "{count} pages");
    }
    let pages: [Field; 3] = [whole[0], whole[1], (0x014A, LONG, 65, 38)];
    assert_eq!(
        judged(&tiff(&[&pages], &data), "tif"),
        Judgement::NotChecked
    );
}

#[test]
fn bytes_of_no_known_format_are_not_written_twice() {
    assert_eq!(judged(&[7; 9000], "mp4"), Judgement::NotChecked);
}

/// A second copy that differs, or is not whole, is none.
#[test]
fn a_picture_followed_by_most_of_itself_is_noted() {
    let bytes = jpeg();
    let mut other = [&bytes[..], &bytes].concat();
    let len = other.len();
    other[len - 100] ^= 1;
    assert_eq!(judged(&other, "jpg"), ends_at(bytes.len()));
    assert_eq!(judged(&other[..len - 900], "jpg"), ends_at(bytes.len()));
}

#[test]
fn bytes_after_the_end_are_noted() {
    let picture = jpeg();
    // A motion photo, a multi-picture JPEG, and the trailer of a maker.
    for after in [
        video(),
        with_segment(&picture, b"MPF"),
        b"vivo{\"a\":1}".to_vec(),
    ] {
        let bytes = [&picture[..], &after].concat();
        assert_eq!(judged(&bytes, "jpg"), ends_at(picture.len()));
    }
    for (ext, bytes) in [("mp4", video()), ("heic", heic())] {
        for after in [&[0; 5][..], &[0; 4000], b"vivo{\"camera\":\"back\"}"] {
            let noted = judged(&[&bytes[..], after].concat(), ext);
            let sound =
                noted == ends_at(bytes.len()) || noted == Judgement::Noted(Note::PointsOutside);
            assert!(sound, "{ext}: {noted:?}");
        }
        let motion = [&bytes[..], &boxed(b"mpvd", &video())].concat();
        assert_eq!(judged(&motion, ext), Judgement::Sound);
    }
}

#[test]
fn the_thumbnail_in_a_jpeg_does_not_end_it() {
    let small = jpeg();
    let bytes = with_segment(&small, &small);
    assert_eq!(judged(&bytes, "jpg"), Judgement::Sound);
    assert_eq!(
        judged(&bytes[..small.len()], "jpg"),
        cut_short(6),
        "an end marker inside a segment is none"
    );
}

#[test]
fn a_jpeg_without_its_end_marker_is_damaged_only_if_data_is_missing() {
    let bytes = jpeg();
    let unmarked = &bytes[..bytes.len() - 2];
    assert_eq!(judged(unmarked, "jpg"), Judgement::Noted(Note::NoEndMarker));
    assert_eq!(
        judged(&bytes[..bytes.len() - 400], "jpg"),
        Judgement::Damaged(Damage::CutShort { missing: None })
    );
    assert!(is_damaged(&bytes[..bytes.len() - 7000], "jpg"));
    // Nothing is said when the decoder fails for another reason.
    let mut odd = unmarked.to_vec();
    let scan = odd.windows(2).position(|two| two == [0xFF, 0xC4]).unwrap();
    odd[scan + 5..scan + 21].fill(0xEE);
    assert!(!is_damaged(&odd, "jpg"));
}

#[test]
fn odd_bytes_between_the_segments_of_a_jpeg_are_no_damage() {
    let bytes = jpeg();
    let filled = [&bytes[..2], &[0xFF; 9], &bytes[2..]].concat();
    assert_eq!(judged(&filled, "jpg"), Judgement::Sound);
    // What is taken for a segment here goes past the end.
    let lost = [&bytes[..2], &[0, 7, 0xFF, 0xE3, 0xFF, 0xF0], &bytes[2..]].concat();
    assert!(!is_damaged(&lost, "jpg"));
}

#[test]
fn boxes_of_every_way_to_give_a_size_are_sound() {
    let data = u32::from_be_bytes(*b"mdat");
    // To the end of the file, and as 64 bits.
    let open = video_index_first(&numbers(&[0, data]));
    let wide = video_index_first(&numbers(&[1, data, 0, 4 * FRAME + 16]));
    for bytes in [&open, &wide] {
        assert_eq!(judged(bytes, "mp4"), Judgement::Sound);
        assert!(is_damaged(&bytes[..bytes.len() - 1], "mp4"));
    }
    // An old QuickTime file has no `ftyp`.
    let bare = &video()[ftyp(b"isom").len()..];
    let old = [boxed(b"wide", &[]), bare.to_vec()].concat();
    assert!(!is_damaged(&old, "mov"));
}

#[test]
fn a_wrong_size_of_a_box_is_no_damage_while_every_frame_is_there() {
    let data = u32::from_be_bytes(*b"mdat");
    let bytes = video_index_first(&numbers(&[4 * FRAME + 8 + 999, data]));
    assert_eq!(judged(&bytes, "mp4"), Judgement::Noted(Note::PointsOutside));
}

#[test]
fn a_video_without_its_index_is_a_recording_that_was_cut_off() {
    let whole = video();
    let without = &whole[..ftyp(b"isom").len() + 8 + 4 * FRAME as usize];
    let unfinished = Judgement::Damaged(Damage::Unfinished);
    assert_eq!(judged(without, "mp4"), unfinished);
    assert_eq!(judged(&without[..5000], "mp4"), unfinished);
    // After padding there may be anything, and a fragment has its index elsewhere.
    assert!(!is_damaged(&[without, &[0; 64]].concat(), "mp4"));
    let part = [
        ftyp(b"isom"),
        boxed(b"moof", &[0; 40]),
        boxed(b"mdat", &[1; 99]),
    ]
    .concat();
    assert!(!is_damaged(&part, "mp4"));
}

#[test]
fn a_track_whose_frames_are_in_another_file_says_nothing() {
    let bytes = [ftyp(b"qt  "), moov_with(&[4_000_000_000], FRAME, 0)].concat();
    assert_eq!(judged(&bytes, "mov"), Judgement::NotChecked);
}

#[test]
fn a_heic_needs_an_index_and_may_have_that_of_a_video() {
    let data = boxed(b"mdat", &frames(500));
    let without = [ftyp(b"heic"), data.clone()].concat();
    assert_eq!(
        judged(&without, "heic"),
        Judgement::Damaged(Damage::NoIndex)
    );
    let sequence = [ftyp(b"msf1"), moov_with(&[40], 5, 1), data].concat();
    assert_eq!(judged(&sequence, "heic"), Judgement::Sound);
}

#[test]
fn only_a_dng_is_judged_by_where_its_picture_lies() {
    let whole = dng();
    // Without the version it is a RAW of some camera.
    let other = dng_of(0xC613);
    let half = whole.len() / 2;
    let noted = Judgement::Noted(Note::PointsOutside);
    assert_eq!(judged(&other[..half], "nef"), noted);
    assert!(is_damaged(&whole[..half], "dng"));
    // A count that was rounded up.
    assert_eq!(judged(&whole[..whole.len() - 300], "dng"), noted);
    assert!(is_damaged(&whole[..90], "dng"), "its main picture is gone");
    assert!(is_damaged(&whole[..30], "dng"), "its first directory is");
}

#[test]
fn an_unknown_start_is_noted_and_a_blank_one_is_damage() {
    let page = b"<html>not found</html>".repeat(301);
    assert_eq!(judged(&page, "jpg"), Judgement::Noted(Note::UnknownStart));
    assert_eq!(judged(&page, "mp4"), Judgement::NotChecked);
    let of_a_mac = b"\0\x05\x16\x07 of a Mac";
    assert_eq!(judged(of_a_mac, "jpg"), Judgement::NotChecked);
    let mut blank = video();
    blank[..4096].fill(0);
    assert_eq!(
        judged(&blank, "mp4"),
        Judgement::Damaged(Damage::BlankStart)
    );
    assert_eq!(judged(&blank, "txt"), Judgement::NotChecked);
    // A file with nothing in it is not judged here.
    assert_eq!(judged(b"", "jpg"), Judgement::Sound);
    assert_eq!(judged(&[0; 9000], "jpg"), Judgement::Sound);
}

/// Whatever is written into a file, to judge it ends, and without a panic.
#[test]
fn a_file_with_any_bytes_in_its_index_is_judged() {
    for (ext, bytes) in all() {
        // Where the index is: at the start, and that of the video at the end.
        let ends = (0..400).chain(bytes.len() - 400..bytes.len());
        for at in ends {
            for value in [0, 1, 0x7F, 0xFF] {
                let mut odd = bytes.clone();
                odd[at] = value;
                let mut passing = Passing::new(odd.len() as u64);
                passing.see(&odd);
                passing.end().judge(ext, &mut Cursor::new(&odd)).unwrap();
            }
        }
    }
}

/// Some writers do not say that the last chunk has fewer frames than the others.
#[test]
fn a_last_chunk_that_is_told_too_long_ends_with_the_frames() {
    let with = |runs: &[u32], sizes: usize| {
        let start = ftyp(b"isom");
        let sizes = vec![FRAME; sizes];
        let index = moov_of(&[0, 0], runs, &sizes, 1).len();
        let at = (start.len() + index + 8) as u32;
        let index = moov_of(&[at, at + 10 * FRAME], runs, &sizes, 1);
        [start, index, boxed(b"mdat", &frames(15 * FRAME as usize))].concat()
    };
    // Too long, right, and in an order that says nothing.
    for runs in [&[1, 10, 1][..], &[1, 10, 1, 2, 5, 1], &[2, 9, 1, 1, 10, 1]] {
        let bytes = with(runs, 15);
        assert_eq!(judged(&bytes, "mp4"), Judgement::Sound, "{runs:?}");
    }
    let bytes = with(&[1, 10, 1], 15);
    assert_eq!(judged(&bytes[..bytes.len() - 1], "mp4"), cut_short(1));
    // Frames that are in no chunk.
    assert_eq!(judged(&with(&[1, 5, 1], 15), "mp4"), Judgement::Sound);
}

/// One wrong byte in the coded data is no missing end.
#[test]
fn a_wrong_marker_in_a_jpeg_is_noted() {
    let bytes = jpeg();
    let scan = bytes
        .windows(2)
        .position(|two| two == [0xFF, 0xDA])
        .unwrap();
    let escaped = (scan + 20..bytes.len() - 1).filter(|at| bytes[*at..*at + 2] == [0xFF, 0]);
    let mut tried = 0;
    for at in escaped {
        for code in (0xC0..=0xCF).chain(0xDA..=0xFE) {
            let mut odd = bytes.clone();
            odd[at + 1] = code;
            assert!(!is_damaged(&odd, "jpg"), "{code:X} at {at}");
            tried += 1;
        }
    }
    assert!(tried > 100, "{tried}");
}

#[test]
fn a_format_of_boxes_that_is_not_named_is_not_judged() {
    let cut = &video()[ftyp(b"isom").len()..9000];
    for brand in [b"crx ", b"avif"] {
        let bytes = [&ftyp(brand)[..], cut].concat();
        assert_eq!(judged(&bytes, "cr3"), Judgement::NotChecked);
    }
}

/// Small files that ask for much work: numbers of no width, and one list named over and over.
#[test]
fn a_small_file_cannot_ask_for_much_work() {
    let since = std::time::Instant::now();
    let items = 2000_u16;
    let mut places = [&[1, 0, 0, 0, 0, 0][..], &items.to_be_bytes()].concat();
    for item in 0..items {
        for number in [item, 0, 0, u16::MAX] {
            places.extend(number.to_be_bytes());
        }
    }
    let index = [vec![0; 4], boxed(b"pitm", &[0; 6]), boxed(b"iloc", &places)].concat();
    let bytes = [ftyp(b"heic"), boxed(b"meta", &index)].concat();
    assert_eq!(judged(&bytes, "heic"), Judgement::NotChecked);
    let below: Vec<Field> = vec![(0x014A, 4, 1 << 20, 8); 400];
    let _ = judged(&tiff(&[&below], &vec![1; 4 << 20]), "dng");
    assert!(since.elapsed().as_secs() < 20, "{:?}", since.elapsed());
}

/// An import record holds a damage as its text, and a later run has to know it again.
#[test]
fn the_text_of_each_damage_is_known_again() {
    for damage in [
        Damage::CutShort { missing: None },
        Damage::CutShort { missing: Some(7) },
        Damage::Unfinished,
        Damage::NoIndex,
        Damage::BlankStart,
        Damage::WrittenTwice { half: 7 },
    ] {
        assert!(Damage::is_told_by(&damage.to_string()), "{damage}");
    }
    assert!(!Damage::is_told_by("it is not a plain file"));
}
