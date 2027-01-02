//! The decode seam: bytes in, orientation-applied RGBA8 out.
//!
//! # The pipeline, and why each step is here
//!
//! 1. **Identify** ([`StillFormat::detect`]) — header first, so a `.jpg` that is really a HEIC
//!    is classified as HEIC.
//! 2. **Gate** ([`StillFormat::is_decodable`]) — refuse with a typed
//!    [`MediaError::UnsupportedFormat`] *before* touching a decoder, so a HEIC never reaches a
//!    stub that would return a less informative error.
//! 3. **Budget** ([`MAX_DECODE_PIXELS`]) — a header-only
//!    [`probe`](Decoder::probe) refuses an oversized frame before the decoder allocates. It has
//!    to be pre-decode: `rawshift-image` decodes to interleaved RGB `u16`, so the bomb is
//!    inside the decoder, not in Capsule's copy of the result. An AVIF's header size is its
//!    `ispe` box, a claim the AV1 frame need not honour, so its decoder is handed the budget too
//!    and holds the AV1 sequence header to it.
//! 4. **Decode**, then **apply the EXIF orientation** to the pixels, so the frame this module
//!    returns is always upright and its dimensions are the ones a viewer shows.
//! 5. **Normalise** to packed RGBA8, which is what [`crate::lqip`] and the downscale both take.
//!
//! # RAW: the same five steps through a different reader
//!
//! ARW, CR2, CR3, CRW, DNG, NEF and RAF do not go through `decode_standard_image`. They go through
//! `rawshift-image`'s `RawFile::open(..)` and `process(..)`, which runs black level, white
//! balance, demosaic, colour matrix, tone mapping, the file's default crop **and the EXIF
//! orientation** itself, then tags the result display-referred sRGB. So the RAW path differs at
//! three steps:
//!
//! - **Budget.** For all but a DNG, `RawFile::open` parses the IFDs and reads no pixels, so the probe
//!   *is* the open. The budget is checked against every frame the pipeline will allocate from
//!   the file's own claims — the sensor, the active area, the default crop and each tile — and
//!   every strip and tile byte range must lie inside the file, because the reader allocates each
//!   one at the length the file states before it reads a byte. The work is bounded as well as
//!   each allocation: a tile or strip must fit inside the sensor, and the file may list no more
//!   of them than the sensor's grid holds. A DNG's `open` instead decodes the whole raw image
//!   through gamut, which borrows each range in place, refuses one outside the file, a strip
//!   list longer than the rows, a tile list that is not the grid and a JPEG XL tile (ProRAW)
//!   whose codestream is not its tile's size, but allocates the image and each tile at their
//!   stated sizes. So before a DNG is opened, every image and tile any of its IFDs states is held
//!   to the budget, and after it the sensor, active area and crop are held as for an ARW. The
//!   eager reader decodes and keeps every other image IFD too, so their pixels are summed
//!   against the same budget, `SamplesPerPixel` is held to 4, and a lossless-JPEG chunk whose
//!   own header states more samples than its strip or tile is refused before the reader
//!   allocates for it (visualcommons/rawshift#82). Before any of them is opened, a no-allocation
//!   walk of the IFD chain (`tiff_bounds`, issue #644) refuses as [`MediaError::Decode`] any
//!   entry whose value needs more bytes than the file holds, and (issue #647) any IFD nested
//!   deeper than a recursive reader can safely follow. The same walk (issue #1324) holds the
//!   directories and values, the strips and tiles, and the pointers a file states to work
//!   budgets proportional to its length, and refuses a black-level pattern or a bad-pixel list
//!   stating more than a reader can hold it to. The DNG bounds apply to every file whose IFD0
//!   states `DNGVersion`, because the reader opens any such file as a DNG whatever its name.
//!   A RAF, a CR3 and a CRW are no TIFF, so the walk has nothing to read in them. The readers of a RAF
//!   and a CRW hold the whole file and borrow every range it states. A CR3's copies at most the first
//!   16 MiB of the file, to find its boxes, and 4 MiB of timed metadata, and holds what it copies out
//!   of the TIFF streams in them to the length of each. None of the three allocates for the image
//!   before it is decoded, at the sensor size that the budget has then held.
//! - **Orientation** is applied by `process` where the reader reports one, so it is named in
//!   `orientation_applied` and never applied a second time here. The CR2, CR3, CRW, NEF and RAF
//!   readers report none, so Capsule reads what the file states and applies it after `process`.
//! - **Unsupported variants defer.** A compression, a camera or a coding tool upstream has no
//!   decoder for is an error it marks as unsupported, and that is mapped to
//!   [`MediaError::UnsupportedFormat`] — `DeferredNoCodec`, backfillable when upstream grows the
//!   decoder — rather than [`MediaError::Decode`], which would report a known gap as a broken file.
//!
//! The processing options are upstream's defaults (the default tone curve among them) with two
//! exceptions.
//!
//! - **The demosaic** is the light one for the sensor's pattern: bilinear for Bayer, `Fast` for
//!   X-Trans. `DemosaicMethod::Auto` picks AMaZE for Bayer, which holds nine full-frame `f32`/`i32`
//!   planes alongside the raw and RGB buffers, about 44 bytes a pixel, which on a 61 Mpx frame is
//!   ~2.7 GB on a phone; bilinear holds none. Every frame this module produces feeds a downscaled
//!   derivative or the LQIP, where the edge artefacts do not survive the resample.
//! - **The colour** starts from the matrix upstream would pick, the file's or its camera
//!   database's, but Capsule scales it. Upstream applies the as-shot balance and then the plain
//!   inverse of the DNG `ColorMatrix`, which expects values that are not balanced, so a photo comes
//!   out magenta. The scaled matrix takes balanced values, so white is white in any light and in a
//!   clipped highlight (`balanced_color`).
//!
//! # Two lossy edges, both deliberate and both asserted
//!
//! - **Alpha is lost.** `rawshift-image`'s decode target is interleaved RGB `u16` with no alpha
//!   channel, and `decode_png` drops the alpha channel outright. Every frame this module
//!   returns is therefore opaque. Nothing downstream needs alpha — the LQIP is an opaque
//!   placeholder and the thumbnail is composited onto a grid — but a caller must not *assume*
//!   transparency survived, so a test pins the flattening rather than leaving it to be
//!   discovered.
//! - **16-bit is narrowed to 8** for everything but [`decode_frame`], which keeps the decoder's
//!   own depth for tools that measure. A JPEG has 8 to begin with, and [`RawshiftDecoder`] does not
//!   widen it on the way. `(sample >> 8) as u8` is the exact inverse of the crate's own
//!   `u8_to_u16` widening (`v * 257`), so an 8-bit source round-trips bit-exactly and only a
//!   genuinely deeper source loses its low byte. That is the same narrowing every encode
//!   backend in the crate performs anyway.
//!
//! # The panic guard
//!
//! [`decode_guarded`] wraps a [`Decoder`] call in [`std::panic::catch_unwind`]. It is a free
//! function over the trait rather than a detail inside [`RawshiftDecoder`] for one reason: a
//! test has to be able to prove the guard holds, and it can only do that by injecting a
//! [`Decoder`] that panics.

use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};

use gamut_core::{DecodeImage as _, ImageBuf, Rgb8};
use gamut_jpeg::JpegDecoder;
use rawshift_image::core::{ColorDescription, ColorPrimaries, Dimensions, Rect, RgbImage};
use rawshift_image::data::cameras::find_camera_calibration;
use rawshift_image::error::RawError;
use rawshift_image::formats::{
    AvifDecodeConfig, DecodeLimits, DecodeOptions, RawFile, StandardFormat, TiffDecodeConfig,
    decode_standard_image, decode_standard_image_with, probe_standard_image,
    read_standard_image_metadata,
};
use rawshift_image::processing::demosaic::XTransAlgorithm;
use rawshift_image::processing::{BayerAlgorithm, DemosaicMethod, ProcessingOptions};
use rawshift_image::transforms::compute_camera_to_srgb;
use rawshift_image::transforms::orientation::apply_orientation;

use super::canon::{cr3_ifd0, crw_orientation};
use super::detect::{MAX_DECODE_PIXELS, MAX_RAW_PIXELS, StillFormat};
use super::error::{FormatOp, MediaError};
use super::resize::{capped_dimensions, downscale_rgba8};
use super::srgb::ToSrgb;
use super::tiff_bounds::{IfdRefusal, IfdWalk, MAX_IFD_DEPTH, check_ifd_bounds};
use crate::lqip::{Gamut, RgbaImage};

#[cfg(feature = "media-heic-decode")]
pub(super) mod heic;

/// The EXIF orientation value meaning "already upright".
const ORIENTATION_NORMAL: u16 = 1;

/// What a header-only probe can say about a still, normalised onto Capsule's own types.
///
/// This is the "metadata normalisation" half of the module: `rawshift-image` reports a format,
/// a size, an optional bit depth and a colour space, plus (from a separate EXIF read) an
/// orientation. None of those types may appear in Capsule's public surface — they belong to a
/// pre-1.0 dependency — so each is mapped onto a Capsule type here, once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaMetadata {
    /// The identified format.
    pub format: StillFormat,
    /// Dimensions **as stored**, i.e. before the EXIF orientation is applied. A probe reads the
    /// codec header, which knows nothing about the orientation tag; the upright dimensions are
    /// what [`DecodedImage`] carries.
    pub stored_dimensions: (u32, u32),
    /// The EXIF orientation tag (1..=8), where the format carries one and it was readable.
    pub orientation: Option<u16>,
    /// Bits per channel, where the header exposes it cheaply.
    pub bit_depth: Option<u8>,
    /// The gamut [`crate::lqip::Lqip::encode`] is told to interpret the samples in.
    ///
    /// What the file says of itself, by its colour profile or its CICP values, and sRGB where it says
    /// nothing. Only the placeholder uses it; a derivative is converted to sRGB by the profile itself
    /// ([`DecodedImage::srgb_within`]). A RAW frame is sRGB because its development ends there.
    pub gamut: Gamut,
}

impl MediaMetadata {
    /// The dimensions a viewer shows: the stored ones, transposed when the orientation tag is
    /// one of the four quarter-turns (5, 6, 7, 8).
    pub const fn upright_dimensions(&self) -> (u32, u32) {
        let (width, height) = self.stored_dimensions;
        match self.orientation {
            Some(5..=8) => (height, width),
            _ => (width, height),
        }
    }
}

/// A decoded still: upright, opaque, packed RGBA8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    /// The pixels, `width * height * 4` bytes, alpha uniformly `255`.
    ///
    /// [`crate::lqip::RgbaImage`] rather than a new buffer type: it is already the shape
    /// [`crate::lqip::Lqip::encode`] and [`downscale_rgba8`] take, and
    /// it is unconditional, so no `media`-only type reaches the LQIP contract.
    pub image: RgbaImage,
    /// The source colour space this frame's samples are in.
    pub gamut: Gamut,
    /// What turns the samples into sRGB's; `None` where they are taken to be that.
    pub(super) to_srgb: Option<Box<ToSrgb>>,
    /// The EXIF orientation value that was **consumed** — the transform is already applied to
    /// `image`, so a renderer that rotates again is double-applying. `1` when the source
    /// carried no tag.
    pub orientation_applied: u16,
    /// The format the pixels came out of.
    pub format: StillFormat,
}

impl DecodedImage {
    /// Frame width in pixels, upright.
    pub const fn width(&self) -> u32 {
        self.image.width
    }

    /// Frame height in pixels, upright.
    pub const fn height(&self) -> u32 {
        self.image.height
    }

    /// The frame reduced to `max_long_edge` and in sRGB: what is shown, and what a derivative is
    /// made from. [`Self::image`] has the numbers of the file.
    #[must_use]
    pub fn srgb_within(&self, max_long_edge: u32) -> RgbaImage {
        let image = downscale_rgba8(&self.image, max_long_edge);
        shown_in_srgb(image, self.to_srgb.as_deref())
    }

    /// [`Self::srgb_within`] of a frame that nobody needs after it. One that fits is not copied:
    /// 200 megapixels are 800 MB.
    #[must_use]
    pub fn into_srgb_within(self, max_long_edge: u32) -> RgbaImage {
        let (width, height) = (self.image.width, self.image.height);
        let image = if capped_dimensions(width, height, max_long_edge) == (width, height) {
            self.image
        } else {
            downscale_rgba8(&self.image, max_long_edge)
        };
        shown_in_srgb(image, self.to_srgb.as_deref())
    }
}

/// `image` with its colours converted, after the reduction, which leaves far fewer pixels for it.
fn shown_in_srgb(mut image: RgbaImage, to_srgb: Option<&ToSrgb>) -> RgbaImage {
    if let Some(to_srgb) = to_srgb {
        to_srgb.apply(&mut image);
    }
    image
}

/// A decoded still at the depth it is decoded to: upright, opaque, interleaved RGB of 16 bits.
///
/// What an inspection tool measures ([Inspection Tools](https://docs/design/apps/shared/inspection-tools/)).
/// Everything shown or encoded takes [`DecodedImage`], the same frame narrowed to 8 bits.
#[derive(Clone, PartialEq, Eq)]
pub struct DecodedFrame {
    /// Width in pixels, upright.
    pub width: u32,
    /// Height in pixels, upright.
    pub height: u32,
    /// `width * height * 3` samples, row by row, display-referred sRGB. An 8-bit source is spread
    /// over the whole range (`v * 257`), so 255 is 65535 whatever the source's depth.
    pub rgb: Vec<u16>,
    /// Bits per channel in the file, where its header says so cheaply.
    pub source_depth: Option<u8>,
    /// Whether the samples are only taken to be sRGB: the decoder does not convert from a colour
    /// profile the file may carry. A RAW is rendered into sRGB, so for one this is `false`.
    pub srgb_assumed: bool,
    /// The EXIF orientation value that was consumed, as in [`DecodedImage`].
    pub orientation_applied: u16,
    /// The format the pixels came out of. A RAW one makes the frame a rendering of the sensor
    /// data and not the data.
    pub format: StillFormat,
}

impl std::fmt::Debug for DecodedFrame {
    // The pixels never reach the log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecodedFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("source_depth", &self.source_depth)
            .field("srgb_assumed", &self.srgb_assumed)
            .field("orientation_applied", &self.orientation_applied)
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

/// Decode a still at full depth, behind every bound and the unwind guard of [`decode_guarded`].
///
/// # Errors
///
/// As [`decode_guarded`].
pub fn decode_frame(bytes: &[u8], ext: &str) -> Result<DecodedFrame, MediaError> {
    guarded("frame decode", || {
        let (rgb, probed) = decode_rgb(bytes, ext)?;
        Ok(DecodedFrame {
            width: rgb.width(),
            height: rgb.height(),
            source_depth: probed.bit_depth,
            srgb_assumed: !probed.format.is_raw(),
            orientation_applied: probed.orientation.unwrap_or(ORIENTATION_NORMAL),
            format: probed.format,
            rgb: rgb.into_data(),
        })
    })
}

/// The still-decode seam.
///
/// A trait with exactly one production implementation ([`RawshiftDecoder`]), and that is the
/// point: the failure modes worth testing — a panicking decoder, a decoder that reports
/// dimensions its buffer does not match — cannot be produced from real bytes on demand, so they
/// are injected.
pub trait Decoder {
    /// Read the format, dimensions and orientation from the header without decoding pixels.
    ///
    /// # Errors
    /// [`MediaError::NotAStillImage`] when nothing recognisable is there,
    /// [`MediaError::UnsupportedFormat`] when the format has no decoder in this build, and
    /// [`MediaError::PixelBudgetExceeded`] when the header claims more than
    /// [`MAX_DECODE_PIXELS`].
    fn probe(&self, bytes: &[u8], ext: &str) -> Result<MediaMetadata, MediaError>;

    /// Decode to upright, packed RGBA8. Probes first, so every [`probe`](Self::probe) error is
    /// also a `decode` error.
    ///
    /// # Errors
    /// As [`probe`](Self::probe), plus [`MediaError::Decode`] when a supported format's bytes
    /// do not decode and [`MediaError::BufferLengthMismatch`] / [`MediaError::ZeroDimension`]
    /// when the decoder's own output is inconsistent.
    fn decode(&self, bytes: &[u8], ext: &str) -> Result<DecodedImage, MediaError>;
}

/// The `rawshift-image`-backed [`Decoder`] — the only production implementation.
#[derive(Debug, Clone, Copy, Default)]
pub struct RawshiftDecoder;

impl Decoder for RawshiftDecoder {
    #[tracing::instrument(level = "debug", skip_all, fields(bytes = bytes.len(), ext))]
    fn probe(&self, bytes: &[u8], ext: &str) -> Result<MediaMetadata, MediaError> {
        let format = gate(bytes, ext, FormatOp::Decode)?;
        if format.is_raw() {
            return open_raw(bytes, format).map(|(_, metadata)| metadata);
        }
        probe_standard(bytes, format)
    }

    #[tracing::instrument(level = "debug", skip_all, fields(bytes = bytes.len(), ext))]
    fn decode(&self, bytes: &[u8], ext: &str) -> Result<DecodedImage, MediaError> {
        let (image, probed) = if gate(bytes, ext, FormatOp::Decode)? == StillFormat::Jpeg {
            let probed = self.probe(bytes, ext)?;
            let orientation = probed.orientation.unwrap_or(ORIENTATION_NORMAL);
            (jpeg_rgba8(bytes, orientation)?, probed)
        } else {
            let (rgb, probed) = decode_rgb(bytes, ext)?;
            (to_rgba8(&rgb), probed)
        };
        Ok(DecodedImage {
            image,
            gamut: probed.gamut,
            to_srgb: to_srgb(bytes, probed.format),
            orientation_applied: probed.orientation.unwrap_or(ORIENTATION_NORMAL),
            format: probed.format,
        })
    }
}

/// [`Decoder::probe`] for a format that is no RAW.
fn probe_standard(bytes: &[u8], format: StillFormat) -> Result<MediaMetadata, MediaError> {
    let probe = probe_standard_image(bytes).map_err(|e| MediaError::Decode {
        format,
        detail: format!("header probe: {e}"),
    })?;
    let (width, height) = (probe.size.width(), probe.size.height());
    if width == 0 || height == 0 {
        return Err(MediaError::ZeroDimension { width, height });
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_DECODE_PIXELS {
        tracing::warn!(
            %format,
            width,
            height,
            pixels,
            limit = MAX_DECODE_PIXELS,
            "media: refusing an oversized still before the decoder allocates"
        );
        return Err(MediaError::PixelBudgetExceeded {
            pixels,
            limit: MAX_DECODE_PIXELS,
        });
    }
    let metadata = MediaMetadata {
        format,
        stored_dimensions: (width, height),
        orientation: orientation_of(bytes, format),
        bit_depth: probe.bit_depth,
        gamut: gamut_of(probe.color_space),
    };
    tracing::debug!(
        %format,
        width,
        height,
        orientation = ?metadata.orientation,
        bit_depth = ?metadata.bit_depth,
        gamut = ?metadata.gamut,
        "media: probed a still"
    );
    Ok(metadata)
}

/// Decode a still to upright RGB at the decoder's own depth, with what its header said.
fn decode_rgb(bytes: &[u8], ext: &str) -> Result<(RgbImage, MediaMetadata), MediaError> {
    let format = gate(bytes, ext, FormatOp::Decode)?;
    let (rgb, probed) = if format.is_raw() {
        develop_raw(bytes, format)?
    } else {
        let probed = RawshiftDecoder.probe(bytes, ext)?;
        let format = probed.format;
        let mut rgb = decode_standard(bytes, format, MAX_DECODE_PIXELS)
            .map_err(|e| decode_error(format, "decode", &e))?;
        check_rgb_buffer(&rgb, format)?;
        // The probe held the header's size to the budget, but a header can understate its frame, so
        // the decoded frame is held to it too before Capsule copies or resamples it.
        check_frame_budget(format, rgb.width(), rgb.height(), MAX_DECODE_PIXELS)?;
        if let Some(orientation) = probed.orientation.filter(|o| *o != ORIENTATION_NORMAL) {
            apply_orientation(&mut rgb, orientation);
            check_rgb_buffer(&rgb, format)?;
        }
        (rgb, probed)
    };
    tracing::debug!(
        format = %probed.format,
        width = rgb.width(),
        height = rgb.height(),
        orientation = ?probed.orientation,
        "media: decoded a still"
    );
    Ok((rgb, probed))
}

/// Run `decoder.decode` with the unwind boundary an import needs.
///
/// A pre-1.0 decoder fed untrusted bytes is exactly where a panic is plausible, and a missing
/// thumbnail must never be able to abort an import that has already written signed, encrypted
/// bytes. A caught unwind becomes [`MediaError::DecoderPanic`] — reported, not swallowed.
pub fn decode_guarded(
    decoder: &dyn Decoder,
    bytes: &[u8],
    ext: &str,
) -> Result<DecodedImage, MediaError> {
    guarded("decode", || decoder.decode(bytes, ext))
}

/// Run any fallible step of the still pipeline behind the same unwind boundary.
///
/// Public because its one caller, the derivative pipeline in `capsule-library`'s `lifecycle`, is
/// in another crate; the `catch_unwind` itself stays here, the one module the stateless core
/// sanctions it in.
///
/// Not just for `decode` — that is not the only third-party code the import path runs over pixels:
/// the placeholder goes through `chromahash` (also pre-1.0) and the derivative through the
/// encoder, and the module's promise is that *none* of them can abort an import — not that the
/// decoder specifically cannot. `stage` names the step in the warning so a caught panic is
/// attributable.
///
/// `AssertUnwindSafe` is sound for the callers here: each closure borrows shared slices and
/// stateless values, so a caught unwind cannot leave a Capsule-owned invariant torn.
pub fn guarded<T>(
    stage: &'static str,
    step: impl FnOnce() -> Result<T, MediaError>,
) -> Result<T, MediaError> {
    if let Ok(result) = catch_unwind(AssertUnwindSafe(step)) {
        return result;
    }
    tracing::warn!(
        stage,
        "media: a third-party codec panicked; the original is imported without a derivative"
    );
    Err(MediaError::DecoderPanic)
}

/// Identify a still and refuse anything this build has no codec for, before any decoder runs.
fn gate(bytes: &[u8], ext: &str, op: FormatOp) -> Result<StillFormat, MediaError> {
    let Some(format) = StillFormat::detect(bytes, ext) else {
        return Err(MediaError::NotAStillImage);
    };
    if !format.is_decodable() {
        return Err(MediaError::UnsupportedFormat { format, op });
    }
    Ok(format)
}

/// Refuse a decoded frame of more than `limit` pixels.
fn check_frame_budget(
    format: StillFormat,
    width: u32,
    height: u32,
    limit: u64,
) -> Result<(), MediaError> {
    let pixels = u64::from(width) * u64::from(height);
    if pixels > limit {
        tracing::warn!(
            %format,
            width,
            height,
            pixels,
            limit,
            "media: refusing a decoded frame larger than its header claimed and the budget allows"
        );
        return Err(MediaError::PixelBudgetExceeded { pixels, limit });
    }
    Ok(())
}

/// [`check_frame_budget`] over a decoded still, with the budget as a parameter so a test can
/// exceed it with a small frame.
#[cfg(test)]
pub(super) fn check_decoded_budget(decoded: &DecodedImage, limit: u64) -> Result<(), MediaError> {
    check_frame_budget(decoded.format, decoded.width(), decoded.height(), limit)
}

/// Decode a standard format within `limit` pixels.
///
/// The probe already held the size the header states to the budget. AVIF and TIFF take it again,
/// because their decoder can check it where the header is only a claim: an AVIF's `ispe` box
/// against its AV1 sequence header, and each tile of a TIFF, before anything is allocated.
pub(super) fn decode_standard(
    bytes: &[u8],
    format: StillFormat,
    limit: u64,
) -> Result<RgbImage, RawError> {
    let limits = DecodeLimits::new().with_max_pixels(limit);
    match format {
        StillFormat::Avif => {
            decode_standard_image_with(bytes, &DecodeOptions::Avif(AvifDecodeConfig { limits }))
        }
        StillFormat::Tiff => {
            decode_standard_image_with(bytes, &DecodeOptions::Tiff(TiffDecodeConfig { limits }))
        }
        _ => decode_standard_image(bytes, standard_format(format)),
    }
}

/// Map an upstream decode error onto Capsule's, keeping a known gap apart from a broken file.
///
/// Upstream says which it is ([`RawError::is_unsupported`]): a compression, a camera or a coding
/// tool nothing here decodes, such as AV1 film grain without a hardware decoder. That becomes the
/// backfillable [`MediaError::UnsupportedFormat`], and everything else is a real decode failure.
pub(super) fn decode_error(
    format: StillFormat,
    stage: &'static str,
    error: &RawError,
) -> MediaError {
    if error.is_unsupported() {
        tracing::warn!(
            %format,
            stage,
            reason = %error,
            "media: rawshift-image has no decoder for this variant; deferring"
        );
        return MediaError::UnsupportedFormat {
            format,
            op: FormatOp::Decode,
        };
    }
    MediaError::Decode {
        format,
        detail: format!("{stage}: {error}"),
    }
}

/// A RAW file opened over the caller's bytes.
type OpenRaw<'a> = RawFile<Cursor<&'a [u8]>>;

/// The options a RAW decode runs with: upstream's defaults, except the two the module docs give
/// reasons for. The demosaic is the light one for the sensor's pattern, and the white balance and
/// the camera matrix are the pair [`balanced_color`] gives.
fn raw_processing_options(raw: &OpenRaw<'_>) -> ProcessingOptions {
    let demosaic = match raw {
        RawFile::Raf(raf) if raf.metadata().is_some_and(|m| m.xtrans_pattern.is_some()) => {
            DemosaicMethod::XTrans(XTransAlgorithm::Fast)
        }
        _ => DemosaicMethod::Bayer(BayerAlgorithm::Bilinear),
    };
    let options = ProcessingOptions::new().demosaic(demosaic);
    // The matrix `process` would pick, in its order.
    let metadata = raw.metadata();
    let color = &metadata.dng_color;
    let matrix = color.color_matrix_2.or(color.color_matrix_1).or_else(|| {
        let model = &metadata.camera.model;
        if model.is_empty() {
            return None;
        }
        let known = find_camera_calibration(model)?;
        known.color_matrix_2.or(known.color_matrix_1)
    });
    let Some(((r, g, b), matrix)) =
        matrix.and_then(|matrix| balanced_color(&matrix, color.as_shot_neutral))
    else {
        return options;
    };
    tracing::debug!(r, g, b, "media: balancing a RAW to its as-shot neutral");
    options.white_balance(r, g, b).color_matrix(matrix)
}

/// D65 white in CIE XYZ, which is white in sRGB.
const D65_XYZ: [f64; 3] = [0.950_47, 1.0, 1.088_83];

/// The white balance and the camera-to-sRGB matrix that take `as_shot_neutral`, the camera's own
/// values for white under the light of the scene, to white.
///
/// `xyz_to_camera` is a DNG `ColorMatrix`. Its inverse alone takes only D65 white to white, so it
/// is not a balance for any other light, and it takes a clipped highlight (all channels full) to
/// magenta. So the balance brings the scene's white to equal channels, and the matrix is scaled to
/// take equal channels to white. The smallest gain is 1, so a sample that is full stays full, and
/// upstream clamps there: a clipped highlight is white. A file that states no neutral is balanced
/// for D65.
///
/// `None` when the matrix has no inverse or gives a white no camera records; `process` then does
/// what it does by default.
pub(super) fn balanced_color(
    xyz_to_camera: &[f64; 9],
    as_shot_neutral: Option<[f64; 3]>,
) -> Option<((f32, f32, f32), [f32; 9])> {
    let usable = |v: &[f64; 3]| v.iter().all(|c| c.is_finite() && *c > 0.0);
    let to_srgb = compute_camera_to_srgb(xyz_to_camera)?;
    let camera_white: [f64; 3] = std::array::from_fn(|row| {
        (0..3)
            .map(|col| xyz_to_camera[row * 3 + col] * D65_XYZ[col])
            .sum()
    });
    if !usable(&camera_white) {
        return None;
    }

    // Each row is divided by its sum, which is 1 already but for the matrix's own rounding.
    let mut matrix = [0.0_f32; 9];
    let rows = to_srgb.as_chunks::<3>().0;
    for (out, row) in matrix.as_chunks_mut::<3>().0.iter_mut().zip(rows) {
        let scaled: [f64; 3] = std::array::from_fn(|i| f64::from(row[i]) * camera_white[i]);
        let sum: f64 = scaled.iter().sum();
        if !sum.is_finite() || sum <= 0.0 {
            return None;
        }
        for (value, scaled) in out.iter_mut().zip(scaled) {
            *value = (scaled / sum) as f32;
        }
    }

    let neutral = as_shot_neutral.filter(usable).unwrap_or(camera_white);
    let brightest = neutral.iter().copied().fold(0.0, f64::max);
    let [r, g, b] = neutral.map(|c| (brightest / c) as f32);
    Some(((r, g, b), matrix))
}

/// What a RAW file's own metadata claims about the buffers decoding it will allocate.
///
/// Gathered once per family, from the crate's per-family metadata rather than its unified
/// `ImageMetadata` (which carries no sensor size and no strip or tile layout), so the budget,
/// the byte-range check and the probe all read the same numbers.
#[derive(Debug)]
struct RawLayout {
    /// The full sensor frame `develop_raw` allocates.
    sensor: (u32, u32),
    /// The active area (`x`, `y`, `w`, `h`) the demosaic allocates and indexes the sensor by.
    active: (u32, u32, u32, u32),
    /// The default crop (`x`, `y`, `w`, `h`), relative to the active area, that `process`
    /// applies when it fits.
    crop: Option<(u32, u32, u32, u32)>,
    /// The frame each range decodes into, as the file declares it: the tile size, or a strip's
    /// sensor width by its rows per strip (the whole sensor where it states none). The reader
    /// places range `i` on this grid, so the grid also bounds how many ranges there can be.
    unit_size: (u32, u32),
    /// `"strip"` or `"tile"`: what [`ranges`](Self::ranges) holds, for the error detail.
    unit: &'static str,
    /// Every strip or tile as `(offset, length)`, each of which the reader allocates at the
    /// stated length before it reads. Empty for a DNG, whose reader no longer reports its ranges
    /// and checks them itself without allocating them (see [`raw_layout`]).
    ranges: Vec<(u64, u64)>,
    /// Whether the reader checks the ranges itself rather than reporting them: true for the DNG
    /// reader, whichever extension the file came with.
    reader_checks_ranges: bool,
    bit_depth: u8,
    orientation: Option<u16>,
}

impl RawLayout {
    /// The frame `process` returns before orienting it: the active area, or the default crop
    /// where it fits inside it. This is what [`MediaMetadata::stored_dimensions`] reports for a
    /// RAW, because the sensor's masked border is never shown.
    fn rendered(&self) -> (u32, u32) {
        let (_, _, width, height) = self.active;
        match self.crop {
            Some((x, y, w, h))
                if u64::from(x) + u64::from(w) <= u64::from(width)
                    && u64::from(y) + u64::from(h) <= u64::from(height) =>
            {
                (w, h)
            }
            _ => (width, height),
        }
    }
}

/// Read the layout out of whichever family `RawFile::open` identified.
///
/// The match is exhaustive over the families this build enables, with no wildcard, on purpose:
/// enabling another family is then a compile error here until its layout — and so its budget — is
/// written.
///
/// `max_tile` is the IFD walk's [`IfdWalk::max_tile`](super::tiff_bounds::IfdWalk::max_tile),
/// which stands in for the DNG tile size the reader no longer reports.
fn raw_layout(
    raw: &OpenRaw<'_>,
    format: StillFormat,
    max_tile: (u64, u64),
) -> Result<RawLayout, MediaError> {
    let missing = || MediaError::Decode {
        format,
        detail: "RAW reader returned no metadata".to_owned(),
    };
    let pairs = |offsets: &[u64], lengths: &[u64]| -> Vec<(u64, u64)> {
        offsets
            .iter()
            .copied()
            .zip(lengths.iter().copied())
            .collect()
    };
    // CR2, CR3, CRW, NEF and RAF: one stream covering the whole sensor. None of them reports an
    // orientation (see `unapplied_orientation`).
    let one_stream = |sensor: Dimensions, area: Rect, offset, length, bit_depth| RawLayout {
        sensor: (sensor.width(), sensor.height()),
        active: (
            area.origin.x,
            area.origin.y,
            area.size.width(),
            area.size.height(),
        ),
        crop: None,
        unit_size: (sensor.width(), sensor.height()),
        unit: "strip",
        ranges: vec![(offset, length)],
        reader_checks_ranges: false,
        bit_depth,
        orientation: None,
    };
    Ok(match raw {
        RawFile::Cr2(cr2) => {
            let m = cr2.metadata().ok_or_else(missing)?;
            one_stream(
                m.sensor_size,
                m.active_area,
                m.raw_data_offset,
                m.raw_data_size,
                m.bit_depth,
            )
        }
        RawFile::Cr3(cr3) => {
            let m = cr3.metadata().ok_or_else(missing)?;
            // Only a file without a track of sensor data states no size. The size is the one the
            // decoder allocates from, and its tiles lie inside the one stream.
            let Some((sensor, area)) = m.sensor_size.zip(m.active_area) else {
                return Err(MediaError::Decode {
                    format,
                    detail: "CR3 file states no sensor size".to_owned(),
                });
            };
            one_stream(
                sensor,
                area,
                m.raw_data_offset,
                m.raw_data_size,
                m.bit_depth,
            )
        }
        RawFile::Crw(crw) => {
            let m = crw.metadata().ok_or_else(missing)?;
            one_stream(
                m.sensor_size,
                m.active_area,
                m.raw_data_offset,
                m.raw_data_size,
                m.bit_depth,
            )
        }
        RawFile::Nef(nef) => {
            let m = nef.metadata().ok_or_else(missing)?;
            one_stream(
                m.sensor_size,
                m.active_area,
                m.raw_data_offset,
                m.raw_data_size,
                m.bit_depth,
            )
        }
        RawFile::Raf(raf) => {
            let m = raf.metadata().ok_or_else(missing)?;
            one_stream(
                m.sensor_size,
                m.active_area,
                m.raw_data_offset,
                m.raw_data_size,
                m.bit_depth,
            )
        }
        RawFile::Arw(arw) => {
            let m = arw.metadata().ok_or_else(missing)?;
            let tiled = !m.tile_offsets.is_empty() && m.tile_width > 0 && m.tile_height > 0;
            RawLayout {
                sensor: (m.sensor_size.width(), m.sensor_size.height()),
                active: (
                    m.active_area.origin.x,
                    m.active_area.origin.y,
                    m.active_area.size.width(),
                    m.active_area.size.height(),
                ),
                // ARW's crop tags *are* its active area; `process` applies no second crop.
                crop: None,
                // An untiled ARW is one LJPEG stream covering the whole sensor.
                unit_size: if tiled {
                    (m.tile_width, m.tile_height)
                } else {
                    (m.sensor_size.width(), m.sensor_size.height())
                },
                unit: if tiled { "tile" } else { "strip" },
                ranges: if tiled {
                    pairs(&m.tile_offsets, &m.tile_byte_counts)
                } else {
                    vec![(m.raw_data_offset, m.raw_data_size)]
                },
                reader_checks_ranges: false,
                bit_depth: m.bit_depth,
                orientation: m.orientation,
            }
        }
        RawFile::Dng(dng) => {
            let m = dng.metadata().ok_or_else(missing)?;
            // `DngMetadata` no longer reports the strip or tile layout: gamut's DNG reader
            // resolves it at decode, refusing a range outside the file, a strip list longer than
            // the rows and a tile list that does not match the grid, and borrowing each range
            // rather than allocating it. What it does not bound is a tile's own size, which it
            // decodes into before placing it, so the tile size is taken from the IFD walk's
            // largest stated `TileWidth` and `TileLength` and held to the sensor below. A
            // stripped DNG's strips are at most the sensor's width by its height.
            let (tile_w, tile_h) = max_tile;
            let tiled = tile_w > 0 || tile_h > 0;
            let clamp = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
            let (sensor_w, sensor_h) = (m.sensor_size.width(), m.sensor_size.height());
            RawLayout {
                sensor: (sensor_w, sensor_h),
                active: m.active_area.map_or((0, 0, sensor_w, sensor_h), |area| {
                    (
                        area.origin.x,
                        area.origin.y,
                        area.size.width(),
                        area.size.height(),
                    )
                }),
                crop: m
                    .default_crop_origin
                    .zip(m.default_crop_size)
                    .map(|((x, y), (w, h))| (x, y, w, h)),
                unit_size: if tiled {
                    (clamp(tile_w), clamp(tile_h))
                } else {
                    (sensor_w, sensor_h)
                },
                unit: if tiled { "tile" } else { "strip" },
                // Upstream checks the ranges themselves; see above.
                ranges: Vec::new(),
                reader_checks_ranges: true,
                bit_depth: m.bit_depth,
                orientation: m.orientation,
            }
        }
    })
}

/// Hold a DNG's stated frames to the budget before `RawFile::open`, which for a DNG decodes the
/// whole raw image (gamut's reader is eager) and so allocates for the image and each tile at
/// the sizes the file states before Capsule can read a layout back.
///
/// The bound is taken from the IFD walk rather than from the reader: the largest image any IFD
/// states, and the largest tile width and length any IFD states. Every IFD's image is held, the
/// raw one among them, because which IFD is the raw image is the reader's choice. ARW's reader
/// reads no pixels at open, so its layout is checked after it, by [`check_raw_layout`].
///
/// The reader also decodes and keeps every other IFD that locates strips or tiles, at
/// `SamplesPerPixel` `u16` samples a pixel, so those pixels together are held to the same budget
/// and `SamplesPerPixel` to [`MAX_DNG_SAMPLES_PER_PIXEL`]: what the reader keeps is then at most
/// the budget at four samples a pixel. A lossless-JPEG chunk is allocated at its own SOF3 header's
/// size before the reader checks it (visualcommons/rawshift#82), so a header stating more samples
/// than its strip or tile holds is refused. A real file never states one, and the reader would
/// refuse it after decoding.
///
/// Applied to every file the reader opens as a DNG, which is any whose IFD0 states `DNGVersion`
/// ([`IfdWalk::dng`]) whatever its extension, as well as to every `.dng`: a DNG named `.arw` is
/// opened by the eager reader all the same.
fn check_eager_raw_frames(
    format: StillFormat,
    walk: &IfdWalk,
    limit: u64,
) -> Result<(), MediaError> {
    if format != StillFormat::Dng && !walk.dng {
        return Ok(());
    }
    let clamp = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
    let (width, height) = walk.max_image;
    if (width, height) != (0, 0) {
        check_raw_frame(format, "image", (clamp(width), clamp(height)), limit)?;
    }
    let (tile_w, tile_h) = walk.max_tile;
    if tile_w > 0 || tile_h > 0 {
        check_raw_frame(format, "tile", (clamp(tile_w), clamp(tile_h)), limit)?;
    }
    if walk.max_samples_per_pixel > MAX_DNG_SAMPLES_PER_PIXEL {
        tracing::warn!(
            %format,
            samples_per_pixel = walk.max_samples_per_pixel,
            max = MAX_DNG_SAMPLES_PER_PIXEL,
            "media: refusing a DNG image stating more samples a pixel than any DNG image holds"
        );
        return Err(MediaError::Decode {
            format,
            detail: format!(
                "RAW image states {} samples per pixel, past the {MAX_DNG_SAMPLES_PER_PIXEL} a \
                 DNG image holds",
                walk.max_samples_per_pixel
            ),
        });
    }
    if walk.decode_pixels > limit {
        tracing::warn!(
            %format,
            pixels = walk.decode_pixels,
            limit,
            "media: refusing a DNG whose images together exceed the decode budget before the \
             eager reader allocates them"
        );
        return Err(MediaError::PixelBudgetExceeded {
            pixels: walk.decode_pixels,
            limit,
        });
    }
    if let Some(overrun) = walk.ljpeg_overrun {
        tracing::warn!(
            %format,
            ifd_offset = overrun.ifd_offset,
            chunk = overrun.chunk,
            samples = overrun.samples,
            capacity = overrun.capacity,
            "media: refusing a DNG whose lossless-JPEG chunk header states more samples than its \
             strip or tile holds"
        );
        return Err(MediaError::Decode {
            format,
            detail: format!("RAW {overrun}"),
        });
    }
    Ok(())
}

/// The most `SamplesPerPixel` a DNG image IFD may state: a CFA raw holds 1, a linear raw or an
/// RGB preview 3, and a lossless-JPEG stream carries at most 4 components.
const MAX_DNG_SAMPLES_PER_PIXEL: u64 = 4;

/// Refuse a frame the RAW pipeline would allocate for that is empty or over `limit` pixels.
fn check_raw_frame(
    format: StillFormat,
    frame: &'static str,
    (width, height): (u32, u32),
    limit: u64,
) -> Result<(), MediaError> {
    if width == 0 || height == 0 {
        return Err(MediaError::ZeroDimension { width, height });
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > limit {
        tracing::warn!(
            %format,
            frame,
            width,
            height,
            pixels,
            limit,
            "media: refusing an oversized RAW frame before the decoder allocates"
        );
        return Err(MediaError::PixelBudgetExceeded { pixels, limit });
    }
    Ok(())
}

/// Hold a RAW layout to the decode budget and to the bytes actually present.
///
/// Every check here is against a claim the file makes and the reader would otherwise trust:
/// it allocates the sensor, the active area, each tile and each strip or tile read buffer at
/// the size the file states, and an allocation failure aborts rather than unwinds, so
/// [`decode_guarded`] cannot catch it. Indexing faults (an active area outside the sensor) do
/// unwind, but are refused here too so they report as a decode failure rather than a panic.
///
/// The number of decodes is held too, not only the size of each: every strip or tile must fit
/// the sensor, and there may be no more of them than the sensor's grid of that size holds.
fn check_raw_layout(
    bytes: &[u8],
    format: StillFormat,
    layout: &RawLayout,
    limit: u64,
) -> Result<(), MediaError> {
    let (x, y, width, height) = layout.active;
    check_raw_frame(format, "sensor", layout.sensor, limit)?;
    check_raw_frame(format, "active area", (width, height), limit)?;
    if let Some((_, _, crop_w, crop_h)) = layout.crop {
        check_raw_frame(format, "default crop", (crop_w, crop_h), limit)?;
    }
    check_raw_frame(format, layout.unit, layout.unit_size, limit)?;
    let (sensor_w, sensor_h) = layout.sensor;
    let unit = layout.unit;
    let (unit_w, unit_h) = layout.unit_size;
    if unit_w > sensor_w || unit_h > sensor_h {
        return Err(MediaError::Decode {
            format,
            detail: format!(
                "{unit} size {unit_w}x{unit_h} exceeds the {sensor_w}x{sensor_h} sensor"
            ),
        });
    }
    // The reader places range `i` at column `i % across`, row `i / across`; anything past the
    // grid is a range it would decode in full and then place nowhere (or underflow on).
    let grid = u64::from(sensor_w.div_ceil(unit_w)) * u64::from(sensor_h.div_ceil(unit_h));
    let count = layout.ranges.len() as u64;
    if count > grid {
        return Err(MediaError::Decode {
            format,
            detail: format!(
                "{count} {unit}s listed, but a {sensor_w}x{sensor_h} sensor holds at most \
                 {grid} {unit}s of {unit_w}x{unit_h}"
            ),
        });
    }
    if u64::from(x) + u64::from(width) > u64::from(sensor_w)
        || u64::from(y) + u64::from(height) > u64::from(sensor_h)
    {
        return Err(MediaError::Decode {
            format,
            detail: format!(
                "active area {width}x{height} at ({x}, {y}) lies outside the \
                 {sensor_w}x{sensor_h} sensor"
            ),
        });
    }
    // A DNG's ranges are its reader's to check (see `raw_layout`), so only the families that
    // report them can be refused for listing none. Which reader that was is the reader's choice,
    // not the extension's: a DNG named `.arw` is read as a DNG.
    if layout.ranges.is_empty() && !layout.reader_checks_ranges {
        return Err(MediaError::Decode {
            format,
            detail: "RAW file locates no strip or tile data".to_owned(),
        });
    }
    let file_len = bytes.len() as u64;
    // A JPEG XL tile (ProRAW) is a DNG's, whose ranges its reader checks: it refuses a
    // codestream whose header is not its tile's size before decoding it.
    for (index, &(offset, length)) in layout.ranges.iter().enumerate() {
        if offset.checked_add(length).is_none_or(|end| end > file_len) {
            return Err(MediaError::Decode {
                format,
                detail: format!(
                    "{unit} {index} ({length} bytes at {offset}) runs past the {file_len}-byte file"
                ),
            });
        }
    }
    Ok(())
}

/// Probe a RAW still against an arbitrary pixel budget.
///
/// `pub(super)` so the tests can drive the budget with a limit a small fixture can exceed, the
/// way they drive `check_avif_frames`; production always goes through [`open_raw`] at
/// [`MAX_RAW_PIXELS`].
#[cfg(test)]
pub(super) fn probe_raw(
    bytes: &[u8],
    format: StillFormat,
    limit: u64,
) -> Result<MediaMetadata, MediaError> {
    open_raw_within(bytes, format, limit).map(|(_, metadata)| metadata)
}

/// Open a RAW still and probe it: parse the IFDs, read the layout, and hold it to the budget.
/// Reads no pixels. The opened file is returned so [`develop_raw`] does not parse it twice.
fn open_raw(bytes: &[u8], format: StillFormat) -> Result<(OpenRaw<'_>, MediaMetadata), MediaError> {
    open_raw_within(bytes, format, MAX_RAW_PIXELS)
}

/// [`open_raw`] with the budget as a parameter.
fn open_raw_within(
    bytes: &[u8],
    format: StillFormat,
    limit: u64,
) -> Result<(OpenRaw<'_>, MediaMetadata), MediaError> {
    // Before `open`, because `open` allocates each IFD entry's value at the count the entry
    // claims, and recurses into nested IFDs with no depth limit; see `tiff_bounds`.
    let walk = check_ifd_bounds(bytes).map_err(|refusal| {
        match &refusal {
            IfdRefusal::Oversized(oversized) => tracing::warn!(
                %format,
                ifd_offset = oversized.ifd_offset,
                tag = oversized.tag,
                data_type = oversized.data_type,
                count = oversized.count,
                file_len = oversized.file_len,
                "media: refused a RAW still whose IFD entry claims more than the file holds"
            ),
            IfdRefusal::TooDeep(deep) => tracing::warn!(
                %format,
                ifd_offset = deep.ifd_offset,
                depth = deep.depth,
                max_depth = MAX_IFD_DEPTH,
                "media: refused a RAW still whose IFDs nest past the depth bound"
            ),
            IfdRefusal::ScanBudget(scan) => tracing::warn!(
                %format,
                ifd_offset = scan.ifd_offset,
                chunk = scan.chunk,
                budget = scan.budget,
                "media: refused a RAW still whose lossless-JPEG chunks exhaust the header scan's \
                 budget"
            ),
            IfdRefusal::Exhausted(exhausted) => tracing::warn!(
                %format,
                budget = ?exhausted.budget,
                at = exhausted.at,
                limit = exhausted.limit,
                "media: refused a RAW still whose directories, image data or pointers exhaust \
                 the IFD walk's work budget"
            ),
            IfdRefusal::Unbounded(unbounded) => tracing::warn!(
                %format,
                ifd_offset = unbounded.ifd_offset,
                tag = unbounded.tag,
                stated = unbounded.stated,
                limit = unbounded.limit,
                "media: refused a RAW still stating a count its reader would allocate from \
                 without bound"
            ),
        }
        MediaError::Decode {
            format,
            detail: format!("RAW IFD bounds: {refusal}"),
        }
    })?;
    tracing::trace!(
        %format,
        ifds = walk.ifds,
        entries = walk.entries,
        depth = walk.depth,
        "media: RAW IFD value counts are within the file and its IFDs within the depth bound"
    );
    check_eager_raw_frames(format, &walk, limit)?;
    let mut raw =
        RawFile::open(Cursor::new(bytes)).map_err(|e| decode_error(format, "RAW open", &e))?;
    let layout = raw_layout(&raw, format, walk.max_tile)?;
    check_raw_layout(bytes, format, &layout, limit)?;
    let metadata = MediaMetadata {
        format,
        stored_dimensions: layout.rendered(),
        // The same filter as the standard path: `process` no-ops an out-of-range tag, so
        // reporting it would claim a transform that never happened.
        orientation: layout
            .orientation
            .or_else(|| unapplied_orientation(&mut raw, bytes, format))
            .filter(|o| (1..=8).contains(o)),
        bit_depth: Some(layout.bit_depth),
        gamut: Gamut::Srgb,
    };
    tracing::debug!(
        %format,
        sensor = ?layout.sensor,
        stored = ?metadata.stored_dimensions,
        unit = layout.unit,
        units = layout.ranges.len(),
        orientation = ?metadata.orientation,
        bit_depth = layout.bit_depth,
        "media: probed a RAW still"
    );
    Ok((raw, metadata))
}

/// The orientation a RAW states and its reader does not report, so `process` will not apply it.
///
/// Upstream's CR2, CR3, CRW, NEF and RAF readers report none (visualcommons/rawshift#176 lists what
/// a developed picture still lacks). A CR2 or NEF states it in IFD0, like any TIFF; a CR3 in the
/// IFD0 one of its boxes holds; a CRW as a rotation in degrees; a RAF in the EXIF of its embedded
/// JPEG. `None` once upstream reports one, which is then applied
/// there and never twice.
fn unapplied_orientation(raw: &mut OpenRaw<'_>, bytes: &[u8], format: StillFormat) -> Option<u16> {
    if raw.metadata().image.orientation.is_some() {
        return None;
    }
    match raw {
        RawFile::Cr2(_) | RawFile::Nef(_) => orientation_of(bytes, format),
        RawFile::Cr3(_) => {
            // The walk of the file saw no TIFF, so this one gets its own before it is parsed.
            let ifd0 = cr3_ifd0(bytes).filter(|ifd0| check_ifd_bounds(ifd0).is_ok())?;
            orientation_of(ifd0, StillFormat::Tiff)
        }
        RawFile::Crw(_) => crw_orientation(bytes),
        RawFile::Raf(raf) => {
            let jpeg = raf.thumbnail().ok().flatten()?;
            orientation_of(&jpeg, StillFormat::Jpeg)
        }
        RawFile::Arw(_) | RawFile::Dng(_) => None,
    }
}

/// Decode a RAW still to upright, packed RGBA8 through the crate's full processing pipeline.
fn develop_raw(bytes: &[u8], format: StillFormat) -> Result<(RgbImage, MediaMetadata), MediaError> {
    let (mut raw, probed) = open_raw(bytes, format)?;
    let options = raw_processing_options(&raw);
    let mut rgb = raw
        .process(&options)
        .map_err(|e| decode_error(format, "RAW process", &e))?;
    check_rgb_buffer(&rgb, format)?;
    // `process` has already applied the orientation the probe reports, where the reader knew it.
    if let Some(orientation) = unapplied_orientation(&mut raw, bytes, format) {
        apply_orientation(&mut rgb, orientation);
        check_rgb_buffer(&rgb, format)?;
    }
    Ok((rgb, probed))
}

/// A RAW file's embedded, camera-rendered JPEG, extracted without developing the RAW.
///
/// SSoT: [Thumbnails — Embedded Previews](https://docs/design/thumbnails/#embedded-previews).
/// Local only: it is read from an original this device holds and is never uploaded, signed or
/// listed as a tier. Its dimensions are what the render ladder places it by.
#[derive(Clone, PartialEq, Eq)]
pub struct EmbeddedPreview {
    /// The JPEG exactly as the RAW file carries it.
    pub jpeg: Vec<u8>,
    /// Width in pixels **upright**, i.e. after [`orientation`](Self::orientation) is applied.
    pub width: u32,
    /// Height in pixels upright.
    pub height: u32,
    /// The EXIF orientation (1..=8) a renderer applies to `jpeg`'s stored pixels: the JPEG's own
    /// tag where it carries one, else the RAW's, since a camera writes the orientation into the
    /// RAW's IFD0 and usually leaves the preview unrotated and untagged. `1` when neither does.
    /// [`decode_embedded_preview`] applies it; a platform decoder handed `jpeg` must apply it
    /// itself, and must not apply the JPEG's own tag a second time.
    pub orientation: u16,
}

impl std::fmt::Debug for EmbeddedPreview {
    // The JPEG never reaches the log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddedPreview")
            .field("bytes", &self.jpeg.len())
            .field("width", &self.width)
            .field("height", &self.height)
            .field("orientation", &self.orientation)
            .finish()
    }
}

/// Extract the embedded preview of a RAW still, behind the pixel budget and the unwind guard.
///
/// `Ok(None)` when the bytes are a still that is not RAW, or a RAW that carries no embedded
/// JPEG. Reads no sensor data, so it works for a RAW variant whose pixels this build cannot
/// decode, provided the family is one it decodes.
///
/// The bounds are the ones every input gets: the IFD walk before `RawFile::open`, and before the
/// thumbnail read, the walk's largest stated JPEG length held to the file's own length (the
/// reader allocates it before it reads); then the JPEG's header is probed and its frame held to
/// [`MAX_DECODE_PIXELS`], so a renderer that decodes it allocates no more than any other still.
///
/// # Errors
///
/// [`MediaError::NotAStillImage`] and [`MediaError::UnsupportedFormat`] as [`Decoder::probe`],
/// [`MediaError::PixelBudgetExceeded`] for a preview frame over budget, [`MediaError::Decode`]
/// for a RAW or a preview that does not read, and [`MediaError::DecoderPanic`] when the reader
/// panics. Every one leaves the rung to the next source.
#[tracing::instrument(level = "debug", skip_all, fields(bytes = bytes.len(), ext))]
pub fn extract_embedded_preview(
    bytes: &[u8],
    ext: &str,
) -> Result<Option<EmbeddedPreview>, MediaError> {
    let format = gate(bytes, ext, FormatOp::Decode)?;
    if !format.is_raw() {
        return Ok(None);
    }
    guarded("embedded preview", || {
        embedded_preview_within(bytes, format, MAX_DECODE_PIXELS)
    })
}

/// [`extract_embedded_preview`] for a RAW `format`, with the budget as a parameter so a test can
/// exceed it with a small fixture.
pub(super) fn embedded_preview_within(
    bytes: &[u8],
    format: StillFormat,
    limit: u64,
) -> Result<Option<EmbeddedPreview>, MediaError> {
    let walk = check_ifd_bounds(bytes).map_err(|refusal| MediaError::Decode {
        format,
        detail: format!("RAW IFD bounds: {refusal}"),
    })?;
    let file_len = bytes.len() as u64;
    if walk.max_jpeg_length > file_len {
        tracing::warn!(
            %format,
            stated = walk.max_jpeg_length,
            file_len,
            "media: refused an embedded preview longer than its file"
        );
        return Err(MediaError::Decode {
            format,
            detail: format!(
                "embedded preview claims {} bytes, more than the {file_len}-byte file holds",
                walk.max_jpeg_length
            ),
        });
    }
    // A DNG's open decodes its raw image, so the preview extraction pays the same pre-open bound.
    check_eager_raw_frames(format, &walk, limit)?;
    let mut raw =
        RawFile::open(Cursor::new(bytes)).map_err(|e| decode_error(format, "RAW open", &e))?;
    let raw_orientation = raw_layout(&raw, format, walk.max_tile)
        .ok()
        .and_then(|layout| layout.orientation)
        .or_else(|| unapplied_orientation(&mut raw, bytes, format))
        .filter(|o| (1..=8).contains(o));
    let Some(jpeg) = raw
        .thumbnail()
        .map_err(|e| decode_error(format, "RAW embedded preview", &e))?
    else {
        tracing::debug!(%format, "media: the RAW carries no embedded preview");
        return Ok(None);
    };
    let not_jpeg = || MediaError::Decode {
        format,
        detail: "embedded preview is not a JPEG".to_owned(),
    };
    if StillFormat::from_bytes(&jpeg) != Some(StillFormat::Jpeg) {
        return Err(not_jpeg());
    }
    let probe = probe_standard_image(&jpeg).map_err(|e| MediaError::Decode {
        format,
        detail: format!("embedded preview header: {e}"),
    })?;
    let stored = (probe.size.width(), probe.size.height());
    check_raw_frame(format, "embedded preview", stored, limit)?;
    let orientation = orientation_of(&jpeg, StillFormat::Jpeg)
        .or(raw_orientation)
        .unwrap_or(ORIENTATION_NORMAL);
    let (width, height) = match orientation {
        5..=8 => (stored.1, stored.0),
        _ => stored,
    };
    tracing::debug!(
        %format,
        bytes = jpeg.len(),
        width,
        height,
        orientation,
        "media: extracted an embedded preview"
    );
    Ok(Some(EmbeddedPreview {
        jpeg,
        width,
        height,
        orientation,
    }))
}

/// Decode an [`EmbeddedPreview`] to upright, packed RGBA8, behind the unwind guard.
///
/// Its own orientation is the one applied — the RAW's where the JPEG carries none — never the
/// JPEG's tag on top of it.
///
/// # Errors
///
/// As [`Decoder::decode`] for a JPEG.
#[tracing::instrument(level = "debug", skip_all, fields(bytes = preview.jpeg.len()))]
pub fn decode_embedded_preview(preview: &EmbeddedPreview) -> Result<DecodedImage, MediaError> {
    guarded("embedded preview decode", || {
        let format = StillFormat::Jpeg;
        let probed = RawshiftDecoder.probe(&preview.jpeg, "jpg")?;
        if probed.format != format {
            return Err(MediaError::Decode {
                format: probed.format,
                detail: "embedded preview is not a JPEG".to_owned(),
            });
        }
        Ok(DecodedImage {
            image: jpeg_rgba8(&preview.jpeg, preview.orientation)?,
            gamut: probed.gamut,
            to_srgb: to_srgb(&preview.jpeg, StillFormat::Jpeg),
            orientation_applied: preview.orientation,
            format,
        })
    })
}

/// Map Capsule's format onto the crate's standard-image formats.
///
/// Only the decodable set reaches here through [`gate`], which refuses the rest first, and the
/// decodable RAW families are routed to [`develop_raw`] before it — of the grouped arms below,
/// `Tiff` is the sole reachable one. The unreachable variants are still mapped to the container
/// the crate would actually see (a TIFF-based RAW *is* a TIFF to it, and a CR3 is an ISO-BMFF
/// file it can only reach through its HEIC arm) rather than panicking, so a future routing or
/// `is_decodable` change that forgets this table degrades to a decode error instead of aborting
/// an import.
fn standard_format(format: StillFormat) -> StandardFormat {
    match format {
        StillFormat::Jpeg => StandardFormat::Jpeg,
        StillFormat::Png => StandardFormat::Png,
        StillFormat::WebP => StandardFormat::WebP,
        StillFormat::Jxl => StandardFormat::Jxl,
        StillFormat::Gif => StandardFormat::Gif,
        StillFormat::Ppm => StandardFormat::Ppm,
        StillFormat::Avif => StandardFormat::Avif,
        // `Tiff` is reachable and is the reason this arm exists; the RAW families ride along
        // because a TIFF-based RAW is a TIFF to the crate.
        StillFormat::Tiff
        | StillFormat::Arw
        | StillFormat::Cr2
        | StillFormat::Crw
        | StillFormat::Dng
        | StillFormat::Nef
        | StillFormat::Raf => StandardFormat::Tiff,
        StillFormat::Heic | StillFormat::Cr3 => StandardFormat::Heic,
    }
}

/// The EXIF orientation tag, where the format carries one. Only JPEG, TIFF, WebP, PNG and AVIF
/// have an EXIF block the crate's parser reads; the others return `None` rather than guessing. A
/// HEIC's container turns the picture, and its decoder has done that.
fn orientation_of(bytes: &[u8], format: StillFormat) -> Option<u16> {
    if format == StillFormat::Heic {
        return None;
    }
    let metadata = read_standard_image_metadata(bytes, standard_format(format));
    // Only the eight defined values are honoured. `apply_orientation` warns and no-ops on
    // anything else, which would leave `orientation_applied` claiming a transform that never
    // happened — so an out-of-range tag is dropped here instead.
    metadata.image.orientation.filter(|o| (1..=8).contains(o))
}

/// What turns the samples of the still in `bytes` into sRGB's. A RAW is developed to sRGB, and a
/// profile in it is its preview's.
fn to_srgb(bytes: &[u8], format: StillFormat) -> Option<Box<ToSrgb>> {
    if format.is_raw() {
        return None;
    }
    let color = probe_standard_image(bytes).map_or(ColorDescription::SRGB, |it| it.color_space);
    let metadata = read_standard_image_metadata(bytes, standard_format(format));
    ToSrgb::of(&metadata, color)
}

/// Map the crate's colour description onto the gamut the LQIP encoder takes.
///
/// Only the CICP primaries matter: the transfer function names no gamut. BT.709 (sRGB and linear
/// sRGB alike) and unspecified primaries both become [`Gamut::Srgb`], since sRGB primaries are
/// the only safe assumption for an untagged source (over-saturating is worse than
/// under-saturating). Adobe RGB and ProPhoto RGB have no CICP code point, so upstream tags them
/// unspecified and leaves their truth in the ICC profile; they map to sRGB here too.
///
/// [`MediaMetadata::gamut`] says what uses the answer.
fn gamut_of(color: ColorDescription) -> Gamut {
    match color.primaries {
        ColorPrimaries::DisplayP3 => Gamut::DisplayP3,
        ColorPrimaries::Bt2020 => Gamut::Bt2020,
        // BT.709, unspecified, and — because `ColorPrimaries` is `#[non_exhaustive]` — any code
        // point a future release adds. One wildcard, since the answer is the same: sRGB is the
        // conservative default.
        _ => Gamut::Srgb,
    }
}

/// Refuse a decoder result whose buffer does not match the dimensions it reports.
///
/// `RgbImage` now validates its length against its dimensions at every construction (it wraps
/// gamut's `ImageBuf`), so this cannot fire against the pinned revision. It stays because the
/// very next thing Capsule does is index that buffer by those dimensions, and a pre-1.0
/// dependency's invariant is cheaper to recheck than to trust across every bump of the pin.
fn check_rgb_buffer(rgb: &RgbImage, format: StillFormat) -> Result<(), MediaError> {
    let (width, height) = (rgb.width(), rgb.height());
    if width == 0 || height == 0 {
        return Err(MediaError::ZeroDimension { width, height });
    }
    let expected = u128::from(width) * u128::from(height) * 3;
    let actual = rgb.data().len() as u128;
    if expected != actual {
        return Err(MediaError::BufferLengthMismatch {
            format,
            width,
            height,
            expected,
            actual,
        });
    }
    Ok(())
}

/// Decode a JPEG to upright RGBA8 without the 16-bit frame of [`decode_rgb`], which holds nothing
/// that its 8-bit samples do not and takes 6 bytes a pixel beside the result.
fn jpeg_rgba8(bytes: &[u8], orientation: u16) -> Result<RgbaImage, MediaError> {
    let format = StillFormat::Jpeg;
    let refused = |error: gamut_core::Error| MediaError::Decode {
        format,
        detail: format!("decode: {error}"),
    };
    let limits = DecodeLimits::new().with_max_pixels(MAX_DECODE_PIXELS);
    let decoder = JpegDecoder::new().with_limits(limits);
    if decoder.info(bytes).map_err(refused)?.components == 4 {
        // Upstream alone turns CMYK into RGB.
        let mut rgb = decode_standard(bytes, format, MAX_DECODE_PIXELS)
            .map_err(|e| decode_error(format, "decode", &e))?;
        check_frame_budget(format, rgb.width(), rgb.height(), MAX_DECODE_PIXELS)?;
        apply_orientation(&mut rgb, orientation);
        check_rgb_buffer(&rgb, format)?;
        return Ok(to_rgba8(&rgb));
    }
    let rgb: ImageBuf<Rgb8> = decoder.decode_image(bytes).map_err(refused)?;
    let size = rgb.dimensions();
    check_frame_budget(format, size.width(), size.height(), MAX_DECODE_PIXELS)?;
    Ok(upright_rgba8(
        rgb.as_samples(),
        size.width(),
        size.height(),
        orientation,
    ))
}

/// Packed, opaque RGBA8 of the `width` by `height` RGB8 frame `rgb`, turned upright from the EXIF
/// `orientation` on the way, so that no second frame is needed to turn it.
fn upright_rgba8(rgb: &[u8], width: u32, height: u32, orientation: u16) -> RgbaImage {
    let (pixels, _) = rgb.as_chunks::<3>();
    let (w, h) = (width as usize, height as usize);
    let turned = matches!(orientation, 5..=8);
    let (out_w, out_h) = if turned { (h, w) } else { (w, h) };
    let mut rgba = Vec::with_capacity(pixels.len() * 4);
    for y in 0..out_h {
        for x in 0..out_w {
            // Where the pixel is in the stored frame.
            let (column, row) = match orientation {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (y, h - 1 - x),
                7 => (w - 1 - y, h - 1 - x),
                8 => (w - 1 - y, x),
                _ => (x, y),
            };
            rgba.extend_from_slice(&pixels[row * w + column]);
            rgba.push(u8::MAX);
        }
    }
    let (width, height) = if turned {
        (height, width)
    } else {
        (width, height)
    };
    RgbaImage {
        width,
        height,
        rgba,
    }
}

/// Narrow interleaved RGB `u16` to packed, opaque RGBA8.
///
/// `sample >> 8` is the exact inverse of the crate's `v * 257` widening, so an 8-bit source is
/// reproduced bit-for-bit.
fn to_rgba8(rgb: &RgbImage) -> RgbaImage {
    let mut rgba = Vec::with_capacity(rgb.data().len() / 3 * 4);
    for px in rgb.data().as_chunks::<3>().0 {
        rgba.push((px[0] >> 8) as u8);
        rgba.push((px[1] >> 8) as u8);
        rgba.push((px[2] >> 8) as u8);
        rgba.push(u8::MAX);
    }
    RgbaImage {
        width: rgb.width(),
        height: rgb.height(),
        rgba,
    }
}
