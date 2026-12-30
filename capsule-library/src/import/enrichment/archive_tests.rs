use std::fs;

use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::domain::{CaptureTime, CaptureTzSource};
use capsule_core::metadata::crdt::Lww;
use capsule_core::sidecar::SidecarV1;
use jiff::Timestamp;
use tempfile::TempDir;
use uuid::Uuid;

use super::*;
use crate::import::exclude::Exclusions;
use crate::import::execute_with_source_metadata;
use crate::import::executor_cancellation::CancellationToken;
use crate::import::importers::SourceAdapter;
use crate::import::importers::signs::ForeignExports;
use crate::import::importers::takeout::TakeoutAdapter;
use crate::import::planner::{ImportConfig, plan};
use crate::import::scanner::scan_with_records;
use crate::lifecycle::{SidecarEnrichment, SignedImportOptions, Workspace};
use crate::test_warnings::warnings_of;

// ── Fixtures ────────────────────────────────────────────────────────────

/// One 12-byte IFD entry.
fn entry(out: &mut Vec<u8>, tag: u16, kind: u16, count: u32, value: [u8; 4]) {
    out.extend_from_slice(&tag.to_be_bytes());
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&count.to_be_bytes());
    out.extend_from_slice(&value);
}

/// A JPEG carrying nothing but a valid EXIF APP1 segment: `DateTimeOriginal` and, when
/// `gps` is given, a fix at whole degrees north/east. Synthesized rather than committed —
/// the archive under test is built by the test, so there is no binary fixture to keep in
/// step with it.
fn jpeg_with_exif(date: &[u8; 20], gps: Option<(u32, u32)>) -> Vec<u8> {
    // Every offset below is relative to the start of the TIFF header.
    let ifd0_entries: u32 = if gps.is_some() { 2 } else { 1 };
    let ifd0 = 8u32;
    let sub_ifd = ifd0 + 2 + 12 * ifd0_entries + 4;
    let gps_ifd = sub_ifd + 2 + 12 + 4; // the SubIFD holds one entry
    let values = if gps.is_some() {
        gps_ifd + 2 + 12 * 4 + 4
    } else {
        gps_ifd
    };
    let (ascii, lat_at, lon_at) = (values, values + 20, values + 44);

    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"MM"); // big-endian
    tiff.extend_from_slice(&0x002Au16.to_be_bytes());
    tiff.extend_from_slice(&ifd0.to_be_bytes());

    // IFD0: the Exif-SubIFD pointer, plus the GPS-IFD pointer when there is a fix.
    tiff.extend_from_slice(
        &u16::try_from(ifd0_entries)
            .expect("two entries")
            .to_be_bytes(),
    );
    entry(&mut tiff, 0x8769, 4, 1, sub_ifd.to_be_bytes()); // ExifIFDPointer (LONG)
    if gps.is_some() {
        entry(&mut tiff, 0x8825, 4, 1, gps_ifd.to_be_bytes()); // GPSInfoIFDPointer
    }
    tiff.extend_from_slice(&0u32.to_be_bytes()); // no next IFD

    // Exif SubIFD: DateTimeOriginal only.
    tiff.extend_from_slice(&1u16.to_be_bytes());
    entry(&mut tiff, 0x9003, 2, 20, ascii.to_be_bytes()); // ASCII, out of line
    tiff.extend_from_slice(&0u32.to_be_bytes());

    // GPS IFD: refs inline (they fit in the 4-byte value field), coordinates out of line.
    if gps.is_some() {
        tiff.extend_from_slice(&4u16.to_be_bytes());
        entry(&mut tiff, 0x0001, 2, 2, *b"N\0\0\0"); // GPSLatitudeRef
        entry(&mut tiff, 0x0002, 5, 3, lat_at.to_be_bytes()); // GPSLatitude (RATIONAL×3)
        entry(&mut tiff, 0x0003, 2, 2, *b"E\0\0\0"); // GPSLongitudeRef
        entry(&mut tiff, 0x0004, 5, 3, lon_at.to_be_bytes()); // GPSLongitude
        tiff.extend_from_slice(&0u32.to_be_bytes());
    }

    // Value area, in the order the offsets above name.
    tiff.extend_from_slice(date);
    if let Some((lat_deg, lon_deg)) = gps {
        for deg in [lat_deg, lon_deg] {
            for numerator in [deg, 0, 0] {
                tiff.extend_from_slice(&numerator.to_be_bytes());
                tiff.extend_from_slice(&1u32.to_be_bytes());
            }
        }
    }

    let mut app1 = Vec::from(*b"Exif\0\0");
    app1.extend_from_slice(&tiff);
    let mut jpeg = vec![0xFF, 0xD8]; // SOI
    jpeg.extend_from_slice(&[0xFF, 0xE1]);
    let len = u16::try_from(app1.len() + 2).expect("fixture segment fits in a u16");
    jpeg.extend_from_slice(&len.to_be_bytes());
    jpeg.extend_from_slice(&app1);
    jpeg.extend_from_slice(&[0xFF, 0xD9]); // EOI
    jpeg
}

fn write(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("fixture directory");
    }
    fs::write(path, bytes).expect("fixture file");
}

/// A workspace with fast Argon2 params and its default album created.
fn signed_workspace(dir: &Path) -> Workspace {
    let mut ws = Workspace::create_with_params(
        dir,
        b"passphrase",
        Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .expect("workspace");
    let default = ws.default_album_id();
    ws.create_album_with_id(default, "Imports").expect("album");
    ws
}

/// The EXIF-bearing member: EXIF says 2021-06-01T12:00:00Z at 10°N 20°E, its JSON sidecar
/// says 2001-09-09 at 40°N 70°W — and carries the three exporter-authoritative constructs.
pub(crate) fn contested_jpeg() -> Vec<u8> {
    jpeg_with_exif(b"2021:06:01 12:00:00\0", Some((10, 20)))
}

const CONTESTED_JSON: &[u8] = br#"{"title":"beach.jpg","description":"On the beach","photoTakenTime":{"timestamp":"1000000000"},"geoData":{"latitude":40.0,"longitude":-70.0},"favorited":true}"#;
const PLAIN_JSON: &[u8] = br#"{"title":"plain.jpg","description":"Snowy morning","photoTakenTime":{"timestamp":"1609502400"},"geoData":{"latitude":21.3,"longitude":-157.8},"favorited":false}"#;

fn build_archive(root: &Path) -> (Vec<u8>, Vec<u8>) {
    let gp = root.join("Takeout/Google Photos");
    let album = gp.join("Vacation");
    let contested = contested_jpeg();
    write(
        &album.join("metadata.json"),
        br#"{"title":"Vacation 2021"}"#,
    );
    write(&album.join("beach.jpg"), &contested);
    write(&album.join("beach.jpg.json"), CONTESTED_JSON);

    // A year bucket (never an album) holding bytes with no EXIF at all.
    let plain = b"plain-bytes-with-no-exif".to_vec();
    let year = gp.join("Photos from 2021");
    write(&year.join("plain.jpg"), &plain);
    write(
        &year.join("plain.jpg.supplemental-metadata.json"),
        PLAIN_JSON,
    );
    (contested, plain)
}

/// Run adapter → index → plan → enriched executor over an archive.
fn import_archive(src: &Path, ws: &mut Workspace) -> usize {
    let extracted = TakeoutAdapter::new()
        .extract(&[src.to_path_buf()])
        .expect("extraction");
    let index = SourceMetadataIndex::from_extracted(&extracted);
    let config = ImportConfig::default();
    let action_plan = plan(&extracted.to_scan_result(), ws.db(), &config).expect("plan");
    let summary = execute_with_source_metadata(
        &action_plan,
        ws,
        &config,
        &index,
        |_| {},
        &CancellationToken::new(),
    )
    .expect("execution");
    summary.decided.to_import
}

fn asset_for(ws: &Workspace, bytes: &[u8]) -> Uuid {
    ws.asset_ids()
        .into_iter()
        .find(|id| ws.read_plaintext(id).is_ok_and(|p| p == bytes))
        .expect("an imported asset holding these bytes")
}

fn capture_secs(ws: &Workspace, id: &Uuid) -> i64 {
    ws.asset(id)
        .expect("asset")
        .sidecar
        .capture_timestamp
        .parse::<CaptureTime>()
        .expect("capture time")
        .order()
        .as_second()
}

// ── The mapping table, at the sidecar ───────────────────────────────────

#[test]
fn embedded_exif_beats_the_exporter_and_the_exporter_authoritative_fields_land() {
    let src = TempDir::new().expect("src");
    let lib = TempDir::new().expect("lib");
    let (contested, _) = build_archive(src.path());
    let mut ws = signed_workspace(lib.path());
    import_archive(src.path(), &mut ws);

    let id = asset_for(&ws, &contested);
    let sidecar = &ws.asset(&id).expect("asset").sidecar;

    // Row: taken-time vs EXIF precedence — both sides present and disagreeing. This
    // case only arises because `extract_exif` reads real EXIF; were the EXIF side always
    // absent, the exporter would win by default.
    assert_eq!(
        capture_secs(&ws, &id),
        1_622_505_600 + 11 * 3600,
        "the file's own EXIF capture time must win over the exporter's"
    );
    // Its offset is the one the zone at its fix has: an hour ahead of UTC, at 10°N 20°E.
    let tz = sidecar.capture_tz.as_ref().expect("an EXIF time");
    assert_eq!(tz.source, CaptureTzSource::GpsLookup);

    // Row: GPS fold — the embedded fix wins, and is recorded as EXIF-sourced.
    let gps = sidecar.gps.as_ref().expect("a fix reached the sidecar");
    assert_eq!((gps.lat, gps.lon), (10.0, 20.0));
    assert_eq!(gps.source, GpsSource::Exif);

    // Row: description — exporter-authoritative, so it lands despite EXIF winning above.
    assert_eq!(
        sidecar.caption.get().map(String::as_str),
        Some("On the beach")
    );
    // Row: favorites.
    assert_eq!(sidecar.rating.get(), Some(&FAVORITE_RATING));
    // Row: album membership.
    assert!(
        sidecar.tags_user.value().contains("Vacation 2021"),
        "the exporter's album title is preserved as a user tag"
    );

    // The enriched asset is still a signed asset that verifies through the chokepoint.
    assert_eq!(
        ws.verify(&id).expect("verify"),
        capsule_core::crypto::verify_asset::VerifyOutcome::Accept
    );

    // The signed registers are the source of truth, and the queryable index projects them
    // with no extra write: the album title is searchable and the star rating filterable, so
    // the migrated album can be reconstructed as a view over what the sidecar already says.
    assert_eq!(
        ws.db().tags_for(&id.to_string()).expect("indexed tags"),
        vec!["Vacation 2021".to_string()]
    );
    let row = ws
        .db()
        .query_timeline(0, 100)
        .expect("timeline")
        .into_iter()
        .find(|r| r.uuid == id.to_string())
        .expect("the enriched asset is in the timeline");
    assert_eq!(row.rating, i64::from(FAVORITE_RATING));
    assert_eq!(row.capture_timestamp, 1_622_505_600 + 12 * 3600);
    assert_eq!(row.capture_utc, Some(1_622_505_600 + 11 * 3600));
}

#[test]
fn the_exporter_fills_capture_and_gps_when_the_bytes_carry_none() {
    let src = TempDir::new().expect("src");
    let lib = TempDir::new().expect("lib");
    let (_, plain) = build_archive(src.path());
    let mut ws = signed_workspace(lib.path());
    import_archive(src.path(), &mut ws);

    let id = asset_for(&ws, &plain);
    let sidecar = &ws.asset(&id).expect("asset").sidecar;

    // Before this change these bytes were stamped with the import clock and had no location.
    assert_eq!(capture_secs(&ws, &id), 1_609_502_400);
    let gps = sidecar
        .gps
        .as_ref()
        .expect("the exporter's fix reached the sidecar");
    assert_eq!((gps.lat, gps.lon), (21.3, -157.8));
    assert_eq!(
        gps.source,
        GpsSource::Manual,
        "a fix read from the exporter's record must not claim to be this file's EXIF"
    );
    assert_eq!(gps.datum, GpsDatum::Wgs84);

    assert_eq!(
        sidecar.caption.get().map(String::as_str),
        Some("Snowy morning")
    );
    assert_eq!(
        sidecar.rating.get(),
        None,
        "an unstarred photo leaves the rating register unwritten"
    );
    assert!(
        sidecar.tags_user.value().is_empty(),
        "a year bucket is not an album"
    );
}

#[test]
fn re_running_the_enriched_import_skips_completed_work() {
    let src = TempDir::new().expect("src");
    let lib = TempDir::new().expect("lib");
    build_archive(src.path());
    let mut ws = signed_workspace(lib.path());

    let first = import_archive(src.path(), &mut ws);
    assert!(first > 0, "the first run imports the archive");
    let second = import_archive(src.path(), &mut ws);
    assert_eq!(second, 0, "the re-run imports nothing new");
    assert_eq!(ws.asset_ids().len(), first, "and adds no assets");
}

/// A user's capture-time and location corrections sit beside the values the import read
/// from the file: re-importing the same archive neither re-records nor discards either
/// side, and both survive a reopen from disk and an index rebuild.
#[test]
fn an_edit_then_a_re_import_keeps_both_the_imported_and_the_user_values() {
    let src = TempDir::new().expect("src");
    let lib = TempDir::new().expect("lib");
    let (contested, _) = build_archive(src.path());
    let mut ws = signed_workspace(lib.path());
    import_archive(src.path(), &mut ws);
    let id = asset_for(&ws, &contested);

    let corrected = Timestamp::from_second(1_000_000_000).expect("in range");
    ws.set_capture_timestamp(&id, corrected).expect("correct");
    ws.set_location(&id, 48.85837, 2.294_481, GpsDatum::Wgs84)
        .expect("locate");

    let check = |ws: &Workspace| {
        let sidecar = &ws.asset(&id).expect("asset").sidecar;
        // As imported: the file's own EXIF, exactly as the first import recorded it.
        assert_eq!(capture_secs(ws, &id), 1_622_505_600 + 11 * 3600);
        let imported = sidecar.gps.as_ref().expect("the EXIF fix is kept");
        assert_eq!((imported.lat, imported.lon), (10.0, 20.0));
        assert_eq!(imported.source, GpsSource::Exif);
        // The user's values are the effective ones.
        assert_eq!(sidecar.effective_capture_timestamp(), corrected.to_string());
        let manual = sidecar.effective_gps().expect("the user's fix");
        assert_eq!((manual.lat, manual.lon), (48.85837, 2.294_481));
        assert_eq!(manual.source, GpsSource::Manual);
        let row = ws
            .db()
            .find_by_uuid(&id.to_string())
            .expect("index")
            .expect("indexed");
        assert_eq!(
            row.capture_timestamp, 1_000_000_000,
            "dated by the correction"
        );
    };
    check(&ws);
    let records = ws.asset(&id).expect("asset").chain.records().len();

    assert_eq!(
        import_archive(src.path(), &mut ws),
        0,
        "a duplicate is skipped"
    );
    check(&ws);
    assert_eq!(
        ws.asset(&id).expect("asset").chain.records().len(),
        records,
        "the re-import wrote nothing to the edited asset"
    );

    drop(ws);
    let reopened = Workspace::open(
        lib.path(),
        b"passphrase",
        Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .expect("reopen");
    check(&reopened);
    drop(reopened);

    std::fs::remove_file(lib.path().join("index/library.sqlite")).expect("drop index");
    let library = crate::library::open_library(lib.path()).expect("library");
    crate::library::rebuild_index(&library).expect("rebuild");
    let rebuilt = library
        .db
        .find_by_uuid(&id.to_string())
        .expect("index")
        .expect("back in the rebuilt index");
    assert_eq!(rebuilt.capture_timestamp, 1_000_000_000);
}

/// Pipeline A1: the edited file of a stack has no EXIF, and is signed with the time and place in the
/// original, not with those of the record. Both executors do so.
#[test]
fn an_edited_file_takes_the_time_and_place_in_its_original() {
    use crate::import::streaming::tests::stream_plan;

    let src = TempDir::new().expect("src");
    let album = src.path().join("Takeout/Google Photos/Vacation");
    let (original, edited) = (contested_jpeg(), b"edited, with no exif".to_vec());
    write(&album.join("beach.jpg"), &original);
    write(&album.join("beach.jpg.json"), CONTESTED_JSON);
    write(&album.join("beach-edited.jpg"), &edited);
    let extracted = TakeoutAdapter::new()
        .extract(&[src.path().to_path_buf()])
        .expect("extraction");
    let index = SourceMetadataIndex::from_extracted(&extracted);

    for streamed in [false, true] {
        let lib = TempDir::new().expect("lib");
        let mut ws = signed_workspace(lib.path());
        if streamed {
            let config = ImportConfig::default();
            let planned = plan(&extracted.to_scan_result(), ws.db(), &config).expect("plan");
            assert_eq!(planned.actions.len(), 1, "one stack");
            stream_plan(&planned, &index, &mut ws, |_| {});
        } else {
            import_archive(src.path(), &mut ws);
        }
        assert_eq!(ws.asset_ids().len(), 2);
        let sidecar = |bytes: &[u8]| {
            ws.asset(&asset_for(&ws, bytes))
                .expect("asset")
                .sidecar
                .clone()
        };
        let (original, edited) = (sidecar(&original), sidecar(&edited));
        assert!(
            original
                .capture_timestamp
                .starts_with("2021-06-01T12:00:00")
        );
        assert_eq!(edited.capture_timestamp, original.capture_timestamp);
        let place = edited.gps.expect("a place");
        assert_eq!((place.lat, place.lon), (10.0, 20.0));
    }
}

/// Import `files` as a plain folder, and return the sidecar of the one photo it makes.
fn sidecar_of_the_one_photo(files: &[(&str, &[u8])]) -> SidecarV1 {
    let src = TempDir::new().expect("src");
    let lib = TempDir::new().expect("lib");
    for (name, bytes) in files {
        let path = src.path().join(name);
        write(&path, bytes);
        // Of files of one time, the first in the order of their paths is imported.
        let file = fs::File::options().append(true).open(path).expect("open");
        file.set_modified(std::time::UNIX_EPOCH).expect("a time");
    }
    let sources = [src.path().to_path_buf()];
    let (scan, index) =
        scan_with_records(&sources, &Exclusions::default(), ForeignExports::Refuse).expect("scan");
    let mut ws = signed_workspace(lib.path());
    let config = ImportConfig::default();
    let planned = plan(&scan, ws.db(), &config).expect("plan");
    let token = CancellationToken::new();
    execute_with_source_metadata(&planned, &mut ws, &config, &index, |_| {}, &token)
        .expect("execution");
    let ids = ws.asset_ids();
    assert_eq!(ids.len(), 1, "one photo, and no file of the export");
    ws.asset(&ids[0]).expect("asset").sidecar.clone()
}

/// The sidecar of an export of [`contested_jpeg`], at `time` and `place`.
fn exported(time: &str, place: (f64, f64)) -> Vec<u8> {
    format!(
        r#"{{"format":"capsule-export-sidecar/v1","asset_id":"{}","capture_time_imported":"2021-06-01T12:00:00+01:00","capture_time":"{time}","caption":null,"labels":[],"rating":null,"location":{{"latitude":{},"longitude":{},"precision_metres":null}},"albums":[],"stack":null,"regions":[],"original_sha256":"00"}}"#,
        Uuid::now_v7(),
        place.0,
        place.1
    )
    .into_bytes()
}

/// An exported time and place that are the file's own are no correction, and are not signed as one.
#[test]
fn an_exported_value_that_is_the_files_own_corrects_nothing() {
    let photo = contested_jpeg();
    let same = exported("2021-06-01T12:00:00+01:00", (10.0, 20.0));

    let sidecar = sidecar_of_the_one_photo(&[("a.jpg", &photo), ("a.jpg.json", &same)]);

    assert_eq!(sidecar.capture_timestamp, "2021-06-01T12:00:00+01:00");
    assert_eq!(sidecar.gps.expect("a fix").source, GpsSource::Exif);
    assert_eq!(sidecar.capture_timestamp_user, Lww::new());
    assert_eq!(sidecar.gps_user, Lww::new());
}

/// A photo in two exported folders is imported once, with the correction that only the other entry
/// has, and the file's own values stay the imported ones. Of two corrections its own stands.
#[test]
fn a_correction_on_the_copy_that_is_not_imported_is_kept() {
    let photo = contested_jpeg();
    let own = exported("2021-06-01T12:00:00+01:00", (10.0, 20.0));
    let corrected = exported("2019-03-02T01:00:00Z", (-33.5, 151.25));
    let other = exported("2018-01-01T00:00:00Z", (1.0, 2.0));
    let import = |first: &[u8], second: &[u8]| {
        let sidecar = sidecar_of_the_one_photo(&[
            ("A/a.jpg", &photo),
            ("A/a.jpg.json", first),
            ("B/a.jpg", &photo),
            ("B/a.jpg.json", second),
        ]);
        assert_eq!(sidecar.capture_timestamp, "2021-06-01T12:00:00+01:00");
        let place = sidecar.effective_gps().expect("a place");
        let at = (place.lat, place.lon);
        (sidecar.effective_capture_timestamp().to_owned(), at)
    };

    let kept = ("2019-03-02T01:00:00Z".to_owned(), (-33.5, 151.25));
    assert_eq!(import(&own, &corrected), kept);
    assert_eq!(import(&corrected, &own), kept);
    assert_eq!(import(&corrected, &other), kept);
}

/// Of a photo whose file has no fix, a sidecar cannot say whether its place is the imported one or a
/// correction. So the place of the imported copy stands, and that of the other one is logged,
/// without saying where it is.
#[test]
fn a_place_only_another_copy_has_is_dropped_and_logged_without_a_fix_in_the_file() {
    let photo = jpeg_with_exif(b"2021:06:01 12:00:00\0", None);
    let import = |photo: &[u8], first: (f64, f64), second: (f64, f64)| {
        let time = "2021-06-01T12:00:00+01:00";
        let (sidecar, mut said) = warnings_of(|| {
            sidecar_of_the_one_photo(&[
                ("A/a.jpg", photo),
                ("A/a.jpg.json", &exported(time, first)),
                ("B/a.jpg", photo),
                ("B/a.jpg.json", &exported(time, second)),
            ])
        });
        said.retain(|text| text.contains("other places"));
        (sidecar, said)
    };
    let (imported, corrected) = ((40.25, -70.5), (-33.5, 151.25));

    let (sidecar, said) = import(&photo, imported, corrected);
    let place = sidecar.gps.as_ref().expect("a place");
    assert_eq!((place.lat, place.lon), imported);
    assert_eq!(place.source, GpsSource::Manual);
    assert_eq!(sidecar.gps_user, Lww::new());
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("not_kept=1 "), "{said:?}");
    assert!(said[0].contains("file_has_fix=false"), "{said:?}");
    assert!(
        !said[0].contains("33.5") && !said[0].contains("151.25"),
        "{said:?}"
    );

    let (_, said) = import(&photo, imported, imported);
    assert_eq!(said, Vec::<String>::new(), "nothing is lost");

    // Of two corrections of the file's own fix, the one that does not stand is logged too.
    let (_, said) = import(&contested_jpeg(), imported, corrected);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("not_kept=1 "), "{said:?}");
    assert!(said[0].contains("file_has_fix=true"), "{said:?}");
    let (_, said) = import(&contested_jpeg(), (10.0, 20.0), corrected);
    assert_eq!(said, Vec::<String>::new(), "the correction is taken");
}

/// A camera that wrote no offset: neither UTC, nor the exporter's instant, nor the import clock
/// takes the place of what its clock showed, and a rebuilt index says the same.
#[test]
fn a_capture_time_without_an_offset_is_kept_as_the_clock_showed_it() {
    let src = TempDir::new().expect("src");
    let lib = TempDir::new().expect("lib");
    let bytes = jpeg_with_exif(b"2021:06:01 12:00:00\0", None);
    write(&src.path().join("Photos/IMG_1.jpg"), &bytes);
    write(
        &src.path().join("Photos/IMG_1.jpg.json"),
        br#"{"title":"IMG_1.jpg","photoTakenTime":{"timestamp":"1000000000"}}"#,
    );
    let mut ws = signed_workspace(lib.path());
    import_archive(src.path(), &mut ws);
    let id = asset_for(&ws, &bytes);

    let sidecar = &ws.asset(&id).expect("asset").sidecar;
    assert_eq!(sidecar.capture_timestamp, "2021-06-01T12:00:00");
    let tz = sidecar.capture_tz.as_ref().expect("an EXIF time");
    assert_eq!(tz.source, CaptureTzSource::Floating);

    let row = ws.db().find_by_uuid(&id.to_string());
    let row = row.expect("index").expect("indexed");
    assert_eq!(row.capture_timestamp, 1_622_505_600 + 12 * 3600);
    assert_eq!(row.capture_utc, None);
    assert_eq!(row.capture_tz_source.as_deref(), Some("floating"));
    drop(ws);

    std::fs::remove_file(lib.path().join("index/library.sqlite")).expect("drop index");
    let library = crate::library::open_library(lib.path()).expect("library");
    crate::library::rebuild_index(&library).expect("rebuild");
    let rebuilt = library.db.find_by_uuid(&id.to_string()).expect("index");
    assert_eq!(rebuilt.as_ref(), Some(&row));
}

// ── Byte stability ──────────────────────────────────────────────────────

/// An import that carries no exporter metadata must encode exactly as it did before this
/// slice. The enrichment can only *add* values, so with nothing folded every field it
/// touches stays at the default it had — proven here by comparing the canonical signing
/// bytes of two imports of the same file, one with no enrichment at all and one with a
/// default enrichment reaching the write path, normalized for the values that are
/// per-import by construction (asset id, session id, and the two clocks).
#[test]
fn an_import_with_no_exporter_metadata_is_byte_stable() {
    let src = TempDir::new().expect("src");
    let lib = TempDir::new().expect("lib");
    let photo = src.path().join("photo.jpg");
    write(&photo, b"bytes with no exif and no exporter record");

    let mut ws = signed_workspace(lib.path());
    let album = ws.default_album_id();
    let plain = ws
        .import_asset_with(album, &photo, &SignedImportOptions::default())
        .expect("plain import")
        .asset_id;
    let defaulted = ws
        .import_asset_with(
            album,
            &photo,
            &SignedImportOptions {
                enrichment: Some(SidecarEnrichment::default()),
                ..Default::default()
            },
        )
        .expect("import with an empty enrichment")
        .asset_id;

    let baseline = ws.asset(&plain).expect("asset").sidecar.clone();
    let mut candidate = ws.asset(&defaulted).expect("asset").sidecar.clone();
    candidate.uuid = baseline.uuid;
    candidate.session_id = baseline.session_id;
    candidate.import_timestamp = baseline.import_timestamp.clone();
    candidate.capture_timestamp = baseline.capture_timestamp.clone();

    assert_eq!(
        candidate.signing_bytes(),
        baseline.signing_bytes(),
        "an import with nothing folded must encode byte-identically"
    );

    // And the executor does not even reach that path: an entry with no exporter record maps
    // to no enrichment at all.
    assert_eq!(sidecar_enrichment(&ExtractedMetadata::default()), None);
}
