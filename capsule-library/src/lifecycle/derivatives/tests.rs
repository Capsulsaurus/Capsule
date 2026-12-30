use capsule_core::crypto::hash;
use capsule_core::crypto::provenance::DerivativeManifest;
use capsule_core::derivative_format::{DerivativeFormat, verify_derivative_format};
use capsule_core::lqip::Gamut;
use capsule_core::media::Decoder as _;
use capsule_core::sidecar::sidecar_v1::{SIDECAR_SCHEMA_V1, SidecarV1};
use gamut_core::{Dimensions, EncodeImage, ImageRef, Rgb8};
use gamut_jpeg::JpegEncoder;
use gamut_png::PngEncoder;
use tempfile::TempDir;

use super::super::{DerivativeStatus, SignedImportOptions, Workspace, fast_workspace};
use super::*;

/// Delivery formats this build encodes: AVIF, plus the JXL master under `capsule-core`'s
/// `media-linked-codecs`.
///
/// Read from what core encodes rather than from a `cfg!` here: the codec feature is
/// `capsule-core`'s, and a workspace build can turn it on through another dependent (the CLI)
/// without turning on this crate's pass-through of the same name.
fn delivery_formats_encoded() -> usize {
    if DerivativeFormat::Jxl.is_encodable() {
        2
    } else {
        1
    }
}

/// The format this build writes first for a tier, and its file extension: the JXL master where
/// its encoder is linked, AVIF otherwise.
///
/// Named here rather than read from the delivery order, so a build that starts writing another
/// format first fails the tests that use it.
fn first_format() -> (DerivativeFormat, &'static str) {
    if DerivativeFormat::Jxl.is_encodable() {
        (DerivativeFormat::Jxl, "jxl")
    } else {
        (DerivativeFormat::Avif, "avif")
    }
}

/// Manifests a still between the two caps yields: a thumbnail in every encoded delivery format, and
/// the `original` marker for the preview.
fn manifests_per_midsize_still() -> usize {
    delivery_formats_encoded() + 1
}

/// A deterministic RGB gradient, `width` x `height`, encoded with one of gamut's encoders.
fn encoded(encoder: &impl EncodeImage<Rgb8>, width: u32, height: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let mut data = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            data.push((x * 255 / w) as u8);
            data.push((y * 255 / h) as u8);
            data.push(((x + y) * 255 / (w + h)) as u8);
        }
    }
    let size = Dimensions::new(width, height).expect("a fixture frame has non-zero dimensions");
    let image = ImageRef::<Rgb8>::new(&data, size).expect("the samples fill the frame");
    let mut bytes = Vec::new();
    encoder
        .encode_image(image, &mut bytes)
        .expect("the fixture encodes");
    bytes
}

/// A JPEG carrying an EXIF orientation tag, so the decode path has a transform to apply and
/// the sidecar's dimensions have to disagree with the stored ones.
pub(crate) fn jpeg(width: u32, height: u32, orientation: Option<u16>) -> Vec<u8> {
    let mut encoder = JpegEncoder::new().with_quality(90);
    if let Some(orientation) = orientation {
        // A TIFF header, then a directory of one entry: tag 0x0112, one SHORT.
        let mut exif = b"II\x2A\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
        exif.extend(u32::from(orientation).to_le_bytes());
        exif.extend([0; 4]);
        encoder = encoder.with_exif(&exif);
    }
    encoded(&encoder, width, height)
}

pub(in crate::lifecycle) fn png(width: u32, height: u32) -> Vec<u8> {
    encoded(&PngEncoder::new(), width, height)
}

/// A workspace with fast Argon2 params and its default album created.
pub(super) fn workspace(dir: &Path) -> (Workspace, Uuid) {
    let mut ws = fast_workspace(dir);
    let album = ws.default_album_id();
    ws.create_album_with_id(album, "Imports").unwrap();
    (ws, album)
}

/// Write `bytes` into `dir` under `name` and import it, returning the receipt.
fn import(
    ws: &mut Workspace,
    album: Uuid,
    dir: &Path,
    name: &str,
    bytes: &[u8],
) -> super::super::SignedImport {
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    ws.import_asset_with(album, &path, &SignedImportOptions::default())
        .expect("the import commits")
}

/// Read back the signed sidecar an import wrote, from the library directory alone.
fn sidecar_of(root: &Path, asset_id: Uuid) -> SidecarV1 {
    let mut stack = vec![root.join("media")];
    let name = format!("{}.sidecar.cbor", asset_id.simple());
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if entry.file_name() == std::ffi::OsString::from(&name) {
                let bytes = fs::read(&path).unwrap();
                return SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1)
                    .expect("the sidecar decodes");
            }
        }
    }
    panic!("no sidecar for {asset_id}");
}

/// The folder of the pictures of `asset_id`.
pub(crate) fn pictures_of(ws: &Workspace, asset_id: &Uuid) -> std::path::PathBuf {
    ws.pictures_dir(&ws.dir_of(ws.asset(asset_id).unwrap()))
}

/// The record of the derivatives of `asset_id`.
pub(crate) fn record_of(ws: &Workspace, asset_id: &Uuid) -> std::path::PathBuf {
    let dir = ws.dir_of(ws.asset(asset_id).unwrap());
    DerivativeRecord::path(&dir, *asset_id)
}

/// [`pictures_of`], from the library directory alone.
fn derivatives_dir(root: &Path, asset_id: Uuid) -> std::path::PathBuf {
    let mut stack = vec![root.join("media")];
    let name = format!("{}.sidecar.cbor", asset_id.simple());
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if entry.file_name() == std::ffi::OsString::from(&name) {
                let months = crate::library::derivative_root::DerivativeRoot::of_library(root);
                return months.month(crate::lifecycle::open::month_dir_timestamp(&dir));
            }
        }
    }
    panic!("no bucket for {asset_id}");
}

/// **The acceptance case, and the first production caller of `capsule_core::lqip`.**
///
/// A decodable still imports with real pixel dimensions and a 32-byte chromahash placeholder
/// inside the *signed* sidecar, and the sidecar still verifies — the placeholder is
/// signature-covered, so producing it is a signature-visible change and has to be checked as
/// one.
#[test]
fn a_decodable_still_imports_with_pixel_dimensions_and_an_lqip() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());

    let receipt = import(
        &mut ws,
        album,
        src.path(),
        "photo.jpg",
        &jpeg(320, 240, None),
    );
    assert_eq!(receipt.derivatives, DerivativeStatus::Decoded);
    assert_eq!(
        receipt.deferred_formats,
        (DerivativeFormat::STILL_DELIVERY_ORDER.len() - delivery_formats_encoded()) as u32,
        "the thumbnail's formats with no encoder are deferred: WebP, and JXL without \
             `media-linked-codecs`. The original is the preview, which defers nothing"
    );

    let sidecar = sidecar_of(lib.path(), receipt.asset_id);
    let dimensions = sidecar
        .dimensions
        .as_ref()
        .expect("dimensions from decoded pixels");
    assert_eq!((dimensions.width, dimensions.height), (320, 240));
    assert_eq!(
        sidecar.content_type, "image/jpeg",
        "the content type is header-derived"
    );

    let lqip = sidecar.lqip.as_ref().expect("the LQIP producer ran");
    assert_eq!(lqip.chromahash.len(), 32, "DEFAULT_TIER is 32 bytes");
    assert_eq!(lqip.format_version, capsule_core::lqip::LQIP_FORMAT_V2);
    assert!(
        Lqip::from_bytes(&lqip.chromahash).is_ok(),
        "the stored payload is a structurally valid chromahash"
    );

    assert!(
        sidecar.verify(ws.device_directory()),
        "the sidecar signature covers the placeholder it now carries"
    );
}

/// **Issue #588, through the real import.** An AVIF original imports `Decoded` on any host, with
/// pixel dimensions, a placeholder and a JXL thumbnail. The source AVIF comes from gamut's encoder
/// because the suite commits no binary fixtures.
#[cfg(feature = "media-linked-codecs")]
#[test]
fn an_avif_original_imports_with_dimensions_an_lqip_and_derivatives() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());

    let avif = encoded(&gamut_avif::AvifEncoder::lossy(90), 512, 384);
    let receipt = import(&mut ws, album, src.path(), "photo.avif", &avif);
    let sidecar = sidecar_of(lib.path(), receipt.asset_id);
    assert_eq!(sidecar.content_type, "image/avif");
    assert!(sidecar.verify(ws.device_directory()));
    assert_eq!(receipt.derivatives, DerivativeStatus::Decoded);
    let dimensions = sidecar.dimensions.as_ref().expect("pixel dimensions");
    assert_eq!((dimensions.width, dimensions.height), (512, 384));
    assert!(
        sidecar.lqip.is_some(),
        "the placeholder came from the AVIF's pixels"
    );
    assert!(sidecar.verify(ws.device_directory()));

    let stem = receipt.asset_id.simple().to_string();
    let thumb = derivatives_dir(lib.path(), receipt.asset_id).join(format!("{stem}.thumbnail.jxl"));
    let decoded = capsule_core::media::RawshiftDecoder
        .decode(&fs::read(&thumb).unwrap(), "jxl")
        .expect("the thumbnail decodes");
    assert_eq!((decoded.width(), decoded.height()), (256, 192));
}

/// The sidecar's dimensions are the **upright** ones. A quarter-turned JPEG's stored width
/// is its EXIF `PixelXDimension`, transposed relative to what a viewer shows, so taking the
/// decoded pixels rather than the tag is the whole point.
#[test]
fn a_rotated_still_records_upright_dimensions() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());

    let receipt = import(
        &mut ws,
        album,
        src.path(),
        "portrait.jpg",
        &jpeg(320, 240, Some(6)),
    );
    assert_eq!(receipt.derivatives, DerivativeStatus::Decoded);

    let sidecar = sidecar_of(lib.path(), receipt.asset_id);
    let dimensions = sidecar.dimensions.as_ref().expect("dimensions");
    assert_eq!(
        (dimensions.width, dimensions.height),
        (240, 320),
        "orientation 6 is a quarter-turn, so the sidecar records the transposed pair"
    );
}

/// Thumbnail bytes and a signed manifest bundle land on disk, at the layout the upload
/// bundle reader already looks for, and the bundle re-verifies against the bytes beside it.
#[test]
fn an_import_persists_thumbnail_bytes_and_a_verifying_manifest_bundle() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());

    let receipt = import(&mut ws, album, src.path(), "big.png", &png(512, 384));
    assert_eq!(receipt.derivatives, DerivativeStatus::Decoded);

    let dir = derivatives_dir(lib.path(), receipt.asset_id);
    let stem = receipt.asset_id.simple().to_string();
    let (format, extension) = first_format();
    let thumb = dir.join(format!("{stem}.thumbnail.{extension}"));
    let bundle_path = record_of(&ws, &receipt.asset_id);
    assert!(thumb.is_file(), "thumbnail bytes at {}", thumb.display());
    assert!(bundle_path.is_file(), "a manifest bundle beside them");

    let bytes = fs::read(&thumb).unwrap();
    let manifests: Vec<DerivativeManifest> =
        cbor::from_slice(&fs::read(&bundle_path).unwrap()).expect("the bundle decodes");
    // The thumbnail in the build's first format leads.
    assert_eq!(manifests.len(), manifests_per_midsize_still());
    let core = &manifests[0].core;
    assert_ne!(
        core.ciphertext_hash,
        hash::hash_bytes(&bytes),
        "the manifest addresses the ciphertext, never the plaintext on disk"
    );
    assert_ne!(
        core.nonce_prefix, [0u8; 7],
        "and it records the prefix that ciphertext was produced under"
    );
    assert_eq!(core.source_asset_id, receipt.asset_id);
    assert_eq!(
        verify_derivative_format(&manifests[0]),
        Ok(Some(format)),
        "the persisted format is inside the closed set, and the one this build writes"
    );

    // The bytes really are a 256 px picture of that format.
    let decoded = capsule_core::media::RawshiftDecoder
        .decode(&bytes, extension)
        .expect("the persisted thumbnail decodes");
    assert_eq!((decoded.width(), decoded.height()), (256, 192));
}

/// A still already inside the tier cap gets the signed `original` sentinel: a manifest that
/// says `original` and content-addresses the source, and **no derivative bytes on disk**.
///
/// The absent bytes are the point, and they are what "the tier *references* the original"
/// means. Writing a copy would put the original — EXIF and GPS intact — in
/// `derivatives/{uuid}.thumbnail.{ext}` and therefore into the derivative blob of the upload
/// bundle, which is the one place a re-encoded thumbnail is metadata-free by construction.
/// The signed marker is still there, so this stays distinct from an absent derivative, which
/// means "rebuild me".
#[test]
fn a_small_still_persists_the_original_sentinel_without_copying_it() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());

    let original = png(128, 96);
    let receipt = import(&mut ws, album, src.path(), "small.png", &original);
    assert_eq!(receipt.derivatives, DerivativeStatus::Decoded);
    assert_eq!(receipt.deferred_formats, 0, "a sentinel defers nothing");

    let dir = derivatives_dir(lib.path(), receipt.asset_id);

    assert!(
        !dir.exists(),
        "the sentinels write their manifests and no derivative bytes"
    );

    let manifests: Vec<DerivativeManifest> =
        cbor::from_slice(&fs::read(record_of(&ws, &receipt.asset_id)).unwrap())
            .expect("the bundle decodes");
    let roles: Vec<DerivativeRole> = manifests.iter().map(|m| m.core.role).collect();
    assert_eq!(roles, [DerivativeRole::Thumbnail, DerivativeRole::Preview]);
    // The sentinel references the original *blob*: it signs the original manifest's own
    // ciphertext address and nonce prefix, not the plaintext's.
    let state = ws.asset(&receipt.asset_id).expect("the asset is held");
    let original_core = &state
        .chain
        .records()
        .last()
        .expect("a create record")
        .manifest
        .core;
    for manifest in &manifests {
        assert_eq!(manifest.core.format, "original");
        assert_eq!(
            manifest.core.ciphertext_hash, original_core.ciphertext_hash,
            "the sentinel points at the blob a receiver already holds"
        );
        assert_eq!(
            manifest.core.nonce_prefix, original_core.nonce_prefix,
            "under the same key the original was encrypted with"
        );
        assert_ne!(
            manifest.core.ciphertext_hash,
            hash::hash_bytes(&original),
            "which is not the plaintext's address"
        );
        assert_eq!(
            verify_derivative_format(manifest),
            Err(DerivativeFormat::Original.mime().to_owned()),
            "the sentinel is local: a receiver refuses it"
        );
    }
}

/// A still over both caps gets a file for each tier in each format this build encodes, and the
/// preview on disk is held to its cap.
#[test]
fn a_large_still_persists_a_preview_held_to_the_cap() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());
    let receipt = import(&mut ws, album, src.path(), "wide.png", &png(3200, 64));

    let dir = derivatives_dir(lib.path(), receipt.asset_id);
    let stem = receipt.asset_id.simple().to_string();
    let mut previews = 0;
    for format in DerivativeFormat::STILL_DELIVERY_ORDER {
        let extension = format.extension().expect("a delivery format has one");
        for tier in ["thumbnail", "preview"] {
            let file = dir.join(format!("{stem}.{tier}.{extension}"));
            assert_eq!(file.is_file(), format.is_encodable(), "{}", file.display());
        }
        if format.is_encodable() {
            let bytes = fs::read(dir.join(format!("{stem}.preview.{extension}"))).unwrap();
            let decoded = capsule_core::media::RawshiftDecoder
                .decode(&bytes, extension)
                .expect("the persisted preview decodes");
            assert_eq!((decoded.width(), decoded.height()), (3072, 61), "{format}");
            previews += 1;
        }
    }
    assert_eq!(previews, delivery_formats_encoded());
}

/// A stored derivative is read back in the first format this build writes, and only while its file
/// is the one its manifest signed for.
#[test]
fn a_stored_derivative_is_read_back_while_its_file_is_the_signed_one() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());
    let id = import(&mut ws, album, src.path(), "wide.png", &png(3200, 64)).asset_id;
    let (format, extension) = first_format();
    let dir = derivatives_dir(lib.path(), id);
    let file =
        |tier: &str, extension: &str| dir.join(format!("{}.{tier}.{extension}", id.simple()));

    for (role, tier) in [
        (DerivativeRole::Thumbnail, "thumbnail"),
        (DerivativeRole::Preview, "preview"),
    ] {
        let stored = ws.stored_derivative(&id, role).unwrap().expect("held");
        assert_eq!((stored.role, stored.format), (role, format));
        assert_eq!(stored.bytes, fs::read(file(tier, extension)).unwrap());
    }

    // The next format this build wrote stands in for a file that was changed.
    fs::write(file("preview", extension), b"not what was signed").unwrap();
    let next = ws.stored_derivative(&id, DerivativeRole::Preview).unwrap();
    let next = next.map(|stored| stored.format);
    let other = (delivery_formats_encoded() == 2).then_some(DerivativeFormat::Avif);
    assert_eq!(next, other);

    for format in DerivativeFormat::STILL_DELIVERY_ORDER {
        let _ = fs::remove_file(file("thumbnail", format.extension().unwrap()));
    }
    let gone = ws
        .stored_derivative(&id, DerivativeRole::Thumbnail)
        .unwrap();
    assert_eq!(gone, None, "a manifest without its file");

    fs::write(record_of(&ws, &id), b"?").unwrap();
    let torn = ws.stored_derivative(&id, DerivativeRole::Preview).unwrap();
    assert_eq!(torn, None, "a bundle that does not decode");
}

/// Where the original serves as the tier, or nothing was made, there is nothing stored to read.
#[test]
fn an_original_that_is_its_own_tier_has_no_stored_derivative() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());
    let small = import(&mut ws, album, src.path(), "small.png", &png(128, 96)).asset_id;
    let broken = import(&mut ws, album, src.path(), "broken.jpg", b"no picture").asset_id;
    for id in [small, broken] {
        for role in [DerivativeRole::Thumbnail, DerivativeRole::Preview] {
            assert_eq!(ws.stored_derivative(&id, role).unwrap(), None);
        }
    }
    let unknown = ws.stored_derivative(&Uuid::now_v7(), DerivativeRole::Preview);
    assert!(matches!(unknown, Err(LifecycleError::NotFound(_))));
}

/// **Decision 22's degradation path, through the real import.** A codec that refuses a frame
/// the decoder accepted costs this asset its thumbnail and **nothing else**: the original
/// commits, signed and self-verifying, with real pixel dimensions and a real placeholder,
/// and the run reports `DecodeFailed` so somebody can look at it.
///
/// Reverting `prepare_still`'s match arm to a bare `?` must fail this test — that is what it
/// is for. Before the review round the code did exactly that, and because the failure
/// happened *before* the asset's files were written, an encoder refusal lost the original from the
/// backup outright.
#[test]
fn a_codec_refusal_costs_the_thumbnail_and_not_the_backup() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());
    let path = src.path().join("photo.png");
    fs::write(&path, png(512, 384)).unwrap();

    let receipt = super::with_sealer_fault(super::SealerFault::Refuse, || {
        ws.import_asset_with(album, &path, &SignedImportOptions::default())
            .expect("a codec refusal must never fail the import")
    });

    assert_eq!(
        receipt.derivatives,
        DerivativeStatus::DecodeFailed,
        "reported as a real problem rather than an expected gap"
    );
    assert_eq!(receipt.deferred_formats, 0);

    // The half that must not be lost: a signed, encrypted, self-verifying original.
    assert_eq!(
        ws.verify(&receipt.asset_id).unwrap(),
        capsule_core::crypto::verify_asset::VerifyOutcome::Accept
    );
    let sidecar = sidecar_of(lib.path(), receipt.asset_id);
    let dimensions = sidecar.dimensions.as_ref().expect("real pixel dimensions");
    assert_eq!((dimensions.width, dimensions.height), (512, 384));
    assert_eq!(
        sidecar.lqip.as_ref().map(|l| l.chromahash.len()),
        Some(32),
        "the placeholder came from the decode, which succeeded"
    );
    assert!(
        !derivatives_dir(lib.path(), receipt.asset_id).exists(),
        "and no derivative was written"
    );
}

/// **Decision 23's guard, through the real import.** A codec that *panics* on a frame the
/// decoder accepted is caught, and the import still commits.
///
/// Driven through `import_asset_with` rather than by calling `guarded` directly: a test that
/// calls the guard itself stays green even if every production call site is deleted, which
/// is precisely the hole this replaces. Deleting the guard around generation makes this test
/// abort the process rather than fail — which is the failure mode it exists to prevent.
#[test]
fn a_codec_panic_is_caught_and_the_import_still_commits() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());
    let path = src.path().join("photo.png");
    fs::write(&path, png(512, 384)).unwrap();

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let receipt = super::with_sealer_fault(super::SealerFault::Panic, || {
        ws.import_asset_with(album, &path, &SignedImportOptions::default())
            .expect("a codec panic must never fail the import")
    });
    std::panic::set_hook(previous);

    assert_eq!(receipt.derivatives, DerivativeStatus::DecodeFailed);
    assert_eq!(
        ws.verify(&receipt.asset_id).unwrap(),
        capsule_core::crypto::verify_asset::VerifyOutcome::Accept,
        "one panicking photo does not cost the asset, let alone the rest of the run"
    );
    let sidecar = sidecar_of(lib.path(), receipt.asset_id);
    assert!(sidecar.lqip.is_some(), "the placeholder still landed");
}

/// A format with no codec here, and bytes that are no still at all: both import as signed,
/// verifiable originals, with EXIF-or-nothing dimensions, no placeholder, no derivative
/// files, and the reason recorded.
#[test]
fn an_undecodable_original_still_imports_with_the_reason_recorded() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());

    // A real HEIC header (ISO-BMFF `ftyp heic`) with no payload: recognised, no codec.
    let mut heic = vec![0, 0, 0, 0x20];
    heic.extend_from_slice(b"ftypheic");
    heic.extend_from_slice(&[0; 16]);
    let deferred = import(&mut ws, album, src.path(), "shot.heic", &heic);
    assert_eq!(deferred.derivatives, DerivativeStatus::DeferredNoCodec);
    assert_eq!(deferred.deferred_formats, 0, "nothing was attempted");

    let sidecar = sidecar_of(lib.path(), deferred.asset_id);
    assert!(sidecar.lqip.is_none(), "no pixels, no placeholder");
    assert!(
        sidecar.dimensions.is_none(),
        "no pixels and no EXIF dimensions"
    );
    assert_eq!(
        sidecar.content_type, "image/heic",
        "the header still names the format, codec or not"
    );
    assert!(
        !derivatives_dir(lib.path(), deferred.asset_id).exists(),
        "no derivative directory is created for an asset with no derivatives"
    );

    // Not a still at all: a video, whose derivatives are deferred until video codecs land
    // rather than inapplicable (issue #695).
    let video = import(
        &mut ws,
        album,
        src.path(),
        "clip.mp4",
        b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom",
    );
    assert_eq!(video.derivatives, DerivativeStatus::DeferredNoCodec);
    assert_eq!(
        sidecar_of(lib.path(), video.asset_id).content_type,
        "video/mp4",
        "the extension table still types a video"
    );

    // Both are signed, encrypted, self-verifying backups regardless.
    for id in [deferred.asset_id, video.asset_id] {
        assert_eq!(
            ws.verify(&id).unwrap(),
            capsule_core::crypto::verify_asset::VerifyOutcome::Accept
        );
    }
}

/// Seal `bytes` as a guest drop claiming `content_type`, stage it, and adopt it.
fn adopt(
    ws: &mut Workspace,
    album: Uuid,
    bytes: &[u8],
    content_type: &str,
) -> (capsule_core::drop::AdoptedDrop, Vec<u8>) {
    use capsule_core::drop::{DropAdopter, LinkCaps, UploadLinkIssuer, seal_drop};

    let link = UploadLinkIssuer::create_link(ws, LinkCaps::default(), None).unwrap();
    let sealed = seal_drop(bytes, &link.drop_pubkey, link.link_id, content_type, None).unwrap();
    let ciphertext = sealed.ciphertext.clone();
    let drop_id = ws.receive_drop(link.link_id, sealed).unwrap();
    let adopted = DropAdopter::adopt(ws, drop_id, album).expect("the adoption commits");
    (adopted, ciphertext)
}

/// **Issue #555's acceptance case.** An adopted drop runs the import's still pipeline: a
/// decodable JPEG gets pixel dimensions, a chromahash LQIP and a header-derived
/// `content_type` in its signed sidecar, and signed thumbnail derivatives on disk — under
/// their own AMK-derived keys, beside an original whose key is the guest's wrapped `K` —
/// and the asset still `verify`-accepts and pushes with those derivatives in its bundle.
#[test]
fn a_decodable_drop_adopts_with_dimensions_an_lqip_and_derivatives() {
    let lib = TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());

    // The guest claims a generic type; the header is what the sidecar records.
    let (adopted, staged) = adopt(
        &mut ws,
        album,
        &jpeg(512, 384, None),
        "application/octet-stream",
    );
    let asset_id = adopted.asset_id();
    assert_eq!(adopted.derivatives, DerivativeStatus::Decoded);
    assert_eq!(
        adopted.manifest.core.key_mode,
        capsule_core::crypto::provenance::KeyMode::Wrapped
    );

    let sidecar = sidecar_of(lib.path(), asset_id);
    let dimensions = sidecar.dimensions.as_ref().expect("dimensions from pixels");
    assert_eq!((dimensions.width, dimensions.height), (512, 384));
    assert_eq!(sidecar.content_type, "image/jpeg", "header-derived");
    let lqip = sidecar.lqip.as_ref().expect("the LQIP producer ran");
    assert_eq!(lqip.chromahash.len(), 32);
    assert!(sidecar.verify(ws.device_directory()));

    // At least one signed derivative manifest, sealed under a prefix other than the
    // guest's, beside thumbnail bytes on disk.
    let dir = derivatives_dir(lib.path(), asset_id);
    let stem = asset_id.simple().to_string();
    let manifests: Vec<DerivativeManifest> =
        cbor::from_slice(&fs::read(record_of(&ws, &asset_id)).unwrap())
            .expect("the bundle decodes");
    assert_eq!(manifests.len(), manifests_per_midsize_still());
    assert_eq!(manifests[0].core.source_asset_id, asset_id);
    let (format, extension) = first_format();
    assert_eq!(verify_derivative_format(&manifests[0]), Ok(Some(format)));
    assert_ne!(
        manifests[0].core.nonce_prefix,
        adopted.manifest.core.nonce_prefix
    );
    assert!(
        dir.join(format!("{stem}.thumbnail.{extension}")).is_file(),
        "a {format} thumbnail on disk"
    );

    // The asset still verifies, its index row carries the dimensions, and a push bundle
    // carries the guest's ciphertext byte for byte plus derivatives whose re-derived
    // ciphertext matches their signed address (the bundle reader drops any that do not).
    assert_eq!(
        ws.verify(&asset_id).unwrap(),
        capsule_core::crypto::verify_asset::VerifyOutcome::Accept
    );
    let row = ws
        .db()
        .find_by_uuid(&asset_id.to_string())
        .unwrap()
        .expect("an index row");
    assert_eq!((row.width, row.height), (Some(512), Some(384)));
    let bundle = ws.upload_bundle(&asset_id).unwrap();
    assert_eq!(bundle.original.to_vec().unwrap(), staged);
    assert_eq!(bundle.content_type, "image/jpeg");
    assert!(
        !bundle.derivatives.is_empty(),
        "the derived-key derivatives ship beside the wrapped-key original"
    );
}

/// An undecodable drop still adopts: no placeholder, no derivatives, the reason reported in
/// [`AdoptedDrop::derivatives`](capsule_core::drop::AdoptedDrop::derivatives), and a
/// `verify`-accepting asset regardless.
#[test]
fn an_undecodable_drop_still_adopts_with_the_reason_reported() {
    let lib = TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());

    let mut heic = vec![0, 0, 0, 0x20];
    heic.extend_from_slice(b"ftypheic");
    heic.extend_from_slice(&[0; 16]);
    let cases: [(&[u8], &str, DerivativeStatus, &str); 3] = [
        // Recognised by its header, no codec in this build.
        (
            &heic,
            "image/jpeg",
            DerivativeStatus::DeferredNoCodec,
            "image/heic",
        ),
        // A JPEG header over bytes that do not decode.
        (
            b"\xFF\xD8\xFF not really a photo",
            "image/jpeg",
            DerivativeStatus::DecodeFailed,
            "image/jpeg",
        ),
        // No still at all: the guest's claimed type is the fallback.
        (
            b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom",
            "video/mp4",
            DerivativeStatus::NotAKnownStill,
            "video/mp4",
        ),
    ];
    for (bytes, claimed, status, content_type) in cases {
        let (adopted, _) = adopt(&mut ws, album, bytes, claimed);
        let asset_id = adopted.asset_id();
        assert_eq!(adopted.derivatives, status, "{content_type}");
        assert_eq!(adopted.deferred_formats, 0, "nothing was attempted");
        let sidecar = sidecar_of(lib.path(), asset_id);
        assert_eq!(sidecar.content_type, content_type);
        assert!(sidecar.lqip.is_none());
        assert!(sidecar.dimensions.is_none(), "no pixels and no EXIF");
        assert!(
            !record_of(&ws, &asset_id).exists(),
            "no derivative bundle for an asset with no derivatives"
        );
        assert_eq!(
            ws.verify(&asset_id).unwrap(),
            capsule_core::crypto::verify_asset::VerifyOutcome::Accept
        );
    }
}

/// The placeholder takes no memory that grows with the frame. Chromahash 0.7 took 80 bytes for each pixel,
/// 240 MB for this one, so a photo of 128 megapixels took 10 GB.
///
/// It reads the peak of the whole process, so it needs the process of its own that nextest gives it.
#[cfg(target_os = "linux")]
#[test]
fn a_placeholder_takes_a_fixed_amount_of_memory() {
    fn peak_kib() -> u64 {
        let status = fs::read_to_string("/proc/self/status").expect("the status of a process");
        let peak = status
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))
            .expect("the peak is in it");
        let number = peak.trim().trim_end_matches(" kB");
        number.parse().expect("a number of KiB")
    }

    let frame = [90, 120, 60, 255].repeat(2000 * 1500);
    let before = peak_kib();
    Lqip::encode(2000, 1500, &frame, Gamut::Srgb).expect("valid frame");
    let grown = peak_kib() - before;
    assert!(grown < 16 * 1024, "the encode took {grown} KiB");
}
