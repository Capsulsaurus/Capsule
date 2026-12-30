use std::collections::BTreeSet;

use tempfile::TempDir;

use super::*;
use crate::library::media_name::Record;
use crate::lifecycle::derivatives::tests::pictures_of;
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
    let pictures = pictures_of(&ws, &one);
    fs::create_dir_all(&pictures).unwrap();
    for own in [
        dir.join(format!("{simple}.xmp")),
        dir.join(format!("{simple}.sidecar.cbor.tmp")),
        pictures.join(format!("{simple}.thumbnail.avif")),
        pictures.join(format!("{simple}.poster.webm")),
        pictures.join(format!("{simple}.preview.avif.tmp")),
    ] {
        fs::write(own, b"own").unwrap();
    }
    assert_eq!(ws.check(true).strays, []);

    let media = lib.path().join("media");
    let mut strays = vec![
        media.join("in no folder.jpg"),
        dir.join("holiday.png"),
        dir.join(format!("{simple}.bak.jpg")),
        dir.join(format!("{one}.jpg")),
        dir.join(format!("{}.metadata.bin", Uuid::now_v7().simple())),
        dir.join(format!("{simple}.thumbnail.avif")),
        dir.join("deep").join(format!("{simple}.jpg")),
    ];
    fs::create_dir_all(dir.join("deep")).unwrap();
    let elsewhere = pictures.with_file_name("1999-01");
    fs::create_dir_all(&elsewhere).unwrap();
    let mut of_derivatives = vec![
        pictures.join("other.avif"),
        pictures.join(format!("{simple}.jpg")),
        pictures.join(format!("{}.preview.jxl", Uuid::now_v7().simple())),
        elsewhere.join(format!("{simple}.preview.jxl")),
    ];
    of_derivatives.sort();
    for stray in &of_derivatives {
        fs::write(stray, b"stray").unwrap();
    }
    for stray in &strays {
        fs::write(stray, b"stray").unwrap();
    }
    strays.sort();
    strays.append(&mut of_derivatives);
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

/// Every file of `lib` that belongs to a photo, moved from its month's folder to `to` below `media/`.
fn move_month(lib: &TempDir, ws: &Workspace, id: &Uuid, to: &str) -> PathBuf {
    let from = original(ws, id).parent().unwrap().to_path_buf();
    let to = lib.path().join("media").join(to);
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    fs::rename(from, &to).unwrap();
    to
}

fn reopen(lib: &TempDir) -> Workspace {
    Workspace::open(lib.path(), b"passphrase", crate::lifecycle::FAST_PARAMS).unwrap()
}

/// A month's folder that was moved deeper or renamed holds whole sets. They are said to be there,
/// nothing is called lost or a stray, and nothing of a set is moved without the rest.
#[test]
fn a_moved_month_folder_is_named_and_left_whole() {
    for to in ["old/2020/2020-12", "2020/2020-12 holiday"] {
        let lib = TempDir::new().unwrap();
        let (mut ws, one, two) = library(&lib);
        ws.tag_add(&one, "coast").unwrap();
        let month = original(&ws, &one).parent().unwrap().to_path_buf();
        let pictures = pictures_of(&ws, &one);
        fs::create_dir_all(&pictures).unwrap();
        let thumbnail = format!("{}.thumbnail.avif", one.simple());
        fs::write(pictures.join(thumbnail), b"small").unwrap();
        let moved = move_month(&lib, &ws, &one, to);
        drop(ws);
        let ws = reopen(&lib);
        let before = files(&lib.path().join("media"));
        let (report, returned) = repair(&ws);
        assert_eq!(
            damage(&report),
            [(one, Damage::Misplaced), (two, Damage::Misplaced)],
            "{to}"
        );
        assert!(report.findings.iter().all(|found| {
            found.found_at.as_ref() == Some(&moved)
                && found.path == month
                && found.file_name.is_some()
        }));
        assert_eq!(report.strays, []);
        assert!(returned.is_empty());
        assert_eq!(files(&lib.path().join("media")), before);
        drop(ws);
        // What the report says to do is enough.
        fs::create_dir_all(month.parent().unwrap()).unwrap();
        fs::rename(&moved, &month).unwrap();
        assert_sound(&reopen(&lib), &one, &two);
    }
}

/// A chain or a sidecar that lies apart from the rest is no lost one: nothing is made in its place,
/// and the original beside the rest is not set aside.
#[test]
fn a_set_that_is_apart_is_named_and_left() {
    for apart in ["provenance.cbor", "sidecar.cbor"] {
        let lib = TempDir::new().unwrap();
        let (ws, one, two) = library(&lib);
        let month = original(&ws, &one).parent().unwrap().to_path_buf();
        let elsewhere = lib.path().join("media").join("1999").join("1999-12");
        fs::create_dir_all(&elsewhere).unwrap();
        let name = format!("{}.{apart}", one.simple());
        fs::rename(month.join(&name), elsewhere.join(&name)).unwrap();
        drop(ws);
        let mut ws = reopen(&lib);
        let before = files(lib.path());
        let report = ws.check(true);
        assert_eq!(damage(&report), [(one, Damage::Misplaced)]);
        assert_eq!(report.findings[0].found_at, Some(elsewhere.clone()));
        assert_eq!(
            (report.findings[0].path.clone(), report.strays),
            (month.clone(), vec![])
        );
        assert!(!ws.repair(&report.findings[0]).unwrap());
        assert_eq!(files(&month), {
            let mut before = before;
            before.retain(|path, _| path.starts_with(&month));
            before
        });
        drop(ws);
        fs::rename(elsewhere.join(&name), month.join(&name)).unwrap();
        assert_sound(&reopen(&lib), &one, &two);
    }
}

/// A photo whose files a newer version wrote keeps whatever is at its original's place.
#[test]
fn nothing_replaces_the_original_of_a_newer_version() {
    let lib = TempDir::new().unwrap();
    let (mut ws, one, _) = library(&lib);
    ws.keep_newer(one);
    let place = original(&ws, &one);
    fs::rename(&place, place.with_file_name("holiday.jpg")).unwrap();
    fs::write(&place, b"a newer one").unwrap();
    let (_, returned) = repair(&ws);
    assert!(matches!(
        returned[&one],
        Err(LifecycleError::NewerVersion(_))
    ));
    let other = TempDir::new().unwrap();
    fs::write(other.path().join("copy"), ONE).unwrap();
    let copied = ws.copy_originals_from(other.path(), &BTreeSet::from([one]));
    let refused = &copied.found[&one].1;
    assert!(matches!(refused, Err(LifecycleError::NewerVersion(_))));
    let refused = ws.put_back_original(&one, &other.path().join("copy"));
    assert!(matches!(refused, Err(LifecycleError::NewerVersion(_))));
    assert_eq!(fs::read(&place).unwrap(), b"a newer one");
    assert!(ws.quarantined().is_empty());
}

/// A link that leads nowhere, a link to other bytes, a pipe and a folder at an original's place stay,
/// and none of them is waited for.
#[cfg(unix)]
#[test]
fn what_is_no_plain_file_is_named_and_stays() {
    let lib = TempDir::new().unwrap();
    let (ws, one, _) = library(&lib);
    let place = original(&ws, &one);
    let other = TempDir::new().unwrap();
    fs::write(other.path().join("copy"), ONE).unwrap();
    let elsewhere = lib.path().join("elsewhere");
    fs::write(&elsewhere, b"other bytes").unwrap();
    let pipe = |at: &Path| {
        let made = std::process::Command::new("mkfifo").arg(at).status();
        assert!(made.unwrap().success());
    };
    // A pipe in the folder that is searched is passed over too.
    pipe(&other.path().join("a pipe"));
    fs::remove_file(&place).unwrap();
    for case in 0..4 {
        match case {
            0 => std::os::unix::fs::symlink("/nowhere/at/all", &place).unwrap(),
            1 => std::os::unix::fs::symlink(&elsewhere, &place).unwrap(),
            2 => pipe(&place),
            _ => fs::create_dir(&place).unwrap(),
        }
        let kind = fs::symlink_metadata(&place).unwrap().file_type();
        let report = ws.check(true);
        assert_eq!(
            damage(&report),
            [(one, Damage::OriginalUnreadable)],
            "{case}"
        );
        let refused = ws.put_back_original(&one, &other.path().join("copy"));
        assert!(matches!(refused, Err(LifecycleError::Io(_))), "{case}");
        let copied = ws.copy_originals_from(other.path(), &BTreeSet::from([one]));
        assert!(copied.found[&one].1.is_err(), "{case}");
        let now = fs::symlink_metadata(&place).unwrap().file_type();
        assert_eq!(now, kind, "{case}");
        if kind.is_dir() {
            fs::remove_dir(&place).unwrap();
        } else {
            fs::remove_file(&place).unwrap();
        }
    }
    assert!(ws.quarantined().is_empty());
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// A file that cannot be read may be sound: nothing says that it changed, and nothing takes its place.
/// One of another size is known to have changed without a byte being read.
#[cfg(unix)]
#[test]
fn an_original_that_cannot_be_read_is_not_taken_for_a_changed_one() {
    let lib = TempDir::new().unwrap();
    let (ws, one, two) = library(&lib);
    let place = original(&ws, &one);
    set_mode(&place, 0o000);
    if fs::read(&place).is_ok() {
        return; // The superuser reads everything.
    }
    assert_eq!(damage(&ws.check(true)), [(one, Damage::OriginalUnreadable)]);
    let other = TempDir::new().unwrap();
    fs::write(other.path().join("copy"), ONE).unwrap();
    let copied = ws.copy_originals_from(other.path(), &BTreeSet::from([one]));
    assert!(copied.found[&one].1.is_err());
    assert!(ws.quarantined().is_empty());
    set_mode(&place, 0o644);
    assert_sound(&ws, &one, &two);

    fs::write(&place, b"short").unwrap();
    set_mode(&place, 0o000);
    let state = ws.original_state(ws.asset(&one).unwrap());
    assert!(matches!(state, OriginalState::Changed));
    assert_eq!(damage(&ws.check(true)), [(one, Damage::OriginalCorrupt)]);
}

/// A folder that cannot be read, and a file that may be the lost original and cannot, are named, and
/// nothing is said to be gone that may be in there.
#[cfg(unix)]
#[test]
fn what_could_not_be_read_is_named() {
    let lib = TempDir::new().unwrap();
    let (ws, one, _) = library(&lib);
    let place = original(&ws, &one);
    let renamed = place.with_file_name("holiday.jpg");
    fs::rename(&place, &renamed).unwrap();
    set_mode(&renamed, 0o000);
    if fs::read(&renamed).is_ok() {
        return; // The superuser reads everything.
    }
    let mut report = ws.check(false);
    ws.locate_originals(&mut report);
    assert_eq!(report.unread, [renamed]);
    let month = place.parent().unwrap().to_path_buf();
    drop(ws);
    set_mode(&month, 0o000);
    let ws = reopen(&lib);
    let report = ws.check(false);
    set_mode(&month, 0o755);
    assert_eq!((damage(&report), report.unread), (vec![], vec![month]));
}

/// Two photos over the same bytes: the sound one stays and is copied, and one file that turns up
/// serves both.
#[test]
fn the_same_bytes_of_another_photo_are_copied() {
    let lib = TempDir::new().unwrap();
    let (mut ws, one, two) = library(&lib);
    let album = ws.create_album("Other").unwrap();
    let twin = ws.add_to_album(&one, album).unwrap().asset_id;
    fs::remove_file(original(&ws, &twin)).unwrap();
    let (report, returned) = repair(&ws);
    assert!(returned[&twin].is_ok());
    assert_eq!(report.findings[0].found_at, Some(original(&ws, &one)));
    assert_sound(&ws, &one, &two);

    fs::remove_file(original(&ws, &twin)).unwrap();
    let place = original(&ws, &one);
    let renamed = place.with_file_name("holiday.jpg");
    fs::rename(&place, &renamed).unwrap();
    let (report, returned) = repair(&ws);
    // Both are told of the file that is there, and not of the place it goes to.
    let found: Vec<_> = report.findings.iter().map(|f| f.found_at.clone()).collect();
    assert_eq!(found, [Some(renamed.clone()), Some(renamed)]);
    assert!(returned[&one].is_ok() && returned[&twin].is_ok());
    assert_sound(&ws, &one, &two);
}

/// A photo of which every file has another name is still in the index, which says that it is gone.
#[test]
fn a_set_under_another_name_is_said_to_have_no_files() {
    let lib = TempDir::new().unwrap();
    let (ws, one, two) = library(&lib);
    let month = original(&ws, &one).parent().unwrap().to_path_buf();
    drop(ws);
    let simple = one.simple().to_string();
    let rename = |from: &str, to: &str| {
        for path in files(&month).into_keys() {
            let name = path.file_name().unwrap().to_str().unwrap();
            if name.starts_with(from) {
                fs::rename(&path, month.join(name.replacen(from, to, 1))).unwrap();
            }
        }
    };
    rename(&simple, "holiday");
    let ws = reopen(&lib);
    let before = files(&month);
    let (report, _) = repair(&ws);
    assert_eq!(damage(&report), [(one, Damage::FilesMissing)]);
    assert_eq!(report.strays.len(), 4);
    assert_eq!(files(&month), before);
    drop(ws);
    rename("holiday", &simple);
    assert_sound(&reopen(&lib), &one, &two);
}

#[test]
fn a_folder_of_the_library_is_no_other_folder() {
    let lib = TempDir::new().unwrap();
    let (_ws, _, _) = library(&lib);
    let root = lib.path();
    for own in [
        root.to_path_buf(),
        root.join("media"),
        root.join(".library"),
        root.parent().unwrap().to_path_buf(),
    ] {
        assert!(overlaps_library(root, &own).unwrap(), "{}", own.display());
    }
    let other = TempDir::new().unwrap();
    assert!(!overlaps_library(root, other.path()).unwrap());
}

/// A record that cannot be read may be sound. It is no damaged one: it stays, and nothing is made in
/// its place.
#[cfg(unix)]
#[test]
fn a_record_that_cannot_be_read_is_left() {
    for ending in ["sidecar.cbor", "provenance.cbor", "metadata.bin"] {
        let lib = TempDir::new().unwrap();
        let (ws, one, two) = library(&lib);
        let record = original(&ws, &one).with_file_name(format!("{}.{ending}", one.simple()));
        let bytes = fs::read(&record).unwrap();
        drop(ws);
        set_mode(&record, 0o000);
        if fs::read(&record).is_ok() {
            return; // The superuser reads everything.
        }
        let mut ws = reopen(&lib);
        let report = ws.check(false);
        let found: Vec<_> = report
            .findings
            .iter()
            .filter(|found| found.path == record)
            .collect();
        assert_eq!(found.len(), 1, "{ending}");
        assert_eq!(found[0].damage, Damage::RecordUnreadable, "{ending}");
        for finding in &report.findings {
            assert!(!ws.repair(finding).unwrap());
            let as_damaged = Finding {
                damage: Damage::SidecarUnreadable,
                ..finding.clone()
            };
            if ending == "sidecar.cbor" {
                assert!(!ws.repair(&as_damaged).unwrap(), "an old report");
            }
        }
        set_mode(&record, 0o644);
        assert!(ws.quarantined().is_empty());
        assert_eq!(fs::read(&record).unwrap(), bytes);
        drop(ws);
        assert_sound(&reopen(&lib), &one, &two);
    }
}

/// An original somebody renamed to the name of an unfinished write is listed and put back, and so is
/// known before the scrub could take it for one.
#[test]
fn an_original_with_the_name_of_an_unfinished_write_is_found() {
    let lib = TempDir::new().unwrap();
    let (ws, one, two) = library(&lib);
    let place = original(&ws, &one);
    let renamed = place.with_file_name(format!("{}.png.tmp", one.simple()));
    fs::rename(&place, &renamed).unwrap();
    // This one is what a write left: the original is there.
    let left = original(&ws, &two).with_file_name(format!("{}.jpg.tmp", two.simple()));
    fs::write(&left, TWO).unwrap();
    let mut report = ws.check(false);
    let strays: Vec<_> = report.strays.iter().map(|stray| &stray.path).collect();
    assert_eq!(strays, [&renamed]);
    ws.locate_originals(&mut report);
    assert_eq!(report.findings[0].found_at.as_ref(), Some(&renamed));
    assert!(repair(&ws).1[&one].is_ok());
    assert_sound(&ws, &one, &two);
}

/// An original that is lost is put back under the name its import gave it, whatever its ending is, one
/// that is also the ending of a record or of an unfinished write among them.
#[test]
fn a_lost_original_comes_back_under_the_name_of_its_import() {
    for name in [
        "a.JPG",
        "b.tmp",
        "c.cbor",
        "d.xmp",
        "e",
        "f.not kept",
        "g.xyz",
    ] {
        let lib = TempDir::new().unwrap();
        let src = TempDir::new().unwrap();
        let mut ws = fast_workspace(lib.path());
        let album = ws.create_album("Trip").unwrap();
        let file = src.path().join(name);
        let bytes: &[u8] = if name == "a.JPG" {
            ONE
        } else {
            b"no known type"
        };
        fs::write(&file, bytes).unwrap();
        let id = ws.import_asset(album, &file).unwrap();
        let place = original(&ws, &id);
        drop(ws);
        fs::remove_file(&place).unwrap();
        let ws = reopen(&lib);
        assert_eq!(original(&ws, &id), place, "{name}");
        assert!(ws.put_back_original(&id, &file).unwrap());
        drop(ws);
        let ws = reopen(&lib);
        assert_eq!(fs::read(&place).unwrap(), bytes, "{name}");
        assert_eq!(ws.check(true).findings, [], "{name}");
    }
}

/// A copy of the sealed metadata alone in another folder is no second set. The check names the one the
/// chain commits to, whichever folder it is in, and judges the photo as it always does.
#[test]
fn a_lone_copy_of_the_sealed_metadata_is_no_second_set() {
    for right in ["home", "elsewhere", "neither"] {
        let lib = TempDir::new().unwrap();
        let (mut ws, one, two) = library(&lib);
        let own = Record::SealedMetadata.path_in(original(&ws, &one).parent().unwrap(), &one);
        let elsewhere = lib.path().join("media/1999/1999-12");
        fs::create_dir_all(&elsewhere).unwrap();
        let spare = elsewhere.join(own.file_name().unwrap());
        fs::copy(&own, &spare).unwrap();
        if right != "home" {
            fs::write(&own, b"damaged").unwrap();
        }
        if right != "elsewhere" {
            fs::write(&spare, b"older").unwrap();
        }
        let report = ws.check(true);
        let month = own.parent().unwrap().to_path_buf();
        let found = (report.findings.iter()).find(|f| f.damage == Damage::FilesTwice);
        let found = found.unwrap();
        assert_eq!(
            (&found.path, found.found_at.as_ref()),
            (&month, Some(&elsewhere))
        );
        let keep = match right {
            "home" => Some(month),
            "elsewhere" => Some(elsewhere),
            _ => None,
        };
        assert_eq!(found.longer_history, keep);
        assert_eq!(
            report.findings.len(),
            if right == "neither" { 2 } else { 1 }
        );
        assert_eq!(report.originals_hashed, 2, "the originals were read");
        assert_eq!(report.strays, []);
        if right == "elsewhere" {
            fs::rename(&own, lib.path().join("aside")).unwrap();
            fs::rename(&spare, &own).unwrap();
        } else if right == "home" {
            fs::rename(&spare, lib.path().join("aside")).unwrap();
        } else {
            continue;
        }
        ws.tag_add(&two, "coast").unwrap();
        assert_sound(&ws, &one, &two);
    }
}
