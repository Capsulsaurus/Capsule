use std::io::{BufRead, Cursor, Read, Seek, SeekFrom};

use exif::{DateTime as ExifDateTime, Reader, Tag, Value};
use jiff::civil;

use super::camera::{camera_id, capture_settings, is_screenshot, number, text};
use super::embedded::{EmbeddedText, embedded_text};
use super::gps::{ExifLocation, read_location};
use super::raw::{Fields as _, Record};
use crate::media::StillFormat;
use crate::sidecar::{CameraId, CaptureSettings, MediaSubtype};

/// How much of a file is read to tell whether it is a still image.
const SNIFFED_BYTES: u64 = 512;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExifExtract {
    pub date_time_original: Option<civil::DateTime>,
    pub offset_time_original: Option<String>, // e.g. "+09:00"
    /// The GPS IFD's location, in a storable datum; `None` without a valid fix.
    pub gps: Option<ExifLocation>,
    /// The camera body.
    pub camera_id: Option<CameraId>,
    /// The lens and the exposure.
    pub capture_settings: Option<CaptureSettings>,
    /// The kind of capture the file marks itself as; `None` for an ordinary one.
    pub media_subtype: Option<MediaSubtype>,
    /// The caption, keywords and rating another program wrote in the file, its XMP included.
    pub embedded: EmbeddedText,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u64>, // For video; not from EXIF — always None from this extractor
}

/// Extract the EXIF fields Capsule indexes from a file's bytes.
///
/// The in-memory form of [`extract_exif_from_reader`]; see it for the contract. The bytes are
/// borrowed, but those of a file that [`is_held_for_exif`] are copied once.
pub fn extract_exif_from_bytes(bytes: &[u8]) -> ExifExtract {
    let exif = Record::read(&mut Cursor::new(bytes));
    let head = &bytes[..bytes.len().min(SNIFFED_BYTES as usize)];
    let has_text = exif.is_some() || StillFormat::from_bytes(head).is_some();
    let embedded = has_text.then(|| embedded_text(bytes, exif.as_ref().and_then(Record::main)));
    fields_of(exif, embedded.unwrap_or_default())
}

/// Whether the EXIF of a file that starts with `head` is read by holding all of it: a TIFF, and most
/// RAW files are one. Its directories may be anywhere, and kamadak-exif keeps the file with them.
#[must_use]
pub fn is_held_for_exif(head: &[u8]) -> bool {
    head.starts_with(b"II*\0") || head.starts_with(b"MM\0*")
}

/// [`extract_exif_from_bytes`] without the text a program embedded, for whoever wants the dates alone.
/// It takes the bytes, so that those of a file that [`is_held_for_exif`] are not copied.
pub fn extract_exif_without_text(bytes: Vec<u8>) -> ExifExtract {
    let exif = if is_held_for_exif(&bytes) {
        let whole = Reader::new().read_raw(bytes);
        whole.ok().map(Record::Whole)
    } else {
        Record::read(&mut Cursor::new(bytes))
    };
    fields_of(exif, EmbeddedText::default())
}

/// Extract the EXIF fields Capsule indexes from a seekable reader over a file's contents.
///
/// Generic over the reader so opening the file stays the caller's business (`capsule-library`
/// hands a buffered file handle here). Contents that are not an EXIF container yield no EXIF
/// rather than an error — a file without it is ordinary, not a failure. The containers are those that
/// `exif::raw` lists. An EXIF container and a still are rewound and read to their end, for the text
/// a program embedded; a read failure there leaves it empty. They are held once. Anything else is
/// read only as far as the sniffs need, so a large original that is neither is never held whole.
pub fn extract_exif_from_reader<R: BufRead + Seek>(reader: &mut R) -> ExifExtract {
    let exif = Record::read(reader);
    let main = exif.as_ref().and_then(Record::main);
    let head = read_head(reader);
    let embedded = match main {
        // The record has the whole file.
        Some(main) if is_held_for_exif(&head) => embedded_text(main.buf(), Some(main)),
        _ if exif.is_some() || StillFormat::from_bytes(&head).is_some() => {
            read_whole(reader).map_or_default(|bytes| embedded_text(&bytes, main))
        }
        _ => EmbeddedText::default(),
    };
    fields_of(exif, embedded)
}

/// The fields of the record `exif`, with the text `embedded` in the file.
fn fields_of(exif: Option<Record>, embedded: EmbeddedText) -> ExifExtract {
    let Some(exif) = exif else {
        return ExifExtract {
            embedded,
            ..ExifExtract::default()
        };
    };

    // DateTimeOriginal.
    //
    // Parsed from the **raw ASCII value**, never from `display_value()`. The EXIF wire format is
    // `YYYY:MM:DD HH:MM:SS` (colons throughout), but kamadak-exif's `Display` deliberately
    // reformats it to `YYYY-MM-DD HH:MM:SS` (`tiff.rs`'s `impl fmt::Display for DateTime`). This
    // code previously applied the wire pattern `%Y:%m:%d %H:%M:%S` to the display string, so the
    // parse could never succeed and `date_time_original` was **always** `None` for well-formed
    // EXIF — which silently made every import fall back to `Timestamp::now()`, stamping and
    // bucketing photos by import time instead of capture time.
    //
    // `ExifDateTime::from_ascii` is the crate's own parser for the wire format. It also rejects
    // the all-blank value the spec allows, which a `strptime` on the raw bytes would not.
    let date_time_original = exif
        .value(Tag::DateTimeOriginal)
        .and_then(|value| match value {
            Value::Ascii(values) => values.first().map(Vec::as_slice),
            _ => None,
        })
        .and_then(|raw| ExifDateTime::from_ascii(raw).ok())
        .and_then(|dt| {
            civil::DateTime::new(
                i16::try_from(dt.year).ok()?,
                i8::try_from(dt.month).ok()?,
                i8::try_from(dt.day).ok()?,
                i8::try_from(dt.hour).ok()?,
                i8::try_from(dt.minute).ok()?,
                i8::try_from(dt.second).ok()?,
                0,
            )
            .ok()
        });

    // GPS: tag values to a validated, storable location (`exif::gps`, through geocoordinates).
    let gps = read_location(&exif);

    ExifExtract {
        date_time_original,
        offset_time_original: text(&exif, Tag::OffsetTimeOriginal),
        gps,
        camera_id: camera_id(&exif),
        capture_settings: capture_settings(&exif),
        media_subtype: is_screenshot(&exif).then_some(MediaSubtype::Screenshot),
        embedded,
        width: number(&exif, Tag::PixelXDimension),
        height: number(&exif, Tag::PixelYDimension),
        duration_ms: None,
    }
}

/// What the reader's contents start with. Nothing where that cannot be read.
fn read_head<R: Read + Seek>(reader: &mut R) -> Vec<u8> {
    let mut head = Vec::new();
    let read = reader
        .seek(SeekFrom::Start(0))
        .and_then(|_| reader.by_ref().take(SNIFFED_BYTES).read_to_end(&mut head));
    read.map_or_default(|_| head)
}

/// The reader's whole contents from the start, or `None` if rewinding or reading fails.
fn read_whole<R: Read + Seek>(reader: &mut R) -> Option<Vec<u8>> {
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

#[cfg(test)]
mod tests;
