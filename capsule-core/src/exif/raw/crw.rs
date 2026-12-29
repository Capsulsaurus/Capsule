//! Canon's CRW, a CIFF file, which is older than EXIF in a RAW. It is a header and a block that
//! runs to the end of the file. A block ends with the offset of its directory, whose entries point
//! back into the block, at values and at further blocks.

use std::io::{Read, Seek, SeekFrom};

use jiff::Timestamp;
use jiff::tz::Offset;

use super::{Tag, Value, read_array, read_at};

/// Make and model, two strings that each end with a NUL.
pub(super) const MAKE_AND_MODEL: u16 = 0x080a;
/// When the photo was taken: seconds, an offset, and whether the offset holds.
pub(super) const TIME_STAMP: u16 = 0x180e;

const HEADER_BYTES: u64 = 26;
const ENTRY_BYTES: usize = 10;

/// The most directory entries that are read. A camera writes some hundred.
const MAX_ENTRIES: usize = 4096;

/// The most that is read of make and model.
const MAX_NAME_BYTES: u64 = 256;

pub(super) fn is_crw(magic: &[u8]) -> bool {
    matches!(magic.get(..2), Some(b"II" | b"MM")) && magic.get(6..14) == Some(b"HEAPCCDR")
}

/// What the file states, as the EXIF fields that mean the same.
pub(super) fn read<R: Read + Seek>(reader: &mut R) -> Option<Vec<(Tag, Value)>> {
    let [order, _, header @ ..] = read_array::<6, _>(reader, 0)?;
    let little_endian = order == b'I';
    let u32_of = |bytes| {
        if little_endian {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        }
    };
    let u16_of = |bytes| {
        if little_endian {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        }
    };

    let root = u64::from(u32_of(header));
    if root < HEADER_BYTES {
        return None;
    }
    let mut fields = Vec::new();
    let mut entries_left = MAX_ENTRIES;
    let mut blocks = vec![(root, reader.seek(SeekFrom::End(0)).ok()?)];
    while let Some((start, end)) = blocks.pop() {
        // A block that is damaged is passed over, and costs no other.
        let Some(trailer) = end.checked_sub(4).filter(|trailer| *trailer >= start) else {
            continue;
        };
        let Some(directory) = read_array(reader, trailer).map(|at| start + u64::from(u32_of(at)))
        else {
            continue;
        };
        let Some(count) = read_array(reader, directory).map(|count| usize::from(u16_of(count)))
        else {
            continue;
        };
        let size = (count * ENTRY_BYTES) as u64;
        if directory + 2 + size > trailer {
            continue;
        }
        let Some(left) = entries_left.checked_sub(count) else {
            tracing::debug!("exif: CRW with too many entries; the rest is left out");
            break;
        };
        entries_left = left;
        let entries = read_at(reader, directory + 2, size)?;
        for &[t0, t1, s0, s1, s2, s3, o0, o1, o2, o3] in entries.as_chunks::<ENTRY_BYTES>().0 {
            let tag = u16_of([t0, t1]);
            let len = u64::from(u32_of([s0, s1, s2, s3]));
            let at = start + u64::from(u32_of([o0, o1, o2, o3]));
            // The two high bits are for a value in the entry itself, and all that is wanted here
            // is too long for that.
            if tag >> 14 != 0 || at + len > trailer {
                continue;
            }
            match tag {
                MAKE_AND_MODEL => {
                    let names = read_at(reader, at, len.min(MAX_NAME_BYTES))?;
                    let mut names = names.split(|byte| *byte == 0);
                    for tag in [Tag::Make, Tag::Model] {
                        let name = names.next().unwrap_or_default();
                        fields.push((tag, Value::Ascii(vec![name.to_vec()])));
                    }
                }
                TIME_STAMP if len >= 4 => {
                    let seconds = u32_of(read_array(reader, at)?);
                    fields.extend(taken(seconds).map(|at| (Tag::DateTimeOriginal, at)));
                }
                // These two types of data are a block.
                _ if matches!(tag & 0x3800, 0x2800 | 0x3000) => blocks.push((at, at + len)),
                _ => {}
            }
        }
    }
    (!fields.is_empty()).then_some(fields)
}

/// The capture date as EXIF writes it. The seconds are those of the camera's clock since 1970, with
/// no regard to its time zone. The offset beside them is not taken, because no source says whether the
/// seconds already count it.
fn taken(seconds: u32) -> Option<Value> {
    // Zero is a clock that was never set.
    let at = Timestamp::from_second(i64::from(seconds)).ok()?;
    (seconds != 0).then(|| {
        let shown = Offset::UTC.to_datetime(at).strftime("%Y:%m:%d %H:%M:%S");
        Value::Ascii(vec![shown.to_string().into_bytes()])
    })
}
