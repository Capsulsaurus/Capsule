//! The choice of a picture, and the decode behind its guard.

use capsule_core::media::{DecodedImage, MediaError, MediaMetadata, RawshiftDecoder};

use super::*;
use crate::testing::{Scratch, png};

#[test]
fn only_a_decodable_still_is_read_for_a_preview() {
    assert_eq!(previewable("jpg"), Ok(()));
    assert_eq!(previewable("png"), Ok(()));
    assert_eq!(
        previewable("heic"),
        Err(
            "nothing on this system reads image/heic stills; 'capsule decoders' says more"
                .to_owned()
        )
    );
    assert_eq!(
        previewable("mov"),
        Err("a .mov original is not a still this build decodes".to_owned())
    );
}

struct Panicking;

impl Decoder for Panicking {
    fn probe(&self, _: &[u8], _: &str) -> Result<MediaMetadata, MediaError> {
        panic!("a hostile original")
    }

    fn decode(&self, _: &[u8], _: &str) -> Result<DecodedImage, MediaError> {
        panic!("a hostile original")
    }
}

/// A file of the user's own.
fn own<'a>(bytes: &'a [u8], ext: &'a str) -> Original<'a> {
    Original {
        path: Path::new("photo"),
        bytes,
        ext,
        from_guest: false,
    }
}

#[test]
fn a_preview_is_decoded_and_downscaled_to_the_edge() {
    let preview =
        decode_preview(&RawshiftDecoder, own(&png(400, 200), "png"), 100).expect("a PNG decodes");
    assert_eq!((preview.width, preview.height), (100, 50));
    assert_eq!(preview.rgba.len(), 100 * 50 * 4);
    // Smaller than the edge: kept as it is.
    let preview = decode_preview(&RawshiftDecoder, own(&png(40, 20), "png"), 100).expect("decodes");
    assert_eq!((preview.width, preview.height), (40, 20));
}

#[test]
fn a_panicking_codec_costs_the_preview_only() {
    let reason = decode_preview(&Panicking, own(b"bytes", "jpg"), 100).expect_err("no preview");
    assert_eq!(reason, MediaError::DecoderPanic.in_plain_words());
}

#[test]
fn bytes_that_are_no_image_say_why() {
    let reason =
        decode_preview(&RawshiftDecoder, own(b"not an image", "jpg"), 100).expect_err("no preview");
    assert!(
        reason.starts_with("the picture could not be read"),
        "{reason}"
    );
}

/// A 16x8 baseline JPEG, flat orange: the embedded preview the pane tests stand in for one a
/// RAW original carries (`capsule-core` tests the extraction itself over real ARW and DNG
/// fixtures).
const PREVIEW_JPEG: &str = "ffd8ffe000104a46494600010100000100010000ffdb004300100b0c0e0c0a100e0d0e1211101318281a181616183123251d283a333d3c3933383740485c4e404457453738506d51575f626768673e4d71797064785c656763ffdb0043011112121815182f1a1a2f634238426363636363636363636363636363636363636363636363636363636363636363636363636363636363636363636363636363ffc00011080008001003012200021101031101ffc4001500010100000000000000000000000000000002ffc40014100100000000000000000000000000000000ffc40014010100000000000000000000000000000005ffc40014110100000000000000000000000000000000ffda000c03010002110311003f009005997fffd9";

fn embedded(width: u32, height: u32, jpeg: Vec<u8>) -> media::EmbeddedPreview {
    media::EmbeddedPreview {
        jpeg,
        width,
        height,
        orientation: 1,
    }
}

#[test]
fn the_ladder_picks_an_embedded_preview_that_covers_the_pane() {
    assert_eq!(preview_source(None, 1024), PreviewSource::Original);
    let covering = embedded(1024, 683, Vec::new());
    assert_eq!(
        preview_source(Some(&covering), 1024),
        PreviewSource::Embedded
    );
    // Large enough for a grid thumbnail, not for the pane: the original is decoded.
    let small = embedded(800, 600, Vec::new());
    assert_eq!(preview_source(Some(&small), 1024), PreviewSource::Original);
}

#[test]
fn a_covering_embedded_preview_is_shown_without_decoding_the_original() {
    let jpeg = hex::decode(PREVIEW_JPEG).expect("hex");
    let preview = embedded(16, 8, jpeg);
    // The panicking decoder proves the original is never touched.
    let shown = decode_preview_from(&Panicking, Some(&preview), own(b"bytes", "arw"), 16)
        .expect("the embedded preview decodes");
    assert_eq!((shown.width, shown.height), (16, 8));
    let shown = decode_preview_from(&Panicking, Some(&preview), own(b"bytes", "arw"), 8)
        .expect("downscaled to the pane");
    assert_eq!((shown.width, shown.height), (8, 4));
}

#[test]
fn an_embedded_preview_that_does_not_decode_falls_back_to_the_original() {
    let broken = embedded(400, 200, b"\xFF\xD8 not a JPEG".to_vec());
    let shown = decode_preview_from(
        &RawshiftDecoder,
        Some(&broken),
        own(&png(40, 20), "png"),
        100,
    )
    .expect("the original decodes");
    assert_eq!((shown.width, shown.height), (40, 20));
}

#[test]
fn preview_debug_leaves_out_the_pixels() {
    assert_eq!(
        format!(
            "{:?}",
            decode_preview(&RawshiftDecoder, own(&png(2, 1), "png"), 2).expect("decodes")
        ),
        "PreviewImage { width: 2, height: 1, .. }"
    );
}

// ── What is stored ───────────────────────────────────────────────────────────

/// A library with one PNG of this size.
fn library(scratch: &Scratch, width: u32, height: u32) -> (Workspace, Uuid) {
    let mut ws = scratch.create();
    let source = scratch.path("picture.png");
    std::fs::write(&source, png(width, height)).expect("a picture");
    let album = ws.default_album_id();
    let id = ws.import_asset(album, &source).expect("an import");
    (ws, id)
}

fn roles(sources: &Sources) -> Vec<DerivativeRole> {
    sources.stored.iter().map(|stored| stored.role).collect()
}

#[test]
fn a_stored_derivative_stands_for_a_photo_without_its_original() {
    let scratch = Scratch::new();
    let (ws, id) = library(&scratch, 3200, 64);
    for (surface, held) in [
        (Surface::Grid, &[DerivativeRole::Thumbnail][..]),
        (
            Surface::Single,
            &[DerivativeRole::Thumbnail, DerivativeRole::Preview],
        ),
    ] {
        let mut sources = Sources::of(&ws, &id, surface).expect("a photo");
        assert_eq!(roles(&sources), held);
        assert!(sources.original.is_some());
        sources.original = None;
        let shown = sources.show(&RawshiftDecoder, surface, 200).expect("shown");
        assert_eq!(shown.width, 200);
    }
    let unknown = Sources::of(&ws, &Uuid::now_v7(), Surface::Grid);
    assert!(matches!(unknown, Err(LifecycleError::NotFound(_))));
}

/// A small photo has no preview of its own: its original is that.
#[test]
fn the_original_is_shown_where_no_preview_is_stored() {
    let scratch = Scratch::new();
    let (ws, id) = library(&scratch, 600, 300);
    let mut sources = Sources::of(&ws, &id, Surface::Single).expect("a photo");
    assert_eq!(sources.pixels, Some(600 * 300));
    assert_eq!(roles(&sources), [DerivativeRole::Thumbnail]);
    let show = |sources: &Sources| sources.show(&RawshiftDecoder, Surface::Single, 1000);
    assert_eq!(show(&sources).expect("shown").width, 600);
    sources.original = None;
    assert_eq!(show(&sources).expect("the thumbnail").width, 256);
    sources.stored.clear();
    let reason = show(&sources).expect_err("nothing is held");
    assert_eq!(reason, "the original is not on this device");
}

#[test]
fn a_stored_preview_that_does_not_decode_gives_way_to_the_original() {
    let scratch = Scratch::new();
    let (ws, id) = library(&scratch, 3200, 64);
    let mut sources = Sources::of(&ws, &id, Surface::Single).expect("a photo");
    for stored in &mut sources.stored {
        stored.bytes = b"torn".to_vec();
    }
    let shown = sources.show(&RawshiftDecoder, Surface::Single, 100);
    assert_eq!(shown.expect("shown").width, 100);
}

/// The reason stays for the user to read.
#[test]
fn a_photo_no_decoder_reads_says_why() {
    let sources = Sources {
        original: Some("picture.heic".into()),
        ext: "heic".to_owned(),
        from_guest: false,
        pixels: None,
        stored: Vec::new(),
    };
    assert_eq!(
        sources.show(&RawshiftDecoder, Surface::Single, 100),
        Err(
            "nothing on this system reads image/heic stills; 'capsule decoders' says more"
                .to_owned()
        )
    );
}

/// Put a file into the library of `ws` through an upload link.
fn from_guest(ws: &mut Workspace, name: &str, bytes: &[u8]) -> Uuid {
    use capsule_core::drop::{DropAdopter, LinkCaps, UploadLinkIssuer, seal_drop};

    let link = UploadLinkIssuer::create_link(ws, LinkCaps::default(), None).expect("a link");
    let (key, id) = (&link.drop_pubkey, link.link_id);
    let sealed = seal_drop(bytes, key, id, "image/jpeg", Some(name)).expect("sealed");
    let drop = ws.receive_drop(id, sealed).expect("staged");
    let album = ws.default_album_id();
    let adopted = DropAdopter::adopt(ws, drop, album).expect("adopted");
    adopted.asset_id()
}

/// A guest's AVIF is refused where the platform's decoder would read it, whatever the guest named it.
/// The user's own AVIF and a guest's PNG are shown.
#[test]
fn a_guests_avif_is_not_shown_by_the_platforms_decoder() {
    use gamut_avif::AvifEncoder;
    use gamut_core::{Dimensions, EncodeImage as _, ImageRef, Rgb8};

    let avif = |width: u32, height: u32| {
        let pixels = vec![90; width as usize * height as usize * 3];
        let size = Dimensions::new(width, height).expect("a size");
        let image = ImageRef::<Rgb8>::new(&pixels, size).expect("its pixels");
        let mut file = Vec::new();
        AvifEncoder::lossy(90)
            .encode_image(image, &mut file)
            .expect("an AVIF");
        file
    };
    let scratch = Scratch::new();
    let mut ws = scratch.create();
    let show = |ws: &Workspace, id: Uuid| {
        let mut sources = Sources::of(ws, &id, Surface::Single).expect("a photo");
        // The original is what is asked for here, as it is where no thumbnail was made.
        sources.stored.clear();
        sources.show(&RawshiftDecoder, Surface::Single, 100)
    };
    for (name, bytes) in [("a.avif", avif(64, 32)), ("b.jpg", avif(64, 48))] {
        let id = from_guest(&mut ws, name, &bytes);
        let refused = show(&ws, id).is_err_and(|reason| reason.contains("upload link"));
        assert_eq!(refused, media::StillFormat::Avif.needs_platform_decoder());
    }
    let picture = from_guest(&mut ws, "c.png", &png(40, 20));
    assert!(show(&ws, picture).is_ok());

    let source = scratch.path("own.avif");
    std::fs::write(&source, avif(32, 64)).expect("a picture");
    let album = ws.default_album_id();
    let own = ws.import_asset(album, &source).expect("an import");
    assert!(show(&ws, own).is_ok());
}
