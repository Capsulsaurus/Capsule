//! What Capsule makes of the files of a source, without a library and without comparing them (SSoT:
//! import/pipeline § What Is Understood).

use std::collections::HashSet;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;

use capsule_core::import::group::is_media;
use capsule_core::import::scan::{ScanNote, SourceRoot};
use capsule_core::media::whole::Judgement;
use capsule_core::media::{MediaError, StillFormat, decode_guarded};
use serde::Serialize;

use crate::decoder::SystemDecoder;
use crate::import::archive::SourceFile;
use crate::import::exclude::Exclusions;
use crate::import::roots::{SourceGone, unless_gone};
use crate::import::scanner::list;
use crate::import::suspects::look_at;
use crate::library::media_name::{NO_ENDING, original_ending};
use crate::lifecycle::{MAX_HELD_STILL_BYTES, read_head, video_type_of};
use crate::progress::{Amount, Phase, Progress};

/// The most files that are decoded at a time. One large photo can take 2.5 GB.
const AT_A_TIME: usize = 4;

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
        const FIRST_BOXES: [&[u8]; 5] = [b"moov", b"mdat", b"wide", b"free", b"skip"];
        const SOUND: [&[u8]; 3] = [b"M4A ", b"M4B ", b"M4P "];
        let kind = head.get(4..8)?;
        let brand = head.get(8..12);
        if kind == b"ftyp" {
            let is_sound = brand.is_some_and(|brand| SOUND.contains(&brand));
            (!is_sound).then_some(Self::Boxes)
        } else if FIRST_BOXES.contains(&kind) {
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
    /// Whether it is damaged, as far as its container proves.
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
            Ok((bytes, _)) if sidecars.contains(path.as_path()) => (bytes, Found::Sidecar),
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

/// Read every picture and video of `files` whole.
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
    let total = Amount {
        files: wanted.len() as u64,
        bytes: wanted.iter().map(|file| file.bytes).sum(),
    };
    progress.begin(Phase::Checking, Some(total));
    let next = AtomicUsize::new(0);
    let gone = Mutex::new(None);
    let tried = Mutex::new(Vec::with_capacity(wanted.len()));
    let work = || {
        while let Some(file) = wanted.get(next.fetch_add(1, Ordering::Relaxed)) {
            progress.at(&file.path);
            match unless_gone(roots, &file.path, try_one(file)) {
                Ok(found) => {
                    let mut tried = tried.lock().unwrap_or_else(PoisonError::into_inner);
                    tried.push((file.path.clone(), found));
                }
                Err(error) => {
                    // Nobody else begins another file.
                    next.store(wanted.len(), Ordering::Relaxed);
                    *gone.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                }
            }
            progress.finished([&file.path], 1, file.bytes);
        }
    };
    let workers = thread::available_parallelism().map_or(1, usize::from);
    thread::scope(|scope| {
        for _ in 0..workers.min(AT_A_TIME) {
            scope.spawn(work);
        }
    });
    if let Some(gone) = gone.into_inner().unwrap_or_else(PoisonError::into_inner) {
        return Err(gone);
    }
    let mut results = tried.into_inner().unwrap_or_else(PoisonError::into_inner);
    // Both are in the order of the paths then, and each file has one result.
    results.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    for (file, (_, result)) in wanted.iter_mut().zip(results) {
        match (result, &mut file.found) {
            (Ok(found), Found::File { tried, .. }) => *tried = Some(found),
            (Ok(_), _) => {}
            (Err(error), found) => *found = Found::Unreadable(error.to_string()),
        }
    }
    Ok(())
}

fn try_one(file: &Inspected) -> io::Result<Tried> {
    let looked = look_at(&file.path, &Progress::default())?;
    let ext = original_ending(&file.path);
    let mut source = SourceFile::open(&file.path)?;
    let format = StillFormat::detect(&read_head(&mut source)?, &ext);
    let is_read = format.is_some_and(SystemDecoder::reads);
    let decoded = if is_read && file.bytes <= MAX_HELD_STILL_BYTES {
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes)?;
        match decode_guarded(&SystemDecoder, &bytes, &ext) {
            Ok(picture) => Decoded::Picture(picture.width(), picture.height()),
            Err(error @ MediaError::UnsupportedFormat { .. }) => {
                Decoded::NoDecoder(error.to_string())
            }
            Err(error) => Decoded::Failed(error.to_string()),
        }
    } else {
        Decoded::NotTried
    };
    tracing::debug!(path = %file.path.display(), ?decoded, "inspect: a file was read whole");
    Ok(Tried {
        decoded,
        judgement: looked.into_judgement(),
    })
}

#[cfg(test)]
mod tests;
