use std::fs;

use tempfile::TempDir;

use super::*;
use crate::import::enrichment::SourceMetadataIndex;
use crate::import::planner::{ImportConfig, plan_by_reading};
use crate::import::record::KnownSources;
use crate::import::scanner::scan;
use crate::import::steady::faults;
use crate::import::{CancellationToken, execute};
use crate::lifecycle::{fast_workspace, jpeg};

fn boxed(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
    let size = u32::try_from(content.len() + 8).unwrap().to_be_bytes();
    [&size, &kind[..], content].concat()
}

/// A video whose bytes differ everywhere, with an index that says nothing of its frames.
fn video() -> Vec<u8> {
    let frames: Vec<u8> = (0..30_000_u32)
        .map(|at| (at.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let start = boxed(b"ftyp", b"isom\0\0\0\0isom");
    [start, boxed(b"mdat", &frames), boxed(b"moov", &[])].concat()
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
            look_at(&path, &Progress::default()).unwrap().judgement,
            Judgement::Sound
        );
        assert_eq!(faults::bytes_read(&path) - before, bytes.len() as u64);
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
