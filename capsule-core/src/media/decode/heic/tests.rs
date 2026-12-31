//! The fixtures are generated: a photo as a phone stores it, 120 x 80 in a grid of 64-pixel tiles
//! encoded with x265, on its side. `irot` turns it upright and the EXIF orientation says the same
//! again. Upright, it is red above, blue below on the left and green below on the right, in Display
//! P3. Its depth map is white. `ten-bit.heic` is the same photo at 10 bits.

use super::*;
use crate::media::{RawshiftDecoder, decode_guarded};

const PHONE: &[u8] = include_bytes!("fixtures/phone.heic");
const TEN_BIT: &[u8] = include_bytes!("fixtures/ten-bit.heic");

fn plain(width: u32, height: u32, colour: [u8; 4]) -> RgbaImage {
    RgbaImage {
        width,
        height,
        rgba: colour.repeat(width as usize * height as usize),
    }
}

/// The turn the container states is the decoder's, so nothing here says that it is still to do.
#[test]
fn the_header_of_a_phones_photo_reads_without_a_decoder() {
    for photo in [PHONE, TEN_BIT] {
        let probed = probe_heic(photo, "heic").unwrap();
        assert_eq!(probed.format, StillFormat::Heic);
        assert_eq!(probed.stored_dimensions, (120, 80));
        assert_eq!(probed.orientation, None);
        assert_eq!(probed.gamut, Gamut::DisplayP3);
    }
    assert_eq!(
        probe_heic(b"\xFF\xD8\xFFno HEIC", "heic"),
        Err(MediaError::NotAStillImage)
    );
}

/// This process never runs the system's decoders for a photo: the program's own decoder refuses one,
/// though the build could read it.
#[test]
fn the_programs_own_decoder_refuses_a_heic() {
    let refused = MediaError::UnsupportedFormat {
        format: StillFormat::Heic,
        op: FormatOp::Decode,
    };
    assert_eq!(
        decode_guarded(&RawshiftDecoder, PHONE, "heic"),
        Err(refused.clone())
    );
    assert_eq!(RawshiftDecoder.probe(PHONE, "heic"), Err(refused));
}

#[test]
fn pixels_from_outside_become_a_still_in_the_photos_colours() {
    let still = heic_still(PHONE, plain(80, 120, [196, 10, 56, 255])).unwrap();
    assert_eq!((still.width(), still.height()), (80, 120));
    assert_eq!(still.format, StillFormat::Heic);
    assert_eq!(still.orientation_applied, 1);
    assert_eq!(still.gamut, Gamut::DisplayP3);
    let shown = still.srgb_within(8).rgba;
    // Display P3's red is stronger than sRGB's, so its number rises.
    assert!(shown[0] > 205, "{:?}", &shown[..4]);
}

#[test]
fn pixels_that_do_not_fit_their_size_are_refused() {
    let mut short = plain(80, 120, [0; 4]);
    short.rgba.pop();
    assert!(matches!(
        heic_still(PHONE, short),
        Err(MediaError::BufferLengthMismatch { .. })
    ));
    let flat = heic_still(PHONE, plain(80, 0, [0; 4]));
    assert!(matches!(flat, Err(MediaError::ZeroDimension { .. })));
    let huge = RgbaImage {
        width: 60_000,
        height: 60_000,
        rgba: Vec::new(),
    };
    assert!(matches!(
        heic_still(PHONE, huge),
        Err(MediaError::PixelBudgetExceeded { .. })
    ));
}
