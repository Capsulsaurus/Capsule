//! Which stored picture stands for a photo on a surface, and its pixels.
//!
//! The order is the render ladder's (`capsule_sdk::fetch::render_step`). [`Sources::of`] collects
//! what the device holds, on the thread that owns the workspace; [`Sources::show`] reads and decodes
//! it, which is slow, on any other. A codec that panics on a hostile file costs the picture and
//! nothing else, and where there is no picture the reason is the answer.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use capsule_core::crypto::provenance::DerivativeRole;
use capsule_core::media::{self, Decoder, MediaError};
use capsule_core::sidecar::Dimensions;
use capsule_library::decoder::SystemDecoder;
use capsule_library::lifecycle::{LifecycleError, StoredDerivative, Workspace};
use capsule_sdk::fetch::{
    LocalHoldings, PixelSize, RenderRequest, Rendition, Representation, RungSource, render_step,
};
use uuid::Uuid;

/// A decoded, downscaled preview: upright, packed RGBA8.
#[derive(Clone, PartialEq, Eq)]
pub struct PreviewImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes, shared so the state clones cheaply. The decoder's own buffer: to
    /// make an `Arc<[u8]>` of it would copy it.
    pub rgba: Arc<Vec<u8>>,
}

impl std::fmt::Debug for PreviewImage {
    // The pixels never reach the log: a trace of every action would carry megabytes.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Whether an original with extension `ext` is worth reading for a preview: a still format
/// this build decodes. Checked before the read, so a video or an undecodable format never has
/// its whole original loaded only to be refused.
///
/// # Errors
///
/// Why there is no preview for this format.
pub fn previewable(ext: &str) -> Result<(), String> {
    match media::StillFormat::from_extension(ext) {
        Some(format) if SystemDecoder::reads(format) => Ok(()),
        Some(format @ media::StillFormat::Heic) => Err(format!(
            "nothing on this system reads {format} stills; 'capsule decoders' says more"
        )),
        Some(format) => Err(format!("this build has no decoder for {format} stills")),
        None => Err(format!(
            "a .{ext} original is not a still this build decodes"
        )),
    }
}

/// An original to decode for a preview.
#[derive(Debug, Clone, Copy)]
pub struct Original<'a> {
    /// Where it is, for the log.
    pub path: &'a Path,
    /// The whole file.
    pub bytes: &'a [u8],
    /// Its extension, which the decoder's format gate reads.
    pub ext: &'a str,
    /// Whether it came through an upload link ([`AssetState::is_from_guest`]).
    ///
    /// [`AssetState::is_from_guest`]: capsule_library::lifecycle::AssetState::is_from_guest
    pub from_guest: bool,
}

impl Original<'_> {
    /// Decode the original itself, unless that would show a guest's file to a decoder outside this
    /// program ([Thumbnails](https://docs/design/thumbnails/#decode-and-encode-limits), B5). The
    /// bytes say what the format is, and not the name the guest gave.
    fn decode(&self, decoder: &dyn Decoder) -> Result<media::DecodedImage, String> {
        if self.from_guest
            && let Some(format) = media::StillFormat::detect(self.bytes, self.ext)
            && format.needs_platform_decoder()
        {
            tracing::info!(%format, "preview: a guest's file is not given to the platform's decoder");
            return Err(format!(
                "it came through an upload link, and {format} stills from there are not decoded"
            ));
        }
        media::decode_guarded(decoder, self.bytes, self.ext).map_err(|error| {
            let path = self.path.display();
            tracing::warn!(%path, ext = self.ext, %error, "preview: an original was not decoded");
            error.in_plain_words()
        })
    }
}

/// Decode `original` into a preview no larger than
/// `max_edge` on its long edge, behind the media module's unwind guard: a codec that panics on
/// a hostile original costs the preview, never the client. A format with no codec in this build
/// is the reason the pane shows.
///
/// The source is the render ladder's ([`preview_source`]): a RAW original's embedded preview
/// where it covers the pane, which shows at once without developing the RAW, and otherwise the
/// original itself.
///
/// # Errors
///
/// The media module's reason the original does not decode.
#[tracing::instrument(
    level = "debug",
    skip(decoder, original),
    fields(bytes = original.bytes.len(), ext = original.ext, from_guest = original.from_guest)
)]
pub fn decode_preview(
    decoder: &dyn Decoder,
    original: Original<'_>,
    max_edge: u32,
) -> Result<PreviewImage, String> {
    let embedded = media::extract_embedded_preview(original.bytes, original.ext).unwrap_or_else(|error| {
        tracing::debug!(%error, "the original's embedded preview does not read; decoding the original");
        None
    });
    decode_preview_from(decoder, embedded.as_ref(), original, max_edge)
}

/// Where a preview pane's pixels come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewSource {
    /// The original's embedded preview, which covers the pane.
    Embedded,
    /// The original, decoded and downscaled.
    Original,
}

/// The render ladder's answer for a pane of `max_edge` pixels on a device that holds the
/// original, and an embedded preview where `embedded` says one extracted.
///
/// The pane asks for Preview. Where the embedded preview fills it, that is what shows. Otherwise
/// the ladder shows a lower rung and names generating the Preview from the original as its next
/// step; the pane shows one image per selection, so the port takes that step before answering
/// rather than drawing the lower rung first.
pub fn preview_source(embedded: Option<&media::EmbeddedPreview>, max_edge: u32) -> PreviewSource {
    let show = ladder(
        Representation::Preview,
        BTreeSet::from([Representation::Original]),
        embedded,
        max_edge,
    );
    let filled_by_embedded = Rendition {
        rung: Representation::Preview,
        source: RungSource::Embedded,
    };
    if show == filled_by_embedded {
        PreviewSource::Embedded
    } else {
        PreviewSource::Original
    }
}

/// [`decode_preview`] with the embedded preview already extracted. An embedded preview the
/// ladder picks but that does not decode falls back to the original.
///
/// # Errors
///
/// As [`decode_preview`].
pub fn decode_preview_from(
    decoder: &dyn Decoder,
    embedded: Option<&media::EmbeddedPreview>,
    original: Original<'_>,
    max_edge: u32,
) -> Result<PreviewImage, String> {
    let source = preview_source(embedded, max_edge);
    tracing::debug!(
        ?source,
        max_edge,
        "preview: the render ladder picked its source"
    );
    if let (PreviewSource::Embedded, Some(preview)) = (source, embedded) {
        match media::decode_embedded_preview(preview) {
            Ok(decoded) => return downscaled(decoded, max_edge),
            Err(error) => tracing::warn!(
                %error,
                "preview: the embedded preview did not decode; decoding the original"
            ),
        }
    }
    let decoded = original.decode(decoder)?;
    downscaled(decoded, max_edge)
}

/// A decoded frame within `max_edge` and in sRGB, behind the unwind guard.
fn downscaled(decoded: media::DecodedImage, max_edge: u32) -> Result<PreviewImage, String> {
    let image = media::guarded("preview downscale", || {
        Ok(decoded.into_srgb_within(max_edge))
    })
    // The guard logs the panic.
    .map_err(|_| MediaError::NOT_MADE_SMALLER.to_owned())?;
    Ok(PreviewImage {
        width: image.width,
        height: image.height,
        rgba: image.rgba.into(),
    })
}

/// What a surface shows a photo as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// One of many in a grid.
    Grid,
    /// On its own.
    Single,
}

/// What this device holds of one photo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sources {
    /// The original, where it is on this device.
    pub original: Option<PathBuf>,
    /// The original's extension, which the decoder's format gate reads.
    pub ext: String,
    /// Whether the original came through an upload link ([`Original::from_guest`]).
    pub from_guest: bool,
    /// How many pixels the original has, where its record says so.
    pub pixels: Option<u64>,
    /// The stored derivatives that can stand for it, the smaller first.
    pub stored: Vec<StoredDerivative>,
}

impl Sources {
    /// What `ws` holds of `asset_id` that `surface` can use. The preview is not read for a grid.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for an unknown photo.
    pub fn of(ws: &Workspace, asset_id: &Uuid, surface: Surface) -> Result<Self, LifecycleError> {
        let asset = ws
            .asset(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        let roles: &[DerivativeRole] = match surface {
            Surface::Grid => &[DerivativeRole::Thumbnail],
            Surface::Single => &[DerivativeRole::Thumbnail, DerivativeRole::Preview],
        };
        let mut stored = Vec::new();
        for role in roles {
            stored.extend(ws.stored_derivative(asset_id, *role)?);
        }
        Ok(Self {
            original: ws.original_path(asset_id).filter(|path| path.is_file()),
            ext: asset.ext.clone(),
            from_guest: asset.is_from_guest(),
            pixels: asset.sidecar.dimensions.as_ref().map(pixels),
            stored,
        })
    }

    /// The picture for `surface`, no larger than `max_edge` on its long edge.
    ///
    /// The stored derivative of the surface's tier is the first choice. Without it the original is
    /// used as [`decode_preview`] does, and a smaller derivative only where there is no original, or
    /// none that decodes.
    ///
    /// # Errors
    ///
    /// Why there is no picture.
    #[tracing::instrument(level = "debug", skip(self, decoder), fields(ext = %self.ext, stored = self.stored.len()))]
    pub fn show(
        &self,
        decoder: &dyn Decoder,
        surface: Surface,
        max_edge: u32,
    ) -> Result<PreviewImage, String> {
        if let Some(image) = self.show_stored(decoder, surface, max_edge) {
            return Ok(image);
        }
        let from_original = self.from_original(decoder, max_edge);
        from_original.or_else(|reason| {
            // Any smaller picture is more than none.
            let mut smaller = self.stored.iter().rev();
            smaller
                .find_map(|stored| decode_stored(decoder, stored, max_edge).ok())
                .ok_or(reason)
        })
    }

    /// [`show`](Self::show) from the stored derivative of the surface's tier alone, which takes
    /// milliseconds. `None` where there is none, or none that decodes: an original is never read here.
    #[tracing::instrument(level = "debug", skip(self, decoder), fields(ext = %self.ext, stored = self.stored.len()))]
    pub fn show_stored(
        &self,
        decoder: &dyn Decoder,
        surface: Surface,
        max_edge: u32,
    ) -> Option<PreviewImage> {
        let intent = match surface {
            Surface::Grid => Representation::Thumbnail,
            Surface::Single => Representation::Preview,
        };
        let held = self.stored.iter().map(|stored| rung(stored.role));
        if ladder(intent, held.collect(), None, max_edge).rung != intent {
            return None;
        }
        let mut stored = self.stored.iter().rev();
        let stored = stored.find(|stored| rung(stored.role) == intent)?;
        decode_stored(decoder, stored, max_edge)
            .inspect_err(|error| {
                tracing::warn!(%error, "preview: the stored one does not decode; using the original");
            })
            .ok()
    }

    fn from_original(&self, decoder: &dyn Decoder, max_edge: u32) -> Result<PreviewImage, String> {
        previewable(&self.ext)?;
        let original = self
            .original
            .as_ref()
            .ok_or_else(|| "the original is not on this device".to_owned())?;
        let bytes =
            std::fs::read(original).map_err(|e| format!("could not read the original: {e}"))?;
        let original = Original {
            path: original,
            bytes: &bytes,
            ext: &self.ext,
            from_guest: self.from_guest,
        };
        decode_preview(decoder, original, max_edge)
    }
}

fn pixels(size: &Dimensions) -> u64 {
    u64::from(size.width) * u64::from(size.height)
}

/// The rung of the ladder a stored derivative fills.
const fn rung(role: DerivativeRole) -> Representation {
    match role {
        DerivativeRole::Preview => Representation::Preview,
        // No embedding is ever among the sources.
        DerivativeRole::Thumbnail | DerivativeRole::Embedding => Representation::Thumbnail,
    }
}

fn decode_stored(
    decoder: &dyn Decoder,
    stored: &StoredDerivative,
    max_edge: u32,
) -> Result<PreviewImage, String> {
    let ext = stored.format.extension().unwrap_or_default();
    let decoded = media::decode_guarded(decoder, &stored.bytes, ext).map_err(|e| e.to_string())?;
    downscaled(decoded, max_edge)
}

/// What the ladder shows first for a surface of `max_edge` pixels.
fn ladder(
    intent: Representation,
    held: BTreeSet<Representation>,
    embedded: Option<&media::EmbeddedPreview>,
    max_edge: u32,
) -> Rendition {
    let request = RenderRequest {
        intent,
        surface: PixelSize {
            width: max_edge,
            height: max_edge,
        },
    };
    let local = LocalHoldings {
        held,
        embedded_preview: embedded.map(|preview| PixelSize {
            width: preview.width,
            height: preview.height,
        }),
    };
    render_step(&request, None, &local, &BTreeSet::new()).show
}

#[cfg(test)]
mod tests;
