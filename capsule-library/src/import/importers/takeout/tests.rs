use std::fs;

use jiff::civil;
use tempfile::TempDir;

use super::*;

// ── Fold precedence: one assertion per metadata-mapping rule ─────────────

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
fn dup_counter_normalizes_media_and_sidecar_to_one_key() {
    let media = media_key_from_name("photo(1).jpg");
    let (json, _) = parse_sidecar_target("photo.jpg(1).json").unwrap();
    assert_eq!(media, json);
    assert_eq!(media.dup, 1);
    // The un-suffixed original must NOT collide with the duplicate's key.
    assert_ne!(media, media_key_from_name("photo.jpg"));
}

#[test]
fn supplemental_metadata_suffix_targets_the_media() {
    let (key, _) = parse_sidecar_target("photo.jpg.supplemental-metadata.json").unwrap();
    assert_eq!(key, media_key_from_name("photo.jpg"));
    // Truncated supplemental tail resolves the same.
    let (trunc, _) = parse_sidecar_target("photo.jpg.supplemental-met.json").unwrap();
    assert_eq!(trunc, media_key_from_name("photo.jpg"));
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

    // Truncated filename: sidecar name truncated, no `title` — only the prefix fallback pairs it.
    write(
        &y.join("this_is_a_very_long_photo_name_1234567.jpg"),
        b"long-bytes",
    );
    write(
        &y.join("this_is_a_very_long_photo_name_12345.json"),
        br#"{"description":"Truncated sidecar","photoTakenTime":{"timestamp":"1622700000"}}"#,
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

    // Row: truncated-filename pairing (no `title`, prefix fallback only).
    let long = meta(
        &ex,
        tmp.path(),
        "this_is_a_very_long_photo_name_1234567.jpg",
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

    // Re-run over the same fixture: the deterministic planner now skips completed work — the
    // adapter re-derives the same candidates and every primary hashes to an existing asset.
    let ex2 = adapter.extract(&[src.path().to_path_buf()]).unwrap();
    let plan2 = plan(&ex2.to_scan_result(), ws.db(), &config).unwrap();
    assert_eq!(plan2.counts.to_import, 0, "re-run imports nothing new");
    assert_eq!(
        plan2.counts.duplicates, imported,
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
            let (_, json) = record(folder, "other.jpg", "");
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
