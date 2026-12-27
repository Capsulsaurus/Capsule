//! A still encoded for a plaintext export (SSoT: design/export § Options).
//!
//! Unlike a derivative, a rendition is plaintext at the size and quality the user chose. It carries
//! the source's colour profile, without which its colours would be wrong, and nothing else of what
//! the source embedded.

use std::io::Write as _;

use flate2::write::ZlibEncoder;
use flate2::{Compression, Crc};
use rawshift_image::core::metadata::ImageMetadata;
use rawshift_image::core::{BitDepth, ColorDescription, MetadataEmbedOptions, RgbImage};
use rawshift_image::formats::export::{
    CommonEncodeOptions, EncodeOptions, JpegEncodeConfig, PngEncodeConfig,
};
use rawshift_image::formats::{
    detect_standard_format, encode_rgb_image_to_vec, read_standard_image_metadata,
};

use super::decode::{Decoder as _, RawshiftDecoder, guarded};
use super::error::MediaError;
use super::resize::downscale_rgba8;
use crate::lqip::RgbaImage;

mod icc;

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

    fn options(self, common: CommonEncodeOptions) -> Option<EncodeOptions> {
        Some(match self {
            Self::Jpeg { quality } => EncodeOptions::Jpeg(JpegEncodeConfig {
                common,
                quality,
                ..JpegEncodeConfig::default()
            }),
            Self::Png => EncodeOptions::Png(PngEncodeConfig {
                common,
                ..PngEncodeConfig::default()
            }),
            #[cfg(feature = "media-linked-codecs")]
            Self::Jxl { quality } => {
                EncodeOptions::Jxl(rawshift_image::formats::export::JxlEncodeConfig {
                    common,
                    lossless: false,
                    distance: super::derivative::jxl_distance(f32::from(quality)),
                    ..Default::default()
                })
            }
            #[cfg(not(feature = "media-linked-codecs"))]
            Self::Jxl { .. } => return None,
        })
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

/// Decode the still in `bytes`, upright, and encode it as `format` within `size`.
///
/// # Errors
///
/// The [`MediaError`] of the step that failed; a panicking codec is one too.
#[tracing::instrument(level = "debug", skip_all, fields(bytes = bytes.len(), ext, ?format, ?size))]
pub fn render_still(
    bytes: &[u8],
    ext: &str,
    format: RenditionFormat,
    size: RenditionSize,
) -> Result<Vec<u8>, MediaError> {
    guarded("rendition", || {
        let decoded = RawshiftDecoder.decode(bytes, ext)?;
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
        let common = CommonEncodeOptions {
            metadata: MetadataEmbedOptions {
                embed_icc: profile.is_none(),
                ..MetadataEmbedOptions::none()
            },
            bit_depth: BitDepth::Eight,
            c2pa_reserve: None,
        };
        let options = format
            .options(common)
            .ok_or_else(|| failed("this build has no encoder for it".to_owned()))?;
        let image = widen(&frame).map_err(failed)?;
        let made = encode_rgb_image_to_vec(&image, &ImageMetadata::default(), &options)
            .map_err(|e| failed(e.to_string()))?;
        match profile {
            Some(profile) => with_profile(&made, format, &profile)
                .ok_or_else(|| failed("it cannot carry this photo's colour profile".to_owned())),
            None => Ok(made),
        }
    })
}

/// `made` with the source's colour `profile` in it. The encoders behind `rawshift-image` write
/// their own sRGB one and take no other, and the decoded samples are still in the source's
/// colours, so a wide-gamut photo would come out dull. `None` when the format has no place for it
/// here.
fn with_profile(made: &[u8], format: RenditionFormat, profile: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(made.len() + profile.len() + 64);
    match format {
        RenditionFormat::Jpeg { .. } => {
            // APP2 segments, numbered from 1, each at most 65,535 bytes with its header.
            let (start, rest) = made.split_at_checked(2)?;
            out.extend_from_slice(start);
            let chunks = profile.chunks(65_519);
            let count = u8::try_from(chunks.len()).ok()?;
            for (number, chunk) in (1..=count).zip(chunks) {
                let length = u16::try_from(chunk.len() + 16).ok()?;
                out.extend_from_slice(&[0xFF, 0xE2]);
                out.extend_from_slice(&length.to_be_bytes());
                out.extend_from_slice(b"ICC_PROFILE\0");
                out.extend_from_slice(&[number, count]);
                out.extend_from_slice(chunk);
            }
            out.extend_from_slice(rest);
        }
        RenditionFormat::Png => {
            // One `iCCP` chunk, which follows the signature and the 25 bytes of `IHDR`.
            let (start, rest) = made.split_at_checked(33)?;
            let mut chunk = b"iCCPICC Profile\0\0".to_vec();
            let mut deflate = ZlibEncoder::new(&mut chunk, Compression::default());
            deflate.write_all(profile).ok()?;
            deflate.finish().ok()?;
            let mut crc = Crc::new();
            crc.update(&chunk);
            out.extend_from_slice(start);
            let length = u32::try_from(chunk.len() - 4).ok()?;
            out.extend_from_slice(&length.to_be_bytes());
            out.extend_from_slice(&chunk);
            out.extend_from_slice(&crc.sum().to_be_bytes());
            out.extend_from_slice(rest);
        }
        // Its encoder describes the colours as sRGB inside the codestream.
        RenditionFormat::Jxl { .. } => {
            if !icc::is_srgb(profile) {
                return None;
            }
            out.extend_from_slice(made);
        }
    }
    Some(out)
}

fn widen(frame: &RgbaImage) -> Result<RgbImage, String> {
    let samples = frame.rgba.as_chunks::<4>().0.iter();
    let data = samples
        .flat_map(|px| [px[0], px[1], px[2]])
        .map(|sample| u16::from(sample) * 257)
        .collect();
    RgbImage::with_color(frame.width, frame.height, data, ColorDescription::SRGB)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;
