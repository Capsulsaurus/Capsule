use capsule_core::media::whole::Judgement;
use capsule_core::sidecar::CaptureSource;
use capsule_library::import::{EmptyFile, FileForecast, ImportOutcome, PlanCounts, Suspect};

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
        recognised: None,
    };
    (path.into(), file)
}

fn report() -> DryRunReport {
    let counts = PlanCounts {
        to_import: 4,
        duplicates: 1,
        errors: 1,
        total_size: 160,
        lost_before: 0,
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
        (
            "/s/cut.mp4".into(),
            FileForecast::Skip(ImportOutcome::Empty(EmptyFile::NoBytes)),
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
    assert_eq!(report.outcomes.len(), 9);
}

#[test]
fn a_person_reads_every_file_that_stays_out_and_the_totals() {
    assert_eq!(
        report().render(),
        "- /s/bad.jpg (unreadable: no)\n\
         - /s/clip.mov (left out by --exclude)\n\
         - /s/copy.jpg (a copy: the same bytes as /s/a/1.jpg)\n\
         - /s/cut.mp4 (would stay where it is: empty (0 bytes), probably a failed copy)\n\
         - /s/link (not imported: a link to a folder, which is not followed; name the folder \
         itself to import it)\n\
         By extension:\n  heic: 1 file(s), 100 B\n  (none): 1 file(s), 30 B\n  \
         jpg: 2 file(s), 30 B\n\
         By folder:\n  /s/a: 2 file(s), 120 B\n  /s: 1 file(s), 30 B\n  \
         /s/b: 1 file(s), 10 B\n\
         This was a dry run, and nothing was imported:\n  \
         4 files (160 B) would be imported\n  \
         1 is a byte-for-byte copy of a file in the library or earlier in this import, and would \
         stay where it is\n  \
         1 is left out by --exclude\n  \
         1 would have no previews, because nothing here reads its format\n\
         Needs attention:\n  \
         1 cannot be read or imported\n      /s/bad.jpg\n  \
         1 is empty (0 bytes, or only zero bytes), probably a failed copy, and stays where it is; \
         look for a whole one\n      /s/cut.mp4\n  \
         1 link to a folder is not followed; name the folder itself to import it\n  \
         1 does not say when it was taken and would be dated by its file\n  \
         1 has no usable date and would get the time of the import\n\
         The dry run read the source by itself, and the import reads it again.\n"
    );
}

#[test]
fn a_lost_original_is_named_where_it_is_counted() {
    let counts = PlanCounts {
        to_import: 0,
        duplicates: 0,
        errors: 1,
        total_size: 0,
        lost_before: 0,
    };
    let lost = ImportOutcome::OriginalLost {
        asset_id: uuid::Uuid::from_u128(7),
        why: "it is another file".to_owned(),
        needs_repair: false,
    };
    let forecast = vec![("/s/last.jpg".into(), FileForecast::Skip(lost))];
    let said = DryRunReport::new(1, 1, &counts, forecast).summary();
    let named = "1 cannot be read or imported\n      /s/last.jpg";
    assert!(said.join("\n").contains(named), "{said:#?}");
}

/// Nobody may take the silence about such a file for a check that found nothing.
#[test]
fn files_that_were_not_checked_are_counted_with_their_kinds() {
    let mut report = report();
    let suspect = Suspect {
        judgement: Judgement::NotChecked,
        copy_of: None,
    };
    let paths = ["/s/b/2.JPG", "/s/a/3.heic", "/s/copy.jpg"];
    report.judge(&paths.map(|path| (path.into(), suspect.clone())).into());
    // The copy would not be imported.
    assert_eq!((report.not_checked, report.cannot_tell), (2, 0));
    let verdict = |at: &str| {
        let mut files = report.outcomes.iter();
        files.find(|file| file.path == at).unwrap().verdict
    };
    assert_eq!(verdict("/s/a/3.heic"), Some(FileVerdict::NotChecked));
    assert_eq!(verdict("/s/a/1.jpg"), None);
    let text = report.summary().join("\n");
    assert!(
        text.contains(
            "2 could not be checked for damage (.heic: 1, .jpg: 1); 'capsule inspect --decode'"
        ),
        "{text}"
    );
}
