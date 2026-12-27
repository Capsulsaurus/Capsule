//! Apple's Live Photo content identifier, read from a container's metadata in bounded memory.
//!
//! HEIC, HEIF, MOV and MP4 files are a sequence of boxes, each naming its length. The walk reads
//! box headers and seeks over what they enclose, so the photo or video itself is never read,
//! wherever the metadata stands: a camera often writes it after the media data. Only the boxes
//! that hold metadata are searched, at the top level and inside `moov`.
//!
//! The file is untrusted input. Two limits hold whatever its headers claim:
//! [`METADATA_LIMIT`] bounds the memory, and [`BOX_LIMIT`] the number of boxes visited.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

/// The most that is read, and held in memory, of one metadata box: 1 MiB. A real one is some
/// kilobytes, unless it carries artwork, which follows the key names.
const METADATA_LIMIT: u64 = 1024 * 1024;

/// The most box headers read from one file. A fragmented video has two for each fragment.
const BOX_LIMIT: usize = 4096;

/// The metadata key whose value is the identifier.
const MARKER: &[u8] = b"com.apple.quicktime.content.identifier";

/// How far after the key the value may start.
const FRAMING_LIMIT: usize = 32;

/// The shortest run of identifier characters taken for a value and not for framing.
const MIN_IDENTIFIER_LEN: usize = 8;

/// The content identifier in the container metadata of the file at `path`.
///
/// `None` if there is none, or if the file is not such a container or cannot be read. The file
/// is a candidate all the same, so a failed read costs the pairing and is logged.
pub(super) fn extract_content_identifier(path: &Path) -> Option<String> {
    match File::open(path).and_then(|mut file| read_content_identifier(&mut file)) {
        Ok(Search::Found(identifier)) => {
            tracing::trace!(
                path = %path.display(),
                "import scan: content identifier found in container metadata"
            );
            Some(identifier)
        }
        Ok(Search::Absent) => {
            tracing::trace!(
                path = %path.display(),
                "import scan: no content identifier in container metadata"
            );
            None
        }
        Ok(Search::GaveUp) => {
            tracing::debug!(
                path = %path.display(),
                limit = BOX_LIMIT,
                "import scan: box limit reached before a content identifier; not paired as a Live Photo"
            );
            None
        }
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "import scan: container metadata could not be read; not paired as a Live Photo"
            );
            None
        }
    }
}

/// What a walk over a file's boxes came to.
#[derive(Debug, PartialEq, Eq)]
enum Search {
    Found(String),
    /// The walk reached the end of the boxes.
    Absent,
    /// The walk stopped at [`BOX_LIMIT`], with boxes unvisited.
    GaveUp,
}

/// Walks the boxes of `reader` and searches each metadata box as it is met.
fn read_content_identifier<R: Read + Seek>(reader: &mut R) -> io::Result<Search> {
    let file_end = reader.seek(SeekFrom::End(0))?;
    let mut position = 0;
    // The end of the enclosing box: the file's, or `moov`'s while inside it.
    let mut moov_end = None;

    for _ in 0..BOX_LIMIT {
        let Some(found) = read_box_header(reader, position, moov_end.unwrap_or(file_end))? else {
            // No further box here. Inside `moov`, go on after it.
            match moov_end.take() {
                Some(end) => {
                    position = end;
                    continue;
                }
                None => return Ok(Search::Absent),
            }
        };
        match &found.kind {
            b"moov" if moov_end.is_none() => {
                moov_end = Some(found.end);
                position = found.payload;
                continue;
            }
            b"meta" | b"udta" | b"uuid" => {
                let payload_len = found.end - found.payload;
                let read_len = payload_len.min(METADATA_LIMIT);
                let mut metadata = Vec::with_capacity(read_len as usize);
                reader.seek(SeekFrom::Start(found.payload))?;
                reader.by_ref().take(read_len).read_to_end(&mut metadata)?;
                if let Some(identifier) = find_identifier(&metadata, payload_len > read_len) {
                    return Ok(Search::Found(identifier));
                }
            }
            _ => {}
        }
        position = found.end;
    }
    Ok(Search::GaveUp)
}

/// One box: its type, and where its payload starts and ends in the file.
struct BoxHeader {
    kind: [u8; 4],
    payload: u64,
    end: u64,
}

/// The header of the box at `position`, or `None` where no box fits before `limit`.
///
/// A box that claims to end after `limit` ends there, as in a file cut short.
fn read_box_header<R: Read + Seek>(
    reader: &mut R,
    position: u64,
    limit: u64,
) -> io::Result<Option<BoxHeader>> {
    reader.seek(SeekFrom::Start(position))?;
    let mut remaining = reader.by_ref().take(limit.saturating_sub(position));
    let (Some(size), Some(kind)) = (read_array(&mut remaining)?, read_array(&mut remaining)?)
    else {
        return Ok(None);
    };
    let (size, header_len) = match u32::from_be_bytes(size) {
        // The box runs to the end of what encloses it.
        0 => (limit - position, 8),
        // The length did not fit in 32 bits and follows in 64.
        1 => match read_array(&mut remaining)? {
            Some(size) => (u64::from_be_bytes(size), 16),
            None => return Ok(None),
        },
        size => (u64::from(size), 8),
    };
    if size < header_len {
        return Ok(None);
    }
    Ok(Some(BoxHeader {
        kind,
        payload: position + header_len,
        end: position.saturating_add(size).min(limit),
    }))
}

/// The next `N` bytes, or `None` where the reader ends before them.
fn read_array<const N: usize>(reader: &mut impl Read) -> io::Result<Option<[u8; N]>> {
    let mut bytes = [0; N];
    match reader.read_exact(&mut bytes) {
        Ok(()) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(error),
    }
}

/// The run of identifier characters (a UUID's: letters, digits and hyphens) that follows
/// [`MARKER`] in `metadata`.
///
/// `cut` says that the box goes on after `metadata`. A run that reaches the end is then only
/// the start of an identifier, and is not one.
fn find_identifier(metadata: &[u8], cut: bool) -> Option<String> {
    let marker = metadata.windows(MARKER.len()).position(|w| w == MARKER)?;
    let after = &metadata[marker + MARKER.len()..];
    let in_identifier = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'-';

    (0..FRAMING_LIMIT.min(after.len())).find_map(|start| {
        let value = &after[start..];
        let len = value.iter().position(|byte| !in_identifier(byte));
        if len.is_none() && cut {
            return None;
        }
        let value = &value[..len.unwrap_or(value.len())];
        (value.len() >= MIN_IDENTIFIER_LEN).then(|| String::from_utf8_lossy(value).into_owned())
    })
}

#[cfg(test)]
mod tests;
