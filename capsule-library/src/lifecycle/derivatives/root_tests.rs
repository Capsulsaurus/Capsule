//! The derivatives are a tree of their own: what happens to it costs no original and no record, and
//! what happens to `media/` does not reach it.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use walkdir::WalkDir;

use super::super::FAST_PARAMS;
use super::super::reseal::tests::record_receipt;
use super::tests::{jpeg, pictures_of, record_of, workspace};
use super::*;
use crate::import::CancellationToken;
use crate::library::media_name::Record;
use crate::lifecycle::IntegrityReport;
use crate::utils::power_cut::{Disk, Kept, steps_of};

/// Every file below `dir`, with its bytes.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let files = WalkDir::new(dir).into_iter().map(|entry| entry.unwrap());
    let files = files.filter(|entry| !entry.file_type().is_dir());
    files
        .map(|entry| (entry.path().to_owned(), fs::read(entry.path()).unwrap()))
        .collect()
}

fn import(ws: &mut Workspace, album: Uuid, dir: &Path, n: u32) -> Uuid {
    let path = dir.join(format!("{n}.jpg"));
    fs::write(&path, jpeg(3200, 40 + n, None)).unwrap();
    ws.import_asset(album, &path).unwrap()
}

fn run(ws: &Workspace) -> MissingDerivatives {
    ws.make_missing_derivatives(&CancellationToken::new(), |_| ())
        .unwrap()
}

fn has_both(ws: &Workspace, id: &Uuid) -> bool {
    [DerivativeRole::Thumbnail, DerivativeRole::Preview]
        .into_iter()
        .all(|role| ws.stored_derivative(id, role).unwrap().is_some())
}

fn open(root: &Path) -> Workspace {
    Workspace::open(root, b"passphrase", FAST_PARAMS).unwrap()
}

/// What can become of the tree, and how it is made usable again where that takes a person.
type Loss = (&'static str, fn(&Path), fn(&Path));

const LOSSES: [Loss; 5] = [
    ("missing", |root| fs::remove_dir_all(root).unwrap(), |_| ()),
    (
        "empty",
        |root| {
            fs::remove_dir_all(root).unwrap();
            fs::create_dir(root).unwrap();
        },
        |_| (),
    ),
    (
        "damaged",
        |root| {
            for path in tree(root).into_keys() {
                fs::write(path, b"rot").unwrap();
            }
        },
        |_| (),
    ),
    (
        "a file, so that nobody can read or write it",
        |root| {
            fs::remove_dir_all(root).unwrap();
            fs::write(root, b"no folder").unwrap();
        },
        |root| fs::remove_file(root).unwrap(),
    ),
    #[cfg(unix)]
    (
        "a link to a disk that is not there",
        |root| {
            fs::remove_dir_all(root).unwrap();
            std::os::unix::fs::symlink("/nowhere/at/all", root).unwrap();
        },
        |root| fs::remove_file(root).unwrap(),
    ),
];

/// Whatever became of the tree, the library opens, finds nothing wrong, reads and sends its originals
/// and takes new ones; `media/` keeps every byte; and a run makes all of it again.
#[test]
fn a_lost_tree_costs_no_original_and_is_filled_again() {
    for (what, lose, mend) in LOSSES {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("library");
        let (mut ws, album) = workspace(&library);
        let id = import(&mut ws, album, dir.path(), 0);
        // A server may have this one's pictures once it was handed over. Its record is in `media/`, so
        // its chains go on from there.
        let sent = import(&mut ws, album, dir.path(), 1);
        run(&ws);
        assert!(has_both(&ws, &id));
        let root = ws.derivatives.path().to_path_buf();
        drop(ws);
        let media = tree(&library.join("media"));

        lose(&root);
        let mut ws = open(&library);
        assert_eq!(ws.asset_ids(), [id, sent], "{what}");
        assert_eq!(ws.check(true).findings, [], "{what}");
        assert_eq!(ws.check(true).unread, [] as [PathBuf; 0], "{what}");
        for role in [DerivativeRole::Thumbnail, DerivativeRole::Preview] {
            assert_eq!(ws.stored_derivative(&id, role).unwrap(), None, "{what}");
        }
        assert!(
            without_codecs(|| ws.upload_bundle(&sent))
                .unwrap()
                .original
                .size()
                > 0
        );
        crate::library::rebuild_index(&ws.library).unwrap();
        assert_eq!(tree(&library.join("media")), media, "{what}");

        let later = import(&mut ws, album, dir.path(), 2);
        assert!(
            ws.original_path(&later).is_some_and(|path| path.exists()),
            "{what}"
        );
        mend(&root);
        run(&ws);
        assert!(
            [id, sent, later].iter().all(|id| has_both(&ws, id)),
            "{what}"
        );
        assert_eq!(run(&ws).complete, 3, "{what}");
        let now = tree(&library.join("media"));
        for (path, bytes) in &media {
            if *path == record_of(&ws, &sent) {
                assert!(now[path][1..].starts_with(&bytes[1..]), "{what}");
            } else if *path != record_of(&ws, &id) {
                assert_eq!(now[path], *bytes, "{what}: {}", path.display());
            }
        }
    }
}

/// The record of a photo that a server may have is treated as lost when it is damaged: a second chain
/// is not begun. One that was never sent gets its pictures again.
#[test]
fn a_damaged_record_of_a_sent_photo_begins_no_second_chain() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let (sent, own) = (
        import(&mut ws, album, dir.path(), 0),
        import(&mut ws, album, dir.path(), 1),
    );
    run(&ws);
    record_receipt(&ws, sent);
    for id in [sent, own] {
        fs::write(record_of(&ws, &id), b"rot").unwrap();
    }
    let report = run(&ws);
    assert_eq!((report.made, report.maybe_sent), (1, 1));
    assert_eq!(fs::read(record_of(&ws, &sent)).unwrap(), b"rot");
    assert!(has_both(&ws, &own));
}

/// A purge takes the pictures of every tier. Where it cannot see them it removes nothing, says so and
/// is done again later, rather than leave a picture of a photo that is gone.
#[test]
fn a_purge_that_cannot_see_the_pictures_removes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library");
    let (mut ws, album) = workspace(&library);
    let id = import(&mut ws, album, dir.path(), 0);
    run(&ws);
    let (original, root) = (
        ws.original_path(&id).unwrap(),
        ws.derivatives.path().to_owned(),
    );
    ws.soft_delete(&id, 30).unwrap();
    let aside = library.join("aside");
    fs::rename(&root, &aside).unwrap();
    fs::write(&root, b"no folder").unwrap();

    assert!(matches!(ws.purge(&id), Err(LifecycleError::Io(_))));
    assert!(original.exists());

    fs::remove_file(&root).unwrap();
    fs::rename(&aside, &root).unwrap();
    // The purge was begun, so the next open ends it.
    drop(ws);
    let ws = open(&library);
    assert!(ws.asset(&id).is_none() && !original.exists());
    assert_eq!(tree(&root), BTreeMap::new());
}

/// A purge goes on without the tree and says that it found no pictures. Once the tree is back, a check
/// names them and a repair removes them, wherever in the tree they are, and nothing else.
#[test]
fn pictures_a_purge_did_not_find_go_with_a_repair() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library");
    let (mut ws, album) = workspace(&library);
    let ids: Vec<Uuid> = (0..4)
        .map(|n| import(&mut ws, album, dir.path(), n))
        .collect();
    run(&ws);
    let root = ws.derivatives.path().to_owned();
    for id in &ids[..3] {
        ws.soft_delete(id, 30).unwrap();
    }
    assert!(!ws.purge(&ids[0]).unwrap().pictures_not_found);
    let aside = library.join("aside");
    fs::rename(&root, &aside).unwrap();
    assert!(ws.purge(&ids[1]).unwrap().pictures_not_found);
    // The empty folder a disk is mounted on.
    fs::create_dir(&root).unwrap();
    assert!(ws.purge(&ids[2]).unwrap().pictures_not_found);
    fs::remove_dir(&root).unwrap();
    fs::rename(&aside, &root).unwrap();

    let of = |id: &Uuid| {
        let simple = id.simple().to_string();
        let mut files = tree(&root);
        files.retain(|path, _| path.to_string_lossy().contains(&simple));
        files.into_keys().collect::<Vec<_>>()
    };
    // As after the folder of a month was moved by hand.
    let elsewhere = root.join("1999");
    fs::create_dir_all(&elsewhere).unwrap();
    let moved = of(&ids[2]).remove(0);
    fs::rename(&moved, elsewhere.join(moved.file_name().unwrap())).unwrap();
    let of_the_user = of(&ids[1])[0].with_file_name("holiday.jpg");
    fs::write(&of_the_user, b"mine").unwrap();
    let held = of(&ids[3]);
    assert_eq!(held.len(), 2);

    drop(ws);
    let ws = open(&library);
    let report = ws.check(false);
    let mut expected = [of(&ids[1]), of(&ids[2])].concat();
    expected.sort();
    assert_eq!(expected.len(), 4);
    let named = report.purged_pictures.iter().map(|p| p.path.clone());
    assert_eq!(named.collect::<Vec<_>>(), expected);
    assert_eq!(report.strays.len(), 1);
    assert_eq!(report.findings, []);

    assert_eq!(ws.remove_purged_pictures(&report), expected);
    let left: Vec<_> = tree(&root).into_keys().collect();
    let mut kept = [held, vec![of_the_user]].concat();
    kept.sort();
    assert_eq!(left, kept);
    assert_eq!(ws.check(false).purged_pictures, []);
}

/// A picture stays while its photo is held, while anything but the chain of a purge says that it may
/// be, and while a part of the library cannot be read.
#[test]
fn a_picture_goes_only_when_its_photo_is_known_to_be_purged() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library");
    let (mut ws, album) = workspace(&library);
    let id = import(&mut ws, album, dir.path(), 0);
    let held = import(&mut ws, album, dir.path(), 1);
    run(&ws);
    let root = ws.derivatives.path().to_owned();
    let month = ws.dir_of(ws.asset(&id).unwrap());
    let sidecar = Record::Sidecar.path_in(&month, &id);
    let kept_sidecar = fs::read(&sidecar).unwrap();
    // The held photo has its pictures in another month, where they are strays.
    let elsewhere = root.join("1999");
    fs::create_dir_all(&elsewhere).unwrap();
    let simple = held.simple().to_string();
    for path in tree(&root).into_keys() {
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if name.starts_with(&simple) {
            fs::rename(&path, elsewhere.join(name)).unwrap();
        }
    }
    ws.soft_delete(&id, 30).unwrap();
    let aside = library.join("aside");
    fs::rename(&root, &aside).unwrap();
    ws.purge(&id).unwrap();
    fs::rename(&aside, &root).unwrap();
    drop(ws);
    let purged_pictures = || {
        let report = open(&library).check(false);
        report.purged_pictures.len()
    };
    // Those of the held photo are never among them.
    assert_eq!(purged_pictures(), 2);

    let in_another_month = library.join("media/1999/1999-01");
    fs::create_dir_all(&in_another_month).unwrap();
    for (what, path, bytes) in [
        (
            "a sidecar that cannot be read",
            Record::Sidecar.path_in(&in_another_month, &id),
            &b"rot"[..],
        ),
        (
            "a whole sidecar",
            Record::Sidecar.path_in(&in_another_month, &id),
            &kept_sidecar,
        ),
        (
            "sealed metadata, which a purge removes",
            Record::SealedMetadata.path_in(&month, &id),
            b"rot",
        ),
        (
            "an original",
            in_another_month.join(format!("{}.jpg", id.simple())),
            b"photo",
        ),
        (
            "a second chain",
            Record::Chain.path_in(&in_another_month, &id),
            b"rot",
        ),
    ] {
        fs::write(&path, bytes).unwrap();
        assert_eq!(purged_pictures(), 0, "{what}");
        fs::remove_file(&path).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let set_mode = |mode| {
            fs::set_permissions(&in_another_month, fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o000);
        // The superuser reads everything.
        if fs::read_dir(&in_another_month).is_err() {
            assert_eq!(purged_pictures(), 0, "a folder that cannot be read");
        }
        set_mode(0o755);
    }
    // Without a readable chain nothing says that the photo was purged.
    let chain = Record::Chain.path_in(&month, &id);
    let whole = fs::read(&chain).unwrap();
    fs::write(&chain, b"rot").unwrap();
    assert_eq!(purged_pictures(), 0);
    fs::write(&chain, whole).unwrap();

    let ws = open(&library);
    let report = ws.check(false);
    let mut of_held = report.clone();
    of_held.purged_pictures = report.strays.clone();
    assert_eq!(of_held.purged_pictures.len(), 2);
    assert_eq!(ws.remove_purged_pictures(&of_held), [] as [PathBuf; 0]);
    assert_eq!(ws.remove_purged_pictures(&report).len(), 2);
}

/// A photo in the trash that lost every file but its chain was not purged, and its picture may be all
/// that is left of it.
#[test]
fn the_last_picture_of_a_photo_in_the_trash_stays() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library");
    let (mut ws, album) = workspace(&library);
    let id = import(&mut ws, album, dir.path(), 0);
    run(&ws);
    ws.soft_delete(&id, 30).unwrap();
    let month = ws.dir_of(ws.asset(&id).unwrap());
    let pictures = tree(ws.derivatives.path());
    drop(ws);
    let chain = Record::Chain.path_in(&month, &id);
    for path in tree(&library.join("media")).into_keys() {
        if path != chain {
            fs::remove_file(path).unwrap();
        }
    }

    let ws = open(&library);
    let report = ws.check(false);
    assert_eq!(report.purged_pictures, []);
    assert_eq!(report.strays.len(), pictures.len());
    let forced = IntegrityReport {
        purged_pictures: report.strays,
        ..IntegrityReport::default()
    };
    assert_eq!(ws.remove_purged_pictures(&forced), [] as [PathBuf; 0]);
    assert_eq!(tree(ws.derivatives.path()), pictures);
}

/// The clean-up of each tree removes what a write left in it, and no other file of either.
#[test]
fn each_tree_is_cleaned_up_alone() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library");
    let (mut ws, album) = workspace(&library);
    let id = import(&mut ws, album, dir.path(), 0);
    let pictures = pictures_of(&ws, &id);
    let simple = id.simple();
    let left = [
        pictures.join(format!("{simple}.preview.avif.tmp")),
        pictures.join(format!("{simple}.poster.webm.tmp")),
        record_of(&ws, &id).with_extension("cbor.tmp"),
    ];
    let of_the_user = [
        pictures.join("holiday.jpg"),
        pictures.join(format!("{simple}.jpg.tmp")),
        library
            .join("media")
            .join(format!("{simple}.preview.avif.tmp")),
    ];
    let trees = || {
        let mut files = tree(&library.join("media"));
        files.extend(tree(&library.join("derivatives")));
        files
    };
    let before = trees();
    for path in left.iter().chain(&of_the_user) {
        fs::write(path, b"left").unwrap();
    }
    drop(ws);
    let scrub = |now: i64| {
        let mut config = capsule_core::sidecar::LibraryConfigCbor::new("a", 0);
        crate::library::scrub::startup_scrub(&library, &mut config, now).unwrap();
    };
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let now = i64::try_from(now.unwrap().as_secs()).unwrap();
    scrub(now);
    assert!(left.iter().all(|path| path.exists()), "a write may go on");
    scrub(now + i64::try_from(Duration::from_secs(600).as_secs()).unwrap());
    assert!(!left.iter().any(|path| path.exists()));
    let mut after = trees();
    for path in &of_the_user {
        assert_eq!(after.remove(path).as_deref(), Some(&b"left"[..]));
    }
    assert_eq!(after, before);
}

/// With the tree on another file system everything works as before. A lost original that lies in it is
/// shown and not taken from there, because no file is renamed from one tree to the other.
#[cfg(target_os = "linux")]
#[test]
fn the_tree_can_be_on_another_file_system() {
    use std::os::unix::fs::{MetadataExt as _, symlink};

    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir_in("/dev/shm").unwrap();
    let device = |path: &Path| fs::metadata(path).unwrap().dev();
    if device(dir.path()) == device(other.path()) {
        return;
    }
    let library = dir.path().join("library");
    let (mut ws, album) = workspace(&library);
    symlink(other.path(), ws.derivatives.path()).unwrap();
    let id = import(&mut ws, album, dir.path(), 0);
    run(&ws);
    assert!(has_both(&ws, &id));
    assert!(!tree(other.path()).is_empty());
    assert!(ws.upload_bundle(&id).unwrap().derivatives.len() > 1);
    assert!(crate::lifecycle::overlaps_library(&library, other.path()).unwrap());

    let original = ws.original_path(&id).unwrap();
    let inside = pictures_of(&ws, &id).join("lost.jpg");
    fs::copy(&original, &inside).unwrap();
    fs::remove_file(&original).unwrap();
    let mut report = ws.check(false);
    let located = ws.locate_originals(&mut report);
    assert!(ws.return_originals(located).is_empty());
    assert_eq!(report.strays.len(), 1);
    fs::copy(&inside, &original).unwrap();
    fs::remove_file(&inside).unwrap();

    ws.soft_delete(&id, 30).unwrap();
    ws.purge(&id).unwrap();
    assert_eq!(tree(other.path()), BTreeMap::new());
}

/// What stands at a path: which file it is, when it was last changed in any way, and its bytes.
#[cfg(unix)]
fn stands(dir: &Path) -> BTreeMap<PathBuf, (u64, i64, i64, Vec<u8>)> {
    use std::os::unix::fs::MetadataExt as _;
    let with_state = |(path, bytes): (PathBuf, Vec<u8>)| {
        let meta = fs::symlink_metadata(&path).unwrap();
        (path, (meta.ino(), meta.ctime(), meta.ctime_nsec(), bytes))
    };
    tree(dir).into_iter().map(with_state).collect()
}

/// Adding derivatives to a library adds pictures to `derivatives/` and entries to the record of each
/// photo. No other file of `media/` changes, no original is written, renamed or given another time,
/// and every entry that was in the record stays in its place byte for byte. The record is replaced as
/// a whole: the new one is on the disk before it takes the name.
#[cfg(unix)]
#[test]
fn adding_derivatives_only_adds_to_the_record() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library");
    let (mut ws, album) = workspace(&library);
    // A thumbnail, whose preview is left for later, and one that has nothing yet.
    let first = import(&mut ws, album, dir.path(), 0);
    let bare = without_codecs(|| import(&mut ws, album, dir.path(), 1));
    let records = [record_of(&ws, &first), record_of(&ws, &bare)];
    let begun = {
        let mut record = DerivativeRecord::read(records[0].parent().unwrap(), first).unwrap();
        record.remove(|role| role == DerivativeRole::Preview);
        record.encode().unwrap()
    };
    fs::write(&records[0], &begun).unwrap();
    assert!(!records[1].exists());
    let media = library.join("media");
    let before = stands(&media);

    let disk = Disk::read(&media).unwrap();
    let (report, steps) = steps_of(&media, || run(&ws));
    assert_eq!(report.made, 2);

    let mut after = stands(&media);
    let now = records.each_ref().map(|path| after.remove(path).unwrap().3);
    let mut others = before.clone();
    others.remove(&records[0]);
    assert_eq!(after, others, "nothing else in `media/` changed");
    let head = usize::from(begun[0] - 0x80);
    assert!(usize::from(now[0][0] - 0x80) > head);
    assert!(now[0][1..].starts_with(&begun[1..]), "every entry stayed");

    // Whenever the power fails, each record is the old one or the new one, whole.
    for (path, new) in records.iter().zip(&now) {
        let old = before.get(path).map(|(.., bytes)| bytes);
        let flushed = disk.after(&steps, Kept::Flushed);
        assert_eq!(
            flushed.get(path),
            Some(new),
            "every step is known, and all is flushed"
        );
        for (at, kept) in (0..=steps.len()).flat_map(|at| Kept::EACH.map(|kept| (at, kept))) {
            let left = disk.after(&steps[..at], kept);
            let left = left.get(path);
            assert!(
                left == old || left == Some(new),
                "after {at} steps, {kept:?}"
            );
        }
    }
}

/// An import that finds a record under the id of its photo adds to it. It leaves one that cannot be
/// read alone.
#[test]
fn storing_derivatives_keeps_what_a_record_has() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), 0);
    let (path, asset) = (record_of(&ws, &id), ws.asset(&id).unwrap());
    let had = fs::read(&path).unwrap();
    let made = GeneratedDerivative {
        tier: DerivativeTier::Preview,
        format: DerivativeFormat::Original,
        bytes: Vec::new(),
        manifest: DerivativeRecord::read(path.parent().unwrap(), id)
            .unwrap()
            .manifests()[0]
            .clone(),
    };
    ws.persist_derivatives(asset, std::slice::from_ref(&made));
    let has = fs::read(&path).unwrap();
    assert_eq!(has[0], had[0] + 1);
    assert!(has[1..].starts_with(&had[1..]));

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    ws.persist_derivatives(asset, &[made]);
    assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
    assert!(path.is_dir());
}

/// A tier that a newer version went on with is left to it: nothing of it is made, counted as lacking or
/// taken out, not even where the picture this version knows of it is torn.
#[test]
fn a_tier_that_a_newer_version_went_on_with_is_left_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), 0);
    run(&ws);
    let path = record_of(&ws, &id);
    let known = fs::read(&path).unwrap();
    // The same entries, as if a later schema had signed them.
    let mut later = known.clone();
    let schema = b"derivative-manifest/v1";
    while let Some(at) = later
        .windows(schema.len())
        .position(|bytes| bytes == schema)
    {
        later[at + schema.len() - 1] = b'2';
    }
    let both = [&[known[0] + (later[0] - 0x80)], &known[1..], &later[1..]].concat();
    for picture in tree(ws.derivatives.path()).into_keys() {
        fs::write(picture, b"torn").unwrap();
    }
    for record in [later, both] {
        fs::write(&path, &record).unwrap();
        assert_eq!(run(&ws).complete, 1);
        ws.make_missing_before_upload(ws.asset(&id).unwrap());
        assert_eq!(fs::read(&path).unwrap(), record);
        let gaps = ws.derivative_gaps(ws.asset(&id).unwrap(), true);
        assert_eq!(gaps, Ok((Vec::new(), false)));
    }
    assert!(
        tree(ws.derivatives.path())
            .into_values()
            .all(|bytes| bytes == b"torn")
    );
}

/// When another tier of the photo is made, the entries this version knows of a tier that a newer
/// version went on with stay, although their picture is torn: nothing here can put another in place.
#[test]
fn making_one_tier_keeps_the_entries_of_another_that_is_newer() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), 0);
    run(&ws);
    let path = record_of(&ws, &id);
    let record = DerivativeRecord::read(path.parent().unwrap(), id).unwrap();
    let mut manifests = record.manifests();
    manifests.retain(|manifest| manifest.core.role == DerivativeRole::Thumbnail);
    let known = DerivativeRecord::of(&manifests).encode().unwrap();
    let schema = b"derivative-manifest/v1";
    let at = known.windows(schema.len()).position(|b| b == schema);
    let mut later = known.clone();
    later[at.unwrap() + schema.len() - 1] = b'2';
    let entries = [&known[1..], &later[1..]].concat();
    assert_eq!(known[0], 0x81);
    fs::write(&path, [&[0x82], &entries[..]].concat()).unwrap();
    for picture in tree(ws.derivatives.path()).into_keys() {
        fs::write(picture, b"torn").unwrap();
    }

    run(&ws);
    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes[0], 0x83, "a preview was added");
    assert!(bytes[1..].starts_with(&entries));
}
