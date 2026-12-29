//! Tests for changes to whole stacks.

use capsule_core::domain::StackType;
use capsule_core::sidecar::{StackMembership, StackRole};
use tempfile::TempDir;

use super::*;
use crate::lifecycle::import::{WriteFault, with_write_fault};
use crate::lifecycle::{FAST_PARAMS, fast_workspace};
use crate::places::Languages;

/// A library whose first two photos are a stack and whose third stands alone.
fn stacked() -> (TempDir, Workspace, [Uuid; 3]) {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Shoot").unwrap();
    let ids = [0u8, 1, 2].map(|at| {
        let path = src.path().join(format!("{at}.jpg"));
        std::fs::write(&path, [b"photo".as_slice(), &[at]].concat()).unwrap();
        ws.import_asset(album, &path).unwrap()
    });
    let stack_id = Uuid::now_v7();
    for (at, id) in ids[..2].iter().enumerate() {
        let membership = StackMembership {
            stack_id,
            stack_type: StackType::Burst,
            role: if at == 0 {
                StackRole::Primary
            } else {
                StackRole::Member
            },
            member_index: None,
            unknown: Default::default(),
        };
        ws.set_stack_membership(id, Some(membership)).unwrap();
    }
    (lib, ws, ids)
}

fn ids_of(changes: &[BulkChange]) -> BTreeSet<Uuid> {
    changes.iter().map(|change| change.asset_id).collect()
}

/// Naming one member hides, trashes and restores all of them, and nothing outside the stack.
#[test]
fn a_member_stands_for_its_whole_stack() {
    let (_lib, mut ws, [a, b, alone]) = stacked();
    let both = BTreeSet::from([a, b]);

    let plan = ws.plan_bulk(&[b], BulkVerb::Hide).unwrap();
    assert_eq!(ids_of(&plan), both);
    assert!(plan.iter().all(|c| c.named == (c.asset_id == b)));
    assert!(!ws.is_hidden(&a), "a plan changes nothing");

    assert_eq!(ws.apply_bulk(&[b], BulkVerb::Hide, false).unwrap().len(), 2);
    assert!(ws.is_hidden(&a) && ws.is_hidden(&b) && !ws.is_hidden(&alone));
    assert!(ws.plan_bulk(&[a], BulkVerb::Hide).unwrap().is_empty());
    ws.apply_bulk(&[a], BulkVerb::Unhide, false).unwrap();
    assert!(!ws.is_hidden(&a) && !ws.is_hidden(&b));

    ws.apply_bulk(&[a], BulkVerb::Trash(None), false).unwrap();
    let trashed: BTreeSet<Uuid> = ws.trash().iter().map(|e| e.asset_id).collect();
    assert_eq!(trashed, both);
    ws.apply_bulk(&[b], BulkVerb::Restore, false).unwrap();
    assert!(ws.trash().is_empty());
}

/// A crash at the second member leaves neither trashed.
#[test]
fn a_whole_stack_goes_or_none_of_it_does() {
    let (lib, mut ws, [a, _, _]) = stacked();
    with_write_fault(WriteFault::Crash, 1, || {
        ws.apply_bulk(&[a], BulkVerb::Trash(None), false)
    })
    .expect_err("the process dies at the second chain");
    drop(ws);
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert!(ws.trash().is_empty());
    ws.apply_bulk(&[a], BulkVerb::Trash(None), false).unwrap();
    assert_eq!(ws.trash().len(), 2);
}

/// A stack member whose time is over stays where it is and does not keep the others from coming
/// back. Named, it is refused, and nothing changes.
#[test]
fn a_member_past_its_time_does_not_block_the_stack() {
    let (_lib, mut ws, [a, b, _]) = stacked();
    ws.soft_delete(&a, 0).unwrap();
    ws.soft_delete(&b, 30).unwrap();
    assert!(matches!(
        ws.apply_bulk(&[a, b], BulkVerb::Restore, false),
        Err(LifecycleError::RetentionElapsed { asset_id, .. }) if asset_id == a
    ));
    assert_eq!(ws.trash().len(), 2);
    let done = ws.apply_bulk(&[b], BulkVerb::Restore, false).unwrap();
    assert_eq!(ids_of(&done), BTreeSet::from([b]));
}

/// More photos than the cap change nothing: what counts is the photos touched, not those named.
#[test]
fn a_change_over_the_cap_waits_for_confirmation() {
    let (_lib, mut ws, [a, b, alone]) = stacked();
    let named = [a, alone];
    assert!(matches!(
        ws.apply_bulk_within(&named, BulkVerb::Hide, 2),
        Err(LifecycleError::BulkOverCap { changes: 3, cap: 2 })
    ));
    assert!([a, b, alone].iter().all(|id| !ws.is_hidden(id)));
    ws.apply_bulk_within(&named, BulkVerb::Hide, 3).unwrap();
    assert!([a, b, alone].iter().all(|id| ws.is_hidden(id)));
}

// ── Culling a selection ─────────────────────────────────────────────

fn select(ws: &Workspace, selection: &CullSelection<'_>) -> (BTreeSet<Uuid>, Vec<String>) {
    let places = Places {
        finder: &(),
        languages: &Languages::new(["en"]).unwrap(),
    };
    let (ids, remarks) = ws.select_to_cull(selection, places).unwrap();
    (ids.into_iter().collect(), remarks)
}

fn flags(changes: &[CullChange]) -> BTreeMap<Uuid, CullFlag> {
    changes.iter().map(|c| (c.asset_id, c.to)).collect()
}

/// What rejecting `selected` would do, with no photo flagged on its own.
fn rejecting(ws: &Workspace, selected: &[Uuid], overwrite: bool) -> CullPlan {
    ws.plan_cull(selected, &BTreeSet::new(), CullFlag::Reject, overwrite)
        .unwrap()
}

/// `count` more photos in a new album of `ws`, in no stack.
fn more(ws: &mut Workspace, count: usize) -> (Uuid, Vec<Uuid>) {
    let src = TempDir::new().unwrap();
    let album = ws.create_album("More").unwrap();
    let ids = (0..count).map(|at| {
        let path = src.path().join(format!("{at}.jpg"));
        std::fs::write(&path, format!("more {at}")).unwrap();
        ws.import_asset(album, &path).unwrap()
    });
    (album, ids.collect())
}

/// A selected member brings its stack, and a flag somebody gave stays until it is to be replaced.
#[test]
fn a_selection_flags_whole_stacks_and_keeps_other_flags() {
    let (_lib, mut ws, [a, b, c]) = stacked();
    let plan = rejecting(&ws, &[a], false);
    assert_eq!(flags(&plan.changes).into_keys().collect::<Vec<_>>(), [a, b]);
    let named: Vec<bool> = plan.changes.iter().map(|change| change.named).collect();
    assert_eq!(named, [true, false]);

    ws.set_cull(&a, CullFlag::Pick).unwrap();
    ws.set_cull(&c, CullFlag::Reject).unwrap();
    let plan = rejecting(&ws, &[a, b, c], false);
    assert_eq!((plan.already, plan.kept), (1, 1));
    assert_eq!(flags(&plan.changes), [(b, CullFlag::Reject)].into());
    let plan = rejecting(&ws, &[a, b, c], true);
    assert_eq!((plan.already, plan.kept), (1, 0));
    assert_eq!(ids_from(&plan), [a, b].into());

    ws.set_hidden(&b, true).unwrap();
    let plan = rejecting(&ws, &[a], true);
    assert_eq!(ids_from(&plan), [a].into(), "a hidden member is left out");
    ws.soft_delete(&a, 30).unwrap();
    let plan = rejecting(&ws, &[a], true);
    assert_eq!((plan.in_trash, plan.changes.len()), (1, 0));
}

/// A photo flagged on its own is in no number of the plan, whatever its flag and whether it may be
/// edited here. The rest of its stack is.
#[test]
fn a_photo_flagged_on_its_own_is_counted_nowhere_in_the_selection() {
    let (_lib, mut ws, [a, b, c]) = stacked();
    let (album, others) = more(&mut ws, 2);
    let [read_only, trashed] = others[..] else {
        panic!("two photos")
    };
    ws.set_cull(&a, CullFlag::Pick).unwrap();
    ws.set_cull(&c, CullFlag::Reject).unwrap();
    ws.soft_delete(&trashed, 30).unwrap();
    ws.authorities.remove(&album);
    let every = [a, c, read_only, trashed];

    let counted = rejecting(&ws, &every, false);
    let numbers = (counted.already, counted.kept, counted.in_trash);
    assert_eq!((numbers, counted.uneditable.len()), ((1, 1, 1), 1));

    let apart = BTreeSet::from(every);
    let rest = ws
        .plan_cull(&every, &apart, CullFlag::Reject, false)
        .unwrap();
    assert_eq!(ids_from(&rest), [b].into());
    let alone = CullPlan {
        changes: rest.changes.clone(),
        ..CullPlan::default()
    };
    assert_eq!(rest, alone);
}

fn ids_from(plan: &CullPlan) -> BTreeSet<Uuid> {
    plan.changes.iter().map(|change| change.asset_id).collect()
}

#[test]
fn every_selection_takes_in_what_it_names_and_nothing_hidden_or_trashed() {
    let (_lib, mut ws, [a, b, c]) = stacked();
    let (album, others) = more(&mut ws, 4);
    for (id, taken) in [
        (a, "2024-05-31T23:59:59Z"),
        (b, "2024-06-01T00:00:00Z"),
        (c, "2024-06-30T23:59:59.5Z"),
        (others[0], "2024-07-01T00:00:00Z"),
    ] {
        ws.set_capture_timestamp(&id, taken.parse().unwrap())
            .unwrap();
    }
    ws.set_hidden(&others[1], true).unwrap();
    ws.soft_delete(&others[2], 30).unwrap();

    let day = |text: &str| Some(text.parse::<Date>().unwrap());
    let june = CullSelection::Dates(day("2024-06-01"), day("2024-06-30"));
    assert_eq!(select(&ws, &june).0, [b, c].into());
    let until = CullSelection::Dates(None, day("2024-05-31"));
    assert_eq!(select(&ws, &until).0, [a].into());

    let of_album = select(&ws, &CullSelection::Albums(vec![album])).0;
    assert_eq!(of_album, [others[0], others[3]].into());

    ws.set_cull(&others[0], CullFlag::Pick).unwrap();
    let (found, remarks) = select(&ws, &CullSelection::Search("in:more is:neutral"));
    assert_eq!((found, remarks), ([others[3]].into(), vec![]));
    let (_, remarks) = select(&ws, &CullSelection::Search("is:unknown"));
    assert!(!remarks.is_empty(), "a filter that was not read is told");

    // A photo that was moved since is found where it went.
    let shoot = ws.asset(&c).unwrap().album_id;
    let moved = ws.move_to_album(&others[3], shoot).unwrap().asset_id;
    let run = CullSelection::Imported(vec![others[0], others[1], others[2], others[3]]);
    assert_eq!(select(&ws, &run).0, [others[0], moved].into());

    let places = Places {
        finder: &(),
        languages: &Languages::new(["en"]).unwrap(),
    };
    let nowhere = Uuid::from_u128(9);
    for unknown in [
        CullSelection::Assets(vec![nowhere]),
        CullSelection::Albums(vec![nowhere]),
    ] {
        assert!(matches!(
            ws.select_to_cull(&unknown, places),
            Err(LifecycleError::NotFound(_))
        ));
    }
}

/// A run that dies in its second batch leaves the first, and the same run again does the rest.
#[test]
fn a_cut_leaves_whole_batches_and_the_same_run_again_finishes() {
    let (lib, mut ws, _) = stacked();
    let (_, ids) = more(&mut ws, CULL_BATCH + 3);
    let count = |ws: &Workspace, flag| {
        let of = ws.assets_by_cull(flag);
        of.iter().filter(|id| ids.contains(id)).count()
    };
    let plan = rejecting(&ws, &ids, false);
    let mut told = 0;
    let after_one = u32::try_from(CULL_BATCH).unwrap() + 1;
    with_write_fault(WriteFault::Crash, after_one, || {
        ws.write_cull(&flags(&plan.changes), |batch| told += batch.len())
    })
    .expect_err("the process dies in the second batch");
    assert_eq!(told, CULL_BATCH);
    drop(ws);

    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(count(&ws, CullFlag::Reject), CULL_BATCH);
    let plan = rejecting(&ws, &ids, false);
    assert_eq!((plan.already, plan.changes.len()), (CULL_BATCH, 3));
    ws.write_cull(&flags(&plan.changes), |_| {}).unwrap();
    assert_eq!(count(&ws, CullFlag::Reject), ids.len());

    with_write_fault(WriteFault::Crash, after_one, || ws.reject_sweep(30))
        .expect_err("the process dies in the second batch");
    drop(ws);
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(count(&ws, CullFlag::Reject), 3);
    assert_eq!(ws.reject_sweep(30).unwrap().len(), 3);
}

/// Only whole stacks go in a batch, however they fall around its size.
#[test]
fn a_stack_is_never_split_between_batches() {
    let (_lib, mut ws, [a, b, _]) = stacked();
    let (_, mut ids) = more(&mut ws, CULL_BATCH - 1);
    ids.extend([a, b]);
    let batches = ws.batches(&ids);
    assert_eq!(batches.iter().map(Vec::len).sum::<usize>(), ids.len());
    assert_eq!(batches.len(), 2);
    assert!(batches.iter().all(|batch| batch.len() <= CULL_BATCH));
    let with_a = batches.iter().find(|batch| batch.contains(&a)).unwrap();
    assert!(with_a.contains(&b));
}

/// A photo that may not be edited here is named, and the others are flagged and swept all the same.
#[test]
fn a_photo_of_a_read_only_album_does_not_hold_up_the_others() {
    let (_lib, mut ws, [a, b, c]) = stacked();
    let (album, others) = more(&mut ws, 1);
    ws.authorities.remove(&album);
    let every = [a, b, c, others[0]];
    let plan = rejecting(&ws, &every, false);
    assert_eq!(ids_from(&plan), [a, b, c].into());
    let left: Vec<Uuid> = plan.uneditable.iter().map(|of| of.asset_id).collect();
    assert_eq!(left, others);
    let (editable, uneditable) = ws.split_editable(every);
    assert_eq!(editable, [a, b, c]);
    assert_eq!(uneditable, plan.uneditable);
}

#[test]
fn stars_are_written_in_batches_and_too_many_not_at_all() {
    let (_lib, mut ws, [first, second, third]) = stacked();
    let stars = |ws: &Workspace, id| ws.assets[id].sidecar.rating.get().copied();
    let mut heard = 0;
    let given = BTreeMap::from([(first, 5), (third, 0)]);
    ws.write_ratings(&given, |batch| heard += batch.len())
        .unwrap();
    let all = [&first, &second, &third].map(|id| stars(&ws, id));
    assert_eq!((heard, all), (2, [Some(5), None, Some(0)]));

    let refused = ws.write_ratings(&BTreeMap::from([(first, 1), (third, 6)]), |_| {});
    assert!(matches!(refused, Err(LifecycleError::InvalidRating(6))));
    assert_eq!(stars(&ws, &first), Some(5), "nor any of the others");
}
