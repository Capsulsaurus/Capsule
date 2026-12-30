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
//! # What this build encodes
//!
//! It depends on the opt-in `media-linked-codecs` feature (issue #437), which links native
//! encoders and is therefore kept out of `default` — the mobile FFI and the cross targets build
//! without it:
//!
//! | Build | Tiers | Formats |
//! | --- | --- | --- |
//! | `media-linked-codecs` (the CLI) | thumbnail, preview at 3072 px | **lossy** JXL (libjxl), AVIF (gamut) |
//! | `media` alone (mobile FFI, cross targets) | thumbnail, preview at 3072 px | AVIF (gamut) |
//!
//! The AVIF encoder is gamut's pure-Rust AV1 intra encoder, so every `media` build writes the
//! AVIF variant at the tier's quality. The only JPEG XL encoder gamut has is libjxl, a C++ build,
//! so without the feature the JXL master is not written at all and is recorded as a deferral until
//! gamut has a pure-Rust JXL encoder.
//!
//! Every build holds the preview to 3072 px on its long edge: the encoders' time grows with the
//! pixels, an import pays it for every photo, and zooming further reads the original.
//!
//! WebP — the table's last-resort delivery variant — is **not enabled in either build**:
//! gamut's WebP encoder is pure Rust, but turning it on is its own change. Each
//! missing pair is recorded as a per-`(tier, format)` deferral on
//! [`StillDerivatives::deferred`] and warned once, so the gap is countable rather than
//! invisible.
//!
//! [`DerivativeManifest`]: crate::crypto::provenance::DerivativeManifest
//! [`DerivativeCore::sign`]: crate::crypto::provenance::DerivativeCore::sign

use std::collections::HashMap;
use std::fmt;

use gamut_avif::AvifEncoder;
use gamut_core_2::{Dimensions, EncodeImage, ImageRef, Rgb8};
use uuid::Uuid;

use super::decode::DecodedImage;
use super::error::MediaError;
use super::resize::downscale_rgba8;
use crate::crypto::CryptoError;
use crate::crypto::encryption::{AssetEncryption, NONCE_PREFIX_LEN};
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{AmkVersion, Signer};
use crate::crypto::provenance::{
    DERIVATIVE_MANIFEST_VERSION, DerivativeCore, DerivativeManifest, DerivativeRole, Generator,
    GeneratorFamily,
};
use crate::derivative_format::{DerivativeFormat, PREVIEW_LONG_EDGE, THUMBNAIL_LONG_EDGE};
use crate::lqip::RgbaImage;

/// A derivative tier from the tier table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DerivativeTier {
    /// Grid display: long edge capped at 256 px, q=50.
    Thumbnail,
    /// Lightbox / single-asset view: long edge capped at 3072 px, q=70.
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

    /// Lossy encoder quality for this tier, on the 0..=100 scale every backend here uses.
    pub const fn quality(self) -> f32 {
        match self {
            Self::Thumbnail => 50.0,
            Self::Preview => 70.0,
        }
    }
}

/// The version of the code that makes still derivatives: the decode, the resize, the colour
/// handling and the encoders at the builds this one pins.
///
/// Raise it when any of them changes what comes out, which `each_derivative_is_its_golden` notices.
/// A change of `still_params` alone does not raise it.
pub const STILL_GENERATOR_VERSION: u16 = 3;

/// The number of the row of settings a still tier is encoded with in `format`: the long edge, the
/// quality and the encoder's effort.
///
/// A row is never changed, and its number is never used again. New settings take the next free number
/// of their own `(tier, format)`. A preview has two rows in each format, one held to 3072 px and one
/// at the source's resolution, which only earlier builds made ([`is_source_size_preview`]). For AVIF
/// they are 1 and 2, so its next row is 3. For JXL they are 2 and 1.
const fn still_params(tier: DerivativeTier, format: DerivativeFormat) -> Option<u16> {
    match (tier, format) {
        (DerivativeTier::Preview, DerivativeFormat::Jxl) => Some(2),
        (
            DerivativeTier::Thumbnail | DerivativeTier::Preview,
            DerivativeFormat::Jxl | DerivativeFormat::Avif | DerivativeFormat::WebP,
        ) => Some(1),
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

/// Judge the generator of the still derivative `core` describes. `None` for one this build makes no
/// such derivative of: an embedding, a video preview, or the `original` marker.
#[must_use]
pub fn still_standing(core: &DerivativeCore) -> Option<GeneratorStanding> {
    let tier = match core.role {
        DerivativeRole::Thumbnail => DerivativeTier::Thumbnail,
        DerivativeRole::Preview => DerivativeTier::Preview,
        DerivativeRole::Embedding => return None,
    };
    let format = DerivativeFormat::parse(&core.format)?;
    let current = still_generator(tier, format)?;
    let Some(made_by) = core.generator else {
        return Some(GeneratorStanding::Outdated);
    };
    let listed = made_by.family == current.family
        && (1..=current.version).contains(&made_by.version)
        && (1..=current.params).contains(&made_by.params)
        && !is_source_size_preview(tier, format, made_by.params);
    Some(if made_by == current {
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
    /// backfill that adds the AVIF variant to an asset that already has a JXL thumbnail extends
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
/// - if the tier caps the long edge and the source is **not larger** than the cap, a single
///   `format = "original"` manifest is signed as a *reference* to the original blob (no bytes,
///   nothing encrypted, committing to [`DerivativeContext::original`]) — the
///   redundant-derivative sentinel from the contract, never a re-encode;
/// - otherwise the frame is downscaled to the tier, encoded to each encodable format of
///   [`DerivativeFormat::STILL_DELIVERY_ORDER`], and **encrypted** through
///   [`DerivativeContext::sealer`] before its manifest is signed over the ciphertext's address;
///   the formats with no encoder here are recorded as deferrals, and so is any single pair whose
///   encoder refuses or panics on the frame — the tier's other formats, and the other tiers,
///   still run.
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

/// Every variant the tier table commits `tiers` to, in the order they are made.
#[must_use]
pub fn still_variants(tiers: &[DerivativeTier]) -> Vec<StillVariant> {
    tiers
        .iter()
        .flat_map(|tier| DerivativeFormat::STILL_DELIVERY_ORDER.map(|format| (*tier, format)))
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

    /// Drop what was made of `tier`, so that none of it is signed.
    pub fn leave_out(&mut self, tier: DerivativeTier) {
        self.encoded.retain(|(made, _, _)| *made != tier);
    }
}

/// Encode the `wanted` variants of `decoded`, as [`generate_still_derivatives`] describes. A tier
/// that the source is within gives the one `original` marker, whichever formats of it are wanted.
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
    let source_long_edge = decoded.width().max(decoded.height());

    for of_tier in wanted.chunk_by(|a, b| a.0 == b.0) {
        let tier = of_tier[0].0;
        if let Some(cap) = tier.max_long_edge()
            && source_long_edge <= cap
        {
            tracing::debug!(
                %tier,
                source_long_edge,
                cap,
                "media: source is within the tier cap; the `original` sentinel stands for it"
            );
            out.encoded
                .push((tier, DerivativeFormat::Original, Vec::new()));
            continue;
        }

        let work = match tier.max_long_edge() {
            Some(cap) => downscale_rgba8(&decoded.image, cap),
            None => decoded.image.clone(),
        };
        for &(_, format) in of_tier {
            if !format.is_encodable() {
                // Nothing is wrong with the photo: no build encodes WebP, so this is said of each one.
                tracing::debug!(
                    %tier,
                    %format,
                    "media: no encoder for this (tier, format) in this build; the tier still \
                     ships its encodable variants and this pair is backfillable"
                );
                out.deferred.push((tier, format));
                continue;
            }
            // Guarded: the encoders here are a pre-1.0 Rust crate or a C/C++ library behind
            // a pre-1.0 binding, and a panic inside one must not abort an import that may hold the
            // only copy of a file. The stage name makes a caught unwind attributable to the encoder
            // rather than to the decoder that ran before it.
            //
            // A refusal here is **this pair's** failure, not the asset's: one encoder can refuse a
            // frame that the other takes. The pair is recorded as a deferral — backfillable like
            // any other — and the tier's remaining formats still run. Only a call that produced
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
/// thumbnail tier as AVIF, which every build encodes. Unsigned and unencrypted, so it is never
/// stored as a derivative and never leaves the device.
///
/// # Errors
///
/// [`MediaError::Encode`] or [`MediaError::DecoderPanic`] when the encoder refuses the frame.
pub fn provisional_thumbnail(decoded: &DecodedImage) -> Result<Vec<u8>, MediaError> {
    let (tier, format) = (DerivativeTier::Thumbnail, DerivativeFormat::Avif);
    super::decode::guarded("provisional thumbnail", || {
        let cap = tier.max_long_edge().unwrap_or(u32::MAX);
        encode(&downscale_rgba8(&decoded.image, cap), format, tier)
    })
}

/// Encode a tier-sized RGBA8 frame to `format`, at the tier's quality.
///
/// No derivative carries metadata: the source's EXIF holds a GPS fix, and a thumbnail is the
/// derivative served widest. A test asserts the absence.
pub(super) fn encode(
    frame: &RgbaImage,
    format: DerivativeFormat,
    tier: DerivativeTier,
) -> Result<Vec<u8>, MediaError> {
    match format {
        #[cfg(feature = "media-linked-codecs")]
        DerivativeFormat::Jxl => encode_jxl(frame, tier),
        DerivativeFormat::Avif => encode_avif(frame, tier),
        // Unreachable: `is_encodable` gates the call, and `Original` never routes here at all
        // (it carries no bytes). Kept as a typed refusal rather than a panic so a future
        // widening that forgets an arm degrades to a reported failure. Reported as
        // `Encode { format }` and not `UnsupportedFormat`, because the latter names a
        // `StillFormat` and there is no still format at fault here — the caller asked for a
        // *derivative* format this build cannot write, and the message has to say which.
        #[cfg(not(feature = "media-linked-codecs"))]
        DerivativeFormat::Jxl => Err(no_encoder(format)),
        DerivativeFormat::WebP
        | DerivativeFormat::Mp4
        | DerivativeFormat::SegmentIndex
        | DerivativeFormat::Segment
        | DerivativeFormat::Original => Err(no_encoder(format)),
    }
}

fn no_encoder(format: DerivativeFormat) -> MediaError {
    MediaError::Encode {
        format,
        detail: "this build links no encoder for this derivative format".to_string(),
    }
}

/// The lossy master: libjxl, at the Butteraugli distance libjxl's own
/// `JxlEncoderDistanceFromQuality` gives the tier's JPEG-style quality (`jxl_distance`).
#[cfg(feature = "media-linked-codecs")]
fn encode_jxl(frame: &RgbaImage, tier: DerivativeTier) -> Result<Vec<u8>, MediaError> {
    jxl_at_quality(frame, tier.quality()).map_err(|e| MediaError::Encode {
        format: DerivativeFormat::Jxl,
        detail: e.to_string(),
    })
}

/// `frame` as a lossy JXL that declares sRGB and carries no metadata. Effort 7 is libjxl's own
/// default.
#[cfg(feature = "media-linked-codecs")]
pub(super) fn jxl_at_quality(
    frame: &RgbaImage,
    quality: f32,
) -> Result<Vec<u8>, gamut_core::Error> {
    use gamut_core::{Dimensions, EncodeImage as _, ImageRef, Rgb8};
    use gamut_jxl::{Distance, Effort, JxlEncoder};

    let rgb = rgb8(frame);
    let size = Dimensions::new(frame.width, frame.height)?;
    let mut bytes = Vec::new();
    JxlEncoder::lossy(Distance::new(jxl_distance(quality))?)
        .with_effort(Effort::Squirrel)
        .encode_image(ImageRef::<Rgb8>::new(&rgb, size)?, &mut bytes)?;
    Ok(bytes)
}

/// The delivery variant, in every `media` build, by gamut's pure-Rust encoder. The release is an
/// earlier one than rawshift decodes with, so it takes that release's `gamut_core_2`. The later
/// encoder takes about 15 times as long at its fastest setting and 60 times at its default (the pin
/// comment in `capsule-core/Cargo.toml`).
///
/// `quality` is the same 0..=100 scale, so the tier's value converts exactly (50 and 70).
fn encode_avif(frame: &RgbaImage, tier: DerivativeTier) -> Result<Vec<u8>, MediaError> {
    let refused = |e: gamut_core_2::Error| MediaError::Encode {
        format: DerivativeFormat::Avif,
        detail: e.to_string(),
    };
    let rgb = rgb8(frame);
    let size = Dimensions::new(frame.width, frame.height).map_err(refused)?;
    let image = ImageRef::<Rgb8>::new(&rgb, size).map_err(refused)?;
    let mut bytes = Vec::new();
    AvifEncoder::lossy(tier.quality() as u8)
        .encode_image(image, &mut bytes)
        .map_err(refused)?;
    Ok(bytes)
}

/// The Butteraugli distance libjxl's `JxlEncoderDistanceFromQuality` gives a JPEG-style
/// `quality`, since gamut's encoder takes a distance. q=50 is 4.6 and q=70 is 2.8; the result is
/// clamped into the `(0.0, 25.0]` range `Distance` accepts.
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
/// `pub(super)` so the module's tests can exercise the chaining directly. That is not test
/// convenience for its own sake: a build without `media-linked-codecs` encodes exactly one still
/// format, so there a single call to [`generate_still_derivatives`] produces one manifest per
/// role and the multi-link case — the part of the chain that can actually be wrong — is
/// unreachable through the public entry point.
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
