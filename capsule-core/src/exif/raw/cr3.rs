//! Canon's CR3, an ISO base media file. A box of Canon's own in `moov` holds the EXIF, in TIFF
//! streams that are each complete: `CMT1` is the main directory, `CMT2` the Exif one and `CMT4` the
//! GPS one.

use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;

use super::{Context, Exif, Fields, MAX_RECORD_BYTES, Reader, Tag, Value, read_array, read_at};

/// The type of Canon's `uuid` box.
pub(super) const CANON_UUID: [u8; 16] = [
    0x85, 0xc0, 0xb6, 0x87, 0x82, 0x0f, 0x11, 0xe0, 0x81, 0x11, 0xf4, 0xce, 0x46, 0x2b, 0x6a, 0x48,
];

/// The most boxes that are passed over to find one. Canon writes each near the start of its parent.
const MAX_BOXES: usize = 256;

pub(super) fn is_cr3(magic: &[u8]) -> bool {
    magic.get(4..12) == Some(b"ftypcrx ")
}

/// The records of a CR3, any of which may be missing.
pub(in crate::exif) struct Records {
    main: Option<Exif>,
    exif: Option<Exif>,
    gps: Option<Exif>,
}

impl Records {
    pub(super) fn main(&self) -> Option<&Exif> {
        self.main.as_ref()
    }
}

impl Fields for Records {
    fn value(&self, tag: Tag) -> Option<&Value> {
        let record = match tag.context() {
            Context::Tiff => &self.main,
            Context::Exif => &self.exif,
            Context::Gps => &self.gps,
            _ => return None,
        };
        // Each is the first directory of its stream, so its fields read as ones of the main one.
        record.as_ref()?.value(Tag(Context::Tiff, tag.number()))
    }
}

pub(super) fn read<R: Read + Seek>(reader: &mut R) -> Option<Records> {
    let file = 0..reader.seek(SeekFrom::End(0)).ok()?;
    let moov = find(reader, file, *b"moov", None)?;
    let canon = find(reader, moov, *b"uuid", Some(CANON_UUID))?;
    let mut record = |kind| {
        let body = find(reader, canon.clone(), kind, None)?;
        let len = body.end - body.start;
        if len > MAX_RECORD_BYTES {
            tracing::debug!(len, "exif: record of a CR3 too large; left out");
            return None;
        }
        Reader::new()
            .read_raw(read_at(reader, body.start, len)?)
            .inspect_err(|error| tracing::debug!(%error, "exif: record of a CR3 does not parse"))
            .ok()
    };
    let records = Records {
        main: record(*b"CMT1"),
        exif: record(*b"CMT2"),
        gps: record(*b"CMT4"),
    };
    let any = records.main.is_some() || records.exif.is_some() || records.gps.is_some();
    any.then_some(records)
}

/// Where the content of the first box of `kind`, and of `user_type` if one is given, is among the
/// boxes that fill `within`.
fn find<R: Read + Seek>(
    reader: &mut R,
    within: Range<u64>,
    kind: [u8; 4],
    user_type: Option<[u8; 16]>,
) -> Option<Range<u64>> {
    let mut at = within.start;
    for _ in 0..MAX_BOXES {
        let [s0, s1, s2, s3, found @ ..] = read_array::<8, _>(reader, at)?;
        let (header, size) = match u32::from_be_bytes([s0, s1, s2, s3]) {
            // The last box, which runs to the end.
            0 => (8, within.end.checked_sub(at)?),
            1 => (16, u64::from_be_bytes(read_array(reader, at + 8)?)),
            size => (8, u64::from(size)),
        };
        let end = at.checked_add(size).filter(|end| *end <= within.end)?;
        let mut start = at + header;
        if start > end {
            return None;
        }
        let mut wanted = found == kind;
        if wanted && let Some(user_type) = user_type {
            wanted = read_array(reader, start) == Some(user_type);
            start += 16;
        }
        if wanted {
            return (start <= end).then_some(start..end);
        }
        at = end;
    }
    None
}
