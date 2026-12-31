//! HEIC stills, whose pixels a decoder of the user's own system reads: the graphics card's (VAAPI)
//! or FFmpeg's, each opened at run time and never linked (design/licensing, L6).
//!
//! Both are C code or a driver, and break on a hostile or a damaged file in ways that
//! [`guarded`] cannot catch. So the work is in two halves. [`read_heic_pixels`] runs
//! them, in a process that may be lost. [`probe_heic`] and [`heic_still`] are Rust alone and run in
//! the program itself: the container's facts, and the still made of the pixels that came back.
//! [`RawshiftDecoder`] refuses a HEIC in every build, so no path leads
//! around the other process by accident. `capsule-library`'s `decoder` is what joins the two.
//!
//! The container says how the picture is turned, and upstream has applied that. The EXIF tag in a
//! phone's file says the same again, so it is not applied a second time. A grid of tiles comes out
//! as one picture, and only the primary image is read: a depth or a gain map is not the photo.

use rawshift_image::formats::{HeicDecodeConfig, heic_hw_decode_available};

use super::*;

/// What this computer has to read a HEIC with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeicDecoders {
    /// Whether a graphics card here decodes HEVC.
    pub hardware: bool,
    /// The version of the `libavcodec` that decodes HEVC, or why there is none.
    pub ffmpeg: Result<String, String>,
}

/// Why the system's decoders gave no pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeicRefusal {
    /// Whether they lack what the file needs, which says nothing against the file.
    pub unsupported: bool,
    /// What they said.
    pub reason: String,
}

/// Look for the system's HEVC decoders. Like [`read_heic_pixels`], this loads code from outside the
/// program and is for a process that may be lost.
#[must_use]
pub fn heic_decoders() -> HeicDecoders {
    HeicDecoders {
        hardware: heic_hw_decode_available(),
        ffmpeg: rawshift_libav::probe(rawshift_libav::Codec::Hevc)
            .map(|version| version.to_string())
            .map_err(|error| error.to_string()),
    }
}

/// The primary image of a HEIC, upright, with the system's decoders. Only for a process that may be
/// lost: see the module.
///
/// # Errors
///
/// What the decoders said.
pub fn read_heic_pixels(bytes: &[u8]) -> Result<RgbaImage, HeicRefusal> {
    let limits = DecodeLimits::new().with_max_pixels(MAX_DECODE_PIXELS);
    let options = DecodeOptions::Heic(HeicDecodeConfig { limits });
    decode_standard_image_with(bytes, &options)
        .map(|rgb| to_rgba8(&rgb))
        .map_err(|error| HeicRefusal {
            unsupported: error.is_unsupported(),
            reason: error.to_string(),
        })
}

/// [`probe`](super::Decoder::probe) for a HEIC. Its orientation is `None`, because what the
/// decoders give is upright.
///
/// # Errors
///
/// It is no HEIC, its header does not read, or it is past the pixel budget.
pub fn probe_heic(bytes: &[u8], ext: &str) -> Result<MediaMetadata, MediaError> {
    match StillFormat::detect(bytes, ext) {
        Some(StillFormat::Heic) => probe_standard(bytes, StillFormat::Heic),
        _ => Err(MediaError::NotAStillImage),
    }
}

/// The still whose file is `bytes` and whose pixels another process read as `image`. The process may
/// have been taken over by the file, so nothing about `image` is taken for granted.
///
/// # Errors
///
/// The pixels are not as many as their size says, or more than the budget.
pub fn heic_still(bytes: &[u8], image: RgbaImage) -> Result<DecodedImage, MediaError> {
    let format = StillFormat::Heic;
    let probed = probe_standard(bytes, format)?;
    let RgbaImage { width, height, .. } = image;
    if width == 0 || height == 0 {
        return Err(MediaError::ZeroDimension { width, height });
    }
    check_frame_budget(format, width, height, MAX_DECODE_PIXELS)?;
    let expected = u128::from(width) * u128::from(height) * 4;
    let actual = image.rgba.len() as u128;
    if actual != expected {
        return Err(MediaError::BufferLengthMismatch {
            format,
            width,
            height,
            expected,
            actual,
        });
    }
    Ok(DecodedImage {
        image,
        gamut: probed.gamut,
        to_srgb: to_srgb(bytes, format),
        orientation_applied: ORIENTATION_NORMAL,
        format,
    })
}

#[cfg(test)]
mod tests;
