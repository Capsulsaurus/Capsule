//! Whether a photo or video is whole, by what its container proves (SSoT: import/pipeline § Damaged
//! Files).
//!
//! [`Passing`] looks at the bytes of a file as they go by, so that a file is read once. What a JPEG
//! and an ISO-BMFF file (HEIC, MP4, MOV) say of themselves shows in passing. The directories of a DNG
//! may be anywhere, so [`Passed::judge`] reads them from the file afterwards, a few small reads.
//!
//! **A sound file is never called damaged.** A decoder that fails proves nothing, and what cannot be
//! told, or is odd in some sound files too, is a [`Note`] at most.

mod bmff;
mod jpeg;
mod tiff;

use std::fmt;
use std::io::{self, Read, Seek};

use self::bmff::Boxes;
use self::jpeg::Segments;
use super::{Decoder, MediaError, StillFormat};
use crate::crypto::hash::{Hash32, Sha256Hasher};
use crate::import::group::is_video;

/// How much of the start of a file [`Passed::head`] is the hash of.
pub const HEAD: u64 = 4 * 1024;

/// How much of the start is held to tell the format by.
const START: usize = 64;

/// What proves that a file is damaged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    /// The file ends before its container does. `missing` is by how many bytes, where it says so.
    CutShort {
        /// How many bytes are missing at least.
        missing: Option<u64>,
    },
    /// A video without the index that a recording gets when it ends.
    Unfinished,
    /// A HEIC without the index of its pictures.
    NoIndex,
    /// Its first [`HEAD`] bytes are zero, and others follow.
    BlankStart,
    /// The same bytes twice, one after the other. Each is `half` bytes.
    WrittenTwice {
        /// The length of the first.
        half: u64,
    },
}

impl fmt::Display for Damage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CutShort {
                missing: Some(missing),
            } => {
                write!(
                    f,
                    "cut short: at least {missing} bytes are missing at its end"
                )
            }
            Self::CutShort { missing: None } => {
                f.write_str("cut short: it ends inside its picture")
            }
            Self::Unfinished => f.write_str(
                "it has no index: the recording or its copy was cut off; it may be recoverable, so \
                 keep this file",
            ),
            Self::NoIndex => f.write_str("the index of its pictures is missing"),
            Self::BlankStart => f.write_str("its start is lost: there are only zero bytes"),
            Self::WrittenTwice { half } => {
                write!(
                    f,
                    "written twice: its first {half} bytes come a second time, and they may be a whole \
                     photo or video"
                )
            }
        }
    }
}

impl Damage {
    /// Whether `text`, a reason that was written down, is that of a damage.
    #[must_use]
    pub fn is_told_by(text: &str) -> bool {
        [
            "cut short: ",
            "it has no index: ",
            "the index of its pictures is missing",
            "its start is lost: ",
            "written twice: ",
        ]
        .iter()
        .any(|start| text.starts_with(start))
    }
}

/// What is odd in a file that may be sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Note {
    /// There are bytes after its end, as a phone or a camera writes them.
    BytesAfterEnd {
        /// Where it ends.
        end: u64,
    },
    /// An offset in it leads out of the file, which some sound files have.
    PointsOutside,
    /// The marker that ends a JPEG is missing. Whether its picture is whole takes a decoder
    /// ([`Judgement::settle`]).
    NoEndMarker,
    /// A marker in a JPEG cannot stand where it is, so that its end was not found. Some viewers show
    /// most of such a picture.
    OddMarker,
    /// It starts like no photo or video that is known, and its name is that of one.
    UnknownStart,
}

impl fmt::Display for Note {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BytesAfterEnd { end } => write!(f, "it has bytes after its end, at {end}"),
            Self::PointsOutside => {
                f.write_str("it names data outside the file, as some sound files do")
            }
            Self::NoEndMarker => {
                f.write_str("its end marker is missing, and nothing says that data is")
            }
            Self::OddMarker => {
                f.write_str("a marker in it is out of place, and nothing says that data is missing")
            }
            Self::UnknownStart => f.write_str("it does not start like a photo or video"),
        }
    }
}

/// What a file turned out to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judgement {
    /// It was looked at, and nothing speaks against it.
    Sound,
    /// It is of a kind that is not looked at, or could not be followed, so nothing is known of it.
    NotChecked,
    /// It is odd, and may be sound.
    Noted(Note),
    /// It is damaged.
    Damaged(Damage),
}

/// The answers to whether a file is whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// It was looked at, and nothing speaks against it.
    Sound,
    /// Its kind is not looked at, or it could not be followed.
    NotChecked,
    /// It is odd, and nothing proves that it is damaged.
    CannotTell,
    /// Its container proves that it is damaged.
    Damaged,
}

impl Judgement {
    /// The answer, without its reason. Bytes after the end are usual, so they leave a file sound.
    #[must_use]
    pub const fn verdict(&self) -> Verdict {
        match self {
            Self::Sound | Self::Noted(Note::BytesAfterEnd { .. }) => Verdict::Sound,
            Self::NotChecked => Verdict::NotChecked,
            Self::Noted(_) => Verdict::CannotTell,
            Self::Damaged(_) => Verdict::Damaged,
        }
    }

    /// Whether [`settle`](Self::settle) may say more, for which it takes the whole file.
    #[must_use]
    pub const fn needs_a_decoder(&self) -> bool {
        matches!(self, Self::Noted(Note::NoEndMarker))
    }

    /// Of a JPEG without its end marker, which are the `bytes`: it is cut short if `decoder` says that
    /// coded data is missing. Anything else a decoder says proves nothing.
    #[must_use]
    pub fn settle(self, bytes: &[u8], decoder: &dyn Decoder) -> Self {
        // What the decoder says of a picture whose data ends before its last row.
        const MISSING: [&str; 2] = [
            "truncated entropy-coded data",
            "truncated before restart marker",
        ];
        if !self.needs_a_decoder() {
            return self;
        }
        match super::decode_guarded(decoder, bytes, "jpg") {
            Err(MediaError::Decode { detail, .. })
                if MISSING.iter().any(|missing| detail.contains(missing)) =>
            {
                Self::Damaged(Damage::CutShort { missing: None })
            }
            _ => self,
        }
    }
}

#[derive(Debug, Clone)]
enum Shape {
    /// Fewer than [`START`] bytes went by.
    Unknown,
    Jpeg(Segments),
    Boxes(Boxes),
    Tiff,
    /// A format that is not judged, or no format at all.
    Other,
}

/// The second half of a file whose halves start alike.
#[derive(Clone)]
struct Halves {
    first: Hash32,
    second: Sha256Hasher,
}

/// Looks at a file of a known length while its bytes go by, and hashes it.
#[derive(Clone)]
pub struct Passing {
    len: u64,
    at: u64,
    hasher: Sha256Hasher,
    only_zeros: bool,
    blank_start: bool,
    start: Vec<u8>,
    head: Option<Hash32>,
    shape: Shape,
    /// The hash of the first half and the start of the second, until that is long enough.
    middle: Option<(Hash32, Vec<u8>)>,
    halves: Option<Halves>,
}

/// What [`Passing`] saw of a whole file.
#[derive(Debug, Clone)]
pub struct Passed {
    /// The hash of all of it.
    pub hash: Hash32,
    /// Whether it has bytes and each is zero.
    pub only_zeros: bool,
    /// The hash of its first [`HEAD`] bytes, when it has as many.
    pub head: Option<Hash32>,
    /// The hash of its first half, when the second is equal to it.
    pub twice: Option<Hash32>,
    blank_start: bool,
    len: u64,
    start: Vec<u8>,
    shape: Shape,
}

impl Passing {
    /// For a file of `len` bytes.
    #[must_use]
    pub fn new(len: u64) -> Self {
        Self {
            len,
            at: 0,
            hasher: Sha256Hasher::new(),
            only_zeros: true,
            blank_start: false,
            start: Vec::new(),
            head: None,
            shape: Shape::Unknown,
            middle: None,
            halves: None,
        }
    }

    /// Where the second half starts, in a file that can have two equal ones.
    fn half(&self) -> Option<u64> {
        let half = self.len / 2;
        (self.len.is_multiple_of(2) && half >= START as u64).then_some(half)
    }

    /// See the next bytes.
    pub fn see(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let stops = [Some(HEAD), self.half()];
            let next = stops.into_iter().flatten().filter(|stop| *stop > self.at);
            let room = next.min().map_or(u64::MAX, |stop| stop - self.at);
            let room = usize::try_from(room).unwrap_or(usize::MAX).min(bytes.len());
            let (now, later) = bytes.split_at(room);
            // Most files end this at their first byte.
            self.only_zeros = self.only_zeros && now.iter().all(|byte| *byte == 0);
            let only_zeros = self.only_zeros;
            self.hasher.update(now);
            self.see_middle(now);
            self.see_shape(now);
            self.at += now.len() as u64;
            if self.at == HEAD {
                self.head = Some(self.hasher.clone().finalize());
                self.blank_start = only_zeros;
            }
            if Some(self.at) == self.half() {
                self.middle = Some((self.hasher.clone().finalize(), Vec::with_capacity(START)));
            }
            bytes = later;
        }
    }

    /// Hash the second half, if it starts like the first.
    fn see_middle(&mut self, bytes: &[u8]) {
        if let Some(halves) = &mut self.halves {
            halves.second.update(bytes);
        } else if let Some((first, start)) = &mut self.middle {
            let missing = (START - start.len()).min(bytes.len());
            start.extend_from_slice(&bytes[..missing]);
            if start.len() == START {
                if *start == self.start {
                    let mut second = Sha256Hasher::new();
                    second.update(start);
                    second.update(&bytes[missing..]);
                    self.halves = Some(Halves {
                        first: *first,
                        second,
                    });
                }
                self.middle = None;
            }
        }
    }

    fn see_shape(&mut self, bytes: &[u8]) {
        if self.start.len() < START {
            let taken = (START - self.start.len()).min(bytes.len());
            self.start.extend_from_slice(&bytes[..taken]);
            if self.start.len() < START {
                return;
            }
            self.shape = Shape::of(&self.start);
            let start = self.start.clone();
            self.shape.see(&start);
            self.shape.see(&bytes[taken..]);
        } else {
            self.shape.see(bytes);
        }
    }

    /// The end of the file.
    #[must_use]
    pub fn end(mut self) -> Passed {
        if matches!(self.shape, Shape::Unknown) {
            self.shape = Shape::of(&self.start);
            self.shape.see(&self.start);
        }
        let twice = self.halves.and_then(|halves| {
            (self.at == self.len && halves.second.finalize() == halves.first)
                .then_some(halves.first)
        });
        Passed {
            hash: self.hasher.finalize(),
            only_zeros: self.at > 0 && self.only_zeros,
            head: self.head,
            twice,
            blank_start: self.blank_start,
            len: self.at,
            start: self.start,
            shape: self.shape,
        }
    }
}

impl Shape {
    fn of(start: &[u8]) -> Self {
        if start.starts_with(&[0xFF, 0xD8]) {
            Self::Jpeg(Segments::default())
        } else if Boxes::starts(start) {
            Self::Boxes(Boxes::default())
        } else if start.starts_with(b"II\x2A\0") || start.starts_with(b"MM\0\x2A") {
            Self::Tiff
        } else {
            Self::Other
        }
    }

    fn see(&mut self, bytes: &[u8]) {
        match self {
            Self::Jpeg(segments) => segments.see(bytes),
            Self::Boxes(boxes) => boxes.see(bytes),
            Self::Unknown | Self::Tiff | Self::Other => {}
        }
    }
}

impl Passed {
    /// What the file is, whose name ends in `ext`, in lowercase. `file` is the file itself.
    ///
    /// # Errors
    ///
    /// `file` could not be read.
    pub fn judge(&self, ext: &str, file: &mut (impl Read + Seek)) -> io::Result<Judgement> {
        if self.len == 0 || self.only_zeros {
            return Ok(Judgement::Sound);
        }
        // Of bytes that are no known format it says nothing that half of them is like the other.
        if self.twice.is_some() && self.starts_like_media() {
            let half = self.len / 2;
            return Ok(Judgement::Damaged(Damage::WrittenTwice { half }));
        }
        Ok(match &self.shape {
            Shape::Jpeg(segments) => segments.judge(self.len),
            Shape::Boxes(boxes) => boxes.judge(self.len),
            Shape::Tiff => tiff::judge(file, self.len, ext == "dng")?,
            Shape::Unknown | Shape::Other => self.judge_start(ext),
        })
    }

    /// A file of a format that is not judged. Its name says what it should have been.
    fn judge_start(&self, ext: &str) -> Judgement {
        let named = StillFormat::from_extension(ext);
        let sure = matches!(
            named,
            Some(StillFormat::Jpeg | StillFormat::Heic | StillFormat::Dng)
        );
        if self.blank_start && (named.is_some() || is_video(ext)) {
            Judgement::Damaged(Damage::BlankStart)
        } else if sure && !self.starts_like_media() {
            Judgement::Noted(Note::UnknownStart)
        } else {
            Judgement::NotChecked
        }
    }

    /// Whether it starts like any photo or video there is, whatever its name.
    fn starts_like_media(&self) -> bool {
        const STARTS: [&[u8]; 13] = [
            b"RIFF",
            b"FORM",
            b"8BPS",
            b"\0MRM",
            b"FOVb",
            b"\x1A\x45\xDF\xA3",
            b"\0\0\x01\xBA",
            b"\0\0\x01\xB3",
            b"\x30\x26\xB2\x75",
            b"\0\x05\x16\x07",
            b"\0\0\0\x0CjP  ",
            b"\xFF\x4F\xFF\x51",
            b"FLV",
        ];
        matches!(self.shape, Shape::Jpeg(_) | Shape::Boxes(_) | Shape::Tiff)
            || StillFormat::from_bytes(&self.start).is_some()
            // Every RAW that is nearly a TIFF: ORF, RW2, CRW and the big one.
            || self.start.starts_with(b"II")
            || self.start.starts_with(b"MM")
            || STARTS.iter().any(|start| self.start.starts_with(start))
    }
}

#[cfg(test)]
mod tests;
