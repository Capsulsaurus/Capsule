//! Capsule's closed still-format set, its magic-byte table, and the codec-coverage predicate.
//!
//! # Why Capsule sniffs rather than delegating
//!
//! `rawshift-image` ships `detect_standard_format`, and Capsule deliberately does not use it as
//! the primary table. Its `heic | heis | hevc | hevx` arm is `#[cfg(feature = "heic-decode")]`,
//! so a build without the HEIC codec cannot *recognise* an Apple HEIC either — its major brand
//! is `heic`. That would make the typed refusal for exactly the formats this build cannot decode
//! depend on whether it can decode them: a HEIC would arrive as "not a still image" instead of
//! "a still image with no codec here", which is the difference between a reportable,
//! backfillable gap and an apparent non-image. Capsule's reference library is HEIC end to end,
//! so that distinction is the whole point of this module.
//!
//! The one question it does put to `detect_standard_format` is which codec a file of the generic
//! HEIF brand `mif1` holds, which the file's other brands answer.
//!
//! The two tables are held together by a test rather than by hope:
//! `capsule-core`'s `still_format_agrees_with_rawshift_detection` asserts that for every format
//! both sides define unconditionally, Capsule's sniff and `detect_standard_format` name the same
//! thing.
//!
//! # Bytes first, extension second
//!
//! Detection is by header, so a `.jpg` that is really a HEIC is classified as HEIC. The
//! extension is consulted in exactly two places, both of them cases a header genuinely cannot
//! settle:
//!
//! 1. **RAW refinement.** ARW, CR2, DNG and NEF are TIFF containers and CR3 is ISO-BMFF; their
//!    headers are their container's, so only the extension distinguishes a Sony ARW from a
//!    scanner's TIFF. A misrefinement costs a deferral, never wrong pixels: the RAW families
//!    decode through `rawshift-image`'s RAW reader, which identifies the file again from its
//!    own header and IFD0 (`DNGVersion`, then `Make`) and refuses one it cannot place as an
//!    unsupported variant.
//! 2. **Fallback.** When the header sniffs to nothing at all.

use std::fmt;

use rawshift_image::formats::{StandardFormat, detect_standard_format};

/// The decode budget of a photo that is no RAW, in pixels, refused **before** the decoder allocates.
///
/// Phones write 200 megapixels, so a 64-bit desktop takes 256, which leaves room for a panorama and
/// stays below the 2^28 of the codecs' own default. A 200-megapixel JPEG peaks at 7 bytes a pixel,
/// 1.4 GB, and a HEIC at 16, in the process that reads it. `capsule-library`'s decoder reads one such
/// picture at a time.
///
/// A phone and a 32-bit build take 128, because that peak is an end by the system there and not an
/// error.
pub const MAX_DECODE_PIXELS: u64 = if cfg!(all(
    target_pointer_width = "64",
    not(any(target_os = "android", target_os = "ios"))
)) {
    256_000_000
} else {
    MAX_RAW_PIXELS
};

/// The decode budget of a RAW, in pixels, on every device. Developing one takes about twice the memory
/// of a JPEG and has no turn of its own, and 128 megapixels are a quarter more than the 102 of the
/// largest sensor in a camera to date.
pub const MAX_RAW_PIXELS: u64 = 128_000_000;

/// The closed set of still-image formats Capsule models.
///
/// Closed on purpose: a still Capsule cannot name is not a still it silently ignores, it is a
/// [`MediaError::NotAStillImage`](super::MediaError::NotAStillImage). Membership here says
/// "Capsule knows this is a photo"; [`is_decodable`](Self::is_decodable) says whether *this
/// build* can read its pixels. The two are deliberately separate — that gap is what
/// `DerivativeStatus::DeferredNoCodec` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StillFormat {
    /// JPEG / JFIF. Decoded by `gamut-jpeg`.
    Jpeg,
    /// PNG. Decoded by `gamut-png`; alpha is flattened at the decode boundary.
    Png,
    /// WebP. Decoded by `gamut-webp`; alpha is flattened at the decode boundary.
    WebP,
    /// JPEG XL. Decoded by `gamut-jxl` (jxl-rs). Encode needs C++ libjxl (`media-linked-codecs`).
    Jxl,
    /// TIFF. Decoded by `gamut-tiff`. Also the container of most RAW families.
    Tiff,
    /// GIF. Decoded by `gif`; the first frame only.
    Gif,
    /// Netpbm (P5/P6/P7/PFM). Decoded by `zune-ppm`.
    Ppm,
    /// AVIF. Decoded by `gamut-avif`, its AV1 codestream in software. A codestream that uses a tool
    /// the software decoder lacks (film grain, intra block copy) defers as an unsupported variant.
    /// The opt-in `media-avif-decode` feature offers it to the host's hardware decoder first.
    Avif,
    /// HEIC / HEIF. Recognised, and never decoded by Capsule's own code, which links no HEVC
    /// decoder. The two Linux programs hand it to one of the user's system, in a process of its own
    /// (`media-heic-decode`, issue #2113).
    Heic,
    /// Sony ARW. Decoded by `rawshift-image`'s RAW pipeline, uncompressed or in Sony's lossless or
    /// lossy compression. Any other variant defers as unsupported.
    Arw,
    /// Canon CR2. Decoded like an ARW; the reduced sRAW and mRAW sizes defer.
    Cr2,
    /// Canon CR3. Decoded like an ARW, lossless RAW or lossy C-RAW; a RAW burst defers.
    Cr3,
    /// Canon CRW, the CIFF files before CR2. Decoded like an ARW; a sensor with filters in
    /// complementary colours defers, and so does a raw dump of CHDK, which shares the extension.
    Crw,
    /// Adobe DNG (including Apple ProRAW). Decoded by `rawshift-image`'s RAW pipeline where the raw
    /// IFD is uncompressed, Deflate, lossless JPEG or JPEG XL (ProRAW).
    Dng,
    /// Nikon NEF. Decoded like an ARW, uncompressed or in Nikon's lossless or lossy compression;
    /// high efficiency defers.
    Nef,
    /// Fujifilm RAF. Decoded like an ARW, Bayer or X-Trans; compressed Bayer defers.
    Raf,
}

/// Every format this build can read pixels out of — the codec-coverage table, in one place.
///
/// Logged verbatim on a deferral so the gap is legible in the field rather than only in a doc.
/// Every one is pure Rust, so the table is the same in every `media` build. HEIC is not in it: only
/// a decoder of the user's system reads one. The table a reader sees is in Thumbnails, and a test holds it to this one.
pub const SUPPORTED_STILL_FORMATS: &[StillFormat] = &[
    StillFormat::Jpeg,
    StillFormat::Png,
    StillFormat::WebP,
    StillFormat::Jxl,
    StillFormat::Tiff,
    StillFormat::Gif,
    StillFormat::Ppm,
    StillFormat::Avif,
    StillFormat::Arw,
    StillFormat::Cr2,
    StillFormat::Cr3,
    StillFormat::Crw,
    StillFormat::Dng,
    StillFormat::Nef,
    StillFormat::Raf,
];

/// The RAW families, all of which decode.
const RAW_FORMATS: &[StillFormat] = &[
    StillFormat::Arw,
    StillFormat::Cr2,
    StillFormat::Cr3,
    StillFormat::Crw,
    StillFormat::Dng,
    StillFormat::Nef,
    StillFormat::Raf,
];

impl StillFormat {
    /// Whether *this build* can read pixels out of the format — the single codec-coverage
    /// predicate, and the gate the decode path checks before touching a decoder.
    pub fn is_decodable(self) -> bool {
        SUPPORTED_STILL_FORMATS.contains(&self)
    }

    /// Whether its pixels are read by the platform's own decoder and not by Rust code. A file from
    /// somebody outside the account is not given to one: a hostile file is what such decoders
    /// break on. A HEIC is read by no other; an AVIF is offered to one by the `media-avif-decode`
    /// feature.
    pub const fn needs_platform_decoder(self) -> bool {
        matches!(self, Self::Heic)
            || (cfg!(feature = "media-avif-decode") && matches!(self, Self::Avif))
    }

    /// Whether the format is one of the RAW families, which decode through `rawshift-image`'s RAW
    /// pipeline rather than its standard-image one. Most are a TIFF, so the extension is what names
    /// the family.
    pub fn is_raw(self) -> bool {
        RAW_FORMATS.contains(&self)
    }

    /// The canonical media type — what the sidecar's `content_type` carries when detection
    /// succeeded.
    pub const fn mime(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
            Self::WebP => "image/webp",
            Self::Jxl => "image/jxl",
            Self::Tiff => "image/tiff",
            Self::Gif => "image/gif",
            Self::Ppm => "image/x-portable-anymap",
            Self::Avif => "image/avif",
            Self::Heic => "image/heic",
            Self::Arw => "image/x-sony-arw",
            Self::Cr2 => "image/x-canon-cr2",
            Self::Cr3 => "image/x-canon-cr3",
            Self::Crw => "image/x-canon-crw",
            Self::Dng => "image/x-adobe-dng",
            Self::Nef => "image/x-nikon-nef",
            Self::Raf => "image/x-fuji-raf",
        }
    }

    /// The lowercase extension table — the *fallback*, used only where a header cannot settle
    /// the question (see the module docs).
    pub(crate) const EXTENSIONS: [(&str, Self); 27] = [
        ("jpg", Self::Jpeg),
        ("jpeg", Self::Jpeg),
        ("jpe", Self::Jpeg),
        ("jfif", Self::Jpeg),
        ("png", Self::Png),
        ("webp", Self::WebP),
        ("jxl", Self::Jxl),
        ("tif", Self::Tiff),
        ("tiff", Self::Tiff),
        ("gif", Self::Gif),
        ("ppm", Self::Ppm),
        ("pgm", Self::Ppm),
        ("pnm", Self::Ppm),
        ("pfm", Self::Ppm),
        ("avif", Self::Avif),
        ("avifs", Self::Avif),
        ("heic", Self::Heic),
        ("heif", Self::Heic),
        ("hif", Self::Heic),
        ("arw", Self::Arw),
        ("cr2", Self::Cr2),
        ("cr3", Self::Cr3),
        ("crw", Self::Crw),
        ("dng", Self::Dng),
        ("nef", Self::Nef),
        ("nrw", Self::Nef),
        ("raf", Self::Raf),
    ];

    /// The format the extension table gives `ext`, which arrives lowercased.
    pub fn from_extension(ext: &str) -> Option<Self> {
        let known = Self::EXTENSIONS.iter().find(|(known, _)| *known == ext);
        known.map(|(_, format)| *format)
    }

    /// Sniff the format from the file header alone.
    ///
    /// `None` means "no still image Capsule models starts like this" — a video, an SVG, an XMP
    /// sidecar, or noise. A RAW file sniffs to its *container* here ([`Tiff`](Self::Tiff), or
    /// `None` for CR3's unrecognised `ftyp` brand); [`detect`](Self::detect) is what refines it.
    ///
    /// Each signature carries **its own** length requirement rather than sharing one floor: a
    /// Netpbm header is eleven bytes and a JPEG's SOI three, so a blanket minimum would report
    /// a perfectly well-formed short file as "not an image".
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let at = |start: usize, needle: &[u8]| -> bool {
            bytes
                .get(start..start + needle.len())
                .is_some_and(|window| window == needle)
        };

        if at(0, b"GIF87a") || at(0, b"GIF89a") {
            return Some(Self::Gif);
        }
        if at(0, b"\xFF\xD8\xFF") {
            return Some(Self::Jpeg);
        }
        if at(0, b"\x89PNG\r\n\x1a\n") {
            return Some(Self::Png);
        }
        if at(0, b"RIFF") && at(8, b"WEBP") {
            return Some(Self::WebP);
        }
        // Bare JXL codestream, then the ISO-BMFF-wrapped form.
        if at(0, b"\xFF\x0A") {
            return Some(Self::Jxl);
        }
        if at(4, b"JXL ") {
            return Some(Self::Jxl);
        }
        if at(0, b"II\x2A\x00") || at(0, b"MM\x00\x2A") {
            return Some(Self::Tiff);
        }
        if at(4, b"ftyp")
            && let Some(brand) = bytes.get(8..12)
        {
            return Self::from_isobmff_brand(brand, bytes);
        }
        // Netpbm: 'P' + a binary version + whitespace. P1-P4 are excluded because the
        // `zune-ppm` backend does not decode them, matching `rawshift-image`.
        if let Some(&[b'P', version, space]) = bytes.get(..3)
            && matches!(version, b'5' | b'6' | b'7' | b'F' | b'f')
            && space.is_ascii_whitespace()
        {
            return Some(Self::Ppm);
        }
        None
    }

    /// The ISO-BMFF `ftyp` brand table.
    ///
    /// `mif1` is the generic HEIF brand, which both HEIC and AVIF writers put first, so
    /// `rawshift-image` reads the compatible brands to say which one a file is. Calling an AVIF a
    /// HEIC would refuse a file that decodes.
    fn from_isobmff_brand(brand: &[u8], bytes: &[u8]) -> Option<Self> {
        Some(match brand {
            b"avif" | b"avis" => Self::Avif,
            b"mif1" if detect_standard_format(bytes) == Some(StandardFormat::Avif) => Self::Avif,
            b"heic" | b"heix" | b"heis" | b"hevc" | b"hevx" | b"mif1" | b"msf1" => Self::Heic,
            b"crx " => Self::Cr3,
            _ => return None,
        })
    }

    /// Identify a still: header first, extension only where a header cannot settle it.
    ///
    /// `ext` is the source file's lowercase extension without the dot (`""` when it has none).
    /// The two extension-consulting cases are documented on the module.
    pub fn detect(bytes: &[u8], ext: &str) -> Option<Self> {
        match Self::from_bytes(bytes) {
            // A TIFF header is also every TIFF-based RAW's header. Refine on the extension, and
            // only ever *into* a RAW family — a `.tif` stays TIFF.
            Some(Self::Tiff) => match Self::from_extension(ext) {
                Some(raw) if raw.is_raw() => Some(raw),
                _ => Some(Self::Tiff),
            },
            Some(format) => Some(format),
            None => Self::from_extension(ext),
        }
    }
}

impl fmt::Display for StillFormat {
    /// The format's media type — what a log line and an error message both want.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.mime())
    }
}
