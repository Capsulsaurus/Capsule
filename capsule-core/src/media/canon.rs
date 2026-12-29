//! The orientation a Canon CR3 or CRW states, which `rawshift-image`'s readers do not report yet.
//!
//! Neither container is a TIFF, so [`super::tiff_bounds`] has nothing to read in it. Everything
//! here borrows from the file and allocates nothing: a box or a block that reaches outside its
//! parent ends the search, and a file that states no orientation is an ordinary answer. Delete
//! each function once its reader reports the orientation (visualcommons/rawshift#176 lists what a
//! developed picture still lacks).

use gamut_isobmff::BoxReader;

/// The `uuid` box in `moov` that holds Canon's metadata: `85c0b687-820f-11e0-8111-f4ce462b6a48`.
const CANON_UUID: [u8; 16] = [
    0x85, 0xc0, 0xb6, 0x87, 0x82, 0x0f, 0x11, 0xe0, 0x81, 0x11, 0xf4, 0xce, 0x46, 0x2b, 0x6a, 0x48,
];

/// The TIFF stream of a CR3 that holds its IFD0, which is the `CMT1` box.
pub(super) fn cr3_ifd0(bytes: &[u8]) -> Option<&[u8]> {
    let moov = boxes(bytes).find(|(ty, _)| ty == b"moov")?.1;
    let canon = boxes(moov)
        .filter(|(ty, _)| ty == b"uuid")
        .find_map(|(_, body)| body.strip_prefix(&CANON_UUID))?;
    Some(boxes(canon).find(|(ty, _)| ty == b"CMT1")?.1)
}

/// The type and the body of each box directly inside `data`, up to the first malformed one.
fn boxes(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    BoxReader::new(data).map_while(|found| found.ok().map(|found| (found.ty, found.body)))
}

/// Length of a CRW's header, and the least its header length field can state.
const CIFF_HEADER_BYTES: usize = 26;

/// Size of an entry of a CIFF directory.
const CIFF_ENTRY_BYTES: usize = 10;

/// Deepest nesting of CIFF blocks followed. A camera writes three.
const CIFF_MAX_DEPTH: usize = 8;

/// ImageInfo: the size of the picture, its pixel aspect and, 12 bytes in, its rotation in degrees.
const CIFF_IMAGE_INFO: u16 = 0x1810;
const CIFF_ROTATION_AT: usize = 12;

/// The rotation a CRW states, as the EXIF orientation that means the same.
pub(super) fn crw_orientation(bytes: &[u8]) -> Option<u16> {
    let mut ciff = Ciff {
        bytes,
        little: bytes.starts_with(b"II"),
        entries_left: bytes.len() / CIFF_ENTRY_BYTES,
    };
    let start = ciff.u32_at(2).filter(|&start| start >= CIFF_HEADER_BYTES)?;
    let degrees = ciff.rotation(start, bytes.len(), 0)?;
    // Clockwise, as LibRaw's `identify.cpp` reads it.
    match degrees.rem_euclid(360) {
        0 => Some(1),
        90 => Some(6),
        180 => Some(3),
        270 => Some(8),
        _ => None,
    }
}

/// A walk over the blocks of a CIFF file, the container of a CRW.
struct Ciff<'a> {
    bytes: &'a [u8],
    little: bool,
    /// Directory entries still to be visited. Blocks may overlap, so without a bound a small file
    /// could state any amount of work.
    entries_left: usize,
}

impl Ciff<'_> {
    fn u16_at(&self, at: usize) -> Option<u16> {
        let bytes = *self.bytes.get(at..)?.first_chunk()?;
        Some(if self.little {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        })
    }

    fn u32_at(&self, at: usize) -> Option<usize> {
        let bytes = *self.bytes.get(at..)?.first_chunk()?;
        let value = if self.little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        };
        usize::try_from(value).ok()
    }

    /// The first rotation stated in the block at `start..end` or in one nested in it. A block ends
    /// with the offset of its directory, whose entries point back into the block.
    fn rotation(&mut self, start: usize, end: usize, depth: usize) -> Option<i32> {
        let trailer = end.checked_sub(4).filter(|&trailer| trailer >= start)?;
        let directory = start.checked_add(self.u32_at(trailer)?)?;
        let first = directory.checked_add(2)?;
        let count = usize::from(self.u16_at(directory)?);
        if first.checked_add(count * CIFF_ENTRY_BYTES)? > trailer {
            return None;
        }
        for entry in (0..count).map(|index| first + index * CIFF_ENTRY_BYTES) {
            self.entries_left = self.entries_left.checked_sub(1)?;
            let tag = self.u16_at(entry)?;
            // The two highest bits say where the value is: 0 is in the block, by size and offset.
            // Neither a block nor ImageInfo fits in the entry itself.
            if tag >> 14 != 0 {
                continue;
            }
            let value = start.checked_add(self.u32_at(entry + 6)?)?;
            let size = self.u32_at(entry + 2)?;
            let Some(value_end) = value.checked_add(size).filter(|&end| end <= trailer) else {
                continue;
            };
            let found = match tag {
                CIFF_IMAGE_INFO if size >= CIFF_ROTATION_AT + 4 => self
                    .u32_at(value + CIFF_ROTATION_AT)
                    .map(|degrees| degrees as i32),
                // The data types of a nested block.
                _ if matches!(tag & 0x3800, 0x2800 | 0x3000) && depth < CIFF_MAX_DEPTH => {
                    self.rotation(value, value_end, depth + 1)
                }
                _ => None,
            };
            if found.is_some() {
                return found;
            }
        }
        None
    }
}
