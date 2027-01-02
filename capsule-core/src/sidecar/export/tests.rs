use std::collections::BTreeMap;

use uuid::Uuid;

use super::*;
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{Author, DeviceDirectory, HybridSigningKey};
use crate::crypto::primitives::CRYPTO_SUITE_ID;
use crate::domain::GpsDatum;
use crate::metadata::crdt::{AddId, Lww, LwwLatest, OrSet, Stamp};
use crate::sidecar::region::{Region, RegionShape, Regions, write_region};
use crate::sidecar::{GpsSource, SIDECAR_SCHEMA_V1};

fn sidecar_with_a_named_face() -> SidecarV1 {
    let mut region = Region::new(RegionShape::Rect {
        x: 0.1,
        y: 0.1,
        w: 0.2,
        h: 0.3,
    });
    region.labels.add(
        "Alice".into(),
        AddId {
            device: Uuid::from_u128(0xD1),
            counter: 0,
        },
    );
    let mut register = Lww::new();
    write_region(
        &mut register,
        Some(region),
        Stamp::new(1, "2026-05-31T12:00:00Z", Uuid::from_u128(0xD1)),
    );
    let mut regions = Regions::new();
    regions.insert(Uuid::from_u128(0x7E61), register);
    let mut s = SidecarV1 {
        sidecar_schema: SIDECAR_SCHEMA_V1,
        crypto_suite_id: CRYPTO_SUITE_ID,
        uuid: Uuid::from_u128(0x7777),
        hash: Hash32([0xAB; 32]),
        capture_timestamp: "2026-05-31T10:00:00Z".into(),
        capture_tz: None,
        capture_source: None,
        capture_timestamp_user: Lww::new(),
        import_timestamp: "2026-05-31T11:00:00Z".into(),
        content_type: "image/jpeg".into(),
        dimensions: None,
        lqip: None,
        tags_user: OrSet::new(),
        tags_ai: OrSet::new(),
        caption: Lww::new(),
        rating: LwwLatest::new(),
        stack_membership: Lww::new(),
        attached_to: Lww::new(),
        regions,
        cull: Lww::new(),
        hidden: Lww::new(),
        copied_from: None,
        copied_files: Default::default(),
        camera_id: None,
        capture_settings: None,
        media_subtype: None,
        video: None,
        original_filename: None,
        source_times: None,
        device_id: Uuid::from_u128(0xD1),
        session_id: Uuid::from_u128(0x5E),
        gps: None,
        gps_capture: None,
        gps_user: Lww::new(),
        provenance_chain_hash: None,
        signed_by_user: None,
        signed_by_device: None,
        unknown: BTreeMap::new(),
        signature: None,
    };
    s.sign(
        Author::TEST,
        &HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]),
    )
    .unwrap();
    s
}

#[test]
fn regions_are_stripped_by_default() {
    let library = sidecar_with_a_named_face();
    let exported = sidecar_for_export(&library, ExportPrivacy::default());
    assert!(exported.regions.is_empty());
    let bytes = exported.to_canonical_vec();
    assert!(
        !bytes.windows(5).any(|w| w == b"Alice"),
        "no region label leaves"
    );
    assert!(
        exported.signature.is_none(),
        "a stripped copy is re-signed by the exporter"
    );
    // The library's own sidecar is untouched.
    assert_eq!(library.regions.len(), 1);
    assert!(library.signature.is_some());
}

#[test]
fn regions_are_kept_only_on_a_per_export_opt_in() {
    let library = sidecar_with_a_named_face();
    let kept = sidecar_for_export(
        &library,
        ExportPrivacy {
            retain_regions: true,
            ..ExportPrivacy::default()
        },
    );
    let labels: Vec<_> = kept
        .regions
        .values()
        .filter_map(|register| register.current.as_ref()?.value.as_ref())
        .flat_map(|region| region.labels.value())
        .collect();
    assert_eq!(labels, ["Alice"], "the opted-in region keeps its label");

    let stripped = sidecar_for_export(
        &library,
        ExportPrivacy {
            retain_regions: false,
            ..ExportPrivacy::RETAIN_ALL
        },
    );
    assert!(
        stripped.regions.is_empty(),
        "the region row alone is stripped"
    );
    assert_eq!(
        sidecar_for_export(&library, ExportPrivacy::RETAIN_ALL),
        library,
        "nothing stripped, signature kept"
    );
}

fn fix(lat: f64, lon: f64, source: GpsSource) -> Gps {
    Gps {
        lat,
        lon,
        source,
        datum: GpsDatum::Wgs84,
        unknown: Default::default(),
    }
}

/// A sidecar carrying an as-imported fix and a user location register whose current value
/// displaced an earlier edit — three full-precision coordinates in all.
fn sidecar_with_two_locations() -> SidecarV1 {
    let mut s = sidecar_with_a_named_face();
    s.regions.clear();
    s.gps = Some(fix(40.712_776, -74.005_974, GpsSource::Exif));
    s.gps_user.set(
        Some(fix(48.858_370, 2.294_481, GpsSource::Manual)),
        Stamp::new(1, "2026-06-01T10:00:00Z", Uuid::from_u128(0xD1)),
    );
    s.gps_user.set(
        Some(fix(51.500_729, -0.124_625, GpsSource::Manual)),
        Stamp::new(1, "2026-06-02T10:00:00Z", Uuid::from_u128(0xD2)),
    );
    s.sign(
        Author::TEST,
        &HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]),
    )
    .unwrap();
    s
}

/// Every coordinate the copy carries, as-imported and user, live and superseded.
fn every_fix(s: &SidecarV1) -> Vec<Gps> {
    let user = s.gps_user.current.iter().chain(&s.gps_user.superseded);
    s.gps
        .iter()
        .chain(user.filter_map(|stamped| stamped.value.as_ref()))
        .cloned()
        .collect()
}

#[test]
fn both_the_imported_and_the_user_location_are_snapped_by_default() {
    let library = sidecar_with_two_locations();
    // Keep the history, so the superseded user edit is there to be snapped too.
    let exported = sidecar_for_export(
        &library,
        ExportPrivacy {
            retain_superseded: true,
            ..ExportPrivacy::default()
        },
    );

    let fixes = every_fix(&exported);
    assert_eq!(fixes.len(), 3, "the as-imported fix and both user edits");
    let imported = grid::snap(40.712_776, -74.005_974);
    let chosen = grid::snap(51.500_729, -0.124_625);
    for at in [imported, chosen, grid::snap(48.858_370, 2.294_481)] {
        assert!(
            fixes.iter().any(|f| (f.lat, f.lon) == at),
            "{at:?} is the snapped form of one fix: {fixes:?}"
        );
    }
    assert_eq!(
        exported.gps,
        Some(fix(imported.0, imported.1, GpsSource::Exif))
    );
    assert_eq!(
        exported.effective_gps(),
        Some(&fix(chosen.0, chosen.1, GpsSource::Manual))
    );
    assert!(
        exported.signature.is_none(),
        "the exporter re-signs the copy"
    );

    // The library's own sidecar keeps full precision and its signature.
    assert_eq!(
        library.gps.as_ref().map(|g| (g.lat, g.lon)),
        Some((40.712_776, -74.005_974))
    );
    assert_eq!(
        library.effective_gps().map(|g| (g.lat, g.lon)),
        Some((51.500_729, -0.124_625))
    );
    assert!(library.signature.is_some());
}

#[test]
fn full_gps_precision_is_kept_only_on_a_per_export_opt_in() {
    let library = sidecar_with_two_locations();
    let exported = sidecar_for_export(
        &library,
        ExportPrivacy {
            retain_full_gps: true,
            retain_superseded: true,
            ..ExportPrivacy::default()
        },
    );
    assert_eq!(
        every_fix(&exported),
        every_fix(&library),
        "full precision kept"
    );
    assert_eq!(
        sidecar_for_export(&library, ExportPrivacy::RETAIN_ALL),
        library,
        "nothing stripped, signature kept"
    );
}

/// The capture metadata (altitude, accuracy, GPS time, direction) locates a photo more finely
/// than a snapped fix, so it leaves with full GPS only, and its strip alone unsigns the copy.
#[test]
fn gps_capture_metadata_leaves_only_with_full_gps() {
    use crate::sidecar::gps_capture::{Altitude, GpsCapture, HeightReference};
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut library = sidecar_with_a_named_face();
    library.regions.clear();
    let (lat, lon) = grid::snap(40.71, -74.01);
    library.gps = Some(fix(lat, lon, GpsSource::Exif)); // on the grid: nothing to snap
    library.gps_capture = Some(GpsCapture {
        alt: Some(Altitude {
            m: 12.0,
            reference: HeightReference::Msl,
            unknown: Default::default(),
        }),
        gps_time: Some("2024-05-01T03:04:05Z".into()),
        ..GpsCapture::default()
    });
    library.sign(Author::TEST, &ik).unwrap();
    let everything_but_gps = ExportPrivacy {
        retain_full_gps: false,
        ..ExportPrivacy::RETAIN_ALL
    };

    let stripped = sidecar_for_export(&library, everything_but_gps);
    assert_eq!(stripped.gps_capture, None);
    assert_eq!(
        stripped.gps, library.gps,
        "the coarse fix itself leaves as is"
    );
    assert_eq!(stripped.signature, None, "the strip unsigns the copy");
    assert!(!contains(&stripped.to_canonical_vec(), "gps_capture"));

    assert_eq!(
        sidecar_for_export(&library, ExportPrivacy::RETAIN_ALL),
        library,
        "kept, signature kept"
    );
}

#[test]
fn an_already_coarse_location_leaves_the_signature_in_place() {
    let mut library = sidecar_with_a_named_face();
    library.regions.clear();
    let (lat, lon) = grid::snap(40.5, -74.25);
    library.gps = Some(fix(lat, lon, GpsSource::Exif));
    library.gps_user.set(
        None,
        Stamp::new(1, "2026-06-01T10:00:00Z", Uuid::from_u128(0xD1)),
    );
    library
        .sign(
            Author::TEST,
            &HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]),
        )
        .unwrap();
    let only_gps = ExportPrivacy {
        retain_full_gps: false,
        ..ExportPrivacy::RETAIN_ALL
    };
    assert_eq!(
        sidecar_for_export(&library, only_gps),
        library,
        "nothing to snap, so nothing was stripped"
    );
}

const DEVICE: Uuid = Uuid::from_u128(0xD1);
const OTHER_DEVICE: Uuid = Uuid::from_u128(0xD2);
const SESSION: Uuid = Uuid::from_u128(0x5E);
const SERIAL: &str = "SN-0042-SECRET";
/// A name a person gave the file.
const FILE_NAME: &str = "Bobs passport.jpg";
/// When the file was last edited.
const MODIFIED: &str = "2026-05-31T23:41:07.25Z";
/// A caption the user later rewrote, so it survives only in the superseded log.
const REWRITTEN_CAPTION: &str = "Bob at the beach";

/// A sidecar carrying a value for every row of the privacy table, written from two devices: a
/// camera serial, the file's name and dates, the device and session ids, a full-precision location, a named face, user and
/// AI tags (one removed), stamped caption and rating edits, and a key this reader does not know.
fn sidecar_with_every_stripped_field() -> SidecarV1 {
    let mut s = sidecar_with_two_locations();
    let face = sidecar_with_a_named_face();
    s.regions = face.regions;
    s.camera_id = Some(crate::sidecar::CameraId {
        model: "Example X100".into(),
        serial: SERIAL.into(),
        unknown: Default::default(),
    });
    s.original_filename = Some(FILE_NAME.into());
    s.source_times = Some(crate::sidecar::SourceTimes {
        modified: Some(MODIFIED.into()),
        ..Default::default()
    });
    let first = AddId {
        device: DEVICE,
        counter: 0,
    };
    s.tags_user.add("beach".into(), first);
    s.tags_user.add(
        "holiday".into(),
        AddId {
            device: OTHER_DEVICE,
            counter: 0,
        },
    );
    s.tags_user.remove(first).expect("the add was observed");
    s.tags_ai.add(
        crate::sidecar::AiTag {
            tag: "sea".into(),
            model_id: "tagger".into(),
            model_version: "1".into(),
            unknown: Default::default(),
        },
        AddId {
            device: DEVICE,
            counter: 1,
        },
    );
    s.caption.set(
        REWRITTEN_CAPTION.into(),
        Stamp::new(1, "2026-06-01T10:00:00Z", DEVICE),
    );
    s.caption.set(
        "second".into(),
        Stamp::new(1, "2026-06-02T10:00:00Z", OTHER_DEVICE),
    );
    s.rating
        .set(4, Stamp::new(1, "2026-06-01T10:00:00Z", DEVICE));
    s.unknown.insert(
        "future_field".into(),
        ciborium::value::Value::Text("unknown-to-this-reader".into()),
    );
    s.sign(
        Author::TEST,
        &HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]),
    )
    .unwrap();
    s
}

/// Whether `bytes` carries `id` in either of the forms a UUID serializes to.
fn carries(bytes: &[u8], id: Uuid) -> bool {
    let text = id.hyphenated().to_string();
    let forms: [&[u8]; 2] = [id.as_bytes(), text.as_bytes()];
    forms
        .iter()
        .any(|form| bytes.windows(form.len()).any(|w| w == *form))
}

/// Whether `bytes` contains `needle`.
fn contains(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
}

#[test]
fn the_strict_copy_carries_no_row_of_the_privacy_table() {
    let library = sidecar_with_every_stripped_field();
    let exported = sidecar_for_export(&library, ExportPrivacy::default());
    let bytes = exported.to_canonical_vec();

    for id in [DEVICE, OTHER_DEVICE, SESSION] {
        assert!(!carries(&bytes, id), "{id} does not leave");
    }
    assert!(
        !contains(&bytes, SERIAL),
        "the camera serial does not leave"
    );
    assert!(!contains(&bytes, FILE_NAME), "the file name does not leave");
    assert!(
        !contains(&bytes, MODIFIED) && !contains(&bytes, "source_times"),
        "the file's dates do not leave"
    );
    assert!(!contains(&bytes, "Alice"), "no personal contact tag leaves");
    assert!(
        !contains(&bytes, "unknown-to-this-reader"),
        "a key this reader cannot judge does not leave"
    );
    assert!(exported.unknown.is_empty());
    assert_eq!(exported.device_id, Uuid::nil());
    assert_eq!(exported.session_id, Uuid::nil());
    assert!(exported.regions.is_empty());
    assert!(
        !contains(&bytes, REWRITTEN_CAPTION),
        "a caption the user rewrote does not leave"
    );
    assert!(exported.caption.superseded.is_empty());
    assert!(exported.gps_user.superseded.is_empty());
    let fixes = every_fix(&exported);
    assert_eq!(fixes.len(), 2, "the as-imported fix and the live user edit");
    assert!(
        fixes
            .iter()
            .all(|f| grid::snap(f.lat, f.lon) == (f.lat, f.lon)),
        "every coordinate is on the grid: {fixes:?}"
    );
    assert!(
        exported.signature.is_none(),
        "the stripped copy is unsigned"
    );

    // What the recipient may see survives the strip.
    let camera = exported.camera_id.as_ref().expect("the camera model stays");
    assert_eq!(camera.model, "Example X100");
    assert!(camera.serial.is_empty());
    assert_eq!(
        exported.tags_user.value(),
        ["holiday".to_owned()].into(),
        "the live tag stays, the removed one leaves with its tombstone"
    );
    assert_eq!(exported.tags_ai.value().len(), 1);
    assert_eq!(
        exported.caption.current.as_ref().map(|c| c.value.as_str()),
        Some("second")
    );
    assert_eq!(exported.rating.current.as_ref().map(|r| r.value), Some(4));

    // The re-encoded copy reads back as a sidecar.
    assert_eq!(
        SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).as_ref(),
        Ok(&exported)
    );
}

#[test]
fn the_library_sidecar_is_untouched_by_the_strip() {
    let library = sidecar_with_every_stripped_field();
    let before = library.to_canonical_vec();
    let _ = sidecar_for_export(&library, ExportPrivacy::default());
    assert_eq!(library.to_canonical_vec(), before);
    assert!(
        library.verify(&DeviceDirectory::listing(
            Author::TEST,
            &HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32])
        )),
        "the library copy keeps a signature that verifies"
    );
}

#[test]
fn each_identifier_is_kept_only_on_its_own_opt_in() {
    let library = sidecar_with_every_stripped_field();

    let serial = sidecar_for_export(
        &library,
        ExportPrivacy {
            retain_camera_serial: true,
            ..ExportPrivacy::default()
        },
    );
    assert_eq!(serial.camera_id, library.camera_id);
    assert_eq!(serial.device_id, Uuid::nil());
    assert_eq!(serial.session_id, Uuid::nil());

    let named = sidecar_for_export(
        &library,
        ExportPrivacy {
            retain_original_filename: true,
            ..ExportPrivacy::default()
        },
    );
    assert_eq!(named.original_filename.as_deref(), Some(FILE_NAME));
    assert_eq!(named.source_times, None);
    assert_eq!(named.device_id, Uuid::nil());

    let dated = sidecar_for_export(
        &library,
        ExportPrivacy {
            retain_source_times: true,
            ..ExportPrivacy::default()
        },
    );
    assert_eq!(dated.source_times, library.source_times);
    assert_eq!(dated.original_filename, None);

    let device = sidecar_for_export(
        &library,
        ExportPrivacy {
            retain_device_ids: true,
            ..ExportPrivacy::default()
        },
    );
    assert_eq!(device.device_id, DEVICE);
    assert_eq!(
        device.caption.current, library.caption.current,
        "register stamps are kept"
    );
    assert!(
        device.caption.superseded.is_empty(),
        "the history still leaves"
    );
    assert_eq!(device.tags_user, library.tags_user, "add-ids are kept");
    assert_eq!(device.session_id, Uuid::nil());
    assert!(
        device
            .camera_id
            .as_ref()
            .is_some_and(|c| c.serial.is_empty())
    );

    let history = sidecar_for_export(
        &library,
        ExportPrivacy {
            retain_superseded: true,
            ..ExportPrivacy::default()
        },
    );
    let kept: Vec<_> = history
        .caption
        .superseded
        .iter()
        .map(|stamped| stamped.value.as_str())
        .collect();
    assert_eq!(kept, [REWRITTEN_CAPTION], "the opted-in history is kept");
    assert!(
        history.caption.superseded.iter().all(|s| s.by.is_nil()),
        "its stamps still lose their device"
    );
    assert_eq!(history.device_id, Uuid::nil());
    assert_eq!(history.session_id, Uuid::nil());

    let session = sidecar_for_export(
        &library,
        ExportPrivacy {
            retain_session_id: true,
            ..ExportPrivacy::default()
        },
    );
    assert_eq!(session.session_id, SESSION);
    assert_eq!(session.device_id, Uuid::nil());
}

#[test]
fn unknown_keys_leave_under_no_opt_in() {
    let library = sidecar_with_every_stripped_field();
    let exported = sidecar_for_export(&library, ExportPrivacy::RETAIN_ALL);
    assert!(exported.unknown.is_empty());
    assert!(
        exported.signature.is_none(),
        "dropping a key voids the signature"
    );
    let mut expected = library.clone();
    expected.unknown.clear();
    expected.unsign();
    assert_eq!(exported, expected, "every opted-in row is kept as it was");
}

/// Whatever a newer writer added may be the very thing the sender would strip, wherever it is.
#[test]
fn unknown_keys_inside_known_values_leave_under_no_opt_in() {
    use crate::sidecar::sidecar_v1::tests::{from_a_newer_writer, populated};
    let (bytes, taken) = from_a_newer_writer(&populated().to_canonical_vec());
    let mut library = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert!(contains(&library.to_canonical_vec(), "zz_newer") && taken > 1);
    let exported = sidecar_for_export(&library, ExportPrivacy::RETAIN_ALL);
    assert!(!contains(&exported.to_canonical_vec(), "zz_newer"));
    assert!(exported.signature.is_none());
    library.unsign();
    library.forget_unknown();
    assert_eq!(exported, library, "and nothing else was stripped");
}
