//! The media type of a file whose bytes name no still, from its ending, and what an import takes for a
//! video.

use capsule_core::media::StillFormat;

use super::super::DerivativeStatus;

/// The sidecar `content_type` for a file whose bytes named no still image Capsule models.
///
/// The **fallback only**: [`Workspace::prepare_still`](crate::lifecycle::Workspace::prepare_still) sniffs the header first, so a still's
/// media type comes from [`StillFormat::mime`](capsule_core::media::StillFormat::mime) and a `.jpg`
/// that is really a HEIC is typed `image/heic`. What is left for this table is the non-still
/// suffixes — video above all, which has no detection path.
pub(in crate::lifecycle) fn content_type_for(ext: &str) -> String {
    let known = TYPES_BY_EXTENSION.iter().find(|(known, _)| *known == ext);
    known
        .map_or("application/octet-stream", |(_, content_type)| content_type)
        .to_string()
}

/// What [`content_type_for`] knows. None of these may be taken for a sidecar.
pub(in crate::lifecycle) const TYPES_BY_EXTENSION: [(&str, &str); 7] = [
    ("mp4", "video/mp4"),
    ("m4v", "video/mp4"),
    ("mov", "video/quicktime"),
    ("qt", "video/quicktime"),
    ("mkv", "video/x-matroska"),
    ("webm", "video/webm"),
    ("avi", "video/x-msvideo"),
];

/// The media type of a video whose original ends in `ext`, for the endings an import takes for one.
pub(crate) fn video_type_of(ext: &str) -> Option<&'static str> {
    let known = TYPES_BY_EXTENSION.iter().find(|(known, _)| *known == ext);
    known
        .map(|(_, content_type)| *content_type)
        .filter(|it| is_video(it))
}

/// Whether `content_type` is that of a video.
pub(super) fn is_video(content_type: &str) -> bool {
    content_type.starts_with("video/")
}

/// Whether an import takes the file that starts with `head` for a video: its name says so, and its
/// bytes are no still.
pub(super) fn is_video_file(head: &[u8], ext: &str) -> bool {
    StillFormat::detect(head, ext).is_none() && is_video(&content_type_for(ext))
}

/// A video's derivatives are **deferred**, not inapplicable: the tier table commits to a
/// first-frame still and an H.264 preview for every video, and no build links the codec for
/// them yet (SSoT: thumbnails § Video Previews). The still path sees a video as
/// [`DerivativeStatus::NotAKnownStill`], so it is reclassified here, where the content type is
/// known, and the import summary counts it with every other deferral. Any other status passes
/// through unchanged.
pub(super) fn video_derivatives_deferred(
    status: DerivativeStatus,
    content_type: &str,
) -> DerivativeStatus {
    if status == DerivativeStatus::NotAKnownStill && is_video(content_type) {
        DerivativeStatus::DeferredNoCodec
    } else {
        status
    }
}

pub(super) fn asset_type_for(content_type: &str) -> String {
    if is_video(content_type) {
        "video"
    } else {
        "photo"
    }
    .to_string()
}
