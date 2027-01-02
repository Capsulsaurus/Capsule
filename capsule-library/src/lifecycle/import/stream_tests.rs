//! The streamed original: the head read, the tee, the staged library copy, and the size bound
//! on the EXIF scan.

use std::fs;
use std::io::Read;
use std::time::Duration;

use capsule_core::crypto::hash::{self, Sha256Hasher};
use capsule_core::media::video::fixtures::{mkv, mov};
use capsule_core::media::{Decoder as _, video};
use tempfile::TempDir;

use super::read::{
    FRAME_BYTES_PER_PIXEL, HELD_AFTER_PICTURE, SNIFF_LEN, derive_bytes, facts_bytes, outlook,
    scan_exif,
};
use super::write::{Over, Staged};
use super::*;
use crate::decoder::SystemDecoder;
use crate::exif::ExifExtract;
use crate::lifecycle::derivatives::ahead::tests::{Asked, Recorded};
use crate::lifecycle::derivatives::tests::jpeg;
use crate::lifecycle::{Previews, fast_workspace};
use crate::utils::paths::tmp_path;

/// The head read identifies a file without consuming it: the stream that follows starts at
/// byte 0, and a file shorter than the sniff window is read whole.
#[test]
fn read_head_rewinds_and_stops_at_the_sniff_window() {
    let dir = TempDir::new().unwrap();
    let long = dir.path().join("long.bin");
    let bytes: Vec<u8> = (0..200u8).collect();
    fs::write(&long, &bytes).unwrap();
    let mut file = fs::File::open(&long).unwrap();
    assert_eq!(read_head(&mut file).unwrap(), &bytes[..SNIFF_LEN as usize]);
    let mut rest = Vec::new();
    file.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, bytes, "the head read rewinds");

    let short = dir.path().join("short.bin");
    fs::write(&short, b"tiny").unwrap();
    assert_eq!(
        read_head(&mut fs::File::open(&short).unwrap()).unwrap(),
        b"tiny"
    );
}

/// The tee hands the encryptor every byte unchanged, hashes exactly those bytes, and copies
/// exactly those bytes.
#[test]
fn tee_hashes_and_copies_what_it_passes() {
    let dir = TempDir::new().unwrap();
    let copy_path = dir.path().join("copy");
    let bytes: Vec<u8> = (0..100_000u32).map(|i| (i % 253) as u8).collect();
    let mut tee = Tee {
        inner: bytes.as_slice(),
        hasher: Sha256Hasher::new(),
        copy: Some(fs::File::create(&copy_path).unwrap()),
    };
    let mut passed = Vec::new();
    tee.read_to_end(&mut passed).unwrap();
    let Tee { hasher, copy, .. } = tee;
    drop(copy);
    assert_eq!(passed, bytes);
    assert_eq!(hasher.finalize(), hash::hash_bytes(&bytes));
    assert_eq!(fs::read(&copy_path).unwrap(), bytes);
}

/// A staged original that is never committed — the import failed after the copy began —
/// takes its `.tmp` with it; a committed one lands at its media path.
#[test]
fn a_staged_original_is_removed_unless_committed() {
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("asset.mp4");
    let tmp = tmp_path(&target);

    fs::write(&tmp, b"plaintext").unwrap();
    drop(StagedOriginal(Some(Staged {
        tmp: tmp.clone(),
        target: target.clone(),
        over: Over::Nothing,
    })));
    assert!(
        !tmp.exists(),
        "an abandoned copy leaves no plaintext behind"
    );
    assert!(!target.exists());

    fs::write(&tmp, b"plaintext").unwrap();
    StagedOriginal(Some(Staged {
        tmp: tmp.clone(),
        target: target.clone(),
        over: Over::Nothing,
    }))
    .commit()
    .unwrap();
    assert!(!tmp.exists());
    assert_eq!(fs::read(&target).unwrap(), b"plaintext");
}

/// An original takes no name that another file has. One with the same bytes is what an earlier write
/// left there before it was cut.
#[test]
fn a_staged_original_replaces_no_other_file() {
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("asset.cbor");
    let tmp = tmp_path(&target);
    let staged = |over| {
        fs::write(&tmp, b"plaintext").unwrap();
        StagedOriginal(Some(Staged {
            tmp: tmp.clone(),
            target: target.clone(),
            over,
        }))
    };

    fs::write(&target, b"another file").unwrap();
    let refused = staged(Over::Nothing).commit().unwrap_err();
    assert!(refused.to_string().contains("not replaced"), "{refused}");
    assert_eq!(fs::read(&target).unwrap(), b"another file");
    assert!(!tmp.exists());

    // Unless the caller holds what is there.
    staged(Over::Nothing).replacing().commit().unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"plaintext");
    staged(Over::Nothing).commit().unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"plaintext");
    assert!(!tmp.exists());
}

/// A JPEG holding only an EXIF APP1 segment whose IFD0 carries `Make = "Cap"`, inline.
fn jpeg_with_make() -> Vec<u8> {
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"MM");
    tiff.extend_from_slice(&0x002Au16.to_be_bytes());
    tiff.extend_from_slice(&8u32.to_be_bytes()); // IFD0 right after the header
    tiff.extend_from_slice(&1u16.to_be_bytes()); // one entry
    tiff.extend_from_slice(&0x010Fu16.to_be_bytes()); // Make
    tiff.extend_from_slice(&2u16.to_be_bytes()); // ASCII
    tiff.extend_from_slice(&4u32.to_be_bytes()); // "Cap\0" fits inline
    tiff.extend_from_slice(b"Cap\0");
    tiff.extend_from_slice(&0u32.to_be_bytes()); // no next IFD

    let mut app1 = Vec::from(*b"Exif\0\0");
    app1.extend_from_slice(&tiff);
    let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
    let len = u16::try_from(app1.len() + 2).unwrap();
    jpeg.extend_from_slice(&len.to_be_bytes());
    jpeg.extend_from_slice(&app1);
    jpeg.extend_from_slice(&[0xFF, 0xD9]);
    jpeg
}

/// The EXIF scan is bounded by the file's size for every container the reader parses: a file
/// at the cap is scanned, and one a byte over it is not read at all, whatever its header
/// claims. The over-cap files are sparse and never read, so they cost no disk and no time.
#[test]
fn the_exif_scan_is_bounded_by_size_whatever_the_container() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("photo.jpg");
    fs::write(&path, jpeg_with_make()).unwrap();
    // `size` is the caller's stat of the file; the decision reads nothing else.
    assert_eq!(
        scan_exif(&path, MAX_HELD_STILL_BYTES)
            .unwrap()
            .capture_settings
            .and_then(|settings| settings.camera_make)
            .as_deref(),
        Some("Cap"),
        "a file at the cap is scanned"
    );

    let mut heif = vec![0, 0, 0, 0];
    heif.extend_from_slice(b"ftypheic");
    let heads: [(&str, Vec<u8>); 5] = [
        ("over.jpg", jpeg_with_make()),
        ("over.tif", b"MM\x00\x2A\x00\x00\x00\x08".to_vec()),
        ("over.heic", heif),
        ("over.png", b"\x89PNG\r\n\x1a\n".to_vec()),
        ("over.webp", b"RIFF\0\0\0\0WEBP".to_vec()),
    ];
    for (name, head) in heads {
        let path = dir.path().join(name);
        fs::write(&path, head).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_HELD_STILL_BYTES + 1)
            .unwrap();
        assert_eq!(
            scan_exif(&path, MAX_HELD_STILL_BYTES + 1).unwrap(),
            ExifExtract::default(),
            "{name}: a file over the cap is not scanned"
        );
    }
}

/// What the file says about its camera, and the name it had, reach the signed sidecar.
#[test]
fn an_import_records_the_camera_and_the_file_name() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("Beach day.JPG");
    fs::write(&path, jpeg_with_make()).unwrap();
    let mut ws = fast_workspace(&dir.path().join("library"));
    let album = ws.create_album("Trip").unwrap();
    let id = ws.import_asset(album, &path).unwrap();
    let sidecar = &ws.asset(&id).unwrap().sidecar;
    assert_eq!(sidecar.original_filename.as_deref(), Some("Beach day.JPG"));
    let settings = sidecar.capture_settings.as_ref().unwrap();
    assert_eq!(settings.camera_make.as_deref(), Some("Cap"));
    assert_eq!(sidecar.camera_id, None, "a maker alone names no body");
}

/// What the container of a video says reaches the signed sidecar. A video that does not read, and a
/// still under the name of a video, are imported with nothing said (metadata I1).
#[test]
fn an_import_records_the_facts_of_a_video_and_of_nothing_else() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(&dir.path().join("library"));
    let album = ws.create_album("Trip").unwrap();
    let mut import = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        let id = ws.import_asset(album, &path).unwrap();
        ws.asset(&id).unwrap().sidecar.clone()
    };

    let clip = import("clip.MOV", &mov(*b"hvc1", 30_000, 1001, 3_004));
    assert_eq!(clip.content_type, "video/quicktime");
    let video = clip.video.expect("the container is read");
    assert_eq!(video.codec.as_deref(), Some("hvc1"));
    assert_eq!(video.frame_rate, Some([30_000, 1001]));
    assert_eq!(video.duration_ms, Some(3_004));

    let screen = import("screen.mkv", &mkv("V_VP9", None, 1_500.0));
    assert_eq!(screen.video.unwrap().codec.as_deref(), Some("V_VP9"));

    let damaged = import("damaged.mp4", b"no container at all");
    assert_eq!(damaged.content_type, "video/mp4");
    assert_eq!(damaged.video, None);

    let still = import("still.mp4", &jpeg(64, 48, None));
    assert_eq!(still.content_type, "image/jpeg");
    assert_eq!(still.video, None);

    // The bytes are those of a video, and nothing says that Capsule takes it for one.
    let other = import("clip.bin", &mov(*b"avc1", 600, 20, 3_000));
    assert_eq!(other.content_type, "application/octet-stream");
    assert_eq!(other.video, None);
}

/// A photo read ahead takes memory for the file and for decoding it, each before it is used, keeps
/// that of the frame for its placeholder and thumbnail, and gives all of it back. Where it gets none
/// it stops.
#[test]
fn a_photo_read_ahead_takes_memory_for_all_it_holds() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("a.jpg");
    let photo = jpeg(640, 48, None);
    fs::write(&src, &photo).unwrap();
    let pixels = 640 * 48;
    let asked = [
        Asked::Take(photo.len() as u64),
        Asked::Take(pixels * 16),
        // The decoded frame, 4 bytes for each pixel, stays for what is made of it.
        Asked::GiveBack(photo.len() as u64 + pixels * 12),
        Asked::GiveBack(pixels * 4),
    ];
    let staging = Staging::of(dir.path());
    let read = |allowance: &Recorded| {
        let staged = staging.read(&src, true).unwrap();
        ReadSource::read_ahead(staged, &src, Previews::Later, None, allowance)
            .map(|read| read.unwrap())
    };

    let plenty = Recorded::default();
    let source = read(&plenty).expect("it is read");
    assert_eq!(fs::read(source.copy.path()).unwrap(), photo);
    assert_eq!(plenty.asked(), asked);
    for (granted, asked_until) in [(0, 1), (1, 2)] {
        let short = Recorded::granting(granted);
        assert!(read(&short).is_none(), "the run is over");
        assert_eq!(short.asked(), asked[..asked_until]);
    }
}

/// While the preview is made too, its share is kept beside the frame's, and the share is enough.
#[test]
fn a_preview_takes_memory_beside_the_frame() {
    use capsule_core::media::{DerivativeTier, encode_still_derivatives, still_variants};

    let (width, height) = (3200, 2200);
    let photo = jpeg(width, height, None);
    let frame = SystemDecoder.decode(&photo, "jpg").unwrap();
    let wanted = still_variants(DerivativeTier::GENERATED);
    let (made, peak) =
        crate::test_heap::peak_during(|| encode_still_derivatives(&frame, &wanted).unwrap());
    assert!(made.deferred().is_empty());
    let share = |previews| derive_bytes(width, height, previews);
    let frame_alone = u64::from(width) * u64::from(height) * FRAME_BYTES_PER_PIXEL;
    assert_eq!(share(Previews::Later), frame_alone);
    let beside = share(Previews::Now) - frame_alone;
    assert!(
        peak as u64 <= beside,
        "{peak} bytes, and {beside} were counted"
    );

    // What is read ahead keeps that share until the tiers are made.
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("a.jpg");
    fs::write(&src, &photo).unwrap();
    let staged = Staging::of(dir.path()).read(&src, true).unwrap();
    let allowance = Recorded::default();
    let read = ReadSource::read_ahead(staged, &src, Previews::Now, None, &allowance);
    assert!(read.unwrap().is_ok());
    assert_eq!(
        allowance.asked().last(),
        Some(&Asked::GiveBack(share(Previews::Now)))
    );
}

/// The video that a phone writes after a picture is not held with it, and what is made of the picture
/// is the same. Of a file whose picture has no end to find, all is held.
#[test]
fn of_a_jpeg_with_much_after_it_little_more_than_the_picture_is_held() {
    let dir = TempDir::new().unwrap();
    let staging = Staging::of(dir.path());
    let read = |name: &str, bytes: &[u8]| {
        let src = dir.path().join(name);
        fs::write(&src, bytes).unwrap();
        let staged = staging.read(&src, true).unwrap();
        let allowance = Recorded::default();
        let (source, peak) = crate::test_heap::peak_during(|| {
            let watched = Some(Duration::ZERO);
            ReadSource::read_ahead(staged, &src, Previews::Later, watched, &allowance)
        });
        let source = source.unwrap().unwrap();
        assert_eq!(fs::read(source.copy.path()).unwrap(), bytes);
        let picture = source.provisional.map(|made| made.unwrap());
        (source.exif, picture, allowance.asked(), peak)
    };
    let photo = jpeg(64, 48, Some(6));
    let with_video = |photo: &[u8]| [photo, &vec![7; 80 << 20]].concat();

    let (exif, picture, ..) = read("a.jpg", &photo);
    let (long_exif, long_picture, asked, peak) = read("b.jpg", &with_video(&photo));
    assert_eq!(long_exif, exif);
    assert!(picture.is_some());
    assert_eq!(long_picture, picture);
    let held = photo.len() as u64 + HELD_AFTER_PICTURE;
    assert_eq!(asked[0], Asked::Take(held));
    assert!(peak < 20 << 20, "{peak} bytes were held");

    let endless = with_video(&photo[..photo.len() - 2]);
    let (.., asked, _) = read("c.jpg", &endless);
    assert_eq!(asked[0], Asked::Take(endless.len() as u64));
}

/// The EXIF reader keeps all of a TIFF, and most RAW files are one. It has let go of it before the
/// file is held for the decoder.
#[test]
fn a_tiff_is_held_once() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("a.tiff");
    // One directory with `Model`, and no picture: what is measured is the file and not its pixels.
    let mut tiff = b"II\x2A\0\x08\0\0\0\x01\0\x10\x01\x02\0\x04\0\0\0Cap\0\0\0\0\0".to_vec();
    // Just below a power of two, up to which a buffer grows that does not know its size.
    tiff.resize((32 << 20) - 4096, 0);
    fs::write(&src, &tiff).unwrap();
    let staged = Staging::of(dir.path()).read(&src, true).unwrap();
    let allowance = Recorded::default();
    let (source, peak) = crate::test_heap::peak_during(|| {
        ReadSource::read_ahead(staged, &src, Previews::Later, None, &allowance)
    });
    let exif = source.unwrap().unwrap().exif;
    assert_eq!(exif.camera_id.unwrap().model, "Cap");
    assert_eq!(allowance.asked()[0], Asked::Take(tiff.len() as u64));
    assert!(peak < tiff.len() * 5 / 4, "{peak} bytes were held");
}

/// A video, and a still that this build does not decode, take memory for what is read of them before
/// it is read, and give all of it back. Where they get none they stop.
#[test]
fn a_file_that_is_not_decoded_takes_memory_while_its_facts_are_read() {
    let dir = TempDir::new().unwrap();
    let mut heic = vec![0, 0, 0, 24];
    heic.extend_from_slice(b"ftypheic\0\0\0\0mif1heic");
    let files = [
        ("a.mov", mov(*b"hvc1", 30_000, 1001, 3_004), Some("hvc1")),
        ("a.heic", heic, None),
    ];
    let staging = Staging::of(dir.path());
    for (name, bytes, codec) in files {
        let src = dir.path().join(name);
        fs::write(&src, &bytes).unwrap();
        let size = bytes.len() as u64;
        let read = |allowance: &Recorded| {
            let staged = staging.read(&src, true).unwrap();
            ReadSource::read_ahead(staged, &src, Previews::Later, None, allowance)
                .map(|read| read.unwrap())
        };

        let plenty = Recorded::default();
        let source = read(&plenty).expect("it is read");
        let read_codec = source.video.info.and_then(|video| video.codec);
        assert_eq!(read_codec.as_deref(), codec, "{name}");
        // The last is for the pixels, of which there are none.
        let asked = [Asked::Take(size), Asked::GiveBack(size), Asked::GiveBack(0)];
        assert_eq!(plenty.asked(), asked, "{name}");

        let none = Recorded::granting(0);
        assert!(read(&none).is_none(), "{name}: the run is over");
        assert_eq!(none.asked(), [Asked::Take(size)], "{name}");
    }
}

/// What an import can say of a file before it runs takes memory for what is read of the file, whether
/// that is held or not, and gives all of it back. Where there is none the file is given up.
#[test]
fn an_outlook_takes_memory_for_what_it_reads_and_gives_it_back() {
    let dir = TempDir::new().unwrap();
    let files = [
        ("held.jpg", jpeg(640, 480, None)),
        ("index.mov", mov(*b"hvc1", 30_000, 1001, 3_004)),
        ("start.bin", vec![7; 100_000]),
    ];
    for (name, bytes) in files {
        let src = dir.path().join(name);
        fs::write(&src, &bytes).unwrap();
        let size = bytes.len() as u64;

        let plenty = Recorded::default();
        let told = outlook(&src, &plenty).expect("it is read").unwrap();
        assert_eq!(told.bytes, size, "{name}");
        let asked = [Asked::Take(size), Asked::GiveBack(size)];
        assert_eq!(plenty.asked(), asked, "{name}");

        let none = Recorded::granting(0);
        assert!(outlook(&src, &none).is_none(), "{name}: the run is over");
        assert_eq!(none.asked(), [Asked::Take(size)], "{name}");
    }
}

/// No more is taken than is read: of a video its index up to the limit, and of a still over the bound
/// on the EXIF scan nothing.
#[test]
fn the_memory_for_facts_follows_the_limits_of_what_is_read() {
    assert_eq!(facts_bytes(video::READ_LIMIT, true), video::READ_LIMIT);
    assert_eq!(facts_bytes(u64::MAX, true), video::READ_LIMIT);
    assert_eq!(
        facts_bytes(MAX_HELD_STILL_BYTES, false),
        MAX_HELD_STILL_BYTES
    );
    assert_eq!(facts_bytes(MAX_HELD_STILL_BYTES + 1, false), 0);
}
