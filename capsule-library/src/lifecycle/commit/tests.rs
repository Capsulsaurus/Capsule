use tempfile::TempDir;

use super::*;
use crate::lifecycle::import::{WriteFault, with_write_fault};
use crate::lifecycle::{FAST_PARAMS, Workspace, fast_workspace};

/// A library with `count` assets, and their ids in order.
fn library(root: &Path, count: usize) -> (Workspace, Vec<Uuid>) {
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(root);
    let album = ws.create_album("Trip").unwrap();
    let mut ids: Vec<Uuid> = (0..count)
        .map(|at| {
            let path = src.path().join(format!("{at}.jpg"));
            fs::write(&path, format!("\u{FFFD} photo {at}")).unwrap();
            ws.import_asset(album, &path).unwrap()
        })
        .collect();
    ids.sort_unstable();
    (ws, ids)
}

/// Every file under `media/` that is not a staged one, with its bytes.
fn media(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files: Vec<_> = walkdir::WalkDir::new(root.join("media"))
        .into_iter()
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.path().is_file())
        .filter(|entry| entry.path().extension().is_none_or(|ext| ext != "tmp"))
        .filter(|entry| !entry.path().to_string_lossy().contains("create-metadata"))
        .map(|entry| (entry.path().to_owned(), fs::read(entry.path()).unwrap()))
        .collect();
    files.sort();
    files
}

fn records(root: &Path) -> usize {
    fs::read_dir(commits_dir(root)).map_or(0, Iterator::count)
}

/// An edit that fails after its sidecar and blob landed leaves the asset as it was, on disk and
/// in memory, and the next edit works.
#[test]
fn a_failed_edit_puts_every_file_back() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = library(lib.path(), 1);
    let before = media(lib.path());
    with_write_fault(WriteFault::ChainRename, 0, || ws.tag_add(&ids[0], "coast"))
        .expect_err("the chain does not land");
    assert_eq!(media(lib.path()), before);
    assert_eq!(records(lib.path()), 0);
    let asset = ws.asset(&ids[0]).unwrap();
    assert!(asset.sidecar.tags_user.value().is_empty());
    assert_eq!(asset.chain.records().len(), 1);

    ws.tag_add(&ids[0], "coast").expect("the next edit lands");
    assert_eq!(records(lib.path()), 0);
}

/// A crash between the renames of an edit is undone by the next open, which then holds the
/// sidecar and the chain of one version.
#[test]
fn a_crash_between_renames_is_undone_on_open() {
    let lib = TempDir::new().unwrap();
    let (before, id) = {
        let (mut ws, ids) = library(lib.path(), 1);
        let before = media(lib.path());
        with_write_fault(WriteFault::Crash, 0, || ws.tag_add(&ids[0], "coast"))
            .expect_err("the process dies");
        (before, ids[0])
    };
    assert_ne!(media(lib.path()), before, "the crash left a mixed asset");
    assert_eq!(records(lib.path()), 1);

    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(media(lib.path()), before);
    assert_eq!(records(lib.path()), 0);
    assert!(ws.asset(&id).unwrap().sidecar.tags_user.value().is_empty());
    ws.tag_add(&id, "coast").expect("the asset is edited again");
}

/// When the undo of a failed edit fails too, the next write of the asset, or the next read of its
/// sealed metadata, puts back what the edit replaced and goes through.
#[test]
fn what_a_failed_undo_left_is_settled_by_the_next_use() {
    type Use = fn(&mut Workspace, &Uuid);
    let uses: [(&str, Use); 3] = [
        ("an edit", |ws, id| ws.tag_add(id, "coast").unwrap()),
        ("a delete", |ws, id| ws.soft_delete(id, 30).unwrap()),
        ("an upload", |ws, id| drop(ws.upload_bundle(id).unwrap())),
    ];
    for (what, next) in uses {
        let lib = TempDir::new().unwrap();
        let (mut ws, ids) = library(lib.path(), 1);
        // Nothing is undone, as when the undo fails, and the library stays open.
        with_write_fault(WriteFault::Crash, 0, || ws.tag_add(&ids[0], "lost"))
            .expect_err("the chain does not land");
        assert_eq!(records(lib.path()), 1, "{what}");

        next(&mut ws, &ids[0]);
        assert_eq!(records(lib.path()), 0, "{what}");
        drop(ws);
        let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
        assert_eq!(ws.check(true).findings, [], "{what}");
        let tags = ws.asset(&ids[0]).unwrap().sidecar.tags_user.value();
        assert!(!tags.contains("lost"), "{what}");
    }
}

/// Flagging a stack is one commit: a crash at its second member leaves neither flagged.
#[test]
fn a_stack_edit_is_all_or_none() {
    use capsule_core::domain::StackType;
    use capsule_core::sidecar::{CullFlag, StackMembership, StackRole};

    let lib = TempDir::new().unwrap();
    let stack_id = Uuid::from_u128(7);
    let ids = {
        let (mut ws, ids) = library(lib.path(), 2);
        for (at, id) in ids.iter().enumerate() {
            let role = if at == 0 {
                StackRole::Primary
            } else {
                StackRole::Member
            };
            let membership = StackMembership {
                stack_id,
                stack_type: StackType::Burst,
                role,
                member_index: None,
                unknown: Default::default(),
            };
            ws.set_stack_membership(id, Some(membership)).unwrap();
        }
        with_write_fault(WriteFault::Crash, 1, || {
            ws.flag_stack(stack_id, CullFlag::Pick)
        })
        .expect_err("the process dies at the second chain");
        ids
    };
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    for id in &ids {
        assert_eq!(ws.cull_flag(id), CullFlag::Neutral);
    }
    assert_eq!(ws.flag_stack(stack_id, CullFlag::Pick).unwrap(), ids);
    for id in &ids {
        assert_eq!(ws.cull_flag(id), CullFlag::Pick);
        let asset = ws.asset(id).unwrap();
        assert_eq!(
            asset.sidecar.deepest_write(),
            asset.chain.records().len() as u64,
            "each member's write has the depth of its own record"
        );
    }
}

/// A record this build cannot read is never guessed at or removed: the library opens, and an
/// edit is refused rather than written on top of what the record would undo.
#[test]
fn an_unreadable_record_refuses_edits_and_stays() {
    let lib = TempDir::new().unwrap();
    let ids = library(lib.path(), 1).1;
    fs::create_dir_all(commits_dir(lib.path())).unwrap();
    let newer = cbor::to_canonical_vec(&CommitRecord {
        version: RECORD_VERSION + 1,
        files: Vec::new(),
    })
    .unwrap();
    let record = commits_dir(lib.path()).join("newer.cbor");
    fs::write(&record, newer).unwrap();

    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert!(ws.asset(&ids[0]).is_some());
    ws.tag_add(&ids[0], "coast").expect_err("refused");
    assert!(record.exists());
    fs::remove_file(&record).unwrap();
    ws.tag_add(&ids[0], "coast")
        .expect("nothing is left to settle");
}

/// A record names files under `media/` and nothing else, whatever it says.
#[test]
fn a_record_that_names_another_file_is_refused() {
    let root = Path::new("/library");
    let path = |parts: &[&str]| parts.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
    assert!(resolve(root, &path(&["media", "2026", "a.cbor"])).is_ok());
    for bad in [
        path(&["media", "..", "x"]),
        path(&[".library", "account.cbor"]),
        path(&["media", "/etc/passwd"]),
        path(&["media", ""]),
        path(&[]),
    ] {
        assert!(resolve(root, &bad).is_err(), "{bad:?}");
    }
}
