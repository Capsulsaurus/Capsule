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
        c2pa_reserve: None,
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
}

/// A profile of `space` with `tags` after a description that mentions sRGB.
fn icc_of(space: &[u8; 4], tags: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut all = vec![(b"desc", b"wider than sRGB".to_vec())];
    all.extend(tags.iter().cloned());
    let mut icc = vec![0; 128];
    icc[12..16].copy_from_slice(b"mntr");
    icc[16..20].copy_from_slice(space);
    icc[36..40].copy_from_slice(b"acsp");
    icc.extend((all.len() as u32).to_be_bytes());
    let mut at = 132 + 12 * all.len();
    for (name, data) in &all {
        icc.extend_from_slice(*name);
        icc.extend((at as u32).to_be_bytes());
        icc.extend((data.len() as u32).to_be_bytes());
        at += data.len();
    }
    for (_, data) in &all {
        icc.extend_from_slice(data);
    }
    let length = (icc.len() as u32).to_be_bytes();
    icc[..4].copy_from_slice(&length);
    icc
}

fn fixed(kind: &[u8; 4], head: &[u8], values: &[f64]) -> Vec<u8> {
    let mut data = kind.to_vec();
    data.extend([0; 4]);
    data.extend_from_slice(head);
    for value in values {
        data.extend(((value * 65_536.0).round() as i32).to_be_bytes());
    }
    data
}

/// sRGB's curve as its formula.
fn srgb_curve() -> Vec<u8> {
    fixed(
        b"para",
        &[0, 3, 0, 0],
        &[2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045],
    )
}

fn gamma(value: f64) -> Vec<u8> {
    let mut data = b"curv\0\0\0\0\0\0\0\x01".to_vec();
    data.extend(((value * 256.0) as u16).to_be_bytes());
    data
}

fn rgb_icc(colorants: [[f64; 3]; 3], curve: &[u8]) -> Vec<u8> {
    let [r, g, b] = colorants.map(|values| fixed(b"XYZ ", &[], &values));
    let curve = || curve.to_vec();
    icc_of(
        b"RGB ",
        &[
            (b"rXYZ", r),
            (b"gXYZ", g),
            (b"bXYZ", b),
            (b"rTRC", curve()),
            (b"gTRC", curve()),
            (b"bTRC", curve()),
        ],
    )
}

const SRGB: [[f64; 3]; 3] = [
    [0.4361, 0.2225, 0.0139],
    [0.3851, 0.7169, 0.0971],
    [0.1431, 0.0606, 0.7142],
];
const DISPLAY_P3: [[f64; 3]; 3] = [
    [0.5151, 0.2412, -0.0011],
    [0.2920, 0.6922, 0.0419],
    [0.1571, 0.0666, 0.7841],
];

/// JPEG XL is written as sRGB, so only what is sRGB by its numbers goes into it. Every profile
/// here mentions the name.
#[test]
fn a_profile_is_srgb_by_its_numbers_and_not_by_its_name() {
    assert!(icc::is_srgb(&rgb_icc(SRGB, &srgb_curve())));
    assert!(icc::is_srgb(&rgb_icc(SRGB, &gamma(2.2))));
    assert!(!icc::is_srgb(&rgb_icc(DISPLAY_P3, &srgb_curve())));
    assert!(!icc::is_srgb(&rgb_icc(SRGB, &gamma(1.0))));
    assert!(!icc::is_srgb(&icc_of(b"RGB ", &[])));
    let whole = rgb_icc(SRGB, &srgb_curve());
    for end in 0..whole.len() {
        assert!(!icc::is_srgb(&whole[..end]), "cut at {end}");
    }

    let png = RenditionFormat::Png;
    let plain = render_still(&source(png, 1), "png", png, RenditionSize::Full).unwrap();
    let jxl = RenditionFormat::Jxl { quality: 90 };
    assert!(with_profile(&plain, jxl, &whole).is_some());
    let wide = rgb_icc(DISPLAY_P3, &srgb_curve());
    assert!(with_profile(&plain, jxl, &wide).is_none());
}

/// A rendition is RGB, so a grey profile is never put into one: with sRGB's tones the rendition is
/// plain sRGB, and with others it is refused.
#[test]
fn a_grey_profile_is_not_put_into_an_rgb_rendition() {
    let png = RenditionFormat::Png;
    let plain = encode_rgb_image_to_vec(
        &widen(&RgbaImage {
            width: 2,
            height: 1,
            rgba: vec![128; 8],
        })
        .unwrap(),
        &ImageMetadata::default(),
        &png.options(CommonEncodeOptions {
            metadata: MetadataEmbedOptions::none(),
            bit_depth: BitDepth::Eight,
            c2pa_reserve: None,
        })
        .unwrap(),
    )
    .unwrap();
    let grey = |curve| {
        let icc = icc_of(b"GRAY", &[(b"kTRC", curve)]);
        let photo = with_profile(&plain, png, &icc).unwrap();
        render_still(&photo, "png", png, RenditionSize::Full).map(|made| {
            let kind = detect_standard_format(&made).unwrap();
            (icc, read_standard_image_metadata(&made, kind).icc_profile)
        })
    };
    let (source, made) = grey(gamma(2.2)).unwrap();
    assert_ne!(made, Some(source));
    assert!(made.is_none_or(|icc| icc::is_rgb(&icc)));
    assert!(grey(gamma(1.0)).is_err());
}
