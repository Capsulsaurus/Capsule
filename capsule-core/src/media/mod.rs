//! Still-image decode, orientation, metadata normalisation and derivative generation — the
//! Capsule-side owner of the media pipeline.
//!
//! SSoT: [Thumbnails and Previews](https://docs/design/thumbnails/).
//!
//! # Boundaries
//!
//! Rawshift and gamut own codecs; this module owns everything Capsule decides. Concretely,
//! [`rawshift-image`] performs format sniffing and pixel decode, and the gamut crates under it the
//! byte encode, while this module owns:
//!
//! - **the closed format sets** — [`StillFormat`] (what Capsule
//!   models as a still) and [`DerivativeFormat`](crate::derivative_format::DerivativeFormat) (what a signed
//!   `DerivativeManifest.format` may say);
//! - **the pixel budget and the panic guard**, because a third-party pre-1.0 decoder is fed
//!   untrusted bytes on the import path;
//! - **tier sizing and the downscale**, because `rawshift-image` has no resize and because a
//!   derivative's bytes are signed, so the resample must be deterministic;
//! - **the metadata strip**: no encoder here is given the source's EXIF, which may hold a GPS fix.
//!
//! Every path above is reached through the re-exports below, and the doc links name them by
//! their full `crate::media::…` path deliberately. A bare ``[`StillFormat`]`` here does **not**
//! resolve under the `doc-check-rust` gate (`cargo doc --no-deps`, `-D warnings`) even though
//! the type is re-exported a few lines down — while it *does* resolve when the same command is
//! given `--document-private-items`, which is why the failure only appeared in CI. Rather than
//! guess at which of rustdoc's resolution rules produces that asymmetry, these links use the
//! path that resolves under both.
//!
//! LQIP is *not* here: it lives in the unconditional [`crate::lqip`] module so the import
//! pipeline, the app FFI and `capsule-wasm` share one implementation. This
//! module produces the pixels [`crate::lqip::Lqip::encode`] consumes.
//!
//! # What this build can and cannot do
//!
//! Every gap is a typed
//! [`UnsupportedFormat`](crate::media::MediaError::UnsupportedFormat) or a recorded per-format
//! deferral — never a silent absence, and never a panic.
//!
//! **Decode** covers JPEG, PNG, WebP, JXL, TIFF, GIF, Netpbm and AVIF, and the RAW families ARW,
//! CR2, CR3, CRW, DNG, NEF and RAF through `rawshift-image`'s RAW pipeline rather than its standard-image one
//! (see `media::decode`). All of it is pure Rust and in every build. A variant upstream has no
//! decoder for, such as an AVIF with film grain or a high-efficiency NEF, defers like a missing
//! codec. The opt-in `media-avif-decode` feature, which the CLI enables, offers an AVIF to a
//! hardware decoder first where the host has one (VAAPI on Linux today).
//!
//! **Encode** writes both derivative tiers as JPEG through gamut's pure-Rust encoder, in every build.
//! The opt-in `media-linked-codecs` feature, which the CLI enables and the mobile FFI does not, adds
//! JPEG XL (libjxl) to what an export can be written as.
//!
//! **Embedded previews** ([`extract_embedded_preview`])
//! are read through `RawFile::thumbnail`, under the same IFD walk and pixel budget, from every RAW
//! family whose preview upstream finds, and never developed, uploaded or signed. They are a stand-in on
//! the render ladder until an encoded tier exists, not a derivative.
//!
//! HEIC sniffs correctly, and [`RawshiftDecoder`] refuses to decode it in every build: Capsule links
//! no HEVC decoder. With the opt-in `media-heic-decode`, which the two Linux programs enable, the
//! `*_heic_*` functions read one through a decoder the user's own system has, in a process of its
//! own.
//!
//! [`rawshift-image`]: https://docs.rs/rawshift-image

mod canon;
mod decode;
mod derivative;
mod detect;
mod error;
mod jpeg_end;
mod rendition;
mod resize;
mod srgb;
mod tiff_bounds;
// `native`-gated for its caller, as `guarded` below is, and because `rawshift-video` is a dependency
// of `native` alone.
#[cfg(feature = "native")]
pub mod video;
// `native`-gated for its caller too: it judges the files of an import, and `import` is `native`.
#[cfg(feature = "native")]
pub mod whole;

// `native`-gated because `lifecycle` is its only caller and `lifecycle` is `native`-gated: a
// `--features media` build without `native` (which the aarch64 cross-check uses, to isolate the
// codecs from SQLite's C build) would otherwise carry an unused re-export.
#[cfg(feature = "native")]
pub use self::decode::guarded;
#[cfg(feature = "media-heic-decode")]
pub use self::decode::heic::{
    HeicDecoders, HeicRefusal, heic_decoders, heic_still, probe_heic, read_heic_pixels,
};
pub use self::decode::{
    DecodedFrame, DecodedImage, Decoder, EmbeddedPreview, MediaMetadata, RawshiftDecoder,
    decode_embedded_preview, decode_frame, decode_guarded, extract_embedded_preview,
};
pub use self::derivative::{
    DerivativeContext, DerivativeSealer, DerivativeTier, EncodedStill, GeneratedDerivative,
    GeneratorStanding, STILL_GENERATOR_VERSION, SealedDerivative, StillDerivatives, StillVariant,
    encode_still_derivatives, generate_still_derivatives, provisional_thumbnail,
    sign_still_derivatives, still_generator, still_standing, still_variants,
};
pub use self::detect::{MAX_DECODE_PIXELS, MAX_RAW_PIXELS, SUPPORTED_STILL_FORMATS, StillFormat};
pub use self::error::{FormatOp, MediaError};
pub use self::jpeg_end::jpeg_picture_end;
pub use self::rendition::{RenditionFormat, RenditionSize, render_still};
pub use self::resize::{capped_dimensions, downscale_rgba8};
// `DerivativeFormat` and `verify_derivative_format` are deliberately *not* re-exported here: they are
// owned by the unconditional `crate::derivative_format`, because the crates that receive a
// manifest build without this feature, and that module is their one public path.

#[cfg(test)]
mod tests;
