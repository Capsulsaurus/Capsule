//! The file extension an original is named by for its sidecar `content_type`.
//!
//! One table for every writer that names an original from its media type rather than from the
//! file it was imported from: the library adopting a synced original into `media/`, and a
//! restore writing one out. Both name an original alike, so a library and a restore of it agree
//! on a file's suffix. The name is cosmetic — the bytes are the signed original whatever it
//! says — and an unlisted type is `bin`.
//!
//! The table covers every media type the import path writes into a sidecar:
//! [`StillFormat::mime`](crate::media::StillFormat::mime) for a still whose header named its
//! format, and the video suffix fallback for the rest. Each extension is the one the Apple
//! lane's file-type table prefers for the type (`UTType.preferredFilenameExtension`), so an
//! original an app wrote before the workspace adopted synced assets carries the same name.

/// The still `content_type` values of the closed set (Metadata, E1).
pub const IMAGE_TYPES: [&str; 9] = [
    "image/jpeg",
    "image/png",
    "image/webp",
    "image/gif",
    "image/tiff",
    "image/heic",
    "image/avif",
    "image/jxl",
    "image/x-portable-anymap",
];

/// The RAW `content_type` values of the closed set: what search and smart albums call `raw`.
pub const RAW_TYPES: [&str; 7] = [
    "image/x-adobe-dng",
    "image/x-sony-arw",
    "image/x-canon-cr2",
    "image/x-canon-cr3",
    "image/x-canon-crw",
    "image/x-nikon-nef",
    "image/x-fuji-raf",
];

/// The video `content_type` values of the closed set.
pub const VIDEO_TYPES: [&str; 4] = [
    "video/mp4",
    "video/quicktime",
    "video/x-matroska",
    "video/webm",
];

/// The extension an original of media type `content_type` is named by, without the dot.
/// `bin` for a type the table does not list.
#[must_use]
pub fn extension_for(content_type: &str) -> &'static str {
    match content_type {
        "image/jpeg" => "jpeg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/tiff" => "tiff",
        "image/webp" => "webp",
        "image/heic" => "heic",
        "image/heif" => "heif",
        "image/avif" => "avif",
        "image/jxl" => "jxl",
        "image/x-portable-anymap" => "pnm",
        "image/x-adobe-dng" | "image/dng" => "dng",
        "image/x-sony-arw" => "arw",
        "image/x-canon-cr2" => "cr2",
        "image/x-canon-cr3" => "cr3",
        "image/x-canon-crw" => "crw",
        "image/x-nikon-nef" => "nef",
        "image/x-fuji-raf" => "raf",
        "image/x-olympus-orf" => "orf",
        "image/x-panasonic-rw2" => "rw2",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "video/x-matroska" => "mkv",
        "video/webm" => "webm",
        "video/x-msvideo" => "avi",
        _ => "bin",
    }
}

/// Whether `ext`, lowercase and without the dot, is one a file of media type `content_type` goes
/// by: the one [`extension_for`] gives it, or another its files are given, such as `jpg`.
///
/// An imported original keeps the extension of its source, so these are the extensions the import
/// path reads as the type.
#[must_use]
pub fn is_extension_of(content_type: &str, ext: &str) -> bool {
    let others: &[&str] = match content_type {
        "image/jpeg" => &["jpg", "jpe", "jfif"],
        "image/tiff" => &["tif"],
        "image/heic" => &["heif", "hif"],
        "image/heif" => &["heic", "hif"],
        "image/avif" => &["avifs"],
        "image/x-portable-anymap" => &["ppm", "pgm", "pfm"],
        "image/x-nikon-nef" => &["nrw"],
        "video/mp4" => &["m4v"],
        "video/quicktime" => &["qt"],
        _ => &[],
    };
    ext == extension_for(content_type) || others.contains(&ext)
}

#[cfg(test)]
mod tests;
