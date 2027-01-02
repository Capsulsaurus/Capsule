//! The one `lifecycle` file that reaches [`capsule_core::media`]: decode a still once at import and
//! derive everything that needs pixels.
//!
//! # Why this is not feature-gated
//!
//! `capsule-library` depends on `capsule-core` with its default features, and `native` (the
//! default) *implies* `media`, so a build that compiles this file always has the codec stack. The
//! builds that drop `media` (`capsule-wasm`, and `capsule-server` as a normal dependency, both
//! `default-features = false`) do not link the library at all. A `#[cfg(feature = "media")]` here
//! would therefore guard nothing while making every signature read as optional; if the
//! implication is ever removed, this file fails to compile, which is the right way for that
//! decision to surface.
//!
//! # Never fails the import
//!
//! Capsule is a backup tool. Every path below degrades to "the original is imported signed,
//! encrypted and `verify_asset`-accepting, without a placeholder or a thumbnail" and records
//! **why** in the returned [`DerivativeStatus`]. The only errors that propagate are the ones
//! that mean the *workspace* is broken — a missing album, a signer that refused — not the ones
//! that mean the pixels were unreadable.

#[cfg(test)]
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use capsule_core::cbor;
use capsule_core::crypto::encryption::{
    AssetEncryption, Spent, StreamId, encrypt_asset_rekey, rederive_asset_vec,
};
use capsule_core::crypto::hash::{self, Hash32};
use capsule_core::crypto::keys::{Amk, AmkVersion};
use capsule_core::crypto::primitives::{CRYPTO_SUITE_ID, PROTOCOL_VERSION};
use capsule_core::crypto::provenance::{DerivativeManifest, DerivativeRole, KeyMode, ManifestCore};
use capsule_core::derivative_format::{DerivativeFormat, is_original_marker, original_satisfies};
use capsule_core::lqip::Lqip;
use capsule_core::media::{
    DecodedImage, DerivativeContext, DerivativeSealer, DerivativeTier, EncodedStill,
    GeneratedDerivative, MediaError, SealedDerivative, StillDerivatives, StillFormat,
    decode_guarded, encode_still_derivatives, guarded, provisional_thumbnail,
    sign_still_derivatives, still_variants,
};
use capsule_core::sidecar::sidecar_v1::{Dimensions, Lqip as SidecarLqip};
use uuid::Uuid;

use super::upload::{derivative_role_name, read_derivative_bytes};
use super::{
    AlbumKeys, AssetState, DerivativeStatus, LifecycleError, Previews, Result, Workspace, media_dir,
};
use crate::decoder::SystemDecoder;
use crate::exif::ExifExtract;
use crate::utils::paths::{write_durable, write_replaceable};

pub(crate) mod ahead;
mod missing;
mod record;

pub use missing::{MissingDerivatives, MissingEvent};
pub(super) use record::DerivativeRecord;

/// The file under import, as [`prepare_still`](Workspace::prepare_still) needs to see it.
///
/// A parameter object rather than four positional arguments: these four are one thing — the
/// bytes on the way in and what the scanner already learned about them — and they are always
/// passed together. The alternative was silencing `clippy::too_many_arguments`, which would have
/// hidden that the signature had grown two *kinds* of input (the file, and the crypto identity
/// it commits under) without saying so.
pub(super) struct StillSource<'a> {
    /// The file's bytes — or only its head, when the import did not hold the file: one whose
    /// head names no still this build decodes (the decoder's gate reads no further before
    /// refusing, so the status is the same), or a decodable still too large to hold.
    pub(super) plaintext: &'a [u8],
    /// The file's full size. Larger than `plaintext` exactly when only the head was passed.
    pub(super) size: u64,
    /// Its lowercase extension without the dot, `""` when it has none.
    pub(super) ext: &'a str,
    /// Where it came from — for logs only; the bytes above are authoritative. An adopted guest
    /// drop has no path, so it passes a `drop:{id}` label instead.
    pub(super) src: &'a Path,
    /// What `capsule_core::exif` read off it, the fallback for dimensions. An adopted drop
    /// passes the empty extract: its bytes arrive in memory and nothing has scanned them.
    pub(super) exif: &'a ExifExtract,
}

/// Everything one still yields in a single decode pass: the sidecar fields, the signed
/// derivatives to persist after the durable commit, and the reason for anything missing.
pub(super) struct PreparedStill {
    /// The format detection identified, if the bytes are a still Capsule models. Drives the
    /// sidecar's `content_type` from the *header* rather than from the file name.
    pub(super) format: Option<StillFormat>,
    /// Pixel dimensions when the still decoded, EXIF dimensions otherwise, `None` if neither.
    ///
    /// Decoded pixels win over EXIF because they are post-orientation: a quarter-turned JPEG's
    /// EXIF `PixelXDimension` is its *stored* width, which is transposed relative to what a
    /// viewer shows.
    pub(super) dimensions: Option<Dimensions>,
    /// The sidecar LQIP, present only when the still decoded.
    pub(super) lqip: Option<SidecarLqip>,
    /// Signed thumbnail derivatives, to be written after the asset's own files.
    pub(super) derivatives: Vec<GeneratedDerivative>,
    /// How many `(tier, format)` pairs the tier table commits to and this build cannot encode.
    pub(super) deferred_formats: usize,
    /// Whether derivatives were generated, and if not, why.
    pub(super) status: DerivativeStatus,
    /// What the decoder said of a still it did not read.
    pub(super) not_decoded: Option<String>,
    /// Whether the preview was left for later ([`Previews::Later`]).
    pub(super) preview_to_make: bool,
}

impl PreparedStill {
    /// The outcome for bytes that yielded no pixels: EXIF dimensions only, no LQIP, no
    /// derivatives, and `status` carrying which of the reasons it was.
    pub(super) fn undecoded(
        format: Option<StillFormat>,
        exif_dimensions: Option<Dimensions>,
        status: DerivativeStatus,
    ) -> Self {
        Self {
            format,
            dimensions: exif_dimensions,
            lqip: None,
            derivatives: Vec::new(),
            deferred_formats: 0,
            status,
            not_decoded: None,
            preview_to_make: false,
        }
    }
}

/// A still's pixels, or why there are none: the half of [`PreparedStill`] that needs no key, so an
/// import can show the picture before the original is sealed.
pub(super) struct DecodedStill {
    /// [`StillSource::src`], for the logs of what comes after.
    src: PathBuf,
    sniffed: Option<StillFormat>,
    exif_dimensions: Option<Dimensions>,
    /// The frame, or the reason the asset gets no derivatives.
    pub(super) decoded: std::result::Result<DecodedImage, DerivativeStatus>,
    /// What the decoder said, where that is [`DerivativeStatus::DecodeFailed`].
    pub(super) not_decoded: Option<String>,
}

impl DecodedStill {
    /// `source` in a `format` that is not to be decoded here. The asset gets no derivatives.
    fn left_undecoded(source: &StillSource<'_>, format: StillFormat) -> Self {
        Self {
            src: source.src.to_path_buf(),
            sniffed: Some(format),
            exif_dimensions: None,
            decoded: Err(DerivativeStatus::DeferredNoCodec),
            not_decoded: None,
        }
    }

    /// Everything the pixels are needed for: the placeholder and the encoded tiers. It needs no key,
    /// so it can be done on any thread.
    pub(super) fn derive(&self, previews: Previews) -> DerivedStill {
        let pixels = self
            .decoded
            .as_ref()
            .map_err(|status| *status)
            .map(|decoded| {
                let preview_to_make = previews == Previews::Later && !preview_is_original(decoded);
                let tiers = if preview_to_make {
                    &[DerivativeTier::Thumbnail][..]
                } else {
                    DerivativeTier::GENERATED
                };
                DerivedPixels {
                    format: decoded.format,
                    width: decoded.width(),
                    height: decoded.height(),
                    orientation: decoded.orientation_applied,
                    lqip: lqip_from(decoded, &self.src),
                    encoded: encode_still_derivatives(decoded, &still_variants(tiers)),
                    preview_to_make,
                }
            });
        DerivedStill {
            src: self.src.clone(),
            sniffed: self.sniffed,
            exif_dimensions: self.exif_dimensions.clone(),
            pixels,
            not_decoded: self.not_decoded.clone(),
        }
    }
}

/// Whether the original is itself the preview, so that there is none to encode.
fn preview_is_original(decoded: &DecodedImage) -> bool {
    original_satisfies(
        DerivativeRole::Preview,
        decoded.format.mime(),
        decoded.width(),
        decoded.height(),
    )
}

/// What [`DecodedStill::derive`] made of a still. Only the sealing and the signatures are missing.
pub(super) struct DerivedStill {
    src: PathBuf,
    sniffed: Option<StillFormat>,
    exif_dimensions: Option<Dimensions>,
    pixels: std::result::Result<DerivedPixels, DerivativeStatus>,
    not_decoded: Option<String>,
}

/// What a decoded frame gave.
struct DerivedPixels {
    format: StillFormat,
    width: u32,
    height: u32,
    orientation: u16,
    lqip: Option<SidecarLqip>,
    encoded: std::result::Result<EncodedStill, MediaError>,
    preview_to_make: bool,
}

/// The picture to show while the original of `decoded` is sealed. Where the thumbnail tier is
/// encoded already, it is that one's bytes.
pub(super) fn provisional_of(
    decoded: &DecodedImage,
    derived: Option<&DerivedStill>,
) -> std::result::Result<Vec<u8>, MediaError> {
    let encoded = derived
        .and_then(|derived| derived.pixels.as_ref().ok())
        .and_then(|pixels| pixels.encoded.as_ref().ok())
        .and_then(|still| still.bytes(DerivativeTier::Thumbnail, DerivativeFormat::STILL_MADE));
    encoded.map_or_else(
        || provisional_thumbnail(decoded),
        |bytes| Ok(bytes.to_vec()),
    )
}

/// Whether a guest sealed the original `core` names. Its key is then wrapped for the album, and its
/// blob names no epoch. The other wrapped keys are those of a photo in several albums, whose blob
/// names the epoch it was sealed at in the first; an entry made of a guest's file names none either.
fn sealed_by_guest(core: &ManifestCore) -> bool {
    core.key_mode == KeyMode::Wrapped && core.sealed_epoch.is_none()
}

impl AssetState {
    /// Whether the original came through an upload link, so that someone outside the account chose
    /// its bytes. No decoder outside this program may read them
    /// ([Thumbnails](https://docs/design/thumbnails/#decode-and-encode-limits), B5).
    #[must_use]
    pub fn is_from_guest(&self) -> bool {
        let head = self.chain.records().last();
        head.is_some_and(|record| sealed_by_guest(&record.manifest.core))
    }

    /// Whether the original, a still of `format`, is not to be decoded: it is a guest's, and this
    /// build would give it to the platform's decoder.
    pub(crate) fn is_withheld(&self, format: StillFormat) -> bool {
        format.needs_platform_decoder() && self.is_from_guest()
    }
}

/// [`decode_still`] for the original `core` names, unless a guest sealed it and the platform's
/// decoder would read it.
pub(super) fn decode_original(source: &StillSource<'_>, core: &ManifestCore) -> DecodedStill {
    decode_from(source, sealed_by_guest(core))
}

/// [`decode_still`] for a file a guest chose, unless the platform's decoder would read it.
pub(super) fn decode_guests(source: &StillSource<'_>) -> DecodedStill {
    decode_from(source, true)
}

fn decode_from(source: &StillSource<'_>, from_guest: bool) -> DecodedStill {
    match StillFormat::detect(source.plaintext, source.ext) {
        Some(format) if from_guest && format.needs_platform_decoder() => {
            tracing::info!(
                path = %source.src.display(),
                %format,
                "derivatives: a guest's file is not given to the platform's decoder; it gets no \
                 thumbnail"
            );
            DecodedStill::left_undecoded(source, format)
        }
        _ => decode_still(source),
    }
}

/// Decode `source` once, behind the pixel budget and the panic boundary. Never fails: bytes that
/// yield no pixels carry the reason instead.
pub(super) fn decode_still(source: &StillSource<'_>) -> DecodedStill {
    let StillSource {
        plaintext,
        size,
        ext,
        src,
        exif,
    } = *source;
    let exif_dimensions = exif
        .width
        .zip(exif.height)
        .map(|(width, height)| Dimensions {
            width,
            height,
            unknown: Default::default(),
        });
    // Detected here as well as inside the decoder so the sidecar's `content_type` is
    // header-derived even for a format with no codec: a HEIC is `image/heic` in the sidecar
    // whether or not this build can read its pixels.
    let sniffed = StillFormat::detect(plaintext, ext);
    if (plaintext.len() as u64) < size && sniffed.is_some_and(SystemDecoder::reads) {
        // The importer declined to hold a file this large for the decoder. Reported as a
        // failed decode, the bucket a still over the pixel budget lands in too: a
        // supported format that produced no derivative, worth someone looking at.
        tracing::warn!(
            path = %src.display(),
            format = ?sniffed,
            size,
            "derivatives: a still too large to hold for decoding; the original is imported \
             signed and encrypted, but without a thumbnail or LQIP"
        );
        return DecodedStill {
            src: src.to_path_buf(),
            sniffed,
            exif_dimensions,
            decoded: Err(DerivativeStatus::DecodeFailed),
            not_decoded: Some("the file is too large to decode".to_owned()),
        };
    }

    let mut not_decoded = None;
    let decoded = decode_with_this_build(plaintext, ext).map_err(|error| {
        let status = classify(&error, src, sniffed);
        not_decoded = (status == DerivativeStatus::DecodeFailed).then(|| error.in_plain_words());
        status
    });
    DecodedStill {
        src: src.to_path_buf(),
        sniffed,
        exif_dimensions,
        decoded,
        not_decoded,
    }
}

fn decode_with_this_build(
    plaintext: &[u8],
    ext: &str,
) -> std::result::Result<DecodedImage, MediaError> {
    #[cfg(test)]
    if NO_CODEC.with(Cell::get)
        && let Some(format) = StillFormat::detect(plaintext, ext)
    {
        return Err(MediaError::UnsupportedFormat {
            format,
            op: capsule_core::media::FormatOp::Decode,
        });
    }
    decode_guarded(&SystemDecoder, plaintext, ext)
}

#[cfg(test)]
thread_local! {
    static NO_CODEC: Cell<bool> = const { Cell::new(false) };
}

/// Run `body` as a build that has no codec, on this thread.
#[cfg(test)]
pub(super) fn without_codecs<T>(body: impl FnOnce() -> T) -> T {
    NO_CODEC.with(|off| off.set(true));
    let out = body();
    NO_CODEC.with(|off| off.set(false));
    out
}

/// Map a decode failure onto the status the run summary counts, logging the distinction that
/// makes the two reasons useful.
fn classify(error: &MediaError, src: &Path, format: Option<StillFormat>) -> DerivativeStatus {
    match error {
        MediaError::UnsupportedFormat { format, op } => {
            tracing::warn!(
                path = %src.display(),
                %format,
                op = op.as_str(),
                supported = ?capsule_core::media::SUPPORTED_STILL_FORMATS,
                "derivatives: no codec for this format in this build; the original is imported \
                 signed and encrypted, but without a thumbnail or LQIP until the codec lands. \
                 Derivatives are backfillable from the stored original"
            );
            DerivativeStatus::DeferredNoCodec
        }
        MediaError::NotAStillImage => {
            tracing::debug!(
                path = %src.display(),
                "derivatives: not a still image Capsule models; nothing to decode"
            );
            DerivativeStatus::NotAKnownStill
        }
        // Everything else is a format we *do* support failing on these particular bytes — a
        // real problem worth investigating, not an expected gap.
        error => {
            tracing::warn!(
                path = %src.display(),
                ?format,
                %error,
                "derivatives: a supported format failed to decode; the original is imported \
                 signed and encrypted, but without a thumbnail or LQIP"
            );
            DerivativeStatus::DecodeFailed
        }
    }
}

/// Compute the sidecar LQIP from a decoded frame.
///
/// From the **full-resolution, orientation-applied** frame, never from the thumbnail:
/// chromahash averages the whole frame down itself, so pre-resizing would change the signed bytes
/// ([`capsule_core::lqip`]).
fn lqip_from(decoded: &DecodedImage, src: &Path) -> Option<SidecarLqip> {
    // Guarded because `chromahash` is pre-1.0 too and its own `encode` panics on a zero
    // dimension or a length mismatch. `Lqip::encode` checks both, so this is belt and braces —
    // but it is what makes the module's "no codec can abort an import" claim true rather than
    // nearly true.
    let encoded = guarded("lqip", || {
        Lqip::encode(
            decoded.width(),
            decoded.height(),
            &decoded.image.rgba,
            decoded.gamut,
        )
        .map_err(|e| MediaError::Decode {
            format: decoded.format,
            detail: format!("LQIP encode: {e}"),
        })
    });
    match encoded {
        Ok(lqip) => Some(lqip.to_sidecar()),
        Err(error) => {
            // A decoded frame satisfies both of `encode`'s preconditions by construction, so
            // this is unreachable rather than expected — logged as such, and never fatal.
            tracing::warn!(
                path = %src.display(),
                %error,
                "derivatives: a decoded frame was rejected by the LQIP encoder; importing \
                 without a placeholder"
            );
            None
        }
    }
}

/// What an asset's existing derivative bundle constrains about the next generation.
///
/// One read, two facts, because both come off the same file and both are needed together.
pub(super) struct ExistingDerivatives {
    /// The current head of each role's chain. Empty when the asset has no bundle yet, which is
    /// every import: a create starts each role's chain. It is a **regeneration** — the `#437`
    /// backfill that adds a second format to an asset that already has one — that needs this,
    /// and it needs it to be right the first time, because a forked chain is not something a
    /// later run can repair.
    ///
    /// The link is SHA-256 over the manifest's canonical CBOR, signatures included: the same
    /// content-hash link the asset provenance chain uses.
    pub(super) heads: HashMap<DerivativeRole, Hash32>,
    /// Every sealing of a derivative of this asset, by its epoch and key commitment. Derivatives
    /// share the original's id, so the next one refuses all of these too ([`Spent`]).
    pub(super) sealed: Vec<(AmkVersion, Hash32)>,
}

/// Read `asset_id`'s persisted derivative bundle in the folder `dir`, if it has one.
///
/// A bundle that cannot be read yields the empty answer *and a warning*: treating it as "no
/// constraints" is the safe direction for the chain (a role restarts) but the unsafe one for keys,
/// so the warning says which risk is being taken.
pub(super) fn existing_derivatives(dir: &Path, asset_id: Uuid) -> ExistingDerivatives {
    let record = DerivativeRecord::read(dir, asset_id).unwrap_or_else(|reason| {
        tracing::warn!(
            %asset_id,
            %reason,
            "derivatives: unreadable bundle; every role's chain restarts and no key used before can \
             be excluded from the next draw"
        );
        DerivativeRecord::default()
    });
    ExistingDerivatives::of(&record.manifests())
}

impl ExistingDerivatives {
    fn of(manifests: &[DerivativeManifest]) -> Self {
        // Generation order is the chain order, so the last manifest of a role is that role's head.
        let mut heads = HashMap::new();
        let mut sealed = Vec::new();
        for manifest in manifests {
            let epoch = manifest.core.amk_version.unwrap_or(AmkVersion(0));
            sealed.push((epoch, manifest.core.key_commitment));
            if is_original_marker(manifest) {
                // It is never sent, so a link that named it would name nothing a receiver can find.
                continue;
            }
            match cbor::to_canonical_vec(manifest) {
                Ok(canonical) => {
                    heads.insert(manifest.core.role, hash::hash_bytes(&canonical));
                }
                Err(error) => tracing::warn!(
                    %error,
                    "derivatives: a persisted manifest did not re-serialise; its role's chain \
                     restarts rather than linking to something unverifiable"
                ),
            }
        }
        Self { heads, sealed }
    }
}

/// What the derivatives of one asset are sealed with.
struct Sealing<'a> {
    /// The key of the album's current epoch.
    amk: &'a Amk,
    /// What the original's own manifest commits to.
    original: SealedDerivative,
    /// The sealings the original has had.
    spent: Spent,
}

/// The album-key half of derivative generation: `media` produces the bytes, this encrypts them.
///
/// One [`encrypt_asset_rekey`] per derivative under the **source asset's** `file_id`
/// and the album's current AMK, so every derivative gets its own file key per the encryption
/// doc's per-file derivation. The ciphertext is deliberately dropped: the client keeps the
/// plaintext derivative on disk (the local gallery paints it) and re-derives the ciphertext at
/// push time from the recorded prefix, exactly as it already does for the original.
///
/// `spent` starts as the original's sealing and every one in the existing bundle, and each new
/// derivative joins it, so no key and nonce of this id is used twice.
struct AlbumSealer<'a> {
    amk: &'a Amk,
    asset_id: Uuid,
    /// `RefCell` because [`DerivativeSealer`] takes `&self`: the seam is shared, and each seal has
    /// to see what the last one used.
    spent: RefCell<Spent>,
}

/// Test-only fault injection for the sealer.
///
/// The two failure paths decision 22 and decision 23 turn on — a codec refusing a frame the
/// decoder accepted, and a codec *panicking* on one — cannot be produced from real bytes on
/// demand, and testing them anywhere but through `import_asset_with` proves nothing about the
/// property that matters: that **the asset still commits**. So the fault is injected at the one
/// point inside the real import path where a codec failure originates.
///
/// `#[cfg(test)]`, so it does not exist in a release build at all — not a disabled branch, not a
/// dead field, absent. A thread-local rather than a parameter because threading an `Option<&dyn
/// DerivativeSealer>` through `prepare_still` would put a test seam in a production signature;
/// nextest runs each test in its own process, so there is nothing for it to leak into.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(super) enum SealerFault {
    /// A codec refuses the frame — an `Encode`-class error, which decision 22 degrades.
    Refuse,
    /// A pre-1.0 codec panics — which decision 23's guard has to catch.
    Panic,
}

#[cfg(test)]
thread_local! {
    static SEALER_FAULT: RefCell<Option<SealerFault>> = const { RefCell::new(None) };
}

/// Run `body` with `fault` injected into every seal, restoring the previous state after.
#[cfg(test)]
pub(super) fn with_sealer_fault<T>(fault: SealerFault, body: impl FnOnce() -> T) -> T {
    SEALER_FAULT.with(|slot| *slot.borrow_mut() = Some(fault));
    let out = body();
    SEALER_FAULT.with(|slot| *slot.borrow_mut() = None);
    out
}

impl DerivativeSealer for AlbumSealer<'_> {
    fn seal(&self, plaintext: &[u8]) -> std::result::Result<SealedDerivative, MediaError> {
        #[cfg(test)]
        if let Some(fault) = SEALER_FAULT.with(|slot| *slot.borrow()) {
            match fault {
                // Deliberately **not** `Sign`: this stands in for a codec refusing pixels, which
                // decision 22 degrades to `DecodeFailed` rather than propagating.
                SealerFault::Refuse => {
                    return Err(MediaError::Encode {
                        format: capsule_core::derivative_format::DerivativeFormat::Jxl,
                        detail: "injected codec refusal".into(),
                    });
                }
                SealerFault::Panic => panic!("injected codec panic on an accepted frame"),
            }
        }

        // Any failure here is the workspace's and not this asset's: a broken random source, a bound
        // reached, or bytes that do not open again. Hence `Sign`, which decision 22 propagates
        // rather than writing one derivative fewer.
        let mut spent = self.spent.borrow_mut();
        let (enc, _ciphertext, _file_key) =
            encrypt_asset_rekey(self.amk, &self.asset_id, plaintext, &mut spent).map_err(|e| {
                MediaError::Sign {
                    detail: format!("sealing the derivative: {e}"),
                }
            })?;
        Ok((&enc).into())
    }
}

impl Workspace {
    /// Decode the still once and derive: the `content_type`, pixel `dimensions`, the sidecar
    /// `lqip`, and the signed thumbnail derivatives. All are attached before the sidecar is
    /// sealed, per the pipeline's Execute step.
    ///
    /// **Never fails over unreadable pixels.** A still this build cannot decode still commits as
    /// a signed, encrypted original — it falls back to EXIF dimensions with no LQIP and no
    /// derivatives, and the returned [`DerivativeStatus`] says which reason applied so the
    /// caller can report the gap instead of it being invisible.
    #[tracing::instrument(
        level = "debug",
        skip_all,
        fields(asset_id = %asset_id, src = %still.src.display())
    )]
    pub(super) fn prepare_still(
        &self,
        still: DecodedStill,
        asset_id: Uuid,
        album_id: Uuid,
        capture_utc: i64,
        amk: &Amk,
        original: &AssetEncryption,
    ) -> Result<PreparedStill> {
        let month = media_dir(&self.root, capture_utc);
        let existing = existing_derivatives(&month, asset_id);
        self.sign_still(
            still.derive(Previews::Now),
            asset_id,
            album_id,
            amk,
            original,
            existing,
        )
    }

    /// [`prepare_still`](Self::prepare_still) over a caller-supplied [`ExistingDerivatives`]
    /// rather than the bundle on disk.
    ///
    /// The one caller that needs it is the stale-epoch re-seal
    /// ([`reseal_create`](Self::reseal_create)): its derivatives start **fresh chains** at the
    /// album's current epoch, because the ones on disk were sealed under a key the album has
    /// moved past and were never published, so nothing may link to them. It still hands in every
    /// sealing the asset has had, so the reuse refusal covers them.
    pub(super) fn prepare_still_with(
        &self,
        still: DecodedStill,
        asset_id: Uuid,
        album_id: Uuid,
        amk: &Amk,
        original: &AssetEncryption,
        existing: ExistingDerivatives,
    ) -> Result<PreparedStill> {
        let derived = still.derive(Previews::Now);
        self.sign_still(derived, asset_id, album_id, amk, original, existing)
    }

    /// Seal and sign what [`DecodedStill::derive`] made: the part of
    /// [`prepare_still_with`](Self::prepare_still_with) that needs the album's keys.
    pub(super) fn sign_still(
        &self,
        still: DerivedStill,
        asset_id: Uuid,
        album_id: Uuid,
        amk: &Amk,
        original: &AssetEncryption,
        existing: ExistingDerivatives,
    ) -> Result<PreparedStill> {
        let DerivedStill {
            src,
            sniffed,
            exif_dimensions,
            pixels,
            not_decoded,
        } = still;
        let DerivedPixels {
            format,
            width,
            height,
            orientation,
            lqip,
            encoded,
            preview_to_make,
        } = match pixels {
            Ok(pixels) => pixels,
            Err(status) => {
                return Ok(PreparedStill {
                    not_decoded,
                    ..PreparedStill::undecoded(sniffed, exif_dimensions, status)
                });
            }
        };

        let dimensions = Some(Dimensions {
            width,
            height,
            unknown: Default::default(),
        });
        if let (Some(pixels), Some(exif_dims)) = (dimensions.as_ref(), exif_dimensions.as_ref())
            && pixels != exif_dims
        {
            // Not an error: EXIF dimensions are pre-orientation and are frequently stale after
            // an edit. Logged because a surprising sidecar dimension is otherwise unexplainable
            // after the fact.
            tracing::debug!(
                asset_id = %asset_id,
                pixel_width = pixels.width,
                pixel_height = pixels.height,
                exif_width = exif_dims.width,
                exif_height = exif_dims.height,
                orientation,
                "derivatives: decoded dimensions differ from EXIF; the pixels are authoritative"
            );
        }

        // The original is a file of this id too.
        let mut spent = Spent::new(AmkVersion(self.album(&album_id)?.current_epoch));
        spent.add(AmkVersion(original.key_epoch), original.key_commitment);
        // Not propagated unless the workspace is at fault. A codec refusing a frame the decoder
        // just produced is a real defect, but it is this asset's derivative that is broken: the
        // signed original, its dimensions and its placeholder are all still right, and failing the
        // import would trade a missing thumbnail for a missing backup. A refusal on *some* pairs
        // never reaches here, because it is a deferral and the rest ship. So this is the asset with
        // no derivative at all, reported as `DecodeFailed`, "a supported path produced no derivative
        // and somebody should look at it", and the run summary counts it.
        let sealing = Sealing {
            amk,
            original: original.into(),
            spent,
        };
        let signed = match encoded {
            Ok(encoded) => self.sign_encoded(encoded, asset_id, album_id, sealing, existing)?,
            Err(error) => Err(error),
        };
        let (derivatives, deferred_formats, status) = match signed {
            Ok(made) => (
                made.generated,
                made.deferred.len(),
                DerivativeStatus::Decoded,
            ),
            // **A signing fault is the workspace's, not this asset's.** A hardware signer that
            // refuses, or a missing epoch write-tier key, is the same fault that would stop the
            // asset's own manifest being authored — degrading it to "no thumbnail" would hide a
            // broken workspace behind a cosmetic gap. It propagates.
            Err(error @ MediaError::Sign { .. }) => {
                tracing::error!(
                    asset_id = %asset_id,
                    path = %src.display(),
                    %error,
                    "derivatives: the workspace could not author a signed derivative record"
                );
                return Err(LifecycleError::Io(format!("derivative signing: {error}")));
            }
            Err(error) => {
                tracing::warn!(
                    asset_id = %asset_id,
                    path = %src.display(),
                    %format,
                    width,
                    height,
                    %error,
                    "derivatives: the still decoded but no derivative could be produced from it; \
                     the original, its dimensions and its placeholder are committed regardless"
                );
                (Vec::new(), 0, DerivativeStatus::DecodeFailed)
            }
        };
        Ok(PreparedStill {
            format: Some(format),
            dimensions,
            lqip,
            derivatives,
            deferred_formats,
            status,
            not_decoded,
            preview_to_make: preview_to_make && status == DerivativeStatus::Decoded,
        })
    }

    /// Seal and sign `encoded` as derivatives of `asset_id` at its album's current epoch, after what
    /// `existing` holds. The inner error is the codec's or the signer's.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::AlbumReadOnly`] when this device holds no write key of the album.
    fn sign_encoded(
        &self,
        encoded: EncodedStill,
        asset_id: Uuid,
        album_id: Uuid,
        sealing: Sealing<'_>,
        existing: ExistingDerivatives,
    ) -> Result<std::result::Result<StillDerivatives, MediaError>> {
        let Sealing {
            amk,
            original,
            mut spent,
        } = sealing;
        let album = self.album(&album_id)?;
        let ExistingDerivatives { heads, sealed } = existing;
        for (epoch, commitment) in sealed {
            spent.add(epoch, commitment);
        }
        let ctx = DerivativeContext {
            source_asset_id: asset_id,
            crypto_suite_id: CRYPTO_SUITE_ID,
            protocol_version: PROTOCOL_VERSION.into(),
            amk_version: AmkVersion(album.current_epoch),
            generated_by_device: self.account.device.device_id,
            generated_by_client: self.client_version.clone(),
            generated_at: super::now_rfc3339(),
            device_signer: self.device_signer.as_ref(),
            write_tier_signer: album.write_tier_signer()?,
            sealer: &AlbumSealer {
                amk,
                asset_id,
                spent: RefCell::new(spent),
            },
            // Empty on a create; a later run continues each role's chain from here.
            prior_heads: &heads,
            // The `original` sentinel references the original blob rather than encrypting
            // anything, so it signs what the original's own manifest signs.
            original,
        };
        Ok(guarded("derivatives", || {
            sign_still_derivatives(encoded, &ctx)
        }))
    }

    /// Write the generated derivative bytes, `{uuid}.{role}.{ext}` in the tree of the derivatives,
    /// and their signed manifest bundle, `{uuid}.derivatives.cbor`.
    ///
    /// The layout is the one the upload bundle reader already looks for: since `F5` it composes
    /// a derivative's exact path from the manifest's `(role, format)` pair rather than scanning
    /// for a `{uuid}.{role}.` prefix, so two formats of one role cannot be mistaken for each
    /// other.
    ///
    /// Called **after** the asset's own files are durable: a derivative is regenerable and must
    /// never be able to fail an import that has already committed. A write error is therefore
    /// logged and swallowed rather than propagated.
    ///
    /// The manifests go after those the asset has, if it has any. A record that cannot be read may be
    /// whole, so it stays, and then nothing is written.
    ///
    /// Returns what could not be written, for the report of an import.
    ///
    /// Nothing of a new photo is flushed: that would take three seeks for each photo of an import, and
    /// what a power cut leaves unfinished counts as missing and is made again. A record that has
    /// entries already is flushed, so that a power cut leaves it or the new one.
    pub(super) fn persist_derivatives(
        &self,
        asset: &AssetState,
        derivatives: &[GeneratedDerivative],
    ) -> Option<Unwritten> {
        if derivatives.is_empty() {
            return None;
        }
        let is_preview = |made: &GeneratedDerivative| {
            made.tier == DerivativeTier::Preview && made.format.extension().is_some()
        };
        let nothing = |reason: String| {
            let preview = derivatives.iter().any(is_preview);
            Some(Unwritten { reason, preview })
        };
        let home = self.home_folder(asset);
        let dir = self.pictures_dir(&home);
        let mut record = match DerivativeRecord::read(&home, asset.asset_id) {
            Ok(record) => record,
            Err(reason) => {
                tracing::warn!(asset_id = %asset.asset_id, %reason, "derivatives: left alone; none was stored");
                return nothing(reason);
            }
        };
        let write_record = if record.is_empty() {
            write_replaceable
        } else {
            write_durable
        };
        let has_picture = derivatives
            .iter()
            .any(|made| made.format.extension().is_some());
        if has_picture && let Err(error) = fs::create_dir_all(&dir) {
            tracing::warn!(
                asset_id = %asset.asset_id,
                dir = %dir.display(),
                %error,
                "derivatives: could not create the derivative directory; the asset is committed \
                 and its derivatives are regenerable"
            );
            return nothing(format!("create {}: {error}", dir.display()));
        }
        let stem = asset.asset_id.simple();

        let mut count = 0_usize;
        let mut unwritten: Option<Unwritten> = None;
        for derivative in derivatives {
            // The `original` sentinel has no bytes of its own: its manifest *references* the
            // original, whose content address it signs. Writing a byte-for-byte copy under a
            // thumbnail's name would duplicate a file of the library and re-expose the
            // original's EXIF — GPS included — as a derivative, where a re-encoded thumbnail is
            // metadata-free by construction. Its manifest still goes into the bundle: that
            // signed marker is the difference between "the original *is* the thumbnail" and
            // "the thumbnail is missing, rebuild it".
            if let Some(format_ext) = derivative.format.extension() {
                let path = dir.join(format!(
                    "{stem}.{}.{format_ext}",
                    derivative.tier.role_name()
                ));
                if let Err(error) = write_replaceable(&path, &derivative.bytes) {
                    tracing::warn!(
                        asset_id = %asset.asset_id,
                        path = %path.display(),
                        %error,
                        "derivatives: could not write a derivative; skipping it"
                    );
                    let first = unwritten.get_or_insert_with(|| Unwritten {
                        reason: format!("write {}: {error}", path.display()),
                        preview: false,
                    });
                    first.preview |= is_preview(derivative);
                    continue;
                }
            } else {
                debug_assert!(
                    derivative.bytes.is_empty(),
                    "only the byte-free `original` sentinel has no extension"
                );
            }
            if let Err(error) = record.push(derivative.manifest.clone()) {
                tracing::warn!(asset_id = %asset.asset_id, %error, "derivatives: a manifest did not serialise; skipping it");
                continue;
            }
            count += 1;
        }

        if count == 0 {
            return unwritten;
        }
        match record.encode() {
            Ok(bundle) => {
                let path = DerivativeRecord::path(&home, asset.asset_id);
                if let Err(error) = write_record(&path, &bundle) {
                    tracing::warn!(
                        asset_id = %asset.asset_id,
                        path = %path.display(),
                        %error,
                        "derivatives: could not write the manifest bundle; the bytes on disk are \
                         unusable without it and will be regenerated"
                    );
                    return nothing(format!("write {}: {error}", path.display()));
                }
                tracing::debug!(
                    asset_id = %asset.asset_id,
                    count,
                    dir = %dir.display(),
                    "derivatives: persisted with their signed manifest bundle"
                );
                unwritten
            }
            Err(error) => {
                tracing::warn!(
                    asset_id = %asset.asset_id,
                    %error,
                    "derivatives: the manifest bundle did not serialise; skipping persistence"
                );
                nothing(error.to_string())
            }
        }
    }
}

/// Pictures of a photo that were made and are not on disk.
pub(super) struct Unwritten {
    /// What failed first.
    pub(super) reason: String,
    /// Whether the preview is one of them.
    pub(super) preview: bool,
}

/// A derivative this device holds, read back and checked against its signed manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredDerivative {
    /// Which derivative it is.
    pub role: DerivativeRole,
    /// The encoding of [`bytes`](Self::bytes).
    pub format: DerivativeFormat,
    /// The encoded picture.
    pub bytes: Vec<u8>,
}

impl Workspace {
    /// The stored thumbnail or preview of `asset_id`, in the format of
    /// [`DerivativeFormat::STILL_DELIVERY_ORDER`] that comes first. `None` where this device holds
    /// none that its manifest describes: it was never made, its file is gone or is not the one that
    /// was signed for, or the original itself serves as this tier. The caller shows the original
    /// then, because every derivative can be made again.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an asset, or the album of one, that is not here.
    #[tracing::instrument(level = "debug", skip(self), fields(%asset_id))]
    pub fn stored_derivative(
        &self,
        asset_id: &Uuid,
        role: DerivativeRole,
    ) -> Result<Option<StoredDerivative>> {
        let asset = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        let album = self.album(&asset.album_id)?;
        let home = self.home_folder(asset);
        let dir = self.pictures_dir(&home);
        let stem = asset_id.simple().to_string();
        let record = DerivativeRecord::read(&home, *asset_id);
        let manifests = match record {
            Ok(record) => record.manifests(),
            Err(reason) => {
                tracing::warn!(reason, "derivatives: none is read");
                return Ok(None);
            }
        };
        for format in DerivativeFormat::STILL_DELIVERY_ORDER {
            // The last manifest of a role and format describes the file, which each run replaces.
            let Some(manifest) = manifests
                .iter()
                .rfind(|m| m.core.role == role && m.core.format == format.mime())
            else {
                continue;
            };
            let name = derivative_role_name(role);
            let Some(bytes) = read_derivative_bytes(&dir, &stem, name, &manifest.core.format)
            else {
                tracing::debug!(%format, "derivatives: a signed derivative has no file here");
                continue;
            };
            if self
                .derivative_ciphertext(asset, album, album.current_epoch, manifest, &bytes)
                .is_some()
            {
                return Ok(Some(StoredDerivative {
                    role,
                    format,
                    bytes,
                }));
            }
        }
        Ok(None)
    }

    /// The ciphertext `manifest` signs, made again from the `plaintext` on disk, or `None`, logged,
    /// where that is not the picture it describes. `epoch` is used where the manifest names none.
    ///
    /// The prefix the manifest signed is folded into the file-key salt, so it selects the key as
    /// well as the nonces: there is exactly one ciphertext it can be describing.
    ///
    /// The epoch is **checked**, not indexed. It comes off an unverified `.cbor` on disk, and
    /// `file_key` panics on an epoch the album does not hold. An album recovered from a backup
    /// holds only the epochs it escrowed, so a manifest naming one it does not hold is reachable
    /// without any tampering at all.
    pub(super) fn derivative_ciphertext(
        &self,
        asset: &AssetState,
        album: &AlbumKeys,
        epoch: u32,
        manifest: &DerivativeManifest,
        plaintext: &[u8],
    ) -> Option<Vec<u8>> {
        let core = &manifest.core;
        let role = derivative_role_name(core.role);
        let key_epoch = core.amk_version.map_or(epoch, |v| v.0);
        if !album.amks.contains_key(&key_epoch) {
            tracing::warn!(
                asset_id = %asset.asset_id,
                role,
                epoch = key_epoch,
                "derivatives: a manifest names an AMK epoch this album does not hold; skipping"
            );
            return None;
        }
        let file_key = self.file_key(album, key_epoch, &asset.asset_id, &core.nonce_prefix);
        let id = StreamId {
            key_epoch,
            nonce_prefix: core.nonce_prefix,
        };
        rederive_asset_vec(&file_key, id, &core.ciphertext_hash, plaintext)
            .inspect_err(|error| {
                tracing::warn!(
                    asset_id = %asset.asset_id,
                    role,
                    %error,
                    "derivatives: the bytes do not match their signed manifest; skipping"
                );
            })
            .ok()
    }
}

#[cfg(test)]
mod head_tests;

#[cfg(test)]
mod root_tests;

#[cfg(test)]
pub(crate) mod tests;

// ── The nonce-prefix reuse refusal (encryption.md, "Re-keying on Rewrite") ───

#[cfg(test)]
mod sealer_tests;
