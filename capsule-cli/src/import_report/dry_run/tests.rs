use capsule_library::import::ImportOutcome;

use super::*;

fn would_import(
    path: &str,
    bytes: u64,
    source: CaptureSource,
    deferred: bool,
) -> (PathBuf, FileForecast) {
    let file = FileForecast::Import {
        bytes,
        capture_source: Some(source),
        previews_deferred: deferred,
    };
    (path.into(), file)
}

fn report() -> DryRunReport {
    let counts = PlanCounts {
        to_import: 4,
        duplicates: 1,
        errors: 1,
        total_size: 160,
    };
    let forecast = vec![
        (
            "/s/clip.mov".into(),
            FileForecast::Skip(ImportOutcome::Excluded),
        ),
        (
            "/s/link".into(),
            FileForecast::Skip(ImportOutcome::LinkNotFollowed),
        ),
        would_import("/s/b/2.JPG", 10, CaptureSource::Embedded, false),
        would_import("/s/a/1.jpg", 20, CaptureSource::Exporter, false),
        would_import("/s/a/3.heic", 100, CaptureSource::Filesystem, true),
        would_import("/s/README", 30, CaptureSource::ImportClock, false),
        (
            "/s/copy.jpg".into(),
            FileForecast::Skip(ImportOutcome::CopySkipped {
                of: "/s/a/1.jpg".into(),
            }),
        ),
        (
            "/s/bad.jpg".into(),
            FileForecast::Skip(ImportOutcome::CorruptUnreadable("no".to_owned())),
        ),
    ];
    DryRunReport::new(5, 6, &counts, forecast)
}

#[test]
fn every_file_is_tallied_once_and_the_largest_come_first() {
    let report = report();
    let tallies = |tallies: &[Tally]| -> Vec<(String, usize, u64)> {
        let row = |t: &Tally| (t.name.clone(), t.files, t.bytes);
        tallies.iter().map(row).collect()
    };
    assert_eq!(
        tallies(&report.by_extension),
        [
            ("heic".to_owned(), 1, 100),
            (String::new(), 1, 30),
            ("jpg".to_owned(), 2, 30),
        ]
    );
    assert_eq!(
        tallies(&report.by_folder),
        [
            ("/s/a".to_owned(), 2, 120),
            ("/s".to_owned(), 1, 30),
            ("/s/b".to_owned(), 1, 10),
        ]
    );
    assert_eq!((report.would_import, report.duplicates), (4, 1));
    assert_eq!((report.errors, report.excluded), (1, 1));
    assert_eq!((report.dated_by_filesystem, report.undated), (1, 1));
    assert_eq!(
        (report.links_not_followed, report.derivatives_deferred),
        (1, 1)
    );
    assert_eq!(report.outcomes.len(), 8);
}

#[test]
fn a_person_reads_every_file_that_stays_out_and_the_totals() {
    assert_eq!(
        report().render(),
        "- /s/bad.jpg (unreadable: no)\n\
         - /s/clip.mov (left out by --exclude)\n\
         - /s/copy.jpg (duplicate: the same bytes as /s/a/1.jpg)\n\
         - /s/link (not imported: a link to a folder, which is not followed; name the folder \
         itself to import it)\n\
         By extension:\n  heic: 1 file(s), 100 B\n  (none): 1 file(s), 30 B\n  \
         jpg: 2 file(s), 30 B\n\
         By folder:\n  /s/a: 2 file(s), 120 B\n  /s: 1 file(s), 30 B\n  \
         /s/b: 1 file(s), 10 B\n\
         Would import 4 file(s), 160 B. 1 duplicate(s), 1 unreadable. 1 left out by --exclude. \
         1 link(s) to a folder not followed. 1 that do not say when they were taken, which would be \
         dated by their file. 1 without any usable date, which would get the time of the import. 1 without previews until a build has their codec. Nothing was imported. \
         This dry run read the source by itself; the import reads it again.\n"
    );
}
