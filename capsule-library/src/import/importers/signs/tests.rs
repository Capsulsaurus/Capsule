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

fn refused(dir: &TempDir, sources: &[&str], left_out: &[&str]) -> Option<ExportFound> {
    let sources: Vec<PathBuf> = sources.iter().map(|s| dir.path().join(s)).collect();
    let exclusions = Exclusions::new(left_out).unwrap();
    let error = scan_with_records(&sources, &exclusions, ForeignExports::Refuse).err()?;
    Some(*error.downcast::<ExportFound>().unwrap())
}

fn below(dir: &TempDir, path: &Path) -> String {
    let below = path.strip_prefix(dir.path()).unwrap();
    below.to_str().unwrap().to_owned()
}

/// The exports a scan of `sources` in `dir` names, with their records. There is no loose record.
fn found_in(dir: &TempDir, sources: &[&str], left_out: &[&str]) -> Vec<(String, usize)> {
    let Some(found) = refused(dir, sources, left_out) else {
        return Vec::new();
    };
    assert_eq!(found.loose, [] as [PathBuf; 0]);
    let exports = found.exports.iter();
    exports.map(|e| (below(dir, &e.path), e.records)).collect()
}

fn found(files: &[(&str, &str)]) -> Vec<(String, usize)> {
    found_in(&tree(files), &[""], &[])
}

/// The records among other files that a scan of `sources` in `dir` names, and the exports.
fn loose_in(dir: &TempDir, sources: &[&str], left_out: &[&str]) -> (Vec<String>, Vec<String>) {
    let found = refused(dir, sources, left_out).expect("refused");
    let loose = found.loose.iter().map(|path| below(dir, path));
    let exports = found.exports.iter().map(|e| below(dir, &e.path));
    (loose.collect(), exports.collect())
}

fn one(folder: &str, records: usize) -> Vec<(String, usize)> {
    vec![(folder.to_owned(), records)]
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
        "a.jpg.s.json",
    ] {
        let cut_off = r#"{"title":"a.jp"#;
        assert_eq!(found(&[(name, cut_off)]), one("", 1), "{name}");
    }
    // Whole, and of another program.
    for held in ["[1,2,3]", "{ // a comment\n}", "text"] {
        assert_eq!(found(&[("app.config.s.json", held)]), [], "{held}");
    }
    // A name that others use as well tells nothing, and what it holds decides.
    for name in [
        "x.y.su.json",
        "a.jpg.s.json",
        "a.jpg..json",
        "a.jpg.json",
        "a.json",
    ] {
        assert_eq!(found(&[(name, "{}")]), [], "{name}");
        assert_eq!(found(&[(name, PHOTO)]), one("", 1), "{name}");
    }
}

#[test]
fn an_albums_manifest_is_a_record_and_another_metadata_file_is_none() {
    let old = r#"{"title":"Trip","access":"protected","date":{"timestamp":"0"}}"#;
    for name in ["Trip/metadata.json", "Trip/metadata(1).json"] {
        assert_eq!(found(&[(name, old), ("Trip/a.jpg", "a")]), one("Trip", 1));
        // There is no photo whose album would be lost.
        assert_eq!(found(&[(name, old)]), []);
    }
    let titled = r#"{"title":"Trip: 2019"}"#;
    let album = [("Google Fotos/Trip_ 2019/metadata.json", titled)];
    assert_eq!(found(&album), one("Google Fotos", 1));
    let others = [
        ("Trip/metadata.json", r#"{"title":"My dataset"}"#),
        ("Trip/a.jpg", "photo"),
        ("Google Fonts/roboto/metadata.json", r#"{"title":"A font"}"#),
        ("Google Fonts/roboto/a.png", "photo"),
        ("Trip2/a.jpg", "photo"),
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

/// Serde fills a struct from an array too: the first element would be the time of a photo.
#[test]
fn an_array_is_no_record_and_no_album() {
    let exiftool = r#"[{"SourceFile":"a.jpg","DateTimeOriginal":"2019:03:04 05:06:07"}]"#;
    let list = format!("[{PHOTO}]");
    let long = format!("[{PHOTO}{}]", " ".repeat(70_000));
    for held in [exiftool, "[1]", "\u{feff} [1]", &list, &long] {
        for name in ["Trip/a.jpg.json", "Trip/all.json", "Trip/a.jpg.s.json"] {
            let files = [(name, held), ("Trip/a.jpg", "photo")];
            assert_eq!(found(&files), [], "{name}: {}", &held[..5]);
        }
    }
    let album = r#"["Trip","public",{"timestamp":"1"}]"#;
    for name in ["Trip/metadata.json", "Trip/Metadaten.json"] {
        assert_eq!(found(&[(name, album), ("Trip/a.jpg", "photo")]), []);
    }
}

#[test]
fn a_record_after_a_long_description_is_found_and_only_so_far() {
    let long = |letters: u64| {
        let filler = "x".repeat(usize::try_from(letters).unwrap());
        PHOTO.replace("a.jpg", &filler)
    };
    let found_after = |letters: u64| found(&[("a.jpg.json", &long(letters))]);
    assert_eq!(found_after(MAX_RECORD_BYTES), one("", 1));
    assert_eq!(found_after(MAX_SEARCHED_BYTES), []);
    let text = format!(r#"{{"text":"{}photoTakenTime"}}"#, "x".repeat(70_000));
    assert_eq!(found(&[("a.jpg.json", &text)]), []);
}

#[test]
fn the_archives_of_an_export_are_named_by_themselves() {
    let files = [
        ("downloads/takeout-20260101T000000Z-001.zip", "zip"),
        ("downloads/takeout-20260101T000000Z-002 (1).zip", "zip"),
        ("downloads/b.jpg", "photo"),
    ];
    let archives = [files[0].0, files[1].0].map(|name| (name.to_owned(), 0));
    assert_eq!(found(&files), archives);
    let left_out = refused(&tree(&files), &[""], &[]).unwrap().exports;
    let left_out = left_out[1].pattern().unwrap();
    assert!(left_out.ends_with("Z-002 (1).zip"), "{left_out}");
}

/// The rest of the folder is no part of an export, so neither it nor what is in it is one.
#[test]
fn a_record_among_ordinary_files_is_named_itself() {
    let files = [
        ("a.jpg", "photo"),
        ("a.jpg.json", PHOTO),
        ("own.nef", "photo"),
        ("own.xmp", "edits"),
        ("2019/b.jpg", "photo"),
        ("old/Takeout/Trip/c.jpg.json", PHOTO),
        ("Album/d.jpg", "photo"),
        ("Album/d-edited.jpg", "photo"),
        ("Album/d.mp4", "clip"),
        ("Album/d.jpg.json", PHOTO),
    ];
    let named = |files: &[(&str, &str)]| loose_in(&tree(files), &[""], &[]);
    let exports = vec!["Album".to_owned(), "old/Takeout".to_owned()];
    assert_eq!(named(&files), (vec!["a.jpg.json".to_owned()], exports));

    // Each of these alone makes the folder an ordinary one.
    for other in [
        "own.nef",
        "a.xmp",
        "2019/b.jpg",
        "notes.json",
        "sub/takeout-20260101T000000Z-001.zip",
    ] {
        let files = [files[0], files[1], (other, "ordinary")];
        assert_eq!(named(&files).0, ["a.jpg.json"], "{other}");
    }
    assert_eq!(found(&files[..2]), one("", 1));
}

#[test]
fn a_folder_named_like_googles_that_holds_the_users_photos_is_not_the_export() {
    let files = [
        ("Google Backup/2019/a.jpg", "photo"),
        ("Google Backup/2019/a.jpg.json", PHOTO),
        ("Google Backup/2019/b.jpg", "photo"),
        ("Google Backup/2020/c.jpg", "photo"),
    ];
    let loose = vec!["Google Backup/2019/a.jpg.json".to_owned()];
    assert_eq!(loose_in(&tree(&files), &[""], &[]), (loose, vec![]));
    // The innermost is the exporter's.
    let inner = [
        files[3],
        ("Google Backup/Takeout/Google Photos/2019/a.jpg.json", PHOTO),
    ];
    assert_eq!(found(&inner), one("Google Backup/Takeout", 1));
}

#[test]
fn a_record_that_is_left_out_or_not_named_is_a_sign_for_a_photo_that_is_imported() {
    let dir = tree(&[
        ("Trip/a.jpg", "photo"),
        ("Trip/a.jpg.json", PHOTO),
        ("Trip/b.jpg", "photo"),
        ("Trip/b.jpg.json", PHOTO),
        ("Trip/own.jpg", "photo"),
        ("Trip/own too.jpg", "photo"),
    ]);
    let loose = vec!["Trip/a.jpg.json".to_owned(), "Trip/b.jpg.json".to_owned()];
    assert_eq!(loose_in(&dir, &[""], &["*.json"]), (loose.clone(), vec![]));
    let photos = ["Trip/a.jpg", "Trip/own.jpg"];
    assert_eq!(loose_in(&dir, &photos, &[]), (loose[..1].to_vec(), vec![]));
    // Neither has a record.
    assert_eq!(found_in(&dir, &["Trip/own.jpg"], &[]), []);
    assert_eq!(found_in(&dir, &[""], &["*.json", "a.jpg", "b.jpg"]), []);
}

#[test]
fn a_record_is_known_in_every_writing_of_its_text() {
    let dir = tree(&[("a.jpg", "photo")]);
    let units: Vec<u8> = PHOTO.encode_utf16().flat_map(u16::to_le_bytes).collect();
    for written in [
        [b"\xEF\xBB\xBF", PHOTO.as_bytes()].concat(),
        [b"\xFF\xFE", units.as_slice()].concat(),
        PHOTO.as_bytes()[..60].to_vec(),
    ] {
        fs::write(dir.path().join("a.jpg.json"), written).unwrap();
        assert_eq!(found_in(&dir, &[""], &[]), one("", 1));
    }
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
    let (named, more) = found.export_lines();
    assert_eq!((named.len(), more, found.records()), (10, 5, 15));
    let said = found.to_string();
    assert!(
        said.contains("15 record(s)") && said.contains("album 19"),
        "{said}"
    );
    assert!(
        !said.contains("album 20") && said.ends_with("and 5 more"),
        "{said}"
    );
}

#[test]
fn a_folder_in_another_that_is_named_is_not_named_again() {
    let files = [
        ("Trip/a.jpg.json", PHOTO),
        ("Trip/Day 2/b.jpg.json", PHOTO),
        ("Takeout/takeout-20260101T000000Z-001.zip", "zip"),
    ];
    let both = [one("Takeout", 0), one("Trip", 2)].concat();
    assert_eq!(found(&files), both);
}

/// Pipeline S10: a JSON file that did not read can be the record of the photo beside it.
#[test]
fn a_photo_beside_a_json_file_that_did_not_read_is_not_imported() {
    use crate::import::steady::faults::{Op, fail};

    for name in [
        "a.jpg.json",
        "a.jpg.s.json",
        "a.jpg.supplem.json",
        "metadata.json",
    ] {
        let dir = tree(&[("a.jpg", "photo"), (name, PHOTO), ("sub/b.jpg", "other")]);
        let json = dir.path().join(name);
        // As often as one look asks. The next would read it.
        fail(&json, Op::Read, 4);
        let sources = [dir.path().to_owned()];
        let (scan, _) =
            scan_with_records(&sources, &Exclusions::default(), ForeignExports::Refuse).unwrap();
        let unread: Vec<&Path> = scan.unread.keys().map(PathBuf::as_path).collect();
        assert_eq!(unread, [dir.path().join("a.jpg"), json], "{name}");
    }
    // One that is left out holds nothing back, or a photo whose record never reads could not come in.
    let dir = tree(&[("a.jpg", "photo"), ("a.jpg.json", PHOTO)]);
    fail(&dir.path().join("a.jpg.json"), Op::Read, 4);
    assert_eq!(found_in(&dir, &[""], &["*.json"]), []);
}

/// Most of an export's photos have a record, and not all.
#[test]
fn a_year_folder_alone_is_an_export_when_most_of_its_photos_have_a_record() {
    let year = |with: usize, without: usize| {
        let mut files = Vec::new();
        for n in 0..with {
            files.push((format!("Photos from 2019/{n}.jpg"), "photo"));
            files.push((format!("Photos from 2019/{n}.jpg.json"), PHOTO));
        }
        files.extend((0..without).map(|n| (format!("Photos from 2019/own {n}.jpg"), "photo")));
        files
    };
    let find = |files: &[(String, &str)], more: &[(&str, &str)]| {
        let files = files.iter().map(|(name, held)| (name.as_str(), *held));
        let files: Vec<(&str, &str)> = files.chain(more.iter().copied()).collect();
        let found = refused(&tree(&files), &[""], &[]).unwrap();
        (found.exports.len(), found.loose.len())
    };
    // The drive around it has photos of its own.
    let drive = [("2018/a.jpg", "photo"), ("b.jpg", "photo")];
    assert_eq!(find(&year(19, 1), &drive), (1, 0));
    assert_eq!(find(&year(3, 2), &drive), (1, 0));
    assert_eq!(find(&year(2, 2), &drive), (0, 2));
    // What the provider would read wrongly, or a folder of other photos in it.
    for other in ["0.xmp", "notes.json", "raw/c.jpg"] {
        let other = format!("Photos from 2019/{other}");
        assert_eq!(find(&year(19, 1), &[(&other, "own")]), (0, 19), "{other}");
    }
}

/// The survey of `sources`, which are files, with these records beside them.
fn found_of(sources: &[PathBuf], beside: &Beside) -> Option<ExportFound> {
    let mut survey = Survey::new(sources, &[], beside, sources);
    for record in &beside.files {
        assert!(survey.has_a_photo_for(record));
        survey.add(record, Json::Record, false);
    }
    survey.found()
}

#[test]
fn the_folder_of_bare_names_is_named_by_its_real_path() {
    let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
    let beside = Beside {
        files: paths(&["a.jpg.json", "b.jpg.json"]),
        folders: Vec::new(),
    };
    let here = std::env::current_dir().unwrap();
    // Files of other places are not in it, though every path starts with an empty one.
    let sources = paths(&["a.jpg", "b.jpg", "/elsewhere/c.jpg", "../d.jpg"]);
    let found = found_of(&sources, &beside).unwrap();
    assert_eq!(found.loose, [] as [PathBuf; 0]);
    let [export] = &found.exports[..] else {
        panic!("{found:?}");
    };
    assert_eq!((&export.path, export.records), (&here, 2));

    let loose = Beside {
        files: paths(&["a.jpg.json"]),
        folders: paths(&["raw"]),
    };
    let found = found_of(&sources, &loose).unwrap();
    assert_eq!(found.exports, []);
    assert_eq!(found.loose, [here.join("a.jpg.json")]);
}

/// How many files are looked at to find the export in `albums` folders of `photos` each, with a record for
/// each, in `around`. Every photo is a source itself when `is_single`.
fn steps_for(around: &str, albums: usize, photos: usize, is_single: bool) -> usize {
    let names = (0..albums).flat_map(|album| {
        (0..photos).map(move |photo| format!("{around}/{album}/a rather long name {photo}.jpg"))
    });
    let names: Vec<String> = names.collect();
    let records = names
        .iter()
        .map(|name| PathBuf::from(format!("{name}.json")));
    let records: Vec<PathBuf> = records.collect();
    let names: Vec<PathBuf> = names.iter().map(PathBuf::from).collect();
    let all: Vec<PathBuf> = names.iter().chain(&records).cloned().collect();
    let whole = [PathBuf::from(around)];
    let sources = if is_single { &names[..] } else { &whole[..] };
    let beside = Beside::default();
    let mut survey = Survey::new(&all, &[], &beside, sources);
    steps::taken();
    for record in &records {
        assert!(survey.has_a_photo_for(record));
        survey.add(record, Json::Record, true);
    }
    assert_eq!(survey.found().unwrap().records(), records.len());
    steps::taken()
}

#[test]
fn twice_the_files_take_twice_the_steps() {
    for around in ["/drive", "/drive/Google Photos", "/drive/Takeout"] {
        for (albums, photos) in [(1, 400), (400, 1), (20, 20)] {
            for is_single in [false, true] {
                let steps = steps_for(around, albums, photos, is_single);
                let files = 2 * albums * photos;
                let shape = format!("{around}: {albums} by {photos}, {is_single}");
                assert!(steps > 0 && steps <= 12 * files, "{shape}: {steps} steps");
            }
        }
    }
}

#[test]
fn a_metadata_file_that_says_who_may_see_something_is_an_albums_by_its_folder() {
    let shared = |title: &str| format!(r#"{{"title":"{title}","access":"public"}}"#);
    let named = |title: &str| {
        let held = shared(title);
        found(&[("Trip/metadata.json", &held), ("Trip/a.jpg", "photo")])
    };
    assert_eq!(named("My dataset"), []);
    assert_eq!(named("Trip"), one("Trip", 1));
}

/// The exporter translates the name, and what it writes tells the file.
#[test]
fn an_albums_manifest_under_a_translated_name_is_a_sign() {
    let whole = r#"{"title":"Rom","access":"protected","date":{"timestamp":"1","formatted":"x"}}"#;
    let files = |held| [("Rom/Metadaten.json", held), ("Rom/a.jpg", "photo")];
    assert_eq!(found(&files(whole)), one("Rom", 1));
    assert_eq!(found(&files(whole)[..1]), []);
    for other in [
        r#"{"title":"Rom"}"#,
        r#"{"title":"Rom","access":"protected"}"#,
        r#"{"title":"Rom","access":"x","date":{"timestamp":"2019-01-01"}}"#,
    ] {
        assert_eq!(found(&files(other)), [], "{other}");
    }
    // Left out, or not named.
    let dir = tree(&files(whole));
    assert_eq!(found_in(&dir, &[""], &["*.json"]), one("Rom", 1));
    assert_eq!(found_in(&dir, &["Rom/a.jpg"], &[]), one("Rom", 1));
}
