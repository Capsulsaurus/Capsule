//! A CR3, a CRW and a RAF as far as their metadata goes. They hold no picture.

use std::io::Cursor;

use exif::experimental::Writer;
use exif::{Context, Field, In, Rational, Tag, Value};
use jiff::civil::DateTime;
use jiff::tz::Offset;

use super::cr3::CANON_UUID;
use super::crw::{MAKE_AND_MODEL, TIME_STAMP};
use super::raf::PREVIEW_FIELDS;

fn len_u32(bytes: &[u8]) -> u32 {
    u32::try_from(bytes.len()).expect("a fixture is small")
}

fn ascii(text: &str) -> Value {
    Value::Ascii(vec![text.as_bytes().to_vec()])
}

fn ratios(values: &[(u32, u32)]) -> Value {
    let ratio = |&(num, denom)| Rational { num, denom };
    Value::Rational(values.iter().map(ratio).collect())
}

/// The fields of a photo: its camera, how and when it was taken, and where (48.5° N, 2.25° E).
fn photo(make: &str, model: &str, taken: DateTime) -> Vec<(Tag, Value)> {
    vec![
        (Tag::Make, ascii(make)),
        (Tag::Model, ascii(model)),
        (Tag::ImageDescription, ascii("A lake")),
        (
            Tag::DateTimeOriginal,
            ascii(&taken.strftime("%Y:%m:%d %H:%M:%S").to_string()),
        ),
        (Tag::OffsetTimeOriginal, ascii("+02:00")),
        (Tag::LensModel, ascii("35mm F2")),
        (Tag::FNumber, ratios(&[(28, 10)])),
        (Tag::PhotographicSensitivity, Value::Short(vec![400])),
        (Tag::PixelXDimension, Value::Long(vec![1920])),
        (Tag::PixelYDimension, Value::Long(vec![1280])),
        (Tag::GPSLatitudeRef, ascii("N")),
        (Tag::GPSLatitude, ratios(&[(48, 1), (30, 1), (0, 1)])),
        (Tag::GPSLongitudeRef, ascii("E")),
        (Tag::GPSLongitude, ratios(&[(2, 1), (15, 1), (0, 1)])),
    ]
}

/// A TIFF stream of `fields`.
fn tiff(fields: impl IntoIterator<Item = (Tag, Value)>) -> Vec<u8> {
    let ifd_num = In::PRIMARY;
    let fields: Vec<Field> = fields
        .into_iter()
        .map(|(tag, value)| Field {
            tag,
            ifd_num,
            value,
        })
        .collect();
    let mut writer = Writer::new();
    for field in &fields {
        writer.push_field(field);
    }
    let mut stream = Cursor::new(Vec::new());
    writer.write(&mut stream, true).expect("valid EXIF fields");
    stream.into_inner()
}

/// A box of an ISO base media file.
pub(super) fn boxed(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
    let size = len_u32(content) + 8;
    [&size.to_be_bytes()[..], kind, content].concat()
}

/// A CR3 whose Canon box holds `streams`.
pub(super) fn cr3_of(streams: &[u8]) -> Vec<u8> {
    let canon = [&CANON_UUID, &boxed(b"CNCV", b"CanonCR3")[..], streams].concat();
    let moov = [
        // Another program's box comes first, and is passed over.
        boxed(b"uuid", &[7; 24]),
        boxed(b"uuid", &canon),
    ]
    .concat();
    [
        boxed(b"ftyp", b"crx \0\0\0\x01crx isom"),
        boxed(b"moov", &moov),
        boxed(b"mdat", &[0; 64]),
    ]
    .concat()
}

/// A photo of a Canon EOS R6, in a CR3.
#[must_use]
pub fn cr3(taken: DateTime) -> Vec<u8> {
    let fields = photo("Canon", "Canon EOS R6", taken);
    let stream = |kind, context| {
        // Each stream is a TIFF whose main directory has the fields of one context.
        let own = fields.iter().filter(|(tag, _)| tag.context() == context);
        let own = own.map(|(tag, value)| (Tag(Context::Tiff, tag.number()), value.clone()));
        boxed(kind, &tiff(own))
    };
    cr3_of(
        &[
            stream(b"CMT1", Context::Tiff),
            stream(b"CMT2", Context::Exif),
            stream(b"CMT4", Context::Gps),
        ]
        .concat(),
    )
}

/// A block of a CIFF file with `entries`.
pub(super) fn ciff_block(entries: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut block = Vec::new();
    let mut directory = u16::try_from(entries.len())
        .expect("a fixture is small")
        .to_le_bytes()
        .to_vec();
    for (tag, value) in entries {
        directory.extend(tag.to_le_bytes());
        directory.extend(len_u32(value).to_le_bytes());
        directory.extend(len_u32(&block).to_le_bytes());
        block.extend(value);
    }
    let directory_at = len_u32(&block).to_le_bytes();
    [&block[..], &directory, &directory_at].concat()
}

/// A CRW with `root` as its outermost block.
pub(super) fn crw_of(root: &[u8]) -> Vec<u8> {
    let header = b"II\x1a\0\0\0HEAPCCDR\x02\0\x01\0\0\0\0\0\0\0\0\0";
    [&header[..], root].concat()
}

/// A photo of a Canon EOS 10D, in a CRW.
#[must_use]
pub fn crw(taken: DateTime) -> Vec<u8> {
    let clock = Offset::UTC.to_timestamp(taken).expect("a date in range");
    let seconds = u32::try_from(clock.as_second()).expect("a date after 1970");
    let time = [&seconds.to_le_bytes()[..], &[0; 8]].concat();
    let camera = ciff_block(&[(MAKE_AND_MODEL, b"Canon\0Canon EOS 10D\0".to_vec())]);
    let properties = ciff_block(&[(0x2807, camera), (TIME_STAMP, time)]);
    crw_of(&ciff_block(&[(0x2005, vec![0; 64]), (0x300a, properties)]))
}

/// A segment of a JPEG.
pub(super) fn segment(marker: u8, content: &[u8]) -> Vec<u8> {
    let len = u16::try_from(content.len() + 2).expect("a fixture is small");
    [&[0xff, marker][..], &len.to_be_bytes(), content].concat()
}

/// A RAF whose preview is a JPEG of `segments`.
pub(super) fn raf_of(segments: &[u8]) -> Vec<u8> {
    let preview = [&b"\xff\xd8"[..], segments, b"\xff\xd9"].concat();
    let mut file = b"FUJIFILMCCD-RAW 0201".to_vec();
    file.resize(160, 0);
    let fields = usize::try_from(PREVIEW_FIELDS).expect("a small offset");
    file[fields..fields + 4].copy_from_slice(&160_u32.to_be_bytes());
    file[fields + 4..fields + 8].copy_from_slice(&len_u32(&preview).to_be_bytes());
    [file, preview].concat()
}

/// A photo of a Fujifilm X-T4, in a RAF.
#[must_use]
pub fn raf(taken: DateTime) -> Vec<u8> {
    let exif = tiff(photo("FUJIFILM", "X-T4", taken));
    raf_of(&segment(0xe1, &[b"Exif\0\0", &exif[..]].concat()))
}
