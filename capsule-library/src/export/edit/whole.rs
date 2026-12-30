//! Whether a picture is written to its end, as far as its own structure says.
//!
//! A program can write a file slowly, over a network too, and stop for a moment in between. That a
//! file did not change for a while is therefore not enough where the format says more.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

/// The most values of one TIFF entry that are looked at.
const MOST_STRIPS: u64 = 1_000_000;

/// Whether the picture at `path` has its end. An empty file has none. One of a format that is not
/// looked into, or that is damaged in another way, counts as whole: it is not this program's to
/// judge.
///
/// # Errors
///
/// The file could not be read.
pub(super) fn is_whole(path: &Path) -> io::Result<bool> {
    let mut file = BufReader::with_capacity(64 * 1024, File::open(path)?);
    let size = file.get_ref().metadata()?.len();
    let mut head = Vec::new();
    file.by_ref().take(8).read_to_end(&mut head)?;
    let judged = match head.as_slice() {
        [] => return Ok(false),
        [0xFF, 0xD8, ..] => {
            file.seek(SeekFrom::Start(2))?;
            jpeg(&mut file)
        }
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'] => png(&mut file, size),
        [b'I', b'I', 42, 0, ..] => tiff(&mut file, size, u32::from_le_bytes, u16::from_le_bytes),
        [b'M', b'M', 0, 42, ..] => tiff(&mut file, size, u32::from_be_bytes, u16::from_be_bytes),
        _ => return Ok(true),
    };
    match judged {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        judged => judged,
    }
}

fn bytes<const N: usize>(from: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    from.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Go from marker to marker to the end of the image. Within the picture data a marker is an `FF`
/// that no `00` and no restart number follows.
fn jpeg(file: &mut BufReader<File>) -> io::Result<bool> {
    const END: u8 = 0xD9;
    const SCAN: u8 = 0xDA;

    let mut in_scan = false;
    loop {
        let [byte] = bytes(file)?;
        if byte != 0xFF {
            if in_scan {
                continue;
            }
            // Not where a marker should be.
            return Ok(true);
        }
        let mut marker = 0xFF;
        while marker == 0xFF {
            [marker] = bytes(file)?;
        }
        match marker {
            END => return Ok(true),
            0x00 | 0x01 | 0xD0..=0xD7 => {}
            _ => {
                let length = u16::from_be_bytes(bytes(file)?);
                let left = u64::from(length).saturating_sub(2);
                if io::copy(&mut file.by_ref().take(left), &mut io::sink())? < left {
                    return Ok(false);
                }
                in_scan = marker == SCAN;
            }
        }
    }
}

fn png(file: &mut BufReader<File>, size: u64) -> io::Result<bool> {
    loop {
        let length = u32::from_be_bytes(bytes(file)?);
        let kind: [u8; 4] = bytes(file)?;
        let end = file.stream_position()? + u64::from(length) + 4;
        if end > size {
            return Ok(false);
        }
        if &kind == b"IEND" {
            return Ok(true);
        }
        file.seek(SeekFrom::Start(end))?;
    }
}

/// Whether the first directory is there, and every strip or tile that it names.
fn tiff(
    file: &mut BufReader<File>,
    size: u64,
    long: fn([u8; 4]) -> u32,
    short: fn([u8; 2]) -> u16,
) -> io::Result<bool> {
    file.seek(SeekFrom::Start(4))?;
    let directory = u64::from(long(bytes(file)?));
    if directory == 0 {
        // Its writer fills this in last.
        return Ok(false);
    }
    file.seek(SeekFrom::Start(directory))?;
    let entries = short(bytes(file)?);
    let (mut offsets, mut lengths) = (None, None);
    for _ in 0..entries {
        let entry: [u8; 12] = bytes(file)?;
        let tag = short([entry[0], entry[1]]);
        let is_short = short([entry[2], entry[3]]) == 3;
        let count = u64::from(long([entry[4], entry[5], entry[6], entry[7]]));
        let value = [entry[8], entry[9], entry[10], entry[11]];
        match tag {
            273 | 324 => offsets = Some((is_short, count, value)),
            279 | 325 => lengths = Some((is_short, count, value)),
            _ => {}
        }
    }
    let (Some(offsets), Some(lengths)) = (offsets, lengths) else {
        return Ok(true);
    };
    let mut read = |(is_short, count, value): (bool, u64, [u8; 4])| -> io::Result<Vec<u64>> {
        let width = if is_short { 2 } else { 4 };
        let count = count.min(MOST_STRIPS);
        let mut held = value.to_vec();
        if count * width > 4 {
            file.seek(SeekFrom::Start(u64::from(long(value))))?;
            held.clear();
            file.by_ref().take(count * width).read_to_end(&mut held)?;
            if held.len() as u64 != count * width {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        let values = held.chunks_exact(if is_short { 2 } else { 4 });
        let value = |part: &[u8]| match *part {
            [a, b] => u64::from(short([a, b])),
            [a, b, c, d] => u64::from(long([a, b, c, d])),
            _ => 0,
        };
        Ok(values
            .map(value)
            .take(usize::try_from(count).unwrap_or(usize::MAX))
            .collect())
    };
    let (offsets, lengths) = (read(offsets)?, read(lengths)?);
    Ok(offsets
        .iter()
        .zip(&lengths)
        .all(|(offset, length)| offset + length <= size))
}

#[cfg(test)]
mod tests;
