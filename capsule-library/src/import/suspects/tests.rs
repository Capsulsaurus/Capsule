use std::fs;

use capsule_core::domain::ImportMode;
use tempfile::TempDir;

use super::*;
use crate::import::enrichment::SourceMetadataIndex;
use crate::import::planner::{ImportConfig, plan, plan_by_reading};
use crate::import::record::KnownSources;
use crate::import::scanner::scan;
use crate::import::steady::faults;
use crate::import::{
    CancellationToken, ImportExecutionSummary, ImportOutcome, ImportRecords, execute,
};
use crate::lifecycle::ahead::tests::{Asked, Recorded};
use crate::lifecycle::{fast_workspace, jpeg};

fn boxed(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
    let size = u32::try_from(content.len() + 8).unwrap().to_be_bytes();
    [&size, &kind[..], content].concat()
}

/// A video whose bytes differ everywhere, with an index behind them that says where the last one is.
fn video() -> Vec<u8> {
    let frames: Vec<u8> = (0..30_000_u32)
        .map(|at| (at.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let start = boxed(b"ftyp", b"isom\0\0\0\0isom");
    let last = u32::try_from(start.len() + 8 + frames.len() - 1).unwrap();
    let list = [&[0, 0, 0, 0, 0, 0, 0, 1][..], &last.to_be_bytes()].concat();
    let places = boxed(b"dinf", &boxed(b"dref", &[0; 8]));
    let table = boxed(b"stbl", &boxed(b"stco", &list));
    let track = boxed(b"mdia", &boxed(b"minf", &[places, table].concat()));
    let index = boxed(b"moov", &boxed(b"trak", &track));
    [start, boxed(b"mdat", &frames), index].concat()
}

/// The suspects that a dry run finds in `src`, by name.
fn suspects(src: &Path, workspace: &Workspace) -> BTreeMap<String, Suspect> {
    let scan = scan(&[src.to_path_buf()]).unwrap();
    let config = ImportConfig::default();
    let source = SourceMetadataIndex::empty();
    let mut plan = plan_by_reading(&scan, workspace.db(), &config, &source).unwrap();
    plan.look_for_whole_copies(workspace).unwrap();
    let suspects = plan.suspects.into_iter();
    suspects
        .map(|(path, suspect)| (path.file_name().unwrap().to_string_lossy().into(), suspect))
        .collect()
}

fn import(src: &Path, workspace: &mut Workspace) {
    let album = workspace.default_album_id();
    workspace.create_album_with_id(album, "Imports").unwrap();
    let scan = scan(&[src.to_path_buf()]).unwrap();
    let config = ImportConfig::default();
    let source = SourceMetadataIndex::empty();
    let plan = plan_by_reading(&scan, workspace.db(), &config, &source).unwrap();
    let imported = execute(
        &plan,
        workspace,
        &config,
        |_| {},
        &CancellationToken::default(),
    )
    .unwrap();
    assert_eq!(imported.imported_count(), plan.actions.len());
}

/// The owner's first case: a good file is imported, and later one that has its bytes twice.
#[test]
fn a_file_written_twice_names_the_photo_or_video_it_is_twice() {
    for (name, whole) in [("a.jpg", jpeg(320, 240, None)), ("a.mp4", video())] {
        let (lib, first, second) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        let mut workspace = fast_workspace(lib.path());
        fs::write(first.path().join(name), &whole).unwrap();
        import(first.path(), &mut workspace);
        // Whatever it is called.
        let twice = format!("other-{name}");
        fs::write(second.path().join(&twice), [&whole[..], &whole].concat()).unwrap();
        let found = suspects(second.path(), &workspace);
        let id = workspace.asset_ids()[0].to_string();
        let half = whole.len() as u64;
        let expected = Suspect {
            judgement: Judgement::Damaged(Damage::WrittenTwice { half }),
            copy_of: Some(CopyOf::Asset(id)),
        };
        assert_eq!(found, BTreeMap::from([(twice, expected)]));
    }
}

/// The owner's second case: a good copy and one that is cut short in one import, in either order.
#[test]
fn a_file_cut_short_names_the_whole_one_beside_it() {
    let workspace_at = TempDir::new().unwrap();
    let workspace = fast_workspace(workspace_at.path());
    for whole in [("jpg", jpeg(640, 480, None)), ("mp4", video())] {
        let (ext, whole) = whole;
        for (good, cut) in [("a", "b"), ("b", "a")] {
            let src = TempDir::new().unwrap();
            let at = |stem: &str| src.path().join(format!("{stem}.{ext}"));
            fs::write(at(good), &whole).unwrap();
            fs::write(at(cut), &whole[..whole.len() * 2 / 3]).unwrap();
            // One more that starts alike and is no copy.
            let mut other = whole.clone();
            let last = other.len() / 2;
            other[last] ^= 0x10;
            fs::write(at("0"), &other).unwrap();
            let found = suspects(src.path(), &workspace);
            let suspect = &found[&format!("{cut}.{ext}")];
            assert!(matches!(suspect.judgement, Judgement::Damaged(_)));
            assert_eq!(suspect.copy_of, Some(CopyOf::File(at(good))));
            assert!(!found.contains_key(&format!("{good}.{ext}")));
        }
    }
}

#[test]
fn a_file_cut_short_names_the_photo_of_its_name_in_the_library() {
    let (lib, first, second) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let mut workspace = fast_workspace(lib.path());
    let whole = jpeg(640, 480, None);
    fs::write(first.path().join("IMG_1.JPG"), &whole).unwrap();
    import(first.path(), &mut workspace);
    let cut = &whole[..whole.len() / 2];
    fs::write(second.path().join("img_1.jpg"), cut).unwrap();
    fs::write(second.path().join("img_2.jpg"), &cut[..cut.len() - 9]).unwrap();
    let found = suspects(second.path(), &workspace);
    let id = workspace.asset_ids()[0].to_string();
    assert_eq!(found["img_1.jpg"].copy_of, Some(CopyOf::Asset(id)));
    // One of another name is told of as damaged, without its copy.
    assert_eq!(found["img_2.jpg"].copy_of, None);
    assert!(matches!(
        found["img_2.jpg"].judgement,
        Judgement::Damaged(_)
    ));
}

/// A photo that was taken out of a motion photo is the beginning of it, and sound.
#[test]
fn the_beginning_of_another_file_is_no_damage() {
    let lib = TempDir::new().unwrap();
    let workspace = fast_workspace(lib.path());
    let src = TempDir::new().unwrap();
    let still = jpeg(320, 240, None);
    let motion = [&still[..], &video()].concat();
    fs::write(src.path().join("still.jpg"), &still).unwrap();
    fs::write(src.path().join("motion.jpg"), &motion).unwrap();
    // A file that is no photo or video is not judged.
    fs::write(src.path().join("notes.txt"), &still[..99]).unwrap();
    let found = suspects(src.path(), &workspace);
    let end = still.len() as u64;
    let expected = Suspect {
        judgement: Judgement::Noted(capsule_core::media::whole::Note::BytesAfterEnd { end }),
        copy_of: None,
    };
    assert_eq!(found, BTreeMap::from([("motion.jpg".to_owned(), expected)]));
}

/// To judge a file costs no second read of it.
#[test]
fn a_sound_file_is_read_once() {
    let src = TempDir::new().unwrap();
    for (name, bytes) in [("a.jpg", jpeg(640, 480, None)), ("a.mp4", video())] {
        let path = src.path().join(name);
        fs::write(&path, &bytes).unwrap();
        let before = faults::bytes_read(&path);
        assert_eq!(
            look_at(&path, &(), &Progress::default())
                .unwrap()
                .unwrap()
                .judgement,
            Judgement::Sound
        );
        assert_eq!(faults::bytes_read(&path) - before, bytes.len() as u64);
    }
}

/// What is held of a file counts against the allowance, and so does a JPEG that is decoded to judge it.
/// It is read once for all of that, and not at all if there is no room before the run is over.
#[test]
fn what_is_held_to_judge_a_file_is_allowed_first() {
    let src = TempDir::new().unwrap();
    let path = src.path().join("no end.jpg");
    let whole = jpeg(640, 480, None);
    let bytes = &whole[..whole.len() - 2];
    fs::write(&path, bytes).unwrap();
    let size = bytes.len() as u64;

    let allowance = Recorded::default();
    let looked = look_at(&path, &allowance, &Progress::default());
    assert!(looked.unwrap().unwrap().outlook.is_some());
    assert_eq!(faults::bytes_read(&path), size);
    let asked = allowance.asked();
    let [
        Asked::Take(held),
        Asked::Take(decoding),
        Asked::GiveBack(decoded),
        Asked::GiveBack(let_go),
    ] = asked[..]
    else {
        panic!("{asked:?}");
    };
    assert_eq!((held, let_go), (size, size));
    assert!(decoding >= 640 * 480 * 3, "{decoding}");
    assert_eq!(decoded, decoding);

    for granted in 0..2 {
        let over = Recorded::granting(granted);
        assert!(look_at(&path, &over, &Progress::default()).is_none());
    }
}

/// A dry run that does not read again what an earlier one read says the same of it, also when the
/// whole copy or the damaged file is all that is new.
#[test]
fn a_file_that_is_not_read_again_keeps_its_verdict() {
    let lib = TempDir::new().unwrap();
    let workspace = fast_workspace(lib.path());
    let (old, new) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let whole = video();
    let cut = old.path().join("cut.mp4");
    fs::write(&cut, &whole[..20_000]).unwrap();
    let source = SourceMetadataIndex::empty();
    let plan_of = |folders: &[&TempDir], known: KnownSources| {
        let paths: Vec<_> = folders.iter().map(|dir| dir.path().to_path_buf()).collect();
        let config = ImportConfig {
            known,
            ..ImportConfig::default()
        };
        plan_by_reading(&scan(&paths).unwrap(), workspace.db(), &config, &source).unwrap()
    };
    let first = plan_of(&[&old], KnownSources::default());
    assert_eq!(first.suspects[&cut].copy_of, None);

    let before = faults::bytes_read(&cut);
    let again = plan_of(&[&old], KnownSources::read_by(&first));
    assert_eq!(again.suspects, first.suspects);
    // The scan looks at the start of every video.
    assert!(
        faults::bytes_read(&cut) - before < 1000,
        "it was read again"
    );

    let good = new.path().join("whole.mp4");
    fs::write(&good, &whole).unwrap();
    let both = plan_of(&[&old, &new], KnownSources::read_by(&again));
    assert_eq!(both.suspects[&cut].copy_of, Some(CopyOf::File(good)));
}

/// The index still knows a photo whose original is lost. That is no whole copy.
#[test]
fn a_photo_without_its_original_is_no_whole_copy() {
    let lib = TempDir::new().unwrap();
    let mut workspace = fast_workspace(lib.path());
    let (good, bad) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let whole = video();
    fs::write(good.path().join("a.mp4"), &whole).unwrap();
    import(good.path(), &mut workspace);
    fs::write(bad.path().join("b.mp4"), [&whole[..], &whole].concat()).unwrap();
    let copy = suspects(bad.path(), &workspace)["b.mp4"].copy_of.clone();
    let Some(CopyOf::Asset(id)) = copy else {
        panic!("{copy:?}");
    };
    let original = workspace.original_path(&id.parse().unwrap()).unwrap();
    fs::remove_file(original).unwrap();
    assert_eq!(suspects(bad.path(), &workspace)["b.mp4"].copy_of, None);
}

/// A damaged file that the library has is a duplicate. The plan still knows that it is damaged, for the
/// case that the library lost it and it is imported again.
#[test]
fn a_damaged_file_that_the_library_has_keeps_its_verdict() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut workspace = fast_workspace(lib.path());
    let cut = src.path().join("cut.mp4");
    fs::write(&cut, &video()[..9_000]).unwrap();
    let all = ImportConfig {
        include_damaged: true,
        ..ImportConfig::default()
    };
    assert_eq!(run(src.path(), &mut workspace, &all).imported_count(), 1);
    let scan = scan(&[src.path().to_path_buf()]).unwrap();
    let source = SourceMetadataIndex::empty();
    let config = ImportConfig::default();
    let plan = plan_by_reading(&scan, workspace.db(), &config, &source).unwrap();
    assert!(plan.unfit.is_empty(), "it is held");
    assert!(matches!(
        plan.suspects[&cut].judgement,
        Judgement::Damaged(_)
    ));
}

/// What an import with `config` does with the files in `src`.
fn run(src: &Path, workspace: &mut Workspace, config: &ImportConfig) -> ImportExecutionSummary {
    let album = workspace.default_album_id();
    if !workspace.has_album(&album) {
        workspace.create_album_with_id(album, "Imports").unwrap();
    }
    let scan = scan(&[src.to_path_buf()]).unwrap();
    let plan = plan(&scan, workspace.db(), config).unwrap();
    execute(
        &plan,
        workspace,
        config,
        |_| {},
        &CancellationToken::default(),
    )
    .unwrap()
}

fn asset(workspace: &Workspace) -> Option<CopyOf> {
    let [id] = workspace.asset_ids()[..] else {
        panic!("one asset, not {:?}", workspace.asset_ids());
    };
    Some(CopyOf::Asset(id.to_string()))
}

/// A file of these kinds can have lost any part of its data. It is imported, and not called sound.
#[test]
fn a_kind_that_is_not_checked_is_named_by_a_plan_and_an_import() {
    let src = TempDir::new().unwrap();
    let write = |name: &str, bytes: &[u8]| fs::write(src.path().join(name), bytes).unwrap();
    write("whole.jpg", &jpeg(320, 240, None));
    write("a.PNG", b"\x89PNG\r\n\x1a\n, and nothing of the picture");
    write("a.mkv", b"\x1A\x45\xDF\xA3, and nothing of the video");
    write("b.mkv", b"\x1A\x45\xDF\xA3, and nothing of another");
    write("same.mkv", b"\x1A\x45\xDF\xA3, and nothing of another");
    write("notes.txt", b"no photo or video, so nothing is said of it");
    let expected = BTreeMap::from([("mkv".to_owned(), 2), ("png".to_owned(), 1)]);
    // Also where damaged files are taken.
    for include_damaged in [false, true] {
        let lib = TempDir::new().unwrap();
        let mut workspace = fast_workspace(lib.path());
        let found = suspects(src.path(), &workspace);
        let names: Vec<&str> = found.keys().map(String::as_str).collect();
        assert_eq!(names, ["a.PNG", "a.mkv", "b.mkv"]);
        let is_not_checked = |it: &Suspect| it.judgement == Judgement::NotChecked;
        assert!(found.values().all(is_not_checked), "{found:?}");
        let config = ImportConfig {
            include_damaged,
            ..ImportConfig::default()
        };
        let summary = run(src.path(), &mut workspace, &config);
        assert_eq!((summary.imported_count(), summary.damaged_count()), (5, 0));
        assert_eq!(summary.not_checked, expected);
        assert!(summary.damaged.is_empty());
    }
}

/// The owner's first case as two imports. The damaged file stays, is no duplicate and no photo, and
/// comes in only when that is asked for. Then it is held like any other.
#[test]
fn an_import_leaves_a_file_written_twice_until_it_is_told_to_take_it() {
    for (name, whole) in [("a.jpg", jpeg(320, 240, None)), ("a.mp4", video())] {
        let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let mut workspace = fast_workspace(lib.path());
        let config = ImportConfig::default();
        fs::write(src.path().join(name), &whole).unwrap();
        assert_eq!(run(src.path(), &mut workspace, &config).imported_count(), 1);
        let twice = src.path().join(format!("twice-{name}"));
        fs::write(&twice, [&whole[..], &whole].concat()).unwrap();

        // Also where files that an earlier run took are not read again.
        for _ in 0..2 {
            let records = ImportRecords::of(lib.path());
            let known = records.known_sources().unwrap();
            let config = ImportConfig {
                known,
                ..ImportConfig::default()
            };
            let done = run(src.path(), &mut workspace, &config);
            let counts = (done.damaged_count(), done.duplicate_count());
            assert_eq!((counts, done.error_count()), ((1, 1), 0), "{name}");
            assert_eq!(done.damaged[&twice].copy_of, asset(&workspace));
        }
        assert!(twice.exists());

        let known = ImportRecords::of(lib.path()).known_sources().unwrap();
        let all = ImportConfig {
            include_damaged: true,
            known,
            ..ImportConfig::default()
        };
        let done = run(src.path(), &mut workspace, &all);
        assert_eq!((done.imported_count(), done.damaged_count()), (1, 0));
        let done = run(src.path(), &mut workspace, &config);
        assert_eq!((done.duplicate_count(), done.damaged_count()), (2, 0));
    }
}

/// The owner's second case as one import, in either order and however the sources are handled.
#[test]
fn an_import_takes_the_whole_copy_and_leaves_the_one_cut_short() {
    let modes = [ImportMode::Copy, ImportMode::Move, ImportMode::Relocate];
    for (ext, whole) in [("jpg", jpeg(640, 480, None)), ("mp4", video())] {
        for (good, cut) in [("a", "b"), ("b", "a")] {
            for import_mode in modes {
                let dir = TempDir::new().unwrap();
                let src = dir.path().join("source");
                fs::create_dir(&src).unwrap();
                let at = |stem: &str| src.join(format!("{stem}.{ext}"));
                fs::write(at(good), &whole).unwrap();
                fs::write(at(cut), &whole[..whole.len() * 2 / 3]).unwrap();
                let mut workspace = fast_workspace(&dir.path().join("library"));
                let config = ImportConfig {
                    import_mode,
                    ..ImportConfig::default()
                };
                let done = run(&src, &mut workspace, &config);
                assert_eq!((done.imported_count(), done.damaged_count()), (1, 1));
                let named = &done.damaged[&at(cut)];
                assert_eq!(named.copy_of, asset(&workspace), "{ext} {import_mode:?}");
                let left = fs::read(at(cut)).unwrap();
                assert_eq!(left, whole[..whole.len() * 2 / 3]);
                assert_eq!(at(good).exists(), import_mode != ImportMode::Relocate);
            }
        }
    }
}

/// A damaged JPEG does not keep its RAW out, and a sidecar waits for the photo it is of.
#[test]
fn what_is_beside_a_damaged_file_is_imported_without_it() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut workspace = fast_workspace(lib.path());
    let whole = jpeg(640, 480, None);
    let cut = &whole[..whole.len() / 2];
    for (name, bytes) in [
        ("pair.jpg", cut),
        ("pair.arw", b"the raw"),
        ("alone.jpg", &cut[..cut.len() - 9]),
        ("alone.xmp", b"<alone/>"),
    ] {
        fs::write(src.path().join(name), bytes).unwrap();
    }
    let done = run(src.path(), &mut workspace, &ImportConfig::default());
    assert_eq!((done.imported_count(), done.damaged_count()), (1, 2));
    assert_eq!((done.beside_damaged_count(), done.error_count()), (1, 0));
    assert_eq!(workspace.asset_ids().len(), 1);
    assert_eq!(done.damaged.len(), 2);
    assert!(done.damaged.values().all(|file| file.copy_of.is_none()));
}

/// After a run that relocates, the record alone tells what a file belongs to. A whole copy in the place
/// of a damaged one, or of one with only zero bytes, still joins its RAW.
#[cfg(unix)]
#[test]
fn a_whole_copy_in_the_place_of_a_damaged_file_joins_what_was_relocated() {
    let whole = jpeg(640, 480, None);
    let twice = [&whole[..], &whole].concat();
    for bad in [&whole[..whole.len() / 2], &twice, &[0; 9_000]] {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("source");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("pair.arw"), b"the raw").unwrap();
        fs::write(src.join("pair.jpg"), bad).unwrap();
        let mut workspace = fast_workspace(&dir.path().join("library"));
        let config = ImportConfig {
            import_mode: ImportMode::Relocate,
            ..ImportConfig::default()
        };
        assert_eq!(run(&src, &mut workspace, &config).imported_count(), 1);
        assert_eq!(run(&src, &mut workspace, &config).imported_count(), 0);

        fs::write(src.join("pair.jpg"), &whole).unwrap();
        let done = run(&src, &mut workspace, &config);
        assert_eq!((done.imported_count(), done.not_joined), (1, vec![]));
        let stack = |id| {
            let asset = workspace.asset(id).unwrap();
            asset.sidecar.stack_membership.get().cloned().flatten()
        };
        let ids = workspace.asset_ids();
        let stacks: Vec<_> = ids.iter().map(|id| stack(id).unwrap().stack_id).collect();
        assert_eq!(stacks.len(), 2);
        assert_eq!(stacks[0], stacks[1]);
    }
}

/// Only what is whole is named, because a person may delete the damaged file for it. An original that
/// was cut short or changed in the library is not.
#[test]
fn an_original_that_was_cut_short_is_no_whole_copy() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut workspace = fast_workspace(lib.path());
    let whole = video();
    let config = ImportConfig::default();
    let good = src.path().join("a.mp4");
    fs::write(&good, &whole).unwrap();
    assert_eq!(run(src.path(), &mut workspace, &config).imported_count(), 1);
    let original = workspace.original_path(&workspace.asset_ids()[0]).unwrap();
    let mut permissions = fs::metadata(&original).unwrap().permissions();
    #[expect(clippy::permissions_set_readonly_false, reason = "a file of the test")]
    permissions.set_readonly(false);
    fs::set_permissions(&original, permissions).unwrap();

    // Of the right length with other bytes, no copy is named without the source, before and after a run.
    let mut rotten = whole.clone();
    rotten[5_000] ^= 1;
    let twice = src.path().join("twice.mp4");
    fs::write(&twice, [&whole[..], &whole].concat()).unwrap();
    let elsewhere = TempDir::new().unwrap();
    let away = elsewhere.path().join("a.mp4");
    fs::rename(&good, &away).unwrap();
    for bad in [&rotten[..], &whole[..20_000]] {
        fs::write(&original, bad).unwrap();
        assert_eq!(suspects(src.path(), &workspace)["twice.mp4"].copy_of, None);
        let done = run(src.path(), &mut workspace, &config);
        assert_eq!(done.damaged[&twice].copy_of, None);
    }

    // With the good file there the import repairs the original, which then is a whole copy.
    fs::rename(&away, &good).unwrap();
    let done = run(src.path(), &mut workspace, &config);
    assert_eq!(fs::read(&original).unwrap(), whole);
    assert_eq!(done.damaged[&twice].copy_of, asset(&workspace));

    // A longer part of the same video holds all of a shorter one and is not whole either.
    fs::remove_file(&twice).unwrap();
    fs::write(&original, &whole[..20_000]).unwrap();
    fs::write(&good, &whole[..9_000]).unwrap();
    let done = run(src.path(), &mut workspace, &config);
    assert_eq!(done.damaged[&good].copy_of, None);
    fs::write(&original, &whole).unwrap();
    let done = run(src.path(), &mut workspace, &config);
    assert_eq!(done.damaged[&good].copy_of, asset(&workspace));
}

/// Whoever is told of a whole copy clears the source, and the trash is emptied after that.
#[test]
fn a_photo_in_the_trash_is_no_whole_copy() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut workspace = fast_workspace(lib.path());
    let whole = video();
    let file = src.path().join("a.mp4");
    fs::write(&file, &whole).unwrap();
    import(src.path(), &mut workspace);
    let id = workspace.asset_ids()[0];
    let held = asset(&workspace);
    for damaged in [[&whole[..], &whole].concat(), whole[..20_000].to_vec()] {
        fs::write(&file, damaged).unwrap();
        assert_eq!(suspects(src.path(), &workspace)["a.mp4"].copy_of, held);
        workspace.soft_delete(&id, 30).unwrap();
        assert_eq!(suspects(src.path(), &workspace)["a.mp4"].copy_of, None);
        let done = run(src.path(), &mut workspace, &ImportConfig::default());
        assert_eq!(done.damaged[&file].copy_of, None);
        workspace.restore(&id).unwrap();
        assert_eq!(suspects(src.path(), &workspace)["a.mp4"].copy_of, held);
        let done = run(src.path(), &mut workspace, &ImportConfig::default());
        assert_eq!(done.damaged[&file].copy_of, held);
    }
}

/// The library may have the same bytes a second time, outside the trash.
#[test]
fn a_photo_is_named_although_one_with_its_bytes_is_in_the_trash() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut workspace = fast_workspace(lib.path());
    let whole = video();
    let file = src.path().join("a.mp4");
    fs::write(&file, &whole).unwrap();
    import(src.path(), &mut workspace);
    let album = workspace.default_album_id();
    workspace.import_asset(album, &file).unwrap();
    let ids = workspace.asset_ids();
    assert_eq!(ids.len(), 2);
    for damaged in [[&whole[..], &whole].concat(), whole[..20_000].to_vec()] {
        fs::write(&file, damaged).unwrap();
        for (trashed, kept) in [(ids[0], ids[1]), (ids[1], ids[0])] {
            workspace.soft_delete(&trashed, 30).unwrap();
            let named = Some(CopyOf::Asset(kept.to_string()));
            assert_eq!(suspects(src.path(), &workspace)["a.mp4"].copy_of, named);
            let done = run(src.path(), &mut workspace, &ImportConfig::default());
            assert_eq!(done.damaged[&file].copy_of, named);
            workspace.restore(&trashed).unwrap();
        }
    }
}

/// The whole file at the source is the copy, and not the photo in the trash that it is a duplicate of.
#[test]
fn a_whole_file_at_the_source_is_named_and_not_its_photo_in_the_trash() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut workspace = fast_workspace(lib.path());
    let whole = video();
    let good = src.path().join("a.mp4");
    fs::write(&good, &whole).unwrap();
    import(src.path(), &mut workspace);
    workspace
        .soft_delete(&workspace.asset_ids()[0], 30)
        .unwrap();
    fs::write(src.path().join("cut.mp4"), &whole[..20_000]).unwrap();
    fs::write(src.path().join("twice.mp4"), [&whole[..], &whole].concat()).unwrap();
    let told = suspects(src.path(), &workspace);
    let done = run(src.path(), &mut workspace, &ImportConfig::default());
    assert_eq!(done.damaged.len(), 2);
    for name in ["cut.mp4", "twice.mp4"] {
        let named = Some(CopyOf::File(good.clone()));
        assert_eq!(told[name].copy_of, named, "{name}");
        assert_eq!(done.damaged[&src.path().join(name)].copy_of, named);
    }
}

/// A damaged file that was taken as it is, and whose photo is in the trash now. It is told as that, by
/// the plan and by every mode, and no mode takes the file.
#[test]
fn a_damaged_file_whose_photo_is_in_the_trash_is_told_as_that() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut workspace = fast_workspace(lib.path());
    let cut = src.path().join("cut.mp4");
    fs::write(&cut, &video()[..9_000]).unwrap();
    let all = ImportConfig {
        include_damaged: true,
        ..ImportConfig::default()
    };
    assert_eq!(run(src.path(), &mut workspace, &all).imported_count(), 1);
    let asset = workspace.asset_ids()[0];
    workspace.soft_delete(&asset, 30).unwrap();

    let in_trash = |it: &ImportOutcome| matches!(it, ImportOutcome::DuplicateInTrash { asset_id } if *asset_id == asset);
    let scan = scan(&[src.path().to_path_buf()]).unwrap();
    let source = SourceMetadataIndex::empty();
    let mut plan =
        plan_by_reading(&scan, workspace.db(), &ImportConfig::default(), &source).unwrap();
    plan.look_at_held(&workspace).unwrap();
    assert!(plan.unfit.is_empty(), "it is held");
    assert!(plan.lost.get(&cut).is_some_and(in_trash), "{:?}", plan.lost);

    for mode in [ImportMode::Copy, ImportMode::Move, ImportMode::Relocate] {
        for include_damaged in [false, true] {
            let config = ImportConfig {
                import_mode: mode,
                include_damaged,
                ..ImportConfig::default()
            };
            let done = run(src.path(), &mut workspace, &config);
            let [(path, told)] = &done.outcomes[..] else {
                panic!("{:?}", done.outcomes);
            };
            assert!(path == &cut && in_trash(told), "{mode:?}: {told:?}");
            assert_eq!(done.held_sources(), [], "nothing for a Move to release");
            assert_eq!(fs::read(&cut).unwrap(), &video()[..9_000]);
            assert!(workspace.is_trashed(&asset));
        }
    }
}

/// A damaged file that the library was told to take is no whole copy of one that has it twice.
#[test]
fn a_damaged_photo_of_the_library_is_no_whole_copy() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut workspace = fast_workspace(lib.path());
    let cut = &video()[..9_000];
    let file = src.path().join("a.mp4");
    fs::write(&file, cut).unwrap();
    let all = ImportConfig {
        include_damaged: true,
        ..ImportConfig::default()
    };
    assert_eq!(run(src.path(), &mut workspace, &all).imported_count(), 1);
    fs::write(&file, [cut, cut].concat()).unwrap();
    assert_eq!(suspects(src.path(), &workspace)["a.mp4"].copy_of, None);
    let done = run(src.path(), &mut workspace, &ImportConfig::default());
    assert_eq!(done.damaged[&file].copy_of, None);
}
