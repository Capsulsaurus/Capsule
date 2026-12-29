//! Fujifilm's RAF. Its header points to a JPEG preview, which holds the EXIF of the photo.

use std::io::{Cursor, Read, Seek};

use super::{Exif, Reader, read_array, read_up_to};

/// Where the header has the offset and the size of the preview, both big-endian.
pub(super) const PREVIEW_FIELDS: u64 = 0x54;

/// The most that is read of the preview: 256 KiB. The EXIF is in its first segments, each of at most
/// 64 KiB.
const MAX_PREVIEW_BYTES: u64 = 256 << 10;

pub(super) fn is_raf(magic: &[u8]) -> bool {
    magic.starts_with(b"FUJIFILMCCD-RAW ")
}

pub(super) fn read<R: Read + Seek>(reader: &mut R) -> Option<Exif> {
    let [o0, o1, o2, o3, size @ ..] = read_array::<8, _>(reader, PREVIEW_FIELDS)?;
    let offset = u32::from_be_bytes([o0, o1, o2, o3]);
    let size = u64::from(u32::from_be_bytes(size)).min(MAX_PREVIEW_BYTES);
    let preview = read_up_to(reader, offset.into(), size)?;
    Reader::new()
        .read_from_container(&mut Cursor::new(preview))
        .inspect_err(|error| tracing::debug!(%error, "exif: preview of a RAF has no EXIF"))
        .ok()
}
