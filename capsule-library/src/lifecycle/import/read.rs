//! Reading a file to import, as far as that goes without the workspace: its head, its facts and its
//! pixels.
//!
//! The facts and the pixels are taken from the copy that the import keeps, which a commit compares with
//! what it seals. Memory is bounded whatever the size of the file: only a still that this build decodes
//! is held, and no more of it than [`MAX_HELD_STILL_BYTES`]. Nothing here signs or writes.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

use capsule_core::crypto::hash::Hash32;
use capsule_core::derivative_format::PREVIEW_LONG_EDGE;
use capsule_core::media::video::{self, VideoFacts, read_video};
use capsule_core::media::{
    Decoder as _, StillFormat, capped_dimensions, guarded, jpeg_picture_end,
};
use jiff::Timestamp;

use super::super::derivatives::ahead::Allowance;
use super::super::derivatives::{
    DecodedStill, DerivedStill, StillSource, decode_still, provisional_of,
};
use super::super::{DerivativeStatus, LifecycleError, Previews};
use super::content_type::{content_type_for, is_video, is_video_file, video_derivatives_deferred};
use crate::decoder::SystemDecoder;
use crate::exif::{
    ExifExtract, ResolvedCapture, extract_exif, extract_exif_from_bytes, extract_exif_without_text,
    is_held_for_exif, resolve_timezone,
};
use crate::import::StageObserver;
use crate::import::archive::{FileTimes, SourceFile};
use crate::import::inspect::{Recognised, recognise};
use crate::import::staging::{Kept, ReadError, StagedSource};
use crate::import::steady::{is_unread, unless_unread};
use crate::library::media_name::original_ending;

/// How much of a source's head is read to identify it: [`StillFormat::detect`] looks at the
/// first 12 bytes, so this is headroom, not a format's requirement.
pub(super) const SNIFF_LEN: u64 = 64;

/// The largest still an import holds in memory for the decoder: an uncompressed frame of 128
/// megapixels, four 16-bit channels per pixel. A phone's photo of 200 megapixels is far smaller.
/// A file over this that names itself a still by its header is streamed like any other original and
/// gets no derivatives.
pub(crate) const MAX_HELD_STILL_BYTES: u64 = 128_000_000 * 8;

/// How much of a JPEG is held after the end of its picture: more than what belongs to a picture and
/// lies behind it, such as a gain map or a larger preview, and less than a video.
pub(super) const HELD_AFTER_PICTURE: u64 = 16 << 20;

/// How much of the still `file`, of `size` bytes and starting with `head`, is held for the decoder:
/// all of it, but of a JPEG no more than [`HELD_AFTER_PICTURE`] behind the picture. The picture of a
/// larger one is read through for that. Leaves `file` at its start.
fn held_bytes<R: Read + Seek>(file: &mut R, size: u64, head: &[u8]) -> io::Result<u64> {
    if size <= HELD_AFTER_PICTURE || !head.starts_with(&[0xFF, 0xD8]) {
        return Ok(size);
    }
    let end = jpeg_picture_end(&mut io::BufReader::with_capacity(1 << 16, &mut *file))?;
    file.seek(SeekFrom::Start(0))?;
    Ok(end.map_or(size, |end| size.min(end + HELD_AFTER_PICTURE)))
}

/// The EXIF of the `size`-byte file at `src`, or nothing for a file over
/// [`MAX_HELD_STILL_BYTES`].
///
/// The EXIF reader can buffer a whole file whatever its container: a TIFF always (its IFD
/// offsets may point anywhere), and a HEIF, PNG or WebP whose box or chunk sizes claim more than
/// they hold. So the scan is bounded by the file's size, the same bound the decoder is held to,
/// and every container is treated alike. Nothing real is lost: no camera still is that large, and
/// the reader parses no video container, which is what files that large are ([`scan_facts`]).
///
/// # Errors
///
/// The file could not be read.
pub(crate) fn scan_exif(src: &Path, size: u64) -> io::Result<ExifExtract> {
    if size > MAX_HELD_STILL_BYTES {
        tracing::debug!(
            path = %src.display(),
            size,
            limit = MAX_HELD_STILL_BYTES,
            "import: file too large to scan for EXIF"
        );
        return Ok(ExifExtract::default());
    }
    extract_exif(src)
}

/// What the `size`-byte file at `at` says of itself, `file` being open on it: the EXIF, and where it
/// `is_video` what its container says. The time of the camera's clock is in the EXIF for either.
fn scan_facts<R>(
    at: &Path,
    size: u64,
    file: R,
    is_video: bool,
) -> io::Result<(ExifExtract, VideoFacts)>
where
    R: Read + Seek + Send + Sync + 'static,
{
    let mut exif = scan_exif(at, size)?;
    let video = if is_video {
        unless_unread(file, |file| read_video(file, Timestamp::now()))?
    } else {
        VideoFacts::default()
    };
    video.date(&mut exif);
    Ok((exif, video))
}

/// The EXIF of the source `src`, whose `size` bytes are at `at`, with the time of the camera's clock
/// for a video too, and what the container of a video states.
pub(crate) fn scan_embedded(
    src: &Path,
    at: &Path,
    size: u64,
) -> io::Result<(ExifExtract, Option<ResolvedCapture>)> {
    let ext = original_ending(src);
    if !is_video(&content_type_for(&ext)) {
        return Ok((scan_exif(at, size)?, None));
    }
    let mut file = SourceFile::open(at)?;
    let is_video = is_video_file(&read_head(&mut file)?, &ext);
    let (exif, video) = scan_facts(at, size, file, is_video)?;
    Ok((exif, video.container_time))
}

/// Read the first [`SNIFF_LEN`] bytes of `file` (fewer for a shorter file) and rewind it.
pub(crate) fn read_head<R: Read + Seek>(file: &mut R) -> io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(SNIFF_LEN as usize);
    Read::by_ref(file).take(SNIFF_LEN).read_to_end(&mut head)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(head)
}

/// What an import can say of a file before it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileOutlook {
    /// Its size in bytes.
    pub(crate) bytes: u64,
    /// Whether the file itself holds a capture time.
    pub(crate) dated: bool,
    /// Whether it is a video whose container states a time.
    pub(crate) container_dated: bool,
    /// The dates of the file.
    pub(crate) times: FileTimes,
    /// Whether it is a picture or a video in a format this build has no codec for.
    pub(crate) previews_deferred: bool,
    /// What it was recognised as.
    pub(crate) recognised: Recognised,
}

/// The largest file of any kind that [`is_held_for_outlook`].
const SMALL: u64 = 64 * 1024;

/// Whether the outlook of a file of `size` bytes, which starts with `head`, is told from all of its
/// bytes: of a still, whose EXIF can be anywhere in it, and of a small file. Of a video it is told
/// from its index, and of anything else from its start.
pub(crate) fn is_held_for_outlook(head: &[u8], ext: &str, size: u64) -> bool {
    let head = &head[..head.len().min(SNIFF_LEN as usize)];
    let is_still = StillFormat::detect(head, ext).is_some() || is_held_for_exif(head);
    size <= MAX_HELD_STILL_BYTES && (is_still || size <= SMALL) && !is_video_file(head, ext)
}

/// The [`outlook`] of the file at `src`, which has `size` bytes and the dates `times`, from its bytes
/// `held` ([`is_held_for_outlook`]).
pub(crate) fn outlook_of(src: &Path, size: u64, times: FileTimes, held: Vec<u8>) -> FileOutlook {
    let head = held[..held.len().min(SNIFF_LEN as usize)].to_vec();
    let exif = extract_exif_without_text(held);
    outlook_from(src, size, times, &head, &exif, false)
}

/// Look at `src` as [`commit_signed_create`](crate::lifecycle::Workspace::commit_signed_create) will, without
/// decoding a pixel. A file of a format this build decodes can still turn out to be damaged, or of
/// a variant it does not decode; only the import finds that.
///
/// A still is read whole, once. Of any other file its start is read, and the index of a video. What
/// that holds in memory is taken from `allowance` and given back. `None` if the run is over.
pub(crate) fn outlook(src: &Path, allowance: &dyn Allowance) -> Option<io::Result<FileOutlook>> {
    let look = || -> io::Result<Option<FileOutlook>> {
        let ext = original_ending(src);
        let mut source = SourceFile::open(src)?;
        let size = source.len()?;
        let times = source.times();
        let head = read_head(&mut source)?;
        let is_held = is_held_for_outlook(&head, &ext, size);
        let is_video = is_video_file(&head, &ext);
        let needed = if is_held {
            size
        } else {
            facts_bytes(size, is_video)
        };
        if !allowance.take(needed) {
            return Ok(None);
        }
        let outlook = if is_held {
            let mut held = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
            match source.take(size).read_to_end(&mut held) {
                Err(error) if is_unread(&error) => return Err(error),
                // Of a damaged entry of an archive, what there is.
                Ok(_) | Err(_) => outlook_of(src, size, times, held),
            }
        } else {
            let (exif, video) = scan_facts(src, size, source, is_video)?;
            let container_dated = video.container_time.is_some();
            outlook_from(src, size, times, &head, &exif, container_dated)
        };
        allowance.give_back(needed);
        Ok(Some(outlook))
    };
    look().transpose()
}

/// The outlook of the file at `src`, which starts with `head` and says `exif` of itself.
fn outlook_from(
    src: &Path,
    bytes: u64,
    times: FileTimes,
    head: &[u8],
    exif: &ExifExtract,
    container_dated: bool,
) -> FileOutlook {
    let ext = original_ending(src);
    let status = match StillFormat::detect(head, &ext) {
        Some(format) if SystemDecoder::reads(format) => DerivativeStatus::Decoded,
        Some(_) => DerivativeStatus::DeferredNoCodec,
        None => {
            video_derivatives_deferred(DerivativeStatus::NotAKnownStill, &content_type_for(&ext))
        }
    };
    FileOutlook {
        bytes,
        dated: resolve_timezone(exif).is_some(),
        container_dated,
        times,
        previews_deferred: status == DerivativeStatus::DeferredNoCodec,
        recognised: recognise(head, &ext),
    }
}

/// Why `src` is not imported when it was not read.
pub(crate) fn read_failed(src: &Path, error: ReadError) -> LifecycleError {
    match error {
        ReadError::Changed => LifecycleError::SourceChanged(src.to_path_buf()),
        ReadError::Left(reason) => LifecycleError::LeftInPlace {
            source_path: src.to_path_buf(),
            reason,
        },
        ReadError::Io(error) => LifecycleError::Io(format!("read {}: {error}", src.display())),
        ReadError::Unknown { reason, .. } => {
            LifecycleError::Io(format!("{}: {reason}", src.display()))
        }
    }
}

/// What decoding a pixel and encoding its tiers may allocate, at most: the decoder's 16-bit RGB, the
/// 8-bit RGBA made of it, and what a RAW is developed through. A JPEG takes less. An estimate to share
/// memory by, not a bound on a hostile file, which `MAX_DECODE_PIXELS` is. A photo of 256 megapixels
/// takes nearly the whole of the smallest allowance.
const DECODE_BYTES_PER_PIXEL: u64 = 16;

/// What is left of that once a frame is decoded: its RGBA. Beside it the placeholder takes about a
/// megabyte and the thumbnail little more, whatever the size of the photo, and the preview
/// [`PREVIEW_BYTES_PER_PIXEL`].
pub(super) const FRAME_BYTES_PER_PIXEL: u64 = 4;

/// What making the preview may hold beside the frame, for each pixel of the preview: the reduced
/// frame, and what the encoder makes of it. 10.5 were measured.
const PREVIEW_BYTES_PER_PIXEL: u64 = 12;

/// What the tiers of a decoded `width` by `height` frame may hold while they are made, the frame
/// included.
pub(super) fn derive_bytes(width: u32, height: u32, previews: Previews) -> u64 {
    let area = |(width, height)| u64::from(width) * u64::from(height);
    let preview = match previews {
        Previews::Now => area(capped_dimensions(width, height, PREVIEW_LONG_EDGE)),
        Previews::Later => 0,
    };
    area((width, height)) * FRAME_BYTES_PER_PIXEL + preview * PREVIEW_BYTES_PER_PIXEL
}

/// Take memory from `allowance` for decoding `bytes`, and return how much. `None` where the run is
/// over. A still whose header does not read takes nothing, because its decoder stops there too.
pub(crate) fn allow_decode(bytes: &[u8], ext: &str, allowance: &dyn Allowance) -> Option<u64> {
    let probed = guarded("probe", || SystemDecoder.probe(bytes, ext));
    let pixels = probed.map_or(0, |still| {
        let (width, height) = still.stored_dimensions;
        u64::from(width) * u64::from(height)
    });
    let needed = pixels.saturating_mul(DECODE_BYTES_PER_PIXEL);
    allowance.take(needed).then_some(needed)
}

/// What reading the facts of a file of `size` bytes may hold, where the file itself is not held.
///
/// [`scan_exif`] can read a whole still, up to its limit. For a video it is the index and Rawshift's
/// list of the samples, some 50 bytes for each. A sample is larger than that in the file, and
/// [`video::READ_LIMIT`] is enough for 24 hours at 60 frames a second. Like
/// [`DECODE_BYTES_PER_PIXEL`], an estimate to share memory by: a damaged index can list more.
pub(super) fn facts_bytes(size: u64, is_video: bool) -> u64 {
    if is_video {
        size.min(video::READ_LIMIT)
    } else if size > MAX_HELD_STILL_BYTES {
        0
    } else {
        size
    }
}

/// A source as far as it can be taken without the workspace: staged, scanned and decoded. An import
/// does this for many files at once, ahead of the one it commits.
pub(crate) struct ReadSource {
    /// The file's bytes, which the import signs and keeps.
    pub(super) copy: Kept,
    pub(super) hash: Hash32,
    /// What the file is dated, from before its bytes were read. Of identical files, what the one is
    /// that dates the photo.
    pub(crate) times: FileTimes,
    pub(super) ext: String,
    pub(super) exif: ExifExtract,
    /// What the container of a video says of it. Nothing for another file.
    pub(super) video: VideoFacts,
    pub(super) still: Still,
    /// The picture to show meanwhile, or why there is none.
    pub(super) provisional: Option<std::result::Result<Vec<u8>, String>>,
    /// When the reading began, on the observer's clock.
    pub(super) began: Option<Duration>,
}

/// When the reading of a file began, on the clock of an observer that listens. `None` where nobody
/// does.
pub(crate) type Watched = Option<Duration>;

/// [`Watched`], for a file whose reading begins now.
pub(crate) fn watched_from_now(observer: Option<&dyn StageObserver>) -> Watched {
    observer.filter(|o| o.is_observed()).map(StageObserver::now)
}

/// How far a still has come.
pub(super) enum Still {
    Decoded(DecodedStill),
    Derived(DerivedStill),
}

impl Still {
    pub(super) fn derived(self, previews: Previews) -> DerivedStill {
        match self {
            Self::Decoded(decoded) => decoded.derive(previews),
            Self::Derived(derived) => derived,
        }
    }
}

impl ReadSource {
    /// Whether the file itself holds a capture time.
    pub(crate) fn says_when_taken(&self) -> bool {
        resolve_timezone(&self.exif).is_some()
    }

    /// [`read`](Self::read) `src` ahead of its turn. `None` where the run is over.
    pub(crate) fn read_ahead(
        staged: StagedSource,
        src: &Path,
        previews: Previews,
        watched: Watched,
        allowance: &dyn Allowance,
    ) -> Option<io::Result<Self>> {
        Self::read(staged, src, watched, Some((allowance, previews))).transpose()
    }

    /// Whether it has a copy in staging, and is not read from where it is.
    pub(crate) fn has_copy(&self) -> bool {
        matches!(self.copy, Kept::Copy(_))
    }

    /// What the camera wrote in the file, the time of a video included.
    pub(crate) fn exif(&self) -> &ExifExtract {
        &self.exif
    }

    /// The time the container of a video states.
    pub(crate) fn container_time(&self) -> Option<&ResolvedCapture> {
        self.video.container_time.as_ref()
    }

    /// Scan and decode the copy `staged` was made of `src`. With `ahead`, the tiers are encoded as
    /// well, and memory is taken from it first; `None` is then a run that is over. An observer that
    /// listens gets a picture to show.
    ///
    /// # Errors
    ///
    /// There is no copy, or it could not be read.
    pub(super) fn read(
        staged: StagedSource,
        src: &Path,
        watched: Watched,
        ahead: Option<(&dyn Allowance, Previews)>,
    ) -> io::Result<Option<Self>> {
        let StagedSource {
            hash,
            stat,
            times,
            copy,
            ..
        } = staged;
        let copy = copy?;
        let ext = original_ending(src);

        // **Bounded memory, whatever the file's size.** The original is never read whole for
        // its own sake: it was hashed and copied in one streamed pass, and the commit encrypts the
        // copy in another. A still this build can decode is the exception: the decoder takes it as
        // a buffer of at most `MAX_HELD_STILL_BYTES`, let go once it is decoded, and nothing else
        // holds a copy meanwhile. Whether a file is such a still is settled from its head alone,
        // exactly as the decoder's own gate settles it. The facts of another file are read within
        // `facts_bytes`: a still by `scan_exif`, and a video by its index.
        // In a run that relocates this is the source itself, whose reads can fail for a moment.
        let mut file = SourceFile::open(copy.path())?;
        let size = stat.len;
        let head = read_head(&mut file)?;
        let decodable = StillFormat::detect(&head, &ext).is_some_and(SystemDecoder::reads);
        let allowance = ahead.map(|(allowance, _)| allowance);
        let mut taken = 0;
        let mut scanned = None;
        let held = if decodable && size <= MAX_HELD_STILL_BYTES {
            taken = held_bytes(&mut file, size, &head)?;
            if !allowance.is_none_or(|allowance| allowance.take(taken)) {
                return Ok(None);
            }
            if is_held_for_exif(&head) {
                // The EXIF reader holds a copy of its own, which is gone before the decoder's.
                scanned = Some(scan_exif(copy.path(), size)?);
            }
            let mut held = Vec::with_capacity(usize::try_from(taken).unwrap_or(0));
            Read::by_ref(&mut file).take(taken).read_to_end(&mut held)?;
            Some(held)
        } else {
            None
        };
        // What the decoder is given is all it needs, also where the file goes on.
        let decoded_size = if held.is_some() { taken } else { size };
        tracing::debug!(
            decodable,
            size,
            held_bytes = held.as_ref().map_or(0, Vec::len),
            "import: source identified"
        );
        if let (Some(bytes), Some(allowance)) = (&held, allowance) {
            match allow_decode(bytes, &ext, allowance) {
                Some(decoding) => taken += decoding,
                None => return Ok(None),
            }
        }

        let is_video = is_video_file(&head, &ext);
        let facts = match &held {
            Some(_) => 0,
            None => facts_bytes(size, is_video),
        };
        if facts > 0 && !allowance.is_none_or(|allowance| allowance.take(facts)) {
            return Ok(None);
        }
        // Scan & extract: capture time, dimensions, and GPS from the file's EXIF, or the time and
        // the track of a video from its container. Missing values degrade cleanly (capture → what
        // `folded_capture` has next; the rest → absent). All from the copy: the source may be far
        // away.
        let (exif, video) = match &held {
            Some(bytes) => (
                scanned.unwrap_or_else(|| extract_exif_from_bytes(bytes)),
                VideoFacts::default(),
            ),
            None => scan_facts(copy.path(), size, file, is_video)?,
        };
        if let Some(allowance) = allowance.filter(|_| facts > 0) {
            // What was read is gone, and the facts are small.
            allowance.give_back(facts);
        }
        // The one pass over the pixels: it serves the thumbnail to show meanwhile and the signed
        // derivatives.
        let decoded = decode_still(&StillSource {
            // The whole picture for a held still; for anything else the file's head, which is all
            // the decoder's gate reads before it refuses.
            plaintext: held.as_deref().unwrap_or(&head),
            size: decoded_size,
            ext: &ext,
            src,
            exif: &exif,
        });
        drop(held);
        if let (Some((allowance, previews)), Ok(frame)) = (ahead, &decoded.decoded) {
            let left = derive_bytes(frame.width(), frame.height(), previews);
            let freed = taken.saturating_sub(left);
            allowance.give_back(freed);
            taken -= freed;
        }
        // Encoded now when read ahead, because the frame is large and has to go. Where the import
        // waits for this very file, the picture shows first.
        let derived = ahead.map(|(_, previews)| decoded.derive(previews));
        let provisional = watched
            .and(decoded.decoded.as_ref().ok())
            .map(|frame| provisional_of(frame, derived.as_ref()).map_err(|e| e.to_string()));
        let still = derived.map_or(Still::Decoded(decoded), Still::Derived);
        if let Some(allowance) = allowance {
            // The frame is gone, and what is left of the file is on disk.
            allowance.give_back(taken);
        }
        Ok(Some(Self {
            copy,
            hash,
            times,
            ext,
            exif,
            video,
            still,
            provisional,
            began: watched,
        }))
    }
}
