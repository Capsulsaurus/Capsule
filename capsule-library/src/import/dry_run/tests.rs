use std::fs;

use capsule_core::crypto::primitives::Argon2Params;
use tempfile::TempDir;

use super::*;
use crate::import::{
    CancellationToken, DamagedFile, ImportConfig, SourceAdapter as _, TakeoutAdapter,
    execute_with_source_metadata, plan, plan_by_reading, scan_paths,
};
use crate::lifecycle::{DerivativeStatus, Workspace};
use crate::progress::Progress;

fn library(root: &std::path::Path) -> Workspace {
    let kdf = Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let mut ws = Workspace::create_with_params(root, b"passphrase", kdf).unwrap();
    let default = ws.default_album_id();
    ws.create_album_with_id(default, "Imports").unwrap();
    ws
}

/// One word for what became of a file, or would.
fn word(outcome: &ImportOutcome) -> &'static str {
    match outcome {
        ImportOutcome::Imported {
            derivatives: DerivativeStatus::DeferredNoCodec,
            ..
        } => "imported, previews deferred",
        ImportOutcome::Imported { .. } => "imported",
        ImportOutcome::DuplicateSkipped { .. } | ImportOutcome::CopySkipped { .. } => "duplicate",
        ImportOutcome::CorruptUnreadable(_) => "unreadable",
        ImportOutcome::Empty(why) if why.is_beside() => "beside an empty file",
        ImportOutcome::Empty(_) => "empty",
        ImportOutcome::Damaged(DamagedFile::Itself(_)) => "damaged",
        ImportOutcome::Damaged(DamagedFile::Beside(_)) => "beside a damaged file",
        other => panic!("{other:?}"),
    }
}

/// Stacks, copies within the run, a member that vanished before it was read, and formats with and
/// without a codec: the forecast names every file the import names, with the same end.
#[test]
fn the_forecast_is_what_the_import_then_does() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let heic = b"\0\0\0\x18ftypheic\0\0\0\0heicmif1\0\0\0\x0Cmeta\0\0\0\0";
    for (name, bytes) in [
        ("pair.ARW", &b"raw"[..]),
        ("pair.JPG", b"jpeg"),
        ("pair.xmp", b"<x/>"),
        ("again.jpg", b"jpeg"),
        ("half.CR3", b"half raw"),
        ("half.jpg", b"half jpeg"),
        ("phone.heic", heic),
        ("clip.mp4", b"video"),
        ("notes.txt", b"text"),
        ("empty", b""),
        ("cut.heic", b""),
        ("cut.mp4", b""),
        ("blank.jpg", &[0; 5000]),
        ("alone.jpg", b""),
        ("alone.xmp", b"<alone/>"),
        ("raw left.jpg", b""),
        ("raw left.arw", b"the raw"),
        ("torn.mp4", b"\0\0\0\x10ftypisom\0\0\0\0\0\0\0\x63mdat"),
        ("torn.xmp", b"<torn/>"),
    ] {
        fs::write(src.path().join(name), bytes).unwrap();
    }
    let mut ws = library(lib.path());
    let scan = scan_paths(&[src.path().to_path_buf()]).unwrap();
    let member = scan
        .candidates
        .iter()
        .find(|c| c.primary_path().ends_with("half.jpg"))
        .and_then(|c| c.source_paths.iter().find(|p| *p != c.primary_path()));
    fs::remove_file(member.unwrap()).unwrap();
    let config = ImportConfig::default();
    let plan = plan(&scan, ws.db(), &config).unwrap();
    let source = SourceMetadataIndex::empty();

    let decided = plan_by_reading(&scan, ws.db(), &config, &source).unwrap();
    let forecast = foresee(&decided, &source, &Progress::default()).unwrap();
    let mut dates_foreseen: Vec<(PathBuf, Option<CaptureSource>)> = forecast
        .iter()
        .filter_map(|(path, file)| match file {
            FileForecast::Import { capture_source, .. } => Some((path.clone(), *capture_source)),
            FileForecast::Skip(_) => None,
        })
        .collect();
    let mut foreseen: Vec<(PathBuf, &str)> = forecast
        .into_iter()
        .map(|(path, file)| match file {
            FileForecast::Import {
                previews_deferred: true,
                ..
            } => (path, "imported, previews deferred"),
            FileForecast::Import { .. } => (path, "imported"),
            FileForecast::Skip(outcome) => (path, word(&outcome)),
        })
        .collect();
    let cancel = CancellationToken::new();
    let summary =
        execute_with_source_metadata(&plan, &mut ws, &config, &source, |_| {}, &cancel).unwrap();
    let mut done: Vec<(PathBuf, &str)> = summary
        .outcomes
        .iter()
        .map(|(path, outcome)| (path.clone(), word(outcome)))
        .collect();
    let mut dates: Vec<(PathBuf, Option<CaptureSource>)> = summary
        .outcomes
        .iter()
        .filter_map(|(path, outcome)| match outcome {
            ImportOutcome::Imported { capture_source, .. } => Some((path.clone(), *capture_source)),
            _ => None,
        })
        .collect();
    dates_foreseen.sort_by(|a, b| a.0.cmp(&b.0));
    dates.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(dates_foreseen, dates);
    for (path, source) in &dates {
        // The date of a file attached to a photo dates no photo.
        let attached = path.ends_with("pair.xmp");
        let expected = (!attached).then_some(CaptureSource::Filesystem);
        assert_eq!(*source, expected, "{}", path.display());
    }
    assert!(dates.iter().any(|(path, _)| path.ends_with("pair.xmp")));
    foreseen.sort();
    done.sort();
    assert_eq!(foreseen, done);
    for wanted in [
        "imported, previews deferred",
        "imported",
        "duplicate",
        "unreadable",
        "empty",
        "beside an empty file",
        "damaged",
        "beside a damaged file",
    ] {
        assert!(done.iter().any(|(_, was)| *was == wanted), "no {wanted}");
    }
    let empty = done.iter().filter(|(_, was)| *was == "empty");
    assert_eq!(empty.count(), 6);
}

/// Pipeline S11 in the forecast: a file that cannot be read is one file, and a source that went
/// away ends it.
#[test]
fn a_forecast_ends_when_its_source_is_gone() {
    use crate::import::steady::faults::{Op, fail, lose};

    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    // A video, because the plan learns all there is of a photo.
    let photo = src.path().join("clip.mp4");
    fs::write(&photo, b"video").unwrap();
    let ws = library(lib.path());
    let scan = scan_paths(&[src.path().to_path_buf()]).unwrap();
    let source = SourceMetadataIndex::empty();
    let plan = plan_by_reading(&scan, ws.db(), &ImportConfig::default(), &source).unwrap();

    fail(&photo, Op::Open, 4);
    let foreseen = foresee(&plan, &source, &Progress::default()).unwrap();
    let unreadable = ImportOutcome::CorruptUnreadable(String::new());
    assert!(
        matches!(&foreseen[..], [(path, FileForecast::Skip(outcome))]
            if *path == photo && word(outcome) == word(&unreadable)),
        "{foreseen:?}"
    );

    lose(src.path(), &photo, Op::Open, 0);
    let gone = foresee(&plan, &source, &Progress::default()).unwrap_err();
    assert_eq!(gone, SourceGone(src.path().to_path_buf(), Some(photo)));
}

/// Pipeline P7: a dry run reads each file whole once. On top of that come the index of a video, which is
/// read to pair it and to date it, and the first MiB of a still where there are clips to pair it with.
#[test]
fn a_dry_run_reads_each_photo_whole_once() {
    use capsule_core::exif::live_photo::fixtures::{iphone_heic, iphone_mov};
    use capsule_core::media::video::fixtures::mov_recorded;

    use crate::import::enrichment::archive_tests::contested_jpeg;
    use crate::import::steady::faults::bytes_read;

    const LONG: usize = 3 << 20;
    let boxed = |kind: &[u8; 4]| {
        let size = u32::try_from(LONG).unwrap();
        let mut bytes = [&size.to_be_bytes()[..], kind].concat();
        bytes.resize(LONG, 1);
        bytes
    };
    // A scan as long as that, and the end.
    let scan = [&[0xFF, 0xDA, 0, 2][..], &vec![1; LONG], &[0xFF, 0xD9]].concat();
    let dated = contested_jpeg();
    let (start, _) = dated.split_at(dated.len() - 2);
    // One directory with an `Orientation`.
    let mut tiff = b"II\x2A\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x01\0\0\0\0\0\0\0".to_vec();
    tiff.resize(LONG, 1);
    let id = "2B9A1C4E-6F0D-4C52-9E1B-0A7D3C5E8F11";
    let stills = [
        ("exif.jpg", [start, &scan].concat()),
        ("plain.jpg", [&[0xFF, 0xD8][..], &scan].concat()),
        ("photo.heic", [iphone_heic(id), boxed(b"mdat")].concat()),
        ("raw.dng", tiff),
    ];
    let clip = [mov_recorded(3_729_215_167, None), boxed(b"mdat")].concat();
    let live = [iphone_mov(id), boxed(b"free")].concat();

    for with_live_photo in [false, true] {
        let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let write = |name: &str, bytes: &[u8]| fs::write(src.path().join(name), bytes).unwrap();
        for (name, bytes) in &stills {
            write(name, bytes);
        }
        write("clip.mov", &clip);
        if with_live_photo {
            write("live.mov", &live);
        }
        let ws = library(lib.path());
        let scan = scan_paths(&[src.path().to_path_buf()]).unwrap();
        let source = SourceMetadataIndex::empty();
        let plan = plan_by_reading(&scan, ws.db(), &ImportConfig::default(), &source).unwrap();
        let forecast = foresee(&plan, &source, &Progress::default()).unwrap();

        let more = |name: &str, bytes: &[u8]| {
            bytes_read(&src.path().join(name)).checked_sub(bytes.len() as u64)
        };
        for (name, bytes) in &stills {
            let most = u64::from(with_live_photo) << 20;
            let is_most = more(name, bytes).is_some_and(|more| more <= most);
            assert!(is_most, "{name}: {:?}", more(name, bytes));
        }
        let index = more("clip.mov", &clip).unwrap();
        assert!((1..64 << 10).contains(&index), "{index}");
        let dated_by = |name: &str| {
            let (_, file) = forecast
                .iter()
                .find(|(path, _)| path.ends_with(name))
                .unwrap();
            match file {
                FileForecast::Import { capture_source, .. } => *capture_source,
                FileForecast::Skip(outcome) => panic!("{name}: {outcome:?}"),
            }
        };
        assert_eq!(dated_by("exif.jpg"), Some(CaptureSource::Embedded));
        assert_eq!(dated_by("plain.jpg"), Some(CaptureSource::Filesystem));
        assert_eq!(dated_by("clip.mov"), Some(CaptureSource::Container));
    }
}

/// Each file of the export `src` that would be imported, by name, and what would date it.
fn dated_files(src: &std::path::Path) -> Vec<(String, CaptureSource)> {
    let lib = TempDir::new().unwrap();
    let ws = library(lib.path());
    let extracted = TakeoutAdapter::new().extract(&[src.to_path_buf()]).unwrap();
    let source = SourceMetadataIndex::from_extracted(&extracted);
    let scan = extracted.to_scan_result();
    let plan = plan_by_reading(&scan, ws.db(), &ImportConfig::default(), &source).unwrap();
    foresee(&plan, &source, &Progress::default())
        .unwrap()
        .into_iter()
        .filter_map(|(path, file)| match file {
            FileForecast::Import { capture_source, .. } => Some((
                path.file_name()?.to_string_lossy().into_owned(),
                capture_source?,
            )),
            FileForecast::Skip(_) => None,
        })
        .collect()
}

/// An edited file without EXIF or a record is dated by the original it is stacked with, as the import
/// dates it, and one whose original has no date is dated by its file.
#[test]
fn the_date_in_an_original_is_one_for_its_edited_file() {
    use crate::import::enrichment::archive_tests::contested_jpeg;

    let src = TempDir::new().unwrap();
    let folder = src.path().join("Google Photos/A");
    fs::create_dir_all(&folder).unwrap();
    for (name, bytes) in [
        ("dated.jpg", &contested_jpeg()[..]),
        ("dated-edited.jpg", b"the edit of it"),
        ("undated.jpg", b"another"),
        ("undated-edited.jpg", b"the edit of the other"),
    ] {
        fs::write(folder.join(name), bytes).unwrap();
    }
    let mut dated = dated_files(src.path());
    dated.sort_by(|a, b| a.0.cmp(&b.0));
    let named = |(name, source): (&str, CaptureSource)| (name.to_owned(), source);
    let expected = [
        ("dated-edited.jpg", CaptureSource::Embedded),
        ("dated.jpg", CaptureSource::Embedded),
        ("undated-edited.jpg", CaptureSource::Filesystem),
        ("undated.jpg", CaptureSource::Filesystem),
    ];
    assert_eq!(dated, expected.map(named));
}

/// A photo without EXIF is dated by the exporter's record, its own or that of its copy.
#[test]
fn a_date_of_the_exporter_is_a_date() {
    let src = TempDir::new().unwrap();
    let folder = |name: &str| src.path().join("Google Photos").join(name);
    for name in ["A", "B"] {
        fs::create_dir_all(folder(name)).unwrap();
        fs::write(folder(name).join("same.jpg"), b"one photo").unwrap();
    }
    fs::write(folder("A").join("undated.jpg"), b"another").unwrap();
    let record = br#"{"title":"same.jpg","photoTakenTime":{"timestamp":"1000000000"}}"#;
    fs::write(folder("B").join("same.jpg.json"), record).unwrap();

    let dated = dated_files(src.path());
    assert_eq!(dated.len(), 2);
    assert!(dated.contains(&("same.jpg".to_owned(), CaptureSource::Exporter)));
    assert!(dated.contains(&("undated.jpg".to_owned(), CaptureSource::Filesystem)));
}

/// A video is dated by the clock of its camera, then by the exporter's record, then by its container
/// and last by its file, in the forecast as in the import. An edited one takes the time of the
/// original it is stacked with, that of its container too: its own can be when it was edited.
#[test]
fn a_video_is_dated_by_the_first_of_its_times() {
    use capsule_core::media::video::fixtures::{avi_recorded, mov_recorded};

    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let folder = src.path().join("Google Photos/A");
    fs::create_dir_all(&folder).unwrap();
    // 2022-03-04T05:06:07Z in the header, and the evening before on the clock.
    let (made, clock) = (3_729_215_167, "2022-03-03T21:06:07-0800");
    let record = br#"{"photoTakenTime":{"timestamp":"1000000000"}}"#;
    let recorded_as = "2001-09-09T01:46:40Z";
    for (name, bytes) in [
        ("a.mov", &mov_recorded(made, Some(clock))[..]),
        ("a.mov.json", record),
        ("a-edited.mov", &mov_recorded(made + 60, None)),
        ("b.mov", &mov_recorded(made + 1, None)),
        ("b.mov.json", record),
        ("c.mov", &mov_recorded(made + 2, None)),
        ("c-edited.mov", &mov_recorded(made + 90, None)),
        ("d.avi", &avi_recorded("Fri Mar 04 05:06:07 2022\n")),
        ("d-edited.avi", b"says nothing"),
        ("f.mov", &mov_recorded(made + 3, None)),
        ("f-edited.mov", &mov_recorded(made + 95, Some(clock))),
        ("e.mov", &mov_recorded(0, None)),
    ] {
        fs::write(folder.join(name), bytes).unwrap();
    }

    let mut ws = library(lib.path());
    let extracted = TakeoutAdapter::new()
        .extract(&[src.path().to_path_buf()])
        .unwrap();
    let source = SourceMetadataIndex::from_extracted(&extracted);
    let scan = extracted.to_scan_result();
    let config = ImportConfig::default();
    let plan = plan_by_reading(&scan, ws.db(), &config, &source).unwrap();
    let forecast = foresee(&plan, &source, &Progress::default()).unwrap();
    let cancel = CancellationToken::new();
    let summary =
        execute_with_source_metadata(&plan, &mut ws, &config, &source, |_| {}, &cancel).unwrap();

    let embedded = CaptureSource::Embedded;
    for (name, dated_by, time) in [
        ("a.mov", embedded, Some("2022-03-03T21:06:07-08:00")),
        ("a-edited.mov", embedded, Some("2022-03-03T21:06:07-08:00")),
        ("b.mov", CaptureSource::Exporter, Some(recorded_as)),
        (
            "c.mov",
            CaptureSource::Container,
            Some("2022-03-04T05:06:09Z"),
        ),
        (
            "c-edited.mov",
            CaptureSource::Container,
            Some("2022-03-04T05:06:09Z"),
        ),
        (
            "d.avi",
            CaptureSource::Container,
            Some("2022-03-04T05:06:07"),
        ),
        (
            "d-edited.avi",
            CaptureSource::Container,
            Some("2022-03-04T05:06:07"),
        ),
        ("f-edited.mov", embedded, Some("2022-03-03T21:06:07-08:00")),
        ("e.mov", CaptureSource::Filesystem, None),
    ] {
        let path = folder.join(name);
        let foreseen = forecast.iter().find(|(at, _)| *at == path);
        assert!(
            matches!(foreseen, Some((_, FileForecast::Import { capture_source, .. }))
                if *capture_source == Some(dated_by)),
            "{name}: {foreseen:?}"
        );
        let outcome = summary.outcomes.iter().find(|(at, _)| *at == path);
        let Some((_, ImportOutcome::Imported { asset_id, .. })) = outcome else {
            panic!("{name}: {outcome:?}");
        };
        let sidecar = &ws.asset(asset_id).unwrap().sidecar;
        assert_eq!(sidecar.capture_source, Some(dated_by), "{name}");
        if let Some(time) = time {
            assert_eq!(sidecar.capture_timestamp, time, "{name}");
        }
    }
}

/// The container of a video goes before the date in an exporter's record that only stands in for a
/// time, in the forecast as in the import, and after one that does not.
#[test]
fn the_container_of_a_video_goes_before_a_stand_in_of_its_record() {
    use capsule_core::domain::CaptureTime;
    use capsule_core::media::video::fixtures::mov_recorded;

    use crate::exif::ResolvedCapture;
    use crate::import::ExtractedMetadata;

    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let record = ResolvedCapture::outside(jiff::Timestamp::from_second(1_000_000_000).unwrap());
    let (file, clock) = (CaptureSource::Filesystem, CaptureSource::ImportClock);
    let cases = [
        ("a.mov", 3_729_215_167, Some(file), CaptureSource::Container),
        (
            "b.mov",
            3_729_215_168,
            Some(clock),
            CaptureSource::Container,
        ),
        ("c.mov", 3_729_215_169, None, CaptureSource::Exporter),
        // A header at zero is no time, so the record's stays.
        ("d.mov", 0, Some(clock), clock),
    ];
    let mut records = std::collections::BTreeMap::new();
    for (name, made, stand_in, _) in cases {
        let path = src.path().join(name);
        fs::write(&path, mov_recorded(made, None)).unwrap();
        let metadata = ExtractedMetadata {
            taken_time: Some(record.clone()),
            taken_time_stand_in: stand_in,
            ..ExtractedMetadata::default()
        };
        records.insert(path, metadata);
    }
    let source = SourceMetadataIndex::from_records(records);
    let mut ws = library(lib.path());
    let scan = scan_paths(&[src.path().to_path_buf()]).unwrap();
    let config = ImportConfig::default();
    let plan = plan_by_reading(&scan, ws.db(), &config, &source).unwrap();
    let forecast = foresee(&plan, &source, &Progress::default()).unwrap();
    let cancel = CancellationToken::new();
    let summary =
        execute_with_source_metadata(&plan, &mut ws, &config, &source, |_| {}, &cancel).unwrap();

    for (name, _, _, dated_by) in cases {
        let path = src.path().join(name);
        let foreseen = forecast.iter().find(|(at, _)| *at == path);
        assert!(
            matches!(foreseen, Some((_, FileForecast::Import { capture_source, .. }))
                if *capture_source == Some(dated_by)),
            "{name}: {foreseen:?}"
        );
        let outcome = summary.outcomes.iter().find(|(at, _)| *at == path);
        let Some((_, ImportOutcome::Imported { asset_id, .. })) = outcome else {
            panic!("{name}: {outcome:?}");
        };
        let sidecar = &ws.asset(asset_id).unwrap().sidecar;
        assert_eq!(sidecar.capture_source, Some(dated_by), "{name}");
        let of_the_record = sidecar.capture_timestamp.parse::<CaptureTime>() == Ok(record.time);
        assert_eq!(
            of_the_record,
            dated_by != CaptureSource::Container,
            "{name}"
        );
    }
}

/// A file whose own date cannot be true is dated by its copy, in the forecast as in the import.
#[test]
fn a_file_without_a_date_is_forecast_by_that_of_its_copy() {
    use std::io::Write as _;

    let src = TempDir::new().unwrap();
    let path = src.path().join("takeout-20260101T000000Z-001.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    // Only an archive gives a file no date of creation. The newest comes first in the plan.
    for (album, year) in [("A", 2100), ("B", 2019)] {
        let written = zip::DateTime::from_date_and_time(year, 3, 4, 5, 6, 8).unwrap();
        let options = zip::write::SimpleFileOptions::default().last_modified_time(written);
        let name = format!("Takeout/Google Photos/{album}/same.jpg");
        zip.start_file(name, options).unwrap();
        zip.write_all(b"one photo").unwrap();
    }
    zip.finish().unwrap();

    let extracted = TakeoutAdapter::new().extract(&[path]).unwrap();
    let source = SourceMetadataIndex::from_extracted(&extracted);
    let scan = extracted.to_scan_result();
    let (lib, config) = (TempDir::new().unwrap(), ImportConfig::default());
    let mut ws = library(lib.path());
    let decided = plan_by_reading(&scan, ws.db(), &config, &source).unwrap();
    let forecast = foresee(&decided, &source, &Progress::default()).unwrap();
    let foreseen: Vec<_> = forecast
        .iter()
        .filter_map(|(path, file)| match file {
            FileForecast::Import { capture_source, .. } => Some((path, *capture_source)),
            FileForecast::Skip(_) => None,
        })
        .collect();
    let [(first, Some(CaptureSource::Filesystem))] = foreseen[..] else {
        panic!("{forecast:?}");
    };
    assert!(first.ends_with("A/same.jpg"), "the one without a date");

    let planned = plan(&scan, ws.db(), &config).unwrap();
    let token = CancellationToken::new();
    let summary =
        execute_with_source_metadata(&planned, &mut ws, &config, &source, |_| {}, &token).unwrap();
    assert_eq!(summary.dated_by(CaptureSource::Filesystem), 1);
    let sidecar = &ws.asset(&ws.asset_ids()[0]).unwrap().sidecar;
    assert_eq!(sidecar.capture_timestamp, "2019-03-04T05:06:08");
}

/// Pipeline S10: a file whose identifier the scan could not read is not foretold as imported, although
/// it reads again, as the import does not take it either.
#[test]
fn a_file_the_scan_could_not_read_is_foretold_as_unreadable() {
    use capsule_core::exif::live_photo::fixtures::{iphone_heic, iphone_mov};

    use crate::import::steady::faults::{Op, fail};

    let id = "2B9A1C4E-6F0D-4C52-9E1B-0A7D3C5E8F11";
    for (lost, wanted) in [
        ("a.mov", ["unreadable", "unreadable"]),
        ("a.heic", ["unreadable", "unreadable"]),
    ] {
        let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        fs::write(src.path().join("a.heic"), iphone_heic(id)).unwrap();
        fs::write(src.path().join("a.mov"), iphone_mov(id)).unwrap();
        let mut ws = library(lib.path());
        fail(&src.path().join(lost), Op::Open, 4);
        let scan = scan_paths(&[src.path().to_path_buf()]).unwrap();
        let config = ImportConfig::default();
        let source = SourceMetadataIndex::empty();

        let decided = plan_by_reading(&scan, ws.db(), &config, &source).unwrap();
        let mut foretold = foresee(&decided, &source, &Progress::default()).unwrap();
        foretold.sort_by(|a, b| a.0.cmp(&b.0));
        let words = foretold.iter().map(|(_, file)| match file {
            FileForecast::Import { .. } => "imported",
            FileForecast::Skip(outcome) => word(outcome),
        });
        assert_eq!(words.collect::<Vec<_>>(), wanted, "{lost}");

        let plan = plan(&scan, ws.db(), &config).unwrap();
        let cancel = CancellationToken::new();
        let summary =
            execute_with_source_metadata(&plan, &mut ws, &config, &source, |_| {}, &cancel);
        let mut done = summary.unwrap().outcomes;
        done.sort_by(|a, b| a.0.cmp(&b.0));
        // One "imported, previews deferred" is an import here.
        let done = done.iter().map(|(_, outcome)| word(outcome));
        let done = done.map(|word| word.split(',').next().unwrap());
        assert_eq!(done.collect::<Vec<_>>(), wanted, "{lost}");
    }
}

/// Pipeline S10: while the record of a photo does not read, a copy without a record waits too, in either
/// drive mode. It would be imported without the date of the record, and the photo skipped as its
/// duplicate ever after.
#[test]
fn the_copies_of_a_photo_that_waits_wait_with_it() {
    use std::time::{Duration, SystemTime};

    use crate::import::steady::faults::{Op, fail};
    use crate::import::streaming::StreamedState;
    use crate::import::streaming::tests::stream_plan;

    // An export is not relocated.
    for streams in [false, true] {
        // The newest is first in the plan: the photo, and then its copy.
        for ages in [[1, 2, 3], [2, 1, 3]] {
            let case = format!("streams: {streams}, {ages:?}");
            let dir = TempDir::new().unwrap();
            let src = dir.path().join("Google Photos");
            let photo = src.join("A/photo.jpg");
            let copy = src.join("B/copy.jpg");
            let other = src.join("B/other.jpg");
            let bytes: [&[u8]; 3] = [b"one photo", b"one photo", b"different"];
            for ((path, bytes), age) in [&photo, &copy, &other].into_iter().zip(bytes).zip(ages) {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, bytes).unwrap();
                let file = fs::File::options().write(true).open(path).unwrap();
                let at = Duration::from_secs(1_600_000_000 - age * 3600);
                file.set_modified(SystemTime::UNIX_EPOCH + at).unwrap();
            }
            let record = src.join("A/photo.jpg.json");
            let json = br#"{"title":"photo.jpg","photoTakenTime":{"timestamp":"1000000000"}}"#;
            fs::write(&record, json).unwrap();
            let lib = dir.path().join("library");
            let mut ws = library(&lib);
            let config = ImportConfig::default();
            // What was foretold to be imported, how many assets the import then made, how many files it
            // did not take, and what dates the library.
            let mut run = || {
                let extracted = TakeoutAdapter::new()
                    .extract(std::slice::from_ref(&src))
                    .unwrap();
                let source = SourceMetadataIndex::from_extracted(&extracted);
                let scan = extracted.to_scan_result();
                let decided = plan_by_reading(&scan, ws.db(), &config, &source).unwrap();
                let mut foretold = Vec::new();
                for (path, file) in foresee(&decided, &source, &Progress::default()).unwrap() {
                    match file {
                        FileForecast::Import { .. } => foretold.push(path),
                        FileForecast::Skip(ImportOutcome::CorruptUnreadable(why))
                            if path != record =>
                        {
                            assert!(why.contains("photo.jpg.json"), "{case}: {why}");
                            assert!(why.contains("--exclude"), "{case}: {why}");
                        }
                        FileForecast::Skip(_) => {}
                    }
                }
                let plan = plan(&scan, ws.db(), &config).unwrap();
                let before = ws.asset_ids().len();
                let failed = if streams {
                    let report = stream_plan(&plan, &source, &mut ws, |_| {});
                    let states = report.outcomes.iter().map(|outcome| &outcome.state);
                    states
                        .filter(|state| matches!(state, StreamedState::ImportFailed(_)))
                        .count()
                } else {
                    let cancel = CancellationToken::new();
                    let summary = execute_with_source_metadata(
                        &plan,
                        &mut ws,
                        &config,
                        &source,
                        |_| {},
                        &cancel,
                    )
                    .unwrap();
                    let outcomes = summary.outcomes.iter().filter(|(path, _)| *path != record);
                    outcomes
                        .filter(|(_, outcome)| word(outcome) == "unreadable")
                        .count()
                };
                let dates = ws.asset_ids().into_iter().map(|id| {
                    let asset = ws.asset(&id).unwrap();
                    asset.sidecar.capture_source.unwrap()
                });
                let dates: Vec<_> = dates.collect();
                (foretold, (dates.len() - before, failed), dates)
            };

            fail(&record, Op::Read, 4);
            let (foretold, made, _) = run();
            assert_eq!(foretold, std::slice::from_ref(&other), "{case}");
            assert_eq!(made, (1, 2), "{case}");
            assert!(photo.is_file() && copy.is_file(), "{case}");

            let (foretold, made, dates) = run();
            assert_eq!((foretold.len(), made), (1, (1, 0)), "{case}");
            assert!(dates.contains(&CaptureSource::Exporter), "{case}");

            // What the library holds is a duplicate, whatever waits.
            fail(&record, Op::Read, 4);
            let (foretold, made, _) = run();
            assert_eq!((foretold.len(), made), (0, (0, 1)), "{case}");
        }
    }
}
