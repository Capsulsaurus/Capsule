//! The boxes of an ISO-BMFF file (HEIC, MP4, MOV), as its bytes go by.
//!
//! The size of a box alone does not prove that a file is cut short, because some writers leave a wrong
//! one. The index decides where it can be read: it says where the last frame of each track, or each
//! part of the main picture, ends.

use std::collections::HashSet;

use super::{Damage, Judgement, Note};

/// The largest index that is held. That of a video of a day is smaller.
const MAX_INDEX: u64 = 64 * 1024 * 1024;

/// The boxes that a file can start with.
const FIRST: [&[u8; 4]; 9] = [
    b"ftyp", b"moov", b"mdat", b"wide", b"free", b"skip", b"pnot", b"styp", b"uuid",
];

#[derive(Debug, Clone)]
enum State {
    /// In the header of a box, of which these bytes are known.
    Header(Vec<u8>),
    /// This many bytes before the end of a box, whose content is held or not.
    Within { left: u64, held: bool },
    /// In a box that goes to the end of the file.
    ToTheEnd,
    /// After the last box, which ended here. What follows is none.
    After(u64),
}

/// Follows the boxes of the top level.
#[derive(Debug, Clone)]
pub(super) struct Boxes {
    state: State,
    at: u64,
    first: bool,
    moov: Option<Vec<u8>>,
    meta: Option<Vec<u8>>,
    has_moov: bool,
    has_meta: bool,
    has_data: bool,
    is_image: bool,
    /// Whether its first brand is that of a format that is not judged.
    is_other: bool,
    in_fragments: bool,
    /// The box the reader is in.
    kind: [u8; 4],
    held: Vec<u8>,
}

impl Default for Boxes {
    fn default() -> Self {
        Self {
            state: State::Header(Vec::new()),
            at: 0,
            first: true,
            moov: None,
            meta: None,
            has_moov: false,
            has_meta: false,
            has_data: false,
            is_image: false,
            is_other: false,
            in_fragments: false,
            kind: [0; 4],
            held: Vec::new(),
        }
    }
}

/// What the index of a file says of its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Index {
    /// What it names ends here.
    EndsAt(u64),
    /// It does not say.
    Unknown,
}

impl Boxes {
    /// Whether a file that begins with `start` is one of boxes.
    pub(super) fn starts(start: &[u8]) -> bool {
        start
            .get(4..8)
            .is_some_and(|kind| FIRST.iter().any(|first| first[..] == *kind))
            // A box of no known length can only be the last one.
            && start[..4] != [0; 4]
    }

    pub(super) fn see(&mut self, bytes: &[u8]) {
        let mut rest = bytes;
        while !rest.is_empty() {
            let passed = match &mut self.state {
                State::ToTheEnd | State::After(_) => {
                    self.at += rest.len() as u64;
                    return;
                }
                State::Header(header) => {
                    let wide = header.len() >= 4 && header[..4] == [0, 0, 0, 1];
                    let wanted = if wide { 16 } else { 8 };
                    let passed = (wanted - header.len()).min(rest.len());
                    header.extend_from_slice(&rest[..passed]);
                    let whole = header.len() == wanted && (wide || header[..4] != [0, 0, 0, 1]);
                    let header = whole.then(|| std::mem::take(header));
                    self.at += passed as u64;
                    if let Some(header) = header {
                        self.enter(&header);
                    }
                    rest = &rest[passed..];
                    continue;
                }
                State::Within { left, held } => {
                    let passed = usize::try_from(*left).unwrap_or(usize::MAX).min(rest.len());
                    if *held {
                        self.held.extend_from_slice(&rest[..passed]);
                    }
                    *left -= passed as u64;
                    let over = *left == 0;
                    self.at += passed as u64;
                    if over {
                        self.leave();
                    }
                    passed
                }
            };
            rest = &rest[passed..];
        }
    }

    /// Enter the box whose `header` has been read.
    fn enter(&mut self, header: &[u8]) {
        let start = self.at - header.len() as u64;
        let kind: [u8; 4] = header[4..8].try_into().expect("a header has a type");
        let size = u64::from(u32::from_be_bytes(
            header[..4].try_into().expect("a header has a size"),
        ));
        let size = match header.get(8..16) {
            Some(wide) => u64::from_be_bytes(wide.try_into().expect("a wide size has 8 bytes")),
            None => size,
        };
        let is_box = kind
            .iter()
            .all(|byte| byte.is_ascii_graphic() || *byte == b' ' || *byte == 0xA9);
        if !is_box || (size != 0 && size < header.len() as u64) {
            self.state = State::After(start);
            return;
        }
        self.kind = kind;
        self.has_moov |= &kind == b"moov";
        self.has_meta |= &kind == b"meta";
        self.has_data |= &kind == b"mdat";
        self.in_fragments |= matches!(&kind, b"moof" | b"styp" | b"sidx");
        if size == 0 {
            self.state = State::ToTheEnd;
            return;
        }
        let left = size - header.len() as u64;
        let wanted = match &kind {
            b"moov" => self.moov.is_none(),
            b"meta" => self.meta.is_none(),
            b"ftyp" => self.first,
            _ => false,
        };
        self.first = false;
        self.held.clear();
        self.state = State::Within {
            left,
            held: wanted && left <= MAX_INDEX,
        };
        if left == 0 {
            self.leave();
        }
    }

    /// Leave the box the reader is in.
    fn leave(&mut self) {
        if let State::Within { held: true, .. } = self.state {
            let content = std::mem::take(&mut self.held);
            match &self.kind {
                b"moov" => self.moov = Some(content),
                b"meta" => self.meta = Some(content),
                b"ftyp" => {
                    self.is_image = matches!(
                        content.get(..4),
                        Some(
                            b"heic"
                                | b"heix"
                                | b"heim"
                                | b"heis"
                                | b"hevc"
                                | b"hevx"
                                | b"mif1"
                                | b"msf1"
                        )
                    );
                    self.is_other = matches!(content.get(..4), Some(b"crx " | b"avif" | b"avis"));
                }
                _ => {}
            }
        }
        self.state = State::Header(Vec::new());
    }

    /// Where the file has to reach at least, by its index.
    fn index(&self) -> Index {
        let pictures = self.meta.as_deref().map(picture_end);
        let frames = self.moov.as_deref().map(movie_end);
        if self.is_image && pictures.is_some() {
            pictures
        } else {
            frames
        }
        .unwrap_or(Index::Unknown)
    }

    pub(super) fn judge(&self, len: u64) -> Judgement {
        if self.is_other {
            return Judgement::NotChecked;
        }
        let indexed = if self.is_image {
            self.has_meta || self.has_moov
        } else {
            self.has_moov
        };
        let index = self.index();
        if let Index::EndsAt(end) = index
            && end > len
        {
            let missing = Some(end - len);
            return Judgement::Damaged(Damage::CutShort { missing });
        }
        let is_followed_by_more = match &self.state {
            State::After(_) => true,
            State::Header(header) => !header.is_empty(),
            _ => false,
        };
        match &self.state {
            State::Within { left, .. } => {
                let held = match &self.kind {
                    b"moov" => self.moov.is_some(),
                    b"meta" => self.meta.is_some() || !self.is_image,
                    _ => true,
                };
                if !held {
                    let missing = Some(*left);
                    Judgement::Damaged(Damage::CutShort { missing })
                } else if indexed {
                    Judgement::Noted(Note::PointsOutside)
                } else {
                    self.without_index()
                }
            }
            State::Header(_) | State::ToTheEnd if !indexed && !is_followed_by_more => {
                self.without_index()
            }
            // The index may be missing behind what follows, or does not say where the data ends.
            _ if index == Index::Unknown => Judgement::NotChecked,
            State::After(end) => Judgement::Noted(Note::BytesAfterEnd { end: *end }),
            State::Header(header) if is_followed_by_more => {
                let end = self.at - header.len() as u64;
                Judgement::Noted(Note::BytesAfterEnd { end })
            }
            State::Header(_) | State::ToTheEnd => Judgement::Sound,
        }
    }

    /// A file that has no index. A part of a stream never has one, and one with nothing but an odd
    /// box is not judged.
    fn without_index(&self) -> Judgement {
        if self.is_image {
            Judgement::Damaged(Damage::NoIndex)
        } else if self.in_fragments || self.has_meta || !self.has_data {
            Judgement::NotChecked
        } else {
            Judgement::Damaged(Damage::Unfinished)
        }
    }
}

/// The boxes in `bytes`: the type and the content of each, up to the first that is malformed.
fn within(bytes: &[u8]) -> impl Iterator<Item = (&[u8; 4], &[u8])> {
    let mut rest = bytes;
    std::iter::from_fn(move || {
        let size = u32::from_be_bytes(*rest.first_chunk()?);
        let kind = rest.get(4..)?.first_chunk::<4>()?;
        let (header, size) = match size {
            0 => (8, rest.len()),
            1 => (
                16,
                usize::try_from(u64::from_be_bytes(*rest.get(8..)?.first_chunk()?)).ok()?,
            ),
            size => (8, size as usize),
        };
        let content = rest.get(header..size)?;
        rest = &rest[size..];
        Some((kind, content))
    })
}

fn find<'a>(bytes: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    path.iter().try_fold(bytes, |bytes, wanted| {
        within(bytes)
            .find(|(kind, _)| kind == wanted)
            .map(|(_, content)| content)
    })
}

/// Reads big-endian numbers one after the other.
struct Numbers<'a>(&'a [u8]);

impl Numbers<'_> {
    /// A number of `width` bytes, of which none is zero.
    fn next(&mut self, width: usize) -> Option<u64> {
        let (now, later) = self.0.split_at_checked(width)?;
        self.0 = later;
        Some(now.iter().fold(0, |sum, byte| sum << 8 | u64::from(*byte)))
    }
}

/// Where the last frame of any track of the `moov` box ends.
fn movie_end(moov: &[u8]) -> Index {
    let tracks = within(moov).filter(|(kind, _)| *kind == b"trak");
    let ends = tracks.filter_map(|(_, track)| track_end(track));
    ends.max().map_or(Index::Unknown, Index::EndsAt)
}

/// Where the last chunk of a track ends, if its frames are in this file and it can be told.
fn track_end(track: &[u8]) -> Option<u64> {
    let info = find(track, &[b"mdia", b"minf"])?;
    let places = find(info, &[b"dinf", b"dref"])?.get(8..)?;
    // The first flag says that the frames are in this same file.
    if !within(places).all(|(_, place)| place.get(3).is_some_and(|flags| flags & 1 == 1)) {
        return None;
    }
    let table = find(info, &[b"stbl"])?;
    let (offsets, width) = match find(table, &[b"stco"]) {
        Some(offsets) => (offsets, 4),
        None => (find(table, &[b"co64"])?, 8),
    };
    let count = u32::from_be_bytes(*offsets.get(4..)?.first_chunk()?);
    let list = offsets.get(8..)?;
    if count == 0 || list.len() / width < count as usize {
        return None;
    }
    let mut chunks = list.chunks_exact(width).take(count as usize);
    let offset = chunks
        .clone()
        .filter_map(|chunk| Numbers(chunk).next(width))
        .max()?;
    let is_last = Numbers(chunks.next_back()?).next(width)? == offset;
    // Of a chunk that is not the last of the list only its start is looked at.
    let size = is_last
        .then(|| last_chunk_size(table, u64::from(count)))
        .flatten();
    Some(offset.saturating_add(size.unwrap_or(1)))
}

/// The size of the last of the `chunks` chunks of the sample table `table`.
///
/// A writer may give the last chunk as many frames as the others and end the list of frames before.
/// So it has only those that the chunks before it leave. A table with frames that are in no chunk says
/// nothing.
fn last_chunk_size(table: &[u8], chunks: u64) -> Option<u64> {
    let runs = find(table, &[b"stsc"])?;
    let count = u32::from_be_bytes(*runs.get(4..)?.first_chunk()?) as usize;
    let runs = runs.get(8..)?.as_chunks::<12>().0.get(..count)?;
    let run = |run: &[u8; 12]| {
        let mut numbers = Numbers(run);
        Some((numbers.next(4)?, numbers.next(4)?))
    };
    let (mut before, mut in_chunk, mut at) = (0_u64, 0, 1);
    for (first, frames) in runs.iter().filter_map(run) {
        if first < at || first > chunks || (at == 1 && in_chunk == 0 && first != 1) {
            return None;
        }
        before = before.checked_add((first - at).checked_mul(in_chunk)?)?;
        (at, in_chunk) = (first, frames);
    }
    before = before.checked_add((chunks - at).checked_mul(in_chunk)?)?;
    let sizes = find(table, &[b"stsz"])?;
    let mut numbers = Numbers(sizes.get(4..)?);
    let (each, count) = (numbers.next(4)?, numbers.next(4)?);
    if each > 0 {
        // Of sound, QuickTime writes a size here that is not always the one in the file.
        return None;
    }
    let left = count.checked_sub(before)?;
    if left > in_chunk {
        return None;
    }
    let list = numbers
        .0
        .get(..usize::try_from(count).ok()?.checked_mul(4)?)?;
    let last = list.rchunks_exact(4).take(usize::try_from(left).ok()?);
    Some(last.filter_map(|size| Numbers(size).next(4)).sum())
}

/// Where the last part of the main picture of the `meta` box ends.
fn picture_end(meta: &[u8]) -> Index {
    // A `meta` box starts with its version, but for that of QuickTime.
    let Some(boxes) = meta.get(4..) else {
        return Index::Unknown;
    };
    let main = find(boxes, &[b"pitm"]).and_then(|content| {
        let width = if content.first()? == &0 { 2 } else { 4 };
        Numbers(content.get(4..)?).next(width)
    });
    let (Some(main), Some(places)) = (main, find(boxes, &[b"iloc"])) else {
        return Index::Unknown;
    };
    let mut wanted = find(boxes, &[b"iref"])
        .and_then(|references| tiles_of(references, main))
        .unwrap_or_default();
    wanted.insert(main);
    items_end(places, &wanted).map_or(Index::Unknown, Index::EndsAt)
}

/// The pictures that `main` is put together from.
fn tiles_of(references: &[u8], main: u64) -> Option<HashSet<u64>> {
    let width = if references.first()? == &0 { 2 } else { 4 };
    let from = within(references.get(4..)?).filter(|(kind, _)| *kind == b"dimg");
    for (_, reference) in from {
        let mut numbers = Numbers(reference);
        if numbers.next(width)? == main {
            let count = numbers.next(2)?;
            return (0..count).map(|_| numbers.next(width)).collect();
        }
    }
    None
}

/// Where the last byte of the items `wanted` is, by the `iloc` box `places`.
fn items_end(places: &[u8], wanted: &HashSet<u64>) -> Option<u64> {
    let version = *places.first()?;
    let mut numbers = Numbers(places.get(4..)?);
    let (sizes, more) = (numbers.next(1)?, numbers.next(1)?);
    let (offset_width, length_width) = ((sizes >> 4) as usize, (sizes & 15) as usize);
    let (base_width, index_width) = ((more >> 4) as usize, (more & 15) as usize);
    if offset_width + length_width == 0 {
        // It says nothing, and could say so without end.
        return None;
    }
    let id_width = if version < 2 { 2 } else { 4 };
    let count = numbers.next(id_width)?;
    let mut end = None;
    for _ in 0..count {
        let item = numbers.next(id_width)?;
        let method = if version == 0 {
            0
        } else {
            numbers.next(2)? & 15
        };
        let elsewhere = numbers.next(2)? != 0;
        let base = numbers.next(base_width)?;
        for _ in 0..numbers.next(2)? {
            if version > 0 {
                numbers.next(index_width)?;
            }
            let offset = numbers.next(offset_width)?;
            let length = numbers.next(length_width)?;
            if method == 0 && !elsewhere && wanted.contains(&item) {
                let at = base.saturating_add(offset).saturating_add(length);
                end = end.max(Some(at));
            }
        }
    }
    end
}
