use std::path::Path;

use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::exif::live_photo::fixtures::{iphone_heic, iphone_mov};
use tempfile::TempDir;
use uuid::Uuid;

use crate::db::DatabaseDriver;
use crate::import::executor::stack_with;
use crate::import::executor::tests::{import_all, signed_workspace, write_files};
use crate::lifecycle::Workspace;

const FAST_PARAMS: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

fn name(ws: &Workspace, id: &Uuid) -> String {
    let sidecar = &ws.asset(id).unwrap().sidecar;
    sidecar.original_filename.clone().unwrap()
}

fn timeline(ws: &Workspace, db: &DatabaseDriver) -> Vec<String> {
    let rows = db.query_timeline(0, 100).unwrap().into_iter();
    let mut names: Vec<String> = rows
        .map(|row| name(ws, &row.uuid.parse().unwrap()))
        .collect();
    names.sort();
    names
}

/// What the library shows, by the index and by the places in the stacks, which agree.
fn shown(ws: &Workspace) -> Vec<String> {
    use capsule_core::sidecar::sidecar_v1::StackRole;

    let ids = ws.asset_ids().into_iter().filter(|id| !ws.is_trashed(id));
    let stand = ids.filter(|id| {
        let place = ws.stack_place(id);
        place.is_none_or(|place| place.role == StackRole::Primary)
    });
    let mut names: Vec<String> = stand.map(|id| name(ws, &id)).collect();
    names.sort();
    assert_eq!(timeline(ws, ws.db()), names);
    names
}

fn reopened(ws: Workspace) -> Workspace {
    let root = ws.root().to_owned();
    drop(ws);
    Workspace::open(&root, b"passphrase", FAST_PARAMS).unwrap()
}

/// `ws` after its index was made again from the files, which shows what it showed.
fn rebuilt(ws: Workspace) -> Workspace {
    let (root, before) = (ws.root().to_owned(), shown(&ws));
    drop(ws);
    std::fs::remove_file(root.join("index/library.sqlite")).unwrap();
    let library = crate::library::open_library(&root).unwrap();
    crate::library::rebuild_index(&library).unwrap();
    let rows = library.db.query_timeline(0, 100).unwrap().len();
    assert_eq!(rows, before.len(), "the rebuild itself shows one");
    drop(library);
    let ws = Workspace::open(&root, b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(shown(&ws), before);
    ws
}

/// A library with one stack, of the files in the order in which they stand for it.
struct Stack {
    lib: TempDir,
    ws: Workspace,
    members: Vec<Uuid>,
}

fn stack(files: &[(&str, &[u8])], is_edit: bool) -> Stack {
    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = signed_workspace(lib.path());
    write_files(src.path(), files);
    import_all(&mut ws, src.path());
    let of = |wanted: &str| {
        let mut ids = ws.asset_ids().into_iter();
        ids.find(|id| name(&ws, id) == wanted).unwrap()
    };
    let members: Vec<Uuid> = files.iter().map(|(name, _)| of(name)).collect();
    if is_edit {
        stack_with(&mut ws, members[0], members[1]).unwrap();
    }
    assert_eq!(shown(&ws), [files[0].0]);
    Stack { lib, ws, members }
}

/// A pair, a triple, a Live Photo and an edit with its original.
fn stacks() -> Vec<Stack> {
    let id = "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0";
    let (still, clip) = (iphone_heic(id), iphone_mov(id));
    vec![
        stack(&[("a.jpg", b"jpeg"), ("a.arw", b"raw")], false),
        stack(
            &[("a.jpg", b"jpeg"), ("a.heic", b"heic"), ("a.arw", b"raw")],
            false,
        ),
        stack(&[("a.heic", &still), ("a.mov", &clip)], false),
        stack(&[("a.jpg", b"jpeg"), ("a_edited.jpg", b"edit")], true),
    ]
}

/// Whichever members of a stack are in the trash, the first of the others is shown, and nothing but
/// it. That holds after an open and a rebuild, and each restore gives the place back.
#[test]
fn a_stack_shows_its_first_member_outside_the_trash() {
    for count in 0..stacks().len() {
        let Stack {
            lib: _lib,
            mut ws,
            members,
        } = stacks().swap_remove(count);
        let names: Vec<String> = members.iter().map(|id| name(&ws, id)).collect();
        for trashed in 0..1_u32 << members.len() {
            for (at, id) in members.iter().enumerate() {
                let is_wanted = trashed & (1 << at) != 0;
                match (is_wanted, ws.is_trashed(id)) {
                    (true, false) => ws.soft_delete(id, 30).unwrap(),
                    (false, true) => ws.restore(id).unwrap(),
                    _ => {}
                }
            }
            let mut live = (0..members.len()).filter(|at| trashed & (1 << at) == 0);
            let first: Vec<&String> = live.next().map(|at| &names[at]).into_iter().collect();
            assert_eq!(shown(&ws).iter().collect::<Vec<_>>(), first, "{names:?}");
        }
        for id in &members {
            ws.restore(id).unwrap();
        }
        ws.soft_delete(&members[0], 30).unwrap();
        // Twice, because an open compares each row with the files.
        let ws = reopened(reopened(ws));
        assert_eq!(shown(&ws), [&*names[1]]);
        assert_eq!(shown(&rebuilt(ws)), [&*names[1]]);
    }
}

/// The culling of one file of a stack, of the whole stack, and the emptying of the trash.
#[test]
fn a_sweep_and_an_emptied_trash_leave_nobody_behind() {
    use capsule_core::sidecar::sidecar_v1::CullFlag;

    for mut of in stacks() {
        let (ws, members) = (&mut of.ws, &of.members);
        ws.set_cull(&members[0], CullFlag::Reject).unwrap();
        assert_eq!(ws.reject_sweep(30).unwrap(), [members[0]]);
        let second = name(ws, &members[1]);
        assert_eq!(shown(ws), [&*second]);
        ws.purge(&members[0]).unwrap();
        assert_eq!(shown(ws), [&*second]);
        let mut ws = rebuilt(reopened(of.ws));
        assert_eq!(shown(&ws), [&*second]);

        let stack = ws.stack_place(&members[1]).unwrap().stack_id;
        ws.flag_stack(stack, CullFlag::Reject).unwrap();
        ws.reject_sweep(30).unwrap();
        assert_eq!(shown(&ws), Vec::<String>::new());
        drop(of.lib);
    }
}

/// A primary that moves to another album leaves the stack, and the next member is shown.
#[test]
fn a_member_that_leaves_hides_nobody() {
    let mut of = stacks().swap_remove(0);
    let album = of.ws.create_album("Trip").unwrap();
    of.ws.move_to_album(&of.members[0], album).unwrap();
    assert_eq!(shown(&of.ws), ["a.arw", "a.jpg"]);
    rebuilt(of.ws);
}

/// Another still that took the place of a trashed one keeps it or gives it back by the order of the
/// formats, and one is shown.
#[test]
fn a_restore_beside_a_newer_primary_shows_one() {
    for (first, second) in [("a.heic", "a.jpg"), ("a.jpg", "a.png")] {
        let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let mut ws = signed_workspace(lib.path());
        write_files(src.path(), &[(first, b"first"), ("a.arw", b"raw")]);
        import_all(&mut ws, src.path());
        let mut ids = ws.asset_ids().into_iter();
        let old = ids.find(|id| name(&ws, id) == first).unwrap();
        ws.soft_delete(&old, 30).unwrap();
        write_files(src.path(), &[(second, b"second")]);
        import_all(&mut ws, src.path());
        assert_eq!(shown(&ws), [second]);
        ws.restore(&old).unwrap();
        assert_eq!(shown(&ws), ["a.jpg"]);
        rebuilt(ws);
    }
}

/// An index of an earlier build, which showed nothing of such a stack or two members, shows one after
/// the next open.
#[test]
fn an_open_puts_right_what_an_earlier_build_showed() {
    for hidden in ["1", "0"] {
        let mut of = stacks().swap_remove(1);
        of.ws.soft_delete(&of.members[0], 30).unwrap();
        let index = of.ws.root().join("index/library.sqlite");
        drop(of.ws);
        set_hidden(&index, hidden);
        let ws = Workspace::open(of.lib.path(), b"passphrase", FAST_PARAMS).unwrap();
        assert_eq!(shown(&ws), ["a.heic"]);
    }
}

/// A trash or a restore that was killed after its files were written and before the rows were. The
/// RAW has nothing but its first record, and its row changes all the same.
#[test]
fn an_open_finishes_what_a_kill_left_undone() {
    for is_restored in [false, true] {
        let mut of = stacks().swap_remove(0);
        if is_restored {
            of.ws.soft_delete(&of.members[0], 30).unwrap();
        }
        let index = of.ws.root().join("index/library.sqlite");
        drop(of.ws);
        let before = std::fs::read(&index).unwrap();
        let open = || Workspace::open(of.lib.path(), b"passphrase", FAST_PARAMS).unwrap();
        let mut ws = open();
        if is_restored {
            ws.restore(&of.members[0]).unwrap();
        } else {
            ws.soft_delete(&of.members[0], 30).unwrap();
        }
        let raw = ws.asset(&of.members[1]).unwrap();
        assert_eq!(raw.chain.records().len(), 1);
        drop(ws);
        for log in ["-wal", "-shm"] {
            let log = of.lib.path().join(format!("index/library.sqlite{log}"));
            assert!(!log.exists(), "the index is one file");
        }
        std::fs::write(&index, before).unwrap();
        let expected = if is_restored { "a.jpg" } else { "a.arw" };
        assert_eq!(shown(&open()), [expected]);
    }
}

fn set_hidden(index: &Path, hidden: &str) {
    let index = rusqlite::Connection::open(index).unwrap();
    let all = format!("UPDATE assets SET is_stack_hidden = {hidden}");
    index.execute(&all, []).unwrap();
}
