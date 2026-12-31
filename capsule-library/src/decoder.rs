//! What reads the pixels of a still: Capsule's own decoder and, for a HEIC, one the user's system
//! has (design/thumbnails, B6).
//!
//! Capsule links no HEVC decoder. The two Linux programs open the system's at run time, the graphics
//! card's or FFmpeg's, in another process of the same program (`helper`). A file that crashes such
//! a decoder, or that it never finishes, then costs its picture and nothing else. A program that did
//! not call [`start`] has no such process, and to it a HEIC is a format without a codec.

use std::sync::{Mutex, MutexGuard, PoisonError};

use capsule_core::media::{
    DecodedImage, Decoder, MediaError, MediaMetadata, RawshiftDecoder, StillFormat,
};

#[cfg(feature = "media-heic-decode")]
mod ffmpeg;
#[cfg(feature = "media-heic-decode")]
mod helper;
mod place;

#[cfg(feature = "media-heic-decode")]
pub use self::helper::Helper;
pub use self::place::Place;

/// A picture of more pixels than this is decoded alone. Cameras stay below it but for the medium
/// format, and a HEIC of 200 megapixels takes 3 GB.
const LARGE_PIXELS: u64 = 64_000_000;

/// Who decodes a large picture. Nothing waits for anything else while it holds this, so whoever wants
/// it gets it.
static LARGE: Mutex<()> = Mutex::new(());

/// The turn to decode `bytes`, for as long as the answer lives. Waits while another thread decodes a
/// large picture and this one is large too. A RAW has none: to know its size a DNG would have to be
/// decoded, and its budget is smaller.
fn turn(bytes: &[u8], ext: &str) -> Option<MutexGuard<'static, ()>> {
    if StillFormat::detect(bytes, ext).is_none_or(StillFormat::is_raw) {
        return None;
    }
    let (width, height) = SystemDecoder.probe(bytes, ext).ok()?.stored_dimensions;
    let pixels = u64::from(width) * u64::from(height);
    if pixels <= LARGE_PIXELS {
        return None;
    }
    tracing::debug!(pixels, "decoder: a large picture waits for its turn");
    // A decoder that panicked left nothing behind the lock.
    let turn = LARGE.lock().unwrap_or_else(PoisonError::into_inner);
    tracing::debug!(pixels, "decoder: a large picture has its turn");
    Some(turn)
}

/// The decoder of every still a program shows, imports or exports. It decodes one large picture at a
/// time, whichever threads ask.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemDecoder;

impl Decoder for SystemDecoder {
    fn probe(&self, bytes: &[u8], ext: &str) -> Result<MediaMetadata, MediaError> {
        #[cfg(feature = "media-heic-decode")]
        if helper::is_heic(bytes, ext) {
            return helper::probe(bytes, ext);
        }
        RawshiftDecoder.probe(bytes, ext)
    }

    fn decode(&self, bytes: &[u8], ext: &str) -> Result<DecodedImage, MediaError> {
        let _turn = turn(bytes, ext);
        #[cfg(feature = "media-heic-decode")]
        if helper::is_heic(bytes, ext) {
            return helper::decode(bytes, ext);
        }
        RawshiftDecoder.decode(bytes, ext)
    }
}

impl SystemDecoder {
    /// Whether this program reads stills of `format` on this computer. The first question about HEIC
    /// starts the other process, to look for a decoder.
    #[must_use]
    pub fn reads(format: StillFormat) -> bool {
        #[cfg(feature = "media-heic-decode")]
        if format == StillFormat::Heic {
            return helper::reads();
        }
        format.is_decodable()
    }

    /// Note that a still of `format` was left without a picture, for [`heic_turned_away`]. A decode
    /// that is refused notes it by itself; this is for one that was not asked for.
    pub(crate) fn turn_away(format: StillFormat) {
        #[cfg(feature = "media-heic-decode")]
        if format == StillFormat::Heic {
            helper::turn_away();
        }
        #[cfg(not(feature = "media-heic-decode"))]
        let _ = format;
    }
}

/// What reads a HEIC on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeicReport {
    /// Whether the graphics card decodes HEVC.
    pub hardware: bool,
    /// The version of the FFmpeg library that decodes HEVC.
    pub ffmpeg: Option<String>,
    /// Why no FFmpeg does, in FFmpeg's and the loader's words.
    pub ffmpeg_missing: Option<String>,
    /// The FFmpeg library that was found, whether or not it decodes HEVC.
    pub library: Option<std::path::PathBuf>,
    /// An FFmpeg library of a version Capsule cannot use, where there is none of one it can.
    pub unfit: Option<UnfitFfmpeg>,
    /// Whether the decoders ended without an answer so often that they are no longer asked.
    pub given_up: bool,
    /// Where the program runs, which is what an installed FFmpeg belongs to.
    pub place: Place,
}

/// An FFmpeg library that is too old, or newer than this Capsule.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UnfitFfmpeg {
    /// The library.
    pub library: std::path::PathBuf,
    /// The version of FFmpeg it belongs to, such as 6.
    pub version: u32,
}

impl HeicReport {
    /// Whether there is a decoder.
    #[must_use]
    pub const fn is_readable(&self) -> bool {
        (self.hardware || self.ffmpeg.is_some()) && !self.given_up
    }
}

/// Call this first in `main`, before the program starts a thread or reads its arguments.
///
/// In the process that [`SystemDecoder`] starts to read a HEIC, this does that and ends it. In any
/// other it says that such processes can be started.
pub fn start() {
    #[cfg(feature = "media-heic-decode")]
    helper::start();
}

/// Read HEICs with `helper` and not with another process of this program. For tests.
#[cfg(feature = "media-heic-decode")]
#[doc(hidden)]
pub fn start_with(helper: Helper) {
    helper::install(helper);
}

/// Look what reads a HEIC here. `None` in a program that reads none anywhere.
#[must_use]
pub fn heic_report() -> Option<HeicReport> {
    #[cfg(feature = "media-heic-decode")]
    return helper::report();
    #[cfg(not(feature = "media-heic-decode"))]
    None
}

/// [`heic_report`], when a HEIC was left without a picture since the program started because nothing
/// here reads one. What a program tells the user, once.
#[must_use]
pub fn heic_turned_away() -> Option<HeicReport> {
    #[cfg(feature = "media-heic-decode")]
    return helper::turned_away();
    #[cfg(not(feature = "media-heic-decode"))]
    None
}

#[cfg(test)]
mod tests;
