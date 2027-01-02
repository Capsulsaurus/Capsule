//! What Capsule makes of the files of a source, without a library and without comparing them (SSoT:
//! import/pipeline § What Is Understood).

use std::collections::HashSet;
use std::io::{self, ErrorKind, Read as _};
use std::path::{Path, PathBuf};

use capsule_core::import::group::is_media;
use capsule_core::import::scan::{ScanNote, SourceRoot};
use capsule_core::media::whole::{Judgement, Passing};
use capsule_core::media::{MediaError, StillFormat, decode_guarded};
use serde::Serialize;

use crate::decoder::SystemDecoder;
use crate::import::archive::SourceFile;
use crate::import::exclude::Exclusions;
use crate::import::roots::{SourceGone, unless_gone};
use crate::import::scanner::list;
use crate::import::suspects::judge;
use crate::library::media_name::{NO_ENDING, original_ending};
use crate::lifecycle::ahead::{Allowance, Limits, ahead};
use crate::lifecycle::{MAX_HELD_STILL_BYTES, allow_decode, read_head, video_type_of};
use crate::progress::{Amount, Phase, Progress};

/// What an import would make of a file, as far as its start and its name tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Support {
    /// It starts like a picture that is decoded here, so it would get previews.
    MakesPreviews,
    /// It starts like a picture or video that nothing here decodes.
    NoDecoder,
    /// Its name is that of a picture or video, and it does not start like one. An import tries it.
    NameOnly,
    /// An import takes it for no picture or video. It is kept like any other file.
    Unrecognised,
}

/// What a file was recognised as. No pixel was decoded for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct Recognised {
    /// What an import would make of it.
    pub support: Support,
    /// The media type that its start tells. For [`Support::NameOnly`] it is that of the name, unless
    /// the start tells another.
    pub format: Option<&'static str>,
    /// Whether its extension is not one of that format.
    pub name_differs: bool,
}

impl Recognised {
    /// Whether an import takes the file for a picture or video, whatever it lies beside.
    pub(crate) fn is_taken_for_media(self) -> bool {
        self.support != Support::Unrecognised
    }
}

/// The containers of video, by how a file starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    /// MP4 and `QuickTime`.
    Boxes,
    /// Matroska and `WebM`.
    Matroska,
    Avi,
}

impl Container {
    fn of_start(head: &[u8]) -> Option<Self> {
        const FIRST_BOXES: [&[u8]; 2] = [b"moov", b"mdat"];
        // English words too, so the length before them has to be that of a small box.
        const FILLERS: [&[u8]; 3] = [b"wide", b"free", b"skip"];
        const SOUND: [&[u8]; 3] = [b"M4A ", b"M4B ", b"M4P "];
        let kind = head.get(4..8)?;
        let brand = head.get(8..12);
        if kind == b"ftyp" {
            let is_sound = brand.is_some_and(|brand| SOUND.contains(&brand));
            (!is_sound).then_some(Self::Boxes)
        } else if FIRST_BOXES.contains(&kind) || (FILLERS.contains(&kind) && head[0] == 0) {
            Some(Self::Boxes)
        } else if head.starts_with(b"\x1A\x45\xDF\xA3") {
            Some(Self::Matroska)
        } else if head.starts_with(b"RIFF") && brand == Some(b"AVI ") {
            Some(Self::Avi)
        } else {
            None
        }
    }

    fn of_type(content_type: &str) -> Self {
        match content_type {
            "video/x-matroska" | "video/webm" => Self::Matroska,
            "video/x-msvideo" => Self::Avi,
            _ => Self::Boxes,
        }
    }

    const fn usual_type(self) -> &'static str {
        match self {
            Self::Boxes => "video/mp4",
            Self::Matroska => "video/x-matroska",
            Self::Avi => "video/x-msvideo",
        }
    }
}

/// Whether `head` is the start of a file of `format`, which [`StillFormat::from_bytes`] names only
/// for formats that it needs no extension for.
fn starts_as(format: StillFormat, head: &[u8]) -> bool {
    match format {
        StillFormat::Raf => head.starts_with(b"FUJIFILMCCD-RAW"),
        StillFormat::Crw => head.get(6..14) == Some(b"HEAPCCDR"),
        _ => StillFormat::from_bytes(head).is_some(),
    }
}

/// What a file is that starts with `head` and whose original would end in `ext`.
pub(crate) fn recognise(head: &[u8], ext: &str) -> Recognised {
    let differs = |same: bool| ext != NO_ENDING && !same;
    let container = Container::of_start(head);
    if let Some(format) = StillFormat::detect(head, ext) {
        if starts_as(format, head) {
            return Recognised {
                support: if SystemDecoder::reads(format) {
                    Support::MakesPreviews
                } else {
                    Support::NoDecoder
                },
                format: Some(format.mime()),
                name_differs: differs(StillFormat::from_extension(ext) == Some(format)),
            };
        }
        // A HEIF of a brand that is not known starts like an MP4.
        let is_boxes = matches!(
            format,
            StillFormat::Heic | StillFormat::Avif | StillFormat::Cr3
        );
        let other = container.filter(|container| !(is_boxes && *container == Container::Boxes));
        return Recognised {
            support: Support::NameOnly,
            format: Some(other.map_or(format.mime(), Container::usual_type)),
            name_differs: other.is_some(),
        };
    }
    let Some(named) = video_type_of(ext) else {
        // The brand of a sound file can be the one of an MP4.
        let is_sound = matches!(ext, "m4a" | "m4b" | "m4p" | "m4r");
        let container = container.filter(|it| !(is_sound && *it == Container::Boxes));
        // An import goes by the name of a video, so it does not take this for one.
        return Recognised {
            support: Support::Unrecognised,
            format: container.map(Container::usual_type),
            name_differs: container.is_some() && differs(false),
        };
    };
    let is_same = container.is_none_or(|container| container == Container::of_type(named));
    Recognised {
        support: if container.is_some() {
            Support::NoDecoder
        } else {
            Support::NameOnly
        },
        format: if is_same {
            Some(named)
        } else {
            container.map(Container::usual_type)
        },
        name_differs: !is_same,
    }
}

/// What came of decoding a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decoded {
    /// It was decoded, to this width and height.
    Picture(u32, u32),
    /// It is in a variant of its format that nothing here decodes.
    NoDecoder(String),
    /// It did not decode, for this reason.
    Failed(String),
    /// Nothing here decodes files of its format, so it was not tried.
    NotTried,
}

/// What a file was found to be when it was read whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tried {
    /// What came of decoding it.
    pub decoded: Decoded,
    /// Whether it is damaged, as far as its container proves. That it was decoded counts only where it
    /// proves that nothing is lost.
    pub judgement: Judgement,
}

/// What is said of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// A file with something in it.
    File {
        /// What it was recognised as.
        recognised: Recognised,
        /// What reading it whole told, if that was asked for.
        tried: Option<Tried>,
    },
    /// It goes with a photo beside it, as an XMP file does.
    Sidecar,
    /// It has no bytes.
    Empty,
    /// It has this many bytes, and all are zero, as a failed copy leaves them. It shows only when the
    /// file is read whole.
    Zeros(u64),
    /// It could not be read.
    Unreadable(String),
}

/// One file that was looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inspected {
    /// Where it is.
    pub path: PathBuf,
    /// Its size, where it could be read.
    pub bytes: u64,
    /// What it is.
    pub found: Found,
}

/// What [`inspect`] found.
#[derive(Debug, Clone, Default)]
pub struct Inspection {
    /// Every file, by its path.
    pub files: Vec<Inspected>,
    /// What was not looked at, and why.
    pub notes: Vec<(PathBuf, ScanNote)>,
}

/// Look what Capsule makes of the files in `sources`. It reads the start of each file, and with
/// `decode` also decodes every picture that it can and looks whether each picture or video is whole.
/// It writes nothing. The exports of other services are read as ordinary files.
///
/// # Errors
///
/// [`SourceGone`].
#[tracing::instrument(skip_all, fields(sources = sources.len(), decode))]
pub fn inspect(
    sources: &[PathBuf],
    exclusions: &Exclusions,
    decode: bool,
    progress: &Progress,
) -> Result<Inspection, SourceGone> {
    let listed = list(sources, exclusions, progress)?;
    let sidecars: HashSet<&Path> = listed
        .candidates
        .iter()
        .flat_map(|candidate| {
            let paths = candidate.source_paths.iter();
            paths.filter(|path| candidate.photo_of(path).is_some())
        })
        .map(PathBuf::as_path)
        .collect();
    let mut paths: Vec<&PathBuf> = listed
        .candidates
        .iter()
        .flat_map(|candidate| &candidate.source_paths)
        .collect();
    paths.sort_unstable();
    progress.begin(Phase::Checking, Some(Amount::of_files(paths.len())));
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        progress.at(path);
        let looked = unless_gone(&listed.roots, path, look_at_start(path))?;
        progress.done(1, 0);
        let (bytes, found) = match looked {
            Ok((0, _)) => (0, Found::Empty),
            Ok((bytes, recognised))
                if sidecars.contains(path.as_path()) && !recognised.is_taken_for_media() =>
            {
                (bytes, Found::Sidecar)
            }
            Ok((bytes, recognised)) => {
                tracing::trace!(path = %path.display(), ?recognised, "inspect: a file was looked at");
                let tried = None;
                (bytes, Found::File { recognised, tried })
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "inspect: a file could not be read");
                (0, Found::Unreadable(error.to_string()))
            }
        };
        files.push(Inspected {
            path: path.clone(),
            bytes,
            found,
        });
    }
    if decode {
        try_all(&mut files, &listed.roots, progress)?;
    }
    tracing::info!(
        files = files.len(),
        decode,
        "inspect: finished, and nothing written"
    );
    Ok(Inspection {
        files,
        notes: listed.notes,
    })
}

fn look_at_start(path: &Path) -> io::Result<(u64, Recognised)> {
    let mut file = SourceFile::open(path)?;
    let bytes = file.len()?;
    let head = read_head(&mut file)?;
    Ok((bytes, recognise(&head, &original_ending(path))))
}

/// Read every picture and video of `files` whole, and decode the pictures within the memory that an
/// import allows itself.
fn try_all(
    files: &mut [Inspected],
    roots: &[SourceRoot],
    progress: &Progress,
) -> Result<(), SourceGone> {
    let is_tried = |file: &Inspected| match &file.found {
        Found::File { recognised, .. } => {
            recognised.support != Support::Unrecognised || is_media(&file.path)
        }
        _ => false,
    };
    let mut wanted: Vec<&mut Inspected> = files.iter_mut().filter(|file| is_tried(file)).collect();
    let jobs: Vec<(PathBuf, u64)> = wanted
        .iter()
        .map(|file| (file.path.clone(), file.bytes))
        .collect();
    let total = Amount {
        files: jobs.len() as u64,
        bytes: jobs.iter().map(|(_, bytes)| bytes).sum(),
    };
    progress.begin(Phase::Checking, Some(total));
    let work = |(path, bytes): &(PathBuf, u64), allowance: &dyn Allowance| {
        try_one(path, *bytes, allowance, progress)
    };
    ahead(&jobs, Limits::default(), work, |mut results| {
        for (job, file) in wanted.iter_mut().enumerate() {
            progress.at(&file.path);
            // A job that panicked is done again, with nothing beside it.
            let result = match results.take(job).flatten() {
                Some(result) => result,
                None => try_one(&file.path, file.bytes, &(), progress)
                    .expect("a file that need not wait is not given up"),
            };
            progress.finished([&file.path], 1, file.bytes);
            match (unless_gone(roots, &file.path, result)?, &mut file.found) {
                (Ok(Read::Zeros(bytes)), found) => *found = Found::Zeros(bytes),
                (Ok(Read::Tried(it)), Found::File { tried, .. }) => *tried = Some(it),
                (Ok(Read::Tried(_)), _) => {}
                (Err(error), found) => {
                    tracing::warn!(path = %file.path.display(), %error, "inspect: a file could not be read whole");
                    *found = Found::Unreadable(error.to_string());
                }
            }
        }
        Ok(())
    })
}

/// What reading a file whole gave.
enum Read {
    /// It has this many bytes, and all are zero.
    Zeros(u64),
    Tried(Tried),
}

/// What to say of a file of `format` with `size` bytes that is not decoded here. `None` for one that
/// is.
fn undecoded(format: Option<StillFormat>, size: u64) -> Option<Decoded> {
    if !format.is_some_and(SystemDecoder::reads) {
        return Some(Decoded::NotTried);
    }
    // In the words of an import.
    let too_large = || Decoded::Failed("the file is too large to decode".to_owned());
    (size > MAX_HELD_STILL_BYTES).then(too_large)
}

/// Whether a picture of `format`, which are the `bytes`, has lost nothing if it decodes.
///
/// So it is with a PNG, whose decoder compares a checksum of all that its picture is made of. Of one
/// that moves only the first picture is decoded. The decoders of the other formats fill in what is
/// missing, stop after the first picture, or have no checksum to compare.
fn decoding_proves(format: Option<StillFormat>, bytes: &[u8]) -> bool {
    if format != Some(StillFormat::Png) {
        return false;
    }
    // Each chunk has its length, its type, its content and a checksum. The one that says that the
    // picture moves comes before the first data.
    let mut rest = bytes.get(8..);
    while let Some((size, chunk)) = rest.and_then(<[u8]>::split_first_chunk::<4>) {
        match chunk.first_chunk::<4>() {
            Some(b"IDAT") => return true,
            Some(b"acTL") | None => return false,
            Some(_) => {
                let next = u32::from_be_bytes(*size) as usize;
                rest = next.checked_add(8).and_then(|next| chunk.get(next..));
            }
        }
    }
    false
}

/// Read the file at `path`, which has `size` bytes, once, judge it, and decode it if it is a picture
/// that something here decodes. `None` if the run is over.
fn try_one(
    path: &Path,
    size: u64,
    allowance: &dyn Allowance,
    progress: &Progress,
) -> Option<io::Result<Read>> {
    let ext = original_ending(path);
    let read = || -> io::Result<Option<Read>> {
        let mut source = SourceFile::open(path)?;
        let format = StillFormat::detect(&read_head(&mut source)?, &ext);
        let undecoded = undecoded(format, size);
        let is_held = undecoded.is_none();
        if is_held && !allowance.take(size) {
            return Ok(None);
        }
        let mut held = Vec::new();
        let mut passing = Passing::new(source.len()?);
        let mut buffer = vec![0; 64 * 1024];
        let mut passed = 0;
        loop {
            let read = match source.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            if allowance.is_over() {
                return Ok(None);
            }
            passing.see(&buffer[..read]);
            if is_held {
                held.extend_from_slice(&buffer[..read]);
            }
            passed += read as u64;
            progress.read(path, passed);
        }
        let seen = passing.end();
        if seen.only_zeros {
            tracing::debug!(path = %path.display(), passed, "inspect: a file has only zeros");
            return Ok(Some(Read::Zeros(passed)));
        }
        if let Some(decoded) = undecoded {
            let judgement = judge(path, &seen, passed, None, &mut source, allowance)?;
            return Ok(judgement.map(|judgement| Read::Tried(Tried { decoded, judgement })));
        }
        if allow_decode(&held, &ext, allowance).is_none() {
            return Ok(None);
        }
        // The picture is dropped at once, so the judge, who may decode too, has the memory of it.
        let decoded = match decode_guarded(&SystemDecoder, &held, &ext) {
            Ok(picture) => Decoded::Picture(picture.width(), picture.height()),
            Err(error @ MediaError::UnsupportedFormat { .. }) => {
                Decoded::NoDecoder(error.to_string())
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "inspect: a picture did not decode");
                Decoded::Failed(error.in_plain_words())
            }
        };
        let judged = judge(path, &seen, passed, Some(&held), &mut source, &())?;
        let mut judgement = judged.expect("a file that need not wait is not given up");
        let is_decoded = matches!(decoded, Decoded::Picture(..));
        if is_decoded && judgement == Judgement::NotChecked && decoding_proves(format, &held) {
            judgement = Judgement::Sound;
        }
        Ok(Some(Read::Tried(Tried { decoded, judgement })))
    };
    let read = read();
    if let Ok(Some(Read::Tried(tried))) = &read {
        tracing::debug!(path = %path.display(), ?tried, "inspect: a file was read whole");
    }
    read.transpose()
}

#[cfg(test)]
mod tests;
