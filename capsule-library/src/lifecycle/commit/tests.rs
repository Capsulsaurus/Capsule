use capsule_core::crypto::verify_asset::VerifyOutcome;
use capsule_core::sidecar::CullFlag;
use tempfile::TempDir;

use super::*;
use crate::lifecycle::import::{WriteFault, with_write_fault};
use crate::lifecycle::{FAST_PARAMS, Workspace, fast_workspace};
use crate::utils::power_cut::{Disk, Kept, steps_of};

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
    use capsule_core::sidecar::{StackMembership, StackRole};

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

/// Flag every photo of `ids` in one batch.
fn flag_all(ws: &mut Workspace, ids: &[Uuid], flag: CullFlag) -> Result<()> {
    ws.write_cull(&ids.iter().map(|id| (*id, flag)).collect(), |_| {})
}

/// The flag of the photos, which is one: a batch is written whole or not at all.
fn flag_of_all(ws: &Workspace, ids: &[Uuid]) -> CullFlag {
    let flags: Vec<CullFlag> = ids.iter().map(|id| ws.cull_flag(id)).collect();
    assert!(flags.windows(2).all(|two| two[0] == two[1]), "{flags:?}");
    flags[0]
}

/// The power fails after any step of a batch, and the disk kept more or less of what was not
/// flushed. Every photo is whole and all are as before or all as after, and once the batch was
/// reported as written they are as after. The second round is an edit of photos edited before.
#[test]
fn a_power_cut_at_any_step_leaves_a_batch_old_or_new() {
    let lib = TempDir::new().unwrap();
    let root = lib.path();
    let (mut ws, ids) = library(root, 2);
    for (old, new) in [
        (CullFlag::Neutral, CullFlag::Pick),
        (CullFlag::Pick, CullFlag::Reject),
    ] {
        let before = Disk::read(root).unwrap();
        let (done, steps) = steps_of(root, || flag_all(&mut ws, &ids, new));
        done.expect("the batch is written");
        assert!(steps.len() > 3 * ids.len(), "the steps were watched");
        let mut seen: Vec<Disk> = Vec::new();
        for cut in 0..=steps.len() {
            for kept in Kept::EACH {
                let disk = before.after(&steps[..cut], kept);
                if seen.contains(&disk) && cut < steps.len() {
                    continue;
                }
                let copy = TempDir::new().unwrap();
                disk.put(root, copy.path()).unwrap();
                seen.push(disk);
                let at = format!("cut after {cut} of {}, {kept:?}", steps.len());
                let mut ws = Workspace::open(copy.path(), b"passphrase", FAST_PARAMS)
                    .unwrap_or_else(|error| panic!("{at}: {error}"));
                let flag = flag_of_all(&ws, &ids);
                assert!(
                    flag == new || (flag == old && cut < steps.len()),
                    "{at}: {flag:?}"
                );
                assert_eq!(records(copy.path()), 0, "{at}");
                for id in &ids {
                    let outcome = ws.verify(id);
                    assert!(
                        matches!(outcome, Ok(VerifyOutcome::Accept)),
                        "{at}: {outcome:?}"
                    );
                }
                flag_all(&mut ws, &ids, CullFlag::Neutral)
                    .unwrap_or_else(|error| panic!("{at}: {error}"));
            }
        }
    }
}

/// The disk is full from any write of a batch on, that of the undo included. No photo is lost or
/// half written, and once there is room the same batch is written.
#[test]
fn a_disk_that_fills_up_at_any_write_leaves_a_batch_old_or_new() {
    use crate::library::volume::faults::{FULL, fail};

    let mut failures = 0;
    for passes in 0.. {
        let lib = TempDir::new().unwrap();
        let (mut ws, ids) = library(lib.path(), 2);
        fail(lib.path(), FULL, passes);
        let written = flag_all(&mut ws, &ids, CullFlag::Pick);
        fail(lib.path(), FULL, u32::MAX);
        let is_written = written.is_ok();
        let expected = if is_written {
            CullFlag::Pick
        } else {
            CullFlag::Neutral
        };
        assert_eq!(flag_of_all(&ws, &ids), expected, "{passes}");
        drop(ws);

        let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
        assert_eq!(flag_of_all(&ws, &ids), expected, "{passes}: opened again");
        flag_all(&mut ws, &ids, CullFlag::Pick).expect("there is room again");
        assert_eq!(flag_of_all(&ws, &ids), CullFlag::Pick);
        if is_written {
            break;
        }
        failures += 1;
    }
    assert!(failures > 2 * 3, "each write failed once: {failures}");
}

/// What one flag waits for the disk. Each flush takes some 5 ms on an SSD and more on a spinning
/// disk, so one more is felt.
#[test]
fn a_flag_waits_for_few_flushes() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = library(lib.path(), 2);
    // The first flag of a library also makes the folders.
    flag_all(&mut ws, &ids[1..], CullFlag::Pick).unwrap();
    for (flag, most) in [(CullFlag::Pick, 10), (CullFlag::Reject, 8)] {
        let (done, steps) = steps_of(lib.path(), || flag_all(&mut ws, &ids[..1], flag));
        done.expect("the flag is written");
        let flushes = steps.iter().filter(|step| step.is_flush()).count();
        assert!(flushes > 0 && flushes <= most, "{flushes} flushes");
    }
}
