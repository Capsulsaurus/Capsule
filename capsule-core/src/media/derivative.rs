//! Still-derivative tiers, the closed format set, and the signed manifests over them.
//!
//! SSoT for the tiers and the formats: [Thumbnails and Previews](https://docs/design/thumbnails/).
//! This module owns the Capsule-side half — sizing, the closed enum, and building + signing a
//! [`DerivativeManifest`] through the same two-signature path assets use
//! ([`DerivativeCore::sign`]) — while the gamut crates own the byte encode.
//!
//! # The closed format set, and where it is enforced
//!
//! [`DerivativeFormat`] is the tier table's format column as a closed enum. `format` is a
//! `String` in the signed struct and **stays** one, deliberately: the same field carries
//! `embedding/{model_id}/{task}` for embedding-role manifests (`crate::ml`), so a still-only enum
//! cannot be its type; and a `try_from` newtype would make
//! an *older* manifest carrying a future codec fail at deserialisation, turning a policy
//! rejection into a parse error before any signature is examined. The closed set is therefore
//! enforced at the two boundaries the contract names:
//!
//! - **production** — [`generate_still_derivatives`] only ever writes
//!   [`DerivativeFormat::mime`], so no other value can be authored here;
//! - **verification** — [`verify_derivative_format`](crate::derivative_format::verify_derivative_format)
//!   rejects a still-role manifest whose `format` does not parse, which is the structural
//!   rejection the tier table specifies.
//!
//! Note the asymmetry in how those three are linked. Decision 24 moved all of them out of this
//! feature-gated module so the crates that *receive* a manifest can link the check; this file
//! then imported `DerivativeFormat`, but not the verification function, which it never calls.
//! The function therefore has to be written out as `crate::derivative_format::…`, because a bare
//! name for it resolves only through the `media` re-export — which holds under some feature
//! unions and not others, so it was a live link in isolation and a broken one in the merged
//! tree. The other two resolve through the import above, and spelling them out as well would be
//! a redundant target.
//!
//! # What a build encodes
//!
//! Every build makes each tier once, as [`DerivativeFormat::STILL_MADE`], by gamut's pure-Rust JPEG
//! encoder. The other still formats are in the closed set to be read. Asking for one of them, or a
//! frame that the encoder refuses, gives a per-`(tier, format)` deferral on
//! [`StillDerivatives::deferred`] and a warning, so the gap is countable rather than invisible.
//!
//! The preview is held to 3072 px on its long edge: the encoder's time grows with the pixels, and
//! zooming further reads the original.
//!
//! [`DerivativeManifest`]: crate::crypto::provenance::DerivativeManifest
//! [`DerivativeCore::sign`]: crate::crypto::provenance::DerivativeCore::sign

use std::collections::HashMap;
use std::fmt;

use gamut_core::{Dimensions, EncodeImage as _, ImageRef, Rgb8};
use gamut_jpeg::{JpegEncoder, Process};
use uuid::Uuid;

use super::decode::DecodedImage;
use super::error::MediaError;
use crate::crypto::CryptoError;
use crate::crypto::encryption::{AssetEncryption, NONCE_PREFIX_LEN};
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{AmkVersion, Signer};
use crate::crypto::provenance::{
    DERIVATIVE_MANIFEST_VERSION, DerivativeCore, DerivativeManifest, DerivativeRole, Generator,
    GeneratorFamily,
};
use crate::derivative_format::{
    DerivativeFormat, PREVIEW_LONG_EDGE, THUMBNAIL_LONG_EDGE, original_satisfies,
};
use crate::lqip::RgbaImage;

/// A derivative tier from the tier table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DerivativeTier {
    /// Grid display: long edge capped at 256 px.
    Thumbnail,
    /// Lightbox / single-asset view: long edge capped at 3072 px.
    Preview,
}

impl DerivativeTier {
    /// The tiers every build generates.
    pub const GENERATED: &'static [Self] = &[Self::Thumbnail, Self::Preview];

    /// The provenance role this tier records.
    pub const fn role(self) -> DerivativeRole {
        match self {
            Self::Thumbnail => DerivativeRole::Thumbnail,
            Self::Preview => DerivativeRole::Preview,
        }
    }

    /// The role's on-disk name — mirrors `derivative_role_name` in the upload bundle reader,
    /// which composes a derivative's exact path from this **and** the manifest's format, so two
    /// formats of one role stay distinguishable.
    pub const fn role_name(self) -> &'static str {
        match self {
            Self::Thumbnail => "thumbnail",
            Self::Preview => "preview",
        }
    }

    /// Long-edge cap in pixels, or `None` for a tier that keeps the source resolution, which none
    /// does today. The 1080p cap in the tier table governs the *video* preview transcode, not the
    /// still preview.
    pub const fn max_long_edge(self) -> Option<u32> {
        match self {
            Self::Thumbnail => Some(THUMBNAIL_LONG_EDGE),
            Self::Preview => Some(PREVIEW_LONG_EDGE),
        }
    }

    /// The JPEG quality of this tier, on libjpeg's scale of 1 to 100.
    pub const fn quality(self) -> u8 {
        match self {
            Self::Thumbnail | Self::Preview => 80,
        }
    }
}

/// The version of the code that makes still derivatives: the decode, the resize, the colour
/// handling and the encoders at the builds this one pins.
///
/// Raise it when any of them changes what comes out, which `each_derivative_is_its_golden` notices.
/// A change of `still_params` alone does not raise it.
pub const STILL_GENERATOR_VERSION: u16 = 4;

/// The last version that made JXL and AVIF. No later one signed either.
const LAST_VERSION_OF_JXL_AND_AVIF: u16 = 3;

/// The first version that made a JPEG.
const FIRST_VERSION_OF_JPEG: u16 = 4;

/// The number of the row of settings a still tier is encoded with in `format`: the long edge, the
/// quality and the encoder's effort. `None` for a format that is not made.
///
/// A row is never changed, and its number is never used again. New settings take the next free number
/// of their own `(tier, format)`, which for the formats no longer made comes after [`retired_rows`].
const fn still_params(tier: DerivativeTier, format: DerivativeFormat) -> Option<u16> {
    match (tier, format) {
        (DerivativeTier::Thumbnail | DerivativeTier::Preview, DerivativeFormat::Jpeg) => Some(1),
        _ => None,
    }
}

/// How many rows of settings earlier versions used for a still tier in a format that is made no
/// longer. A preview had two in each format, one held to 3072 px and one at the source's resolution
/// ([`is_source_size_preview`]).
const fn retired_rows(tier: DerivativeTier, format: DerivativeFormat) -> Option<u16> {
    match (tier, format) {
        (DerivativeTier::Thumbnail, DerivativeFormat::Jxl | DerivativeFormat::Avif) => Some(1),
        (DerivativeTier::Preview, DerivativeFormat::Jxl | DerivativeFormat::Avif) => Some(2),
        _ => None,
    }
}

/// Whether `params` is the row of a preview at the source's resolution. It shows more than the one
/// made now, so it is never outdated by it.
const fn is_source_size_preview(
    tier: DerivativeTier,
    format: DerivativeFormat,
    params: u16,
) -> bool {
    matches!(
        (tier, format, params),
        (DerivativeTier::Preview, DerivativeFormat::Jxl, 1)
            | (DerivativeTier::Preview, DerivativeFormat::Avif, 2)
    )
}

/// What this build signs as the generator of a still derivative; `None` where it generates nothing.
#[must_use]
pub fn still_generator(tier: DerivativeTier, format: DerivativeFormat) -> Option<Generator> {
    Some(Generator {
        family: GeneratorFamily::Still,
        version: STILL_GENERATOR_VERSION,
        params: still_params(tier, format)?,
    })
}

/// How the generator a derivative's manifest names stands to this build's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratorStanding {
    /// This build would make it the same way.
    Current,
    /// An earlier version or settings this build knows, or none recorded. The user may be offered a
    /// new one; nothing replaces it unasked.
    Outdated,
    /// A generator this build does not list as one to replace: a newer build's, or an earlier one's
    /// that made a larger preview. It is never outdated, so nothing better is replaced.
    Unknown,
}

/// Judge the generator of the still derivative `core` describes. `None` for what no still generator
/// ever made: an embedding, a video preview, the `original` marker or a WebP.
#[must_use]
pub fn still_standing(core: &DerivativeCore) -> Option<GeneratorStanding> {
    let tier = match core.role {
        DerivativeRole::Thumbnail => DerivativeTier::Thumbnail,
        DerivativeRole::Preview => DerivativeTier::Preview,
        DerivativeRole::Embedding => return None,
    };
    let format = DerivativeFormat::parse(&core.format)?;
    let (versions, rows) = match still_params(tier, format) {
        Some(params) => (FIRST_VERSION_OF_JPEG..=STILL_GENERATOR_VERSION, params),
        None => (
            1..=LAST_VERSION_OF_JXL_AND_AVIF,
            retired_rows(tier, format)?,
        ),
    };
    let Some(made_by) = core.generator else {
        return Some(GeneratorStanding::Outdated);
    };
    let listed = made_by.family == GeneratorFamily::Still
        && versions.contains(&made_by.version)
        && (1..=rows).contains(&made_by.params)
        && !is_source_size_preview(tier, format, made_by.params);
    Some(if still_generator(tier, format) == Some(made_by) {
        GeneratorStanding::Current
    } else if listed {
        GeneratorStanding::Outdated
    } else {
        GeneratorStanding::Unknown
    })
}

impl fmt::Display for DerivativeTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.role_name())
    }
}

/// What a derivative's signed manifest has to commit to about its **ciphertext**.
///
/// Derivative bytes cross the network encrypted, exactly like the original
/// ([Encryption](https://docs/design/cryptography/encryption/) — "every asset — original bytes,
/// derivative bytes, metadata blob — is encrypted client-side"), so the content address a
/// manifest signs is the address of the *ciphertext*, and the nonce prefix that produced it is
/// signed alongside because it also selects the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SealedDerivative {
    /// SHA-256 over the derivative ciphertext.
    pub ciphertext_hash: Hash32,
    /// The STREAM nonce prefix the ciphertext was produced under.
    pub nonce_prefix: [u8; NONCE_PREFIX_LEN],
    /// Plaintext bytes sealed.
    pub plaintext_size: u64,
    /// The commitment to the file key in the blob's header.
    pub key_commitment: Hash32,
    /// The root over the ciphertext chunks.
    pub chunk_root: Hash32,
}

impl From<&AssetEncryption> for SealedDerivative {
    fn from(enc: &AssetEncryption) -> Self {
        Self {
            ciphertext_hash: enc.ciphertext_hash,
            nonce_prefix: enc.nonce_prefix,
            plaintext_size: enc.plaintext_size,
            key_commitment: enc.key_commitment,
            chunk_root: enc.chunk_root,
        }
    }
}

/// The encryption seam between `media` and `lifecycle`.
///
/// `media` owns pixels and knows nothing about album keys; `lifecycle` owns the AMK and must
/// not own codecs. A derivative's manifest cannot be signed until its ciphertext exists — the
/// hash is *of* the ciphertext — so the encryption has to happen inside generation, and this is
/// the narrowest thing that lets it: one method, no key material in any `media` signature.
///
/// Each call must draw a **fresh** nonce prefix, so two derivatives of one asset get distinct
/// keys and distinct ciphertexts even when their plaintext is identical.
pub trait DerivativeSealer {
    /// Encrypt `plaintext` under the source asset's identity and epoch, returning what the
    /// manifest commits to. The ciphertext itself is discarded: clients keep the plaintext
    /// derivative locally and re-derive the ciphertext at push time from the recorded prefix,
    /// exactly as they do for the original.
    ///
    /// # Errors
    /// [`MediaError::Sign`], and only that variant. Two things can go wrong: the underlying
    /// encryption refuses, or no unused nonce prefix can be drawn for this `file_id` inside the
    /// implementation's retry budget. Both are **workspace** faults rather than pixel ones — a
    /// broken signer or a broken CSPRNG, not a photo this build cannot render — so the import
    /// path propagates them instead of degrading to a missing thumbnail. An implementation must
    /// therefore not report either as [`MediaError::Encode`], which means a codec refused a
    /// frame and nothing else.
    ///
    /// `replaces` plays no part here: a derivative supersedes nothing, so the production
    /// implementation passes `None` and enforces non-reuse against the set of prefixes already
    /// spent on this `file_id` instead.
    fn seal(&self, plaintext: &[u8]) -> Result<SealedDerivative, MediaError>;
}

/// Everything the manifest signer needs that the pixels do not carry: the asset identity, the
/// epoch/authorisation context, and the two signing keys that produce the manifest's two hybrid
/// signatures.
pub struct DerivativeContext<'a> {
    /// The asset the derivatives are generated from.
    pub source_asset_id: Uuid,
    /// Primitive bundle in force.
    pub crypto_suite_id: u16,
    /// Date-based wire protocol version (matches the album pin).
    pub protocol_version: String,
    /// The AMK epoch whose write-tier key signs the manifests.
    pub amk_version: AmkVersion,
    /// Device that generated the derivatives.
    pub generated_by_device: Uuid,
    /// Generating client version string.
    pub generated_by_client: String,
    /// RFC 3339 generation time (audit-only).
    pub generated_at: String,
    /// The device DSK (provenance signature); may be hardware-backed.
    pub device_signer: &'a dyn Signer,
    /// The per-epoch write-tier key (authorisation signature).
    pub write_tier_signer: &'a dyn Signer,
    /// Encrypts each generated derivative so its manifest can commit to the ciphertext.
    pub sealer: &'a dyn DerivativeSealer,
    /// The current head of each role's derivative chain, when this asset already has one.
    ///
    /// A `HashMap` rather than a `BTreeMap` because [`DerivativeRole`] derives `Hash + Eq` and
    /// not `Ord`, and adding `Ord` to a signed wire type to key a lookup would be the tail
    /// wagging the dog. Iteration order never escapes this map — it is only ever queried by
    /// key — so the non-determinism a `HashMap` would otherwise introduce cannot reach the
    /// signed bytes.
    ///
    /// A role's manifests are append-only **across time**, not merely within one call: a
    /// backfill that adds a JPEG to an asset that already has an AVIF thumbnail extends
    /// that role's chain rather than starting a second one. Empty on a create, which is why the
    /// import path passes an empty map; a regeneration reads it off the persisted bundle.
    pub prior_heads: &'a HashMap<DerivativeRole, Hash32>,
    /// What the **original**'s own manifest committed to. The `original` sentinel generates no
    /// bytes and encrypts nothing: it is a reference to the original blob, so it signs the
    /// original's ciphertext address and the original's nonce prefix, and a receiver resolves it
    /// against the blob it already has.
    pub original: SealedDerivative,
}

/// One generated derivative: the encoded bytes plus its signed manifest.
#[derive(Debug, Clone)]
pub struct GeneratedDerivative {
    /// Which tier this is.
    pub tier: DerivativeTier,
    /// Which committed format, or the `Original` sentinel.
    pub format: DerivativeFormat,
    /// The derivative bytes — the encoder output, and **empty** for
    /// [`DerivativeFormat::Original`], whose manifest is a reference to the original rather than
    /// a copy of it.
    pub bytes: Vec<u8>,
    /// The signed manifest binding `hash(bytes)`, the role and the format.
    pub manifest: DerivativeManifest,
}

/// The outcome of one asset's still-derivative generation.
///
/// `deferred` is the per-`(tier, format)` gap the design requires: a pair with no encoder in this
/// build is *recorded*, not collapsed into the asset-level status. The asset is still
/// `DerivativeStatus::Decoded` — the decode succeeded and a renderable derivative exists —
/// which is why the two live in different places.
#[derive(Debug, Clone, Default)]
pub struct StillDerivatives {
    /// The derivatives that were produced, in generation order.
    pub generated: Vec<GeneratedDerivative>,
    /// The `(tier, format)` pairs the tier table commits to and this build did not produce:
    /// those it links no encoder for, and those whose encoder refused (or panicked on) this
    /// particular frame — both backfillable from the stored original.
    pub deferred: Vec<(DerivativeTier, DerivativeFormat)>,
}

/// Generate the committed still derivatives for `decoded` across `tiers`, signing a
/// [`DerivativeManifest`] for each.
///
/// Per tier:
/// - if the source is **not larger** than the tier and in a format every client shows
///   ([`original_satisfies`]), a single `format = "original"` manifest is signed as a *reference* to
///   the original blob (no bytes, nothing encrypted, committing to [`DerivativeContext::original`]) —
///   the redundant-derivative sentinel from the contract, never a re-encode;
/// - otherwise the frame is downscaled to the tier, or kept at its own size where that is smaller,
///   encoded as [`DerivativeFormat::STILL_MADE`], and **encrypted** through
///   [`DerivativeContext::sealer`] before its manifest is signed over the ciphertext's address; a
///   tier whose encoder refuses or panics on the frame is recorded as a deferral, and the other
///   tiers still run.
///
/// Manifests of the same role are hash-chained in generation order, so a role's derivative
/// provenance is append-only exactly like the asset's.
///
/// # Errors
/// - [`MediaError::Encode`] or [`MediaError::DecoderPanic`] — a codec refused (or panicked on)
///   the frame for **every** pair attempted, so no derivative was produced at all; the first
///   such failure is returned. A refusal on some pairs only is a deferral, not an error.
///   "A codec refused the frame" is the **only** thing `Encode` means here.
/// - [`MediaError::ZeroDimension`] — the source frame has a zero dimension.
/// - [`MediaError::Sign`] — the device signer or the epoch write-tier signer refused, or
///   [`DerivativeContext::sealer`] failed (an encryption refusal, or an exhausted nonce-prefix
///   draw).
///
/// The split is the contract rather than bookkeeping. The import path degrades the first two to
/// "this asset has no thumbnail" and commits the original anyway; it **propagates** `Sign`,
/// because a workspace that cannot author a signed record is broken in a way a missing
/// derivative is not — the same fault would stop the asset's own manifest.
#[tracing::instrument(
    level = "debug",
    skip_all,
    fields(asset_id = %ctx.source_asset_id, tiers = tiers.len())
)]
pub fn generate_still_derivatives(
    decoded: &DecodedImage,
    tiers: &[DerivativeTier],
    ctx: &DerivativeContext<'_>,
) -> Result<StillDerivatives, MediaError> {
    generate_with(decoded, tiers, ctx, encode)
}

/// [`generate_still_derivatives`] over a given encoder, so that the tests can have one refuse a
/// frame: at the tiers' sizes no real frame is known to be refused.
pub(super) fn generate_with(
    decoded: &DecodedImage,
    tiers: &[DerivativeTier],
    ctx: &DerivativeContext<'_>,
    encode: impl Fn(&RgbaImage, DerivativeFormat, DerivativeTier) -> Result<Vec<u8>, MediaError>,
) -> Result<StillDerivatives, MediaError> {
    sign_still_derivatives(encode_with(decoded, &still_variants(tiers), encode)?, ctx)
}

/// One variant of a still: a tier in a format.
pub type StillVariant = (DerivativeTier, DerivativeFormat);

/// Every variant that is made of `tiers`, in order: each tier once.
#[must_use]
pub fn still_variants(tiers: &[DerivativeTier]) -> Vec<StillVariant> {
    tiers
        .iter()
        .map(|tier| (*tier, DerivativeFormat::STILL_MADE))
        .collect()
}

/// The encoded variants of one still, not yet sealed or signed: the part of
/// [`generate_still_derivatives`] that needs no key, and nearly all of its time. It can be made on
/// any thread, and [`sign_still_derivatives`] does the rest where the keys are.
#[derive(Debug, Clone, Default)]
pub struct EncodedStill {
    /// Each variant with its bytes, in order. [`DerivativeFormat::Original`] has none.
    encoded: Vec<(DerivativeTier, DerivativeFormat, Vec<u8>)>,
    /// As [`StillDerivatives::deferred`].
    deferred: Vec<StillVariant>,
}

impl EncodedStill {
    /// Whether nothing was made.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.encoded.is_empty()
    }

    /// The bytes of `tier` in `format`, if they were made.
    #[must_use]
    pub fn bytes(&self, tier: DerivativeTier, format: DerivativeFormat) -> Option<&[u8]> {
        self.encoded
            .iter()
            .find(|(t, f, _)| (*t, *f) == (tier, format))
            .map(|(_, _, bytes)| &bytes[..])
    }

    /// The wanted variants there are no bytes of, as [`StillDerivatives::deferred`].
    #[must_use]
    pub fn deferred(&self) -> &[StillVariant] {
        &self.deferred
    }
}

/// Encode the `wanted` variants of `decoded`, as [`generate_still_derivatives`] describes. A tier
/// that the original satisfies gives the one `original` marker, whichever formats of it are wanted.
///
/// # Errors
/// [`MediaError::ZeroDimension`], and [`MediaError::Encode`] or [`MediaError::DecoderPanic`] where
/// every variant attempted failed.
#[tracing::instrument(level = "debug", skip_all, fields(wanted = wanted.len()))]
pub fn encode_still_derivatives(
    decoded: &DecodedImage,
    wanted: &[StillVariant],
) -> Result<EncodedStill, MediaError> {
    encode_with(decoded, wanted, encode)
}

fn encode_with(
    decoded: &DecodedImage,
    wanted: &[StillVariant],
    encode: impl Fn(&RgbaImage, DerivativeFormat, DerivativeTier) -> Result<Vec<u8>, MediaError>,
) -> Result<EncodedStill, MediaError> {
    if decoded.width() == 0 || decoded.height() == 0 {
        return Err(MediaError::ZeroDimension {
            width: decoded.width(),
            height: decoded.height(),
        });
    }

    let mut out = EncodedStill::default();
    // The first per-pair encode failure, reported only if no derivative was produced at all.
    let mut first_failure: Option<MediaError> = None;

    for of_tier in wanted.chunk_by(|a, b| a.0 == b.0) {
        let tier = of_tier[0].0;
        let (width, height) = (decoded.width(), decoded.height());
        if original_satisfies(tier.role(), decoded.format.mime(), width, height) {
            tracing::debug!(
                %tier,
                width,
                height,
                format = %decoded.format,
                "media: the original is this tier; the `original` sentinel stands for it"
            );
            out.encoded
                .push((tier, DerivativeFormat::Original, Vec::new()));
            continue;
        }

        let work = decoded.srgb_within(tier.max_long_edge().unwrap_or(u32::MAX));
        for &(_, format) in of_tier {
            if !format.is_encodable() {
                // Nothing is wrong with the photo: no build encodes WebP, so this is said of each one.
                tracing::debug!(
                    %tier,
                    %format,
                    "media: no derivative is made in this format; the pair is deferred"
                );
                out.deferred.push((tier, format));
                continue;
            }
            // Guarded: a panic inside an encoder must not abort an import that may hold the
            // only copy of a file. The stage name makes a caught unwind attributable to the encoder
            // rather than to the decoder that ran before it.
            //
            // A refusal here is **this pair's** failure, not the asset's. The pair is recorded as a deferral — backfillable like
            // any other — and the remaining pairs still run. Only a call that produced
            // nothing at all reports the failure, below, so an asset with no renderable derivative
            // is still counted as one somebody should look at.
            match super::decode::guarded("encode", || encode(&work, format, tier)) {
                Ok(bytes) => out.encoded.push((tier, format, bytes)),
                Err(error) => {
                    tracing::warn!(
                        %tier,
                        %format,
                        width = work.width,
                        height = work.height,
                        %error,
                        "media: the encoder refused this (tier, format); recording it as a \
                         deferral and continuing with the remaining pairs"
                    );
                    out.deferred.push((tier, format));
                    first_failure.get_or_insert(error);
                }
            }
        }
    }

    // Every pair that was attempted failed, so nothing renderable exists: that is the asset's
    // failure, and the caller degrades it to `DecodeFailed` as before.
    if out.encoded.is_empty()
        && let Some(error) = first_failure
    {
        return Err(error);
    }
    Ok(out)
}

/// Encrypt and sign what [`encode_still_derivatives`] made, in its order, as
/// [`generate_still_derivatives`] describes.
///
/// # Errors
/// What [`DerivativeContext::sealer`] returns, and [`MediaError::Sign`] where a signer refused.
#[tracing::instrument(level = "debug", skip_all, fields(asset_id = %ctx.source_asset_id))]
pub fn sign_still_derivatives(
    still: EncodedStill,
    ctx: &DerivativeContext<'_>,
) -> Result<StillDerivatives, MediaError> {
    let mut out = StillDerivatives {
        generated: Vec::with_capacity(still.encoded.len()),
        deferred: still.deferred,
    };
    // Each tier records a distinct role, so its manifests form their own chain — continued from
    // wherever that role left off, not restarted.
    let mut heads = ctx.prior_heads.clone();
    for (tier, format, bytes) in still.encoded {
        let sealed = if format == DerivativeFormat::Original {
            // A reference to the original blob: no bytes of its own, and **nothing encrypted**
            // — it commits to the original's own ciphertext address and nonce prefix, and the
            // receiver resolves it against the blob it already holds. See
            // `DerivativeFormat::Original`.
            ctx.original
        } else {
            // Encrypt before signing: the manifest's content address is the ciphertext's, so
            // the ciphertext has to exist first. A fresh prefix per derivative, so two
            // derivatives of one asset never share a key even for identical plaintext.
            ctx.sealer.seal(&bytes)?
        };
        let mut prior = heads.get(&tier.role()).copied();
        out.generated.push(sign_derivative(
            ctx, tier, format, bytes, sealed, &mut prior,
        )?);
        heads.extend(prior.map(|head| (tier.role(), head)));
    }
    tracing::debug!(
        generated = out.generated.len(),
        deferred = out.deferred.len(),
        "media: still derivatives generated"
    );
    Ok(out)
}

/// A thumbnail of `decoded` to show on this device until the signed derivatives exist: the
/// thumbnail tier as it is always made. Unsigned and unencrypted, so it is never
/// stored as a derivative and never leaves the device.
///
/// # Errors
///
/// [`MediaError::Encode`] or [`MediaError::DecoderPanic`] when the encoder refuses the frame.
pub fn provisional_thumbnail(decoded: &DecodedImage) -> Result<Vec<u8>, MediaError> {
    let (tier, format) = (DerivativeTier::Thumbnail, DerivativeFormat::STILL_MADE);
    super::decode::guarded("provisional thumbnail", || {
        let cap = tier.max_long_edge().unwrap_or(u32::MAX);
        encode(&decoded.srgb_within(cap), format, tier)
    })
}

/// Encode a tier-sized RGBA8 frame to `format`, at the tier's quality.
///
/// A baseline JPEG with 4:2:0 chroma and Huffman tables of its own. It holds no profile, which every
/// viewer takes as sRGB, the space the frame is in.
///
/// No derivative carries metadata: the source's EXIF holds a GPS fix, and a thumbnail is the
/// derivative served widest. A test asserts the absence.
pub(super) fn encode(
    frame: &RgbaImage,
    format: DerivativeFormat,
    tier: DerivativeTier,
) -> Result<Vec<u8>, MediaError> {
    let refused = |detail: String| MediaError::Encode { format, detail };
    if format != DerivativeFormat::STILL_MADE {
        // `is_encodable` gates the call, so nothing asks. Reported as `Encode { format }`, because
        // `UnsupportedFormat` names the format of a source.
        return Err(refused("no derivative is made in this format".to_owned()));
    }
    let rgb = rgb8(frame);
    let mut bytes = Vec::new();
    Dimensions::new(frame.width, frame.height)
        .and_then(|size| ImageRef::<Rgb8>::new(&rgb, size))
        .and_then(|image| {
            JpegEncoder::new()
                .with_quality(tier.quality())
                .with_process(Process::Optimized)
                .encode_image(image, &mut bytes)
        })
        .map_err(|e| refused(e.to_string()))?;
    Ok(bytes)
}

/// `frame` as a lossy JXL that declares sRGB and carries no metadata, for an export. Effort 7 is
/// libjxl's own default.
#[cfg(feature = "media-linked-codecs")]
pub(super) fn jxl_at_quality(
    frame: &RgbaImage,
    quality: f32,
) -> Result<Vec<u8>, gamut_core::Error> {
    use gamut_jxl::{Distance, Effort, JxlEncoder};

    let rgb = rgb8(frame);
    let size = Dimensions::new(frame.width, frame.height)?;
    let mut bytes = Vec::new();
    JxlEncoder::lossy(Distance::new(jxl_distance(quality))?)
        .with_effort(Effort::Squirrel)
        .encode_image(ImageRef::<Rgb8>::new(&rgb, size)?, &mut bytes)?;
    Ok(bytes)
}

/// The Butteraugli distance libjxl's `JxlEncoderDistanceFromQuality` gives a JPEG-style
/// `quality`, since gamut's encoder takes a distance. The result is clamped into the `(0.0, 25.0]` range `Distance` accepts.
#[cfg(feature = "media-linked-codecs")]
pub(super) fn jxl_distance(quality: f32) -> f32 {
    let distance = if quality >= 100.0 {
        0.0
    } else if quality >= 30.0 {
        0.1 + (100.0 - quality) * 0.09
    } else {
        53.0 / 3000.0 * quality * quality - 23.0 / 20.0 * quality + 25.0
    };
    distance.clamp(0.01, 25.0)
}

/// `frame` as the packed RGB8 the encoders take. Alpha is dropped because the decode path already
/// flattened it: every frame here is opaque.
pub(super) fn rgb8(frame: &RgbaImage) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(frame.rgba.len() / 4 * 3);
    for px in frame.rgba.as_chunks::<4>().0 {
        rgb.extend_from_slice(&px[..3]);
    }
    rgb
}

/// Build, sign and chain one derivative manifest.
///
/// `bytes` is the **plaintext** the client keeps on disk; `sealed` is what the manifest actually
/// commits to — the ciphertext's content address and the nonce prefix that produced it. The two
/// are separate arguments because they are separate artefacts: only one of them ever crosses the
/// network, and only the other is ever painted locally.
///
/// `pub(super)` so the module's tests can exercise the chaining directly: one call to
/// [`generate_still_derivatives`] makes one manifest per role, so a chain of several links, the part
/// that can actually be wrong, is unreachable through it.
pub(super) fn sign_derivative(
    ctx: &DerivativeContext<'_>,
    tier: DerivativeTier,
    format: DerivativeFormat,
    bytes: Vec<u8>,
    sealed: SealedDerivative,
    prior: &mut Option<Hash32>,
) -> Result<GeneratedDerivative, MediaError> {
    let core = DerivativeCore {
        version: DERIVATIVE_MANIFEST_VERSION.into(),
        crypto_suite_id: ctx.crypto_suite_id,
        protocol_version: Some(ctx.protocol_version.clone()),
        amk_version: Some(ctx.amk_version),
        source_asset_id: ctx.source_asset_id,
        role: tier.role(),
        format: format.mime().into(),
        // The address of the **ciphertext**, not of `bytes`: `bytes` is the plaintext kept
        // locally, and what a receiver content-addresses is what crossed the network.
        ciphertext_hash: sealed.ciphertext_hash,
        nonce_prefix: sealed.nonce_prefix,
        plaintext_size: sealed.plaintext_size,
        key_commitment: sealed.key_commitment,
        chunk_root: sealed.chunk_root,
        generated_by_device: ctx.generated_by_device,
        generated_by_client: ctx.generated_by_client.clone(),
        model_id: None,
        model_version: None,
        generator: still_generator(tier, format),
        generated_at: ctx.generated_at.clone(),
        prior_provenance_hash: *prior,
        unknown: Default::default(),
    };
    let manifest = core
        .sign(ctx.device_signer, ctx.write_tier_signer)
        .map_err(|e: CryptoError| MediaError::Sign {
            detail: format!("signing the derivative manifest: {e}"),
        })?;
    // The next manifest of this role chains to this one, by the one definition of the link
    // that `verify_derivative` also walks the chain with.
    *prior = Some(manifest.link_hash());
    Ok(GeneratedDerivative {
        tier,
        format,
        bytes,
        manifest,
    })
}
