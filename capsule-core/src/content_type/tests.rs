use super::*;

#[test]
fn listed_types_take_their_preferred_extension() {
    assert_eq!(extension_for("image/jpeg"), "jpeg");
    assert_eq!(extension_for("image/x-portable-anymap"), "pnm");
    assert_eq!(extension_for("image/dng"), "dng");
    assert_eq!(extension_for("image/x-adobe-dng"), "dng");
    assert_eq!(extension_for("video/quicktime"), "mov");
}

#[test]
fn an_unlisted_type_is_bin() {
    assert_eq!(extension_for("application/octet-stream"), "bin");
    assert_eq!(extension_for("application/x-unknown"), "bin");
    assert_eq!(extension_for(""), "bin");
}

#[test]
fn a_type_has_its_own_extensions_and_no_others() {
    for ext in ["jpeg", "jpg", "jpe", "jfif"] {
        assert!(is_extension_of("image/jpeg", ext), "{ext}");
    }
    for ext in ["heic", "gif", "xmp", "bin", "JPG", ""] {
        assert!(!is_extension_of("image/jpeg", ext), "{ext}");
    }
    assert!(is_extension_of("image/heif", "heic"));
    assert!(is_extension_of("application/octet-stream", "bin"));
    assert!(!is_extension_of("application/octet-stream", "dop"));
}

/// Every extension the still table reads as a format is one of that format's media type.
#[cfg(feature = "media")]
#[test]
fn every_still_extension_is_one_of_its_type() {
    use crate::media::StillFormat;

    for ext in [
        "jpg", "jpeg", "jpe", "jfif", "png", "webp", "jxl", "tif", "tiff", "gif", "ppm", "pgm",
        "pnm", "pfm", "avif", "avifs", "heic", "heif", "hif", "arw", "cr2", "cr3", "crw", "dng",
        "nef", "nrw", "raf",
    ] {
        let mime = StillFormat::from_extension(ext).expect(ext).mime();
        assert!(is_extension_of(mime, ext), "{ext} ({mime})");
    }
}

/// Every media type a sniffed still is written with names an extension. The `match` is
/// exhaustive so a new [`StillFormat`](crate::media::StillFormat) variant fails to compile here
/// until it is listed, and so until the table is checked for it.
#[cfg(feature = "media")]
#[test]
fn every_still_format_the_import_path_writes_has_an_extension() {
    use crate::media::StillFormat;

    const fn listed(format: StillFormat) -> StillFormat {
        match format {
            StillFormat::Jpeg
            | StillFormat::Png
            | StillFormat::WebP
            | StillFormat::Jxl
            | StillFormat::Tiff
            | StillFormat::Gif
            | StillFormat::Ppm
            | StillFormat::Avif
            | StillFormat::Heic
            | StillFormat::Arw
            | StillFormat::Cr2
            | StillFormat::Cr3
            | StillFormat::Crw
            | StillFormat::Dng
            | StillFormat::Nef
            | StillFormat::Raf => format,
        }
    }
    for format in [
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
    ] {
        let mime = listed(format).mime();
        assert_ne!(extension_for(mime), "bin", "{format:?} ({mime})");
    }
}

/// The published closed set holds exactly the media types a sniffed still can be given.
#[cfg(feature = "media")]
#[test]
fn the_still_types_are_exactly_the_still_formats() {
    use std::collections::BTreeSet;

    use crate::media::StillFormat::*;
    let formats = [
        Jpeg, Png, WebP, Jxl, Tiff, Gif, Ppm, Avif, Heic, Arw, Cr2, Cr3, Crw, Dng, Nef, Raf,
    ];
    let sniffed: BTreeSet<_> = formats.iter().map(|f| f.mime()).collect();
    let listed: BTreeSet<_> = IMAGE_TYPES.iter().chain(&RAW_TYPES).copied().collect();
    assert_eq!(sniffed, listed);
    for format in formats {
        // Exhaustive, so a new variant fails to compile until the list above holds it.
        match format {
            Jpeg | Png | WebP | Jxl | Tiff | Gif | Ppm | Avif | Heic | Arw | Cr2 | Cr3 | Crw
            | Dng | Nef | Raf => {}
        }
    }
    for listed in IMAGE_TYPES.iter().chain(&RAW_TYPES).chain(&VIDEO_TYPES) {
        assert_ne!(extension_for(listed), "bin", "{listed}");
    }
}
