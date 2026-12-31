//! `capsule decoders`: what reads a HEIC photo on this computer, and whether it reads one file.
//!
//! Capsule has no HEVC decoder of its own and uses the system's (design/thumbnails, B6). Which there
//! is depends on where the program runs, a container has other libraries than the computer it is on,
//! so everything said here names the place.

use std::path::{Path, PathBuf};
use std::time::Instant;

use capsule_core::media::{StillFormat, decode_guarded};
use capsule_library::decoder::{
    HeicReport, SystemDecoder, UnfitFfmpeg, heic_report, heic_turned_away,
};
use serde::Serialize;

use crate::docs::DocsReport;
use crate::failure::Failure;
use crate::output::{Report, tell};

/// What `capsule decoders --json` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct DecodersReport {
    /// What reads a HEIC here. Absent in a build that uses no decoder of the system.
    pub heic: Option<HeicDecoder>,
    /// What came of the file that was named.
    pub file: Option<Tried>,
}

/// What reads a HEIC here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct HeicDecoder {
    /// Whether anything does.
    pub readable: bool,
    /// Whether the graphics card has an HEVC decoder.
    pub hardware: bool,
    /// The version of the FFmpeg library that decodes HEVC.
    pub ffmpeg: Option<String>,
    /// Why no FFmpeg does, in FFmpeg's and the loader's words.
    pub ffmpeg_missing: Option<String>,
    /// The FFmpeg library that was found, whether or not it decodes HEVC.
    pub ffmpeg_library: Option<PathBuf>,
    /// An FFmpeg library whose version Capsule cannot use, where there is none of one it can.
    pub ffmpeg_unfit: Option<UnfitFfmpeg>,
    /// The system that Capsule runs in, by its own name.
    pub system: String,
    /// The container that Capsule runs in, such as a toolbox. Empty for one without a name.
    pub container: Option<String>,
}

/// One file that was tried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Tried {
    /// The file.
    pub path: PathBuf,
    /// Its width and height as it is shown, when it was read.
    pub dimensions: Option<(u32, u32)>,
    /// How long that took.
    pub milliseconds: u128,
    /// Why it was not read.
    pub error: Option<String>,
}

impl From<&HeicReport> for HeicDecoder {
    fn from(report: &HeicReport) -> Self {
        Self {
            readable: report.is_readable(),
            hardware: report.hardware,
            ffmpeg: report.ffmpeg.clone(),
            ffmpeg_missing: report.ffmpeg_missing.clone(),
            ffmpeg_library: report.library.clone(),
            ffmpeg_unfit: report.unfit.clone(),
            system: report.place.system.clone(),
            container: report.place.container.clone(),
        }
    }
}

impl Report for DecodersReport {
    /// The answer that there is no decoder is the answer that was asked for. A file that was named
    /// was to be read.
    fn shortfall(&self) -> Option<Failure> {
        let file = self.file.as_ref()?;
        let error = file.error.as_ref()?;
        Some(Failure::partial(format!(
            "{} was not read: {error}",
            file.path.display()
        )))
    }
}

/// Look what there is, and try `file` with it.
pub(crate) fn look(file: Option<&Path>) -> DecodersReport {
    // First, so that what it takes to look is no part of the time for the file.
    let heic = heic_report();
    let has_none = heic.as_ref().is_none_or(|heic| !heic.is_readable());
    let file = file.map(|path| try_one(path, has_none));
    DecodersReport {
        heic: heic.as_ref().map(Into::into),
        file,
    }
}

/// Read `path` as an import would. Where nothing reads a HEIC the decoder is not asked for one, or the
/// notice at the end of the command would say again what the report says.
fn try_one(path: &Path, no_heic: bool) -> Tried {
    let start = Instant::now();
    let ext = path.extension().unwrap_or_default();
    let ext = ext.to_string_lossy().to_lowercase();
    let read = std::fs::read(path)
        .map_err(|error| error.to_string())
        .and_then(|bytes| {
            if no_heic && StillFormat::detect(&bytes, &ext) == Some(StillFormat::Heic) {
                return Err("nothing here reads a HEIC".to_owned());
            }
            decode_guarded(&SystemDecoder, &bytes, &ext).map_err(|error| error.to_string())
        });
    let (dimensions, error) = match read {
        Ok(still) => (Some((still.width(), still.height())), None),
        Err(error) => (None, Some(error)),
    };
    Tried {
        path: path.to_owned(),
        dimensions,
        milliseconds: start.elapsed().as_millis(),
        error,
    }
}

/// The lines a person reads.
pub(crate) fn render(report: &DecodersReport) -> String {
    let mut lines = Vec::new();
    match &report.heic {
        None => lines.push("HEIC photos: this build does not read them.".to_owned()),
        Some(heic) => {
            lines.push(format!(
                "HEIC photos: {}",
                if heic.readable {
                    "Capsule can read them here."
                } else {
                    "nothing here reads them."
                }
            ));
            lines.push(format!("  Where:         {}", place(heic)));
            lines.push(format!(
                "  Graphics card: {}",
                if heic.hardware {
                    "decodes them (VAAPI)"
                } else {
                    "no HEVC decoder found (VAAPI)"
                }
            ));
            lines.push(format!("  FFmpeg:        {}", ffmpeg(heic)));
            if !heic.readable {
                lines.push(format!("  What to do:    {}", heic_guide()));
            }
        }
    }
    if let Some(file) = &report.file {
        lines.push(match (&file.dimensions, &file.error) {
            (Some((width, height)), _) => format!(
                "{}: read, {width} x {height}, in {} ms.",
                file.path.display(),
                file.milliseconds
            ),
            (None, error) => format!(
                "{}: not read: {}",
                file.path.display(),
                error.as_deref().unwrap_or_default()
            ),
        });
    }
    lines.push(String::new());
    lines.join("\n")
}

/// Where Capsule runs, in words.
fn place(heic: &HeicDecoder) -> String {
    let system = if heic.system.is_empty() {
        "a system without a name"
    } else {
        &heic.system
    };
    match heic.container.as_deref() {
        None => format!("{system}, not in a container"),
        Some("") => format!("a container, {system}"),
        Some(name) => format!("the container '{name}', {system}"),
    }
}

/// What was found of FFmpeg, in words.
fn ffmpeg(heic: &HeicDecoder) -> String {
    if let Some(UnfitFfmpeg { library, version }) = &heic.ffmpeg_unfit {
        return format!(
            "FFmpeg {version} is here ({}), and Capsule can use FFmpeg 7, 8 and 9",
            library.display()
        );
    }
    match (&heic.ffmpeg, &heic.ffmpeg_library) {
        (Some(version), Some(library)) => format!("{version}, {}", library.display()),
        (Some(version), None) => version.clone(),
        (None, Some(library)) => format!("{} has no HEVC decoder", library.display()),
        (None, None) => {
            "no libavcodec.so.61, .62 or .63 (FFmpeg 7, 8 or 9) where this system looks for libraries"
                .to_owned()
        }
    }
}

/// The page that says how to get a decoder of HEIC photos.
#[must_use]
pub fn heic_guide() -> String {
    format!(
        "{}guides/troubleshooting/#heic-photos-have-no-pictures",
        DocsReport::current().url()
    )
}

/// What is missing here to read a HEIC, and how to get it.
pub(crate) fn missing(heic: &HeicDecoder) -> String {
    format!(
        "What HEIC photos need, in {}:\n  Graphics card: no HEVC decoder found (VAAPI)\n  FFmpeg: \
         {}\n  How to get one: {}",
        place(heic),
        ffmpeg(heic),
        heic_guide()
    )
}

/// What to tell the user at the end of a command that left a HEIC without a picture because nothing
/// here reads one.
fn notice(report: &HeicReport) -> String {
    let heic = HeicDecoder::from(report);
    if report.given_up {
        return "HEIC photos got no pictures: the system's decoder stopped at many of them in a row. \
                An import stores the photos themselves safely all the same. \
                'capsule decoders FILE' tries one again."
            .to_owned();
    }
    format!(
        "HEIC photos got no pictures, because nothing reads them here, in {}.\n  Graphics card: no \
         HEVC decoder found (VAAPI)\n  FFmpeg: {}\nAn import stores the photos \
         themselves safely all the same. With a decoder, 'capsule library previews' makes the \
         pictures. How to get one: {}",
        place(&heic),
        ffmpeg(&heic),
        heic_guide()
    )
}

/// Say at the end of a command that it left a HEIC without a picture, if it did.
pub fn tell_heic_notice() {
    if let Some(report) = heic_turned_away() {
        tell(notice(&report));
    }
}

#[cfg(test)]
mod tests;
