//! The EXIF record of a file, whatever holds it.
//!
//! kamadak-exif finds the record in a TIFF (most RAW formats are one inside), a JPEG, a HEIF, a PNG
//! and a WebP. Three RAW formats are none of these, and are read here: Canon's CR3 ([`cr3`]) and
//! CRW ([`crw`]), and Fujifilm's RAF ([`raf`]). Rawshift's readers of them give no capture date.
//!
//! Only the way to the record is Capsule's own; the record itself goes through kamadak-exif like
//! any other. The file is untrusted, so each reader follows a bounded number of steps and holds a
//! bounded number of bytes, whatever sizes the file states.

use std::io::{BufRead, Read, Seek, SeekFrom};

use exif::{Context, Exif, In, Reader, Tag, Value};

mod cr3;
mod crw;
#[cfg(any(test, feature = "test-support"))]
pub mod fixtures;
mod raf;

/// How much of a file the three readers tell their format by.
const MAGIC_BYTES: u64 = 16;

/// The largest EXIF record that is read from a CR3: what kamadak-exif reads from a HEIF.
const MAX_RECORD_BYTES: u64 = 131_070;

/// Something that holds EXIF fields.
pub(super) trait Fields {
    /// The value of `tag` for the photo itself, not for its thumbnail.
    fn value(&self, tag: Tag) -> Option<&Value>;
}

impl Fields for Exif {
    fn value(&self, tag: Tag) -> Option<&Value> {
        self.get_field(tag, In::PRIMARY).map(|field| &field.value)
    }
}

/// The EXIF record of a file.
pub(super) enum Record {
    /// One record that describes the photo.
    Whole(Exif),
    /// The record of the preview inside a RAF. It describes the photo, but for its size.
    Preview(Exif),
    /// The records of a CR3.
    Split(Box<cr3::Records>),
    /// What a CRW states, which has no EXIF, as the EXIF fields that mean the same.
    Stated(Vec<(Tag, Value)>),
}

impl Fields for Record {
    fn value(&self, tag: Tag) -> Option<&Value> {
        match self {
            Self::Preview(_) if [Tag::PixelXDimension, Tag::PixelYDimension].contains(&tag) => None,
            Self::Whole(exif) | Self::Preview(exif) => exif.value(tag),
            Self::Split(records) => records.value(tag),
            Self::Stated(fields) => fields
                .iter()
                .find(|(stated, _)| *stated == tag)
                .map(|(_, value)| value),
        }
    }
}

impl Record {
    /// Read the record of the file `reader` is at the start of. `None` if it has none, or none
    /// that can be read.
    pub(super) fn read<R: BufRead + Seek>(reader: &mut R) -> Option<Self> {
        if let Ok(exif) = Reader::new().read_from_container(reader) {
            return Some(Self::Whole(exif));
        }
        let magic = read_up_to(reader, 0, MAGIC_BYTES)?;
        let (format, record) = if cr3::is_cr3(&magic) {
            (
                "cr3",
                cr3::read(reader).map(|records| Self::Split(Box::new(records))),
            )
        } else if crw::is_crw(&magic) {
            ("crw", crw::read(reader).map(Self::Stated))
        } else if raf::is_raf(&magic) {
            ("raf", raf::read(reader).map(Self::Preview))
        } else {
            return None;
        };
        tracing::debug!(format, found = record.is_some(), "exif: RAW container read");
        record
    }

    /// The record that holds the text of the photo, if it is EXIF.
    pub(super) fn main(&self) -> Option<&Exif> {
        match self {
            Self::Whole(exif) | Self::Preview(exif) => Some(exif),
            Self::Split(records) => records.main(),
            Self::Stated(_) => None,
        }
    }
}

/// The bytes at `offset`: `len` of them, or fewer where the file ends. The memory it takes follows
/// what the file holds.
fn read_up_to<R: Read + Seek>(reader: &mut R, offset: u64, len: u64) -> Option<Vec<u8>> {
    reader.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    reader.by_ref().take(len).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// The `len` bytes at `offset`, or `None` if the file ends before.
fn read_at<R: Read + Seek>(reader: &mut R, offset: u64, len: u64) -> Option<Vec<u8>> {
    read_up_to(reader, offset, len).filter(|bytes| bytes.len() as u64 == len)
}

/// The first `N` bytes at `offset`.
fn read_array<const N: usize, R: Read + Seek>(reader: &mut R, offset: u64) -> Option<[u8; N]> {
    read_at(reader, offset, N as u64)?.try_into().ok()
}

#[cfg(test)]
mod tests;
