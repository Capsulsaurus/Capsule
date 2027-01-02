use gamut_core::{Dimensions, EncodeImage as _, ImageRef, Rgb8};
use gamut_jpeg::JpegEncoder;
use gamut_png::PngEncoder;
use rawshift_image::core::metadata::MetadataKey;

use super::*;
use crate::lqip::Gamut;
use crate::media::rendition::tests::{gamma, rgb_icc, srgb_curve};
use crate::media::{
    DecodedImage, RawshiftDecoder, StillFormat, decode_guarded, provisional_thumbnail,
};

/// The colorants Apple publishes in its Display P3 profile.
const DISPLAY_P3: [[f64; 3]; 3] = [
    [0.51512, 0.24120, -0.00105],
    [0.29198, 0.69225, 0.04189],
    [0.15710, 0.06657, 0.78407],
];

/// And Adobe in that of Adobe RGB (1998), whose gamma is 563/256.
const ADOBE_RGB: [[f64; 3]; 3] = [
    [0.60974, 0.31111, 0.01947],
    [0.20528, 0.62567, 0.06087],
    [0.14919, 0.06322, 0.74457],
];
const ADOBE_GAMMA: f64 = 563.0 / 256.0;

const COLOURS: [[u8; 3]; 12] = [
    [255, 255, 255],
    [128, 128, 128],
    [20, 20, 20],
    [200, 100, 50],
    [60, 140, 70],
    [40, 90, 180],
    [230, 190, 160],
    [180, 40, 60],
    [255, 0, 0],
    [0, 255, 0],
    [0, 0, 255],
    [90, 200, 210],
];

/// What Little CMS 2.16 makes of `COLOURS` with these profiles, relative colorimetric to its own
/// sRGB, unoptimised.
const FROM_DISPLAY_P3: [[u8; 3]; 12] = [
    [255, 255, 255],
    [128, 128, 128],
    [20, 20, 20],
    [215, 93, 31],
    [0, 142, 60],
    [10, 91, 186],
    [238, 188, 155],
    [196, 10, 56],
    [255, 0, 0],
    [0, 255, 0],
    [0, 0, 255],
    [0, 203, 212],
];
const FROM_ADOBE_RGB: [[u8; 3]; 12] = [
    [255, 255, 255],
    [129, 129, 129],
    [12, 12, 12],
    [227, 100, 42],
    [0, 141, 63],
    [0, 90, 184],
    [244, 191, 160],
    [210, 35, 58],
    [255, 0, 0],
    [0, 255, 0],
    [0, 0, 255],
    [0, 201, 212],
];

fn display_p3() -> Vec<u8> {
    rgb_icc(DISPLAY_P3, &srgb_curve())
}

fn adobe_rgb() -> Vec<u8> {
    rgb_icc(ADOBE_RGB, &gamma(ADOBE_GAMMA))
}

/// A PNG of `COLOURS` in a row, with `profile`.
fn png(profile: &[u8]) -> Vec<u8> {
    let size = Dimensions::new(12, 1).unwrap();
    let mut made = Vec::new();
    PngEncoder::new()
        .with_icc_profile(profile)
        .encode_image(
            ImageRef::<Rgb8>::new(COLOURS.as_flattened(), size).unwrap(),
            &mut made,
        )
        .unwrap();
    made
}

fn decode(bytes: &[u8], ext: &str) -> DecodedImage {
    decode_guarded(&RawshiftDecoder, bytes, ext).unwrap()
}

fn colours(image: &RgbaImage) -> Vec<[u8; 3]> {
    let pixels = image.rgba.as_chunks::<4>().0;
    pixels.iter().map(|p| [p[0], p[1], p[2]]).collect()
}

/// A frame of 200 megapixels is 800 MB, so a second one counts.
#[test]
fn a_frame_that_is_not_needed_any_more_gives_its_own_pixels() {
    let image = RgbaImage {
        width: 4,
        height: 2,
        rgba: (0..32).collect(),
    };
    for to_srgb in [
        None,
        ToSrgb::from_profile(&IccProfile::builtin(BuiltinProfile::DisplayP3).unwrap()),
    ] {
        let decoded = DecodedImage {
            image: image.clone(),
            gamut: Gamut::Srgb,
            to_srgb,
            orientation_applied: 1,
            format: StillFormat::Png,
        };
        let pixels = decoded.image.rgba.as_ptr();
        for edge in [2, 4, u32::MAX] {
            let copied = decoded.srgb_within(edge);
            assert_eq!(decoded.clone().into_srgb_within(edge), copied, "{edge}");
        }
        assert_eq!(decoded.into_srgb_within(4).rgba.as_ptr(), pixels);
    }
}

#[track_caller]
fn assert_close(found: &[[u8; 3]], expected: &[[u8; 3]], tolerance: u8) {
    assert_eq!(found.len(), expected.len());
    for ((found, expected), source) in found.iter().zip(expected).zip(COLOURS) {
        let near = found
            .iter()
            .zip(expected)
            .all(|(a, b)| a.abs_diff(*b) <= tolerance);
        assert!(near, "{source:?} gave {found:?}, not {expected:?}");
    }
}

#[test]
fn a_wide_photo_is_shown_in_the_colours_a_reference_gives() {
    for (profile, expected) in [
        (display_p3(), FROM_DISPLAY_P3),
        (adobe_rgb(), FROM_ADOBE_RGB),
    ] {
        let decoded = decode(&png(&profile), "png");
        assert_close(&colours(&decoded.srgb_within(u32::MAX)), &expected, 1);
        // An export keeps the file's numbers beside its profile.
        assert_eq!(colours(&decoded.image), COLOURS);
    }
}

#[test]
fn a_derivative_of_a_wide_photo_is_in_srgb() {
    let (width, height) = (512_u32, 512_u32);
    let source = COLOURS[3];
    let rgb: Vec<u8> = (0..width * height).flat_map(|_| source).collect();
    let mut photo = Vec::new();
    JpegEncoder::new()
        .with_quality(95)
        .with_icc_profile(&adobe_rgb())
        .encode_image(
            ImageRef::<Rgb8>::new(&rgb, Dimensions::new(width, height).unwrap()).unwrap(),
            &mut photo,
        )
        .unwrap();
    let thumbnail = provisional_thumbnail(&decode(&photo, "jpg")).unwrap();
    let shown = colours(&decode(&thumbnail, "jpg").image);
    // The two JPEGs in between round the colour.
    let near = |pixel: &[u8; 3]| {
        pixel
            .iter()
            .zip(FROM_ADOBE_RGB[3])
            .all(|(a, b)| a.abs_diff(b) <= 4)
    };
    assert!(shown.iter().all(near), "{:?}", shown[0]);
}

#[test]
fn a_profile_that_is_srgb_or_not_understood_leaves_the_numbers() {
    let mut lut = IccProfile::parse(&display_p3()).unwrap();
    let curve = lut.get(KnownTag::RedTrc).unwrap().clone();
    lut.tags.push(gamut_icc::Tag::new(KnownTag::AToB0, curve));
    let [r, g, b] = DISPLAY_P3;
    for (name, profile) in [
        ("sRGB", {
            let srgb = IccProfile::builtin(BuiltinProfile::Srgb).unwrap();
            srgb.to_bytes().unwrap()
        }),
        ("HDR", {
            let pq = IccProfile::builtin(BuiltinProfile::Bt2020Pq).unwrap();
            pq.to_bytes().unwrap()
        }),
        ("a lookup table", lut.to_bytes().unwrap()),
        ("a wrong white", rgb_icc([r, r, b], &srgb_curve())),
        (
            "no inverse",
            rgb_icc([[f64::from(i16::MAX); 3], g, b], &srgb_curve()),
        ),
        ("an absurd gamma", rgb_icc(DISPLAY_P3, &gamma(40.0))),
        ("noise", vec![0xA5; 400]),
    ] {
        let decoded = decode(&png(&profile), "png");
        assert_eq!(colours(&decoded.srgb_within(u32::MAX)), COLOURS, "{name}");
    }
}

/// Cut anywhere, or with any one byte changed, a profile converts or it does not, and never stops
/// the photo. White stays white in both cases.
#[test]
fn a_damaged_profile_never_panics() {
    let of = |profile: &[u8]| {
        let metadata = ImageMetadata {
            icc_profile: Some(profile.to_vec()),
            ..ImageMetadata::default()
        };
        ToSrgb::of(&metadata, ColorDescription::SRGB)
    };
    let whole = display_p3();
    assert!(of(&whole).is_some());
    let mut cases: Vec<Vec<u8>> = (0..whole.len()).map(|end| whole[..end].to_vec()).collect();
    for at in 0..whole.len() {
        for value in [0x00, 0x7F, 0xFF] {
            let mut damaged = whole.clone();
            damaged[at] = value;
            cases.push(damaged);
        }
    }
    for profile in cases {
        if let Some(to_srgb) = of(&profile) {
            let mut white = RgbaImage {
                width: 1,
                height: 1,
                rgba: vec![255; 4],
            };
            to_srgb.apply(&mut white);
            assert!(white.rgba.iter().all(|sample| *sample >= 250));
        }
    }
}

/// A PNG of `COLOURS` without a profile, whose `cICP` chunk names `primaries` and `transfer`.
fn png_with_cicp(primaries: u8, transfer: u8) -> Vec<u8> {
    let size = Dimensions::new(12, 1).unwrap();
    let mut made = Vec::new();
    PngEncoder::new()
        .encode_image(
            ImageRef::<Rgb8>::new(COLOURS.as_flattened(), size).unwrap(),
            &mut made,
        )
        .unwrap();
    let chunk = [b'c', b'I', b'C', b'P', primaries, transfer, 0, 1];
    let mut crc = u32::MAX;
    for byte in chunk {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    // Right after the header chunk, which ends at 33.
    let mut whole = 4_u32.to_be_bytes().to_vec();
    whole.extend(chunk);
    whole.extend((!crc).to_be_bytes());
    made.splice(33..33, whole);
    made
}

/// A file can name its space by code points in place of a profile.
#[test]
fn a_file_that_names_display_p3_by_code_points_is_converted() {
    let shown = |primaries, transfer| {
        let photo = decode(&png_with_cicp(primaries, transfer), "png");
        colours(&photo.srgb_within(u32::MAX))
    };
    assert_close(&shown(12, 13), &FROM_DISPLAY_P3, 1);
    // sRGB, and Display P3 with the curve of HDR.
    assert_eq!(shown(1, 13), COLOURS);
    assert_eq!(shown(12, 16), COLOURS);
}

/// Cameras mark Adobe RGB by two EXIF tags and often write no profile.
#[test]
fn a_camera_file_marked_as_adobe_rgb_is_converted_without_a_profile() {
    let marked = |space: u64, index: &str| {
        let mut metadata = ImageMetadata::default();
        let mut put = |tag: &str, value| {
            metadata.insert(MetadataKey::new(MetadataNamespace::Exif, tag), value);
        };
        put("0xa001", MetadataValue::U64(space));
        put("0x0001", MetadataValue::Text(index.to_owned()));
        metadata
    };
    let to_srgb =
        ToSrgb::of(&marked(0xFFFF, "R03"), ColorDescription::SRGB).expect("it is Adobe RGB");
    let mut image = RgbaImage {
        width: 12,
        height: 1,
        rgba: COLOURS
            .iter()
            .flat_map(|c| [c[0], c[1], c[2], 255])
            .collect(),
    };
    to_srgb.apply(&mut image);
    assert_close(&colours(&image), &FROM_ADOBE_RGB, 1);
    for (space, index) in [(1, "R98"), (1, "R03"), (0xFFFF, "R98")] {
        assert!(ToSrgb::of(&marked(space, index), ColorDescription::SRGB).is_none());
    }
    // A profile in the file says more than the mark.
    let mut both = marked(0xFFFF, "R03");
    both.icc_profile = Some(rgb_icc(DISPLAY_P3, &srgb_curve()));
    assert_ne!(ToSrgb::of(&both, ColorDescription::SRGB), Some(to_srgb));
}

/// What the conversion adds to a photo of 24 megapixels (`--release --run-ignored only --nocapture`).
#[test]
#[ignore = "a measurement, not a check"]
fn measures_the_conversion() {
    let to_srgb = IccProfile::parse(&adobe_rgb()).unwrap();
    let median = |run: &mut dyn FnMut()| {
        let mut times: Vec<_> = (0..20)
            .map(|_| {
                let started = std::time::Instant::now();
                run();
                started.elapsed()
            })
            .collect();
        times.sort_unstable();
        times[10]
    };
    let profile = median(&mut || drop(ToSrgb::from_profile(&to_srgb)));
    println!("reading the profile: {profile:?}");
    let to_srgb = ToSrgb::from_profile(&to_srgb).unwrap();
    for (name, width, height) in [("thumbnail", 256, 171), ("preview", 3072, 2048)] {
        let mut image = RgbaImage {
            width,
            height,
            rgba: (0..width * height * 4)
                .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
                .collect(),
        };
        let time = median(&mut || to_srgb.apply(&mut image));
        println!("{name}: {time:?}");
    }
}
