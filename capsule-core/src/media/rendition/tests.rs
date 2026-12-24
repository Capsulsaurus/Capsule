use rawshift_image::core::metadata::ImageInfo;

use super::*;

/// A wide frame, dark on the left and light on the right, encoded with everything a source can
/// embed.
fn source(format: RenditionFormat, orientation: u16) -> Vec<u8> {
    let (width, height) = (64_u32, 32_u32);
    let rgba = (0..height)
        .flat_map(|_| (0..width).flat_map(|x| if x < 32 { [0, 0, 0, 255] } else { [255; 4] }))
        .collect();
    let frame = RgbaImage {
        width,
        height,
        rgba,
    };
    let metadata = ImageMetadata {
        xmp: Some(
            br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/" dc:source="SECRET-XMP"/></rdf:RDF></x:xmpmeta>"#
                .to_vec(),
        ),
        image: ImageInfo {
            orientation: Some(orientation),
            ..ImageInfo::default()
        },
        camera: rawshift_image::core::metadata::CameraInfo {
            make: "SECRET-CAMERA".to_owned(),
            ..Default::default()
        },
        ..ImageMetadata::default()
    };
    let common = CommonEncodeOptions {
        metadata: MetadataEmbedOptions {
            embed_icc: false,
            ..MetadataEmbedOptions::all()
        },
        bit_depth: BitDepth::Eight,
    };
    let options = format.options(common).unwrap();
    let made = encode_rgb_image_to_vec(&widen(&frame).unwrap(), &metadata, &options).unwrap();
    with_profile(&made, format, &profile()).unwrap()
}

/// A profile longer than one JPEG segment: a header, whose signature is at 36, and filler.
fn profile() -> Vec<u8> {
    let mut icc: Vec<u8> = (0..70_000_u32)
        .map(|i| (i.wrapping_mul(i) >> 7) as u8)
        .collect();
    icc[..4].copy_from_slice(&70_000_u32.to_be_bytes());
    icc[4..36].fill(0);
    icc[12..16].copy_from_slice(b"mntr");
    icc[16..20].copy_from_slice(b"RGB ");
    icc[36..40].copy_from_slice(b"acsp");
    icc
}

fn holds(bytes: &[u8], text: &[u8]) -> bool {
    bytes.windows(text.len()).any(|window| window == text)
}

#[test]
fn a_rendition_is_upright_and_carries_the_profile_and_nothing_else() {
    let original = source(RenditionFormat::Jpeg { quality: 90 }, 6);
    assert!(holds(&original, b"SECRET-CAMERA"));
    assert!(holds(&original, b"SECRET-XMP"));
    for format in [RenditionFormat::Jpeg { quality: 90 }, RenditionFormat::Png] {
        let made = render_still(&original, "jpg", format, RenditionSize::Full).unwrap();
        assert!(!holds(&made, b"SECRET"), "{format:?}");
        let kind = detect_standard_format(&made).unwrap();
        let metadata = read_standard_image_metadata(&made, kind);
        assert_eq!(metadata.icc_profile, Some(profile()), "{format:?}");
        let decoded = RawshiftDecoder.decode(&made, format.extension()).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (32, 64));
        assert_eq!(decoded.orientation_applied, 1);
    }
}

#[test]
fn a_size_reduces_and_never_enlarges() {
    let original = source(RenditionFormat::Png, 1);
    for (size, expected) in [
        (RenditionSize::Full, (64, 32)),
        (RenditionSize::LongEdge(16), (16, 8)),
        (RenditionSize::Width(32), (32, 16)),
        (RenditionSize::Height(8), (16, 8)),
        (RenditionSize::LongEdge(4000), (64, 32)),
        (RenditionSize::Height(4000), (64, 32)),
    ] {
        let made = render_still(&original, "png", RenditionFormat::Png, size).unwrap();
        let decoded = RawshiftDecoder.decode(&made, "png").unwrap();
        assert_eq!((decoded.width(), decoded.height()), expected, "{size:?}");
    }
}

#[test]
fn what_cannot_be_rendered_is_an_error() {
    let png = RenditionFormat::Png;
    assert!(render_still(b"not a picture", "jpg", png, RenditionSize::Full).is_err());
    let jxl = RenditionFormat::Jxl { quality: 90 };
    // Its colours would be read as sRGB.
    assert!(render_still(&source(png, 1), "png", jxl, RenditionSize::Full).is_err());
    let plain = render_still(&source(png, 1), "png", png, RenditionSize::Full).unwrap();
    assert!(with_profile(&plain, jxl, &profile()).is_none());
    assert!(with_profile(&plain, jxl, b"desc sRGB").is_some());
}
