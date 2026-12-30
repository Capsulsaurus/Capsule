use std::fs;

use tempfile::TempDir;

use super::*;
use crate::import::exclude::Exclusions;
use crate::import::scanner::scan_with_records;

const PHOTO: &str =
    r#"{"title":"a.jpg","photoTakenTime":{"timestamp":"1000000000","formatted":"x"}}"#;

/// The files at these paths below a new folder, with what each holds.
fn tree(files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().unwrap();
    for (name, held) in files {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, held).unwrap();
    }
    dir
}

/// What a scan of `sources` in `dir` finds, as the folder below it, its records and its archives.
fn found_in(dir: &TempDir, sources: &[&str], left_out: &[&str]) -> Vec<(String, usize, usize)> {
    let sources: Vec<PathBuf> = sources.iter().map(|s| dir.path().join(s)).collect();
    let exclusions = Exclusions::new(left_out).unwrap();
    let Err(error) = scan_with_records(&sources, &exclusions, ForeignExports::Refuse) else {
        return Vec::new();
    };
    let found = error.downcast::<ExportFound>().unwrap();
    let below = |path: &Path| {
        let below = path.strip_prefix(dir.path()).unwrap();
        below.to_str().unwrap().to_owned()
    };
    let exports = found.exports.iter();
    exports
        .map(|e| (below(&e.folder), e.records, e.archives))
        .collect()
}

fn found(files: &[(&str, &str)]) -> Vec<(String, usize, usize)> {
    found_in(&tree(files), &[""], &[])
}

fn one(folder: &str, records: usize) -> Vec<(String, usize, usize)> {
    vec![(folder.to_owned(), records, 0)]
}

#[test]
fn an_export_deep_in_a_source_is_named_by_its_outermost_folder_with_its_records() {
    let files = [
        ("2019/holiday.jpg", "photo"),
        ("backup/Takeout/Google Fotos/Trip/a.jpg", "photo"),
        ("backup/Takeout/Google Fotos/Trip/a.jpg.json", PHOTO),
        (
            "backup/Takeout/Google Fotos/Trip/metadata.json",
            r#"{"title":"Trip"}"#,
        ),
        (
            "backup/Takeout/Google Fotos/Photos from 2019/b.jpg.json",
            PHOTO,
        ),
    ];
    assert_eq!(found(&files), one("backup/Takeout", 3));
}

#[test]
fn an_export_without_the_folders_around_it_is_named_by_what_is_left_of_them() {
    let files = [
        ("Google Photos/Trip/a.jpg.json", PHOTO),
        ("Google Photos/Rome/b.jpg.json", PHOTO),
        ("loose/c.jpg.json", PHOTO),
    ];
    let both = [one("Google Photos", 2), one("loose", 1)].concat();
    assert_eq!(found(&files), both);
    // A folder above the source is not one of it.
    let dir = tree(&[("Takeout/Google Photos/Trip/a.jpg.json", PHOTO)]);
    let trip = "Takeout/Google Photos/Trip";
    assert_eq!(found_in(&dir, &[trip], &[]), one(trip, 1));
    assert_eq!(found_in(&dir, &["", trip], &[]), one(trip, 1));
}

#[test]
fn a_record_is_known_by_its_new_name_however_it_is_cut_short_and_whatever_it_holds() {
    for name in [
        "a.jpg.supplemental-metadata.json",
        "a.jpg.supplemental-metadata(1).json",
        "A.JPG.Supplemental-Meta.JSON",
        "a.jpg.su.json",
    ] {
        assert_eq!(found(&[(name, "{ damaged")]), one("", 1), "{name}");
    }
    // Cut to what others use as well, what it holds decides.
    for name in ["a.jpg.s.json", "a.jpg..json", "a.jpg.json", "a.json"] {
        assert_eq!(found(&[(name, "{}")]), [], "{name}");
        assert_eq!(found(&[(name, PHOTO)]), one("", 1), "{name}");
    }
}

#[test]
fn an_albums_manifest_is_a_record_and_another_metadata_file_is_none() {
    let old = r#"{"title":"Trip","access":"protected","date":{"timestamp":"0"}}"#;
    assert_eq!(found(&[("Trip/metadata.json", old)]), one("Trip", 1));
    assert_eq!(found(&[("Trip/metadata(1).json", old)]), one("Trip", 1));
    let others = [
        ("Trip/metadata.json", r#"{"title":"My dataset"}"#),
        (
            "Trip2/metadata.json",
            r#"{"date":"2020-01-01","title":"x"}"#,
        ),
        ("Trip3/metadata.json", "[]"),
    ];
    assert_eq!(found(&others), []);
}

#[test]
fn json_of_other_programs_and_folders_with_the_exporters_names_are_no_sign() {
    let files = [
        ("a.jpg", "photo"),
        (
            "a.jpg.json",
            r#"{"title":"a.jpg","tags":["photoTakenTime"]}"#,
        ),
        ("package.json", r#"{"name":"x"}"#),
        ("broken.json", "photoTakenTime"),
        ("Takeout/pizza.jpg", "photo"),
        ("Google Photos/b.jpg", "photo"),
        ("takeout-menu.zip", "zip"),
    ];
    assert_eq!(found(&files), []);
}

#[test]
fn a_json_file_over_the_size_of_a_record_is_not_read() {
    let filler = "x".repeat(usize::try_from(MAX_RECORD_BYTES).unwrap());
    let large = PHOTO.replace("a.jpg", &filler);
    assert_eq!(found(&[("a.jpg.json", &large)]), []);
}

#[test]
fn the_archives_of_an_export_are_a_sign_as_they_were_downloaded() {
    let files = [
        ("downloads/takeout-20260101T000000Z-001.zip", "zip"),
        ("downloads/takeout-20260101T000000Z-002 (1).zip", "zip"),
        ("downloads/b.jpg", "photo"),
    ];
    assert_eq!(found(&files), [("downloads".to_owned(), 0, 2)]);
}

#[test]
fn a_file_that_is_a_source_itself_is_named_by_its_folder() {
    let dir = tree(&[("Trip/a.jpg.json", PHOTO)]);
    assert_eq!(found_in(&dir, &["Trip/a.jpg.json"], &[]), one("Trip", 1));
}

#[test]
fn what_is_left_out_is_no_sign_and_ordinary_files_are_taken_at_the_users_word() {
    let dir = tree(&[
        ("a.jpg", "photo"),
        ("Takeout/Trip/b.jpg", "photo"),
        ("Takeout/Trip/b.jpg.json", PHOTO),
    ]);
    assert_eq!(found_in(&dir, &[""], &["Takeout/"]), []);
    let sources = [dir.path().to_owned()];
    let (scan, _) =
        scan_with_records(&sources, &Exclusions::default(), ForeignExports::AsFiles).unwrap();
    assert_eq!(scan.total_files(), 3);
}

#[test]
fn many_folders_are_counted_and_the_first_of_them_named() {
    let names: Vec<String> = (10..25).map(|n| format!("album {n}/a.jpg.json")).collect();
    let files: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), PHOTO)).collect();
    let dir = tree(&files);
    let sources = [dir.path().to_owned()];
    let error = scan_with_records(&sources, &Exclusions::default(), ForeignExports::Refuse);
    let found = error.unwrap_err().downcast::<ExportFound>().unwrap();
    let (named, more) = found.folder_lines();
    assert_eq!((named.len(), more, found.records()), (10, 5, 15));
    let said = found.to_string();
    assert!(
        said.contains("15 record(s)") && said.contains("album 19"),
        "{said}"
    );
    assert!(
        !said.contains("album 20") && said.ends_with("and 5 more folder(s)"),
        "{said}"
    );
}

#[test]
fn a_folder_in_another_that_is_named_is_not_named_again() {
    let files = [
        ("a.jpg.json", PHOTO),
        ("old/Takeout/Trip/b.jpg.json", PHOTO),
        ("old/takeout-20260101T000000Z-001.zip", "zip"),
    ];
    assert_eq!(found(&files), [(String::new(), 2, 1)]);
}

/// Pipeline S10: a JSON file that did not read can be the record of the photo beside it.
#[test]
fn a_photo_beside_a_json_file_that_did_not_read_is_not_imported() {
    use crate::import::steady::faults::{Op, fail};

    let dir = tree(&[
        ("a.jpg", "photo"),
        ("a.jpg.json", PHOTO),
        ("b.jpg", "other"),
    ]);
    let json = dir.path().join("a.jpg.json");
    // As often as one look asks. The next would read it.
    fail(&json, Op::Read, 4);
    let sources = [dir.path().to_owned()];
    let (scan, _) =
        scan_with_records(&sources, &Exclusions::default(), ForeignExports::Refuse).unwrap();
    let unread: Vec<&Path> = scan.unread.keys().map(PathBuf::as_path).collect();
    assert_eq!(unread, [dir.path().join("a.jpg"), json]);
    assert_eq!(found_in(&dir, &[""], &[]), one("", 1));
}
