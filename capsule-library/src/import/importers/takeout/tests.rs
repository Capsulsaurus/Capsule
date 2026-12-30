use std::fs;

use capsule_core::domain::GpsDatum;
use jiff::civil;
use tempfile::TempDir;

use super::*;
use crate::exif::ExifExtract;
use crate::import::enrichment::Embedded;
use crate::import::steady::faults::{self, Op};

// ── Fold precedence: one assertion per metadata-mapping rule ─────────────

/// The record of a file as an import has it once it read the file, whose EXIF is `exif`.
fn fold(
    exif: &ExifExtract,
    sidecar: Option<&TakeoutSidecar>,
    albums: Vec<String>,
) -> ExtractedMetadata {
    let mut folded = super::fold(sidecar, albums);
    Embedded::of(exif).precede(&mut folded);
    folded
}

fn exif_floating(dt: &str) -> ExifExtract {
    ExifExtract {
        date_time_original: civil::DateTime::strptime("%Y:%m:%d %H:%M:%S", dt).ok(),
        ..Default::default()
    }
}

fn sidecar_json(json: &str) -> TakeoutSidecar {
    serde_json::from_str(json).unwrap()
}

#[test]
fn taken_time_prefers_embedded_exif_over_exporter() {
    // EXIF knows no offset, and the exporter an instant: EXIF wins all the same, and stays floating.
    let exif = exif_floating("2021:06:01 00:00:00");
    let sc = sidecar_json(r#"{"photoTakenTime":{"timestamp":"1000000000"}}"#);
    let m = fold(&exif, Some(&sc), vec![]);
    assert_eq!(m.taken_time_source, FoldSource::Embedded);
    let taken = m.taken_time.unwrap();
    assert_eq!(taken.time.to_string(), "2021-06-01T00:00:00");
    assert_eq!(taken.time.instant_seconds(), None);
}

#[test]
fn taken_time_falls_back_to_exporter_when_no_exif() {
    let exif = ExifExtract::default();
    let sc = sidecar_json(r#"{"photoTakenTime":{"timestamp":"1609502400"}}"#);
    let m = fold(&exif, Some(&sc), vec![]);
    assert_eq!(m.taken_time_source, FoldSource::Exporter);
    assert_eq!(
        m.taken_time.as_ref().unwrap().time.instant_seconds(),
        Some(1_609_502_400)
    );
}

#[test]
fn taken_time_absent_when_neither_side_has_it() {
    let m = fold(
        &ExifExtract::default(),
        Some(&TakeoutSidecar::default()),
        vec![],
    );
    assert_eq!(m.taken_time_source, FoldSource::Absent);
    assert!(m.taken_time.is_none());
}

#[test]
fn gps_prefers_embedded_exif_over_exporter() {
    let exif = exif_at(48.8584, 2.2945, GpsDatum::Wgs84);
    let sc = sidecar_json(r#"{"geoData":{"latitude":40.0,"longitude":-70.0}}"#);
    let m = fold(&exif, Some(&sc), vec![]);
    assert_eq!(m.gps_source, FoldSource::Embedded);
    assert_eq!(
        m.gps.unwrap(),
        GeoPoint {
            lat: 48.8584,
            lon: 2.2945
        }
    );
}

fn exif_at(lat: f64, lon: f64, datum: GpsDatum) -> ExifExtract {
    ExifExtract {
        gps: Some(capsule_core::exif::ExifLocation {
            lat,
            lon,
            datum,
            capture: None,
        }),
        ..Default::default()
    }
}

/// A `GeoPoint` is WGS-84, so an embedded GCJ-02 fix is never passed off as one: the
/// exporter's WGS-84 record stands in, and nothing is mislabelled.
#[test]
fn an_embedded_gcj02_fix_is_not_folded_as_a_wgs84_point() {
    let exif = exif_at(39.9087, 116.3975, GpsDatum::Gcj02);
    let sc = sidecar_json(r#"{"geoData":{"latitude":39.9073,"longitude":116.3912}}"#);
    let m = fold(&exif, Some(&sc), vec![]);
    assert_eq!(m.gps_source, FoldSource::Exporter);
    assert_eq!(
        m.gps.unwrap(),
        GeoPoint {
            lat: 39.9073,
            lon: 116.3912
        }
    );
    let alone = fold(&exif, None, vec![]);
    assert_eq!(alone.gps_source, FoldSource::Absent);
    assert_eq!(alone.gps, None);
}

#[test]
fn gps_folds_from_exporter_when_no_exif() {
    let sc = sidecar_json(r#"{"geoData":{"latitude":37.7749,"longitude":-122.4194}}"#);
    let m = fold(&ExifExtract::default(), Some(&sc), vec![]);
    assert_eq!(m.gps_source, FoldSource::Exporter);
    assert_eq!(
        m.gps.unwrap(),
        GeoPoint {
            lat: 37.7749,
            lon: -122.4194
        }
    );
}

#[test]
fn gps_zero_sentinel_is_absent() {
    let sc = sidecar_json(
        r#"{"geoData":{"latitude":0.0,"longitude":0.0},"geoDataExif":{"latitude":0.0,"longitude":0.0}}"#,
    );
    let m = fold(&ExifExtract::default(), Some(&sc), vec![]);
    assert_eq!(m.gps_source, FoldSource::Absent);
    assert!(m.gps.is_none());
}

#[test]
fn description_is_exporter_authoritative() {
    let sc = sidecar_json(r#"{"description":"  Sunset over the bay  "}"#);
    let m = fold(&ExifExtract::default(), Some(&sc), vec![]);
    assert_eq!(m.description.as_deref(), Some("Sunset over the bay"));
}

#[test]
fn empty_description_normalizes_to_none() {
    let sc = sidecar_json(r#"{"description":"   "}"#);
    let m = fold(&ExifExtract::default(), Some(&sc), vec![]);
    assert!(m.description.is_none());
}

#[test]
fn favorite_flag_folds_from_exporter() {
    let fav = sidecar_json(r#"{"favorited":true}"#);
    let not = sidecar_json(r#"{"favorited":false}"#);
    assert!(fold(&ExifExtract::default(), Some(&fav), vec![]).favorite);
    assert!(!fold(&ExifExtract::default(), Some(&not), vec![]).favorite);
}

#[test]
fn albums_are_sorted_and_deduped() {
    let m = fold(
        &ExifExtract::default(),
        None,
        vec!["Trip".into(), "Alps".into(), "Trip".into()],
    );
    assert_eq!(m.albums, vec!["Alps".to_string(), "Trip".to_string()]);
}

// ── Filename normalization ───────────────────────────────────────────────

#[test]
fn a_records_name_gives_the_name_of_its_file() {
    for (record, file) in [
        ("photo.jpg.json", "photo.jpg"),
        ("photo.jpg(1).json", "photo(1).jpg"),
        // The counter is the user's own here, and the record is not the one of `photo.jpg`.
        ("photo(1).jpg.json", "photo(1).jpg"),
        ("photo(1).jpg(2).json", "photo(1)(2).jpg"),
        ("Photo.JPG.supplemental-metadata.JSON", "Photo.JPG"),
        ("photo.jpg.supplemental-metadata(1).json", "photo(1).jpg"),
        ("photo.jpg.supplemental-met.json", "photo.jpg"),
        ("photo.jpg.s.json", "photo.jpg"),
        ("photo.jpg..json", "photo.jpg"),
        ("NOEXTENSION(1).json", "NOEXTENSION(1)"),
    ] {
        assert_eq!(
            Target::parse(record).unwrap().media_name(),
            file,
            "{record}"
        );
    }
    assert_eq!(Target::parse("photo.jpg"), None);
}

#[test]
fn edited_marker_stripped_to_base() {
    assert_eq!(
        strip_edited_marker("img_1234-edited").as_deref(),
        Some("img_1234")
    );
    assert_eq!(
        strip_edited_marker("img_1234-bearbeitet").as_deref(),
        Some("img_1234")
    );
    assert!(strip_edited_marker("img_1234").is_none());
}

// ── Archive-level fixtures ───────────────────────────────────────────────

fn write(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

/// Build one Takeout tree exercising every mapping-table rule and quirk.
fn build_takeout_fixture(root: &Path) {
    let gp = root.join("Takeout/Google Photos");
    // Year bucket: a plain photo + its supplemental sidecar (no album, no GPS).
    let y = gp.join("Photos from 2021");
    write(&y.join("plain.jpg"), b"plain-bytes");
    write(
        &y.join("plain.jpg.supplemental-metadata.json"),
        br#"{"title":"plain.jpg","photoTakenTime":{"timestamp":"1609502400"},"favorited":false}"#,
    );

    // Album "Vacation": member with taken-time, GPS, description, favorite + album membership.
    let album = gp.join("Vacation");
    write(
        &album.join("metadata.json"),
        br#"{"title":"Vacation 2021"}"#,
    );
    write(&album.join("beach.jpg"), b"beach-bytes");
    write(
        &album.join("beach.jpg.json"),
        br#"{"title":"beach.jpg","description":"On the beach","photoTakenTime":{"timestamp":"1622505600"},"geoData":{"latitude":21.3,"longitude":-157.8},"favorited":true}"#,
    );
    // `(1)` duplicate: distinct asset, JSON counter after the extension.
    write(&album.join("beach(1).jpg"), b"beach-1-bytes");
    write(
        &album.join("beach.jpg(1).json"),
        br#"{"title":"beach.jpg","description":"Second beach","photoTakenTime":{"timestamp":"1622509200"}}"#,
    );

    // Edited/original pair: original + Google's edited rendition share one asset.
    write(&album.join("edit.jpg"), b"edit-original-bytes");
    write(&album.join("edit-edited.jpg"), b"edit-edited-bytes");
    write(
        &album.join("edit.jpg.json"),
        br#"{"title":"edit.jpg","description":"Edited photo","photoTakenTime":{"timestamp":"1622600000"}}"#,
    );

    // Truncated filename: both names cut short, and the title whole — only the start pairs them.
    write(
        &y.join("this_is_a_very_long_photo_name_1234567890.jpg"),
        b"long-bytes",
    );
    write(
        &y.join("this_is_a_very_long_photo_name_12345.json"),
        br#"{"title":"this_is_a_very_long_photo_name_1234567890_and_more.jpg","description":"Truncated sidecar","photoTakenTime":{"timestamp":"1622700000"}}"#,
    );
}

fn meta<'a>(ex: &'a ExtractedImport, root: &Path, rel: &str) -> &'a ExtractedMetadata {
    // The fixture files are keyed by absolute primary path; find by suffix.
    ex.entries
        .iter()
        .find(|e| e.primary_path().ends_with(rel))
        .map_or_else(
            || panic!("no entry for {rel} under {}", root.display()),
            |e| &e.metadata,
        )
}

#[test]
fn takeout_mapping_table() {
    let tmp = TempDir::new().unwrap();
    build_takeout_fixture(tmp.path());
    let ex = TakeoutAdapter::new()
        .extract(&[tmp.path().to_path_buf()])
        .unwrap();

    // Row: taken-time from exporter (no EXIF in the fixture bytes).
    let beach = meta(&ex, tmp.path(), "Vacation/beach.jpg");
    assert_eq!(beach.taken_time_source, FoldSource::Exporter);
    assert_eq!(
        beach.taken_time.as_ref().unwrap().time.instant_seconds(),
        Some(1_622_505_600)
    );
    // Row: GPS fold.
    assert_eq!(
        beach.gps.unwrap(),
        GeoPoint {
            lat: 21.3,
            lon: -157.8
        }
    );
    assert_eq!(beach.gps_source, FoldSource::Exporter);
    // Row: description.
    assert_eq!(beach.description.as_deref(), Some("On the beach"));
    // Row: favorites.
    assert!(beach.favorite);
    // Row: album membership.
    assert_eq!(beach.albums, vec!["Vacation 2021".to_string()]);

    // Row: `(1)` duplicate pairs with its own sidecar (counter after the extension).
    let dup = meta(&ex, tmp.path(), "beach(1).jpg");
    assert_eq!(dup.description.as_deref(), Some("Second beach"));
    // Row: the record's name, not the one the archive numbered.
    assert_eq!(dup.original_filename.as_deref(), Some("beach.jpg"));
    assert_eq!(
        dup.taken_time.as_ref().unwrap().time.instant_seconds(),
        Some(1_622_509_200)
    );

    // Row: truncated-filename pairing (the start of the names only).
    let long = meta(
        &ex,
        tmp.path(),
        "this_is_a_very_long_photo_name_1234567890.jpg",
    );
    assert_eq!(long.description.as_deref(), Some("Truncated sidecar"));
    assert_eq!(
        long.taken_time.as_ref().unwrap().time.instant_seconds(),
        Some(1_622_700_000)
    );

    // Row: edited/original collapse into ONE stacked candidate.
    let edit_entry = ex
        .entries
        .iter()
        .find(|e| e.primary_path().ends_with("edit.jpg"))
        .unwrap();
    assert_eq!(edit_entry.candidate.stack_type, Some(StackType::Custom));
    assert_eq!(edit_entry.candidate.members.len(), 2);
    assert!(
        edit_entry
            .candidate
            .members
            .iter()
            .any(|(p, r)| p.ends_with("edit-edited.jpg") && *r == MemberRole::Alternate)
    );
    let index = crate::import::SourceMetadataIndex::from_extracted(&ex);
    let names: Vec<_> = edit_entry
        .candidate
        .members
        .iter()
        .map(|(path, _)| index.get(path).unwrap().original_filename.as_deref())
        .collect();
    assert_eq!(
        names,
        [Some("edit.jpg"), None],
        "an edit keeps its own name"
    );
    // The edited rendition is NOT a standalone entry.
    assert!(
        !ex.entries
            .iter()
            .any(|e| e.primary_path().ends_with("edit-edited.jpg"))
    );

    // Plain year-bucket photo has no album membership.
    let plain = meta(&ex, tmp.path(), "plain.jpg");
    assert!(plain.albums.is_empty());
    assert_eq!(plain.taken_time_source, FoldSource::Exporter);
}

#[test]
fn split_archive_reunites_media_and_sidecar() {
    let part_a = TempDir::new().unwrap();
    let part_b = TempDir::new().unwrap();
    // Media lands in part A, its JSON sidecar in part B (same album folder name).
    write(
        &part_a.path().join("Takeout/Google Photos/Trip/img.jpg"),
        b"img-bytes",
    );
    write(
        &part_b
            .path()
            .join("Takeout/Google Photos/Trip/metadata.json"),
        br#"{"title":"Trip"}"#,
    );
    write(
        &part_b
            .path()
            .join("Takeout/Google Photos/Trip/img.jpg.json"),
        br#"{"description":"Split across parts","geoData":{"latitude":1.0,"longitude":2.0}}"#,
    );

    let ex = TakeoutAdapter::new()
        .extract(&[part_a.path().to_path_buf(), part_b.path().to_path_buf()])
        .unwrap();
    assert_eq!(ex.entries.len(), 1);
    let m = &ex.entries[0].metadata;
    assert_eq!(m.description.as_deref(), Some("Split across parts"));
    assert_eq!(m.gps.unwrap(), GeoPoint { lat: 1.0, lon: 2.0 });
    assert_eq!(m.albums, vec!["Trip".to_string()]);
}

/// An array is not read as a record by the order of its elements.
#[test]
fn an_array_beside_a_photo_gives_it_no_title_and_no_album() {
    let dir = TempDir::new().unwrap();
    let folder = dir.path().join("Takeout/Google Photos/Trip");
    write(&folder.join("a.jpg"), b"a photo");
    write(&folder.join("a.jpg.json"), br#"["wrong.jpg","wrong"]"#);
    write(&folder.join("metadata.json"), br#"["Wrong"]"#);
    let extracted = TakeoutAdapter::new()
        .extract(&[dir.path().to_path_buf()])
        .unwrap();
    let read = meta(&extracted, dir.path(), "a.jpg");
    assert_eq!((&read.original_filename, &read.description), (&None, &None));
    // The name of the folder, as for any manifest that does not read.
    assert_eq!(read.albums, ["Trip"]);
    assert_eq!(extracted.notes.len(), 2);
}

/// An album whose only sign is `Metadaten.json`. One with a title alone is not told from other JSON.
#[test]
fn an_albums_manifest_is_read_under_a_translated_name() {
    let dir = TempDir::new().unwrap();
    let album = |folder: &str, held: &[u8]| {
        let folder = dir.path().join("Takeout/Google Fotos").join(folder);
        write(&folder.join("Metadaten.json"), held);
        write(&folder.join("a.jpg"), folder.to_str().unwrap().as_bytes());
    };
    album(
        "Rom",
        br#"{"title":"Rom 2019","access":"protected","date":{"timestamp":"1"}}"#,
    );
    album("Bonn", br#"{"title":"Bonn"}"#);
    let extracted = TakeoutAdapter::new()
        .extract(&[dir.path().to_path_buf()])
        .unwrap();
    let albums = |rel: &str| meta(&extracted, dir.path(), rel).albums.clone();
    assert_eq!(albums("Rom/a.jpg"), ["Rom 2019"]);
    assert_eq!(albums("Bonn/a.jpg"), [] as [&str; 0]);
    let noted: Vec<&PathBuf> = extracted.notes.iter().map(|(path, _)| path).collect();
    assert!(matches!(noted[..], [one] if one.ends_with("Bonn/Metadaten.json")));
}

#[test]
fn extraction_is_deterministic_across_runs() {
    let tmp = TempDir::new().unwrap();
    build_takeout_fixture(tmp.path());
    let adapter = TakeoutAdapter::new();
    let a = adapter.extract(&[tmp.path().to_path_buf()]).unwrap();
    let b = adapter.extract(&[tmp.path().to_path_buf()]).unwrap();

    assert_eq!(a.entries.len(), b.entries.len());
    for (ea, eb) in a.entries.iter().zip(&b.entries) {
        assert_eq!(ea.primary_path(), eb.primary_path());
        assert_eq!(ea.metadata, eb.metadata);
        assert_eq!(ea.candidate.members.len(), eb.candidate.members.len());
    }
}

// ── Every file is kept ───────────────────────────────────────────────────

/// Build an export holding kinds outside Capsule's extension lists, each beside its sidecar
/// where one exists, plus Takeout's own `archive_browser.html`.
fn build_every_kind_fixture(root: &Path) {
    let takeout = root.join("Takeout");
    let y = takeout.join("Google Photos/Photos from 2019");
    write(&takeout.join("archive_browser.html"), b"<html></html>");
    write(&y.join("loop.gif"), b"GIF89a-bytes");
    write(
        &y.join("loop.gif.json"),
        br#"{"title":"loop.gif","description":"A gif","photoTakenTime":{"timestamp":"1546300800"}}"#,
    );
    write(&y.join("sticker.webp"), b"RIFF-webp-bytes");
    write(
        &y.join("sticker.webp.supplemental-metadata.json"),
        br#"{"title":"sticker.webp","description":"A webp","favorited":true}"#,
    );
    write(&y.join("old-phone.3gp"), b"3gp-bytes");
    write(
        &y.join("old-phone.3gp.json"),
        br#"{"title":"old-phone.3gp","geoData":{"latitude":10.0,"longitude":20.0}}"#,
    );
    // An unknown suffix with no sidecar, and a file with no extension at all.
    write(&y.join("mystery.zzq"), b"mystery-bytes");
    write(&y.join("NOEXTENSION"), b"no-extension-bytes");
    // Operating-system folder metadata left by unpacking the archive on macOS or Windows:
    // none of it is an original, so none of it may become an asset.
    write(&y.join(".DS_Store"), b"finder-bytes");
    write(&y.join("._loop.gif"), b"appledouble-bytes");
    write(&y.join("._loop.gif.json"), b"appledouble-bytes");
    write(&y.join("Thumbs.db"), b"explorer-bytes");
    write(&y.join("desktop.ini"), b"explorer-bytes");
}

#[test]
fn every_non_json_file_is_imported_whatever_its_extension() {
    let tmp = TempDir::new().unwrap();
    build_every_kind_fixture(tmp.path());
    let ex = TakeoutAdapter::new()
        .extract(&[tmp.path().to_path_buf()])
        .unwrap();

    let mut names: Vec<String> = ex
        .entries
        .iter()
        .map(|e| {
            e.primary_path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "NOEXTENSION",
            "loop.gif",
            "mystery.zzq",
            "old-phone.3gp",
            "sticker.webp"
        ],
        "every non-JSON file is an asset; no JSON, Takeout artefact or OS folder metadata is"
    );

    // Each pairs with its own sidecar where one exists.
    let gif = meta(&ex, tmp.path(), "loop.gif");
    assert_eq!(gif.description.as_deref(), Some("A gif"));
    assert_eq!(
        gif.taken_time.as_ref().unwrap().time.instant_seconds(),
        Some(1_546_300_800)
    );
    let webp = meta(&ex, tmp.path(), "sticker.webp");
    assert_eq!(webp.description.as_deref(), Some("A webp"));
    assert!(webp.favorite);
    let three_gp = meta(&ex, tmp.path(), "old-phone.3gp");
    assert_eq!(
        three_gp.gps.unwrap(),
        GeoPoint {
            lat: 10.0,
            lon: 20.0
        }
    );
    let mystery = meta(&ex, tmp.path(), "mystery.zzq");
    assert_eq!(mystery.taken_time_source, FoldSource::Absent);
    assert!(mystery.description.is_none());
}

#[test]
fn every_kind_imports_through_the_planner_and_executor() {
    use capsule_core::crypto::primitives::Argon2Params;

    use crate::import::execute;
    use crate::import::executor_cancellation::CancellationToken;
    use crate::import::planner::{ImportConfig, plan};
    use crate::lifecycle::Workspace;

    let src = TempDir::new().unwrap();
    build_every_kind_fixture(src.path());
    let lib = TempDir::new().unwrap();
    let mut ws = Workspace::create_with_params(
        lib.path(),
        b"passphrase",
        Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    let default = ws.default_album_id();
    ws.create_album_with_id(default, "Imports").unwrap();

    let config = ImportConfig::default();
    let ex = TakeoutAdapter::new()
        .extract(&[src.path().to_path_buf()])
        .unwrap();
    let planned = plan(&ex.to_scan_result(), ws.db(), &config).unwrap();
    assert_eq!(
        planned.counts.to_import, 5,
        "each kind is planned as an asset"
    );
    let summary = execute(
        &planned,
        &mut ws,
        &config,
        |_| {},
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(summary.imported_count(), 5, "each kind is imported");
}

#[test]
fn only_named_takeout_artefacts_are_left_out() {
    assert!(is_takeout_artefact("archive_browser.html"));
    assert!(!is_takeout_artefact("index.html"));
    assert!(!is_takeout_artefact("loop.gif"));
    assert!(!is_takeout_artefact("noextension"));
}

// ── Resume: the adapter feeds the unchanged planner + executor ───────────

#[test]
fn fixture_import_is_resumable_and_skips_completed_work() {
    use capsule_core::crypto::primitives::Argon2Params;

    use crate::import::execute;
    use crate::import::executor_cancellation::CancellationToken;
    use crate::import::planner::{ImportConfig, plan};
    use crate::lifecycle::Workspace;

    let src = TempDir::new().unwrap();
    build_takeout_fixture(src.path());
    let lib = TempDir::new().unwrap();

    let mut ws = Workspace::create_with_params(
        lib.path(),
        b"passphrase",
        Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    let default = ws.default_album_id();
    ws.create_album_with_id(default, "Imports").unwrap();

    let adapter = TakeoutAdapter::new();
    let config = ImportConfig::default();
    let token = CancellationToken::new();

    // First run: extract → to_scan_result → plan → execute. Everything imports.
    let ex1 = adapter.extract(&[src.path().to_path_buf()]).unwrap();
    let scan1 = ex1.to_scan_result();
    let plan1 = plan(&scan1, ws.db(), &config).unwrap();
    let imported = plan1.counts.to_import;
    assert!(imported > 0, "first run imports the fixture");
    let summary1 = execute(&plan1, &mut ws, &config, |_| {}, &token).unwrap();
    assert!(summary1.imported_count() >= imported);

    // Re-run over the same fixture: completed work is skipped — the adapter re-derives the same
    // candidates and every primary hashes to an existing asset.
    let ex2 = adapter.extract(&[src.path().to_path_buf()]).unwrap();
    let plan2 = plan(&ex2.to_scan_result(), ws.db(), &config).unwrap();
    let decided = execute(&plan2, &mut ws, &config, |_| {}, &token)
        .unwrap()
        .decided;
    assert_eq!(decided.to_import, 0, "re-run imports nothing new");
    assert_eq!(
        decided.duplicates, imported,
        "all candidates skip as duplicates"
    );
}

// ── Every sidecar is imported with its file, or reported ─────────────────

#[test]
fn a_sidecar_that_reaches_no_file_is_reported_and_takeouts_own_json_is_not() {
    let tmp = TempDir::new().unwrap();
    let gp = tmp.path().join("Takeout/Google Photos");
    let year = gp.join("Photos from 2021");
    build_takeout_fixture(tmp.path());

    // A renamed file leaves its sidecar without a pair, and one sidecar is not JSON at all.
    let orphan = year.join("gone.jpg.json");
    write(&orphan, br#"{"title":"gone.jpg","description":"lost"}"#);
    write(&year.join("torn.jpg"), b"torn-photo-bytes");
    let torn = year.join("torn.jpg.json");
    write(&torn, br#"{"title":"torn.jp"#);
    // Takeout's own JSON, which describes no media file: never a finding.
    for name in [
        "print-subscriptions.json",
        "shared_album_comments.json",
        "user-generated-memory-titles.json",
        "Vacation/metadata(1).json",
    ] {
        write(&gp.join(name), br#"{"title":"not a sidecar"}"#);
    }

    let ex = TakeoutAdapter::new()
        .extract(&[tmp.path().to_path_buf()])
        .unwrap();

    assert_eq!(ex.notes.len(), 2, "{:?}", ex.notes);
    assert_eq!(ex.notes[0], (orphan, ScanNote::SidecarWithoutPair));
    assert_eq!(ex.notes[1].0, torn);
    assert!(matches!(ex.notes[1].1, ScanNote::UnreadableSidecar(_)));
    // The photo beside the torn sidecar is still an entry, with nothing folded into it.
    assert_eq!(
        *meta(&ex, tmp.path(), "torn.jpg"),
        ExtractedMetadata::default()
    );
    // The notes reach the pipeline with the candidates.
    assert_eq!(ex.to_scan_result().notes, ex.notes);
}

// ── Parts and extracted folders give the same plan ───────────────────────

/// One file of an export: its path under the export root, and its bytes.
type ExportFile = (String, Vec<u8>);

fn photo(folder: &str, name: &str) -> ExportFile {
    let path = format!("Takeout/Google Photos/{folder}/{name}");
    let bytes = path.clone().into_bytes();
    (path, bytes)
}

/// The record of `folder/name`, whose description names the file it belongs to.
fn record(folder: &str, name: &str, suffix: &str) -> ExportFile {
    let path = format!("Takeout/Google Photos/{folder}/{name}{suffix}");
    let json = format!(r#"{{"title":"{name}","description":"{folder}/{name}"}}"#);
    (path, json.into_bytes())
}

fn zip_part(path: &Path, files: &[&ExportFile]) {
    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    for (name, bytes) in files {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        std::io::Write::write_all(&mut zip, bytes).unwrap();
    }
    zip.finish().unwrap();
}

/// What an import of the export would write: every entry's members and folded metadata, and every
/// finding, by path under the export root.
fn plan_of(roots: &[PathBuf]) -> BTreeSet<String> {
    let inside = |path: &Path| {
        let path = path.to_string_lossy().into_owned();
        path.split_once("Takeout/").unwrap().1.to_owned()
    };
    let extracted = TakeoutAdapter::new().extract(roots).unwrap();
    let entries = extracted.entries.iter().map(|entry| {
        let members: Vec<_> = entry
            .candidate
            .members
            .iter()
            .map(|(path, role)| (inside(path), *role))
            .collect();
        format!("{members:?} {:?}", entry.metadata)
    });
    let notes = extracted.notes.iter();
    entries
        .chain(notes.map(|(path, note)| format!("{} {note:?}", inside(path))))
        .collect()
}

/// The export in every layout a user can have it in, `part_of[i]` being the part of file `i`.
fn layouts(root: &Path, files: &[ExportFile], part_of: &[usize]) -> Vec<Vec<PathBuf>> {
    let part_files = |part: usize| -> Vec<&ExportFile> {
        files
            .iter()
            .zip(part_of)
            .filter_map(|(file, of)| (*of == part).then_some(file))
            .collect()
    };
    let (merged, extracted) = (root.join("merged"), root.join("extracted"));
    let zips = root.join("zips");
    for dir in [&merged, &extracted, &zips] {
        fs::create_dir_all(dir).unwrap();
    }
    let (mut parts, mut folders) = (Vec::new(), Vec::new());
    for part in 0..3 {
        let name = format!("takeout-20260101T000000Z-00{}", part + 1);
        let zip = zips.join(format!("{name}.zip"));
        zip_part(&zip, &part_files(part));
        parts.push(zip);
        let folder = extracted.join(&name);
        fs::create_dir_all(&folder).unwrap();
        for (path, bytes) in part_files(part) {
            write(&merged.join(path), bytes);
            write(&folder.join(path), bytes);
        }
        folders.push(folder);
    }
    vec![
        vec![merged.clone()],
        vec![merged.join("Takeout")],
        parts.clone(),
        // One part extracted, and the others left as they came.
        vec![folders[0].clone(), parts[1].clone(), parts[2].clone()],
        parts.into_iter().rev().collect(),
        vec![zips],
        folders.clone(),
        vec![extracted],
    ]
}

#[test]
fn a_photo_never_takes_the_record_of_a_same_named_one_in_another_folder() {
    let files = [
        photo("2021", "IMG_0001.jpg"),
        photo("2019", "IMG_0001.jpg"),
        record("2019", "IMG_0001.jpg", ".json"),
        record("2021", "IMG_0001.jpg", ".json"),
        photo("2021", "IMG_0001-edited.jpg"),
        // No record of it is in the export, and one of another folder's is not its own.
        photo("2022", "IMG_0002.jpg"),
        record("2023", "IMG_0002.jpg", ".json"),
    ];
    let tmp = TempDir::new().unwrap();
    for roots in layouts(tmp.path(), &files, &[0, 1, 1, 2, 2, 0, 1]) {
        let ex = TakeoutAdapter::new().extract(&roots).unwrap();
        let of = |rel: &str| meta(&ex, tmp.path(), rel).description.clone();
        for file in ["2019/IMG_0001.jpg", "2021/IMG_0001.jpg"] {
            assert_eq!(of(file).as_deref(), Some(file), "{roots:?}");
        }
        assert_eq!(of("2022/IMG_0002.jpg"), None, "{roots:?}");
        assert_eq!(ex.notes.len(), 1, "{roots:?}: {:?}", ex.notes);
        assert!(ex.notes[0].0.ends_with("2023/IMG_0002.jpg.json"));
        // The edited copy is in another part than its original, and still one entry with it.
        assert_eq!(ex.entries.len(), 3, "{roots:?}");
    }
}

/// Two exports in one folder hold the same folder names, and each keeps its own records.
#[test]
fn two_exports_side_by_side_do_not_share_records() {
    let tmp = TempDir::new().unwrap();
    let photo = photo("2021", "a.jpg");
    for (stamp, caption) in [
        ("20260101T000000Z", "first"),
        ("20260201T000000Z", "second"),
    ] {
        let path = |part: u32| tmp.path().join(format!("takeout-{stamp}-00{part}.zip"));
        let json = format!(r#"{{"description":"{caption}"}}"#).into_bytes();
        let record = ("Takeout/Google Photos/2021/a.jpg.json".to_owned(), json);
        // The first export has its photo in the earlier part, and the second its record.
        let parts = if caption == "first" {
            [&photo, &record]
        } else {
            [&record, &photo]
        };
        zip_part(&path(1), &[parts[0]]);
        zip_part(&path(2), &[parts[1]]);
    }
    let ex = TakeoutAdapter::new()
        .extract(&[tmp.path().to_path_buf()])
        .unwrap();
    assert_eq!(ex.entries.len(), 2);
    for (stamp, caption) in [("20260101", "first"), ("20260201", "second")] {
        let entry = ex
            .entries
            .iter()
            .find(|e| e.primary_path().to_string_lossy().contains(stamp))
            .unwrap();
        assert_eq!(entry.metadata.description.as_deref(), Some(caption));
    }
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(32))]

    /// Pipeline A3: however the files are spread over parts, and whether the parts are zipped,
    /// extracted apart or extracted into one tree, the plan is the same.
    #[test]
    fn every_layout_of_an_export_gives_the_same_plan(
        chosen in proptest::collection::vec((proptest::bool::weighted(0.7), 0usize..3), 48),
    ) {
        let mut all = Vec::new();
        for folder in ["Photos from 2019", "Photos from 2021", "Trip"] {
            for name in ["IMG_0001.jpg", "IMG_0001(1).jpg", "a_name_long_enough_to_be_cut.jpg"] {
                all.push(photo(folder, name));
                all.push(record(folder, name, ".json"));
            }
            all.push(photo(folder, "IMG_0001-edited.jpg"));
            all.push(record(folder, "IMG_0001.jpg", ".supplemental-metadata.json"));
            // A record cut short, which only its prefix pairs.
            let (_, json) = record(folder, "a_name_long_enough_to_be_cut.jpg", "");
            all.push((
                format!("Takeout/Google Photos/{folder}/a_name_long_enough_to.json"),
                json,
            ));
            all.push((
                format!("Takeout/Google Photos/{folder}/metadata.json"),
                format!(r#"{{"title":"{folder}!"}}"#).into_bytes(),
            ));
        }
        let (files, part_of): (Vec<_>, Vec<_>) = all
            .into_iter()
            .zip(chosen)
            .filter_map(|(file, (kept, part))| kept.then_some((file, part)))
            .unzip();
        // Takeout writes no part without a file, and an archive that is empty is reported.
        proptest::prop_assume!((0..3).all(|part| part_of.contains(&part)));
        let tmp = TempDir::new().unwrap();
        let layouts = layouts(tmp.path(), &files, &part_of);
        let expected = plan_of(&layouts[0]);
        for roots in &layouts[1..] {
            proptest::prop_assert_eq!(&plan_of(roots), &expected, "{:?}", roots);
        }
    }
}

// ── Damaged and missing parts ────────────────────────────────────────────

#[test]
fn a_damaged_part_stops_the_run_whatever_its_name() {
    let tmp = TempDir::new().unwrap();
    zip_part(
        &tmp.path().join("takeout-001.zip"),
        &[&photo("2021", "a.jpg")],
    );
    let renamed = tmp.path().join("photos (2).zip");
    zip_part(&renamed, &[&photo("2021", "b.jpg")]);
    let whole = fs::read(&renamed).unwrap();
    fs::write(&renamed, &whole[..whole.len() - 10]).unwrap();
    let refused = TakeoutAdapter::new().extract(&[tmp.path().to_path_buf()]);
    assert!(
        matches!(&refused, Err(AdapterError::Archive { archive, .. }) if archive.contains("photos (2)")),
        "{refused:?}"
    );

    // A damaged archive that was never a part is a file the user kept.
    zip_part(&renamed, &[&("notes.txt".to_owned(), b"mine".to_vec())]);
    let whole = fs::read(&renamed).unwrap();
    fs::write(&renamed, &whole[..whole.len() - 10]).unwrap();
    let ex = TakeoutAdapter::new()
        .extract(&[tmp.path().to_path_buf()])
        .unwrap();
    assert_eq!(ex.entries.len(), 2);

    // One that cannot be read now does not say whether it is a part.
    faults::fail(&renamed, Op::Open, 100);
    let refused = TakeoutAdapter::new().extract(&[tmp.path().to_path_buf()]);
    assert!(
        matches!(&refused, Err(AdapterError::Archive { archive, .. }) if archive.contains("photos (2)")),
        "{refused:?}"
    );
}

/// Photos of the folders that were read may have their records in the one that was not.
#[test]
fn a_folder_that_cannot_be_read_stops_the_run_and_a_short_failure_does_not() {
    let tmp = TempDir::new().unwrap();
    build_takeout_fixture(tmp.path());
    let roots = [tmp.path().to_path_buf()];
    let whole = TakeoutAdapter::new().extract(&roots).unwrap();
    let album = tmp.path().join("Takeout/Google Photos/Vacation");

    faults::fail(&album, Op::List, 3);
    let again = TakeoutAdapter::new().extract(&roots).unwrap();
    assert_eq!(again.entries.len(), whole.entries.len());

    faults::fail(&album, Op::List, 4);
    let refused = TakeoutAdapter::new().extract(&roots);
    assert!(
        matches!(&refused, Err(AdapterError::Io { root, .. }) if root.ends_with("Vacation")),
        "{refused:?}"
    );
}

/// Pipeline S11: whichever read of the export finds that the source went away ends the run. Every
/// file is lost at its first read, then at its second, until all of its reads went well.
#[test]
fn an_export_that_goes_away_stops_the_run_at_any_read() {
    let part = "takeout-20260101T000000Z-001";
    let json = br#"{"title":"b.jpg"}"#;
    let mut files = theirs("me", "Trip", "a.jpg").to_vec();
    let folder = "Takeout/Google Photos/Trip";
    files.push((format!("{folder}/metadata.json"), json.to_vec()));
    files.push(photo("Trip", "b(1).jpg"));
    // Two records of one name, which are compared.
    for record in ["b(1).jpg.json", "b.jpg(1).json"] {
        files.push((format!("{folder}/{record}"), json.to_vec()));
    }
    let zip = format!("{part}.zip");
    let mut names: Vec<String> = files.iter().map(|(name, _)| name.clone()).collect();
    names = names.iter().map(|name| format!("{part}/{name}")).collect();
    names.push(zip.clone());
    for name in names {
        for op in [Op::Open, Op::Stat] {
            // How often the file was read before a run ended well. A part is opened for each read of
            // a file in it, which is far less often than the limit.
            let reads = (0..1000).find(|passes| {
                let tmp = TempDir::new().unwrap();
                tree(&tmp.path().join(part), &files);
                zip_part(&tmp.path().join(&zip), &files.iter().collect::<Vec<_>>());
                faults::lose(tmp.path(), &tmp.path().join(&name), op, *passes);
                match TakeoutAdapter::new().extract(&[tmp.path().to_path_buf()]) {
                    Ok(_) => true,
                    Err(AdapterError::Gone(gone)) => {
                        assert_eq!(gone.0, tmp.path());
                        false
                    }
                    Err(other) => panic!("{name}, {op:?} after {passes}: {other:?}"),
                }
            });
            // A manifest is read once, and only the start of a photo, to compare the parts. Every
            // record is read, and compared with its copy.
            let once = ["metadata.json", "a.jpg", "b(1).jpg"];
            let least = match op {
                Op::Open if once.iter().any(|once| name.ends_with(once)) => 1,
                Op::Open => 2,
                _ => 0,
            };
            assert!(reads >= Some(least), "{name}, {op:?}: {reads:?}");
        }
    }
}

/// The title of an album is in its manifest. Without it the album takes the name of its folder, so
/// the run says that it could not be read, and imports none of its photos under that name (S10).
#[test]
fn an_album_manifest_that_cannot_be_read_is_reported() {
    let tmp = TempDir::new().unwrap();
    build_takeout_fixture(tmp.path());
    let manifest = tmp
        .path()
        .join("Takeout/Google Photos/Vacation/metadata.json");
    faults::fail(&manifest, Op::Open, 4);
    let import = TakeoutAdapter::new()
        .extract(&[tmp.path().to_path_buf()])
        .unwrap();
    assert!(
        matches!(&import.notes[..], [(path, ScanNote::UnreadableSidecar(_))] if *path == manifest),
        "{:?}",
        import.notes
    );
}

#[test]
fn a_missing_part_stops_the_run() {
    let tmp = TempDir::new().unwrap();
    let part = |name: &str, file: &str| {
        let path = tmp.path().join(name);
        zip_part(&path, &[&photo("2021", file)]);
        path
    };
    let first = part("takeout-20260101T000000Z-001.zip", "a.jpg");
    let third = part("takeout-20260101T000000Z-003.zip", "c.jpg");
    for roots in [vec![tmp.path().to_path_buf()], vec![first, third]] {
        let refused = TakeoutAdapter::new()
            .extract(&roots)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("part 2"), "{refused}");
    }
    // A second copy of a download is no gap, and neither are the two number groups of a name.
    part("takeout-20260101T000000Z-002 (1).zip", "b.jpg");
    part("takeout-20260301T000000Z-1-001.zip", "d.jpg");
    part("takeout-20260301T000000Z-2-001.zip", "e.jpg");
    let ex = TakeoutAdapter::new()
        .extract(&[tmp.path().to_path_buf()])
        .unwrap();
    assert_eq!(ex.entries.len(), 5);
}

// ── Sources, roots and folders ───────────────────────────────────────────

/// The caption of each photo, by the photo's bytes.
type Captions = BTreeMap<String, Option<String>>;

/// The caption each photo of `roots` gets, and what is reported.
fn captions(roots: &[PathBuf]) -> (Captions, Vec<(PathBuf, ScanNote)>) {
    let extracted = TakeoutAdapter::new().extract(roots).unwrap();
    let entries = extracted.entries.iter().map(|entry| {
        let bytes = archive::read_bounded(entry.primary_path(), 1024).unwrap();
        let photo = String::from_utf8(bytes).unwrap();
        (photo, entry.metadata.description.clone())
    });
    (entries.collect(), extracted.notes)
}

/// Write `files` below `root`.
fn tree(root: &Path, files: &[ExportFile]) {
    for (path, bytes) in files {
        write(&root.join(path), bytes);
    }
}

/// A photo of `person` whose bytes say so, and its record, whose description says the same.
fn theirs(person: &str, folder: &str, name: &str) -> [ExportFile; 2] {
    let of = format!("{person}/{folder}/{name}");
    let path = format!("Takeout/Google Photos/{folder}/{name}");
    let json = format!(r#"{{"title":"{name}","description":"{of}"}}"#);
    [
        (path.clone(), of.into_bytes()),
        (format!("{path}.json"), json.into_bytes()),
    ]
}

#[test]
fn folders_named_directly_keep_their_own_records() {
    let tmp = TempDir::new().unwrap();
    let mut files = Vec::new();
    for year in ["2019", "2021"] {
        files.extend(theirs("me", year, "IMG_0001.jpg"));
        files.push(photo(year, "IMG_0001-edited.jpg"));
    }
    tree(tmp.path(), &files);
    let above = tmp.path().join("Takeout/Google Photos");
    // The same with nothing around the folders that says it is an export.
    let bare = tmp.path().join("bare");
    for year in ["2019", "2021"] {
        for (path, bytes) in &files {
            if let Some(name) = path.strip_prefix(&format!("Takeout/Google Photos/{year}/")) {
                write(&bare.join(year).join(name), bytes);
            }
        }
    }
    for root in [above, bare] {
        let roots = [root.join("2019"), root.join("2021")];
        let extracted = TakeoutAdapter::new().extract(&roots).unwrap();
        assert_eq!(
            extracted.entries.len(),
            2,
            "an edited copy is with its original"
        );
        let (captions, notes) = captions(&roots);
        for (photo, caption) in &captions {
            assert_eq!(caption.as_ref(), Some(photo));
        }
        assert_eq!(notes, []);
    }
}

#[test]
fn exports_below_one_source_keep_their_own_records_and_albums() {
    let tmp = TempDir::new().unwrap();
    for person in ["anna", "ben"] {
        let root = tmp.path().join(person);
        tree(&root, &theirs(person, "Trip", "IMG_0001.jpg"));
        let title = format!(r#"{{"title":"Trip of {person}"}}"#);
        write(
            &root.join("Takeout/Google Photos/Trip/metadata.json"),
            title.as_bytes(),
        );
    }
    // Only Ben has a record of this one, and he has no such photo.
    let of_both = |name| theirs("anna", "Trip", name);
    tree(&tmp.path().join("anna"), &of_both("IMG_0002.jpg")[..1]);
    let stray = theirs("ben", "Trip", "IMG_0002.jpg");
    tree(&tmp.path().join("ben"), &stray[1..]);

    let below = vec![tmp.path().to_path_buf()];
    let apart = vec![tmp.path().join("anna"), tmp.path().join("ben")];
    for roots in [below, apart] {
        let extracted = TakeoutAdapter::new().extract(&roots).unwrap();
        for entry in &extracted.entries {
            let path = entry.primary_path().to_string_lossy();
            let person = if path.contains("/anna/") {
                "anna"
            } else {
                "ben"
            };
            if !path.ends_with("IMG_0002.jpg") {
                assert_eq!(entry.metadata.albums, [format!("Trip of {person}")]);
            }
        }
        let (captions, notes) = captions(&roots);
        assert_eq!(
            captions["anna/Trip/IMG_0001.jpg"].as_deref(),
            Some("anna/Trip/IMG_0001.jpg")
        );
        assert_eq!(
            captions["ben/Trip/IMG_0001.jpg"].as_deref(),
            Some("ben/Trip/IMG_0001.jpg")
        );
        assert_eq!(captions["anna/Trip/IMG_0002.jpg"], None);
        let [(path, ScanNote::AmbiguousSidecar)] = notes.as_slice() else {
            panic!("{notes:?}");
        };
        assert!(path.ends_with("ben/Takeout/Google Photos/Trip/IMG_0002.jpg.json"));
    }
}

/// A folder of the user's own that is called `Takeout`, or like one of Google's, is not the export's:
/// the photo in one part has its record in the other, whichever folder is named as the source.
#[test]
fn a_folder_named_as_the_exporters_own_above_the_parts_is_not_the_root() {
    let [image, json] = theirs("me", "Trip", "a.jpg");
    let bare = |(path, bytes): &ExportFile| (path.replacen("Takeout/", "", 1), bytes.clone());
    for (above, parts) in [
        ("Downloads", [bare(&image), bare(&json)]),
        ("Takeout", [bare(&image), bare(&json)]),
        ("Takeout/older/Takeout", [bare(&image), bare(&json)]),
        ("Takeout", [image.clone(), json.clone()]),
        ("Google Drive", [image.clone(), json.clone()]),
        ("Google Drive", [bare(&image), bare(&json)]),
        ("Google Drive/Takeout", [bare(&image), bare(&json)]),
        ("Google Drive/Takeout", [image.clone(), json.clone()]),
        ("Takeout/Google Drive", [bare(&image), bare(&json)]),
        ("Takeout/Google Drive", [image.clone(), json.clone()]),
        ("Google Backup", [bare(&image), bare(&json)]),
        ("Takeout/Google Backup", [image.clone(), json.clone()]),
    ] {
        let tmp = TempDir::new().unwrap();
        let above = tmp.path().join(above);
        for (part, file) in ["part1", "part2"].iter().zip(parts) {
            tree(&above.join(part), &[file]);
        }
        let apart = vec![above.join("part1"), above.join("part2")];
        for roots in [vec![above.clone()], vec![tmp.path().to_path_buf()], apart] {
            let (captions, notes) = captions(&roots);
            let caption = captions["me/Trip/a.jpg"].as_deref();
            assert_eq!(caption, Some("me/Trip/a.jpg"), "{roots:?}");
            assert_eq!(notes, [], "{roots:?}");
        }
    }
}

/// `Google Drive` is not the folder of the photos, and the export in it is found from above.
#[test]
fn an_export_in_a_google_drive_folder_keeps_its_records() {
    let tmp = TempDir::new().unwrap();
    let drive = tmp.path().join("Google Drive");
    let [image, json] = theirs("me", "Trip", "a.jpg");
    // Unpacked beside each other, which only the `Takeout` folders show.
    tree(&drive, &[image]);
    let second = json.0.replacen("Takeout", "Takeout 2", 1);
    tree(&drive, &[(second, json.1)]);
    for root in [tmp.path(), &drive] {
        let mut layout = Layout::default();
        let folder = drive.join("Takeout/Google Photos/Trip");
        let folder = layout.folder(root, &folder);
        assert_eq!(layout.of(folder).path, Path::new("Google Photos/Trip"));
        let (captions, notes) = captions(&[root.to_path_buf()]);
        assert_eq!(captions["me/Trip/a.jpg"].as_deref(), Some("me/Trip/a.jpg"));
        assert_eq!(notes, []);
    }
}

/// An album of the user's that is called like one of the exporter's folders is an album, whichever
/// folder is named as the source.
#[test]
fn an_album_named_as_the_exporters_own_is_not_the_root() {
    for export in ["Takeout/Google Photos", "part1/Google Photos"] {
        for album in ["Google Trip", "Google Drive", "Takeout", "Takeout 2"] {
            let photos = Path::new("/exports").join(export);
            let folder = photos.join(album);
            for source in [Path::new("/exports"), &photos, &folder] {
                let mut layout = Layout::default();
                let at = layout.folder(source, &folder);
                let path = Path::new("Google Photos").join(album);
                assert_eq!(layout.of(at).path, path, "{folder:?} in {source:?}");
            }
        }
    }
}

/// The limit of rule A3: two people's exports that contradict each other nowhere are taken for parts
/// of one, so a photo without a record takes the record the other has for that name, unreported. The
/// migration guide says so, and to import them apart.
#[test]
fn exports_that_contradict_each_other_nowhere_are_read_as_one() {
    let tmp = TempDir::new().unwrap();
    let anna = theirs("anna", "Trip", "IMG_0001.jpg");
    let ben = theirs("ben", "Trip", "IMG_0001.jpg");
    tree(&tmp.path().join("anna"), &anna[..1]);
    tree(&tmp.path().join("ben"), &ben[1..]);
    let (taken, notes) = captions(&[tmp.path().to_path_buf()]);
    let caption = taken["anna/Trip/IMG_0001.jpg"].as_deref();
    assert_eq!(caption, Some("ben/Trip/IMG_0001.jpg"));
    assert_eq!(notes, []);

    let (apart, _) = captions(&[tmp.path().join("anna")]);
    assert_eq!(apart["anna/Trip/IMG_0001.jpg"], None);
}

#[test]
fn a_source_named_twice_or_within_another_is_read_once() {
    let tmp = TempDir::new().unwrap();
    tree(tmp.path(), &theirs("me", "2021", "a.jpg"));
    let inner = tmp.path().join("Takeout/Google Photos/2021");
    let roots = [inner.clone(), tmp.path().to_path_buf(), inner];
    let extracted = TakeoutAdapter::new().extract(&roots).unwrap();
    assert_eq!(extracted.entries.len(), 1);
    assert_eq!(extracted.notes, []);
}

#[test]
fn a_part_there_twice_gives_each_photo_once() {
    use capsule_core::crypto::primitives::Argon2Params;

    use crate::import::executor_cancellation::CancellationToken;
    use crate::import::planner::{ImportConfig, PlanCounts, plan, plan_by_reading};
    use crate::import::{SourceMetadataIndex, execute_with_source_metadata};
    use crate::lifecycle::Workspace;

    let [image, json] = theirs("me", "2021", "a.jpg");
    let edited = photo("2021", "a-edited.jpg");
    let part = "takeout-20260101T000000Z-001";
    let downloaded_again = |root: &Path| {
        zip_part(&root.join(format!("{part} (1).zip")), &[&image, &edited]);
    };
    let extracted_beside = |root: &Path| tree(&root.join(part), &[image.clone(), edited.clone()]);
    let layouts: [&dyn Fn(&Path); 2] = [&downloaded_again, &extracted_beside];
    for lay_again in layouts {
        let src = TempDir::new().unwrap();
        zip_part(
            &src.path().join(format!("{part}.zip")),
            &[&image, &edited, &json],
        );
        lay_again(src.path());
        let extracted = TakeoutAdapter::new()
            .extract(&[src.path().to_path_buf()])
            .unwrap();
        let entries = extracted.entries.iter();
        let kept = entries.clone().find(|e| e.candidate.members.len() == 2);
        let kept = kept.expect("original and edited");
        assert_eq!(kept.metadata.description.as_deref(), Some("me/2021/a.jpg"));
        assert_eq!(
            entries.count(),
            3,
            "and each copy, for the import to compare"
        );
        assert_eq!(extracted.notes, []);
        let of = |path| kept.candidate.source_paths.contains(path);
        assert_eq!(extracted.same_file.len(), 2);
        for (copy, first) in &extracted.same_file {
            assert!(of(first) && !of(copy), "{copy:?} is a copy of {first:?}");
        }

        // `--force` imports copies, but not one file of the export twice.
        for force_reimport_duplicates in [false, true] {
            let lib = TempDir::new().unwrap();
            let params = Argon2Params {
                mem_kib: 64,
                t_cost: 1,
                p_cost: 1,
            };
            let mut ws = Workspace::create_with_params(lib.path(), b"passphrase", params).unwrap();
            let default = ws.default_album_id();
            ws.create_album_with_id(default, "Imports").unwrap();
            let config = ImportConfig {
                force_reimport_duplicates,
                ..ImportConfig::default()
            };
            let index = SourceMetadataIndex::from_extracted(&extracted);
            let scan = extracted.to_scan_result();
            let foretold = plan_by_reading(&scan, ws.db(), &config, &index).unwrap();
            let planned = plan(&scan, ws.db(), &config).unwrap();
            let cancel = CancellationToken::new();
            let done =
                execute_with_source_metadata(&planned, &mut ws, &config, &index, |_| {}, &cancel)
                    .unwrap();
            assert_eq!(done.imported_count(), 2, "one asset for each file");
            assert_eq!(done.duplicate_count(), 2, "and the others are reported");
            let counts = |c: &PlanCounts| (c.to_import, c.duplicates, c.errors, c.total_size);
            assert_eq!(counts(&done.decided), counts(&foretold.counts));
        }
    }
}

/// The adapter opens no photo, and the import reads each once, though copies share their records and
/// an edited photo takes the time in the original.
#[test]
fn an_export_is_read_once() {
    use capsule_core::crypto::primitives::Argon2Params;

    use crate::import::executor_cancellation::CancellationToken;
    use crate::import::planner::{ImportConfig, plan};
    use crate::import::{SourceMetadataIndex, execute_with_source_metadata};
    use crate::lifecycle::Workspace;

    let src = TempDir::new().unwrap();
    let photos = src.path().join("Takeout/Google Photos");
    let [year, trip] = ["Photos from 2021", "Trip"].map(|folder| photos.join(folder));
    let one = vec![5_u8; 200_000];
    let other = vec![6_u8; 200_000];
    let files = [
        (year.join("a.jpg"), &one),
        (trip.join("a.jpg"), &one),
        (year.join("b.tiff"), &other),
        (year.join("b-edited.tiff"), &other),
    ];
    for (path, bytes) in &files {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    fs::write(trip.join("metadata.json"), r#"{"title":"Trip"}"#).unwrap();
    let extracted = TakeoutAdapter::new()
        .extract(&[src.path().to_path_buf()])
        .unwrap();
    let read = || files.each_ref().map(|(path, _)| faults::bytes_read(path));
    assert_eq!(read(), [0; 4]);

    let lib = TempDir::new().unwrap();
    let params = Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let mut ws = Workspace::create_with_params(lib.path(), b"passphrase", params).unwrap();
    let default = ws.default_album_id();
    ws.create_album_with_id(default, "Imports").unwrap();
    let index = SourceMetadataIndex::from_extracted(&extracted);
    let config = ImportConfig::default();
    let planned = plan(&extracted.to_scan_result(), ws.db(), &config).unwrap();
    let cancel = CancellationToken::new();
    let done =
        execute_with_source_metadata(&planned, &mut ws, &config, &index, |_| {}, &cancel).unwrap();
    assert_eq!((done.imported_count(), done.duplicate_count()), (2, 2));
    assert_eq!(read(), [200_000; 4]);
    let mut tagged = ws.asset_ids();
    tagged.retain(|id| {
        let tags = ws.asset(id).unwrap().sidecar.tags_user.value();
        tags.iter().eq(["Trip"])
    });
    assert_eq!(tagged.len(), 1, "whichever copy was imported has the album");
}

/// A copy that was damaged on the way is not the photo, however late the first other byte is.
#[test]
fn a_copy_that_differs_in_one_late_byte_stays_a_photo_of_its_own() {
    let tmp = TempDir::new().unwrap();
    let (path, _) = photo("2021", "a.jpg");
    let whole = vec![7_u8; 3 << 20];
    let mut damaged = whole.clone();
    *damaged.last_mut().unwrap() = 8;
    let part = |name: &str| {
        tmp.path()
            .join(format!("takeout-20260101T000000Z-001{name}.zip"))
    };
    for (name, bytes) in [
        ("", &whole),
        (" (1)", &damaged),
        (" (2)", &damaged),
        (" (3)", &whole),
    ] {
        zip_part(&part(name), &[&(path.clone(), bytes.clone())]);
    }
    let extracted = TakeoutAdapter::new()
        .extract(&[tmp.path().to_path_buf()])
        .unwrap();
    assert_eq!(extracted.same_file.len(), 3);
    let index = crate::import::SourceMetadataIndex::from_extracted(&extracted);
    let db = crate::db::DatabaseDriver::open_in_memory().unwrap();
    for force_reimport_duplicates in [false, true] {
        let config = crate::import::ImportConfig {
            force_reimport_duplicates,
            ..Default::default()
        };
        let scan = extracted.to_scan_result();
        let counts = crate::import::plan_by_reading(&scan, &db, &config, &index)
            .unwrap()
            .counts;
        let each = (counts.to_import, counts.duplicates);
        assert_eq!(each, (2, 2), "one for each content");
    }
}

/// A photo whose own record is missing takes none that only looks like it.
#[test]
fn a_record_that_only_looks_right_is_reported() {
    let long = "a_name_that_is_long_enough_for_the_archive_to";
    for (file, record, title) in [
        ("photo.jpg", "photo(1).jpg.json", Some("photo(1).jpg")),
        ("photo.jpg", "photo.jpg(1).json", Some("photo.jpg")),
        ("photo(1).jpg", "photo.jpg.json", Some("photo.jpg")),
        ("other.jpg", "photo.jpg.json", Some("other.jpg")),
        // Cut to the same start, and the title or its absence says the rest.
        (
            &format!("{long}_one.jpg"),
            &format!("{long}.json"),
            Some(&format!("{long}_two.jpg")),
        ),
        (&format!("{long}_one.jpg"), &format!("{long}.json"), None),
    ] {
        let tmp = TempDir::new().unwrap();
        let folder = tmp.path().join("Takeout/Google Photos/2021");
        write(&folder.join(file), file.as_bytes());
        let title = title.map_or(String::new(), |title| format!(r#""title":"{title}","#));
        let json = format!(r#"{{{title}"description":"of another"}}"#);
        write(&folder.join(record), json.as_bytes());
        let (captions, notes) = captions(&[tmp.path().to_path_buf()]);
        assert_eq!(captions[file], None, "{file} and {record}");
        assert_eq!(notes.len(), 1, "{file} and {record}");
    }
}

/// An edited copy sorts before its original, and does not take the record from it.
#[test]
fn an_edited_copy_leaves_a_cut_record_to_its_original() {
    let tmp = TempDir::new().unwrap();
    let folder = tmp.path().join("Takeout/Google Photos/2021");
    let long = "a_name_that_is_long_enough_for_the_archive";
    write(&folder.join(format!("{long}.jpg")), b"original");
    write(&folder.join(format!("{long}-edited.jpg")), b"edited");
    let json = format!(r#"{{"title":"{long}_to_cut.jpg","description":"mine"}}"#);
    write(&folder.join(format!("{long}.json")), json.as_bytes());
    let (captions, notes) = captions(&[tmp.path().to_path_buf()]);
    assert_eq!(captions.len(), 1);
    assert_eq!(captions["original"].as_deref(), Some("mine"));
    assert_eq!(notes, []);
}

/// An entry has one record. Whichever file of a stack a second one is of, it is not lost unsaid.
#[test]
fn a_second_record_of_an_entry_is_reported() {
    let tmp = TempDir::new().unwrap();
    let [image, json] = theirs("me", "2021", "a.jpg");
    let [edited, of_edited] = theirs("me", "2021", "a-edited.jpg");
    // The other form of the name, and unreadable: the one that can be read is taken.
    let torn = (json.0.clone(), b"{".to_vec());
    let good = (
        json.0.replace(".json", ".supplemental-metadata.json"),
        json.1,
    );
    tree(tmp.path(), &[image, edited, of_edited, torn, good]);
    let (captions, notes) = captions(&[tmp.path().to_path_buf()]);
    assert_eq!(captions.len(), 1);
    assert_eq!(captions["me/2021/a.jpg"].as_deref(), Some("me/2021/a.jpg"));
    let reported: Vec<_> = notes
        .iter()
        .map(|(path, _)| path.file_name().unwrap())
        .collect();
    assert_eq!(reported, ["a-edited.jpg.json", "a.jpg.json"]);
}

/// The ways an exporter names a photo and its record: the file, the record and the title.
const NAMED: [(&str, &str, &str); 6] = [
    ("IMG_0001.jpg", "IMG_0001.jpg.json", "IMG_0001.jpg"),
    ("IMG_0001(1).jpg", "IMG_0001.jpg(1).json", "IMG_0001.jpg"),
    (
        "image.jpg",
        "image.jpg.supplemental-metadata.json",
        "image.jpg",
    ),
    ("image(1).jpg", "image(1).jpg.suppl.json", "image(1).jpg"),
    (
        "a_name_long_enough_to_be_cut_one.jpg",
        "a_name_long_enough_to_be_cut_o.json",
        "a_name_long_enough_to_be_cut_one.jpg",
    ),
    (
        "a_name_long_enough_to_be_cut_two.jpg",
        "a_name_long_enough_to_be_cut.json",
        "a_name_long_enough_to_be_cut_two.jpg",
    ),
];
const PEOPLE: [&str; 2] = ["anna", "ben"];
const PARTS: usize = 3;

/// One person's export: each file with the part it is in.
type Spread = Vec<(ExportFile, usize)>;

/// How the exports lie on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// `anna/Takeout`, `ben/Takeout`.
    Merged,
    /// The folders of `Google Photos`, each named.
    FoldersNamed,
    /// `takeout-…Z-001.zip`, all in one folder.
    Stamped,
    /// The same, extracted beside each other.
    StampedExtracted,
    /// `anna/Takeout`, `anna/Takeout 2`, `anna/Takeout 3`.
    Unpacked,
    /// ZIPs with names of the user's own.
    Renamed,
    /// The same, extracted beside each other.
    RenamedExtracted,
}

impl Shape {
    const ALL: [Self; 7] = [
        Self::Merged,
        Self::FoldersNamed,
        Self::Stamped,
        Self::StampedExtracted,
        Self::Unpacked,
        Self::Renamed,
        Self::RenamedExtracted,
    ];

    /// Whether the layout says whose each part is, when there is more than one export.
    fn tells_exports_apart(self) -> bool {
        !matches!(self, Self::Renamed | Self::RenamedExtracted)
    }

    /// Lay `exports` out below `root`, and give every path a user could name for them.
    fn lay(self, root: &Path, exports: &[Spread]) -> Vec<PathBuf> {
        let mut sources = BTreeSet::new();
        for (who, files) in exports.iter().enumerate() {
            let person = PEOPLE[who];
            for part in 0..PARTS {
                let of_part = files.iter().filter(|(_, of)| *of == part);
                let of_part: Vec<&ExportFile> = of_part.map(|(file, _)| file).collect();
                let stamped = format!("takeout-2026010{}T000000Z-00{}", who + 1, part + 1);
                let renamed = format!("{person} {part}");
                let into = match self {
                    Self::Merged | Self::FoldersNamed | Self::Unpacked => root.join(person),
                    Self::Stamped => root.join(format!("{stamped}.zip")),
                    Self::Renamed => root.join(format!("{renamed}.zip")),
                    Self::StampedExtracted => root.join(stamped),
                    Self::RenamedExtracted => root.join(renamed),
                };
                if matches!(self, Self::Stamped | Self::Renamed) {
                    zip_part(&into, &of_part);
                    sources.insert(into);
                    continue;
                }
                fs::create_dir_all(&into).unwrap();
                for (path, bytes) in of_part {
                    let path = match (self, part) {
                        (Self::Unpacked, 1..) => {
                            path.replacen("Takeout", &format!("Takeout {}", part + 1), 1)
                        }
                        _ => path.clone(),
                    };
                    write(&into.join(&path), bytes);
                    if self == Self::FoldersNamed {
                        sources.insert(into.join(path).parent().unwrap().to_path_buf());
                    }
                }
                if self != Self::FoldersNamed {
                    sources.insert(into);
                }
            }
        }
        sources.into_iter().collect()
    }
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

    /// Pipeline A3: however one or two exports with same-named photos lie on disk, and whether
    /// they are named one by one or by what holds them, no photo gets the record of another, and
    /// each record is used or reported. Where the layout says what belongs together, each record
    /// whose photo is there is used.
    #[test]
    fn no_photo_gets_the_record_of_another(
        people in 1usize..=PEOPLE.len(),
        chosen in proptest::collection::vec(
            (proptest::bool::weighted(0.8), 0..PARTS, proptest::bool::weighted(0.8), 0..PARTS),
            2 * 4 * NAMED.len(),
        ),
    ) {
        let mut chosen = chosen.into_iter();
        let mut exports: Vec<Spread> = Vec::new();
        let mut photos = BTreeSet::new();
        let mut records = BTreeSet::new();
        for person in &PEOPLE[..people] {
            let mut files = Spread::new();
            // Equal names at two depths, and an album called as the folder around them all.
            for folder in ["Trip", "Trip/Trip", "Photos from 2019", "Takeout"] {
                for (file, record, title) in NAMED {
                    let (with_photo, photo_part, with_record, record_part) =
                        chosen.next().unwrap();
                    let of = format!("{person}/{folder}/{file}");
                    let inside = format!("Takeout/Google Photos/{folder}");
                    // One photo that everybody has, which is what tells unnamed exports apart.
                    if with_photo || (folder, file) == ("Trip", NAMED[0].0) {
                        files.push(((format!("{inside}/{file}"), of.clone().into_bytes()), photo_part));
                        photos.insert(of.clone());
                    }
                    if with_record {
                        let json = format!(r#"{{"title":"{title}","description":"{of}"}}"#);
                        files.push(((format!("{inside}/{record}"), json.into_bytes()), record_part));
                        records.insert(of);
                    }
                }
            }
            exports.push(files);
        }
        for shape in Shape::ALL {
            let tmp = TempDir::new().unwrap();
            let mut sources = shape.lay(tmp.path(), &exports);
            let whole = vec![tmp.path().to_path_buf()];
            sources.reverse();
            for roots in [sources, whole] {
                let (captions, notes) = captions(&roots);
                proptest::prop_assert_eq!(captions.keys().collect::<Vec<_>>(), photos.iter().collect::<Vec<_>>());
                let mut accounted = BTreeSet::new();
                for (photo, caption) in &captions {
                    if let Some(caption) = caption {
                        proptest::prop_assert_eq!(caption, photo, "{:?} {:?}", shape, roots);
                        accounted.insert(caption.clone());
                    }
                }
                if people == 1 || shape.tells_exports_apart() {
                    let both = photos.intersection(&records).cloned().collect::<BTreeSet<_>>();
                    proptest::prop_assert_eq!(&accounted, &both, "{:?} {:?}", shape, roots);
                }
                for (path, note) in &notes {
                    let json = archive::read_bounded(path, 1024).unwrap();
                    let sidecar: TakeoutSidecar = serde_json::from_slice(&json).unwrap();
                    let of = sidecar.description.unwrap();
                    proptest::prop_assert!(accounted.insert(of), "{:?} {:?}", path, note);
                }
                proptest::prop_assert_eq!(&accounted, &records, "{:?} {:?}", shape, roots);
            }
        }
    }
}

// ── What `--exclude` leaves out ──────────────────────────────────────────

fn excluding(pattern: &str, roots: &[PathBuf]) -> ExtractedImport {
    let exclusions = Exclusions::new(&[pattern]).unwrap();
    TakeoutAdapter::new()
        .excluding(exclusions)
        .extract(roots)
        .unwrap()
}

fn primaries(import: &ExtractedImport) -> Vec<&PathBuf> {
    import
        .entries
        .iter()
        .map(SourceEntry::primary_path)
        .collect()
}

/// A video that is left out keeps its record, so the record is not reported as stray and no photo
/// is given it.
#[test]
fn an_excluded_file_is_named_and_its_record_goes_to_no_other() {
    let dir = TempDir::new().unwrap();
    let folder = dir.path().join("Google Photos/Trip");
    write(&folder.join("a.jpg"), b"photo");
    write(&folder.join("a.MOV"), b"video");
    write(
        &folder.join("a.MOV.json"),
        br#"{"title":"a.MOV","description":"clip"}"#,
    );

    let import = excluding("*.mov", &[dir.path().to_path_buf()]);
    assert_eq!(primaries(&import), [&folder.join("a.jpg")]);
    assert_eq!(import.entries[0].metadata.description, None);
    assert_eq!(import.notes, [(folder.join("a.MOV"), ScanNote::Excluded)]);
}

/// A record that is left out is not read.
#[test]
fn an_excluded_record_gives_nothing() {
    let dir = TempDir::new().unwrap();
    let folder = dir.path().join("Google Photos/Trip");
    write(&folder.join("a.jpg"), b"photo");
    let record = folder.join("a.jpg.json");
    write(&record, br#"{"title":"a.jpg","description":"mine"}"#);

    let import = excluding("*.json", &[dir.path().to_path_buf()]);
    assert_eq!(import.entries[0].metadata.description, None);
    assert_eq!(import.notes, [(record, ScanNote::Excluded)]);
}

/// Of a photo that two parts hold, the copy that is not left out is imported, with its record,
/// whichever part comes first.
#[test]
fn an_excluded_copy_never_stands_for_the_one_that_is_kept() {
    let dir = TempDir::new().unwrap();
    let part = |n: u32| dir.path().join(format!("takeout-20240101T000000Z-00{n}"));
    let photo = "Takeout/Google Photos/Trip/a.jpg";
    let record = "Takeout/Google Photos/Trip/a.jpg.json";
    for n in [1, 2] {
        write(&part(n).join(photo), b"photo");
    }
    write(
        &part(1).join(record),
        br#"{"title":"a.jpg","description":"mine"}"#,
    );

    for (excluded, kept) in [(1, 2), (2, 1)] {
        let pattern = format!("*-00{excluded}/**/*.jpg");
        let import = excluding(&pattern, &[dir.path().to_path_buf()]);
        assert_eq!(primaries(&import), [&part(kept).join(photo)]);
        assert_eq!(
            import.entries[0].metadata.description.as_deref(),
            Some("mine")
        );
        assert_eq!(
            import.notes,
            [(part(excluded).join(photo), ScanNote::Excluded)]
        );
    }
}

/// An archive that is left out is not opened, so a damaged one does not stop the run.
#[test]
fn an_excluded_archive_is_not_opened() {
    let dir = TempDir::new().unwrap();
    let photo = dir.path().join("Google Photos/Trip/a.jpg");
    write(&photo, b"photo");
    let archive = dir.path().join("takeout-broken.zip");
    write(&archive, b"not a zip");

    for roots in [
        vec![dir.path().to_path_buf()],
        vec![photo.clone(), archive.clone()],
        vec![dir.path().to_path_buf(), archive.clone()],
    ] {
        let import = excluding("*.zip", &roots);
        assert_eq!(primaries(&import), [&photo]);
        assert_eq!(import.notes, [(archive.clone(), ScanNote::Excluded)]);
    }
}

/// A `.tgz` that is named stops the run, and one that is left out does not.
#[test]
fn an_excluded_tgz_does_not_stop_the_run() {
    let dir = TempDir::new().unwrap();
    let photo = dir.path().join("Google Photos/Trip/a.jpg");
    write(&photo, b"photo");
    for name in ["tk.tgz", "tk.tar.gz"] {
        let archive = dir.path().join(name);
        write(&archive, b"gzipped");
        let import = excluding("*.{tgz,tar.gz}", &[photo.clone(), archive.clone()]);
        assert_eq!(primaries(&import), [&photo]);
        assert_eq!(import.notes, [(archive, ScanNote::Excluded)]);
    }
}

/// A part that is left out stops the run whichever it is, and the error says why it is not there.
/// A copy of the part that is read makes up for it.
#[test]
fn an_excluded_part_stops_the_run_and_the_error_says_so() {
    let tmp = TempDir::new().unwrap();
    let part = |suffix: &str| {
        tmp.path()
            .join(format!("takeout-20260101T000000Z-{suffix}"))
    };
    let roots = [tmp.path().to_path_buf()];
    let refused = |pattern: &str, number: u32| {
        let error = TakeoutAdapter::new()
            .excluding(Exclusions::new(&[pattern]).unwrap())
            .extract(&roots)
            .unwrap_err()
            .to_string();
        let expected = format!("part {number} of takeout-20260101T000000Z was left out");
        assert!(error.contains(&expected), "{pattern}: {error}");
    };
    for (n, file) in [(1, "a.jpg"), (2, "b.jpg"), (3, "c.jpg")] {
        zip_part(&part(&format!("00{n}.zip")), &[&photo("2021", file)]);
    }
    for n in 1..=3 {
        refused(&format!("*-00{n}.zip"), n);
    }
    // None of the export is read, so nothing is missing from it.
    assert_eq!(excluding("*.zip", &roots).entries.len(), 0);

    // The same part extracted, and then that left out too.
    write(&part("002").join("Takeout/Google Photos/x.jpg"), b"x");
    assert_eq!(excluding("*-002.zip", &roots).entries.len(), 3);
    refused("*-002*", 2);
    fs::remove_file(part("002.zip")).unwrap();
    for pattern in [
        "*-002",
        "*-002/",
        "*-002/**",
        "./*-002/*",
        "*-002/?*",
        "*-002/***",
        "*-002/{*,b}",
    ] {
        refused(pattern, 2);
    }
}

/// A name pattern is about the files in an extracted part, not about the part they are in.
#[test]
fn a_name_pattern_leaves_out_files_of_an_extracted_part_and_not_the_part() {
    let tmp = TempDir::new().unwrap();
    let part = |suffix: &str| {
        tmp.path()
            .join(format!("takeout-20260101T000000Z-{suffix}"))
    };
    zip_part(&part("001.zip"), &[&photo("2021", "a.jpg")]);
    let extracted = part("002").join("Takeout/Google Photos");
    write(&extracted.join("b.jpg"), b"b");
    let roots = [tmp.path().to_path_buf()];
    for pattern in ["_*", "?"] {
        assert_eq!(excluding(pattern, &roots).entries.len(), 2, "{pattern}");
    }

    write(&extracted.join("_c.jpg"), b"c");
    let import = excluding("_*", &roots);
    assert_eq!(import.entries.len(), 2);
    assert_eq!(
        import.notes,
        [(extracted.join("_c.jpg"), ScanNote::Excluded)]
    );
}

#[cfg(unix)]
#[test]
fn a_link_to_a_folder_is_reported_and_one_to_a_file_is_imported() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new().unwrap();
    let elsewhere = TempDir::new().unwrap();
    let behind = elsewhere.path().join("behind.jpg");
    write(&behind, b"photo");
    let folder = dir.path().join("Google Photos/Trip");
    fs::create_dir_all(&folder).unwrap();
    symlink(elsewhere.path(), folder.join("link")).unwrap();
    symlink(&behind, folder.join("a.jpg")).unwrap();

    let import = TakeoutAdapter::new()
        .extract(&[dir.path().to_path_buf()])
        .unwrap();
    assert_eq!(primaries(&import), [&folder.join("a.jpg")]);
    assert_eq!(
        import.notes,
        [(folder.join("link"), ScanNote::LinkedFolder)]
    );
}

/// The files of `import` that are not to be imported, by name.
fn unread(import: &ExtractedImport) -> BTreeSet<String> {
    let names = import.unread.keys().map(|path| file_name_lower(path));
    names.collect()
}

/// Pipeline S10: a photo is not imported without what its record says because that could not be read,
/// also where the name of the record was cut short, or its album has no title. The next run reads all.
#[test]
fn a_photo_whose_record_does_not_read_is_not_imported() {
    let tmp = TempDir::new().unwrap();
    build_takeout_fixture(tmp.path());
    let extract = || {
        let roots = [tmp.path().to_path_buf()];
        TakeoutAdapter::new().extract(&roots).unwrap()
    };
    let photos = tmp.path().join("Takeout/Google Photos");
    let long = "this_is_a_very_long_photo_name_1234567890.jpg";
    let cases: [(&str, &[&str]); 5] = [
        ("Vacation/beach.jpg.json", &["beach.jpg"]),
        ("Vacation/beach.jpg(1).json", &["beach(1).jpg"]),
        ("Vacation/edit.jpg.json", &["edit.jpg"]),
        (
            "Photos from 2021/this_is_a_very_long_photo_name_12345.json",
            &[long],
        ),
        (
            "Vacation/metadata.json",
            &["beach.jpg", "beach(1).jpg", "edit.jpg", "edit-edited.jpg"],
        ),
    ];
    for (record, held) in cases {
        let path = photos.join(record);
        faults::fail(&path, Op::Read, 4);
        let import = extract();
        let held: BTreeSet<String> = held.iter().map(|&name| name.to_owned()).collect();
        assert_eq!(unread(&import), held, "{record}");
        assert_eq!(import.to_scan_result().unread, import.unread);
        assert!(import.notes.iter().any(|(noted, _)| *noted == path));
        // The rest is as it was, and each file is still a candidate.
        assert_eq!(import.entries.len(), extract().entries.len());
        assert!(extract().unread.is_empty(), "{record}");
    }

    // A record that reads and is damaged says nothing, and its photo is imported.
    fs::write(photos.join("Vacation/beach.jpg.json"), b"{").unwrap();
    assert!(extract().unread.is_empty());
}

/// Two records of one photo are compared, and one that two folders hold shows whether they are of one
/// export. A failed read is no answer to either.
#[test]
fn files_that_cannot_be_compared_are_not_taken_for_different_ones() {
    let tmp = TempDir::new().unwrap();
    let folder = "Takeout/Google Photos/Trip";
    let json = br#"{"title":"b.jpg","description":"mine"}"#;
    write(&tmp.path().join(folder).join("b(1).jpg"), b"photo");
    for record in ["b(1).jpg.json", "b.jpg(1).json"] {
        write(&tmp.path().join(folder).join(record), json);
    }
    let roots = [tmp.path().to_path_buf()];
    let extract = || TakeoutAdapter::new().extract(&roots);
    assert!(extract().unwrap().unread.is_empty());
    // The record is read once whole, and then to be compared.
    let compared = tmp.path().join(folder).join("b.jpg(1).json");
    faults::fail_after(&compared, Op::Open, 1, 4);
    assert_eq!(
        unread(&extract().unwrap()),
        BTreeSet::from(["b(1).jpg".to_owned()])
    );

    let parts = TempDir::new().unwrap();
    for part in ["one", "two"] {
        write(&parts.path().join(part).join(folder).join("a.jpg"), b"same");
    }
    let shared = parts.path().join("two").join(folder).join("a.jpg");
    let roots = [parts.path().to_path_buf()];
    faults::fail(&shared, Op::Open, 4);
    let refused = TakeoutAdapter::new().extract(&roots);
    assert!(
        matches!(&refused, Err(AdapterError::NotCompared { other, .. }) if other.contains("two")),
        "{refused:?}"
    );
    assert!(TakeoutAdapter::new().extract(&roots).is_ok());
    // One that never reads can be left out.
    faults::fail(&shared, Op::Open, u32::MAX);
    let import = excluding("two", &roots);
    assert_eq!(import.entries.len(), 1);
}
