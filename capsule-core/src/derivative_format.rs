//! The closed set of committed derivative formats, and the structural check over it.
//!
//! SSoT: [Thumbnails and Previews](https://docs/design/thumbnails/) — the tier table's format
//! column *is* this enum, and "every receiver (and every federated peer) compares
//! `DerivativeManifest.format` against this list" is
//! [`verify_derivative_format`].
//!
//! # Why this is at the crate root and not in `capsule_core::media`
//!
//! It was in `media` first, and that was a placement mistake rather than a constraint. `media`
//! is behind the `media` feature that `native` implies, so `capsule-server` and `capsule-wasm`
//! — both `default-features = false` — cannot link it. Those are exactly the two crates that
//! *receive* a manifest they did not author, which is where a structural rejection has to run.
//! A closed set only a producer can evaluate is not a closed set.
//!
//! So it lives here, beside nothing and depending on nothing but
//! [`crate::crypto::provenance`], which is itself unconditional for the same reason. This module
//! is the one public path to both names: `media` does not re-export them.
//!
//! This mirrors [`crate::lqip`]: a contract every surface needs cannot live inside a
//! feature-gated stack, however natural the stack looks as a home.

use std::fmt;

use crate::crypto::provenance::{DerivativeManifest, DerivativeRole};

/// The closed set of committed derivative formats: the tier table's format column, and what a video
/// preview is made of.
///
/// The wire value is [`mime`](Self::mime), carried in `DerivativeManifest.format`. A value
/// outside this set is a structural rejection, never a "future format to ignore".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DerivativeFormat {
    /// **JPEG** — the one format a still tier is made in ([`STILL_MADE`](Self::STILL_MADE)). Every
    /// client shows it without a decoder of its own.
    Jpeg,
    /// **JPEG XL** — read, and made by no build. An earlier build with `media-linked-codecs` made it.
    Jxl,
    /// **AVIF** — read, and made by no build. Every earlier build made it.
    Avif,
    /// **WebP** — read, and never made by any build.
    WebP,
    /// **MP4** — a whole video preview in one blob. No build writes one yet.
    Mp4,
    /// A **segment index** — a video preview cut into segments, listing each one's address. No build
    /// writes one yet.
    SegmentIndex,
    /// One **segment** of such a preview. Its index names it, so it is what a blob declares and
    /// never what a manifest does. No build writes one yet.
    Segment,
    /// The recognised `format = "original"` sentinel: the tier **references** the original asset
    /// rather than generating a redundant derivative, because the source is not larger than the
    /// tier's cap and every client shows its format ([`original_satisfies`]). **Distinct from an
    /// absent derivative** — this is an explicit, signed marker, where absence means "rebuildable
    /// from the original".
    ///
    /// A sentinel derivative carries **no bytes of its own** (`media::GeneratedDerivative::bytes`
    /// is empty). "References" is the operative word in the contract: the signed manifest's
    /// `ciphertext_hash` content-addresses the original, which the holder already has, so
    /// copying the bytes under a thumbnail's name would duplicate a file sitting two directories
    /// up *and* re-expose the original's EXIF — GPS included — as a derivative blob, where a
    /// re-encoded thumbnail is metadata-free by construction.
    Original,
}

impl DerivativeFormat {
    /// The one format a still tier is made in. Provisional: issue #1395 settles it.
    pub const STILL_MADE: Self = Self::Jpeg;

    /// Every format a still tier can be found in, in the order to look for one: what is made now,
    /// then the rest of the closed set.
    pub const STILL_DELIVERY_ORDER: [Self; 4] =
        [Self::STILL_MADE, Self::Jxl, Self::Avif, Self::WebP];

    /// The exact wire string for `DerivativeManifest.format`.
    pub const fn mime(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Jxl => "image/jxl",
            Self::Avif => "image/avif",
            Self::WebP => "image/webp",
            Self::Mp4 => "video/mp4",
            Self::SegmentIndex => "application/vnd.capsule.segments",
            Self::Segment => "video/iso.segment",
            Self::Original => "original",
        }
    }

    /// The on-disk file extension for a persisted derivative of this format. `Original` has
    /// none of its own — it reuses the source asset's.
    pub const fn extension(self) -> Option<&'static str> {
        match self {
            Self::Jpeg => Some("jpg"),
            Self::Jxl => Some("jxl"),
            Self::Avif => Some("avif"),
            Self::WebP => Some("webp"),
            Self::Mp4 => Some("mp4"),
            Self::SegmentIndex => Some("segments"),
            Self::Segment => Some("m4s"),
            Self::Original => None,
        }
    }

    /// Parse a `DerivativeManifest.format` value against the closed set. `None` **is** the
    /// structural rejection.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "image/jpeg" => Some(Self::Jpeg),
            "image/jxl" => Some(Self::Jxl),
            "image/avif" => Some(Self::Avif),
            "image/webp" => Some(Self::WebP),
            "video/mp4" => Some(Self::Mp4),
            "application/vnd.capsule.segments" => Some(Self::SegmentIndex),
            "video/iso.segment" => Some(Self::Segment),
            "original" => Some(Self::Original),
            _ => None,
        }
    }

    /// Whether this is a picture a still decoder takes, rather than a part of a video.
    #[must_use]
    pub const fn is_still(self) -> bool {
        matches!(self, Self::Jpeg | Self::Jxl | Self::Avif | Self::WebP)
    }

    /// Whether a `format` string is in the closed set.
    pub fn is_recognized(s: &str) -> bool {
        Self::parse(s).is_some()
    }

    /// Whether a derivative is made in this format: the still format [`STILL_MADE`](Self::STILL_MADE)
    /// and the `original` marker, in every build. The others are only read.
    pub const fn is_encodable(self) -> bool {
        match self {
            Self::Jpeg | Self::Original => true,
            Self::Jxl
            | Self::Avif
            | Self::WebP
            | Self::Mp4
            | Self::SegmentIndex
            | Self::Segment => false,
        }
    }
}

impl fmt::Display for DerivativeFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.mime())
    }
}

/// The closed-set check a receiver runs on a thumbnail's or a preview's manifest.
///
/// It is [`verify_blob_format`] over the signed values, and refuses one value more:
/// [`DerivativeFormat::Segment`], which only a segment index names. An embedding-role manifest is
/// **not** rejected: its `format` is `embedding/{model_id}/{task}`, which this set deliberately does
/// not model, so it is reported as [`None`].
///
/// The local [`DerivativeFormat::Original`] marker is refused with the rest: a sender leaves it out
/// and a receiver does not act on it. The one reader that may meet it, on its own disk, asks
/// [`is_original_marker`] first.
///
/// # Errors
/// The format, when the role may not carry it.
pub fn verify_derivative_format(
    manifest: &DerivativeManifest,
) -> Result<Option<DerivativeFormat>, String> {
    match verify_blob_format(manifest.core.role, &manifest.core.format)? {
        Some(DerivativeFormat::Segment) => Err(manifest.core.format.clone()),
        format => Ok(format),
    }
}

/// Whether `manifest` is the local marker that a tier is the original itself, which is never sent.
#[must_use]
pub fn is_original_marker(manifest: &DerivativeManifest) -> bool {
    manifest.core.role != DerivativeRole::Embedding
        && manifest.core.format == DerivativeFormat::Original.mime()
}

/// The long edge of a thumbnail, in pixels.
pub const THUMBNAIL_LONG_EDGE: u32 = 256;

/// The long edge of a still preview, in pixels. Zooming past it reads the original.
pub const PREVIEW_LONG_EDGE: u32 = 3072;

/// Whether every client shows an original of this media type without a decoder of its own, browsers
/// included: JPEG, PNG, WebP and GIF. A HEIC needs one of the system's, a RAW has to be developed, a
/// guest's AVIF is kept from the decoders of the system, and browsers differ on JPEG XL, TIFF and
/// Netpbm.
///
/// Sender and receiver both follow this set. A type taken out of it makes earlier senders' small
/// originals count as missing a tier, and one added makes earlier receivers miss a tier, so it changes
/// only with care for both.
#[must_use]
pub fn is_shown_everywhere(content_type: &str) -> bool {
    matches!(
        content_type,
        "image/jpeg" | "image/png" | "image/webp" | "image/gif"
    )
}

/// Whether an original of this media type and these dimensions, as its signed sidecar states them, is
/// `role`'s tier already, so that no derivative of that role is made or missing. One in a format that
/// not every client shows never is, however small.
///
/// The preview's cap is the still one, so ask it of a still alone: a video's preview is never the
/// original.
#[must_use]
pub fn original_satisfies(
    role: DerivativeRole,
    content_type: &str,
    width: u32,
    height: u32,
) -> bool {
    let long_edge = width.max(height);
    let cap = match role {
        DerivativeRole::Thumbnail => THUMBNAIL_LONG_EDGE,
        DerivativeRole::Preview => PREVIEW_LONG_EDGE,
        DerivativeRole::Embedding => return false,
    };
    0 < long_edge && long_edge <= cap && is_shown_everywhere(content_type)
}

/// The closed-set check over the `(role, format)` pair a derivative **blob** declares — the
/// **key-free** entry point.
///
/// A receiver that has not got the signed [`DerivativeManifest`] yet (the server's upload gate)
/// sees the unencrypted envelope projection, which declares the derivative's role and format as two
/// plain fields. A thumbnail is a still, a video's first frame included; a preview is a still, a
/// whole video, or a segment index or one of its segments. The original marker has no blob.
///
/// # Errors
/// The format, when it is outside the set or not one of the role's.
pub fn verify_blob_format(
    role: DerivativeRole,
    format: &str,
) -> Result<Option<DerivativeFormat>, String> {
    use DerivativeFormat::{Avif, Jpeg, Jxl, Mp4, Segment, SegmentIndex, WebP};

    match (role, DerivativeFormat::parse(format)) {
        (
            DerivativeRole::Thumbnail | DerivativeRole::Preview,
            Some(format @ (Jpeg | Jxl | Avif | WebP)),
        )
        | (DerivativeRole::Preview, Some(format @ (Mp4 | SegmentIndex | Segment))) => {
            Ok(Some(format))
        }
        (DerivativeRole::Thumbnail | DerivativeRole::Preview, _) => Err(format.to_owned()),
        // The embedding-role format grammar belongs to `crate::ml`.
        (DerivativeRole::Embedding, _) => Ok(None),
    }
}

/// Whether an imported asset got thumbnail/preview derivatives — and if not, **why**
///
/// Capsule is a backup tool, so this never gates admission: the original is imported as a
/// signed, encrypted, verifiable asset in every case below. What varies is only whether a
/// thumbnail/preview and an LQIP could be produced alongside it. The point of the enum is to
/// keep the two "no derivative" reasons apart, because one is expected and one is a bug:
/// a missing codec is a known, deferred gap, while a *supported* format that fails to decode
/// is a real problem someone should look at.
///
/// It lives beside the format set rather than with the import pipeline that produces it because
/// a drop adoption reports it too ([`AdoptedDrop`](crate::drop::AdoptedDrop)), and the drop
/// types are part of the stateless core.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DerivativeStatus {
    /// The still decoded: `dimensions` and `lqip` came from real pixels, and derivatives were
    /// generated and signed. A tier whose encoder refused the frame does not change this. The import
    /// summary's deferred-format count has it.
    Decoded,
    /// **Expected deferral.** This build links no codec for the asset's format — see the media
    /// stack's supported still formats for what it does link. The original is safely backed up;
    /// dimensions fall back to EXIF and there is no LQIP or thumbnail until the codec lands, at
    /// which point derivatives can be backfilled from the stored original. Counted by the import
    /// summary's deferred-derivative count.
    ///
    /// What reaches here today: HEIC (refused by licence policy), the RAW families upstream has
    /// no decoder for, a variant of a decodable format it has none for, and every video, whose
    /// derivatives no build generates yet.
    DeferredNoCodec,
    /// **A real problem.** The format *is* one this build can decode, but these particular
    /// bytes did not decode — truncation, corruption, or a decoder bug. The original is still
    /// imported (the bytes are backed up verbatim, whatever they are), but this is worth
    /// investigating rather than shrugging at.
    DecodeFailed,
    /// Nothing to decode: neither the bytes' header nor the extension names a still image
    /// Capsule models and there is no derivative to make — an XMP sidecar, an SVG, a document,
    /// or an unknown suffix. Distinct from [`DeferredNoCodec`](Self::DeferredNoCodec), which is
    /// a still whose codec is merely absent and whose derivatives are therefore backfillable.
    /// A **video** is not this: its derivatives are committed to by the tier table and deferred
    /// until their codec lands, so a video import reports `DeferredNoCodec`.
    NotAKnownStill,
}

impl DerivativeStatus {
    /// Whether the asset was imported *without* thumbnail/preview derivatives because no codec
    /// exists for it — the deferred-gap count, excluding genuine decode failures and non-stills.
    pub const fn is_deferred_for_missing_codec(self) -> bool {
        matches!(self, Self::DeferredNoCodec)
    }
}

#[cfg(test)]
mod tests;
