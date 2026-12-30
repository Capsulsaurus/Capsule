//! Unit coverage for the still pipeline.
//!
//! # Fixtures are built, never committed
//!
//! The repository carries no binary image fixtures and this suite adds none. Three kinds of
//! input appear below, and the mix is deliberate:
//!
//! 1. **Procedural frames** ([`quadrants`], [`gradient`]) encoded in-test by
//!    gamut's own encoders. The EXIF block they embed is written here ([`exif`]), so the
//!    *orientation* and *EXIF* cases read one that no part of the code under test produced.
//! 2. **A hand-built PNG** ([`hand_written_png`]) — IHDR/IDAT/IEND assembled byte by byte with
//!    a local CRC-32 and an uncompressed-deflate zlib stream, so at least one decode case is
//!    fed an input no part of the code under test produced. Without it the suite could pass
//!    against an encoder and decoder that agree with each other and with nothing else.
//! 3. **Bare magic-byte headers** for the formats this build cannot decode. There is nothing to
//!    decode there and nothing to fake: the assertion is that they are *recognised* and refused
//!    with a typed error.
//! 4. **Synthetic RAW files** ([`dng_cfa`], [`dng_linear_jxl`], [`sony_arw`], [`canon_cr2`],
//!    [`nikon_nef`], [`fujifilm_raf`], [`Cr3`], [`Crw`]) for the RAW families that decode. The
//!    container of the TIFF-based ones is written by
//!    [`TiffWriter`], a minimal little-endian IFD serialiser kept here (the RAW reader no longer
//!    exports one), which only serialises the IFDs this suite specifies; the ARW's and the CR2's raw
//!    frame is a lossless-JPEG stream encoded here ([`ljpeg_encode`]), so like the hand-built PNG its
//!    scan data owes nothing to the decoder under test. So are the CR3's ([`crx_encode`]) and the
//!    CRW's ([`crw_encode`]).
//!
//! [`fixture`] has one of these for every format, which holds the table on the Thumbnails page.

use std::collections::HashMap;

use gamut_avif_3::AvifEncoder;
use gamut_core::{Dimensions, EncodeImage, ImageRef, Rgb8};
use gamut_jpeg::JpegEncoder;
use gamut_jxl::{Container, JxlEncoder};
use gamut_png::PngEncoder;
use uuid::Uuid;

use super::canon::crw_orientation;
use super::decode::{
    Decoder, RawshiftDecoder, balanced_color, check_decoded_budget, decode_embedded_preview,
    decode_error, decode_frame, decode_guarded, decode_standard, embedded_preview_within,
    extract_embedded_preview, probe_raw,
};
#[cfg(feature = "media-linked-codecs")]
use super::derivative::jxl_distance;
use super::derivative::{
    DerivativeContext, DerivativeSealer, DerivativeTier, GeneratorStanding,
    STILL_GENERATOR_VERSION, SealedDerivative, StillDerivatives, encode, encode_still_derivatives,
    generate_still_derivatives, generate_with, rgb8, still_generator, still_standing,
    still_variants,
};
use super::detect::{MAX_DECODE_PIXELS, StillFormat};
use super::error::{FormatOp, MediaError};
use super::resize::{capped_dimensions, downscale_rgba8};
use super::tiff_bounds::{
    Budget, Exhausted, IfdRefusal, MAX_BLACK_LEVEL_REPEAT, MAX_IFD_DEPTH, MAX_IFD_POINTERS,
    OversizedEntry, TooDeep, Unbounded, check_ifd_bounds,
};
use crate::crypto::encryption::encrypt_asset_rekey;
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{Amk, AmkVersion, HybridSigningKey};
use crate::crypto::primitives::{CRYPTO_SUITE_ID, PROTOCOL_VERSION};
use crate::crypto::provenance::{
    DERIVATIVE_MANIFEST_VERSION, DerivativeCore, DerivativeManifest, DerivativeRole, Generator,
    GeneratorFamily,
};
use crate::crypto::signed_kind::SignedKind;
use crate::derivative_format::{DerivativeFormat, verify_derivative_format};
use crate::lqip::{Gamut, Lqip, RgbaImage};

// ── Procedural fixtures ──────────────────────────────────────────────────────

/// A frame of four flat quadrants at distinct luminances — TL 0, TR 85, BL 170, BR 255.
///
/// Flat regions rather than a gradient because these fixtures go through a *lossy* JPEG:
/// sampling the middle of a flat quadrant is stable to within a couple of levels at q=90, while
/// a gradient's corner is not. Four distinct values make all eight EXIF orientations
/// distinguishable from one another.
fn quadrants(width: u32, height: u32) -> RgbaImage {
    let (w, h) = (width as usize, height as usize);
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let v = match (x < w / 2, y < h / 2) {
                (true, true) => 0,
                (false, true) => 85,
                (true, false) => 170,
                (false, false) => 255,
            };
            rgba.extend_from_slice(&[v, v, v, 255]);
        }
    }
    RgbaImage {
        width,
        height,
        rgba,
    }
}

/// A deterministic RGB gradient — the general-purpose frame for size and encode cases.
fn gradient(width: u32, height: u32) -> RgbaImage {
    let (w, h) = (width as usize, height as usize);
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            rgba.extend_from_slice(&[
                (x * 255 / w.max(1)) as u8,
                (y * 255 / h.max(1)) as u8,
                ((x + y) * 255 / (w + h).max(1)) as u8,
                255,
            ]);
        }
    }
    RgbaImage {
        width,
        height,
        rgba,
    }
}

/// Mean of each quadrant's inner half, as `(TL, TR, BL, BR)`.
///
/// The inner half avoids the quadrant boundaries, where JPEG's 8x8 blocks and chroma
/// subsampling smear one region into the next.
fn quadrant_means(image: &RgbaImage) -> (u32, u32, u32, u32) {
    let (w, h) = (image.width as usize, image.height as usize);
    let mean = |xs: std::ops::Range<usize>, ys: std::ops::Range<usize>| -> u32 {
        let mut sum = 0u64;
        let mut n = 0u64;
        for y in ys.clone() {
            for x in xs.clone() {
                sum += u64::from(image.rgba[(y * w + x) * 4]);
                n += 1;
            }
        }
        (sum / n.max(1)) as u32
    };
    let (qw, qh) = (w / 2, h / 2);
    let (ix, iy) = (qw / 4, qh / 4);
    (
        mean(ix..qw - ix, iy..qh - iy),
        mean(qw + ix..w - ix, iy..qh - iy),
        mean(ix..qw - ix, qh + iy..h - iy),
        mean(qw + ix..w - ix, qh + iy..h - iy),
    )
}

/// Encode a frame with one of gamut's encoders.
fn encoded(encoder: &impl EncodeImage<Rgb8>, frame: &RgbaImage) -> Vec<u8> {
    let rgb = rgb8(frame);
    let size = Dimensions::new(frame.width, frame.height).expect("a fixture frame has a size");
    let image = ImageRef::<Rgb8>::new(&rgb, size).expect("the samples fill the frame");
    let mut bytes = Vec::new();
    encoder
        .encode_image(image, &mut bytes)
        .expect("the fixture encodes");
    bytes
}

/// Encode a frame as a baseline JPEG, optionally embedding `exif`.
///
/// Quality 90 rather than the tier's 50: this is a *source* fixture, and a decode test should
/// not have to absorb the tier's own quality budget as well.
fn jpeg_bytes(frame: &RgbaImage, exif: Option<&[u8]>) -> Vec<u8> {
    let encoder = JpegEncoder::new().with_quality(90);
    let encoder = match exif {
        Some(exif) => encoder.with_exif(exif),
        None => encoder,
    };
    encoded(&encoder, frame)
}

/// Encode a frame as a PNG with no metadata at all.
fn png_bytes(frame: &RgbaImage) -> Vec<u8> {
    encoded(&PngEncoder::new(), frame)
}

/// A bare 12-byte RIFF/WEBP header.
///
/// A *header*, not an encode, because this build enables no WebP codec in either direction.
/// Twelve bytes is all a detection case needs, and there is nothing to decode.
fn webp_header() -> Vec<u8> {
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(b"WEBP");
    bytes
}

/// Encode a frame as a **lossless** JXL through libjxl, optionally embedding `exif`.
///
/// libjxl is gamut's only JXL encoder, so the dev-dependency links it for the fixtures whatever the
/// build under test links; lossless so a decode case can compare pixels exactly.
fn jxl_bytes(frame: &RgbaImage, exif: Option<&[u8]>) -> Vec<u8> {
    let encoder = JxlEncoder::lossless();
    let encoder = match exif {
        Some(exif) => encoder.with_container(Container::IsoBmff).with_exif(exif),
        None => encoder,
    };
    encoded(&encoder, frame)
}

/// An EXIF block of an orientation and the camera's `make`.
pub(super) fn exif(orientation: u16, make: &str) -> Vec<u8> {
    tiff_file(&[], |writer, _, _| {
        let mut entries = [
            IfdEntry::ascii(TiffTag::Make, make),
            IfdEntry::short(TiffTag::Orientation, orientation),
        ];
        writer.write_ifd(&mut entries, 0)
    })
}

/// An EXIF block that turns the picture.
fn oriented(orientation: u16) -> Vec<u8> {
    exif(orientation, "Capsule")
}

/// The GPS degrees/minutes/seconds triple used by the privacy cases — a distinctive fix whose
/// rationals are searchable as raw bytes.
const GPS_LAT_DMS: [u32; 3] = [51, 30, 26];
const GPS_LON_DMS: [u32; 3] = [0, 7, 39];

/// An EXIF block carrying a GPS fix — the metadata a thumbnail must never inherit.
fn located() -> Vec<u8> {
    let dms = |v: [u32; 3]| v.map(|n| (n, 1));
    tiff_file(&[], |writer, _, _| {
        let mut fix = [
            IfdEntry::ascii(TiffTag::GPSLatitudeRef, "N"),
            IfdEntry::rationals(TiffTag::GPSLatitude, &dms(GPS_LAT_DMS)),
            IfdEntry::ascii(TiffTag::GPSLongitudeRef, "W"),
            IfdEntry::rationals(TiffTag::GPSLongitude, &dms(GPS_LON_DMS)),
        ];
        let gps = writer.write_ifd(&mut fix, 0) as u32;
        writer.write_ifd(&mut [IfdEntry::long(TiffTag::GPSInfoIFDPointer, gps)], 0)
    })
}

// ── The independently-constructed PNG ────────────────────────────────────────

/// CRC-32 (IEEE 802.3), computed here so the PNG fixture owes nothing to a dependency.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Adler-32, the zlib stream checksum.
fn adler32(bytes: &[u8]) -> u32 {
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in bytes {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

/// One PNG chunk: length, type, payload, CRC over type+payload.
fn png_chunk(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut chunk = Vec::with_capacity(payload.len() + 12);
    chunk.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    chunk.extend_from_slice(kind);
    chunk.extend_from_slice(payload);
    let mut crc_input = kind.to_vec();
    crc_input.extend_from_slice(payload);
    chunk.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    chunk
}

/// A 2x2 8-bit RGB PNG built byte by byte: signature, IHDR, a stored-deflate IDAT, IEND.
///
/// `deflate` here is a single final *stored* block (BTYPE 00), so no compressor is involved —
/// the point of this fixture is that nothing under test, and no encoder it shares code with,
/// produced it.
fn hand_written_png() -> Vec<u8> {
    // Four pixels: red, green, blue, white — each row prefixed by filter type 0 (None).
    let raw: Vec<u8> = vec![
        0, 255, 0, 0, 0, 255, 0, // row 0: filter, red, green
        0, 0, 0, 255, 255, 255, 255, // row 1: filter, blue, white
    ];

    let mut zlib = vec![0x78, 0x01]; // CM=8, CINFO=7, FLEVEL=0, FCHECK making it a multiple of 31
    zlib.push(0x01); // final stored block
    zlib.extend_from_slice(&(raw.len() as u16).to_le_bytes());
    zlib.extend_from_slice(&(!(raw.len() as u16)).to_le_bytes());
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&2u32.to_be_bytes()); // width
    ihdr.extend_from_slice(&2u32.to_be_bytes()); // height
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit, colour type 2 (RGB), deflate, no filter/interlace

    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(png_chunk(b"IHDR", &ihdr));
    png.extend(png_chunk(b"IDAT", &zlib));
    png.extend(png_chunk(b"IEND", &[]));
    png
}

// ── Detection ────────────────────────────────────────────────────────────────

/// The pixels [`hand_written_png`] and its siblings hold: red, green, blue and white.
const FOUR_PIXELS: [[u8; 3]; 4] = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];

/// [`FOUR_PIXELS`] as a 2x2 binary PPM.
fn hand_written_ppm() -> Vec<u8> {
    let mut ppm = b"P6\n2 2\n255\n".to_vec();
    ppm.extend(FOUR_PIXELS.concat());
    ppm
}

/// [`FOUR_PIXELS`] as a 2x2 GIF whose LZW stream clears its table before a code grows, so every
/// code is three bits: clear, 0, 1, clear, 2, 3, end.
fn hand_written_gif() -> Vec<u8> {
    let mut gif = b"GIF89a\x02\x00\x02\x00\x91\x00\x00".to_vec();
    gif.extend(FOUR_PIXELS.concat());
    gif.extend(b"\x2C\x00\x00\x00\x00\x02\x00\x02\x00\x00\x02");
    let codes = [4u32, 0, 1, 4, 2, 3, 5];
    let bits = codes.iter().rev().fold(0u32, |bits, code| bits << 3 | code);
    gif.push(3);
    gif.extend(&bits.to_le_bytes()[..3]);
    gif.extend(b"\x00\x3B");
    gif
}

/// [`FOUR_PIXELS`] as a 2x2 uncompressed RGB TIFF.
fn hand_written_tiff() -> Vec<u8> {
    tiff_file(&FOUR_PIXELS.concat(), |writer, offset, length| {
        let mut entries = [
            IfdEntry::long(TiffTag::ImageWidth, 2),
            IfdEntry::long(TiffTag::ImageLength, 2),
            IfdEntry::shorts(TiffTag::BitsPerSample, &[8, 8, 8]),
            IfdEntry::short(TiffTag::Compression, 1),
            IfdEntry::short(TiffTag::PhotometricInterpretation, 2),
            IfdEntry::long(TiffTag::StripOffsets, offset),
            IfdEntry::short(TiffTag::SamplesPerPixel, 3),
            IfdEntry::long(TiffTag::RowsPerStrip, 2),
            IfdEntry::long(TiffTag::StripByteCounts, length),
        ];
        writer.write_ifd(&mut entries, 0)
    })
}

/// A lossless WebP of one opaque colour. Each of its Huffman codes has a single symbol, which takes
/// no bits, so the header is the whole stream.
fn hand_written_webp(width: u32, height: u32, [red, green, blue]: [u8; 3]) -> Vec<u8> {
    let mut bits = Vec::new();
    // Least significant bit first, unlike a JPEG's.
    let mut put = |value: u32, count: u32| bits.extend((0..count).map(|i| value >> i & 1));
    put(width - 1, 14);
    put(height - 1, 14);
    put(1, 1); // alpha is used
    put(0, 3); // version
    put(0, 3); // no transform, no colour cache, one group of codes
    for symbol in [green, red, blue, 255] {
        put(0b101, 3); // a simple code, of one symbol, of eight bits
        put(symbol.into(), 8);
    }
    put(0b0001, 4); // the distances: a simple code of the symbol 0
    let mut stream = vec![0x2F];
    stream.extend(bits.chunks(8).map(|byte| {
        let byte = byte.iter().rev().fold(0, |byte, bit| byte << 1 | bit);
        byte as u8
    }));
    if !stream.len().is_multiple_of(2) {
        stream.push(0);
    }
    let mut webp = b"RIFF".to_vec();
    webp.extend((stream.len() as u32 + 12).to_le_bytes());
    webp.extend(b"WEBPVP8L");
    webp.extend((stream.len() as u32).to_le_bytes());
    webp.extend(stream);
    webp
}

/// Every format Capsule models.
const ALL_STILL_FORMATS: [StillFormat; 16] = [
    StillFormat::Jpeg,
    StillFormat::Png,
    StillFormat::WebP,
    StillFormat::Jxl,
    StillFormat::Tiff,
    StillFormat::Gif,
    StillFormat::Ppm,
    StillFormat::Avif,
    StillFormat::Heic,
    StillFormat::Arw,
    StillFormat::Cr2,
    StillFormat::Cr3,
    StillFormat::Crw,
    StillFormat::Dng,
    StillFormat::Nef,
    StillFormat::Raf,
];

/// A generated file of `format` and its extension: a picture where the build decodes the format, the
/// least that is recognised where it does not. A new format is a compile error here until it has one.
fn fixture(format: StillFormat) -> (Vec<u8>, &'static str) {
    let frame = quadrants(16, 8);
    let samples = split_cfa(16, 8, 12_000, 1_200);
    match format {
        StillFormat::Jpeg => (jpeg_bytes(&frame, None), "jpg"),
        StillFormat::Png => (hand_written_png(), "png"),
        StillFormat::WebP => (hand_written_webp(16, 8, [200, 100, 50]), "webp"),
        StillFormat::Jxl => (jxl_bytes(&frame, None), "jxl"),
        StillFormat::Tiff => (hand_written_tiff(), "tif"),
        StillFormat::Gif => (hand_written_gif(), "gif"),
        StillFormat::Ppm => (hand_written_ppm(), "ppm"),
        StillFormat::Avif => (avif_bytes(&frame, None), "avif"),
        StillFormat::Heic => (isobmff(b"heic"), "heic"),
        StillFormat::Arw => (sony_arw(16, 8, &samples, |_| {}, |_| {}), "arw"),
        StillFormat::Cr2 => (canon_cr2(16, 8, &samples, |_| {}), "cr2"),
        StillFormat::Cr3 => (Cr3::new(64, 48).file(), "cr3"),
        StillFormat::Crw => (Crw::new().file(), "crw"),
        StillFormat::Dng => (dng_cfa(16, 8, &samples, |_| {}), "dng"),
        StillFormat::Nef => (nikon_nef(16, 8, &samples, |_| {}), "nef"),
        StillFormat::Raf => (
            fujifilm_raf(24, 12, &split_cfa(24, 12, 12_000, 1_200), &[], true),
            "raf",
        ),
    }
}

/// A 12-byte header for each format Capsule recognises but cannot decode. Twelve bytes is
/// exactly what [`StillFormat::from_bytes`] requires, so these also pin the minimum length.
fn isobmff(brand: &[u8; 4]) -> Vec<u8> {
    let mut bytes = vec![0, 0, 0, 0x20];
    bytes.extend_from_slice(b"ftyp");
    bytes.extend_from_slice(brand);
    bytes
}

/// Real encodes on one side, bare headers on the other: every variant of the closed set is
/// reachable from bytes, and the sniff names the right one.
#[test]
fn every_still_format_is_reachable_from_its_header() {
    let frame = gradient(8, 8);
    let cases: &[(Vec<u8>, &str, StillFormat)] = &[
        (jpeg_bytes(&frame, None), "jpg", StillFormat::Jpeg),
        (png_bytes(&frame), "png", StillFormat::Png),
        (webp_header(), "webp", StillFormat::WebP),
        (hand_written_png(), "png", StillFormat::Png),
        (
            b"GIF89a\x08\x00\x08\x00\x00\x00".to_vec(),
            "gif",
            StillFormat::Gif,
        ),
        (
            b"\xFF\x0A\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00".to_vec(),
            "jxl",
            StillFormat::Jxl,
        ),
        (
            b"II\x2A\x00\x08\x00\x00\x00\x00\x00\x00\x00".to_vec(),
            "tif",
            StillFormat::Tiff,
        ),
        (
            b"MM\x00\x2A\x00\x00\x00\x08\x00\x00\x00\x00".to_vec(),
            "tiff",
            StillFormat::Tiff,
        ),
        (b"P6\n8 8\n255\n".to_vec(), "ppm", StillFormat::Ppm),
        (isobmff(b"avif"), "avif", StillFormat::Avif),
        (webp_header(), "webp", StillFormat::WebP),
        (isobmff(b"heic"), "heic", StillFormat::Heic),
        (isobmff(b"msf1"), "heic", StillFormat::Heic),
        (isobmff(b"crx "), "cr3", StillFormat::Cr3),
        // TIFF-container RAW: the header says TIFF and only the extension names the family.
        (
            b"II\x2A\x00\x08\x00\x00\x00\x00\x00\x00\x00".to_vec(),
            "arw",
            StillFormat::Arw,
        ),
        (
            b"II\x2A\x00\x08\x00\x00\x00\x00\x00\x00\x00".to_vec(),
            "cr2",
            StillFormat::Cr2,
        ),
        (
            b"II\x2A\x00\x08\x00\x00\x00\x00\x00\x00\x00".to_vec(),
            "dng",
            StillFormat::Dng,
        ),
        (
            b"MM\x00\x2A\x00\x00\x00\x08\x00\x00\x00\x00".to_vec(),
            "nef",
            StillFormat::Nef,
        ),
    ];
    for (bytes, ext, expected) in cases {
        assert_eq!(
            StillFormat::detect(bytes, ext),
            Some(*expected),
            "detecting a .{ext} fixture"
        );
    }

    // CRW and RAF have no in-tree header fixture; they are extension-only entries, and the
    // point of asserting them is that the fallback table covers the whole RAW set.
    assert_eq!(StillFormat::detect(b"", "crw"), Some(StillFormat::Crw));
    assert_eq!(StillFormat::detect(b"", "raf"), Some(StillFormat::Raf));
}

/// Bytes win over the extension. A HEIC named `.jpg` must not be handed to the JPEG decoder —
/// that is the difference between a typed "no codec for HEIC" deferral and a decode failure
/// blamed on JPEG.
#[test]
fn the_header_beats_a_lying_extension() {
    assert_eq!(
        StillFormat::detect(&isobmff(b"heic"), "jpg"),
        Some(StillFormat::Heic)
    );
    let png = png_bytes(&gradient(4, 4));
    assert_eq!(StillFormat::detect(&png, "jpeg"), Some(StillFormat::Png));

    // The one refinement that runs the other way is *into* a RAW family, and only from a TIFF
    // header — a real `.tif` stays TIFF.
    let tiff_header = b"II\x2A\x00\x08\x00\x00\x00\x00\x00\x00\x00";
    assert_eq!(
        StillFormat::detect(tiff_header, "tif"),
        Some(StillFormat::Tiff)
    );
}

/// Nothing recognisable, and never a panic. `detect` is the first thing untrusted bytes touch.
#[test]
fn unrecognisable_bytes_are_not_a_still() {
    let cases: &[&[u8]] = &[
        b"",
        b"\x00",
        b"\xFF\xD8",                    // a JPEG SOI truncated below the 12-byte floor
        b"noise-x!",                    // 8 bytes, under the floor
        b"not an image at all, really", // long enough, no signature
        b"\x00\x00\x00\x20ftypqt  ",    // ISO-BMFF with an unmodelled brand (QuickTime)
        b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
        b"\x1AE\xDF\xA3\x01\x00\x00\x00\x00\x00\x00\x23", // Matroska/WebM
    ];
    for bytes in cases {
        assert_eq!(
            StillFormat::detect(bytes, ""),
            None,
            "these bytes are not a still Capsule models: {:?}",
            &bytes[..bytes.len().min(12)]
        );
    }
}

/// The Capsule table and `rawshift-image`'s own `detect_standard_format` must not drift where
/// both define an answer.
///
/// Scoped to the formats whose signature is unconditional on both sides. HEIC is left out on purpose:
/// the crate's arm for it is feature-gated, so it cannot recognise HEIC in this build, which is the
/// reason Capsule sniffs at all.
#[test]
fn still_format_agrees_with_rawshift_detection() {
    use rawshift_image::formats::{StandardFormat, detect_standard_format};

    let frame = gradient(8, 8);
    let cases: &[(Vec<u8>, StandardFormat, StillFormat)] = &[
        (
            jpeg_bytes(&frame, None),
            StandardFormat::Jpeg,
            StillFormat::Jpeg,
        ),
        (png_bytes(&frame), StandardFormat::Png, StillFormat::Png),
        (webp_header(), StandardFormat::WebP, StillFormat::WebP),
        (hand_written_png(), StandardFormat::Png, StillFormat::Png),
        (
            b"GIF89a\x08\x00\x08\x00\x00\x00".to_vec(),
            StandardFormat::Gif,
            StillFormat::Gif,
        ),
        (
            b"\xFF\x0A\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00".to_vec(),
            StandardFormat::Jxl,
            StillFormat::Jxl,
        ),
        (
            b"II\x2A\x00\x08\x00\x00\x00\x00\x00\x00\x00".to_vec(),
            StandardFormat::Tiff,
            StillFormat::Tiff,
        ),
        (
            b"P6\n8 8\n255\n".to_vec(),
            StandardFormat::Ppm,
            StillFormat::Ppm,
        ),
        // A JPEG SOI is three bytes and a Netpbm header eleven, so both sides recognise a file
        // far shorter than a blanket minimum-length floor would admit.
        (isobmff(b"avif"), StandardFormat::Avif, StillFormat::Avif),
    ];
    for (bytes, theirs, ours) in cases {
        assert_eq!(detect_standard_format(bytes), Some(*theirs));
        assert_eq!(StillFormat::from_bytes(bytes), Some(*ours));
    }
}

/// `mif1` says only that a file is HEIF, and both AVIF and HEIC writers put it first. The other
/// brands say which it is, and an AVIF read as a HEIC would be refused though it decodes.
#[test]
fn a_generic_heif_brand_is_what_its_other_brands_say() {
    let mif1 = |compatible: &[u8; 4]| {
        let mut bytes = isobmff(b"mif1");
        bytes.extend([0; 4]);
        bytes.extend(b"miaf");
        bytes.extend(compatible);
        let size = bytes.len() as u32;
        bytes[..4].copy_from_slice(&size.to_be_bytes());
        bytes
    };
    for (compatible, format) in [
        (b"avif", StillFormat::Avif),
        (b"heic", StillFormat::Heic),
        (b"heix", StillFormat::Heic),
    ] {
        assert_eq!(StillFormat::from_bytes(&mif1(compatible)), Some(format));
    }

    let mut avif = avif_bytes(&quadrants(16, 8), None);
    avif[8..12].copy_from_slice(b"mif1");
    let decoded = RawshiftDecoder.decode(&avif, "heic").expect("it decodes");
    assert_eq!(decoded.format, StillFormat::Avif);
}

/// The table on the Thumbnails page, the code's own table and what the decoder does agree, for every
/// format: a decodable one goes from a file to a thumbnail, and any other is refused with a typed
/// error before a decoder runs.
#[test]
fn the_published_format_table_is_what_this_build_does() {
    let page = include_str!("../../../capsule-docs/src/content/docs/design/thumbnails.md");
    let (_, section) = page
        .split_once("### Formats Read\n")
        .expect("the page has the section");
    let section = section.split("\n#").next().expect("a section");
    let rows: Vec<(&str, &str)> = section
        .lines()
        .filter_map(|line| {
            let mut cells = line.strip_prefix('|')?.split('|').map(str::trim);
            let format = cells.nth(1)?.strip_prefix('`')?.strip_suffix('`')?;
            Some((format, cells.next()?))
        })
        .collect();
    assert_eq!(rows.len(), ALL_STILL_FORMATS.len(), "{rows:?}");

    for format in ALL_STILL_FORMATS {
        let published = rows.iter().find(|(mime, _)| *mime == format.mime());
        let (_, previewed) = published.unwrap_or_else(|| panic!("{format} is not on the page"));
        let expected = if format.is_decodable() { "Yes" } else { "No" };
        assert_eq!(*previewed, expected, "{format} on the page");

        let (bytes, ext) = fixture(format);
        assert_eq!(StillFormat::detect(&bytes, ext), Some(format));
        let decoded = decode_guarded(&RawshiftDecoder, &bytes, ext);
        if format.is_decodable() {
            let decoded = decoded.unwrap_or_else(|e| panic!("{format}: {e}"));
            let small = downscale_rgba8(&decoded.image, 256);
            encode(&small, DerivativeFormat::Avif, DerivativeTier::Thumbnail)
                .unwrap_or_else(|e| panic!("a thumbnail of the {format}: {e}"));
        } else {
            let refused = MediaError::UnsupportedFormat {
                format,
                op: FormatOp::Decode,
            };
            assert_eq!(RawshiftDecoder.probe(&bytes, ext), Err(refused.clone()));
            assert_eq!(
                decoded,
                Err(refused),
                "a .{ext} must defer rather than fail"
            );
        }
    }

    // Every media type is distinct, so a `content_type` cannot silently collide.
    let mut mimes = ALL_STILL_FORMATS.map(StillFormat::mime).to_vec();
    mimes.sort_unstable();
    mimes.dedup();
    assert_eq!(mimes.len(), ALL_STILL_FORMATS.len());
}

/// The `[patch.crates-io]` table takes effect only in the root of a workspace, and the fuzz targets
/// are a workspace of their own. If the two differed, what is fuzzed would not be what ships.
#[test]
fn the_fuzz_workspace_patches_the_same_codecs() {
    let table = |manifest: &'static str| -> Vec<&'static str> {
        let (_, table) = manifest
            .split_once("[patch.crates-io]\n")
            .expect("the manifest has a patch table");
        table.lines().take_while(|line| !line.is_empty()).collect()
    };
    let root = table(include_str!("../../../Cargo.toml"));
    assert!(root.iter().any(|line| line.starts_with("gamut-avif ")));
    assert_eq!(root, table(include_str!("../../fuzz/Cargo.toml")));
}

// ── Decode ───────────────────────────────────────────────────────────────────

/// Every decodable format round-trips to the dimensions it was built with, with a full RGBA8
/// buffer and uniform opaque alpha.
#[test]
fn decodes_every_supported_container_to_opaque_rgba8() {
    let frame = gradient(6, 4);
    let cases: &[(Vec<u8>, &str, StillFormat, u32, u32)] = &[
        (jpeg_bytes(&frame, None), "jpg", StillFormat::Jpeg, 6, 4),
        (png_bytes(&frame), "png", StillFormat::Png, 6, 4),
        (jxl_bytes(&frame, None), "jxl", StillFormat::Jxl, 6, 4),
        (hand_written_png(), "png", StillFormat::Png, 2, 2),
        (avif_bytes(&frame, None), "avif", StillFormat::Avif, 6, 4),
        (
            hand_written_webp(6, 4, [1, 2, 3]),
            "webp",
            StillFormat::WebP,
            6,
            4,
        ),
        (hand_written_tiff(), "tif", StillFormat::Tiff, 2, 2),
        (hand_written_gif(), "gif", StillFormat::Gif, 2, 2),
        (hand_written_ppm(), "ppm", StillFormat::Ppm, 2, 2),
    ];
    for (bytes, ext, format, width, height) in cases {
        let decoded = RawshiftDecoder
            .decode(bytes, ext)
            .unwrap_or_else(|e| panic!("decoding the .{ext} fixture: {e}"));
        assert_eq!(decoded.format, *format);
        assert_eq!((decoded.width(), decoded.height()), (*width, *height));
        assert_eq!(
            decoded.image.rgba.len() as u32,
            width * height * 4,
            "the buffer is exactly w*h*4"
        );
        assert!(
            decoded
                .image
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[3] == 255),
            "every decoded frame is opaque"
        );
        assert_eq!(decoded.orientation_applied, 1, "no tag, no transform");
    }
}

/// The hand-built files' actual pixels, checked against the bytes that were written into them.
///
/// This is the one place the suite is not self-consistent: the input owes nothing to the encoder
/// the other cases use, so agreement here is evidence about the decoder rather than about a
/// matched pair.
#[test]
fn a_hand_written_file_decodes_to_the_pixels_it_declares() {
    let four: Vec<u8> = FOUR_PIXELS
        .iter()
        .flat_map(|&[r, g, b]| [r, g, b, 255])
        .collect();
    let one_colour = [200, 100, 50, 255].repeat(15);
    for (bytes, ext, size, pixels) in [
        (hand_written_png(), "png", (2, 2), &four),
        (hand_written_tiff(), "tif", (2, 2), &four),
        (hand_written_gif(), "gif", (2, 2), &four),
        (hand_written_ppm(), "ppm", (2, 2), &four),
        (
            hand_written_webp(5, 3, [200, 100, 50]),
            "webp",
            (5, 3),
            &one_colour,
        ),
    ] {
        let decoded = RawshiftDecoder
            .decode(&bytes, ext)
            .unwrap_or_else(|e| panic!("the hand-built .{ext}: {e}"));
        assert_eq!((decoded.width(), decoded.height()), size, ".{ext}");
        assert_eq!(&decoded.image.rgba, pixels, ".{ext}");
    }
}

/// PNG alpha is **flattened**, not preserved — `rawshift-image` decodes to RGB with no alpha
/// channel. Asserted so the loss cannot regress into an "alpha survives" assumption somewhere
/// downstream.
#[test]
fn png_alpha_is_flattened_to_opaque() {
    // A 1x1 fully transparent RGBA PNG, hand-built for the same reason as the fixture above.
    let raw = vec![0u8, 0, 0, 0, 0]; // filter 0 + RGBA(0,0,0,0)
    let mut zlib = vec![0x78, 0x01, 0x01];
    zlib.extend_from_slice(&(raw.len() as u16).to_le_bytes());
    zlib.extend_from_slice(&(!(raw.len() as u16)).to_le_bytes());
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&1u32.to_be_bytes());
    ihdr.extend_from_slice(&1u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // colour type 6 = RGBA
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(png_chunk(b"IHDR", &ihdr));
    png.extend(png_chunk(b"IDAT", &zlib));
    png.extend(png_chunk(b"IEND", &[]));

    let decoded = RawshiftDecoder
        .decode(&png, "png")
        .expect("RGBA PNG decodes");
    assert_eq!(decoded.image.rgba, vec![0, 0, 0, 255], "alpha is dropped");
}

/// A 2x1 PNG of 16-bit samples, stored.
fn deep_png(samples: [u16; 6]) -> Vec<u8> {
    let mut raw = vec![0u8]; // filter 0
    raw.extend(samples.iter().flat_map(|sample| sample.to_be_bytes()));
    let mut zlib = vec![0x78, 0x01, 0x01];
    zlib.extend_from_slice(&(raw.len() as u16).to_le_bytes());
    zlib.extend_from_slice(&(!(raw.len() as u16)).to_le_bytes());
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut ihdr = [2u32.to_be_bytes(), 1u32.to_be_bytes()].concat();
    ihdr.extend_from_slice(&[16, 2, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(png_chunk(b"IHDR", &ihdr));
    png.extend(png_chunk(b"IDAT", &zlib));
    png.extend(png_chunk(b"IEND", &[]));
    png
}

/// A frame keeps every bit of a 16-bit source, which the 8-bit image drops, and spreads an 8-bit
/// source over the same range.
#[test]
fn a_frame_keeps_the_depth_the_file_holds() {
    let samples = [0x1234, 0x1235, 0xFFFF, 0, 1, 0x8001];
    let png = deep_png(samples);
    let frame = decode_frame(&png, "png").expect("decode");
    assert_eq!((frame.width, frame.height), (2, 1));
    assert_eq!(frame.rgb, samples);
    assert_eq!(frame.source_depth, Some(16));
    assert!(frame.srgb_assumed);
    let narrowed = RawshiftDecoder.decode(&png, "png").expect("decode");
    assert_eq!(
        narrowed.image.rgba,
        [0x12, 0x12, 0xFF, 255, 0, 0, 0x80, 255]
    );

    let eight = gradient(8, 4);
    let frame = decode_frame(&png_bytes(&eight), "png").expect("decode");
    let spread: Vec<u16> = eight
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|px| [px[0], px[1], px[2]].map(|v| u16::from(v) * 257))
        .collect();
    assert_eq!(frame.rgb, spread);
}

/// A RAW frame is a rendering into sRGB, deeper than the 8-bit image of it, and passes the same
/// gate as any input.
#[test]
fn a_raw_frame_is_a_rendering_into_srgb() {
    let dng = dng_cfa(16, 16, &split_cfa(16, 16, 50_000, 5_000), |_| {});
    let frame = decode_frame(&dng, "dng").expect("decode");
    assert!(frame.format.is_raw() && !frame.srgb_assumed);
    let image = RawshiftDecoder.decode(&dng, "dng").expect("decode").image;
    let narrowed: Vec<u8> = frame.rgb.iter().map(|v| (v >> 8) as u8).collect();
    let shown: Vec<u8> = image
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|px| [px[0], px[1], px[2]])
        .collect();
    assert_eq!(narrowed, shown);
    assert!(
        frame.rgb.iter().any(|v| v % 257 != 0),
        "no more than 8 bits"
    );
    assert_eq!(
        decode_frame(b"no picture", "txt"),
        Err(MediaError::NotAStillImage)
    );
}

// ── AVIF decode ──────────────────────────────────────────────────────────────

/// An `ftyp avif` box with no image behind it passes the gate and fails the header probe: a **decode
/// failure** worth reporting, not a no-codec deferral, and never a panic out of the decoder.
#[test]
fn a_truncated_avif_is_a_decode_error_rather_than_a_deferral() {
    let header = isobmff(b"avif");
    for result in [
        RawshiftDecoder.probe(&header, "avif").map(|_| ()),
        decode_guarded(&RawshiftDecoder, &header, "avif").map(|_| ()),
    ] {
        match result {
            Err(MediaError::Decode { format, .. }) => assert_eq!(format, StillFormat::Avif),
            other => panic!("a header-only AVIF must be a decode failure, got {other:?}"),
        }
    }
}

/// Encode a frame as AVIF through gamut's AV1 encoder, optionally embedding `exif`.
///
/// The decode tests need an AVIF source and the suite commits no binary fixtures, so upstream's
/// encoder supplies one. Quality 90 for the same reason as
/// [`jpeg_bytes`].
fn avif_bytes(frame: &RgbaImage, exif: Option<&[u8]>) -> Vec<u8> {
    let encoder = AvifEncoder::lossy(90);
    let encoder = match exif {
        Some(exif) => encoder.with_exif(exif),
        None => encoder,
    };
    encoded(&encoder, frame)
}

/// What upstream has no decoder for defers (`DeferredNoCodec`, backfillable), and what it could not
/// read, or refused as too large, is a failure of the file.
#[test]
fn only_a_gap_upstream_names_defers() {
    use rawshift_image::error::{FormatError, RawError};
    let mapped = |error: RawError| decode_error(StillFormat::Avif, "decode", &error);
    assert_eq!(
        mapped(RawError::Unsupported("film grain".to_owned())),
        MediaError::UnsupportedFormat {
            format: StillFormat::Avif,
            op: FormatOp::Decode,
        }
    );
    let broken = mapped(RawError::Format(FormatError::ImageDecode {
        format: "AVIF",
        message: "hardware AV1 decode failed: unsupported".to_owned(),
    }));
    assert!(matches!(broken, MediaError::Decode { .. }), "{broken:?}");
}

/// An AVIF decodes on any host to upright, opaque RGBA8 whose pixels are the ones encoded, each flat
/// quadrant within the lossy codec's margin.
#[test]
fn an_avif_decodes_to_the_pixels_it_was_built_from() {
    let avif = avif_bytes(&quadrants(64, 48), None);
    let probed = RawshiftDecoder
        .probe(&avif, "avif")
        .expect("the AVIF probes");
    assert_eq!(probed.format, StillFormat::Avif);
    assert_eq!(probed.stored_dimensions, (64, 48));

    let decoded = RawshiftDecoder
        .decode(&avif, "avif")
        .expect("the AVIF decodes");
    assert_eq!(decoded.format, StillFormat::Avif);
    assert_eq!((decoded.width(), decoded.height()), (64, 48));
    assert_eq!(decoded.orientation_applied, 1, "no tag, no transform");
    let (tl, tr, bl, br) = quadrant_means(&decoded.image);
    for (got, want) in [(tl, 0), (tr, 85), (bl, 170), (br, 255)] {
        assert!(
            got.abs_diff(want) <= 8,
            "quadrant mean {got} is within 8 levels of {want}"
        );
    }
}

/// An AVIF's EXIF orientation is read like a JPEG's: a quarter-turn transposes the decoded frame and
/// is reported as consumed.
#[test]
fn an_avif_exif_orientation_is_applied() {
    let avif = avif_bytes(&quadrants(64, 48), Some(&oriented(6)));
    let probed = RawshiftDecoder
        .probe(&avif, "avif")
        .expect("the AVIF probes");
    assert_eq!(probed.orientation, Some(6), "the EXIF tag is read");
    assert_eq!(probed.upright_dimensions(), (48, 64));

    let decoded = RawshiftDecoder
        .decode(&avif, "avif")
        .expect("the AVIF decodes");
    assert_eq!((decoded.width(), decoded.height()), (48, 64));
    assert_eq!(decoded.orientation_applied, 6);
}

/// The budget reaches the decoders that check it themselves, before they allocate: an AVIF against
/// its AV1 sequence header, a TIFF against its directory.
#[test]
fn the_budget_reaches_the_avif_and_tiff_decoders() {
    for (bytes, format, pixels) in [
        (
            avif_bytes(&quadrants(64, 48), None),
            StillFormat::Avif,
            64 * 48,
        ),
        (hand_written_tiff(), StillFormat::Tiff, 4),
    ] {
        assert!(decode_standard(&bytes, format, pixels).is_ok(), "{format}");
        let error = decode_standard(&bytes, format, pixels - 1).expect_err("over the budget");
        assert!(!error.is_unsupported(), "{format}: {error}");
    }
}

/// A decoded frame over the pixel budget is refused even where the header probe admitted it, because
/// a header is a claim its frame need not honour. The check is the same one every standard format's
/// decode passes through, driven here with a budget a small frame can exceed.
#[test]
fn a_decoded_frame_over_the_budget_is_refused() {
    let jpeg = jpeg_bytes(&gradient(64, 48), None);
    let decoded = RawshiftDecoder
        .decode(&jpeg, "jpg")
        .expect("the JPEG decodes");
    assert_eq!(check_decoded_budget(&decoded, 64 * 48), Ok(()));
    assert_eq!(
        check_decoded_budget(&decoded, 64 * 48 - 1),
        Err(MediaError::PixelBudgetExceeded {
            pixels: 64 * 48,
            limit: 64 * 48 - 1,
        })
    );
}

/// Bytes that are no still at all are a distinct outcome from a still with no codec: there is
/// nothing to backfill later.
#[test]
fn non_still_bytes_are_not_a_deferral() {
    assert_eq!(
        RawshiftDecoder.decode(b"\x1AE\xDF\xA3 a webm, not a photo", "webm"),
        Err(MediaError::NotAStillImage)
    );
}

/// A supported format whose bytes are broken is a **decode failure**, not a deferral — the
/// distinction the run summary reports and the one worth investigating.
#[test]
fn corrupt_bytes_of_a_supported_format_are_a_decode_failure() {
    let mut jpeg = jpeg_bytes(&gradient(16, 16), None);
    jpeg.truncate(jpeg.len() / 2);
    match RawshiftDecoder.decode(&jpeg, "jpg") {
        Err(MediaError::Decode { format, .. }) => assert_eq!(format, StillFormat::Jpeg),
        other => panic!("a truncated JPEG must be a decode failure, got {other:?}"),
    }

    // Not even a header: the extension is the only evidence, and it says a format we decode.
    match RawshiftDecoder.decode(b"this is definitely not a jpeg", "jpeg") {
        Err(MediaError::Decode { format, .. }) => assert_eq!(format, StillFormat::Jpeg),
        other => panic!("garbage under a .jpeg name must be a decode failure, got {other:?}"),
    }
}

/// The decode-bomb guard: a header claiming more than the budget is refused before the decoder
/// allocates. Built as a PNG header alone, because the *point* is that no pixel data is needed
/// to trigger it — a 33-byte file must not be able to ask for 21 GB.
#[test]
fn an_oversized_header_is_refused_before_decoding() {
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&30_000u32.to_be_bytes());
    ihdr.extend_from_slice(&30_000u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(png_chunk(b"IHDR", &ihdr));

    assert_eq!(
        RawshiftDecoder.probe(&png, "png"),
        Err(MediaError::PixelBudgetExceeded {
            pixels: 900_000_000,
            limit: MAX_DECODE_PIXELS,
        }),
    );
    assert_eq!(
        RawshiftDecoder.decode(&png, "png"),
        Err(MediaError::PixelBudgetExceeded {
            pixels: 900_000_000,
            limit: MAX_DECODE_PIXELS,
        }),
        "decode probes first, so the guard covers it too"
    );
    // The budget is a ceiling on the frame, not on the file: a small image is unaffected.
    assert!(
        RawshiftDecoder
            .probe(&png_bytes(&gradient(4, 4)), "png")
            .is_ok()
    );
}

/// A probe reports the header's stored dimensions and the EXIF orientation without decoding,
/// and knows which pairs are transposed on display.
#[test]
fn a_probe_reports_stored_dimensions_and_the_upright_pair() {
    let frame = gradient(12, 6);
    let upright = RawshiftDecoder
        .probe(&jpeg_bytes(&frame, Some(&oriented(1))), "jpg")
        .expect("probe");
    assert_eq!(upright.stored_dimensions, (12, 6));
    assert_eq!(upright.upright_dimensions(), (12, 6));
    assert_eq!(upright.orientation, Some(1));
    assert_eq!(upright.gamut, Gamut::Srgb);

    let rotated = RawshiftDecoder
        .probe(&jpeg_bytes(&frame, Some(&oriented(6))), "jpg")
        .expect("probe");
    assert_eq!(rotated.stored_dimensions, (12, 6));
    assert_eq!(
        rotated.upright_dimensions(),
        (6, 12),
        "a quarter-turn transposes what a viewer shows"
    );
}

/// All eight EXIF orientations, as a permutation of four marked quadrants plus the dimension
/// pair. This is the table an upright frame depends on, and it is hand-derived from the EXIF
/// definitions rather than from the transform code.
#[test]
fn every_exif_orientation_lands_upright() {
    // (orientation, transposed?, (TL, TR, BL, BR) after the transform)
    type Quadrants = (u32, u32, u32, u32);
    let table: &[(u16, bool, Quadrants)] = &[
        (1, false, (0, 85, 170, 255)), // identity
        (2, false, (85, 0, 255, 170)), // mirror horizontal
        (3, false, (255, 170, 85, 0)), // rotate 180
        (4, false, (170, 255, 0, 85)), // mirror vertical
        (5, true, (0, 170, 85, 255)),  // transpose
        (6, true, (170, 0, 255, 85)),  // rotate 90 CW
        (7, true, (255, 85, 170, 0)),  // transverse
        (8, true, (85, 255, 0, 170)),  // rotate 90 CCW
    ];
    let (width, height) = (64u32, 32u32);
    let frame = quadrants(width, height);

    for &(orientation, transposed, expected) in table {
        let bytes = jpeg_bytes(&frame, Some(&oriented(orientation)));
        let decoded = RawshiftDecoder
            .decode(&bytes, "jpg")
            .unwrap_or_else(|e| panic!("orientation {orientation}: {e}"));

        assert_eq!(
            decoded.orientation_applied, orientation,
            "the consumed tag is recorded so a renderer does not rotate again"
        );
        let expected_dims = if transposed {
            (height, width)
        } else {
            (width, height)
        };
        assert_eq!(
            (decoded.width(), decoded.height()),
            expected_dims,
            "orientation {orientation} dimensions"
        );

        let got = quadrant_means(&decoded.image);
        let close = |a: u32, b: u32| a.abs_diff(b) <= 20;
        assert!(
            close(got.0, expected.0)
                && close(got.1, expected.1)
                && close(got.2, expected.2)
                && close(got.3, expected.3),
            "orientation {orientation}: quadrants {got:?} are not {expected:?}"
        );
    }
}

/// An orientation value outside 1..=8 is dropped rather than recorded. `apply_orientation`
/// warns and no-ops on one, so honouring it would leave `orientation_applied` claiming a
/// transform that never happened.
#[test]
fn an_out_of_range_orientation_tag_is_ignored() {
    let bytes = jpeg_bytes(&gradient(8, 8), Some(&oriented(42)));
    let probed = RawshiftDecoder.probe(&bytes, "jpg").expect("probe");
    assert_eq!(probed.orientation, None);
    let decoded = RawshiftDecoder.decode(&bytes, "jpg").expect("decode");
    assert_eq!(decoded.orientation_applied, 1);
}

// ── RAW decode: ARW and DNG (issue #589) ─────────────────────────────────────

/// The TIFF and DNG tags the synthetic RAW fixtures write (TIFF 6.0, TIFF/EP, DNG 1.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
enum TiffTag {
    ImageWidth = 0x0100,
    ImageLength = 0x0101,
    BitsPerSample = 0x0102,
    Compression = 0x0103,
    PhotometricInterpretation = 0x0106,
    Make = 0x010F,
    Model = 0x0110,
    StripOffsets = 0x0111,
    Orientation = 0x0112,
    SamplesPerPixel = 0x0115,
    RowsPerStrip = 0x0116,
    StripByteCounts = 0x0117,
    TileWidth = 0x0142,
    TileLength = 0x0143,
    TileOffsets = 0x0144,
    TileByteCounts = 0x0145,
    SubIFDs = 0x014A,
    JPEGInterchangeFormat = 0x0201,
    JPEGInterchangeFormatLength = 0x0202,
    CFARepeatPatternDim = 0x828D,
    CFAPattern = 0x828E,
    GPSLatitudeRef = 1,
    GPSLatitude = 2,
    GPSLongitudeRef = 3,
    GPSLongitude = 4,
    ExifIFDPointer = 0x8769,
    GPSInfoIFDPointer = 0x8825,
    DNGVersion = 0xC612,
    UniqueCameraModel = 0xC614,
    BlackLevelRepeatDim = 0xC619,
    BlackLevel = 0xC61A,
    WhiteLevel = 0xC61D,
    DefaultCropOrigin = 0xC61F,
    DefaultCropSize = 0xC620,
    ColorMatrix1 = 0xC621,
    AsShotNeutral = 0xC628,
    CalibrationIlluminant1 = 0xC65A,
    ActiveArea = 0xC68D,
    OpcodeList2 = 0xC741,
}

/// The camera profile every DNG fixture carries, which gamut's DNG reader requires: a camera
/// whose native space *is* linear sRGB (`ColorMatrix1` is the XYZ-to-linear-sRGB matrix, in
/// ten-thousandths) under D65 (`CalibrationIlluminant1` 21), so a neutral scene stays grey
/// through the colour pipeline.
fn dng_profile() -> [IfdEntry; 3] {
    [
        IfdEntry::ascii(TiffTag::UniqueCameraModel, "Capsule Synthetic"),
        IfdEntry::srationals(
            TiffTag::ColorMatrix1,
            &[
                (32406, 10000),
                (-15372, 10000),
                (-4986, 10000),
                (-9689, 10000),
                (18758, 10000),
                (415, 10000),
                (557, 10000),
                (-2040, 10000),
                (10570, 10000),
            ],
        ),
        IfdEntry::short(TiffTag::CalibrationIlluminant1, 21),
    ]
}

impl TiffTag {
    const fn as_u16(self) -> u16 {
        self as u16
    }
}

/// One IFD entry under construction: its tag, TIFF field type, value count and value bytes
/// (little-endian, as every fixture file is).
#[derive(Debug, Clone)]
struct IfdEntry {
    tag: u16,
    typ: u16,
    count: u32,
    value: Vec<u8>,
}

impl IfdEntry {
    fn new(tag: TiffTag, typ: u16, count: usize, value: Vec<u8>) -> Self {
        Self {
            tag: tag.as_u16(),
            typ,
            count: count as u32,
            value,
        }
    }

    fn short(tag: TiffTag, value: u16) -> Self {
        Self::shorts(tag, &[value])
    }

    fn shorts(tag: TiffTag, values: &[u16]) -> Self {
        let value = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        Self::new(tag, 3, values.len(), value)
    }

    fn long(tag: TiffTag, value: u32) -> Self {
        Self::longs(tag, &[value])
    }

    fn longs(tag: TiffTag, values: &[u32]) -> Self {
        let value = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        Self::new(tag, 4, values.len(), value)
    }

    /// A BigTIFF `LONG8` (type 16) entry, which gamut-ifd also reads in classic TIFF.
    fn long8s(tag: TiffTag, values: &[u64]) -> Self {
        let value = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        Self::new(tag, 16, values.len(), value)
    }

    fn rationals(tag: TiffTag, values: &[(u32, u32)]) -> Self {
        let value = values
            .iter()
            .flat_map(|(n, d)| n.to_le_bytes().into_iter().chain(d.to_le_bytes()))
            .collect();
        Self::new(tag, 5, values.len(), value)
    }

    fn srationals(tag: TiffTag, values: &[(i32, i32)]) -> Self {
        let value = values
            .iter()
            .flat_map(|(n, d)| n.to_le_bytes().into_iter().chain(d.to_le_bytes()))
            .collect();
        Self::new(tag, 10, values.len(), value)
    }

    fn ascii(tag: TiffTag, text: &str) -> Self {
        let mut value = text.as_bytes().to_vec();
        value.push(0);
        let count = value.len();
        Self::new(tag, 2, count, value)
    }

    fn bytes(tag: TiffTag, data: &[u8]) -> Self {
        Self::new(tag, 1, data.len(), data.to_vec())
    }
}

/// A minimal little-endian classic-TIFF writer for the RAW fixtures: a header, then payloads and
/// IFDs appended in the order they are written, each IFD's out-of-line values straight after
/// its entry table, word-aligned.
struct TiffWriter {
    out: Vec<u8>,
}

impl TiffWriter {
    /// A writer holding the 8-byte header, its IFD0 pointer still 0.
    fn new() -> Self {
        Self {
            out: b"II\x2A\x00\x00\x00\x00\x00".to_vec(),
        }
    }

    /// Append `bytes` verbatim, padded to a word boundary, and return their offset.
    fn write_bytes(&mut self, bytes: &[u8]) -> u32 {
        let offset = self.out.len() as u32;
        self.out.extend_from_slice(bytes);
        if !self.out.len().is_multiple_of(2) {
            self.out.push(0);
        }
        offset
    }

    /// Append an IFD of `entries`, sorted by tag as TIFF requires, whose next-IFD pointer is
    /// `next`, and return its offset.
    fn write_ifd(&mut self, entries: &mut [IfdEntry], next: u32) -> u64 {
        entries.sort_by_key(|e| e.tag);
        let start = self.out.len() as u64;
        let mut overflow = start + 2 + 12 * entries.len() as u64 + 4;
        let mut spill = Vec::new();
        self.out
            .extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for entry in entries.iter() {
            self.out.extend_from_slice(&entry.tag.to_le_bytes());
            self.out.extend_from_slice(&entry.typ.to_le_bytes());
            self.out.extend_from_slice(&entry.count.to_le_bytes());
            if entry.value.len() <= 4 {
                let mut inline = [0u8; 4];
                inline[..entry.value.len()].copy_from_slice(&entry.value);
                self.out.extend_from_slice(&inline);
            } else {
                self.out.extend_from_slice(&(overflow as u32).to_le_bytes());
                spill.extend_from_slice(&entry.value);
                if !spill.len().is_multiple_of(2) {
                    spill.push(0);
                }
                overflow = start + 2 + 12 * entries.len() as u64 + 4 + spill.len() as u64;
            }
        }
        self.out.extend_from_slice(&next.to_le_bytes());
        self.out.extend_from_slice(&spill);
        start
    }

    /// Point the header at IFD0.
    fn set_ifd0(&mut self, offset: u32) {
        self.out[4..8].copy_from_slice(&offset.to_le_bytes());
    }
}

/// Write a little-endian TIFF: `payload` first, straight after the header, then whatever IFDs
/// `ifds` writes. `ifds` is given the payload's offset and length and returns IFD0's offset.
fn tiff_file(payload: &[u8], ifds: impl FnOnce(&mut TiffWriter, u32, u32) -> u64) -> Vec<u8> {
    let mut writer = TiffWriter::new();
    let offset = write_blob(&mut writer, payload);
    let ifd0 = ifds(&mut writer, offset, payload.len() as u32);
    writer.set_ifd0(ifd0 as u32);
    writer.out
}

/// Write `bytes` verbatim at the writer's position and return their offset. An odd payload gains
/// one pad byte that the IFD's byte count does not include.
fn write_blob(writer: &mut TiffWriter, bytes: &[u8]) -> u32 {
    writer.write_bytes(bytes)
}

/// Point `entries` at an embedded JPEG written at `offset`, the way IFD0 of an ARW (and the
/// fallback of a DNG) locates one.
fn locate_preview(entries: &mut Vec<IfdEntry>, offset: u32, preview: &[u8]) {
    set_entry(
        entries,
        IfdEntry::long(TiffTag::JPEGInterchangeFormat, offset),
    );
    set_entry(
        entries,
        IfdEntry::long(TiffTag::JPEGInterchangeFormatLength, preview.len() as u32),
    );
}

/// A neutral CFA scene: every site in the left half `bright`, every site in the right half
/// `dark`. Neutral because each CFA colour carries the same value, so demosaic and tone mapping
/// keep the halves grey and ordered — which is what makes orientation observable.
fn split_cfa(width: u32, height: u32, bright: u16, dark: u16) -> Vec<u16> {
    (0..height)
        .flat_map(|_| (0..width).map(move |x| if x < width / 2 { bright } else { dark }))
        .collect()
}

/// Replace (or add) one entry of an IFD under construction.
fn set_entry(entries: &mut Vec<IfdEntry>, entry: IfdEntry) {
    entries.retain(|e| e.tag != entry.tag);
    entries.push(entry);
}

/// An uncompressed 16-bit Bayer DNG of `samples`, with `edit` applied to IFD0's entries.
fn dng_cfa(
    width: u32,
    height: u32,
    samples: &[u16],
    edit: impl FnOnce(&mut Vec<IfdEntry>),
) -> Vec<u8> {
    dng_cfa_with(width, height, samples, |entries, _, _| edit(entries))
}

/// [`dng_cfa`] whose `edit` is also given the strip's offset and length, for a fixture that
/// lists the same strip more than once.
fn dng_cfa_with(
    width: u32,
    height: u32,
    samples: &[u16],
    edit: impl FnOnce(&mut Vec<IfdEntry>, u32, u32),
) -> Vec<u8> {
    dng_cfa_previewed(width, height, samples, &[], edit)
}

/// [`dng_cfa_with`] that also carries `preview` (when it is not empty) as IFD0's embedded JPEG.
fn dng_cfa_previewed(
    width: u32,
    height: u32,
    samples: &[u16],
    preview: &[u8],
    edit: impl FnOnce(&mut Vec<IfdEntry>, u32, u32),
) -> Vec<u8> {
    let payload: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    dng_cfa_stored(width, height, &payload, preview, edit)
}

/// [`dng_cfa_previewed`] over an already stored `payload`, for a strip that is not the samples
/// verbatim (a lossless-JPEG stream, with `edit` setting the compression to match).
fn dng_cfa_stored(
    width: u32,
    height: u32,
    payload: &[u8],
    preview: &[u8],
    edit: impl FnOnce(&mut Vec<IfdEntry>, u32, u32),
) -> Vec<u8> {
    tiff_file(payload, |writer, offset, length| {
        let preview_at = (!preview.is_empty()).then(|| write_blob(writer, preview));
        let mut entries = vec![
            IfdEntry::long(TiffTag::ImageWidth, width),
            IfdEntry::long(TiffTag::ImageLength, height),
            IfdEntry::short(TiffTag::BitsPerSample, 16),
            IfdEntry::short(TiffTag::Compression, 1),
            IfdEntry::short(TiffTag::PhotometricInterpretation, 32803),
            IfdEntry::short(TiffTag::SamplesPerPixel, 1),
            IfdEntry::long(TiffTag::RowsPerStrip, height),
            IfdEntry::long(TiffTag::StripOffsets, offset),
            IfdEntry::long(TiffTag::StripByteCounts, length),
            IfdEntry::shorts(TiffTag::CFARepeatPatternDim, &[2, 2]),
            IfdEntry::bytes(TiffTag::CFAPattern, &[0, 1, 1, 2]),
            IfdEntry::bytes(TiffTag::DNGVersion, &[1, 4, 0, 0]),
            IfdEntry::ascii(TiffTag::Make, "Capsule"),
            IfdEntry::ascii(TiffTag::Model, "Synthetic CFA"),
            IfdEntry::long(TiffTag::WhiteLevel, 65535),
            IfdEntry::rationals(TiffTag::AsShotNeutral, &[(1, 1), (1, 1), (1, 1)]),
        ];
        entries.extend(dng_profile());
        if let Some(at) = preview_at {
            locate_preview(&mut entries, at, preview);
        }
        edit(&mut entries, offset, length);
        writer.write_ifd(&mut entries, 0)
    })
}

/// A ProRAW-shaped DNG: one LinearRaw (already demosaicked) tile of `tile_size`, carried as the
/// JPEG XL codestream of `frame`.
fn dng_linear_jxl(tile_size: (u32, u32), frame: &RgbaImage) -> Vec<u8> {
    dng_linear_jxl_with(&jxl_bytes(frame, None), tile_size, |_, _, _| {})
}

/// [`dng_linear_jxl`] over an arbitrary `codestream`, with `edit` applied to IFD0's entries and
/// given the tile's offset and length.
fn dng_linear_jxl_with(
    codestream: &[u8],
    tile_size: (u32, u32),
    edit: impl FnOnce(&mut Vec<IfdEntry>, u32, u32),
) -> Vec<u8> {
    let (width, height) = tile_size;
    tiff_file(codestream, |writer, offset, length| {
        let mut entries = vec![
            IfdEntry::long(TiffTag::ImageWidth, width),
            IfdEntry::long(TiffTag::ImageLength, height),
            IfdEntry::shorts(TiffTag::BitsPerSample, &[16, 16, 16]),
            IfdEntry::short(TiffTag::Compression, 52546),
            IfdEntry::short(TiffTag::PhotometricInterpretation, 34892),
            IfdEntry::short(TiffTag::SamplesPerPixel, 3),
            IfdEntry::long(TiffTag::TileWidth, width),
            IfdEntry::long(TiffTag::TileLength, height),
            IfdEntry::long(TiffTag::TileOffsets, offset),
            IfdEntry::long(TiffTag::TileByteCounts, length),
            IfdEntry::bytes(TiffTag::DNGVersion, &[1, 7, 0, 0]),
            IfdEntry::ascii(TiffTag::Make, "Capsule"),
            IfdEntry::ascii(TiffTag::Model, "Synthetic ProRAW"),
            IfdEntry::rationals(TiffTag::AsShotNeutral, &[(1, 1), (1, 1), (1, 1)]),
        ];
        entries.extend(dng_profile());
        edit(&mut entries, offset, length);
        writer.write_ifd(&mut entries, 0)
    })
}

/// Append the `count` low bits of `value` to `bits`, most significant first.
fn push_bits(bits: &mut Vec<bool>, value: u32, count: u32) {
    for i in (0..count).rev() {
        bits.push((value >> i) & 1 == 1);
    }
}

/// Encode `samples` as a single-component lossless JPEG (ITU-T T.81 Annex H, SOF3, predictor 1),
/// written from the standard rather than from the decoder: the first sample is predicted from
/// `1 << (precision - 1)`, the rest of the first row from the left, the first column from above,
/// and everything else from the left. The Huffman table is deliberately flat — sixteen 5-bit
/// codes, one per difference category — so the encoder needs no code-length optimisation.
fn ljpeg_encode(width: u32, height: u32, precision: u8, samples: &[u16]) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let mut out = vec![0xFF, 0xD8]; // SOI
    out.extend_from_slice(&[0xFF, 0xC3, 0x00, 0x0B, precision]); // SOF3, length 11
    out.extend_from_slice(&(height as u16).to_be_bytes());
    out.extend_from_slice(&(width as u16).to_be_bytes());
    out.extend_from_slice(&[1, 1, 0x11, 0]); // one component: id 1, 1x1 sampling
    out.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x23, 0x00]); // DHT, length 35, DC table 0
    let mut code_lengths = [0u8; 16];
    code_lengths[4] = 16; // sixteen codes of length 5
    out.extend_from_slice(&code_lengths);
    out.extend(0..16u8); // the symbols: categories 0..=15
    out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 1, 1, 0x00, 1, 0, 0]); // SOS, predictor 1

    let mut bits = Vec::new();
    let initial = 1i32 << (precision - 1);
    let at = |x: usize, y: usize| i32::from(samples[y * w + x]);
    for y in 0..h {
        for x in 0..w {
            let predicted = match (x, y) {
                (0, 0) => initial,
                (_, 0) => at(x - 1, 0),
                (0, _) => at(0, y - 1),
                _ => at(x - 1, y),
            };
            let diff = at(x, y) - predicted;
            let category = 32 - diff.unsigned_abs().leading_zeros();
            // T.81 F.1.2.1.1: a negative difference is sent as its ones' complement.
            let magnitude = if diff >= 0 {
                diff as u32
            } else {
                (diff + (1 << category) - 1) as u32
            };
            push_bits(&mut bits, category, 5);
            push_bits(&mut bits, magnitude, category);
        }
    }
    while bits.len() % 8 != 0 {
        bits.push(true); // pad with ones, as T.81 F.1.2.3 requires
    }
    for byte in bits.chunks(8) {
        let byte = byte
            .iter()
            .fold(0u8, |acc, &bit| (acc << 1) | u8::from(bit));
        out.push(byte);
        if byte == 0xFF {
            out.push(0x00); // byte stuffing
        }
    }
    out.extend_from_slice(&[0xFF, 0xD9]); // EOI
    out
}

/// A Sony ARW of 14-bit `samples`: IFD0 names the camera and points at a raw SubIFD holding one
/// lossless-JPEG strip, the layout of Sony's "lossless compressed" mode. `ifd0` and `raw` edit
/// the two IFDs' entries.
fn sony_arw(
    width: u32,
    height: u32,
    samples: &[u16],
    ifd0: impl FnOnce(&mut Vec<IfdEntry>),
    raw: impl FnOnce(&mut Vec<IfdEntry>),
) -> Vec<u8> {
    sony_arw_previewed(width, height, samples, &[], ifd0, raw)
}

/// [`sony_arw`] that also carries `preview` (when it is not empty) as IFD0's embedded JPEG.
fn sony_arw_previewed(
    width: u32,
    height: u32,
    samples: &[u16],
    preview: &[u8],
    ifd0: impl FnOnce(&mut Vec<IfdEntry>),
    raw: impl FnOnce(&mut Vec<IfdEntry>),
) -> Vec<u8> {
    let stream = ljpeg_encode(width, height, 14, samples);
    tiff_file(&stream, |writer, offset, length| {
        let preview_at = (!preview.is_empty()).then(|| write_blob(writer, preview));
        let mut raw_entries = vec![
            IfdEntry::long(TiffTag::ImageWidth, width),
            IfdEntry::long(TiffTag::ImageLength, height),
            IfdEntry::short(TiffTag::BitsPerSample, 14),
            IfdEntry::short(TiffTag::Compression, 7),
            IfdEntry::short(TiffTag::PhotometricInterpretation, 32803),
            IfdEntry::short(TiffTag::SamplesPerPixel, 1),
            IfdEntry::long(TiffTag::StripOffsets, offset),
            IfdEntry::long(TiffTag::StripByteCounts, length),
            IfdEntry::bytes(TiffTag::CFAPattern, &[0, 1, 1, 2]),
            IfdEntry::shorts(TiffTag::BlackLevel, &[0, 0, 0, 0]),
            IfdEntry::short(TiffTag::WhiteLevel, 16383),
        ];
        raw(&mut raw_entries);
        let raw_ifd = writer.write_ifd(&mut raw_entries, 0);
        let mut entries = vec![
            IfdEntry::ascii(TiffTag::Make, "SONY"),
            // Not a real body: `rawshift-image` looks the model up in its camera database for a
            // colour matrix, and a real one would tint this white-balance-free neutral scene.
            IfdEntry::ascii(TiffTag::Model, "ILCE-SYNTHETIC"),
            IfdEntry::long(TiffTag::SubIFDs, raw_ifd as u32),
        ];
        if let Some(at) = preview_at {
            locate_preview(&mut entries, at, preview);
        }
        ifd0(&mut entries);
        writer.write_ifd(&mut entries, 0)
    })
}

/// A Canon CR2 of 14-bit `samples`: four directories in a chain, the last of which locates one
/// lossless-JPEG strip. `ifd0` edits the first one's entries.
fn canon_cr2(
    width: u32,
    height: u32,
    samples: &[u16],
    ifd0: impl FnOnce(&mut Vec<IfdEntry>),
) -> Vec<u8> {
    let stream = ljpeg_encode(width, height, 14, samples);
    // The marker of the format, which stands right after the TIFF header.
    tiff_file(b"CR\x02\x00", |writer, _, _| {
        let offset = write_blob(writer, &stream);
        let mut raw = [
            IfdEntry::short(TiffTag::Compression, 6),
            IfdEntry::long(TiffTag::StripOffsets, offset),
            IfdEntry::long(TiffTag::StripByteCounts, stream.len() as u32),
        ];
        let mut next = writer.write_ifd(&mut raw, 0);
        for _ in 0..2 {
            let mut other = [IfdEntry::short(TiffTag::Compression, 6)];
            next = writer.write_ifd(&mut other, next as u32);
        }
        let mut entries = vec![
            IfdEntry::ascii(TiffTag::Make, "Canon"),
            // Not a real body, for the reason `sony_arw_previewed` gives.
            IfdEntry::ascii(TiffTag::Model, "Canon Synthetic"),
        ];
        ifd0(&mut entries);
        writer.write_ifd(&mut entries, next as u32)
    })
}

/// A Nikon NEF of 14-bit `samples`, uncompressed in a raw SubIFD. `ifd0` edits IFD0's entries.
fn nikon_nef(
    width: u32,
    height: u32,
    samples: &[u16],
    ifd0: impl FnOnce(&mut Vec<IfdEntry>),
) -> Vec<u8> {
    let payload: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    tiff_file(&payload, |writer, offset, length| {
        let mut raw = [
            IfdEntry::long(TiffTag::ImageWidth, width),
            IfdEntry::long(TiffTag::ImageLength, height),
            IfdEntry::short(TiffTag::BitsPerSample, 14),
            IfdEntry::short(TiffTag::Compression, 1),
            IfdEntry::short(TiffTag::PhotometricInterpretation, 32803),
            IfdEntry::long(TiffTag::StripOffsets, offset),
            IfdEntry::long(TiffTag::StripByteCounts, length),
            IfdEntry::bytes(TiffTag::CFAPattern, &[0, 1, 1, 2]),
        ];
        let raw = writer.write_ifd(&mut raw, 0);
        let mut entries = vec![
            IfdEntry::ascii(TiffTag::Make, "NIKON CORPORATION"),
            IfdEntry::ascii(TiffTag::Model, "NIKON SYNTHETIC"),
            IfdEntry::long(TiffTag::SubIFDs, raw as u32),
        ];
        ifd0(&mut entries);
        writer.write_ifd(&mut entries, 0)
    })
}

/// A Fujifilm RAF of 14-bit `samples`, unpacked, with `preview` as its JPEG. `xtrans` gives it the
/// 6x6 colour layout of an X-Trans sensor, and it is a Bayer one otherwise.
fn fujifilm_raf(width: u16, height: u16, samples: &[u16], preview: &[u8], xtrans: bool) -> Vec<u8> {
    fujifilm_raf_of_area(width, height, samples, preview, xtrans, None)
}

/// [`fujifilm_raf`], which states with `area` the part of the sensor that is the picture: top, left,
/// height and width.
fn fujifilm_raf_of_area(
    width: u16,
    height: u16,
    samples: &[u16],
    preview: &[u8],
    xtrans: bool,
    area: Option<[u16; 4]>,
) -> Vec<u8> {
    let entries = 1 + u8::from(xtrans) + if area.is_some() { 2 } else { 0 };
    let mut directory = vec![0, 0, 0, entries];
    if let Some([top, left, height, width]) = area {
        for (tag, pair) in [(0x10, [top, left]), (0x11, [height, width])] {
            directory.extend([0x01, tag, 0, 4]);
            directory.extend(pair.iter().flat_map(|value| value.to_be_bytes()));
        }
    }
    directory.extend([0x01, 0x00, 0, 4]);
    directory.extend(height.to_be_bytes());
    directory.extend(width.to_be_bytes());
    if xtrans {
        directory.extend([0x01, 0x31, 0, 36]);
        for row in [
            b"121110", b"010121", b"101112", b"121110", b"010121", b"101112",
        ] {
            // Red, green and blue as 0, 1 and 2: five greens to two of the others in three.
            directory.extend(row.map(|cell| cell - b'0'));
        }
    }
    let mut raf = b"FUJIFILMCCD-RAW ".to_vec();
    raf.resize(160, 0);
    raf[0x1C..0x1C + 9].copy_from_slice(b"SYNTHETIC");
    let mut block = |field: Option<usize>, bytes: &[u8]| {
        let offset = raf.len() as u32;
        raf.extend(bytes);
        if let Some(field) = field.filter(|_| !bytes.is_empty()) {
            raf[field..field + 4].copy_from_slice(&offset.to_be_bytes());
            raf[field + 4..field + 8].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
        }
    };
    block(Some(0x54), preview);
    block(Some(0x5C), &directory);
    let sensor: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    block(Some(0x64), &sensor);
    raf
}

/// A synthetic Canon CR3 of a scene whose left half is bright: the boxes that state the camera and
/// locate the sensor data, and the data as one tile of lossless CRX. Each field is something a test
/// makes the file lie about.
#[derive(Clone)]
struct Cr3 {
    /// What the codec configuration states, and the picture holds unless a test changes it.
    size: (u32, u32),
    /// The first and the last column and row of the picture, as `[left, top, right, bottom]`.
    area: Option<[u16; 4]>,
    /// The IFD0 in the `CMT1` box.
    ifd0: Vec<u8>,
    /// The encoding type: 0 for a photo, 3 for a RAW burst.
    encoding: u8,
    /// Whether the track says how its data is coded.
    configured: bool,
    /// Bytes of sensor data stated beyond the ones there.
    excess: u32,
    data: Vec<u8>,
}

impl Cr3 {
    fn new(width: u32, height: u32) -> Self {
        Self {
            size: (width, height),
            area: None,
            ifd0: exif(1, "Canon Synthetic"),
            encoding: 0,
            configured: true,
            excess: 0,
            data: crx_encode(width, height, 12_000, 1_200),
        }
    }

    fn turned(orientation: u16) -> Self {
        Self {
            ifd0: oriented(orientation),
            ..Self::new(64, 48)
        }
    }

    fn file(&self) -> Vec<u8> {
        let words = |values: &[u32]| -> Vec<u8> {
            values
                .iter()
                .flat_map(|value| value.to_be_bytes())
                .collect()
        };
        let (width, height) = self.size;
        // The version 0x100, one tile, 14 bits in four planes, and the size of the header.
        let mut codec = words(&[0, 0x0100_0000, width, height, width, height]);
        codec.extend([14, 0x40, self.encoding << 4, 0]);
        codec.extend((CRX_HEADER_BYTES as u32).to_be_bytes());
        // The fields of the sample entry, of which only the size of the picture is read.
        let mut entry = vec![0; 82];
        if self.configured {
            entry.extend(bmff_box(b"CMP1", &codec));
        }
        if let Some(area) = self.area {
            let mut fields = vec![0; 16];
            fields.extend(area.iter().flat_map(|side| side.to_be_bytes()));
            let area = [vec![0; 4], bmff_box(b"IAD1", &fields)].concat();
            entry.extend(bmff_box(b"CDI1", &area));
        }
        let stated = self.data.len() as u32 + self.excess;
        let head = |offset: usize| {
            let samples = [
                bmff_box(
                    b"stsd",
                    &[words(&[0, 1]), bmff_box(b"CRAW", &entry)].concat(),
                ),
                bmff_box(b"stsz", &words(&[0, stated, 1])),
                bmff_box(b"stco", &words(&[0, 1, offset as u32])),
            ];
            let table = bmff_box(b"minf", &bmff_box(b"stbl", &samples.concat()));
            let canon = [
                b"\x85\xC0\xB6\x87\x82\x0F\x11\xE0\x81\x11\xF4\xCE\x46\x2B\x6A\x48".to_vec(),
                bmff_box(b"CNCV", b"CanonCR3_001/00.09.00/00.00.00"),
                bmff_box(b"CMT1", &self.ifd0),
            ];
            let movie = [
                bmff_box(b"uuid", &canon.concat()),
                bmff_box(b"trak", &bmff_box(b"mdia", &table)),
            ];
            [
                bmff_box(b"ftyp", b"crx \0\0\0\x01crx isom"),
                bmff_box(b"moov", &movie.concat()),
            ]
            .concat()
        };
        let mut file = head(head(0).len());
        file.extend(&self.data);
        file
    }
}

/// An ISO-BMFF box.
fn bmff_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let size = 8 + body.len() as u32;
    [&size.to_be_bytes()[..], kind, body].concat()
}

/// The header of [`crx_encode`]: a record for the tile, and two for each of the four planes.
const CRX_HEADER_BYTES: usize = 12 + 4 * (12 + 12);

/// A scene of 14 bits as the lossless kind of Canon's CRX: four planes of a quarter of the picture,
/// each coded as differences to its median edge prediction in adaptive Golomb-Rice codes. The scene
/// is grey, `bright` on the left and `dark` on the right. Every second column of a plane is one level
/// up, so that no two neighbours are equal and the run mode never starts.
fn crx_encode(width: u32, height: u32, bright: i32, dark: i32) -> Vec<u8> {
    let (width, height) = (width as usize / 2, height as usize / 2);
    let mut low_bits = 0u32;
    // The first row looks flat to the decoder, which asks for a run there: one of length 0.
    let mut bits = vec![false];
    let row: Vec<i32> = (0..width)
        .map(|x| if x < width / 2 { bright } else { dark } + (x % 2) as i32 - (1 << 13))
        .collect();
    for y in 0..height {
        // All rows are alike, and what is above the first is 0.
        let above = |x: usize| if y == 0 { 0 } else { row[x] };
        for x in 0..width {
            let prediction = if x == 0 {
                above(0)
            } else {
                let (left, up) = (row[x - 1], above(x));
                (left + up - above(x - 1)).clamp(left.min(up), left.max(up))
            };
            let difference = row[x] - prediction;
            let code = (difference << 1 ^ difference >> 31) as u32;
            let mut put = |value: u32, count: u32| {
                bits.extend((0..count).rev().map(|bit| u64::from(value) >> bit & 1 == 1));
            };
            let zeros = code >> low_bits;
            if zeros < 41 {
                put(0, zeros);
                put(1, 1);
                put(code & ((1 << low_bits) - 1), low_bits);
            } else {
                put(0, 41);
                put(1, 1);
                put(code, 21);
            }
            let seen = if y > 0 && x + 1 < width {
                code / 2 + above(x).abs_diff(above(x + 1))
            } else {
                code
            };
            let scaled = seen >> low_bits;
            let falls = seen < (1 << low_bits) / 2;
            low_bits =
                (low_bits - u32::from(falls) + u32::from(scaled > 2) + u32::from(scaled > 5))
                    .min(15);
        }
    }
    let plane: Vec<u8> = bits
        .chunks(8)
        .map(|byte| {
            let set = byte.iter().enumerate().filter(|(_, bit)| **bit);
            set.fold(0, |byte, (at, _)| byte | 0x80 >> at)
        })
        .collect();

    let mut data = Vec::new();
    let mut record = |kind: u8, size: usize, fields: u32| {
        data.extend([0xFF, kind, 0, 8]);
        data.extend((size as u32).to_be_bytes());
        data.extend(fields.to_be_bytes());
    };
    record(1, 4 * plane.len(), 0);
    for index in 0..4 {
        // The plane is predicted, and its one subband has the quantiser of step 1.
        record(2, plane.len(), index << 28 | 1 << 27);
        record(3, plane.len(), 4 << 19);
    }
    assert_eq!(data.len(), CRX_HEADER_BYTES);
    for _ in 0..4 {
        data.extend(&plane);
    }
    data
}

/// A synthetic Canon CRW of 64x16 samples of 12 bits whose left quarter is bright: CIFF blocks that
/// state the camera, the sensor and the rotation, and the compressed sensor data.
#[derive(Clone)]
struct Crw {
    /// What SensorInfo states, and the picture holds unless a test changes it.
    size: (u16, u16),
    /// The borders of the picture on the sensor: left, top, right and bottom.
    borders: [u16; 4],
    /// Clockwise, in degrees.
    rotation: i32,
    /// The first value of ColorInfo2, which is above 512 for filters in complementary colours.
    filters: Option<u16>,
}

impl Crw {
    fn new() -> Self {
        Self {
            size: (64, 16),
            borders: [0, 0, 63, 15],
            rotation: 0,
            filters: None,
        }
    }

    fn file(&self) -> Vec<u8> {
        let shorts = |values: &[u16]| -> Vec<u8> {
            values
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect()
        };
        let longs = |values: &[u32]| -> Vec<u8> {
            values
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect()
        };
        let sensor = crw_encode();
        let (width, height) = self.size;
        let [left, top, right, bottom] = self.borders;
        let aspect = 1.0_f32.to_bits();
        let picture = [
            u32::from(width),
            u32::from(height),
            aspect,
            self.rotation as u32,
        ];
        let mut properties = vec![
            (
                0x1031,
                shorts(&[34, width, height, 1, 1, left, top, right, bottom]),
            ),
            (0x1835, longs(&[0, 0, 514, sensor.len() as u32])),
        ];
        if let Some(kind) = self.filters {
            properties.push((0x102C, shorts(&[kind, 0, 0, 0])));
        }
        let camera = ciff_block(&[(0x080A, b"Canon\0Canon Synthetic\0".to_vec())]);
        let image = ciff_block(&[
            (0x2807, camera),
            (0x1810, longs(&picture)),
            (0x300B, ciff_block(&properties)),
        ]);
        let mut file = b"II\x1A\0\0\0HEAPCCDR\x02\0\x01\0\0\0\0\0\0\0\0\0".to_vec();
        file.extend(ciff_block(&[(0x2005, sensor), (0x300A, image)]));
        file
    }
}

/// A block of a CIFF file: the values, the directory that locates them, and where that is.
fn ciff_block(values: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut block = Vec::new();
    let mut directory = (values.len() as u16).to_le_bytes().to_vec();
    for (tag, value) in values {
        directory.extend(tag.to_le_bytes());
        directory.extend((value.len() as u32).to_le_bytes());
        directory.extend((block.len() as u32).to_le_bytes());
        block.extend(value);
    }
    let at = block.len() as u32;
    block.extend(directory);
    block.extend(at.to_le_bytes());
    block
}

/// The sensor data of [`Crw`]: the lowest two bits of each sample, which are 0, then 514 bytes that
/// nothing reads, then the upper ten bits in the Huffman codes of Canon's table 0. Each row is a block
/// of 64 and starts from 512 again: 750 in 32 columns and 75 in the others.
fn crw_encode() -> Vec<u8> {
    let mut bits = Vec::new();
    let mut put = |value: u32, count: u32| {
        bits.extend((0..count).rev().map(|bit| value >> bit & 1 == 1));
    };
    for row in 0..16 {
        // The first column is 238 up. That difference carries over, so later rows state none.
        if row == 0 {
            put(0b11100, 5); // 8 bits follow.
            put(238, 8);
        } else {
            put(0b11110, 5); // No bits follow.
        }
        put(0b11_1010, 6); // The second column, 8 bits.
        put(238, 8);
        // 14 columns alike, and then the first two that are 675 down, of 10 bits each.
        put(0xFFF7, 16);
        put(1023 - 675, 10);
        put(0b11_1111_1010, 10);
        put(1023 - 675, 10);
        put(0b1_1111_1011, 9); // The rest of the block is alike.
    }
    bits.resize(bits.len().next_multiple_of(8), true);
    let mut data = vec![0; 64 * 16 / 4 + 514];
    for byte in bits.as_chunks::<8>().0 {
        let byte = byte.iter().fold(0, |byte, bit| byte << 1 | u8::from(*bit));
        data.push(byte);
        // As in a JPEG, a zero follows it.
        if byte == 0xFF {
            data.push(0);
        }
    }
    data
}

/// The mean luminance (red channel; the scenes are grey) of each half of a frame, as
/// `(left, right, top, bottom)`.
fn half_means(image: &RgbaImage) -> (u32, u32, u32, u32) {
    let (w, h) = (image.width as usize, image.height as usize);
    let mean = |xs: std::ops::Range<usize>, ys: std::ops::Range<usize>| -> u32 {
        let (mut sum, mut n) = (0u64, 0u64);
        for y in ys.clone() {
            for x in xs.clone() {
                sum += u64::from(image.rgba[(y * w + x) * 4]);
                n += 1;
            }
        }
        (sum / n.max(1)) as u32
    };
    (
        mean(0..w / 2, 0..h),
        mean(w / 2..w, 0..h),
        mean(0..w, 0..h / 2),
        mean(0..w, h / 2..h),
    )
}

/// Every RAW family in the coverage table decodes through the RAW pipeline to upright, opaque
/// RGBA8 that still shows the scene: the bright half stays brighter, and grey stays grey.
#[test]
fn every_raw_family_decodes_through_the_raw_pipeline() {
    let (width, height) = (24u32, 12u32);
    let samples = split_cfa(width, height, 12_000, 1_200);
    let raf = |xtrans| fujifilm_raf(24, 12, &samples, &[], xtrans);
    let cases = [
        (
            dng_cfa(
                width,
                height,
                &split_cfa(width, height, 50_000, 5_000),
                |_| {},
            ),
            "dng",
            StillFormat::Dng,
            16,
        ),
        (
            sony_arw(
                width,
                height,
                &split_cfa(width, height, 12_000, 1_200),
                |_| {},
                |_| {},
            ),
            "arw",
            StillFormat::Arw,
            14,
        ),
        (
            canon_cr2(width, height, &samples, |_| {}),
            "cr2",
            StillFormat::Cr2,
            14,
        ),
        (
            nikon_nef(width, height, &samples, |_| {}),
            "nef",
            StillFormat::Nef,
            14,
        ),
        (raf(false), "raf", StillFormat::Raf, 14),
        (raf(true), "raf", StillFormat::Raf, 14),
        (Cr3::new(64, 48).file(), "cr3", StillFormat::Cr3, 14),
        (Crw::new().file(), "crw", StillFormat::Crw, 12),
    ];
    for (bytes, ext, format, bit_depth) in cases {
        // Canon's codecs have a smallest picture, and the CRW's seam is at a quarter of the row.
        let (width, height, seam) = match format {
            StillFormat::Cr3 => (64, 48, 32),
            StillFormat::Crw => (64, 16, 16),
            _ => (width, height, width / 2),
        };
        let probed = RawshiftDecoder
            .probe(&bytes, ext)
            .unwrap_or_else(|e| panic!("probing the .{ext} fixture: {e}"));
        assert_eq!(probed.format, format);
        assert_eq!(probed.stored_dimensions, (width, height));
        assert_eq!(probed.bit_depth, Some(bit_depth));
        assert_eq!(probed.gamut, Gamut::Srgb);
        // The two Canon fixtures state that they are upright, and the others state nothing.
        assert!(matches!(probed.orientation, None | Some(1)), ".{ext}");

        let decoded = decode_guarded(&RawshiftDecoder, &bytes, ext)
            .unwrap_or_else(|e| panic!("decoding the .{ext} fixture: {e}"));
        assert_eq!(decoded.format, format);
        assert_eq!((decoded.width(), decoded.height()), (width, height));
        assert_eq!(decoded.image.rgba.len() as u32, width * height * 4);
        assert!(
            decoded
                .image
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[3] == 255)
        );
        assert_eq!(decoded.orientation_applied, 1);
        assert_eq!(decoded.gamut, Gamut::Srgb);

        let (left, right, _, _) = half_means(&decoded.image);
        assert!(
            left > right + 40,
            ".{ext}: the bright half ({left}) must stay brighter than the dark one ({right})"
        );
        // Grey away from the seam and the frame's own border: bilinear interpolates each colour
        // from different neighbours, so the columns either side of the bright/dark edge fringe
        // by construction, and the outermost rings have only one side to interpolate from.
        let (w, h) = (width as usize, height as usize);
        let interior = decoded
            .image
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                let (x, y) = (i % w, i / w);
                x.abs_diff(seam as usize) > 3 && (2..w - 2).contains(&x) && (2..h - 2).contains(&y)
            });
        for (i, px) in interior {
            assert!(
                px[0].abs_diff(px[1]) <= 12 && px[1].abs_diff(px[2]) <= 12,
                ".{ext}: a neutral scene decodes grey, but pixel {i} is {px:?}"
            );
        }
    }
}

/// A RAW that states which part of its sensor is the picture is that size, and the probe says so
/// before the decode. The masked border shows in neither.
#[test]
fn a_raw_is_the_size_of_its_image_area() {
    let samples = split_cfa(24, 12, 12_000, 1_200);
    let bytes = fujifilm_raf_of_area(24, 12, &samples, &[], false, Some([2, 4, 8, 16]));

    let probed = RawshiftDecoder.probe(&bytes, "raf").expect("probe");
    assert_eq!(probed.stored_dimensions, (16, 8));
    let decoded = RawshiftDecoder.decode(&bytes, "raf").expect("decode");
    assert_eq!((decoded.width(), decoded.height()), (16, 8));
}

/// `process` applies the orientation its reader reports, and Capsule the one a CR2, CR3, CRW, NEF or RAF
/// states and its reader does not. Either way it is applied once: a quarter turn transposes the frame once, and the bright left half lands on top.
#[test]
fn a_raw_orientation_is_applied_exactly_once() {
    let (width, height) = (16u32, 8u32);
    let dng = dng_cfa(
        width,
        height,
        &split_cfa(width, height, 50_000, 5_000),
        |e| {
            set_entry(e, IfdEntry::short(TiffTag::Orientation, 6));
        },
    );
    let arw = sony_arw(
        width,
        height,
        &split_cfa(width, height, 12_000, 1_200),
        |e| set_entry(e, IfdEntry::short(TiffTag::Orientation, 6)),
        |_| {},
    );
    let samples = split_cfa(width, height, 12_000, 1_200);
    let turned = |e: &mut Vec<IfdEntry>| set_entry(e, IfdEntry::short(TiffTag::Orientation, 6));
    let cr2 = canon_cr2(width, height, &samples, turned);
    let nef = nikon_nef(width, height, &samples, turned);
    let preview = jpeg_bytes(&quadrants(40, 24), Some(&oriented(6)));
    let raf = fujifilm_raf(16, 8, &samples, &preview, false);
    for (bytes, ext) in [
        (dng, "dng"),
        (arw, "arw"),
        (cr2, "cr2"),
        (nef, "nef"),
        (raf, "raf"),
        (Cr3::turned(6).file(), "cr3"),
        (
            Crw {
                rotation: 90,
                ..Crw::new()
            }
            .file(),
            "crw",
        ),
    ] {
        let (width, height) = match ext {
            "cr3" => (64, 48),
            "crw" => (64, 16),
            _ => (width, height),
        };
        let probed = RawshiftDecoder.probe(&bytes, ext).expect("probe");
        assert_eq!(probed.orientation, Some(6));
        assert_eq!(probed.stored_dimensions, (width, height));
        assert_eq!(probed.upright_dimensions(), (height, width));

        let decoded = RawshiftDecoder.decode(&bytes, ext).expect("decode");
        assert_eq!(decoded.orientation_applied, 6);
        assert_eq!(
            (decoded.width(), decoded.height()),
            (height, width),
            ".{ext}: one quarter turn, not two"
        );
        let (_, _, top, bottom) = half_means(&decoded.image);
        assert!(
            top > bottom + 40,
            ".{ext}: rotating 90 degrees clockwise puts the left half on top ({top} vs {bottom})"
        );
    }
}

/// XYZ to the camera, of the shape a real body has: Sony's ILCE-7M4 under D65.
const REAL_CAMERA_MATRIX: [(i32, i32); 9] = [
    (7460, 10000),
    (-2365, 10000),
    (-588, 10000),
    (-5687, 10000),
    (13442, 10000),
    (2474, 10000),
    (-624, 10000),
    (1156, 10000),
    (6584, 10000),
];

/// What a camera with [`REAL_CAMERA_MATRIX`] records of D65 white.
const REAL_CAMERA_DAYLIGHT: [f64; 3] = [0.4086, 1.0730, 0.7734];

/// Tungsten white as the same camera records it: more red than in daylight, and less blue.
const REAL_CAMERA_TUNGSTEN: [f64; 3] = [0.72, 1.0, 0.36];

/// The decoded picture of a flat scene: `scene` on the red, green and blue sites of a camera with
/// [`REAL_CAMERA_MATRIX`], whose file states `neutral` as its white.
fn real_camera_scene(scene: [u16; 3], neutral: [f64; 3]) -> RgbaImage {
    let (width, height) = (16u32, 8u32);
    let samples: Vec<u16> = (0..width * height)
        .map(|i| scene[(i / width % 2 + i % width % 2) as usize])
        .collect();
    let dng = dng_cfa(width, height, &samples, |e| {
        set_entry(
            e,
            IfdEntry::srationals(TiffTag::ColorMatrix1, &REAL_CAMERA_MATRIX),
        );
        let brightest = neutral.iter().copied().fold(0.0, f64::max);
        let neutral = neutral.map(|v| ((v / brightest * 10_000.0) as u32, 10_000));
        set_entry(e, IfdEntry::rationals(TiffTag::AsShotNeutral, &neutral));
    });
    RawshiftDecoder.decode(&dng, "dng").expect("decode").image
}

/// White is grey in the light the photo was taken in, not only in the one the camera's matrix was
/// measured in.
#[test]
fn a_neutral_scene_from_a_real_camera_is_grey_in_any_light() {
    for light in [REAL_CAMERA_DAYLIGHT, REAL_CAMERA_TUNGSTEN] {
        let image = real_camera_scene(light.map(|v| (v * 20_000.0) as u16), light);
        for px in image.rgba.as_chunks::<4>().0 {
            assert!(
                px[0].abs_diff(px[1]) <= 2 && px[1].abs_diff(px[2]) <= 2,
                "white recorded as {light:?} came out as {px:?}"
            );
            assert!((40..=220).contains(&px[1]), "it is a mid grey: {px:?}");
        }
    }
}

/// A highlight that fills every channel of the sensor holds no colour, so it is white.
#[test]
fn a_clipped_highlight_from_a_real_camera_is_white() {
    for neutral in [REAL_CAMERA_DAYLIGHT, REAL_CAMERA_TUNGSTEN] {
        let image = real_camera_scene([u16::MAX; 3], neutral);
        for px in image.rgba.as_chunks::<4>().0 {
            assert!(
                px[..3].iter().all(|v| *v >= 250),
                "full channels under {neutral:?} came out as {px:?}"
            );
        }
    }
}

/// A file that states no usable white is taken to be in daylight, and a matrix that cannot be used is
/// left to upstream.
#[test]
fn a_raw_without_a_stated_white_is_balanced_for_daylight() {
    let matrix = REAL_CAMERA_MATRIX.map(|(n, d)| f64::from(n) / f64::from(d));
    let brightest = REAL_CAMERA_DAYLIGHT[1];
    for neutral in [None, Some([0.0, 1.0, 0.5]), Some([f64::NAN, 1.0, 0.5])] {
        let ((r, g, b), to_srgb) = balanced_color(&matrix, neutral).expect("a balance");
        for (gain, white) in [r, g, b].into_iter().zip(REAL_CAMERA_DAYLIGHT) {
            assert!(
                (f64::from(gain) - brightest / white).abs() < 0.01,
                "{neutral:?}: {gain}"
            );
        }
        for row in to_srgb.as_chunks::<3>().0 {
            assert!((row.iter().sum::<f32>() - 1.0).abs() < 1e-5, "{to_srgb:?}");
        }
    }

    let neutral = Some(REAL_CAMERA_DAYLIGHT);
    assert_eq!(balanced_color(&[0.0; 9], neutral), None, "no inverse");
    assert_eq!(
        balanced_color(&matrix.map(|v| -v), neutral),
        None,
        "a white below zero"
    );
}

/// The balance does not wash colour out: a red scene stays red in both lights.
#[test]
fn a_red_scene_from_a_real_camera_stays_red() {
    for light in [REAL_CAMERA_DAYLIGHT, REAL_CAMERA_TUNGSTEN] {
        let scene = [light[0] * 30_000.0, light[1] * 9_000.0, light[2] * 9_000.0];
        let image = real_camera_scene(scene.map(|v| v as u16), light);
        let px = image.rgba.as_chunks::<4>().0[0];
        assert!(
            px[0] > px[1].saturating_add(40) && px[0] > px[2].saturating_add(40),
            "a red scene under {light:?} came out as {px:?}"
        );
    }
}

/// A DNG's default crop is part of the frame `process` returns, so the probe reports the
/// cropped size as the stored dimensions rather than the sensor's.
#[test]
fn a_dng_default_crop_is_the_stored_frame() {
    let (width, height) = (16u32, 8u32);
    let dng = dng_cfa(
        width,
        height,
        &split_cfa(width, height, 50_000, 5_000),
        |e| {
            set_entry(e, IfdEntry::longs(TiffTag::DefaultCropOrigin, &[2, 2]));
            set_entry(e, IfdEntry::longs(TiffTag::DefaultCropSize, &[10, 4]));
        },
    );
    let probed = RawshiftDecoder.probe(&dng, "dng").expect("probe");
    assert_eq!(probed.stored_dimensions, (10, 4));
    let decoded = RawshiftDecoder.decode(&dng, "dng").expect("decode");
    assert_eq!((decoded.width(), decoded.height()), (10, 4));
}

/// The ProRAW shape: a LinearRaw DNG whose tile is a JPEG XL codestream decodes to the tile's
/// pixels with no demosaic.
#[test]
fn a_linear_raw_dng_decodes_from_its_jpeg_xl_tile() {
    let frame = quadrants(16, 16);
    let dng = dng_linear_jxl((16, 16), &frame);
    let decoded = RawshiftDecoder.decode(&dng, "dng").expect("decode");
    assert_eq!(decoded.format, StillFormat::Dng);
    assert_eq!((decoded.width(), decoded.height()), (16, 16));
    let (tl, tr, bl, br) = quadrant_means(&decoded.image);
    assert!(
        tl < tr && tr < bl && bl < br,
        "the quadrants keep their order through the tone curve: {:?}",
        (tl, tr, bl, br)
    );
}

/// The RAW budget refuses, before anything is allocated for it, every frame the file claims:
/// the sensor and the active area, at whatever budget the caller sets. None of these fixtures
/// holds the pixels it claims, which is the point. A JPEG XL tile's own codestream header is
/// held to its tile, which fits the sensor, by
/// `a_raw_file_cannot_list_more_work_than_its_sensor_holds`.
#[test]
fn an_oversized_raw_frame_is_refused_before_decoding() {
    let over = MediaError::PixelBudgetExceeded {
        pixels: 400_000_000,
        limit: MAX_DECODE_PIXELS,
    };

    // The sensor: a 20000x20000 claim over a 32-byte strip.
    let sensor = dng_cfa(4, 4, &[0; 16], |e| {
        set_entry(e, IfdEntry::long(TiffTag::ImageWidth, 20_000));
        set_entry(e, IfdEntry::long(TiffTag::ImageLength, 20_000));
    });
    assert_eq!(RawshiftDecoder.probe(&sensor, "dng"), Err(over.clone()));
    assert_eq!(RawshiftDecoder.decode(&sensor, "dng"), Err(over.clone()));

    // The active area: a small sensor whose crop tags claim a frame the demosaic would
    // allocate at 20000x20000.
    let active = sony_arw(
        16,
        8,
        &split_cfa(16, 8, 12_000, 1_200),
        |_| {},
        |e| {
            set_entry(e, IfdEntry::longs(TiffTag::DefaultCropOrigin, &[0, 0]));
            set_entry(
                e,
                IfdEntry::longs(TiffTag::DefaultCropSize, &[20_000, 20_000]),
            );
        },
    );
    assert_eq!(RawshiftDecoder.probe(&active, "arw"), Err(over.clone()));
    assert_eq!(RawshiftDecoder.decode(&active, "arw"), Err(over));

    // The budget is the caller's: the same small file is refused under a limit it exceeds and
    // probes under one it does not.
    let jxl = dng_linear_jxl((16, 16), &gradient(16, 16));
    assert_eq!(
        probe_raw(&jxl, StillFormat::Dng, 200),
        Err(MediaError::PixelBudgetExceeded {
            pixels: 256,
            limit: 200,
        })
    );
    assert!(
        probe_raw(&jxl, StillFormat::Dng, 256).is_ok(),
        "the same file within budget probes"
    );
}

/// gamut-ifd reads a size from `BYTE`, `SHORT`, `LONG`, `IFD`, `LONG8` and `IFD8` alike, and a
/// `LONG8` in classic TIFF too, so a DNG stating its image or tile as `LONG8` is held to the
/// budget before the eager reader allocates for it, and so is one whose raw image sits behind a
/// `LONG8` `SubIFDs` pointer.
#[test]
fn a_long8_raw_frame_is_refused_before_decoding() {
    let over = MediaError::PixelBudgetExceeded {
        pixels: 400_000_000,
        limit: MAX_DECODE_PIXELS,
    };

    let image = dng_cfa(4, 4, &[0; 16], |e| {
        set_entry(e, IfdEntry::long8s(TiffTag::ImageWidth, &[20_000]));
        set_entry(e, IfdEntry::long8s(TiffTag::ImageLength, &[20_000]));
    });
    assert_eq!(
        check_ifd_bounds(&image).map(|w| w.max_image),
        Ok((20_000, 20_000))
    );
    assert_eq!(RawshiftDecoder.probe(&image, "dng"), Err(over.clone()));
    assert_eq!(RawshiftDecoder.decode(&image, "dng"), Err(over.clone()));

    let codestream = jxl_bytes(&gradient(16, 16), None);
    let tile = dng_linear_jxl_with(&codestream, (16, 16), |e, _, _| {
        set_entry(e, IfdEntry::long8s(TiffTag::TileWidth, &[20_000]));
        set_entry(e, IfdEntry::long8s(TiffTag::TileLength, &[20_000]));
    });
    assert_eq!(RawshiftDecoder.probe(&tile, "dng"), Err(over.clone()));

    // The oversized raw image in a SubIFD that IFD0 points at through a one-element `LONG8`
    // list: 8 bytes, so stored out of line in classic TIFF and read at 8 bytes, not 4.
    let samples: Vec<u8> = [0u16; 16].iter().flat_map(|s| s.to_le_bytes()).collect();
    let nested = tiff_file(&samples, |writer, offset, length| {
        let mut raw = vec![
            IfdEntry::long(TiffTag::ImageWidth, 20_000),
            IfdEntry::long(TiffTag::ImageLength, 20_000),
            IfdEntry::short(TiffTag::BitsPerSample, 16),
            IfdEntry::short(TiffTag::Compression, 1),
            IfdEntry::short(TiffTag::PhotometricInterpretation, 32803),
            IfdEntry::short(TiffTag::SamplesPerPixel, 1),
            IfdEntry::long(TiffTag::StripOffsets, offset),
            IfdEntry::long(TiffTag::StripByteCounts, length),
            IfdEntry::shorts(TiffTag::CFARepeatPatternDim, &[2, 2]),
            IfdEntry::bytes(TiffTag::CFAPattern, &[0, 1, 1, 2]),
        ];
        let raw_at = writer.write_ifd(&mut raw, 0);
        let mut ifd0 = vec![
            IfdEntry::bytes(TiffTag::DNGVersion, &[1, 4, 0, 0]),
            IfdEntry::ascii(TiffTag::Make, "Capsule"),
            IfdEntry::ascii(TiffTag::Model, "Synthetic CFA"),
            IfdEntry::long8s(TiffTag::SubIFDs, &[raw_at]),
        ];
        ifd0.extend(dng_profile());
        writer.write_ifd(&mut ifd0, 0)
    });
    assert_eq!(
        check_ifd_bounds(&nested).map(|w| (w.ifds, w.max_image)),
        Ok((2, (20_000, 20_000)))
    );
    assert_eq!(RawshiftDecoder.probe(&nested, "dng"), Err(over));
}

/// A DNG whose IFD0 is a 4x4 CFA raw over 32 stored bytes and whose `SubIFDs` lists `extra`
/// more IFDs, each stating a `size` image over that same strip.
fn dng_with_shared_strip_images(extra: usize, size: (u32, u32)) -> Vec<u8> {
    let samples: Vec<u8> = [0u16; 16].iter().flat_map(|s| s.to_le_bytes()).collect();
    tiff_file(&samples, |writer, offset, length| {
        let subs: Vec<u32> = (0..extra)
            .map(|_| {
                let mut entries = vec![
                    IfdEntry::long(TiffTag::ImageWidth, size.0),
                    IfdEntry::long(TiffTag::ImageLength, size.1),
                    IfdEntry::short(TiffTag::BitsPerSample, 16),
                    IfdEntry::short(TiffTag::Compression, 1),
                    IfdEntry::short(TiffTag::SamplesPerPixel, 1),
                    IfdEntry::long(TiffTag::StripOffsets, offset),
                    IfdEntry::long(TiffTag::StripByteCounts, length),
                ];
                writer.write_ifd(&mut entries, 0) as u32
            })
            .collect();
        let mut ifd0 = vec![
            IfdEntry::long(TiffTag::ImageWidth, 4),
            IfdEntry::long(TiffTag::ImageLength, 4),
            IfdEntry::short(TiffTag::BitsPerSample, 16),
            IfdEntry::short(TiffTag::Compression, 1),
            IfdEntry::short(TiffTag::PhotometricInterpretation, 32803),
            IfdEntry::short(TiffTag::SamplesPerPixel, 1),
            IfdEntry::long(TiffTag::StripOffsets, offset),
            IfdEntry::long(TiffTag::StripByteCounts, length),
            IfdEntry::shorts(TiffTag::CFARepeatPatternDim, &[2, 2]),
            IfdEntry::bytes(TiffTag::CFAPattern, &[0, 1, 1, 2]),
            IfdEntry::bytes(TiffTag::DNGVersion, &[1, 4, 0, 0]),
            IfdEntry::ascii(TiffTag::Make, "Capsule"),
            IfdEntry::ascii(TiffTag::Model, "Synthetic CFA"),
            IfdEntry::long(TiffTag::WhiteLevel, 65535),
            IfdEntry::rationals(TiffTag::AsShotNeutral, &[(1, 1), (1, 1), (1, 1)]),
            IfdEntry::longs(TiffTag::SubIFDs, &subs),
        ];
        ifd0.extend(dng_profile());
        writer.write_ifd(&mut ifd0, 0)
    })
}

/// gamut's eager DNG reader allocates `width * height * SamplesPerPixel` `u16` samples for every
/// IFD that locates image data, the raw one and each sub-image, and keeps them all. So a DNG's
/// `SamplesPerPixel` is held to four, and the pixels of all its images together to the budget,
/// before the reader opens it: each of these few-KB files would otherwise ask it for gigabytes.
#[test]
fn a_dng_is_held_to_the_budget_across_every_image_it_decodes() {
    // One 4000x3000 image claiming 65535 samples a pixel: 1.5 TB of `u16`s over a 32-byte strip.
    let wide = dng_cfa(4, 4, &[0; 16], |e| {
        set_entry(e, IfdEntry::long(TiffTag::ImageWidth, 4000));
        set_entry(e, IfdEntry::long(TiffTag::ImageLength, 3000));
        set_entry(e, IfdEntry::short(TiffTag::SamplesPerPixel, 65535));
    });
    assert_eq!(
        check_ifd_bounds(&wide).map(|w| (w.max_samples_per_pixel, w.decode_pixels)),
        Ok((65535, 12_000_000))
    );
    assert_raw_decode_failure(&wide, "dng", StillFormat::Dng, "65535 samples per pixel");

    // Eleven sub-images stating 4000x3000 each over the raw image's one strip: each fits the
    // budget, together they do not.
    let many = dng_with_shared_strip_images(11, (4000, 3000));
    let over = MediaError::PixelBudgetExceeded {
        pixels: 16 + 11 * 12_000_000,
        limit: MAX_DECODE_PIXELS,
    };
    assert_eq!(
        check_ifd_bounds(&many).map(|w| (w.ifds, w.max_image, w.decode_pixels)),
        Ok((12, (4000, 3000), over_pixels(&over)))
    );
    assert_eq!(RawshiftDecoder.probe(&many, "dng"), Err(over.clone()));
    assert_eq!(RawshiftDecoder.decode(&many, "dng"), Err(over));

    // The sum is the bound, and a file within it opens: the 4x4 raw and two 8x8 sub-images.
    let two = dng_with_shared_strip_images(2, (8, 8));
    assert_eq!(
        probe_raw(&two, StillFormat::Dng, 143),
        Err(MediaError::PixelBudgetExceeded {
            pixels: 144,
            limit: 143,
        })
    );
    assert!(probe_raw(&two, StillFormat::Dng, 144).is_ok());

    // A tiled image is counted at its whole tile grid, which the reader decodes in full: a
    // 16x16 image in 10x10 tiles is a 20x20 grid.
    let codestream = jxl_bytes(&gradient(16, 16), None);
    let tiled = dng_linear_jxl_with(&codestream, (16, 16), |e, _, _| {
        set_entry(e, IfdEntry::long(TiffTag::TileWidth, 10));
        set_entry(e, IfdEntry::long(TiffTag::TileLength, 10));
    });
    assert_eq!(check_ifd_bounds(&tiled).map(|w| w.decode_pixels), Ok(400));
}

/// The pixel count a [`MediaError::PixelBudgetExceeded`] holds.
fn over_pixels(error: &MediaError) -> u64 {
    match error {
        MediaError::PixelBudgetExceeded { pixels, .. } => *pixels,
        other => panic!("not a budget refusal: {other:?}"),
    }
}

/// A lossless-JPEG DNG decodes, and one whose chunk header states more samples than its strip
/// holds is refused before the reader allocates at that header's size (up to 65535 x 65535 x 4
/// samples). A Deflate chunk that is not one is a failure of the file.
#[test]
fn a_dng_chunk_is_bounded_before_the_reader_decompresses_it() {
    let samples = split_cfa(4, 4, 12_000, 1_200);
    let stream = ljpeg_encode(4, 4, 16, &samples);
    let lossless = |stream: &[u8]| {
        dng_cfa_stored(4, 4, stream, &[], |e, _, _| {
            set_entry(e, IfdEntry::short(TiffTag::Compression, 7));
        })
    };

    let fits = lossless(&stream);
    assert_eq!(check_ifd_bounds(&fits).map(|w| w.ljpeg_overrun), Ok(None));
    let decoded = RawshiftDecoder
        .decode(&fits, "dng")
        .expect("a lossless-JPEG DNG decodes");
    assert_eq!((decoded.width(), decoded.height()), (4, 4));

    // The SOF3 header's height and width (bytes 7..11, after the SOI and the segment's marker,
    // length and precision) restated as 65535 x 65535 over the same 4x4 strip.
    let mut bomb = stream.clone();
    bomb[7..11].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
    let bomb = lossless(&bomb);
    assert_eq!(
        check_ifd_bounds(&bomb).map(|w| w.ljpeg_overrun.map(|o| (o.chunk, o.samples, o.capacity))),
        Ok(Some((0, 65_535 * 65_535, 16)))
    );
    assert_raw_decode_failure(&bomb, "dng", StillFormat::Dng, "lossless-JPEG chunk 0");

    // The zlib stream of sixteen samples in one stored block, and the same bytes with no header.
    let samples: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let mut zlib = vec![0x78, 0x01, 0x01, 32, 0, !32, 0xFF];
    zlib.extend(&samples);
    zlib.extend(adler32(&samples).to_be_bytes());
    let deflated = |payload: &[u8]| {
        dng_cfa_stored(4, 4, payload, &[], |e, _, _| {
            set_entry(e, IfdEntry::short(TiffTag::Compression, 8));
        })
    };
    let decoded = RawshiftDecoder
        .decode(&deflated(&zlib), "dng")
        .expect("a Deflate DNG decodes");
    assert_eq!((decoded.width(), decoded.height()), (4, 4));
    let broken = RawshiftDecoder.decode(&deflated(&samples), "dng");
    assert!(
        matches!(broken, Err(MediaError::Decode { .. })),
        "{broken:?}"
    );
}

/// A Deflate chunk inflates to no more than its strip holds, however much it packs, so a small file
/// cannot make the reader allocate a large one.
#[test]
fn a_deflate_bomb_stops_at_the_size_of_its_strip() {
    use std::io::Write as _;
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    zlib.write_all(&vec![0; 64 << 20]).expect("in memory");
    let zlib = zlib.finish().expect("in memory");
    assert!(zlib.len() < 1 << 17, "{} bytes", zlib.len());
    let bomb = dng_cfa_stored(4, 4, &zlib, &[], |e, _, _| {
        set_entry(e, IfdEntry::short(TiffTag::Compression, 8));
    });
    let result = RawshiftDecoder.decode(&bomb, "dng");
    assert!(
        matches!(result, Err(MediaError::Decode { .. })),
        "{result:?}"
    );
}

/// The lossless-JPEG header scan is held to a budget of the file's length, so a strip list that
/// names one region many times cannot make the walk read the file once per listing (review D1:
/// seconds for a few hundred KB, hours at 10 MB). A chunk listed once fits the budget; the same
/// chunk listed twice reads more than the file holds and is refused before the reader opens it.
#[test]
fn a_dng_whose_strips_overlap_exhausts_the_header_scan_budget() {
    let samples = split_cfa(4, 4, 12_000, 1_200);
    let stream = ljpeg_encode(4, 4, 16, &samples);
    // An APP1 segment of 4000 bytes ahead of the frame header, which the scan reads past.
    let pad = 4_000u16;
    let mut padded = stream[..2].to_vec();
    padded.extend([0xFF, 0xE1]);
    padded.extend((pad + 2).to_be_bytes());
    padded.extend(std::iter::repeat_n(0, usize::from(pad)));
    padded.extend(&stream[2..]);
    let listed = |times: usize| {
        dng_cfa_stored(4, 4, &padded, &[], |e, offset, length| {
            set_entry(e, IfdEntry::short(TiffTag::Compression, 7));
            set_entry(
                e,
                IfdEntry::longs(TiffTag::StripOffsets, &vec![offset; times]),
            );
            set_entry(
                e,
                IfdEntry::longs(TiffTag::StripByteCounts, &vec![length; times]),
            );
        })
    };

    let once = listed(1);
    assert!(
        once.len() < 2 * padded.len(),
        "the fixture is mostly its one strip"
    );
    assert_eq!(check_ifd_bounds(&once).map(|w| w.ljpeg_overrun), Ok(None));

    let twice = listed(2);
    let budget = twice.len() as u64;
    match check_ifd_bounds(&twice) {
        Err(IfdRefusal::ScanBudget(scan)) => {
            assert_eq!((scan.chunk, scan.budget), (1, budget));
        }
        other => panic!("expected the scan budget to refuse, got {other:?}"),
    }
    assert_raw_decode_failure(&twice, "dng", StillFormat::Dng, "header scan's budget");
}

/// Assert `bytes` probes and decodes as a `format` decode failure whose detail holds `needle`.
fn assert_raw_decode_failure(bytes: &[u8], ext: &str, format: StillFormat, needle: &str) {
    for (stage, result) in [
        ("probe", RawshiftDecoder.probe(bytes, ext).map(|_| ())),
        ("decode", RawshiftDecoder.decode(bytes, ext).map(|_| ())),
    ] {
        match result {
            Err(MediaError::Decode {
                format: got,
                detail,
            }) => {
                assert_eq!(got, format, "{stage}");
                assert!(detail.contains(needle), "{stage}: {detail}");
            }
            other => panic!("{stage} must be a decode failure holding {needle:?}, got {other:?}"),
        }
    }
}

/// The number of decodes is bounded, not only the size of each: a few-KB file listing many
/// tiles at one codestream would otherwise make the reader run that many full decodes. A tile
/// or strip must fit the sensor, the file may list no more of them than the sensor's grid
/// holds, and a JPEG XL codestream must be the size of the tile it fills. For a DNG the reader
/// itself refuses each of these as it opens the file (gamut's DNG reader is eager); for an ARW,
/// Capsule's layout check does, before the reader decodes anything.
#[test]
fn a_raw_file_cannot_list_more_work_than_its_sensor_holds() {
    let frame = gradient(16, 16);
    let codestream = jxl_bytes(&frame, None);

    // Two tile entries at the one codestream, on a sensor that holds one 16x16 tile.
    let repeated = dng_linear_jxl_with(&codestream, (16, 16), |e, offset, length| {
        set_entry(e, IfdEntry::longs(TiffTag::TileOffsets, &[offset, offset]));
        set_entry(
            e,
            IfdEntry::longs(TiffTag::TileByteCounts, &[length, length]),
        );
    });
    assert_raw_decode_failure(
        &repeated,
        "dng",
        StillFormat::Dng,
        "tile count must cover the image grid",
    );

    // The same two entries are sound once the sensor's grid holds two tiles.
    let two_across = dng_linear_jxl_with(&codestream, (16, 16), |e, offset, length| {
        set_entry(e, IfdEntry::long(TiffTag::ImageWidth, 32));
        set_entry(e, IfdEntry::longs(TiffTag::TileOffsets, &[offset, offset]));
        set_entry(
            e,
            IfdEntry::longs(TiffTag::TileByteCounts, &[length, length]),
        );
    });
    let probed = RawshiftDecoder
        .probe(&two_across, "dng")
        .expect("a full grid probes");
    assert_eq!(probed.stored_dimensions, (32, 16));

    // A tile larger than the sensor it tiles.
    let big_tile = dng_linear_jxl_with(&codestream, (16, 16), |e, _, _| {
        set_entry(e, IfdEntry::long(TiffTag::TileWidth, 64));
        set_entry(e, IfdEntry::long(TiffTag::TileLength, 64));
    });
    assert_raw_decode_failure(
        &big_tile,
        "dng",
        StillFormat::Dng,
        "JPEG XL chunk geometry disagrees with the tile/strip layout",
    );

    // A JPEG XL codestream larger than the tile it fills: its header, not the tile size, is
    // what the tile decoder allocates from.
    let oversized = dng_linear_jxl((16, 16), &gradient(40, 40));
    assert_raw_decode_failure(
        &oversized,
        "dng",
        StillFormat::Dng,
        "JPEG XL chunk geometry disagrees with the tile/strip layout",
    );

    // A tile over the budget is refused before the reader allocates for it, whatever the
    // sensor: the reader decodes each tile at its stated size.
    let huge_tile = dng_linear_jxl_with(&codestream, (16, 16), |e, _, _| {
        set_entry(e, IfdEntry::long(TiffTag::TileWidth, 20_000));
        set_entry(e, IfdEntry::long(TiffTag::TileLength, 20_000));
    });
    assert_eq!(
        RawshiftDecoder.probe(&huge_tile, "dng").map(|_| ()),
        Err(MediaError::PixelBudgetExceeded {
            pixels: 400_000_000,
            limit: MAX_DECODE_PIXELS,
        })
    );

    // Strips are held to the same grid: a sensor of 8 rows in strips of 8 holds one strip.
    let samples = split_cfa(16, 8, 50_000, 5_000);
    let strips = dng_cfa_with(16, 8, &samples, |e, offset, length| {
        set_entry(e, IfdEntry::longs(TiffTag::StripOffsets, &[offset, offset]));
        set_entry(
            e,
            IfdEntry::longs(TiffTag::StripByteCounts, &[length, length]),
        );
    });
    assert_raw_decode_failure(
        &strips,
        "dng",
        StillFormat::Dng,
        "more strips than image rows",
    );

    // And so are ARW tiles: a 32x32 tile on a 16x8 sensor.
    let arw = sony_arw(
        16,
        8,
        &split_cfa(16, 8, 12_000, 1_200),
        |_| {},
        |e| {
            let (offset, length) = (8, 64);
            set_entry(e, IfdEntry::long(TiffTag::TileWidth, 32));
            set_entry(e, IfdEntry::long(TiffTag::TileLength, 32));
            set_entry(e, IfdEntry::longs(TiffTag::TileOffsets, &[offset]));
            set_entry(e, IfdEntry::longs(TiffTag::TileByteCounts, &[length]));
        },
    );
    assert_raw_decode_failure(&arw, "arw", StillFormat::Arw, "exceeds the 16x8 sensor");
}

/// The layout refusals that stand before any range is read: a zero-sized sensor, a file that
/// locates no pixel data, and a JPEG XL tile whose codestream header does not parse.
#[test]
fn a_raw_layout_with_nothing_to_decode_is_refused() {
    let samples = split_cfa(16, 8, 50_000, 5_000);
    let zero = dng_cfa(16, 8, &samples, |e| {
        set_entry(e, IfdEntry::long(TiffTag::ImageWidth, 0));
    });
    assert_eq!(
        RawshiftDecoder.probe(&zero, "dng").map(|_| ()),
        Err(MediaError::ZeroDimension {
            width: 0,
            height: 8,
        })
    );

    let no_data = dng_cfa(16, 8, &samples, |e| {
        e.retain(|entry| entry.tag != TiffTag::StripByteCounts as u16);
    });
    assert_raw_decode_failure(
        &no_data,
        "dng",
        StillFormat::Dng,
        "missing StripOffsets/StripByteCounts",
    );

    let garbage = dng_linear_jxl_with(&[0x5A; 64], (16, 16), |_, _, _| {});
    assert_raw_decode_failure(&garbage, "dng", StillFormat::Dng, "RAW open: DNG: decode");
}

/// A DNG's `ActiveArea` (`top, left, bottom, right`) is the frame the demosaic renders, so the
/// probe reports it as the stored dimensions; one reaching outside the sensor is cut to the part on
/// it, not an indexing panic.
#[test]
fn a_dng_active_area_is_the_stored_frame_and_stays_on_the_sensor() {
    let (width, height) = (16u32, 8u32);
    let samples = split_cfa(width, height, 50_000, 5_000);
    let inside = dng_cfa(width, height, &samples, |e| {
        set_entry(e, IfdEntry::longs(TiffTag::ActiveArea, &[0, 2, 8, 14]));
    });
    let probed = RawshiftDecoder.probe(&inside, "dng").expect("probe");
    assert_eq!(probed.stored_dimensions, (12, 8));
    let decoded = RawshiftDecoder.decode(&inside, "dng").expect("decode");
    assert_eq!((decoded.width(), decoded.height()), (12, 8));

    // One past the sensor is cut to the part that lies on it.
    let outside = dng_cfa(width, height, &samples, |e| {
        set_entry(e, IfdEntry::longs(TiffTag::ActiveArea, &[0, 8, 8, 24]));
    });
    let probed = RawshiftDecoder.probe(&outside, "dng").expect("probe");
    assert_eq!(probed.stored_dimensions, (8, 8));
    let decoded = RawshiftDecoder.decode(&outside, "dng").expect("decode");
    assert_eq!((decoded.width(), decoded.height()), (8, 8));
}

/// A `RawError` other than `Unsupported` is a broken file, not a known gap: an ARW whose
/// lossless-JPEG strip has lost its start-of-image marker probes (the layout is sound) and then
/// fails in `process` as [`MediaError::Decode`].
#[test]
fn a_raw_reader_failure_is_a_decode_failure() {
    let mut arw = sony_arw(16, 8, &split_cfa(16, 8, 12_000, 1_200), |_| {}, |_| {});
    assert_eq!(
        &arw[8..10],
        &[0xFF, 0xD8],
        "the strip starts after the header"
    );
    arw[8..10].copy_from_slice(&[0, 0]);
    assert!(
        RawshiftDecoder.probe(&arw, "arw").is_ok(),
        "the layout is sound"
    );
    match RawshiftDecoder.decode(&arw, "arw") {
        Err(MediaError::Decode { format, detail }) => {
            assert_eq!(format, StillFormat::Arw);
            assert!(detail.starts_with("RAW process: "), "{detail}");
        }
        other => panic!("a corrupt strip must be a decode failure, got {other:?}"),
    }
}

/// A layout the reader would trust and fault on is a decode failure, not a deferral: a strip
/// running past the end of the file, and an active area outside the sensor.
#[test]
fn a_raw_layout_outside_its_file_is_a_decode_failure() {
    let samples = split_cfa(16, 8, 50_000, 5_000);
    let past_the_end = dng_cfa(16, 8, &samples, |e| {
        set_entry(e, IfdEntry::long(TiffTag::StripByteCounts, 1_000_000));
    });
    match RawshiftDecoder.probe(&past_the_end, "dng") {
        Err(MediaError::Decode { format, detail }) => {
            assert_eq!(format, StillFormat::Dng);
            assert!(detail.contains("image data out of bounds"), "{detail}");
        }
        other => panic!("a strip past the end must be a decode failure, got {other:?}"),
    }

    let outside = sony_arw(
        16,
        8,
        &split_cfa(16, 8, 12_000, 1_200),
        |_| {},
        |e| {
            set_entry(e, IfdEntry::longs(TiffTag::DefaultCropOrigin, &[8, 0]));
            set_entry(e, IfdEntry::longs(TiffTag::DefaultCropSize, &[16, 8]));
        },
    );
    match RawshiftDecoder.decode(&outside, "arw") {
        Err(MediaError::Decode { format, detail }) => {
            assert_eq!(format, StillFormat::Arw);
            assert!(detail.contains("outside"), "{detail}");
        }
        other => {
            panic!("an active area outside the sensor must be a decode failure, got {other:?}")
        }
    }
}

/// A variant upstream has no decoder for defers — `DeferredNoCodec`, backfillable — rather than
/// failing: an ARW in a compression no Sony uses, and a TIFF under a RAW family's name that the
/// RAW reader cannot place as any.
#[test]
fn an_unsupported_raw_variant_defers() {
    let defers = |format| {
        Err(MediaError::UnsupportedFormat {
            format,
            op: FormatOp::Decode,
        })
    };
    let unknown = sony_arw(
        16,
        8,
        &split_cfa(16, 8, 12_000, 1_200),
        |_| {},
        |e| set_entry(e, IfdEntry::short(TiffTag::Compression, 34713)),
    );
    assert!(
        RawshiftDecoder.probe(&unknown, "arw").is_ok(),
        "the layout is sound"
    );
    assert_eq!(
        RawshiftDecoder.decode(&unknown, "arw").map(|_| ()),
        defers(StillFormat::Arw)
    );

    let bare_tiff = b"II\x2A\x00\x08\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
    for (ext, format) in [
        ("arw", StillFormat::Arw),
        ("cr2", StillFormat::Cr2),
        ("dng", StillFormat::Dng),
        ("nef", StillFormat::Nef),
        ("nrw", StillFormat::Nef),
    ] {
        assert_eq!(
            RawshiftDecoder.probe(bare_tiff, ext).map(|_| ()),
            defers(format)
        );
        assert_eq!(
            RawshiftDecoder.decode(bare_tiff, ext).map(|_| ()),
            defers(format)
        );
    }
}

/// A CR3 or CRW that states which part of its sensor is the picture is that size.
#[test]
fn a_canon_raw_is_the_size_of_its_image_area() {
    let cr3 = Cr3 {
        area: Some([8, 4, 47, 35]),
        ..Cr3::new(64, 48)
    };
    let crw = Crw {
        borders: [4, 2, 51, 13],
        ..Crw::new()
    };
    for (bytes, ext, size) in [(cr3.file(), "cr3", (40, 32)), (crw.file(), "crw", (48, 12))] {
        let probed = RawshiftDecoder.probe(&bytes, ext).expect("probe");
        assert_eq!(probed.stored_dimensions, size, ".{ext}");
        let decoded = RawshiftDecoder.decode(&bytes, ext).expect("decode");
        assert_eq!((decoded.width(), decoded.height()), size, ".{ext}");
    }
}

/// The sensor size a CR3's codec box or a CRW's SensorInfo states is what the decoder allocates, so it
/// is held to the budget by the probe. So is the place of the sensor data to the file.
#[test]
fn a_canon_raw_is_held_to_the_budget_and_its_file() {
    let cr3 = |size| Cr3 {
        size,
        ..Cr3::new(64, 48)
    };
    let crw = |size| Crw { size, ..Crw::new() };
    for (bytes, ext, pixels) in [
        (cr3((20_000, 20_000)).file(), "cr3", 400_000_000),
        // The product does not fit in 32 bits.
        (cr3((1 << 31, 1 << 31)).file(), "cr3", 1 << 62),
        (crw((65_534, 65_534)).file(), "crw", 65_534 * 65_534),
        // A RAF is no TIFF either.
        (
            fujifilm_raf(65_534, 65_534, &[0; 64], &[], false),
            "raf",
            65_534 * 65_534,
        ),
    ] {
        let refused = MediaError::PixelBudgetExceeded {
            pixels,
            limit: MAX_DECODE_PIXELS,
        };
        assert_eq!(RawshiftDecoder.probe(&bytes, ext), Err(refused.clone()));
        assert_eq!(RawshiftDecoder.decode(&bytes, ext), Err(refused));
    }

    for excess in [1, u32::MAX - 100_000] {
        let past = Cr3 {
            excess,
            ..Cr3::new(64, 48)
        };
        assert_raw_decode_failure(&past.file(), "cr3", StillFormat::Cr3, "runs past the");
    }
    let no_size = cr3((0, 48)).file();
    assert_raw_decode_failure(&no_size, "cr3", StillFormat::Cr3, "no sensor size");
    let no_codec = Cr3 {
        configured: false,
        ..Cr3::new(64, 48)
    };
    assert_raw_decode_failure(&no_codec.file(), "cr3", StillFormat::Cr3, "no sensor size");
    assert_raw_decode_failure(
        &crw((0, 16)).file(),
        "crw",
        StillFormat::Crw,
        "no valid sensor size",
    );
}

/// Neither container is a TIFF, so nothing walks it first. A file cut short or damaged anywhere is
/// refused with a typed error or decodes, and never panics.
#[test]
fn a_damaged_canon_raw_never_panics() {
    for (whole, ext) in [(Cr3::turned(6).file(), "cr3"), (Crw::new().file(), "crw")] {
        for length in (0..whole.len()).step_by(7) {
            let cut = RawshiftDecoder.decode(&whole[..length], ext);
            assert!(cut.is_err(), ".{ext} of {length} bytes: {cut:?}");
        }
        for at in 0..whole.len() {
            let mut damaged = whole.clone();
            damaged[at] ^= 0xFF;
            if RawshiftDecoder.probe(&damaged, ext).is_ok() {
                let _ = RawshiftDecoder.decode(&damaged, ext);
            }
        }
    }
}

/// What upstream has no decoder for defers: a RAW burst, a sensor with filters in complementary
/// colours, and a raw dump of CHDK, which is samples from the first byte on.
#[test]
fn a_canon_raw_without_a_decoder_defers() {
    let burst = Cr3 {
        encoding: 3,
        ..Cr3::new(64, 48)
    };
    let complementary = Crw {
        filters: Some(1028),
        ..Crw::new()
    };
    let dump = [0x01, 0x08, 0x84, 0xF0, 0x07, 0x20].repeat(100);
    for (bytes, ext, format) in [
        (burst.file(), "cr3", StillFormat::Cr3),
        (complementary.file(), "crw", StillFormat::Crw),
        (dump, "crw", StillFormat::Crw),
    ] {
        assert_eq!(StillFormat::detect(&bytes, ext), Some(format));
        assert_eq!(
            RawshiftDecoder.decode(&bytes, ext),
            Err(MediaError::UnsupportedFormat {
                format,
                op: FormatOp::Decode,
            })
        );
    }
}

/// A CR3 states its orientation as EXIF does, and a CRW as degrees clockwise. What means nothing, or
/// cannot be read, turns nothing and refuses nothing.
#[test]
fn a_canon_orientation_is_read_from_its_own_container() {
    let probe = |bytes: Vec<u8>, ext| RawshiftDecoder.probe(&bytes, ext).expect(ext).orientation;
    for orientation in 1..=8 {
        assert_eq!(
            probe(Cr3::turned(orientation).file(), "cr3"),
            Some(orientation)
        );
    }
    assert_eq!(probe(Cr3::turned(9).file(), "cr3"), None);
    // An IFD0 whose first entry claims more than its box holds.
    let mut unsound = Cr3::turned(6);
    let entry = u32::from_le_bytes(*unsound.ifd0[4..].first_chunk().expect("a header")) as usize;
    unsound.ifd0[entry + 2 + 4..][..4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(probe(unsound.file(), "cr3"), None);

    let crw = |rotation| Crw {
        rotation,
        ..Crw::new()
    };
    for (degrees, orientation) in [
        (0, Some(1)),
        (90, Some(6)),
        (180, Some(3)),
        (270, Some(8)),
        (-90, Some(8)),
        (450, Some(6)),
        (45, None),
        (i32::MIN, None),
    ] {
        assert_eq!(probe(crw(degrees).file(), "crw"), orientation, "{degrees}");
    }
    // Every number of the file is in the byte order its first two bytes name.
    for order in [b"II", b"MM"] {
        assert_eq!(crw_orientation(&nested_crw(order, 0)), Some(6), "{order:?}");
    }
}

/// A CRW that states a rotation of 90 degrees, `depth` blocks below its root, and nothing else. All
/// its blocks start where the root does, so its size grows with the depth and not with its square.
fn nested_crw(order: &[u8; 2], depth: usize) -> Vec<u8> {
    const HEADER: u32 = 26;
    let little = order == b"II";
    let short = |value: u16| {
        if little {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        }
    };
    let long = |value: u32| {
        if little {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        }
    };
    let mut file = order.to_vec();
    file.extend(long(HEADER));
    file.extend(b"HEAPCCDR");
    file.resize(HEADER as usize, 0);
    for value in [64, 16, 1.0_f32.to_bits(), 90] {
        file.extend(long(value));
    }
    for tag in std::iter::once(0x1810).chain(std::iter::repeat_n(0x300A, depth)) {
        // A directory of one entry, which is all of the block before it, and where that ends.
        let size = file.len() as u32 - HEADER;
        file.extend(short(1));
        file.extend(short(tag));
        file.extend(long(size));
        file.extend(long(0));
        file.extend(long(size));
    }
    file
}

/// Blocks are followed eight deep. Without that bound the last file here would overflow the stack,
/// which ends the process and not only the decode.
#[test]
fn a_crw_is_not_followed_past_its_deepest_block() {
    assert_eq!(crw_orientation(&nested_crw(b"II", 8)), Some(6));
    assert_eq!(crw_orientation(&nested_crw(b"II", 9)), None);
    let deep = nested_crw(b"II", 200_000);
    assert_eq!(crw_orientation(&deep), None);
    assert!(matches!(
        RawshiftDecoder.probe(&deep, "crw"),
        Err(MediaError::Decode { .. })
    ));
}

/// Every entry of the root block names nearly all of it as a nested block, so each level holds the
/// same thousand entries again. Without a bound on the entries visited, this would not end.
#[test]
fn a_crw_whose_blocks_contain_themselves_is_walked_once() {
    const ENTRIES: u16 = 1000;
    let directory = 2 + u32::from(ENTRIES) * 10;
    let mut bytes = b"II\x1A\0\0\0HEAPCCDR".to_vec();
    bytes.resize(26, 0);
    bytes.extend(ENTRIES.to_le_bytes());
    for index in 0..u32::from(ENTRIES) {
        bytes.extend(0x300A_u16.to_le_bytes());
        // Any four of the zeros at the end put the directory of the block at its start.
        bytes.extend((directory + 4 * (1 + index % 8)).to_le_bytes());
        bytes.extend(0_u32.to_le_bytes());
    }
    bytes.extend([0; 4 * 9]);
    assert_eq!(crw_orientation(&bytes), None);
    assert!(matches!(
        RawshiftDecoder.probe(&bytes, "crw"),
        Err(MediaError::Decode { .. })
    ));
}

/// A decodable ARW, for a test to rename.
fn decodable_arw() -> Vec<u8> {
    let arw = sony_arw(16, 8, &split_cfa(16, 8, 12_000, 1_200), |_| {}, |_| {});
    assert!(
        RawshiftDecoder.decode(&arw, "arw").is_ok(),
        "the control decodes"
    );
    arw
}

/// **Issue #1324's acceptance case.** The production decoder opens ARW and DNG again, behind the
/// pre-open bounds: probe, decode, the unwind guard and the embedded-preview read all take a
/// sound ARW and DNG (and a DNG named `.arw`, which the reader opens as the DNG it is), and all
/// refuse as [`MediaError::Decode`] a DNG whose raw image the reader's eager decode at open
/// fails on and a few-KB DNG stating 1.5 TB of samples.
#[test]
fn arw_and_dng_decode_on_the_import_path_behind_the_bounds() {
    let samples = split_cfa(16, 8, 50_000, 5_000);
    let jpeg = preview_jpeg();
    let dng = dng_cfa_previewed(16, 8, &samples, &jpeg, |_, _, _| {});
    let arw = sony_arw_previewed(16, 8, &samples, &jpeg, |_| {}, |_| {});
    let garbage = dng_linear_jxl_with(&[0x5A; 64], (16, 16), |_, _, _| {});
    let wide = dng_cfa(4, 4, &[0; 16], |e| {
        set_entry(e, IfdEntry::long(TiffTag::ImageWidth, 4000));
        set_entry(e, IfdEntry::long(TiffTag::ImageLength, 3000));
        set_entry(e, IfdEntry::short(TiffTag::SamplesPerPixel, 65535));
    });
    for (bytes, ext) in [(&arw, "arw"), (&dng, "dng"), (&dng, "arw")] {
        let probed = RawshiftDecoder.probe(bytes, ext).expect("probe");
        assert_eq!(probed.stored_dimensions, (16, 8), ".{ext}");
        let decoded = decode_guarded(&RawshiftDecoder, bytes, ext).expect("decode");
        assert_eq!((decoded.width(), decoded.height()), (16, 8), ".{ext}");
        let preview = extract_embedded_preview(bytes, ext)
            .expect("preview read")
            .expect("a preview");
        assert_eq!(preview.jpeg, jpeg, ".{ext}");
    }
    for (bytes, ext) in [(&garbage, "dng"), (&wide, "dng"), (&wide, "arw")] {
        for (stage, result) in [
            ("probe", RawshiftDecoder.probe(bytes, ext).map(|_| ())),
            (
                "decode",
                decode_guarded(&RawshiftDecoder, bytes, ext).map(|_| ()),
            ),
        ] {
            assert!(
                matches!(result, Err(MediaError::Decode { .. })),
                "{stage} refuses the crafted .{ext}: {result:?}"
            );
        }
    }
    assert!(
        matches!(
            extract_embedded_preview(&wide, "dng"),
            Err(MediaError::Decode { .. })
        ),
        "the preview read opens the file, so it is held to the same bounds"
    );
}

// ── Embedded RAW previews ────────────────────────────────────────────────────

/// The JPEG the embedded-preview fixtures carry: a 40x24 quadrant frame.
fn preview_jpeg() -> Vec<u8> {
    jpeg_bytes(&quadrants(40, 24), None)
}

/// A RAW hands back the JPEG it carries, byte for byte, with its dimensions, and without the sensor
/// data being developed.
#[test]
fn a_raw_embedded_preview_is_extracted_with_its_dimensions() {
    let jpeg = preview_jpeg();
    let samples = split_cfa(16, 8, 12_000, 1_200);
    let cases = [
        (
            sony_arw_previewed(16, 8, &samples, &jpeg, |_| {}, |_| {}),
            "arw",
        ),
        (
            dng_cfa_previewed(16, 8, &samples, &jpeg, |_, _, _| {}),
            "dng",
        ),
        (fujifilm_raf(16, 8, &samples, &jpeg, false), "raf"),
    ];
    for (bytes, ext) in cases {
        let preview = extract_embedded_preview(&bytes, ext)
            .expect("extracts")
            .expect("the fixture carries a preview");
        assert_eq!(preview.jpeg, jpeg, "{ext}: the JPEG exactly as carried");
        assert_eq!((preview.width, preview.height), (40, 24), "{ext}");
        assert_eq!(preview.orientation, 1, "{ext}");
        let decoded = decode_embedded_preview(&preview).expect("decodes");
        assert_eq!((decoded.width(), decoded.height()), (40, 24), "{ext}");
        assert_eq!(decoded.format, StillFormat::Jpeg);
        assert_eq!(decoded.orientation_applied, 1);
    }
}

/// A camera writes the orientation into the RAW's IFD0 and leaves the preview untagged, so the
/// RAW's orientation is the preview's: its upright dimensions transpose, and decoding applies it.
#[test]
fn an_untagged_embedded_preview_takes_the_raw_orientation() {
    let jpeg = preview_jpeg();
    let samples = split_cfa(16, 8, 12_000, 1_200);
    let arw = sony_arw_previewed(
        16,
        8,
        &samples,
        &jpeg,
        |ifd0| set_entry(ifd0, IfdEntry::short(TiffTag::Orientation, 6)),
        |_| {},
    );
    let preview = extract_embedded_preview(&arw, "arw")
        .expect("extracts")
        .expect("carried");
    assert_eq!(preview.orientation, 6);
    assert_eq!((preview.width, preview.height), (24, 40));
    let decoded = decode_embedded_preview(&preview).expect("decodes");
    assert_eq!((decoded.width(), decoded.height()), (24, 40));
    assert_eq!(decoded.orientation_applied, 6);
}

/// A JPEG that carries its own orientation keeps it: the RAW's does not override it, and it is
/// applied once.
#[test]
fn a_tagged_embedded_preview_keeps_its_own_orientation() {
    let jpeg = jpeg_bytes(&quadrants(40, 24), Some(&oriented(8)));
    let samples = split_cfa(16, 8, 12_000, 1_200);
    let arw = sony_arw_previewed(
        16,
        8,
        &samples,
        &jpeg,
        |ifd0| set_entry(ifd0, IfdEntry::short(TiffTag::Orientation, 3)),
        |_| {},
    );
    let preview = extract_embedded_preview(&arw, "arw")
        .expect("extracts")
        .expect("carried");
    assert_eq!(preview.orientation, 8);
    assert_eq!((preview.width, preview.height), (24, 40));
    let decoded = decode_embedded_preview(&preview).expect("decodes");
    assert_eq!((decoded.width(), decoded.height()), (24, 40));
}

/// No preview is an answer, not an error: a RAW that carries none, and a still that is not a
/// RAW at all.
#[test]
fn a_still_without_an_embedded_preview_has_none() {
    assert_eq!(extract_embedded_preview(&decodable_arw(), "arw"), Ok(None));
    let cr3 = Cr3::new(64, 48).file();
    assert_eq!(extract_embedded_preview(&cr3, "cr3"), Ok(None));
    assert_eq!(
        extract_embedded_preview(&Crw::new().file(), "crw"),
        Ok(None)
    );
    let jpeg = preview_jpeg();
    assert_eq!(extract_embedded_preview(&jpeg, "jpg"), Ok(None));
    assert_eq!(
        extract_embedded_preview(b"not an image", "txt"),
        Err(MediaError::NotAStillImage)
    );
}

/// `RawFile::thumbnail` allocates the length IFD0 states before it reads a byte, so a few-byte
/// file stating a 4 GiB preview is refused before the reader runs — and the RAW itself still
/// passes the walk, because a broken preview must not refuse the decode.
#[test]
fn an_embedded_preview_longer_than_its_file_is_refused_before_the_reader_allocates() {
    let bytes = hand_tiff(&[&[
        (TiffTag::Make.as_u16(), 2, 4, u32::from_le_bytes(*b"SON\0")),
        (TiffTag::JPEGInterchangeFormat.as_u16(), T_LONG, 1, 8),
        (
            TiffTag::JPEGInterchangeFormatLength.as_u16(),
            T_LONG,
            1,
            u32::MAX,
        ),
    ]]);
    let walk = check_ifd_bounds(&bytes).expect("nothing the IFD reader allocates is oversized");
    assert_eq!(walk.max_jpeg_length, u64::from(u32::MAX));
    for ext in ["arw", "dng"] {
        match extract_embedded_preview(&bytes, ext) {
            Err(MediaError::Decode { detail, .. }) => assert!(
                detail.contains("embedded preview claims 4294967295 bytes"),
                "{ext}: {detail}"
            ),
            other => panic!("{ext}: expected a decode failure, got {other:?}"),
        }
    }
}

/// The preview's frame is held to the decode budget like any other still's.
#[test]
fn an_oversized_embedded_preview_is_refused() {
    let jpeg = preview_jpeg();
    let arw = sony_arw_previewed(
        16,
        8,
        &split_cfa(16, 8, 12_000, 1_200),
        &jpeg,
        |_| {},
        |_| {},
    );
    assert_eq!(
        embedded_preview_within(&arw, StillFormat::Arw, 40 * 24 - 1),
        Err(MediaError::PixelBudgetExceeded {
            pixels: 40 * 24,
            limit: 40 * 24 - 1,
        })
    );
    assert!(
        embedded_preview_within(&arw, StillFormat::Arw, 40 * 24)
            .expect("at the budget")
            .is_some()
    );
}

/// Whatever IFD0 points at must be a JPEG; anything else does not fill a rung.
#[test]
fn an_embedded_preview_that_is_not_a_jpeg_is_a_decode_failure() {
    let png = png_bytes(&quadrants(8, 8));
    let arw = sony_arw_previewed(
        16,
        8,
        &split_cfa(16, 8, 12_000, 1_200),
        &png,
        |_| {},
        |_| {},
    );
    match extract_embedded_preview(&arw, "arw") {
        Err(MediaError::Decode { detail, .. }) => {
            assert!(detail.contains("not a JPEG"), "{detail}");
        }
        other => panic!("expected a decode failure, got {other:?}"),
    }
}

// ── RAW IFD value counts (issue #644) ────────────────────────────────────────

/// TIFF data types, as the entry tables below spell them.
const T_SHORT: u16 = 3;
const T_LONG: u16 = 4;
const T_RATIONAL: u16 = 5;
const T_UNDEFINED: u16 = 7;
const T_DOUBLE: u16 = 12;
/// MakerNote, read by the reader as one `UNDEFINED` value of `count` bytes.
const TAG_MAKER_NOTE: u16 = 0x927C;

/// One classic-TIFF entry: `(tag, type, count, value-or-offset)`.
type HandEntry = (u16, u16, u32, u32);

/// The offset [`hand_tiff`] places IFD `index` at, given every IFD's entry count: straight after
/// the 8-byte header, each IFD `2 + 12n + 4` bytes long.
fn hand_ifd_offset(entry_counts: &[usize], index: usize) -> u32 {
    8 + entry_counts[..index]
        .iter()
        .map(|&n| 6 + 12 * n as u32)
        .sum::<u32>()
}

/// A hand-assembled little-endian classic TIFF: IFD0 is `ifds[0]`, the rest follow it unchained
/// (their next-IFD pointers are 0), reachable only through the pointers the entries hold. Held to
/// a few hundred bytes, which is the point: a file that small must not be able to make the RAW
/// reader allocate gigabytes.
fn hand_tiff(ifds: &[&[HandEntry]]) -> Vec<u8> {
    let mut out = b"II\x2A\x00\x08\x00\x00\x00".to_vec();
    for entries in ifds {
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for &(tag, typ, count, value) in *entries {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&typ.to_le_bytes());
            out.extend_from_slice(&count.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&0u32.to_le_bytes());
    }
    assert!(out.len() < 512, "a few hundred bytes, got {}", out.len());
    out
}

/// Assert `bytes` is refused, under both RAW extensions and at both probe and decode, as a decode
/// failure naming the IFD bounds and the oversized `tag`.
fn assert_ifd_count_refused(bytes: &[u8], tag: u16) {
    let needle = format!("RAW IFD bounds: TIFF tag {tag:#06x}");
    assert_raw_decode_failure(bytes, "arw", StillFormat::Arw, &needle);
    assert_raw_decode_failure(bytes, "dng", StillFormat::Dng, &needle);
}

/// Allocation site one, `TiffParser::read_value`: a `DOUBLE` entry claiming `u32::MAX` values
/// would ask for 32 GiB. Refused before `RawFile::open`, at whatever type the entry declares.
#[test]
fn a_value_count_past_the_file_is_refused_before_the_raw_reader_reads_it() {
    for (typ, tag) in [(T_DOUBLE, 0x9999), (T_SHORT, 0x0110), (T_UNDEFINED, 0x02BC)] {
        let bytes = hand_tiff(&[&[
            (TiffTag::Make.as_u16(), 2, 4, u32::from_le_bytes(*b"SON\0")),
            (tag, typ, u32::MAX, 8),
        ]]);
        assert_ifd_count_refused(&bytes, tag);
    }
}

/// Allocation site two, `parse_ifd_at`'s `SubIFDs` read: `read_value_as_u64_vec` reserves
/// `count` `u64`s whatever type the entry declares, so a `SubIFDs` entry of any type, in classic
/// TIFF too, is held to 8 bytes per element.
#[test]
fn a_subifds_count_past_the_file_is_refused_whatever_its_type() {
    let sub_ifds = TiffTag::SubIFDs.as_u16();
    for typ in [T_LONG, 13, 0, 99] {
        let bytes = hand_tiff(&[&[(sub_ifds, typ, u32::MAX / 2, 8)]]);
        assert_ifd_count_refused(&bytes, sub_ifds);
    }
    // At the boundary: as many 8-byte `u64`s as the file holds passes the walk. Four classic
    // 4-byte offsets fit in the file's 26 bytes, but the reader would reserve 32 for them.
    let fits = hand_tiff(&[&[(sub_ifds, T_LONG, 3, 8)]]);
    assert_eq!(fits.len(), 26);
    assert!(check_ifd_bounds(&fits).is_ok());
    let over = hand_tiff(&[&[(sub_ifds, T_LONG, 4, 8)]]);
    assert!(check_ifd_bounds(&over).is_err());
}

/// Every offset in a `SubIFDs` list is followed, not only the first: an oversized entry in the
/// second SubIFD of a two-element list is refused, and is not once that element is 0.
#[test]
fn every_subifd_in_a_list_is_walked() {
    let counts = [1, 1, 1];
    let (first, second) = (hand_ifd_offset(&counts, 1), hand_ifd_offset(&counts, 2));
    let list = hand_ifd_offset(&counts, 3);
    let with_list = |elements: [u32; 2]| {
        let mut bytes = hand_tiff(&[
            &[(TiffTag::SubIFDs.as_u16(), T_LONG, 2, list)],
            &[(0x9998, T_LONG, 1, 0)],
            &[(TiffTag::StripByteCounts.as_u16(), T_LONG, u32::MAX, 8)],
        ]);
        assert_eq!(bytes.len(), list as usize, "the list follows the last IFD");
        for element in elements {
            bytes.extend_from_slice(&element.to_le_bytes());
        }
        bytes
    };
    assert_ifd_count_refused(
        &with_list([first, second]),
        TiffTag::StripByteCounts.as_u16(),
    );
    assert_eq!(
        check_ifd_bounds(&with_list([first, 0])).map(|w| w.ifds),
        Ok(2)
    );
}

/// Rewrite the next-IFD pointer of the IFD at `ifd` (holding `entries` entries) to `next`.
fn set_next_ifd(bytes: &mut [u8], ifd: u32, entries: usize, next: u32) {
    let at = ifd as usize + 2 + 12 * entries;
    bytes[at..at + 4].copy_from_slice(&next.to_le_bytes());
}

/// The top-level chain is followed past IFD0: an oversized entry in IFD1 is refused. A next
/// pointer on a SubIFD or an EXIF IFD is not, because the reader follows next pointers only along
/// the top-level chain, so the same entry behind one is left alone.
#[test]
fn only_the_top_level_chain_follows_next_pointers() {
    let oversized = (TiffTag::StripByteCounts.as_u16(), T_LONG, u32::MAX, 8);
    let make = (TiffTag::Make.as_u16(), 2, 4, u32::from_le_bytes(*b"SON\0"));

    let mut chained = hand_tiff(&[&[make], &[oversized]]);
    assert!(
        check_ifd_bounds(&chained).is_ok(),
        "unchained, IFD1 is unreached"
    );
    set_next_ifd(&mut chained, 8, 1, hand_ifd_offset(&[1, 1], 1));
    assert_ifd_count_refused(&chained, oversized.0);

    let counts = [2, 1, 1];
    let (child, beyond) = (hand_ifd_offset(&counts, 1), hand_ifd_offset(&counts, 2));
    for pointer in [TiffTag::SubIFDs, TiffTag::ExifIFDPointer] {
        let mut bytes = hand_tiff(&[
            &[make, (pointer.as_u16(), T_LONG, 1, child)],
            &[(0x9998, T_LONG, 1, 0)],
            &[oversized],
        ]);
        set_next_ifd(&mut bytes, child, 1, beyond);
        assert_eq!(
            check_ifd_bounds(&bytes).map(|w| w.ifds),
            Ok(2),
            "{pointer:?}'s next pointer must not be followed"
        );
    }
}

/// Allocation site three, the byte reads behind strips, tiles and the MakerNote: an oversized
/// count is refused in every directory the reader parses — the EXIF IFD's MakerNote, a GPS
/// rational, a raw SubIFD's strip table, and the Sony SR2 IFD the ARW reader follows from IFD0.
#[test]
fn an_oversized_count_is_refused_in_every_directory_the_reader_parses() {
    let counts = [2, 1];
    let child = hand_ifd_offset(&counts, 1);
    let cases: [(HandEntry, HandEntry); 4] = [
        (
            (TiffTag::ExifIFDPointer.as_u16(), T_LONG, 1, child),
            (TAG_MAKER_NOTE, T_UNDEFINED, u32::MAX, 8),
        ),
        (
            (TiffTag::GPSInfoIFDPointer.as_u16(), T_LONG, 1, child),
            (0x0002, T_RATIONAL, u32::MAX, 8),
        ),
        (
            (TiffTag::SubIFDs.as_u16(), T_LONG, 1, child),
            (TiffTag::StripByteCounts.as_u16(), T_LONG, u32::MAX, 8),
        ),
        ((0x02BC, T_LONG, 1, child), (0x7313, T_SHORT, u32::MAX, 8)),
    ];
    for (pointer, oversized) in cases {
        let make = (TiffTag::Make.as_u16(), 2, 4, u32::from_le_bytes(*b"SON\0"));
        let bytes = hand_tiff(&[&[make, pointer], &[oversized]]);
        assert_ifd_count_refused(&bytes, oversized.0);
        // The same entry where the reader never looks — no pointer reaches it — is not refused.
        let unreached = hand_tiff(&[&[make, (0x9998, T_LONG, 1, child)], &[oversized]]);
        assert!(check_ifd_bounds(&unreached).is_ok());
    }
}

/// The walk refuses only what would allocate or recurse too deep: real fixtures pass and are
/// walked in full, a value that fits but sits past the end of the file is left to the reader, and
/// a next-IFD cycle along the top-level chain ends.
#[test]
fn the_ifd_walk_passes_what_would_not_allocate() {
    let arw = decodable_arw();
    assert_eq!(
        check_ifd_bounds(&arw).map(|w| (w.ifds, w.depth)),
        Ok((2, 1))
    );
    let dng = dng_cfa(16, 8, &split_cfa(16, 8, 50_000, 5_000), |_| {});
    assert_eq!(
        check_ifd_bounds(&dng).map(|w| (w.ifds, w.depth)),
        Ok((1, 0))
    );

    let past_the_end = hand_tiff(&[&[(0x9999, T_DOUBLE, 2, 10_000)]]);
    assert!(check_ifd_bounds(&past_the_end).is_ok());

    // IFD0 lists itself as its next IFD: the reader iterates the chain, so this is no nesting.
    let mut cycle = hand_tiff(&[&[(0x9998, T_LONG, 1, 0)]]);
    let next = cycle.len() - 4;
    cycle[next..].copy_from_slice(&8u32.to_le_bytes());
    assert_eq!(check_ifd_bounds(&cycle).map(|w| w.ifds), Ok(1));
    for (ext, format) in [("arw", StillFormat::Arw), ("dng", StillFormat::Dng)] {
        match RawshiftDecoder.probe(&cycle, ext) {
            Err(MediaError::Decode { detail, .. }) => {
                assert!(!detail.contains("IFD bounds"), "{detail}");
            }
            Err(MediaError::UnsupportedFormat { format: got, .. }) => assert_eq!(got, format),
            other => panic!("a self-referencing IFD must not probe, got {other:?}"),
        }
    }

    // Not a TIFF, and a header whose IFD0 is out of range: nothing to walk.
    assert_eq!(check_ifd_bounds(b"not a tiff"), Ok(Default::default()));
    let truncated = b"II\x2A\x00\xFF\xFF\x00\x00";
    assert_eq!(check_ifd_bounds(truncated).map(|w| w.ifds), Ok(0));
}

/// Big-endian classic TIFF and BigTIFF are walked too, and a BigTIFF count whose byte size
/// overflows `u64` is refused rather than wrapped.
#[test]
fn the_ifd_walk_covers_big_endian_and_bigtiff() {
    let mut be = b"MM\x00\x2A\x00\x00\x00\x08\x00\x01".to_vec();
    be.extend_from_slice(&0x9999u16.to_be_bytes());
    be.extend_from_slice(&T_DOUBLE.to_be_bytes());
    be.extend_from_slice(&u32::MAX.to_be_bytes());
    be.extend_from_slice(&8u32.to_be_bytes());
    be.extend_from_slice(&0u32.to_be_bytes());
    let refused = oversized(check_ifd_bounds(&be).expect_err("big-endian count"));
    assert_eq!((refused.tag, refused.count), (0x9999, u64::from(u32::MAX)));
    assert_ifd_count_refused(&be, 0x9999);

    let bigtiff = |count: u64| {
        let mut out = b"II\x2B\x00\x08\x00\x00\x00".to_vec();
        out.extend_from_slice(&16u64.to_le_bytes()); // IFD0
        out.extend_from_slice(&1u64.to_le_bytes()); // one entry
        out.extend_from_slice(&0x9999u16.to_le_bytes());
        out.extend_from_slice(&T_DOUBLE.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&16u64.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes()); // next IFD
        out
    };
    assert!(check_ifd_bounds(&bigtiff(2)).is_ok());
    for count in [1 << 40, u64::MAX] {
        let refused = oversized(check_ifd_bounds(&bigtiff(count)).expect_err("BigTIFF count"));
        assert_eq!(refused.count, count);
    }
}

/// The oversized entry a refusal names, failing the test where the walk refused otherwise.
fn oversized(refusal: IfdRefusal) -> OversizedEntry {
    match refusal {
        IfdRefusal::Oversized(entry) => entry,
        other => panic!("expected an oversized entry, got {other:?}"),
    }
}

/// The over-deep IFD a refusal names, failing the test where the walk refused otherwise.
fn too_deep(refusal: IfdRefusal) -> TooDeep {
    match refusal {
        IfdRefusal::TooDeep(deep) => deep,
        other => panic!("expected a depth refusal, got {other:?}"),
    }
}

// ── RAW pre-open work budgets (issue #1324) ──────────────────────────────────

/// The budget a refusal names, failing the test where the walk refused otherwise.
fn exhausted(refusal: IfdRefusal) -> Exhausted {
    match refusal {
        IfdRefusal::Exhausted(exhausted) => exhausted,
        other => panic!("expected a work budget refusal, got {other:?}"),
    }
}

/// The unbounded value a refusal names, failing the test where the walk refused otherwise.
fn unbounded(refusal: IfdRefusal) -> Unbounded {
    match refusal {
        IfdRefusal::Unbounded(unbounded) => unbounded,
        other => panic!("expected an unbounded value, got {other:?}"),
    }
}

/// `RawFile::open` reads any TIFF whose IFD0 states `DNGVersion` through the eager DNG reader,
/// whatever its extension, so the DNG bounds follow `DNGVersion`, not the name: a crafted DNG
/// named `.arw` is refused the way it is as `.dng`, and a sound one decodes like any DNG. An ARW states no `DNGVersion` and is walked as one.
#[test]
fn a_dng_named_arw_is_held_to_the_dng_bounds() {
    assert_eq!(check_ifd_bounds(&decodable_arw()).map(|w| w.dng), Ok(false));
    let dng = dng_cfa(16, 8, &split_cfa(16, 8, 50_000, 5_000), |_| {});
    assert_eq!(check_ifd_bounds(&dng).map(|w| w.dng), Ok(true));
    let decoded = RawshiftDecoder
        .decode(&dng, "arw")
        .expect("a sound DNG named .arw decodes");
    assert_eq!((decoded.width(), decoded.height()), (16, 8));

    // 1.5 TB of samples over a 32-byte strip, named .arw.
    let wide = dng_cfa(4, 4, &[0; 16], |e| {
        set_entry(e, IfdEntry::long(TiffTag::ImageWidth, 4000));
        set_entry(e, IfdEntry::long(TiffTag::ImageLength, 3000));
        set_entry(e, IfdEntry::short(TiffTag::SamplesPerPixel, 65535));
    });
    assert_raw_decode_failure(&wide, "arw", StillFormat::Arw, "65535 samples per pixel");
    assert!(
        matches!(
            extract_embedded_preview(&wide, "arw"),
            Err(MediaError::Decode { .. })
        ),
        "the preview read opens it as a DNG too"
    );
}

/// gamut's readers hold every value of every directory they parse, several times over, so the
/// directories and values a file states are held to twice its length: an IFD whose entries each
/// name most of the file passes the per-entry bound but not the total (at 65535 entries over a
/// 1 MB file it would be 65 GB). One such entry is within it.
#[test]
fn overlapping_values_exhaust_the_structure_budget() {
    let values = |entries: u16| {
        let table: Vec<HandEntry> = (0..entries)
            .map(|i| (0x9000 + i, T_UNDEFINED, 200, 8))
            .collect();
        let mut bytes = hand_tiff(&[&table]);
        bytes.resize(bytes.len().max(208), 0);
        bytes
    };
    assert!(check_ifd_bounds(&values(1)).is_ok());

    let many = values(30);
    let refused = exhausted(check_ifd_bounds(&many).expect_err("30 overlapping values"));
    assert_eq!(
        (refused.budget, refused.at, refused.limit),
        (Budget::Structure, 8, 2 * many.len() as u64)
    );
    assert_raw_decode_failure(&many, "dng", StillFormat::Dng, "directory tables");
    assert_raw_decode_failure(&many, "arw", StillFormat::Arw, "directory tables");
}

/// gamut's DNG reader copies every strip of an uncompressed image, and every chunk of an image it
/// cannot decode, so the strips and tiles a file lists are held to twice its length: one strip a
/// row, each naming the whole image's bytes, lists sixteen times them.
#[test]
fn a_strip_listed_many_times_exhausts_the_chunk_budget() {
    let (width, height) = (32u32, 16u32);
    let samples = split_cfa(width, height, 50_000, 5_000);
    let once = dng_cfa(width, height, &samples, |_| {});
    assert!(RawshiftDecoder.decode(&once, "dng").is_ok());

    let repeated = dng_cfa_with(width, height, &samples, |e, offset, length| {
        set_entry(e, IfdEntry::long(TiffTag::RowsPerStrip, 1));
        let rows = height as usize;
        set_entry(
            e,
            IfdEntry::longs(TiffTag::StripOffsets, &vec![offset; rows]),
        );
        set_entry(
            e,
            IfdEntry::longs(TiffTag::StripByteCounts, &vec![length; rows]),
        );
    });
    let refused = exhausted(check_ifd_bounds(&repeated).expect_err("sixteen copies"));
    assert_eq!(
        (refused.budget, refused.limit),
        (Budget::Chunks, 2 * repeated.len() as u64)
    );
    assert_raw_decode_failure(&repeated, "dng", StillFormat::Dng, "strips or tiles");
}

/// gamut-dng and `rawshift-image` keep the SubIFD offsets they have visited in a list they scan
/// linearly, so a file is held to [`MAX_IFD_POINTERS`] pointer elements: a million of them would
/// cost the readers a trillion comparisons. At the limit the walk passes.
#[test]
fn a_pointer_flood_exhausts_the_pointer_budget() {
    let flood = |elements: u32| {
        let list = hand_ifd_offset(&[1], 1);
        let mut bytes = hand_tiff(&[&[(TiffTag::SubIFDs.as_u16(), T_LONG, elements, list)]]);
        // Each element points past the end of the file, so no IFD is read for it.
        for _ in 0..elements {
            bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        }
        // Room for the 8 bytes a SubIFDs element is held to by the per-entry bound.
        bytes.resize(8 * elements as usize + 64, 0);
        bytes
    };
    let limit = MAX_IFD_POINTERS as u32;
    assert!(check_ifd_bounds(&flood(limit)).is_ok());

    let over = flood(limit + 1);
    let refused = exhausted(check_ifd_bounds(&over).expect_err("one pointer past the limit"));
    assert_eq!(
        (refused.budget, refused.limit),
        (Budget::Pointers, MAX_IFD_POINTERS)
    );
    assert_raw_decode_failure(&over, "dng", StillFormat::Dng, "pointers");
}

/// gamut-dng allocates `rows * columns * SamplesPerPixel` black levels from
/// `BlackLevelRepeatDim` before it reads `BlackLevel`, so 65535 by 65535 asks for 137 GB. Each
/// side is held to the DNG SDK's limit of eight, and a pattern within it decodes.
#[test]
fn a_black_level_pattern_past_the_sdk_limit_is_refused() {
    let samples = split_cfa(16, 8, 50_000, 5_000);
    let pattern = |rows: u16, columns: u16| {
        dng_cfa(16, 8, &samples, |e| {
            set_entry(
                e,
                IfdEntry::shorts(TiffTag::BlackLevelRepeatDim, &[rows, columns]),
            );
        })
    };
    assert!(RawshiftDecoder.decode(&pattern(2, 2), "dng").is_ok());
    assert!(check_ifd_bounds(&pattern(8, 8)).is_ok());

    let huge = pattern(65535, 65535);
    let refused = unbounded(check_ifd_bounds(&huge).expect_err("65535 x 65535"));
    assert_eq!(
        (refused.tag, refused.stated, refused.limit),
        (
            TiffTag::BlackLevelRepeatDim.as_u16(),
            65535,
            MAX_BLACK_LEVEL_REPEAT
        )
    );
    assert_raw_decode_failure(&huge, "dng", StillFormat::Dng, "black-level pattern");
    let tall = pattern(9, 1);
    assert!(check_ifd_bounds(&tall).is_err(), "one side past eight");
}

/// An opcode list in the big-endian container: `opcodes` as `(id, parameters)`.
fn opcode_list(opcodes: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = (opcodes.len() as u32).to_be_bytes().to_vec();
    for (id, params) in opcodes {
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&[1, 3, 0, 0]); // DNG 1.3
        out.extend_from_slice(&0u32.to_be_bytes()); // flags
        out.extend_from_slice(&(params.len() as u32).to_be_bytes());
        out.extend_from_slice(params);
    }
    out
}

/// `FixBadPixelsList` parameters stating `points` and `rects` and carrying `carried` points.
fn fix_bad_pixels(points: u32, rects: u32, carried: usize) -> Vec<u8> {
    let mut params = points.to_be_bytes().to_vec();
    params.extend_from_slice(&rects.to_be_bytes());
    params.extend(std::iter::repeat_n(0, 8 * carried));
    params
}

/// `rawshift-image` reserves a `FixBadPixelsList`'s stated points and rectangles before it reads
/// one, so a list stating four billion points over none would ask for 32 GB when a LinearRaw DNG
/// is processed. The counts are held to the parameter bytes that carry them, in every opcode
/// list; a list whose counts fit passes, and so does every other opcode.
#[test]
fn an_opcode_list_stating_more_bad_pixels_than_it_carries_is_refused() {
    let with_list = |list: &[u8]| {
        dng_cfa(16, 8, &split_cfa(16, 8, 50_000, 5_000), |e| {
            set_entry(
                e,
                IfdEntry::new(TiffTag::OpcodeList2, T_UNDEFINED, list.len(), list.to_vec()),
            );
        })
    };
    let fits = with_list(&opcode_list(&[
        (9, vec![0; 4]),
        (5, fix_bad_pixels(2, 0, 2)),
    ]));
    assert!(check_ifd_bounds(&fits).is_ok());

    let bomb = with_list(&opcode_list(&[(5, fix_bad_pixels(u32::MAX, 0, 0))]));
    let refused = unbounded(check_ifd_bounds(&bomb).expect_err("four billion points"));
    assert_eq!(
        (refused.tag, refused.stated, refused.limit),
        (TiffTag::OpcodeList2.as_u16(), u64::from(u32::MAX) * 8, 0)
    );
    assert_raw_decode_failure(&bomb, "dng", StillFormat::Dng, "FixBadPixelsList");

    // One rectangle too many past the points it carries.
    let rects = with_list(&opcode_list(&[(5, fix_bad_pixels(1, 1, 1))]));
    assert!(check_ifd_bounds(&rects).is_err());
}

// ── RAW IFD nesting depth (issue #647) ───────────────────────────────────────

/// A classic little-endian TIFF whose IFD0 holds one inline `SubIFDs` offset to IFD1, IFD1 one
/// to IFD2, and so on down to IFD`levels`, which holds a single plain entry: each IFD sits one
/// level below its parent, about 18 bytes a level.
fn sub_ifd_nest(levels: u32) -> Vec<u8> {
    let at = |level: u32| 8 + 18 * level;
    let mut out = b"II\x2A\x00\x08\x00\x00\x00".to_vec();
    for level in 0..=levels {
        let (tag, value) = if level < levels {
            (TiffTag::SubIFDs.as_u16(), at(level + 1))
        } else {
            (0x9998, 0)
        };
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&T_LONG.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&value.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
    }
    assert_eq!(out.len(), at(levels + 1) as usize);
    out
}

/// A nest exactly [`MAX_IFD_DEPTH`] levels deep passes the walk, every level walked, and reaches
/// the reader: whatever it then reports is not the IFD bounds refusal.
#[test]
fn an_ifd_nest_at_the_depth_bound_passes_the_walk() {
    let at_bound = sub_ifd_nest(MAX_IFD_DEPTH);
    let walk = check_ifd_bounds(&at_bound).expect("a nest at the bound passes");
    assert_eq!(walk.depth, MAX_IFD_DEPTH);
    assert_eq!(walk.ifds, MAX_IFD_DEPTH as usize + 1);
    for ext in ["arw", "dng"] {
        if let Err(MediaError::Decode { detail, .. }) = RawshiftDecoder.probe(&at_bound, ext) {
            assert!(!detail.contains("IFD bounds"), "{ext}: {detail}");
        }
    }
}

/// One level past the bound, and a nest of a few KB far past it, are refused before the reader
/// recurses into them, as a decode failure naming the IFD bounds, at probe and at decode.
#[test]
fn an_ifd_nest_past_the_depth_bound_is_refused_before_the_raw_reader_recurses() {
    for levels in [MAX_IFD_DEPTH + 1, 300] {
        let bytes = sub_ifd_nest(levels);
        let refused = too_deep(check_ifd_bounds(&bytes).expect_err("past the bound"));
        assert_eq!(refused.depth, MAX_IFD_DEPTH + 1);
        assert_eq!(refused.ifd_offset, 8 + 18 * u64::from(MAX_IFD_DEPTH + 1));
        let needle = "RAW IFD bounds: TIFF IFD at offset";
        assert_raw_decode_failure(&bytes, "arw", StillFormat::Arw, needle);
        assert_raw_decode_failure(&bytes, "dng", StillFormat::Dng, needle);
    }
    assert!(sub_ifd_nest(300).len() > 4096, "a nest of a few KB");
}

/// The depth is the deepest pointer path to an IFD, not the first one the walk happens on: IFD0's
/// EXIF pointer reaches X at level 1, and is walked first, but its SubIFD chain reaches X again
/// 8 levels down, so X's nest runs past the bound along that longer path even though it is
/// within it along the short one. EXIF and GPS pointers count as nesting like SubIFDs.
#[test]
fn the_ifd_depth_is_measured_along_the_deepest_path() {
    // IFD0, then A1..A7 (the chain to X), then X and its nest X1..X`below_x`.
    let nest = |exif_to_x: bool, below_x: u32| {
        let mut counts = vec![2];
        counts.extend(std::iter::repeat_n(1, 7 + 1 + below_x as usize));
        let offset = |index: usize| hand_ifd_offset(&counts, index);
        let x = offset(8);
        let mut ifds: Vec<Vec<HandEntry>> = vec![vec![
            (TiffTag::SubIFDs.as_u16(), T_LONG, 1, offset(1)),
            if exif_to_x {
                (TiffTag::ExifIFDPointer.as_u16(), T_LONG, 1, x)
            } else {
                (0x9998, T_LONG, 1, 0)
            },
        ]];
        for index in 1..counts.len() {
            ifds.push(vec![if index + 1 < counts.len() {
                let pointer = if index % 2 == 0 {
                    TiffTag::GPSInfoIFDPointer
                } else {
                    TiffTag::SubIFDs
                };
                (pointer.as_u16(), T_LONG, 1, offset(index + 1))
            } else {
                (0x9998, T_LONG, 1, 0)
            }]);
        }
        let refs: Vec<&[HandEntry]> = ifds.iter().map(Vec::as_slice).collect();
        (hand_tiff(&refs), offset(counts.len() - 1))
    };
    for exif_to_x in [false, true] {
        // X's last IFD sits 8 + `below_x` levels down the long path.
        let (at_bound, _) = nest(exif_to_x, MAX_IFD_DEPTH - 8);
        assert_eq!(
            check_ifd_bounds(&at_bound).map(|w| w.depth),
            Ok(MAX_IFD_DEPTH),
            "exif_to_x: {exif_to_x}"
        );
        // Along the EXIF pointer alone this nest is 10 levels deep, well within the bound.
        let (past, last) = nest(exif_to_x, MAX_IFD_DEPTH - 7);
        let refused = too_deep(check_ifd_bounds(&past).expect_err("past the bound along A"));
        assert_eq!(
            (refused.ifd_offset, refused.depth),
            (u64::from(last), MAX_IFD_DEPTH + 1),
            "exif_to_x: {exif_to_x}"
        );
    }
}

/// A loop through child pointers nests without end, so the walk refuses it rather than trusting
/// the reader's visited set to cut it: IFD0 listing itself as its own SubIFD or EXIF IFD.
#[test]
fn a_child_pointer_loop_is_refused_as_too_deep() {
    for pointer in [TiffTag::SubIFDs, TiffTag::ExifIFDPointer] {
        let bytes = hand_tiff(&[&[(pointer.as_u16(), T_LONG, 1, 8)]]);
        let refused = too_deep(check_ifd_bounds(&bytes).expect_err("a pointer loop"));
        assert_eq!((refused.ifd_offset, refused.depth), (8, MAX_IFD_DEPTH + 1));
        assert_raw_decode_failure(&bytes, "dng", StillFormat::Dng, "RAW IFD bounds");
    }
}

// ── The panic guard ──────────────────────────────────────────────────────────

/// A [`Decoder`] that panics, and one that lies about its buffer — the two failures real bytes
/// cannot be relied on to produce.
struct HostileDecoder {
    panic: bool,
}

impl Decoder for HostileDecoder {
    fn probe(&self, _bytes: &[u8], _ext: &str) -> Result<super::MediaMetadata, MediaError> {
        Err(MediaError::NotAStillImage)
    }

    fn decode(&self, _bytes: &[u8], _ext: &str) -> Result<super::DecodedImage, MediaError> {
        assert!(
            !self.panic,
            "a third-party decoder panicking on untrusted bytes"
        );
        Err(MediaError::NotAStillImage)
    }
}

/// A panicking decoder becomes a reported error, never an aborted import.
#[test]
fn a_panicking_decoder_is_caught_at_the_boundary() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let caught = decode_guarded(&HostileDecoder { panic: true }, b"whatever", "jpg");
    std::panic::set_hook(previous);
    assert_eq!(caught, Err(MediaError::DecoderPanic));

    // The guard is transparent when nothing panics.
    assert_eq!(
        decode_guarded(&HostileDecoder { panic: false }, b"whatever", "jpg"),
        Err(MediaError::NotAStillImage)
    );
    assert!(decode_guarded(&RawshiftDecoder, &png_bytes(&gradient(4, 4)), "png").is_ok());
}

// ── Resize ───────────────────────────────────────────────────────────────────

/// The sizing rule: cap the long edge, keep the aspect ratio, never return a zero edge, and
/// leave a frame that already fits exactly as it was.
#[test]
fn capped_dimensions_preserves_aspect_and_never_returns_zero() {
    assert_eq!(capped_dimensions(512, 384, 256), (256, 192));
    assert_eq!(capped_dimensions(384, 512, 256), (192, 256));
    assert_eq!(capped_dimensions(1000, 1000, 256), (256, 256));
    assert_eq!(capped_dimensions(4032, 3024, 256), (256, 192));
    // Already inside the cap: untouched, which is what lets a caller compare and skip.
    assert_eq!(capped_dimensions(128, 96, 256), (128, 96));
    assert_eq!(capped_dimensions(256, 256, 256), (256, 256));
    // Extreme ratios round the short edge to 1 rather than to an empty buffer.
    assert_eq!(capped_dimensions(8000, 3, 256), (256, 1));
    assert_eq!(capped_dimensions(3, 8000, 256), (1, 256));
    // A zero cap is raised to 1 rather than producing an empty frame.
    assert_eq!(capped_dimensions(100, 50, 0), (1, 1));
}

/// The downscale is deterministic and its output is exactly `w*h*4`. Determinism is a
/// requirement, not a nicety: the derivative's bytes are content-addressed by a signed manifest.
#[test]
fn the_downscale_is_deterministic_and_correctly_sized() {
    let source = gradient(512, 384);
    let first = downscale_rgba8(&source, 256);
    let second = downscale_rgba8(&source, 256);
    assert_eq!((first.width, first.height), (256, 192));
    assert_eq!(first.rgba.len(), 256 * 192 * 4);
    assert_eq!(first.rgba, second.rgba, "identical input, identical bytes");

    // A frame within the cap comes back untouched.
    let small = gradient(100, 80);
    assert_eq!(downscale_rgba8(&small, 256), small);
}

/// A box average over a flat region reproduces that region's own value exactly — the property
/// that keeps a downscaled thumbnail from drifting darker with every reduction.
#[test]
fn the_downscale_preserves_flat_regions_and_stays_opaque() {
    let uniform = RgbaImage {
        width: 64,
        height: 64,
        rgba: [137, 42, 200, 255].repeat(64 * 64),
    };
    let out = downscale_rgba8(&uniform, 16);
    assert_eq!((out.width, out.height), (16, 16));
    assert!(
        out.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| *px == [137, 42, 200, 255]),
        "a flat region survives an area average exactly"
    );

    // The quadrant markers survive a 4x reduction, i.e. the filter is not smearing regions into
    // one another beyond their own boundary.
    let reduced = downscale_rgba8(&quadrants(128, 128), 32);
    let means = quadrant_means(&reduced);
    assert_eq!(means, (0, 85, 170, 255));
}

// ── Derivatives ──────────────────────────────────────────────────────────────

/// Two signing keys and a fixed context — the epoch/authorisation material a manifest needs
/// that pixels do not carry.
fn signers() -> (HybridSigningKey, HybridSigningKey) {
    (
        HybridSigningKey::from_seed_bytes(&[7; 32], &[8; 32]),
        HybridSigningKey::from_seed_bytes(&[9; 32], &[10; 32]),
    )
}

/// A real AMK-backed sealer — the same `encrypt_asset_rekey` construction the import path uses,
/// so these tests exercise the production encryption rather than a stand-in.
struct TestSealer {
    amk: Amk,
    asset_id: Uuid,
}

impl DerivativeSealer for TestSealer {
    fn seal(&self, plaintext: &[u8]) -> Result<SealedDerivative, MediaError> {
        let (enc, _ciphertext, _key) = encrypt_asset_rekey(
            &self.amk,
            &self.asset_id,
            plaintext,
            &mut crate::crypto::encryption::Spent::new(AmkVersion(1)),
        )
        .expect("sealing");
        Ok(SealedDerivative {
            ciphertext_hash: enc.ciphertext_hash,
            nonce_prefix: enc.nonce_prefix,
            plaintext_size: enc.plaintext_size,
            key_commitment: enc.key_commitment,
            chunk_root: enc.chunk_root,
        })
    }
}

fn sealer(asset_id: Uuid) -> TestSealer {
    TestSealer {
        amk: Amk::from_bytes([0x5A; 32]),
        asset_id,
    }
}

/// What the *original*'s own manifest committed to; the `original` sentinel signs exactly this.
const ORIGINAL_SEAL: SealedDerivative = SealedDerivative {
    ciphertext_hash: Hash32([0xC1; 32]),
    nonce_prefix: [1, 2, 3, 4, 5, 6, 7],
    plaintext_size: 1,
    key_commitment: Hash32([0; 32]),
    chunk_root: Hash32([0; 32]),
};

/// No prior chain: every test that does not say otherwise generates for a fresh asset.
fn no_prior_heads() -> HashMap<DerivativeRole, crate::crypto::hash::Hash32> {
    HashMap::new()
}

fn context<'a>(
    device: &'a HybridSigningKey,
    write_tier: &'a HybridSigningKey,
    sealer: &'a dyn DerivativeSealer,
    prior_heads: &'a HashMap<DerivativeRole, crate::crypto::hash::Hash32>,
    asset_id: Uuid,
) -> DerivativeContext<'a> {
    DerivativeContext {
        source_asset_id: asset_id,
        crypto_suite_id: CRYPTO_SUITE_ID,
        protocol_version: PROTOCOL_VERSION.into(),
        amk_version: AmkVersion(1),
        generated_by_device: Uuid::from_u128(0xD1),
        generated_by_client: "capsule-core/test".into(),
        generated_at: "2026-09-01T00:00:00Z".into(),
        device_signer: device,
        write_tier_signer: write_tier,
        sealer,
        prior_heads,
        original: ORIGINAL_SEAL,
    }
}

fn generate(frame: &RgbaImage, original: &[u8]) -> StillDerivatives {
    let (device, write_tier) = signers();
    let seal = sealer(Uuid::from_u128(0xB1));
    let heads = no_prior_heads();
    let ctx = context(&device, &write_tier, &seal, &heads, Uuid::from_u128(0xB1));
    let decoded = RawshiftDecoder
        .decode(original, "png")
        .expect("the fixture decodes");
    assert_eq!(
        (decoded.width(), decoded.height()),
        (frame.width, frame.height)
    );
    generate_still_derivatives(&decoded, DerivativeTier::GENERATED, &ctx)
        .expect("generation succeeds")
}

/// The formats each generated, non-sentinel tier encodes, in delivery order — stated per build
/// rather than derived from `is_encodable`, so the assertions below cannot agree with a wrong
/// predicate by construction.
fn expected_encoded_formats() -> Vec<DerivativeFormat> {
    if cfg!(feature = "media-linked-codecs") {
        vec![DerivativeFormat::Jxl, DerivativeFormat::Avif]
    } else {
        vec![DerivativeFormat::Avif]
    }
}

/// The thumbnail tier over a source larger than the cap: real bytes in the first format this
/// build encodes (JXL with libjxl linked, AVIF without), a signed manifest binding their hash,
/// and the formats this build cannot encode recorded as deferrals rather than silently omitted.
#[test]
fn the_thumbnail_tier_encodes_what_the_build_links_and_defers_the_rest() {
    let frame = gradient(512, 384);
    let original = png_bytes(&frame);
    let result = generate(&frame, &original);

    let thumbnails: Vec<DerivativeFormat> = result
        .generated
        .iter()
        .filter(|d| d.tier == DerivativeTier::Thumbnail)
        .map(|d| d.format)
        .collect();
    assert_eq!(
        thumbnails,
        expected_encoded_formats(),
        "the thumbnail tier encodes exactly what this build links, in delivery order"
    );
    let thumb = &result.generated[0];
    let (first_format, first_still) = if cfg!(feature = "media-linked-codecs") {
        (DerivativeFormat::Jxl, StillFormat::Jxl)
    } else {
        (DerivativeFormat::Avif, StillFormat::Avif)
    };
    assert_eq!(thumb.tier, DerivativeTier::Thumbnail);
    assert_eq!(thumb.format, first_format);
    assert_eq!(thumb.manifest.core.format, first_format.mime());
    assert_eq!(thumb.manifest.core.role, DerivativeRole::Thumbnail);
    // The manifest commits to the **ciphertext**, not to the plaintext on disk. Re-derive it
    // the way the push path does — from the recorded prefix under the same AMK — and the
    // signed address has to come back.
    let seal = sealer(Uuid::from_u128(0xB1));
    let file_key = seal
        .amk
        .derive_file_key(&Uuid::from_u128(0xB1), &thumb.manifest.core.nonce_prefix);
    let (_, ciphertext) = crate::crypto::encryption::encrypt_asset_vec_with_prefix(
        &file_key,
        thumb.manifest.core.stream_id(),
        &thumb.bytes,
    );
    assert_eq!(
        thumb.manifest.core.ciphertext_hash,
        crate::crypto::hash::hash_bytes(&ciphertext),
        "the manifest binds the ciphertext the push path re-derives"
    );
    assert_ne!(
        thumb.manifest.core.ciphertext_hash,
        crate::crypto::hash::hash_bytes(&thumb.bytes),
        "and that is not the plaintext's address — a thumbnail is a recognisable copy of a \
         private photo and does not cross the network in the clear"
    );
    assert_eq!(
        crate::crypto::encryption::decrypt_asset_vec(
            &file_key,
            &thumb.manifest.core.stream_id(),
            &ciphertext
        )
        .expect("the ciphertext authenticates"),
        thumb.bytes,
        "and it round-trips back to the bytes on disk"
    );
    assert_eq!(thumb.manifest.core.version, DERIVATIVE_MANIFEST_VERSION);
    assert!(
        thumb.manifest.core.prior_provenance_hash.is_none(),
        "first of its role"
    );

    // The bytes are a real file of that format at the tier's size (probed: an AVIF decodes only
    // with `media-avif-decode` on a host with an AV1 decoder).
    assert_eq!(StillFormat::from_bytes(&thumb.bytes), Some(first_still));
    let probe =
        rawshift_image::formats::probe_standard_image(&thumb.bytes).expect("the thumbnail probes");
    assert_eq!((probe.size.width(), probe.size.height()), (256, 192));

    // The gap is per (tier, format), recorded rather than collapsed. WebP is deferred in every
    // build (its codec is not enabled), while JXL is deferred where `media-linked-codecs` is off,
    // since libjxl is its only encoder.
    // The original fits the preview tier, which therefore defers nothing.
    let expected_deferred = if cfg!(feature = "media-linked-codecs") {
        vec![(DerivativeTier::Thumbnail, DerivativeFormat::WebP)]
    } else {
        vec![
            (DerivativeTier::Thumbnail, DerivativeFormat::Jxl),
            (DerivativeTier::Thumbnail, DerivativeFormat::WebP),
        ]
    };
    assert_eq!(result.deferred, expected_deferred);

    // Both signatures verify over the canonical core.
    let (device, write_tier) = signers();
    let bytes = thumb.manifest.core.signing_bytes();
    assert!(device.verifying_key().verify(
        SignedKind::DerivativeManifest,
        &bytes,
        &thumb.manifest.device_sig
    ));
    assert!(write_tier.verifying_key().verify(
        SignedKind::DerivativeManifest,
        &bytes,
        &thumb.manifest.write_sig
    ));
}

/// The tier's `q=50` reaches the pure-Rust AVIF encoder in every build: the AVIF thumbnail is
/// smaller than a lossless AVIF of the same downscaled frame.
#[test]
fn the_avif_thumbnail_is_lossy_at_the_tier_quality() {
    let frame = gradient(512, 384);
    let original = png_bytes(&frame);
    let result = generate(&frame, &original);
    let thumb = result
        .generated
        .iter()
        .find(|d| (d.tier, d.format) == (DerivativeTier::Thumbnail, DerivativeFormat::Avif))
        .expect("every build writes the AVIF thumbnail");

    let expected = downscale_rgba8(&gradient(512, 384), 256);
    let lossless = encoded(&AvifEncoder::lossless(), &expected);
    assert!(
        thumb.bytes.len() < lossless.len(),
        "the q=50 thumbnail ({} bytes) undercuts the lossless encode ({} bytes)",
        thumb.bytes.len(),
        lossless.len()
    );
}

/// With libjxl linked the tier's `q=50` reaches the codec: the thumbnail is **lossy** — close to
/// the downscaled frame but not bit-exact. (Not compared by size: libjxl's lossless mode codes a
/// smooth gradient in fewer bytes than its lossy one.)
#[cfg(feature = "media-linked-codecs")]
#[test]
fn the_jxl_thumbnail_is_lossy_with_libjxl() {
    let frame = gradient(512, 384);
    let original = png_bytes(&frame);
    let result = generate(&frame, &original);
    let thumb = &result.generated[0];
    assert_eq!(
        (thumb.tier, thumb.format),
        (DerivativeTier::Thumbnail, DerivativeFormat::Jxl)
    );

    let back = RawshiftDecoder
        .decode(&thumb.bytes, "jxl")
        .expect("the lossy thumbnail decodes");
    let expected = downscale_rgba8(&gradient(512, 384), 256);
    assert_eq!(
        (back.image.width, back.image.height),
        (expected.width, expected.height)
    );
    assert_ne!(
        back.image, expected,
        "a lossy encode does not reproduce the frame bit-exactly"
    );
    let total: u64 = back
        .image
        .rgba
        .iter()
        .zip(&expected.rgba)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    let mean = total as f64 / expected.rgba.len() as f64;
    assert!(
        mean < 8.0,
        "q=50 is still a faithful thumbnail: mean absolute error {mean:.2} per channel"
    );
}

/// The tier's JPEG-style quality reaches libjxl as the Butteraugli distance libjxl's own
/// `JxlEncoderDistanceFromQuality` gives it: the tiers' q=50 and q=70 are 4.6 and 2.8, the two
/// pieces meet at q=30, and the ends clamp into the `(0.0, 25.0]` range the config accepts.
#[cfg(feature = "media-linked-codecs")]
#[test]
fn the_jxl_distance_follows_libjxls_quality_mapping() {
    for (quality, distance) in [
        (50.0, 4.6),
        (70.0, 2.8),
        (90.0, 1.0),
        (30.0, 6.4),
        (29.999, 6.4),
        (10.0, 15.266_667),
        (0.0, 25.0),
        (100.0, 0.01),
    ] {
        let got = jxl_distance(quality);
        assert!(
            (got - distance).abs() < 1e-3,
            "q={quality} gives distance {got}, expected {distance}"
        );
    }
}

/// With `media-linked-codecs` the JXL master joins the AVIF delivery variant, each real bytes of
/// the tier's size, and the preview tier is held to its cap in both formats.
#[cfg(feature = "media-linked-codecs")]
#[test]
fn linked_codecs_add_the_avif_variant_and_the_preview_tier() {
    let frame = gradient(3200, 64);
    let original = png_bytes(&frame);
    let result = generate(&frame, &original);

    let pairs: Vec<(DerivativeTier, DerivativeFormat)> = result
        .generated
        .iter()
        .map(|d| (d.tier, d.format))
        .collect();
    assert_eq!(
        pairs,
        vec![
            (DerivativeTier::Thumbnail, DerivativeFormat::Jxl),
            (DerivativeTier::Thumbnail, DerivativeFormat::Avif),
            (DerivativeTier::Preview, DerivativeFormat::Jxl),
            (DerivativeTier::Preview, DerivativeFormat::Avif),
        ]
    );
    for derivative in &result.generated {
        assert_eq!(
            derivative.manifest.core.format,
            derivative.format.mime(),
            "the manifest names the format its bytes are in"
        );
        assert_eq!(derivative.manifest.core.role, derivative.tier.role());
    }

    for avif in result
        .generated
        .iter()
        .filter(|d| d.format == DerivativeFormat::Avif)
    {
        assert_eq!(
            StillFormat::from_bytes(&avif.bytes),
            Some(StillFormat::Avif),
            "the {} AVIF is an AVIF file",
            avif.tier
        );
        let probe = rawshift_image::formats::probe_standard_image(&avif.bytes)
            .expect("the AVIF header probes");
        let size = (probe.size.width(), probe.size.height());
        match avif.tier {
            DerivativeTier::Thumbnail => assert_eq!(size, (256, 5)),
            DerivativeTier::Preview => assert_eq!(size, (3072, 61)),
        }
    }

    // The JXL preview has the same size and decodes.
    let preview = result
        .generated
        .iter()
        .find(|d| (d.tier, d.format) == (DerivativeTier::Preview, DerivativeFormat::Jxl))
        .expect("a JXL preview");
    let back = RawshiftDecoder
        .decode(&preview.bytes, "jxl")
        .expect("the preview decodes");
    assert_eq!((back.width(), back.height()), (3072, 61));

    // Each role is its own chain: the AVIF of a tier chains to that tier's JXL.
    for pair in result.generated.as_chunks::<2>().0 {
        let link = crate::crypto::hash::hash_bytes(
            &crate::cbor::to_canonical_vec(&pair[0].manifest).expect("canonical CBOR"),
        );
        assert!(pair[0].manifest.core.prior_provenance_hash.is_none());
        assert_eq!(pair[1].manifest.core.prior_provenance_hash, Some(link));
    }
}

/// One encoder refusing one `(tier, format)`, or panicking on it, costs that pair alone: every other
/// one still ships, and the lost pair is recorded as a deferral beside those with no encoder. Only
/// a call in which every encode fails is an error.
#[test]
fn a_refused_encode_defers_its_pair_and_keeps_the_rest() {
    let frame = gradient(3200, 64);
    let decoded = RawshiftDecoder
        .decode(&png_bytes(&frame), "png")
        .expect("the fixture decodes");
    let (device, write_tier) = signers();
    let seal = sealer(Uuid::from_u128(0xBA));
    let heads = no_prior_heads();
    let ctx = context(&device, &write_tier, &seal, &heads, Uuid::from_u128(0xBA));
    let refusal = |format| MediaError::Encode {
        format,
        detail: "refused by the test".into(),
    };
    let lost = (DerivativeTier::Preview, DerivativeFormat::Avif);
    let encodable = |(_, format): &(DerivativeTier, DerivativeFormat)| {
        expected_encoded_formats().contains(format)
    };
    let all: Vec<_> = DerivativeTier::GENERATED
        .iter()
        .flat_map(|tier| DerivativeFormat::STILL_DELIVERY_ORDER.map(|format| (*tier, format)))
        .collect();

    for panics in [false, true] {
        let result = generate_with(
            &decoded,
            DerivativeTier::GENERATED,
            &ctx,
            |_, format, tier| {
                if (tier, format) != lost {
                    return Ok(vec![1]);
                }
                assert!(!panics, "the encoder panics");
                Err(refusal(format))
            },
        )
        .expect("a single lost pair does not fail the call");
        let made: Vec<_> = result
            .generated
            .iter()
            .map(|d| (d.tier, d.format))
            .collect();
        let kept = |pair: &_| encodable(pair) && *pair != lost;
        let expected: Vec<_> = all.iter().copied().filter(|pair| kept(pair)).collect();
        assert_eq!(made, expected, "every other pair is generated");
        let expected: Vec<_> = all.iter().copied().filter(|pair| !kept(pair)).collect();
        assert_eq!(result.deferred, expected, "in delivery order");
    }

    let none = generate_with(&decoded, DerivativeTier::GENERATED, &ctx, |_, format, _| {
        Err(refusal(format))
    });
    let first = expected_encoded_formats()[0];
    assert!(
        matches!(none, Err(MediaError::Encode { format, .. }) if format == first),
        "the first refusal is reported"
    );
}

/// A source no larger than the tier's cap takes the signed `original` sentinel — an explicit
/// marker, distinct from an absent derivative, and never a redundant re-encode.
#[test]
fn a_source_within_the_cap_signs_the_original_sentinel() {
    let frame = gradient(128, 96);
    let original = png_bytes(&frame);
    let result = generate(&frame, &original);

    let thumbnails: Vec<_> = result
        .generated
        .iter()
        .filter(|d| d.tier == DerivativeTier::Thumbnail)
        .collect();
    assert_eq!(thumbnails.len(), 1, "one sentinel, no re-encode");
    let only = thumbnails[0];
    assert_eq!(only.format, DerivativeFormat::Original);
    assert_eq!(only.manifest.core.format, "original");
    assert!(
        only.bytes.is_empty(),
        "the sentinel *references* the original rather than copying it: a copy would put the \
         source's EXIF, GPS included, into a derivative blob"
    );
    assert_eq!(
        only.manifest.core.ciphertext_hash, ORIGINAL_SEAL.ciphertext_hash,
        "the sentinel signs the **original's** ciphertext address — the blob a receiver already \
         holds — and encrypts nothing of its own"
    );
    assert_eq!(
        only.manifest.core.nonce_prefix, ORIGINAL_SEAL.nonce_prefix,
        "and the original's prefix, so the reference selects the same key"
    );
    assert!(
        result.deferred.is_empty(),
        "nothing was deferred: each tier is satisfied by the original, not by a missing encoder"
    );
    let previews: Vec<DerivativeFormat> = result
        .generated
        .iter()
        .filter(|d| d.tier == DerivativeTier::Preview)
        .map(|d| d.format)
        .collect();
    assert_eq!(previews, [DerivativeFormat::Original]);
    assert_eq!(DerivativeFormat::Original.extension(), None);
}

/// Only what is wanted is encoded, whichever formats that is, and the bytes can be had before they
/// are signed. A tier the source is within gives its one marker, wanted in one format or in all.
#[test]
fn only_the_wanted_variants_are_encoded() {
    let avif = |tier| (tier, DerivativeFormat::Avif);
    let decoded = |width| {
        let png = png_bytes(&gradient(width, 96));
        RawshiftDecoder.decode(&png, "png").unwrap()
    };
    let one = encode_still_derivatives(&decoded(400), &[avif(DerivativeTier::Thumbnail)]).unwrap();
    let bytes = one
        .bytes(DerivativeTier::Thumbnail, DerivativeFormat::Avif)
        .expect("it was wanted");
    assert_eq!(StillFormat::detect(bytes, ""), Some(StillFormat::Avif));
    for (tier, format) in still_variants(DerivativeTier::GENERATED) {
        let wanted = (tier, format) == avif(DerivativeTier::Thumbnail);
        assert_eq!(one.bytes(tier, format).is_some(), wanted, "{tier} {format}");
    }

    let small = encode_still_derivatives(
        &decoded(200),
        &[
            avif(DerivativeTier::Thumbnail),
            avif(DerivativeTier::Preview),
        ],
    )
    .unwrap();
    for tier in [DerivativeTier::Thumbnail, DerivativeTier::Preview] {
        assert_eq!(small.bytes(tier, DerivativeFormat::Avif), None);
        assert_eq!(small.bytes(tier, DerivativeFormat::Original), Some(&[][..]));
    }
    let nothing = encode_still_derivatives(&decoded(400), &[]).unwrap();
    assert!(nothing.is_empty());
}

/// Manifests of the same role chain by content hash over the previous one's canonical CBOR,
/// signatures included — the same append-only link the asset provenance chain uses.
///
/// Exercised through [`sign_derivative`](super::derivative::sign_derivative) rather than
/// through [`generate_still_derivatives`], and deliberately: a build without
/// `media-linked-codecs` encodes only AVIF, so there a single call produces one manifest per role
/// and the multi-link case — the half that can actually be wrong — is unreachable from the
/// public entry point. (With the feature, `linked_codecs_add_the_avif_variant_and_the_preview_tier`
/// covers the same link end to end.)
#[test]
fn manifests_of_one_role_form_an_append_only_chain() {
    let (device, write_tier) = signers();
    let seal = sealer(Uuid::from_u128(0xB2));
    let heads = no_prior_heads();
    let ctx = context(&device, &write_tier, &seal, &heads, Uuid::from_u128(0xB2));
    let mut prior = None;

    let first = super::derivative::sign_derivative(
        &ctx,
        DerivativeTier::Thumbnail,
        DerivativeFormat::Jxl,
        b"first generation bytes".to_vec(),
        seal.seal(b"first generation bytes").expect("sealing"),
        &mut prior,
    )
    .expect("signing the first manifest");
    assert!(
        first.manifest.core.prior_provenance_hash.is_none(),
        "the first manifest of a role starts that role's chain"
    );

    let expected_link = crate::crypto::hash::hash_bytes(
        &crate::cbor::to_canonical_vec(&first.manifest).expect("canonical CBOR"),
    );
    assert_eq!(
        prior,
        Some(expected_link),
        "the cursor advances to this manifest"
    );

    let second = super::derivative::sign_derivative(
        &ctx,
        DerivativeTier::Thumbnail,
        DerivativeFormat::Jxl,
        b"second generation bytes".to_vec(),
        seal.seal(b"second generation bytes").expect("sealing"),
        &mut prior,
    )
    .expect("signing the second manifest");
    assert_eq!(
        second.manifest.core.prior_provenance_hash,
        Some(expected_link),
        "the second manifest chains to the first by content hash"
    );

    // Breaking the link is detectable: the hash covers the signatures, so any edit to the first
    // manifest moves the value the second one has to carry.
    let mut tampered = first.manifest.clone();
    tampered.core.generated_at = "2026-09-02T00:00:00Z".into();
    let tampered_link = crate::crypto::hash::hash_bytes(
        &crate::cbor::to_canonical_vec(&tampered).expect("canonical CBOR"),
    );
    assert_ne!(
        tampered_link, expected_link,
        "a rewritten predecessor no longer matches the link its successor signed"
    );
}

/// Each tier records its own role, so each role is its own chain rather than one interleaved
/// sequence.
#[test]
fn each_tier_starts_its_own_role_chain() {
    // Over both caps, so that every build encodes both tiers.
    let frame = gradient(3200, 64);
    let original = png_bytes(&frame);
    let (device, write_tier) = signers();
    let decoded = RawshiftDecoder.decode(&original, "png").expect("decode");

    let seal = sealer(Uuid::from_u128(0xB5));
    let both = generate_still_derivatives(
        &decoded,
        &[DerivativeTier::Thumbnail, DerivativeTier::Preview],
        &context(
            &device,
            &write_tier,
            &seal,
            &no_prior_heads(),
            Uuid::from_u128(0xB5),
        ),
    )
    .expect("both tiers");

    // The first manifest of each role is the first format this build encodes (the JXL master
    // where libjxl is linked, else AVIF); a second format follows it in the same role's chain
    // (covered by `linked_codecs_add_the_avif_variant_and_the_preview_tier`).
    let first_format = expected_encoded_formats()[0];
    let masters: Vec<_> = both
        .generated
        .iter()
        .filter(|d| d.format == first_format)
        .collect();
    let roles: Vec<DerivativeRole> = masters.iter().map(|d| d.manifest.core.role).collect();
    assert_eq!(
        roles,
        vec![DerivativeRole::Thumbnail, DerivativeRole::Preview]
    );
    assert_eq!(
        both.generated.len(),
        2 * expected_encoded_formats().len(),
        "each tier encodes every format this build links"
    );
    for derivative in masters {
        assert!(
            derivative.manifest.core.prior_provenance_hash.is_none(),
            "the first manifest of each role starts that role's chain"
        );
    }

    let previewed = both
        .generated
        .iter()
        .find(|d| d.tier == DerivativeTier::Preview)
        .expect("a preview was generated");
    let probe = rawshift_image::formats::probe_standard_image(&previewed.bytes)
        .expect("the preview probes");
    assert_eq!((probe.size.width(), probe.size.height()), (3072, 61));
}

/// Two derivatives of one asset get **distinct** nonce prefixes, and therefore distinct keys and
/// distinct ciphertexts, even when their plaintext is byte-identical.
///
/// This is the property that makes per-derivative sealing worth doing rather than reusing the
/// original's key: a shared prefix would reuse a keystream across two blobs under one file key,
/// which is the failure the encryption doc's per-file derivation exists to prevent.
#[test]
fn two_derivatives_of_one_asset_never_share_a_nonce_prefix() {
    let (device, write_tier) = signers();
    let asset_id = Uuid::from_u128(0xB6);
    let seal = sealer(asset_id);
    let heads = no_prior_heads();
    let ctx = context(&device, &write_tier, &seal, &heads, asset_id);
    let identical = b"byte-identical derivative plaintext".to_vec();

    let mut prior = None;
    let first = super::derivative::sign_derivative(
        &ctx,
        DerivativeTier::Thumbnail,
        DerivativeFormat::Jxl,
        identical.clone(),
        seal.seal(&identical).expect("sealing"),
        &mut prior,
    )
    .expect("first");
    let mut prior = None;
    let second = super::derivative::sign_derivative(
        &ctx,
        DerivativeTier::Preview,
        DerivativeFormat::Jxl,
        identical.clone(),
        seal.seal(&identical).expect("sealing"),
        &mut prior,
    )
    .expect("second");

    assert_eq!(
        first.bytes, second.bytes,
        "the plaintext really is identical"
    );
    assert_ne!(
        first.manifest.core.nonce_prefix, second.manifest.core.nonce_prefix,
        "a fresh prefix is drawn per derivative"
    );
    assert_ne!(
        first.manifest.core.ciphertext_hash, second.manifest.core.ciphertext_hash,
        "so identical plaintext does not produce a shared ciphertext or a shared key"
    );
}

/// **The privacy case.** A thumbnail must not inherit the source's EXIF, and above all not its
/// GPS fix.
///
/// The control half is what makes this a real test: the same frame encoded by the same backend
/// with the EXIF block given to it does carry the fix. Capsule's derivative does not.
#[test]
fn a_thumbnail_carries_no_exif_and_no_gps() {
    // Over both caps, so that every tier has bytes to inspect.
    let frame = gradient(3200, 64);
    let located_metadata = located();
    let source = jpeg_bytes(&frame, Some(&located_metadata));

    // The source really does carry the fix — otherwise the assertion below proves nothing.
    assert!(
        contains(&source, b"Exif\0\0"),
        "the fixture JPEG must carry an EXIF APP1 segment"
    );
    assert!(
        gps_rationals_present(&source),
        "the fixture JPEG must carry the GPS rationals"
    );

    // The control: the same frame through the same JXL backend, given the metadata. It leaks — which is what makes
    // the assertion below a test of Capsule's strip rather than of a codec that never embeds.
    let leaky = jxl_bytes(&frame, Some(&located_metadata));
    assert!(
        gps_rationals_present(&leaky),
        "the control must leak, or this test is not testing the strip"
    );

    // Capsule's derivative, over the same GPS-bearing source.
    let (device, write_tier) = signers();
    let decoded = RawshiftDecoder.decode(&source, "jpg").expect("decode");
    let seal = sealer(Uuid::from_u128(0xB3));
    let result = generate_still_derivatives(
        &decoded,
        DerivativeTier::GENERATED,
        &context(
            &device,
            &write_tier,
            &seal,
            &no_prior_heads(),
            Uuid::from_u128(0xB3),
        ),
    )
    .expect("generation");
    // Every encoded derivative, in every format and tier this build produces — the AVIF variant
    // and the preview included, not only the first JXL.
    let expected = DerivativeTier::GENERATED.len() * expected_encoded_formats().len();
    assert_eq!(result.generated.len(), expected);
    for derivative in &result.generated {
        let (tier, format) = (derivative.tier, derivative.format);
        let bytes = &derivative.bytes;
        assert!(
            !bytes.is_empty(),
            "the {tier} {format} has bytes to inspect"
        );
        assert!(
            !contains(bytes, b"Exif"),
            "no EXIF box in the {tier} {format}"
        );
        assert!(
            !contains(bytes, b"xml "),
            "no XMP box in the {tier} {format}"
        );
        assert!(
            !contains(bytes, b"jumb"),
            "no metadata container box in the {tier} {format}"
        );
        assert!(
            !gps_rationals_present(bytes),
            "the GPS rationals must not survive into the {tier} {format}"
        );
    }
}

/// Whether `needle` appears anywhere in `haystack`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Whether the fixture's GPS degrees/minutes/seconds appear as EXIF rationals — a
/// `numerator/denominator` pair per component, in either byte order.
fn gps_rationals_present(bytes: &[u8]) -> bool {
    let rational = |value: u32| -> [Vec<u8>; 2] {
        let mut be = value.to_be_bytes().to_vec();
        be.extend_from_slice(&1u32.to_be_bytes());
        let mut le = value.to_le_bytes().to_vec();
        le.extend_from_slice(&1u32.to_le_bytes());
        [be, le]
    };
    // The seconds component of each coordinate is the most distinctive value; requiring both
    // keeps an incidental byte match from reading as a leak.
    let has = |value: u32| rational(value).iter().any(|n| contains(bytes, n));
    has(GPS_LAT_DMS[2]) && has(GPS_LON_DMS[2])
}

// ── The closed format set ────────────────────────────────────────────────────

/// `mime` and `parse` are inverses over the whole closed set, and nothing outside it parses.
#[test]
fn the_closed_format_set_round_trips_and_admits_nothing_else() {
    for format in [
        DerivativeFormat::Jxl,
        DerivativeFormat::Avif,
        DerivativeFormat::WebP,
        DerivativeFormat::Original,
    ] {
        assert_eq!(DerivativeFormat::parse(format.mime()), Some(format));
        assert!(DerivativeFormat::is_recognized(format.mime()));
    }
    for rejected in [
        "image/future-codec",
        "image/jpeg",
        "image/png",
        "IMAGE/WEBP",
        "original ",
        "",
        "embedding/ocelia-dev/semantic-search",
    ] {
        assert!(
            !DerivativeFormat::is_recognized(rejected),
            "{rejected:?} is outside the closed set"
        );
    }
    // AVIF — through gamut's pure-Rust AV1 encoder — and the sentinel are produced in every
    // build. JXL, the table's committed *master* format, only where `media-linked-codecs` links
    // libjxl; WebP in none, its codec not enabled.
    assert!(DerivativeFormat::Avif.is_encodable());
    assert!(DerivativeFormat::Original.is_encodable());
    assert_eq!(
        DerivativeFormat::Jxl.is_encodable(),
        cfg!(feature = "media-linked-codecs")
    );
    assert!(!DerivativeFormat::WebP.is_encodable());
}

/// Every build makes a preview in each format it encodes, holds it to 3072 px, and takes the original
/// for one that is no larger.
#[test]
fn every_build_makes_a_preview() {
    for (width, formats) in [
        (3073u32, expected_encoded_formats()),
        (3072, vec![DerivativeFormat::Original]),
    ] {
        let frame = gradient(width, 64);
        let result = generate(&frame, &png_bytes(&frame));
        let previews: Vec<_> = result
            .generated
            .iter()
            .filter(|d| d.tier == DerivativeTier::Preview)
            .collect();
        let made: Vec<_> = previews.iter().map(|d| d.format).collect();
        assert_eq!(made, formats, "{width}");
        for preview in previews
            .iter()
            .filter(|d| d.format != DerivativeFormat::Original)
        {
            let probe = rawshift_image::formats::probe_standard_image(&preview.bytes)
                .expect("the preview probes");
            assert_eq!(probe.size.width(), 3072, "{}", preview.format);
        }
    }
}

/// A signed still-role manifest whose `format` is outside the closed set is rejected at
/// verification, and an embedding-role manifest — which writes `embedding/{model_id}/{task}` into
/// the same field — is not caught in the crossfire.
#[test]
fn verification_rejects_an_unrecognised_still_format() {
    let (device, write_tier) = signers();
    let sign = |role: DerivativeRole, format: &str| -> DerivativeManifest {
        DerivativeCore {
            version: DERIVATIVE_MANIFEST_VERSION.into(),
            crypto_suite_id: CRYPTO_SUITE_ID,
            protocol_version: Some(PROTOCOL_VERSION.into()),
            amk_version: Some(AmkVersion(1)),
            source_asset_id: Uuid::from_u128(0xB4),
            role,
            format: format.into(),
            ciphertext_hash: crate::crypto::hash::hash_bytes(b"bytes"),
            nonce_prefix: [9, 8, 7, 6, 5, 4, 3],
            plaintext_size: 1,
            key_commitment: Hash32([0; 32]),
            chunk_root: Hash32([0; 32]),
            generated_by_device: Uuid::from_u128(0xD1),
            generated_by_client: "capsule-core/test".into(),
            model_id: None,
            model_version: None,
            generator: None,
            generated_at: "2026-09-01T00:00:00Z".into(),
            prior_provenance_hash: None,
            unknown: Default::default(),
        }
        .sign(&device, &write_tier)
        .expect("signing")
    };

    assert_eq!(
        verify_derivative_format(&sign(DerivativeRole::Thumbnail, "image/webp")),
        Ok(Some(DerivativeFormat::WebP))
    );
    assert_eq!(
        verify_derivative_format(&sign(DerivativeRole::Preview, "original")),
        Err("original".to_string()),
        "the marker is local"
    );
    assert_eq!(
        verify_derivative_format(&sign(DerivativeRole::Thumbnail, "image/future-codec")),
        Err("image/future-codec".to_string()),
        "an unrecognised still format is a structural rejection"
    );
    assert_eq!(
        verify_derivative_format(&sign(
            DerivativeRole::Embedding,
            "embedding/ocelia-dev/semantic-search"
        )),
        Ok(None),
        "the embedding-role grammar is not this set's business"
    );
}

// ── The LQIP producer ────────────────────────────────────────────────────────

/// A decoded frame is exactly what the unconditional LQIP encoder takes — the reason
/// [`DecodedImage`](super::DecodedImage) carries a [`RgbaImage`] rather than its own buffer
/// type.
#[test]
fn a_decoded_frame_encodes_an_lqip_at_the_committed_width() {
    let frame = gradient(200, 150);
    let decoded = RawshiftDecoder
        .decode(&png_bytes(&frame), "png")
        .expect("decode");
    let lqip = Lqip::encode(
        decoded.width(),
        decoded.height(),
        &decoded.image.rgba,
        decoded.gamut,
    )
    .expect("a decoded frame is a valid LQIP source");
    assert_eq!(lqip.as_bytes().len(), 32, "DEFAULT_TIER is 32 bytes");
    assert_eq!(
        lqip.to_sidecar().format_version,
        crate::lqip::LQIP_FORMAT_V2
    );

    // The placeholder is computed from the full-resolution frame, not from the thumbnail:
    // chromahash averages the frame down itself, so pre-resizing would change the bytes.
    let thumb = downscale_rgba8(&decoded.image, 256);
    let from_thumb = Lqip::encode(thumb.width, thumb.height, &thumb.rgba, decoded.gamut)
        .expect("a downscaled frame also encodes");
    assert_eq!(
        from_thumb.as_bytes().len(),
        32,
        "the tier is fixed regardless of the source size"
    );
}

/// The per-channel accumulator genuinely crosses `u32::MAX`, and the boundary arithmetic is
/// documented for what it is.
///
/// **The accumulator overflow is real and reachable.** Reducing a frame to a cap of 1 sums every
/// sample into one destination pixel, so the running total is `pixels * 255`. At 4200x4200 that
/// is 4.5e9 — past `u32::MAX` (4.29e9) — and a `u32` accumulator would panic in debug and wrap
/// into wrong pixels in release. `downscale_rgba8` is a `pub` entry point, so a cap of 1 is
/// reachable even though the tier table only ever passes 256.
///
/// **The boundary product is defensive, not demonstrated.** `(y + 1) * src_h` reaches
/// `dst_edge * src_edge`, which for the shapes this build actually produces (a 256 px cap) stays
/// far inside 32 bits. It is computed in `u64` anyway because the function is public and its
/// inputs are not bounded by the tier table — but the earlier claim that a 1x300000 frame
/// crossed `u32::MAX` was simply wrong arithmetic (7.7e7, not 7.7e10), and a test asserting a
/// false reason is worse than no test.
#[test]
fn the_downscale_accumulator_survives_crossing_u32_max() {
    // 4200 * 4200 * 255 = 4_501_980_000 > u32::MAX.
    let edge = 4200u32;
    let pixels = u64::from(edge) * u64::from(edge);
    assert!(
        pixels * 255 > u64::from(u32::MAX),
        "the fixture must actually cross the boundary it exists to test"
    );

    let flat = RgbaImage {
        width: edge,
        height: edge,
        rgba: [255, 255, 255, 255].repeat((edge * edge) as usize),
    };
    let single = downscale_rgba8(&flat, 1);
    assert_eq!((single.width, single.height), (1, 1));
    assert_eq!(
        single.rgba,
        vec![255, 255, 255, 255],
        "every sample sums into one pixel, and the mean is still 255"
    );

    // The tall-frame shape, kept because it is the one the tier path can actually meet: a
    // lopsided source reduced to a 256 px long edge.
    let tall = RgbaImage {
        width: 1,
        height: 300_000,
        rgba: [200, 100, 50, 255].repeat(300_000),
    };
    let reduced = downscale_rgba8(&tall, 256);
    assert_eq!((reduced.width, reduced.height), (1, 256));
    assert!(
        reduced
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| *px == [200, 100, 50, 255]),
        "a flat frame survives a 1172x row reduction exactly"
    );
}

/// A sealer that refuses is a **workspace** fault and must be distinguishable at the type level
/// from a codec that refuses, because the import path propagates one and degrades on the other.
///
/// This is the `F1` contract: `MediaError::Sign` is its own variant precisely so
/// `prepare_still` can tell "this asset has no thumbnail" from "this workspace cannot author a
/// signed record", instead of string-matching both into one `LifecycleError::Io`.
#[test]
fn a_signing_fault_is_its_own_variant_not_an_encode_failure() {
    struct RefusingSealer;
    impl DerivativeSealer for RefusingSealer {
        fn seal(&self, _plaintext: &[u8]) -> Result<SealedDerivative, MediaError> {
            Err(MediaError::Sign {
                detail: "the hardware signer refused".into(),
            })
        }
    }

    let frame = gradient(512, 384);
    let original = png_bytes(&frame);
    let (device, write_tier) = signers();
    let decoded = RawshiftDecoder.decode(&original, "png").expect("decode");

    let error = generate_still_derivatives(
        &decoded,
        DerivativeTier::GENERATED,
        &context(
            &device,
            &write_tier,
            &RefusingSealer,
            &no_prior_heads(),
            Uuid::from_u128(0xB8),
        ),
    )
    .expect_err("a refusing sealer fails generation");
    assert!(
        matches!(error, MediaError::Sign { .. }),
        "a signing/sealing refusal keeps its own identity all the way out: {error:?}"
    );
}

/// **A role's chain continues across generations.** A second run over an asset that already has
/// a thumbnail extends that role's chain rather than starting a parallel one.
///
/// This is what makes derivative provenance append-only *in time* rather than merely within one
/// call, and it is the property a `#437` backfill depends on: adding the AVIF variant to an
/// asset that already has JXL must not fork the record. A forked chain is not something a later
/// run can repair, so it is asserted before the backfill exists.
#[test]
fn a_roles_chain_continues_across_generation_runs() {
    let frame = gradient(512, 384);
    let original = png_bytes(&frame);
    let (device, write_tier) = signers();
    let asset_id = Uuid::from_u128(0xB7);
    let seal = sealer(asset_id);
    let decoded = RawshiftDecoder.decode(&original, "png").expect("decode");

    // First generation: the role's chain starts.
    let first = generate_still_derivatives(
        &decoded,
        DerivativeTier::GENERATED,
        &context(&device, &write_tier, &seal, &no_prior_heads(), asset_id),
    )
    .expect("first run");
    let head = &first.generated[0].manifest;
    assert!(
        head.core.prior_provenance_hash.is_none(),
        "the first manifest of a role starts that role's chain"
    );

    // What a reader would compute from the persisted bundle.
    let link = crate::crypto::hash::hash_bytes(
        &crate::cbor::to_canonical_vec(head).expect("canonical CBOR"),
    );
    let mut heads = HashMap::new();
    heads.insert(DerivativeRole::Thumbnail, link);

    // Second generation, handed that head.
    let second = generate_still_derivatives(
        &decoded,
        DerivativeTier::GENERATED,
        &context(&device, &write_tier, &seal, &heads, asset_id),
    )
    .expect("second run");
    assert_eq!(
        second.generated[0].manifest.core.prior_provenance_hash,
        Some(link),
        "the second run extends the chain instead of forking it"
    );

    // A role with no recorded head still starts cleanly — the map is a lookup, not a gate.
    let preview = generate_still_derivatives(
        &decoded,
        &[DerivativeTier::Preview],
        &context(&device, &write_tier, &seal, &heads, asset_id),
    )
    .expect("preview run");
    assert!(
        preview.generated[0]
            .manifest
            .core
            .prior_provenance_hash
            .is_none(),
        "a role the map does not mention starts its own chain"
    );
}

/// A **panicking sealer/encoder** is caught at the same boundary a panicking decoder is, so one
/// bad frame cannot abort a 20,000-photo import part way through.
///
/// The decode guard was never the whole story: `chromahash` and the JXL encoder are both pre-1.0
/// too, and they run *after* the decoder on the same untrusted pixels. This mirrors
/// [`HostileDecoder`] on the encode side.
#[test]
fn a_panicking_encoder_is_caught_like_a_panicking_decoder() {
    struct PanickingSealer;
    impl DerivativeSealer for PanickingSealer {
        fn seal(&self, _plaintext: &[u8]) -> Result<SealedDerivative, MediaError> {
            panic!("a pre-1.0 codec panicking on a frame the decoder accepted");
        }
    }

    let frame = gradient(512, 384);
    let original = png_bytes(&frame);
    let (device, write_tier) = signers();
    let decoded = RawshiftDecoder.decode(&original, "png").expect("decode");

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let caught = super::guarded("derivatives", || {
        generate_still_derivatives(
            &decoded,
            DerivativeTier::GENERATED,
            &context(
                &device,
                &write_tier,
                &PanickingSealer,
                &no_prior_heads(),
                Uuid::from_u128(0xB9),
            ),
        )
    });
    std::panic::set_hook(previous);

    assert!(
        matches!(caught, Err(MediaError::DecoderPanic)),
        "an unwind from anywhere in generation becomes a reported error, never an abort"
    );
}

// ── The generator ────────────────────────────────────────────────────────────

/// Smooth ground with hard edges and fine texture, so that a change of quality shows.
fn textured(width: u32, height: u32) -> RgbaImage {
    let mut frame = gradient(width, height);
    for (i, px) in frame.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (i as u32 % width, i as u32 / width);
        if x / 40 % 2 == y / 40 % 2 {
            px[0] = px[0].wrapping_add((x * 7 + y * 13) as u8);
            px[1] ^= (x * y) as u8 & 0x3F;
        }
    }
    frame
}

/// What each row of settings comes out as from one frame, which for the capped preview is a wider
/// one. A difference means that the code or the settings changed: raise [`STILL_GENERATOR_VERSION`],
/// or give the pair its next row of parameters, and record the new values here.
///
/// AVIF comes from integer code, so its bytes are compared. libjxl picks its code by the processor,
/// so a JXL is held to its length within one part in a hundred and to its picture's average within
/// one level.
#[test]
fn each_derivative_is_its_golden() {
    let golden = |tier, format, params| match (STILL_GENERATOR_VERSION, tier, format, params) {
        (3, DerivativeTier::Thumbnail, DerivativeFormat::Avif, 1) => (
            14_936,
            "1547051d3f77b21792844bb545d83c1ea6fb1d827bce98fab6d00186dd8e9d0f",
            0,
        ),
        (3, DerivativeTier::Preview, DerivativeFormat::Avif, 1) => (
            273_038,
            "965fe8176ced2519be7fc94432f550e52f31386ac216347d9fd2e4ee9016ad4f",
            0,
        ),
        (3, DerivativeTier::Thumbnail, DerivativeFormat::Jxl, 1) => (3_243, "", 15_942),
        (3, DerivativeTier::Preview, DerivativeFormat::Jxl, 2) => (113_785, "", 15_925),
        other => panic!("{other:?} has no golden: record one"),
    };
    let mean = |image: &RgbaImage| {
        let sum: u64 = image.rgba.iter().map(|v| u64::from(*v)).sum();
        (sum * 100 / image.rgba.len() as u64) as i64
    };
    let mut changed = Vec::new();
    let mut check_avif = |tier, params, bytes: &[u8]| {
        let (len, digest, _) = golden(tier, DerivativeFormat::Avif, params);
        let address = crate::crypto::hash::hash_bytes(bytes).to_hex();
        if (bytes.len(), address.as_str()) != (len, digest) {
            let found = bytes.len();
            changed.push(format!("{tier} avif {params}: {found} bytes, {address}"));
        }
    };

    // Each tier from the frame its values were recorded from.
    let mut made = Vec::new();
    for (tier, width) in [
        (DerivativeTier::Thumbnail, 320),
        (DerivativeTier::Preview, 3200),
    ] {
        let frame = textured(width, 200);
        let mut tiers = generate(&frame, &png_bytes(&frame)).generated;
        tiers.retain(|it| it.tier == tier);
        let formats: Vec<_> = tiers.iter().map(|it| it.format).collect();
        assert_eq!(formats, expected_encoded_formats(), "{tier}");
        made.extend(tiers);
    }
    let mut pictures = Vec::new();
    for derivative in &made {
        let (tier, format) = (derivative.tier, derivative.format);
        let core = &derivative.manifest.core;
        let generator = core.generator.expect("it names its generator");
        assert_eq!(Some(generator), still_generator(tier, format));
        assert_eq!(still_standing(core), Some(GeneratorStanding::Current));
        if format == DerivativeFormat::Avif {
            check_avif(tier, generator.params, &derivative.bytes);
            continue;
        }
        let (len, _, average) = golden(tier, format, generator.params);
        let found = derivative.bytes.len();
        let picture = RawshiftDecoder
            .decode(&derivative.bytes, "jxl")
            .expect("our own JXL decodes");
        let seen = mean(&picture.image);
        if found.abs_diff(len) * 100 > len || (seen - average).abs() > 100 {
            pictures.push(format!("{tier} {format}: {found} bytes, average {seen}"));
        }
    }
    changed.extend(pictures);
    assert!(changed.is_empty(), "the output changed: {changed:#?}");
}

/// Earlier builds made previews at the source's resolution. They show more than one made now, so
/// they are never offered for replacement, whichever of a format's rows has the higher number.
#[test]
fn a_preview_at_full_resolution_is_never_outdated_by_a_capped_one() {
    let wide = gradient(3200, 64);
    let made = generate(&wide, &png_bytes(&wide));
    let previews = made
        .generated
        .iter()
        .filter(|it| it.tier == DerivativeTier::Preview);
    let mut formats = Vec::new();
    for preview in previews {
        let (capped, source_size) = match preview.format {
            DerivativeFormat::Jxl => (2, 1),
            DerivativeFormat::Avif => (1, 2),
            other => panic!("no preview is made as {other}"),
        };
        let mut core = preview.manifest.core.clone();
        let own = core.generator.expect("it names its generator");
        assert_eq!(own.params, capped, "{}", preview.format);
        core.generator = Some(Generator {
            params: source_size,
            ..own
        });
        let standing = still_standing(&core);
        assert_eq!(
            standing,
            Some(GeneratorStanding::Unknown),
            "{}",
            preview.format
        );
        formats.push(preview.format);
    }
    assert_eq!(formats, expected_encoded_formats());
}

#[test]
fn a_generator_is_outdated_only_when_this_build_lists_it() {
    let made = generate(&gradient(300, 300), &png_bytes(&gradient(300, 300)));
    let mut core = made.generated[0].manifest.core.clone();
    let current = core
        .generator
        .expect("a generated derivative names its generator");
    let mut standing = |generator| {
        core.generator = generator;
        still_standing(&core)
    };
    assert_eq!(standing(None), Some(GeneratorStanding::Outdated));
    for newer in [
        Generator {
            version: current.version + 1,
            ..current
        },
        Generator {
            params: current.params + 1,
            ..current
        },
        Generator {
            version: 0,
            ..current
        },
        Generator {
            family: GeneratorFamily::Video,
            ..current
        },
    ] {
        assert_eq!(
            standing(Some(newer)),
            Some(GeneratorStanding::Unknown),
            "{newer:?}"
        );
    }

    core.generator = Some(current);
    core.format = DerivativeFormat::Original.mime().into();
    assert_eq!(still_standing(&core), None);
    core.role = DerivativeRole::Embedding;
    assert_eq!(still_standing(&core), None);
}

/// AVIF alone may go to a decoder that is not Rust code, and only where the build asks for it, so it
/// alone is kept from a stranger's file.
#[test]
fn only_avif_needs_the_platforms_decoder() {
    for format in ALL_STILL_FORMATS {
        assert_eq!(
            format.needs_platform_decoder(),
            format == StillFormat::Avif && cfg!(feature = "media-avif-decode"),
            "{format}"
        );
    }
}

/// What the thumbnail and the preview of a 24 megapixel photo cost, and what the preview would at the
/// source's resolution, printed and never asserted: a machine under load is no judge. The three take
/// turns, so that a change in load falls on each. The frame is noisy on purpose, so an idle flat one
/// does not flatter the encoder.
///
/// ```sh
/// cargo test --release -p capsule-core --lib -- --ignored --nocapture measures_an_avif_preview
/// ```
#[test]
#[ignore = "a measurement, run by hand"]
fn measures_an_avif_preview() {
    let mut frame = gradient(6000, 4000);
    let mut state = 0x9E37_79B9_u32;
    for sample in &mut frame.rgba {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *sample = sample.saturating_add((state >> 29) as u8);
    }
    let decoded = RawshiftDecoder
        .decode(&jpeg_bytes(&frame, None), "jpg")
        .expect("the source decodes");
    let encode_all = |frame: &RgbaImage, tier| -> usize {
        expected_encoded_formats()
            .into_iter()
            .map(|format| encode(frame, format, tier).expect("encodes").len())
            .sum()
    };
    let capped = |tier: DerivativeTier| {
        let cap = tier.max_long_edge().expect("the tier has a cap");
        encode_all(&downscale_rgba8(&decoded.image, cap), tier)
    };
    let cases: [(&str, &dyn Fn() -> usize); 3] = [
        ("thumbnail", &|| capped(DerivativeTier::Thumbnail)),
        ("preview", &|| capped(DerivativeTier::Preview)),
        ("preview at source size", &|| {
            encode_all(&decoded.image, DerivativeTier::Preview)
        }),
    ];
    let mut times = [const { Vec::new() }; 3];
    let mut bytes = [0; 3];
    for _ in 0..20 {
        for (at, (_, run)) in cases.iter().enumerate() {
            let started = std::time::Instant::now();
            bytes[at] = run();
            times[at].push(started.elapsed());
        }
    }
    for (at, (name, _)) in cases.iter().enumerate() {
        let times = &mut times[at];
        times.sort_unstable();
        println!(
            "{name}: fastest {:?}, median {:?}, p95 {:?}, slowest {:?}, {} bytes",
            times[0], times[10], times[18], times[19], bytes[at]
        );
    }
}
