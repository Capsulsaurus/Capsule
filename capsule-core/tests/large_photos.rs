//! Photos of 200 megapixels, as phones write them, through the decode of an import, with the time
//! and the peak of memory of each (issue #2140).
//!
//! The files are generated, which takes longer than reading them, and a run needs 4 GB of memory:
//!
//! ```sh
//! cargo test --release -p capsule-core --test large_photos -- --ignored --nocapture --test-threads 1
//! ```
//!
//! With `CAPSULE_LARGE_PHOTOS` naming a folder, the photos are left there, for an import of them.
#![cfg(all(target_os = "linux", target_pointer_width = "64"))]

use std::time::Instant;

use capsule_core::media::{Decoder as _, RawshiftDecoder, decode_guarded, downscale_rgba8};
use gamut_core::{Dimensions, EncodeImage as _, ImageRef, Rgb8};
use gamut_jpeg::{JpegEncoder, Process, ProgressiveScript};

const WIDTH: u32 = 16_320;
const HEIGHT: u32 = 12_240;

/// A photo with some detail everywhere, so that its blocks are not all flat.
fn photo(encoder: &JpegEncoder) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(WIDTH as usize * HEIGHT as usize * 3);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let detail = (x.wrapping_mul(31) ^ y.wrapping_mul(17)) & 0x1F;
            rgb.push((x * 200 / WIDTH + detail) as u8);
            rgb.push((y * 200 / HEIGHT + detail) as u8);
            rgb.push(((x + y) / 128 + detail) as u8);
        }
    }
    let size = Dimensions::new(WIDTH, HEIGHT).expect("a size");
    let image = ImageRef::<Rgb8>::new(&rgb, size).expect("as many samples as the size says");
    let mut bytes = Vec::new();
    encoder.encode_image(image, &mut bytes).expect("it encodes");
    bytes
}

/// An EXIF block that says the picture is stored turned a quarter.
fn turned() -> Vec<u8> {
    let mut tiff = b"II*\0\x08\0\0\0\x01\0".to_vec();
    tiff.extend([0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
    tiff.extend([0; 4]);
    tiff
}

/// `name` of this process's memory, in bytes.
fn memory(name: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("the status of a process");
    let line = status.lines().find_map(|line| line.strip_prefix(name));
    let kib = line.and_then(|it| it.trim_start_matches(':').trim().strip_suffix(" kB"));
    kib.and_then(|kib| kib.parse::<u64>().ok())
        .expect("a number of KiB")
        * 1024
}

/// Decode `file` and hold what the decode took beside the file to `most` bytes for a pixel.
fn assert_decodes(what: &str, file: &[u8], upright: (u32, u32), most: f64) {
    if let Some(folder) = std::env::var_os("CAPSULE_LARGE_PHOTOS") {
        let path = std::path::Path::new(&folder).join(format!("{what}.jpg"));
        std::fs::write(path, file).expect("the folder can be written");
    }
    // Start the peak again from what is held now.
    std::fs::write("/proc/self/clear_refs", "5").expect("the peak can be set back");
    let before = memory("VmRSS");
    let began = Instant::now();
    let decoded = decode_guarded(&RawshiftDecoder, file, "jpg").expect("it decodes");
    let took = began.elapsed();
    let peak = memory("VmHWM").saturating_sub(before);
    let pixels = f64::from(WIDTH) * f64::from(HEIGHT);
    let each = peak as f64 / pixels;
    eprintln!(
        "{what}: {} MB, {took:.1?}, a peak of {} MB, {each:.1} bytes a pixel",
        file.len() / 1_000_000,
        peak / 1_000_000
    );
    assert_eq!((decoded.width(), decoded.height()), upright, "{what}");
    let small = downscale_rgba8(&decoded.image, 256);
    assert_eq!(small.width.max(small.height), 256, "{what}");
    assert!(each < most, "{what} took {each:.1} bytes a pixel");
}

#[test]
#[ignore = "generates photos of 200 megapixels: see above"]
fn photos_of_200_megapixels_decode_within_what_an_import_plans_for() {
    let baseline = photo(&JpegEncoder::new().with_quality(90));
    let stated = RawshiftDecoder.probe(&baseline, "jpg").expect("it probes");
    assert_eq!(stated.stored_dimensions, (WIDTH, HEIGHT));
    assert_decodes("baseline", &baseline, (WIDTH, HEIGHT), 8.0);
    drop(baseline);

    let encoder = JpegEncoder::new().with_quality(90).with_exif(&turned());
    assert_decodes("turned", &photo(&encoder), (HEIGHT, WIDTH), 8.0);

    let progressive = Process::Progressive(ProgressiveScript::default());
    let encoder = JpegEncoder::new()
        .with_quality(90)
        .with_process(progressive);
    assert_decodes("progressive", &photo(&encoder), (WIDTH, HEIGHT), 11.0);
}
