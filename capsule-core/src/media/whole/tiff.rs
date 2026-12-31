//! Whether the pictures of a DNG are in its file.
//!
//! Only what a reader needs is looked at: the directories of the pictures, and where the main picture
//! lies. Never maker notes or private tags. A RAW of another kind is given a note at most, because
//! cameras write counts into them that are wrong.

use std::io::{self, ErrorKind, Read, Seek, SeekFrom};

use super::{Damage, Judgement, Note};

const NEW_SUBFILE_TYPE: u16 = 0x00FE;
const STRIP_OFFSETS: u16 = 0x0111;
const STRIP_BYTE_COUNTS: u16 = 0x0117;
const TILE_OFFSETS: u16 = 0x0144;
const TILE_BYTE_COUNTS: u16 = 0x0145;
const SUB_IFDS: u16 = 0x014A;
const DNG_VERSION: u16 = 0xC612;

/// How many directories are looked at. A DNG has a handful.
const MAX_DIRECTORIES: usize = 64;
/// By how much a part of a picture may reach past the end of the file for nothing but a wrong count,
/// as one that was rounded up to a block.
const ROUNDED: u64 = 4096;
/// How many strips or tiles of a picture are looked at. A file with more is not judged.
const MAX_PARTS: u32 = 1 << 20;
/// How many numbers are read of one file.
const MAX_NUMBERS: u32 = 4 * MAX_PARTS;

struct Tiff<'a, R> {
    file: &'a mut R,
    len: u64,
    little: bool,
    /// How many more numbers are read. The lists of a small file could be one and the same.
    numbers_left: u32,
}

/// An entry of a directory.
#[derive(Clone, Copy)]
struct Entry {
    tag: u16,
    kind: u16,
    count: u32,
    /// Where its value is.
    at: u64,
}

/// What a directory says of its picture.
#[derive(Default)]
struct Directory {
    is_dng: bool,
    /// Whether it is the main picture and no smaller copy, by what it says.
    is_main: bool,
    /// How far its picture reaches past the end of the file.
    past: u64,
    /// Whether it says where its picture is.
    has_picture: bool,
    /// Whether something in it was not looked at, because there is too much of it or it is odd.
    is_passed_over: bool,
    children: Vec<u64>,
    next: u64,
}

impl<R: Read + Seek> Tiff<'_, R> {
    /// The bytes at `at`, or `None` when the file has not as many there.
    fn bytes<const N: usize>(&mut self, at: u64) -> io::Result<Option<[u8; N]>> {
        let mut bytes = [0; N];
        self.file.seek(SeekFrom::Start(at))?;
        match self.file.read_exact(&mut bytes) {
            Ok(()) => Ok(Some(bytes)),
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn short(&self, bytes: [u8; 2]) -> u16 {
        if self.little {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        }
    }

    fn long(&self, bytes: [u8; 4]) -> u32 {
        if self.little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        }
    }

    /// The numbers of `entry`, or `None` when it has none or they are not in the file.
    fn numbers(&mut self, entry: Entry) -> io::Result<Option<Vec<u64>>> {
        let width = match entry.kind {
            3 => 2_usize,
            4 | 13 => 4,
            _ => return Ok(None),
        };
        if entry.count > MAX_PARTS.min(self.numbers_left) {
            return Ok(None);
        }
        let size = entry.count as usize * width;
        if entry.at.saturating_add(size as u64) > self.len {
            return Ok(None);
        }
        self.numbers_left -= entry.count;
        let mut raw = vec![0; size];
        self.file.seek(SeekFrom::Start(entry.at))?;
        self.file.read_exact(&mut raw)?;
        let numbers = raw.chunks_exact(width).map(|raw| match raw {
            [a, b] => u64::from(self.short([*a, *b])),
            [a, b, c, d] => u64::from(self.long([*a, *b, *c, *d])),
            _ => 0,
        });
        Ok(Some(numbers.collect()))
    }

    /// The directory at `at`, or `None` when it is not whole in the file.
    fn directory(&mut self, at: u64) -> io::Result<Option<Directory>> {
        let Some(count) = self.bytes(at)? else {
            return Ok(None);
        };
        let count = u64::from(self.short(count));
        if at + 2 + count * 12 > self.len {
            return Ok(None);
        }
        // At once, because a source may be on a network share.
        let mut table = vec![0; count as usize * 12];
        self.file.read_exact(&mut table)?;
        let mut found = Directory::default();
        // The first of each. A second one is a mistake.
        let mut tags: [Option<Entry>; 4] = [None; 4];
        for (raw, place) in table.as_chunks::<12>().0.iter().zip((at + 2..).step_by(12)) {
            let mut entry = Entry {
                tag: self.short([raw[0], raw[1]]),
                kind: self.short([raw[2], raw[3]]),
                count: self.long([raw[4], raw[5], raw[6], raw[7]]),
                at: place + 8,
            };
            let width = if entry.kind == 3 { 2 } else { 4 };
            if u64::from(entry.count) * width > 4 {
                entry.at = u64::from(self.long([raw[8], raw[9], raw[10], raw[11]]));
            }
            let of = match entry.tag {
                DNG_VERSION => {
                    found.is_dng = true;
                    continue;
                }
                NEW_SUBFILE_TYPE => 0,
                SUB_IFDS => 1,
                STRIP_OFFSETS | TILE_OFFSETS => 2,
                STRIP_BYTE_COUNTS | TILE_BYTE_COUNTS => 3,
                _ => continue,
            };
            tags[of].get_or_insert(entry);
        }
        let [kind, children, offsets, sizes] = tags;
        if let Some(kind) = kind.filter(|kind| kind.count == 1) {
            found.is_main = self.numbers(kind)?.is_some_and(|kind| kind == [0]);
        }
        if let Some(children) = children {
            let list = if children.count as usize <= MAX_DIRECTORIES {
                self.numbers(children)?
            } else {
                None
            };
            found.is_passed_over = list.is_none();
            found.children = list.unwrap_or_default();
        }
        // Where only one of the two is there, it does not say how much of the picture there is.
        found.is_passed_over |= offsets.is_some() != sizes.is_some();
        if let (Some(offsets), Some(sizes)) = (offsets, sizes) {
            found.has_picture = true;
            match self.past(offsets, sizes)? {
                Some(past) => found.past = past,
                None => found.is_passed_over = true,
            }
        }
        let next = self.bytes(at + 2 + count * 12)?;
        found.next = next.map_or(0, |next| u64::from(self.long(next)));
        Ok(Some(found))
    }

    /// How far the parts of a picture reach past the end of the file. `None` when their lists are in
    /// it and are not read.
    fn past(&mut self, offsets: Entry, sizes: Entry) -> io::Result<Option<u64>> {
        let lists = (self.numbers(offsets)?, self.numbers(sizes)?);
        let (Some(offsets), Some(sizes)) = lists else {
            // Lists behind the end of the file are lost with it.
            let end = |entry: Entry| entry.at.saturating_add(u64::from(entry.count));
            let past = end(offsets).max(end(sizes)).saturating_sub(self.len);
            return Ok(Some(past).filter(|past| *past > 0));
        };
        let parts = offsets.into_iter().zip(sizes);
        // A part of no size is one that was left out on purpose.
        let ends = parts
            .filter(|(_, size)| *size > 0)
            .map(|(at, size)| at + size);
        Ok(Some(ends.max().unwrap_or(0).saturating_sub(self.len)))
    }
}

/// Judge the TIFF `file` of `len` bytes. `named_dng` is whether its name is that of a DNG.
pub(super) fn judge(
    file: &mut (impl Read + Seek),
    len: u64,
    named_dng: bool,
) -> io::Result<Judgement> {
    let mut tiff = Tiff {
        file,
        len,
        little: true,
        numbers_left: MAX_NUMBERS,
    };
    let Some(header) = tiff.bytes::<8>(0)? else {
        let missing = None;
        return Ok(Judgement::Damaged(Damage::CutShort { missing }));
    };
    tiff.little = header[0] == b'I';
    let first = u64::from(tiff.long([header[4], header[5], header[6], header[7]]));
    let cut = |sure: bool, missing: u64| {
        if sure {
            let missing = Some(missing).filter(|missing| *missing > 0);
            Judgement::Damaged(Damage::CutShort { missing })
        } else {
            Judgement::Noted(Note::PointsOutside)
        }
    };
    let Some(root) = tiff.directory(first)? else {
        return Ok(cut(named_dng, (first + 2).saturating_sub(len)));
    };
    let is_dng = root.is_dng;
    let mut seen = vec![first];
    let mut waiting = vec![root];
    // Whether a main picture was found, how far one reaches past the end, and whether anything else
    // leads out of the file.
    let (mut found, mut past, mut odd, mut lost) = (false, 0, false, 0);
    let (mut has_picture, mut is_passed_over) = (false, false);
    while let Some(directory) = waiting.pop() {
        if directory.is_main {
            found = true;
            past = past.max(directory.past);
        }
        odd |= directory.past > 0;
        has_picture |= directory.has_picture;
        is_passed_over |= directory.is_passed_over;
        for child in directory.children {
            if seen.contains(&child) {
                continue;
            }
            if seen.len() >= MAX_DIRECTORIES {
                is_passed_over = true;
                continue;
            }
            seen.push(child);
            match tiff.directory(child)? {
                Some(child) => waiting.push(child),
                None => lost = lost.max((child + 2).saturating_sub(len).max(1)),
            }
        }
        // The next picture of the same level. Where that leads nowhere is no matter.
        if directory.next > 0 && !seen.contains(&directory.next) {
            if seen.len() >= MAX_DIRECTORIES {
                is_passed_over = true;
                continue;
            }
            seen.push(directory.next);
            match tiff.directory(directory.next)? {
                Some(next) => waiting.push(next),
                None => odd = true,
            }
        }
    }
    Ok(if past > ROUNDED {
        cut(is_dng, past)
    } else if lost > 0 {
        cut(is_dng && !found, lost)
    } else if odd {
        cut(false, 0)
    } else if is_passed_over || !has_picture {
        Judgement::NotChecked
    } else {
        Judgement::Sound
    })
}
