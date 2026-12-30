use std::collections::BTreeSet;

use tempfile::TempDir;

use super::*;
use crate::lifecycle::fast_workspace;

/// Two photos of one size, so that only the bytes tell them apart.
const ONE: &[u8] = b"\xFF\xD8\xFF photo number one";
const TWO: &[u8] = b"\xFF\xD8\xFF photo number two";

fn library(lib: &TempDir) -> (Workspace, Uuid, Uuid) {
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let mut import = |name: &str, bytes: &[u8]| {
        let file = src.path().join(name);
        fs::write(&file, bytes).unwrap();
        ws.import_asset(album, &file).unwrap()
    };
    let (one, two) = (import("one.jpg", ONE), import("two.jpg", TWO));
    (ws, one, two)
}

fn original(ws: &Workspace, id: &Uuid) -> PathBuf {
    ws.media_path(ws.asset(id).unwrap())
}

fn damage(report: &IntegrityReport) -> Vec<(Uuid, Damage)> {
    let found = report.findings.iter();
    found.map(|found| (found.asset_id, found.damage)).collect()
}

/// Check with every byte read, find what is lost, and put it back.
fn repair(ws: &Workspace) -> (IntegrityReport, BTreeMap<Uuid, Result<()>>) {
    let mut report = ws.check(true);
    let located = ws.locate_originals(&mut report);
    (report, ws.return_originals(located))
}

/// Every file under `dir` with its bytes.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    WalkDir::new(dir)
        .into_iter()
        .map(std::result::Result::unwrap)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| (entry.path().to_path_buf(), fs::read(entry.path()).unwrap()))
        .collect()
}

fn assert_sound(ws: &Workspace, one: &Uuid, two: &Uuid) {
    assert_eq!(fs::read(original(ws, one)).unwrap(), ONE);
    assert_eq!(fs::read(original(ws, two)).unwrap(), TWO);
    let report = ws.check(true);
    assert_eq!((damage(&report), report.strays), (vec![], vec![]));
}

/// Looking changes nothing and says where the file is. The repair renames it, and a second one finds
/// nothing to do.
#[test]
fn a_renamed_and_a_moved_original_are_found_by_their_bytes() {
    let lib = TempDir::new().unwrap();
    let (ws, one, two) = library(&lib);
    let media = lib.path().join("media");
    let renamed = original(&ws, &one).with_file_name("holiday.png");
    fs::rename(original(&ws, &one), &renamed).unwrap();
    let elsewhere = media.join("1999").join("1999-12");
    fs::create_dir_all(&elsewhere).unwrap();
    let moved = elsewhere.join(original(&ws, &two).file_name().unwrap());
    fs::rename(original(&ws, &two), &moved).unwrap();
    let before = files(&media);

    let mut report = ws.check(false);
    assert_eq!(report.strays.len(), 2);
    ws.locate_originals(&mut report);
    let at: Vec<_> = report.findings.iter().map(|f| f.found_at.clone()).collect();
    assert_eq!(
        damage(&report),
        [
            (one, Damage::OriginalMissing),
            (two, Damage::OriginalMissing)
        ]
    );
    assert_eq!(at, [Some(renamed), Some(moved)]);
    assert_eq!(report.strays, [], "they belong to something after all");
    assert_eq!(files(&media), before, "looking changes nothing");

    let (_, returned) = repair(&ws);
    assert!(returned[&one].is_ok() && returned[&two].is_ok());
    assert_sound(&ws, &one, &two);
    let after = files(lib.path());
    assert!(repair(&ws).1.is_empty());
    let mut again = files(lib.path());
    again.retain(|path, _| after.contains_key(path));
    assert_eq!(again.len(), after.len());
    assert!(ws.quarantined().is_empty());
}

#[test]
fn two_swapped_originals_are_put_back() {
    let lib = TempDir::new().unwrap();
    let (ws, one, two) = library(&lib);
    fs::write(original(&ws, &one), TWO).unwrap();
    fs::write(original(&ws, &two), ONE).unwrap();
    let (report, returned) = repair(&ws);
    assert_eq!(
        damage(&report),
        [
            (one, Damage::OriginalCorrupt),
            (two, Damage::OriginalCorrupt)
        ]
    );
    assert!(returned.values().all(Result::is_ok), "{returned:?}");
    assert_sound(&ws, &one, &two);
    assert!(ws.quarantined().is_empty(), "nothing was damaged");
}

/// A repair of two swapped originals that is cut after any of its renames. The next one finishes.
#[test]
fn a_repair_that_was_cut_is_finished_by_the_next() {
    for renames in 1..=2 {
        let lib = TempDir::new().unwrap();
        let (ws, one, two) = library(&lib);
        fs::write(original(&ws, &one), TWO).unwrap();
        fs::write(original(&ws, &two), ONE).unwrap();
        ws.quarantine(&original(&ws, &one), one, Damage::OriginalCorrupt)
            .unwrap();
        if renames == 2 {
            rename_in(&original(&ws, &two), &original(&ws, &one)).unwrap();
        }
        let (_, returned) = repair(&ws);
        assert!(returned.values().all(Result::is_ok), "{returned:?}");
        assert_sound(&ws, &one, &two);
    }
}

/// What is at an original's place is kept, whatever it is, and a file that changes between the look
/// and the rename is not taken for the original.
#[test]
fn nothing_is_replaced_and_a_file_that_changed_is_not_taken() {
    let lib = TempDir::new().unwrap();
    let (ws, one, two) = library(&lib);
    let place = original(&ws, &one);
    let renamed = place.with_file_name("holiday.jpg");
    fs::rename(&place, &renamed).unwrap();
    fs::write(&place, b"an edited one").unwrap();

    let mut report = ws.check(false);
    assert_eq!(
        damage(&report),
        [(one, Damage::OriginalCorrupt)],
        "its size tells"
    );
    let located = ws.locate_originals(&mut report);
    fs::write(&renamed, b"written to since, and longer than it was").unwrap();
    let refused = &ws.return_originals(located)[&one];
    assert!(matches!(refused, Err(LifecycleError::OriginalMismatch(_))));
    assert_eq!(fs::read(&place).unwrap(), b"an edited one");

    fs::write(&renamed, ONE).unwrap();
    assert!(repair(&ws).1[&one].is_ok());
    assert_sound(&ws, &one, &two);
    let held = ws.quarantined();
    assert_eq!(held.len(), 1);
    assert_eq!(fs::read(&held[0].file).unwrap(), b"an edited one");
}

/// An original renamed to an id nobody has is a lost original first, and is not set aside.
#[test]
fn an_original_under_another_id_is_the_lost_one() {
    let lib = TempDir::new().unwrap();
    let (ws, one, two) = library(&lib);
    let place = original(&ws, &one);
    let other = place.with_file_name(format!("{}.jpg", Uuid::now_v7().simple()));
    fs::rename(&place, &other).unwrap();
    let (report, _) = repair(&ws);
    assert_eq!(damage(&report), [(one, Damage::OriginalMissing)]);
    assert_eq!(report.findings[0].found_at, Some(other));
    assert_sound(&ws, &one, &two);
}

#[test]
fn a_file_is_read_only_when_a_lost_original_has_its_size() {
    let lib = TempDir::new().unwrap();
    let (ws, one, _) = library(&lib);
    let mut wanted = Wanted::default();
    wanted.add(ws.asset(&one).unwrap());
    let unreadable = lib.path().join("not here");
    let size = ONE.len() as u64;
    assert_eq!(wanted.digest_of(&unreadable, size + 1).unwrap(), None);
    assert!(wanted.digest_of(&unreadable, size).is_err());
}

/// The library's own files, what another program wrote about a photo and what a write left are not
/// reported. Everything else is, wherever it is.
#[test]
fn only_files_that_belong_to_nothing_are_reported() {
    let lib = TempDir::new().unwrap();
    let (mut ws, one, two) = library(&lib);
    // An edit keeps the metadata of the create in a folder of its own.
    ws.tag_add(&one, "coast").unwrap();
    crate::lifecycle::reseal::tests::record_receipt(&ws, two);
    let dir = original(&ws, &one).parent().unwrap().to_path_buf();
    let simple = one.simple();
    fs::create_dir_all(dir.join("derivatives")).unwrap();
    for own in [
        format!("{simple}.xmp"),
        format!("{simple}.cbor.tmp"),
        format!("derivatives/{simple}.thumbnail.avif"),
    ] {
        fs::write(dir.join(own), b"own").unwrap();
    }
    assert_eq!(ws.check(true).strays, []);

    let media = lib.path().join("media");
    let mut strays = vec![
        media.join("in no folder.jpg"),
        dir.join("holiday.png"),
        dir.join(format!("{simple}.bak.jpg")),
        dir.join(format!("{one}.jpg")),
        dir.join(format!("{}.metadata.bin", Uuid::now_v7().simple())),
        dir.join("derivatives").join("other.avif"),
        dir.join("deep").join(format!("{simple}.jpg")),
    ];
    fs::create_dir_all(dir.join("deep")).unwrap();
    for stray in &strays {
        fs::write(stray, b"stray").unwrap();
    }
    strays.sort();
    let report = ws.check(true);
    assert_eq!(damage(&report), vec![]);
    let found: Vec<_> = report.strays.iter().map(|s| s.path.clone()).collect();
    assert_eq!(found, strays);
    assert!(report.strays.iter().all(|stray| stray.bytes == 5));
}

/// Sealed metadata that is gone, or that changed, is reported for a photo that opens and for one
/// that does not.
#[test]
fn lost_sealed_metadata_is_reported() {
    let lib = TempDir::new().unwrap();
    let (ws, one, two) = library(&lib);
    let blob = |id: &Uuid| ws.metadata_blob_path(ws.asset(id).unwrap());
    fs::remove_file(blob(&one)).unwrap();
    fs::write(blob(&two), b"rot").unwrap();
    let report = ws.check(false);
    assert_eq!(
        damage(&report),
        [(one, Damage::MetadataLost), (two, Damage::MetadataLost)]
    );
    assert_eq!(report.findings[0].path, blob(&one));
    fs::remove_file(ws.provenance_path(ws.asset(&one).unwrap())).unwrap();
    drop(ws);
    let ws = Workspace::open(lib.path(), b"passphrase", crate::lifecycle::FAST_PARAMS).unwrap();
    let report = ws.check(false);
    assert_eq!(
        damage(&report),
        [
            (one, Damage::ChainMissing),
            (one, Damage::MetadataLost),
            (two, Damage::MetadataLost)
        ]
    );
    let names: Vec<_> = report
        .findings
        .iter()
        .map(|f| f.file_name.as_deref())
        .collect();
    assert_eq!(names, [Some("one.jpg"), Some("one.jpg"), Some("two.jpg")]);
}

/// The folder is searched by content and is as it was afterwards. The damaged file is kept.
#[test]
fn lost_originals_are_copied_from_another_folder() {
    let lib = TempDir::new().unwrap();
    let (ws, one, two) = library(&lib);
    let other = TempDir::new().unwrap();
    fs::create_dir(other.path().join("old")).unwrap();
    fs::write(other.path().join("old").join("IMG_1"), ONE).unwrap();
    fs::write(
        other.path().join("same size.jpg"),
        b"\xFF\xD8\xFF photo number six",
    )
    .unwrap();
    let before = files(other.path());
    fs::write(original(&ws, &one), b"rot").unwrap();
    fs::remove_file(original(&ws, &two)).unwrap();

    let wanted = BTreeSet::from([one, two]);
    let copied = ws.copy_originals_from(other.path(), &wanted);
    assert_eq!(copied.found.len(), 1);
    assert!(copied.found[&one].1.is_ok());
    assert_eq!(fs::read(original(&ws, &one)).unwrap(), ONE);
    assert_eq!(fs::read(&ws.quarantined()[0].file).unwrap(), b"rot");

    fs::write(other.path().join("two.jpg"), TWO).unwrap();
    let copied = ws.copy_originals_from(other.path(), &wanted);
    assert!(copied.found.values().all(|(_, placed)| placed.is_ok()));
    assert_sound(&ws, &one, &two);
    assert_eq!(ws.quarantined().len(), 1);
    let mut after = files(other.path());
    after.remove(&other.path().join("two.jpg"));
    assert_eq!(after, before, "the folder is only read");
}
