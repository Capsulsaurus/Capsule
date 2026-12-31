//! A still encoded for a plaintext export (SSoT: design/export § Options).
//!
//! Unlike a derivative, a rendition is plaintext at the size and quality the user chose. It carries
//! the source's colour profile, without which its colours would be wrong, and nothing else of what
//! the source embedded.

use gamut_core::{Dimensions, EncodeImage as _, ImageRef, Rgb8};
use gamut_icc::{BuiltinProfile, IccProfile};
use gamut_jpeg::JpegEncoder;
use gamut_png::PngEncoder;
use rawshift_image::formats::{detect_standard_format, read_standard_image_metadata};

use super::decode::{Decoder, guarded};
use super::derivative::rgb8;
use super::error::MediaError;
use super::resize::downscale_rgba8;
use crate::lqip::RgbaImage;

pub(super) mod icc;

/// What a still can be exported as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenditionFormat {
    /// JPEG, at a quality from 1 to 100.
    Jpeg {
        /// The quality.
        quality: u8,
    },
    /// PNG, lossless.
    Png,
    /// JPEG XL, at a quality from 1 to 100. Only a build with `media-linked-codecs` writes it.
    Jxl {
        /// The quality.
        quality: u8,
    },
}

impl RenditionFormat {
    /// The file extension.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Jpeg { .. } => "jpg",
            Self::Png => "png",
            Self::Jxl { .. } => "jxl",
        }
    }

    /// Whether this build can write it.
    #[must_use]
    pub const fn is_available(self) -> bool {
        !matches!(self, Self::Jxl { .. }) || cfg!(feature = "media-linked-codecs")
    }
}

/// The largest a rendition may be. It is never made larger than the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenditionSize {
    /// As large as the source.
    Full,
    /// At most this long on its longer edge, in pixels.
    LongEdge(u32),
    /// At most this wide.
    Width(u32),
    /// At most this high.
    Height(u32),
}

impl RenditionSize {
    /// The long edge a `width` by `height` frame is reduced to.
    fn long_edge(self, width: u32, height: u32) -> u32 {
        let long = width.max(height);
        let scaled = |limit: u32, edge: u32| {
            let edge = u64::from(edge.max(1));
            let cap = u64::from(limit) * u64::from(long) / edge;
            u32::try_from(cap).unwrap_or(u32::MAX).max(1)
        };
        match self {
            Self::Full => long,
            Self::LongEdge(limit) => limit.max(1),
            Self::Width(limit) => scaled(limit, width),
            Self::Height(limit) => scaled(limit, height),
        }
    }
}

/// Decode the still in `bytes` with `decoder`, upright, and encode it as `format` within `size`.
///
/// # Errors
///
/// The [`MediaError`] of the step that failed; a panicking codec is one too.
#[tracing::instrument(level = "debug", skip_all, fields(bytes = bytes.len(), ext, ?format, ?size))]
pub fn render_still(
    decoder: &dyn Decoder,
    bytes: &[u8],
    ext: &str,
    format: RenditionFormat,
    size: RenditionSize,
) -> Result<Vec<u8>, MediaError> {
    guarded("rendition", || {
        let decoded = decoder.decode(bytes, ext)?;
        let cap = size.long_edge(decoded.width(), decoded.height());
        let frame = downscale_rgba8(&decoded.image, cap);
        let profile = if decoded.format.is_raw() {
            // Developed to sRGB; the profile a RAW holds is its preview's.
            None
        } else {
            detect_standard_format(bytes)
                .and_then(|source| read_standard_image_metadata(bytes, source).icc_profile)
        };
        let failed = |detail: String| MediaError::Rendition {
            format: format.extension(),
            detail,
        };
        // The rendition is RGB, so a profile of another colour space would describe nothing in it.
        // A grey one with sRGB's own tones says what sRGB says of equal channels.
        let profile = match profile {
            Some(profile) if icc::is_srgb_grey(&profile) => None,
            Some(profile) if !icc::is_rgb(&profile) => {
                return Err(failed(
                    "this photo's colour profile is not one for RGB".to_owned(),
                ));
            }
            profile => profile,
        };
        encode(&frame, format, profile.as_deref()).map_err(failed)
    })
}

/// `frame` as `format`, with the source's colour `profile` in it: the samples are still in the
/// source's colours, so a wide-gamut photo would come out dull without it. A source with none is
/// sRGB, and the file says so.
fn encode(
    frame: &RgbaImage,
    format: RenditionFormat,
    profile: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let refused = |e: gamut_core::Error| e.to_string();
    if let RenditionFormat::Jxl { quality } = format {
        // Written as sRGB inside the codestream.
        if profile.is_some_and(|profile| !icc::is_srgb(profile)) {
            return Err("it cannot carry this photo's colour profile".to_owned());
        }
        return encode_jxl(frame, quality);
    }
    let profile = match profile {
        Some(profile) => profile.to_vec(),
        None => IccProfile::builtin(BuiltinProfile::Srgb)
            .and_then(|srgb| srgb.to_bytes().ok())
            .ok_or("the sRGB profile cannot be written")?,
    };
    let rgb = rgb8(frame);
    let size = Dimensions::new(frame.width, frame.height).map_err(refused)?;
    let image = ImageRef::<Rgb8>::new(&rgb, size).map_err(refused)?;
    let mut bytes = Vec::new();
    match format {
        RenditionFormat::Jpeg { quality } => JpegEncoder::new()
            .with_quality(quality)
            .with_icc_profile(&profile)
            .encode_image(image, &mut bytes),
        _ => PngEncoder::new()
            .with_icc_profile(&profile)
            .encode_image(image, &mut bytes),
    }
    .map_err(refused)?;
    Ok(bytes)
}

#[cfg(feature = "media-linked-codecs")]
fn encode_jxl(frame: &RgbaImage, quality: u8) -> Result<Vec<u8>, String> {
    super::derivative::jxl_at_quality(frame, quality.into()).map_err(|e| e.to_string())
}

#[cfg(not(feature = "media-linked-codecs"))]
fn encode_jxl(_: &RgbaImage, _: u8) -> Result<Vec<u8>, String> {
    Err("this build has no encoder for it".to_owned())
}

#[cfg(test)]
pub(super) mod tests;
