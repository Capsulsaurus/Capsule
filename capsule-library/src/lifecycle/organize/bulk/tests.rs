//! Tests for changes to whole stacks.

use capsule_core::domain::StackType;
use capsule_core::sidecar::{StackMembership, StackRole};
use tempfile::TempDir;

use super::*;
use crate::lifecycle::import::{WriteFault, with_write_fault};
use crate::lifecycle::{FAST_PARAMS, fast_workspace};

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
