use std::fs;
use std::path::Path;

use capsule_core::crypto::verify_asset::VerifyOutcome;
use tempfile::TempDir;

use super::super::fast_workspace;
use super::*;

// ── Culling workflow ────────────────────────────────────────────────

/// Import three distinct assets into `ws`'s `album` and return their ids in import order.
fn import_trio(ws: &mut Workspace, album: Uuid, src: &Path) -> [Uuid; 3] {
    let mut ids = [Uuid::nil(); 3];
    for (i, id) in ids.iter_mut().enumerate() {
        let p = src.join(format!("cull-{i}.jpg"));
        let mut bytes = vec![0xFF, 0xD8, 0xFF];
        bytes.extend_from_slice(format!("cull fixture asset {i}").as_bytes());
        fs::write(&p, &bytes).unwrap();
        *id = ws.import_asset(album, &p).unwrap();
    }
    ids
}

/// Round-trip: the flag → filter → sweep loop round-trips on a fixture
/// library. Flag pick/reject/neutral, filter the view by each flag, sweep the rejects to
/// trash (soft, retention-carrying, the only destructive step), and restore to prove
/// reversibility.
#[test]
fn cull_flag_filter_sweep_loop_round_trips() {
    use capsule_core::sidecar::sidecar_v1::CullFlag;

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Shoot").unwrap();
    let [pick, reject, neutral] = import_trio(&mut ws, album, src.path());

    // Flag: single write per asset, never touches bytes, and the sidecar stays signed.
    ws.set_cull(&pick, CullFlag::Pick).unwrap();
    ws.set_cull(&reject, CullFlag::Reject).unwrap();
    // `neutral` is left never-flagged (the wire-absent default).
    assert_eq!(ws.cull_flag(&pick), CullFlag::Pick);
    assert_eq!(ws.cull_flag(&reject), CullFlag::Reject);
    assert_eq!(ws.cull_flag(&neutral), CullFlag::Neutral);
    let st = ws.asset(&pick).unwrap();
    assert!(st.sidecar.verify(ws.device_directory()));
    assert_eq!(ws.verify(&pick).unwrap(), VerifyOutcome::Accept);

    // Filter: the cull-filtered views partition the library by flag.
    assert_eq!(ws.assets_by_cull(CullFlag::Pick), vec![pick]);
    assert_eq!(ws.assets_by_cull(CullFlag::Reject), vec![reject]);
    assert!(ws.assets_by_cull(CullFlag::Neutral).contains(&neutral));

    // Sweep: the reject moves to trash (soft), the pick/neutral are untouched.
    let swept = ws.reject_sweep(30).unwrap();
    assert_eq!(swept, vec![reject]);
    // The swept asset dropped out of the (non-trashed) reject view; pick/neutral remain.
    assert!(ws.assets_by_cull(CullFlag::Reject).is_empty());
    assert_eq!(ws.assets_by_cull(CullFlag::Pick), vec![pick]);
    assert!(ws.assets_by_cull(CullFlag::Neutral).contains(&neutral));

    // Sweep is a soft delete carrying a signed retention window (reversible until purge).
    let head = ws.asset(&reject).unwrap().chain.records().last().unwrap();
    assert_eq!(head.manifest.core.action, Action::Delete);
    assert!(
        head.manifest.core.retention_until.is_some(),
        "the sweep's delete must carry a retention window"
    );

    // Reversible: a restore brings the swept asset back into the reject view.
    ws.restore(&reject).unwrap();
    assert_eq!(ws.assets_by_cull(CullFlag::Reject), vec![reject]);

    // A second sweep with nothing flagged reject is a no-op.
    ws.set_cull(&reject, CullFlag::Neutral).unwrap();
    assert!(ws.reject_sweep(30).unwrap().is_empty());
}

// ── Hidden assets ───────────────────────────────────────────────────

/// A [`LocalAuthGate`] that always grants — the platform adapter's decision is not what is
/// under test here; what the Hidden view *contains* is.
struct AllowGate;
impl crate::library::auth_gate::LocalAuthGate for AllowGate {
    fn authenticate(
        &self,
        _view: crate::library::auth_gate::GatedView,
    ) -> std::result::Result<(), crate::library::auth_gate::LocalAuthError> {
        Ok(())
    }
}

/// **The acceptance case.** Hiding an asset through the public API takes it out of
/// every default projection, puts it in the gated Hidden view, and — because the register
/// is written into the signed sidecar, not just the index — it is *still* hidden after the
/// index is deleted and rebuilt from disk.
///
/// Before this change there was no `set_hidden` at all: the column, the gate and the
/// projections all read a register nothing wrote.
#[test]
fn hidden_written_through_the_api_leaves_default_views_and_survives_rebuild() {
    use crate::library::auth_gate::{GateKeeper, GatedView};
    use crate::library::{open_library, rebuild_index};

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let root = lib.path().to_path_buf();

    let mut ws = fast_workspace(&root);
    let album = ws.create_album("Shoot").unwrap();
    let [secret, visible, _] = import_trio(&mut ws, album, src.path());

    // Both start visible: the wire-absent default.
    assert!(!ws.is_hidden(&secret));
    assert_eq!(ws.db().query_timeline(0, 100).unwrap().len(), 3);

    ws.set_hidden(&secret, true).unwrap();

    // The register is written into the signed sidecar, which still verifies.
    assert!(ws.is_hidden(&secret));
    assert!(!ws.is_hidden(&visible));
    assert_eq!(ws.verify(&secret).unwrap(), VerifyOutcome::Accept);
    assert_eq!(
        ws.asset(&secret)
            .unwrap()
            .chain
            .records()
            .last()
            .unwrap()
            .manifest
            .core
            .action,
        Action::MetadataUpdate
    );

    // Immediately — no rebuild — the default projection drops it and the gated Hidden view
    // serves it. `append_lifecycle` re-indexes the row as part of the same write.
    let timeline: Vec<String> = ws
        .db()
        .query_timeline(0, 100)
        .unwrap()
        .into_iter()
        .map(|r| r.uuid)
        .collect();
    assert_eq!(timeline.len(), 2);
    assert!(!timeline.contains(&secret.to_string()));

    let mut gk = GateKeeper::new();
    gk.open(GatedView::Hidden, &AllowGate).unwrap();
    let hidden = gk.query_hidden(ws.db(), 0, 100).unwrap();
    assert_eq!(hidden.len(), 1);
    assert_eq!(hidden[0].uuid, secret.to_string());

    // Recovery: lose the whole index and rebuild it from the artifacts on disk.
    drop(ws);
    fs::remove_file(root.join("index/library.sqlite")).unwrap();
    let library = open_library(&root).unwrap();
    rebuild_index(&library).unwrap();

    let row = library
        .db
        .find_by_uuid(&secret.to_string())
        .unwrap()
        .expect("the hidden asset is back in the index");
    assert!(row.is_hidden, "the sidecar `hidden` register survived");
    let timeline: Vec<String> = library
        .db
        .query_timeline(0, 100)
        .unwrap()
        .into_iter()
        .map(|r| r.uuid)
        .collect();
    assert_eq!(timeline.len(), 2);
    assert!(!timeline.contains(&secret.to_string()));

    let mut gk = GateKeeper::new();
    gk.open(GatedView::Hidden, &AllowGate).unwrap();
    assert_eq!(gk.query_hidden(&library.db, 0, 100).unwrap().len(), 1);
}

/// Deleting a hidden photo and taking it back is no way to show it, whichever call takes it back and
/// also after the index is made again: no passphrase is asked for on that way.
#[test]
fn a_hidden_photo_comes_back_from_the_trash_hidden() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Shoot").unwrap();
    let [alone, in_bulk, visible] = import_trio(&mut ws, album, src.path());
    for id in [alone, in_bulk] {
        ws.set_hidden(&id, true).unwrap();
        ws.soft_delete(&id, 30).unwrap();
    }
    ws.restore(&alone).unwrap();
    ws.apply_bulk(&[in_bulk], BulkVerb::Restore, false).unwrap();

    let shown = |ws: &Workspace| {
        let rows = ws.db().query_timeline(0, 100).unwrap();
        rows.into_iter().map(|row| row.uuid).collect::<Vec<_>>()
    };
    for id in [alone, in_bulk] {
        assert!(!ws.is_trashed(&id));
        assert!(ws.is_hidden(&id));
        assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);
    }
    assert_eq!(shown(&ws), [visible.to_string()]);
    drop(ws);

    let library = crate::library::open_library(lib.path()).unwrap();
    crate::library::rebuild_index(&library).unwrap();
    drop(library);
    let ws = Workspace::open(lib.path(), b"passphrase", crate::lifecycle::FAST_PARAMS).unwrap();
    assert_eq!(shown(&ws), [visible.to_string()]);
}

/// Hiding is fully reversible and never touches asset bytes: unhiding writes `false` into
/// the same register and the asset returns to the default projections.
#[test]
fn unhiding_returns_the_asset_to_the_default_views() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Shoot").unwrap();
    let [a, _, _] = import_trio(&mut ws, album, src.path());

    let bytes = ws.read_plaintext(&a).unwrap();
    ws.set_hidden(&a, true).unwrap();
    assert_eq!(ws.db().query_hidden(0, 100).unwrap().len(), 1);

    ws.set_hidden(&a, false).unwrap();
    assert!(!ws.is_hidden(&a));
    // An explicit un-hide is a *written* `false`, not the absent default — it must beat a
    // stale remote `true` on merge, which an absent register could not.
    assert_eq!(ws.asset(&a).unwrap().sidecar.hidden.get(), Some(&false));
    assert!(ws.db().query_hidden(0, 100).unwrap().is_empty());
    assert_eq!(ws.db().query_timeline(0, 100).unwrap().len(), 3);
    assert_eq!(ws.read_plaintext(&a).unwrap(), bytes, "bytes untouched");
    assert_eq!(ws.verify(&a).unwrap(), VerifyOutcome::Accept);
}

/// The manual stacking path writes through to the index the same way the importer does: the
/// `assets` stack columns are a projection of the signed register, so
/// `set_stack_membership` immediately suppresses a non-primary member from the timeline,
/// and leaving the stack (a stamped `None`) puts it back.
#[test]
fn set_stack_membership_projects_onto_the_index_both_ways() {
    use capsule_core::domain::StackType;
    use capsule_core::sidecar::sidecar_v1::StackRole;

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Shoot").unwrap();
    let [a, b, _] = import_trio(&mut ws, album, src.path());

    let stack_id = Uuid::now_v7();
    for (id, role, index) in [(a, StackRole::Primary, 0), (b, StackRole::Member, 1)] {
        ws.set_stack_membership(
            &id,
            Some(StackMembership {
                stack_id,
                stack_type: StackType::Burst,
                role,
                member_index: Some(index),
                unknown: Default::default(),
            }),
        )
        .unwrap();
    }

    let row = ws.db().find_by_uuid(&b.to_string()).unwrap().unwrap();
    assert_eq!(row.stack_id.as_deref(), Some(stack_id.to_string().as_str()));
    assert!(
        row.is_stack_hidden,
        "a non-primary member leaves the timeline"
    );
    assert_eq!(ws.db().query_timeline(0, 100).unwrap().len(), 2);

    // Leaving the stack is a *stamped* `None`, and the register stays authoritative: the
    // columns clear rather than falling back to a stale placement.
    ws.set_stack_membership(&b, None).unwrap();
    let row = ws.db().find_by_uuid(&b.to_string()).unwrap().unwrap();
    assert_eq!(row.stack_id, None);
    assert!(!row.is_stack_hidden);
    assert_eq!(ws.db().query_timeline(0, 100).unwrap().len(), 3);
}

/// A stack/group's cull state is *derived* from its members (all-rejected → any-pick
/// → mixed), and flagging a collapsed stack applies the flag to each member.
#[test]
fn group_cull_state_derives_from_stack_members() {
    use capsule_core::culling::GroupCullState;
    use capsule_core::domain::StackType;
    use capsule_core::sidecar::sidecar_v1::{CullFlag, StackMembership, StackRole};

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Shoot").unwrap();
    let [a, b, standalone] = import_trio(&mut ws, album, src.path());

    // a + b form a burst; `standalone` stays out of the stack.
    let stack_id = Uuid::now_v7();
    ws.set_stack_membership(
        &a,
        Some(StackMembership {
            stack_id,
            stack_type: StackType::Burst,
            role: StackRole::Primary,
            member_index: Some(0),
            unknown: Default::default(),
        }),
    )
    .unwrap();
    ws.set_stack_membership(
        &b,
        Some(StackMembership {
            stack_id,
            stack_type: StackType::Burst,
            role: StackRole::Member,
            member_index: Some(1),
            unknown: Default::default(),
        }),
    )
    .unwrap();

    // All members neutral → Mixed. An empty/unknown stack has no derived state.
    assert_eq!(ws.group_cull_state(stack_id), Some(GroupCullState::Mixed));
    assert_eq!(ws.group_cull_state(Uuid::now_v7()), None);

    // Flagging the collapsed stack applies to each member (one update per member).
    let flagged = ws.flag_stack(stack_id, CullFlag::Reject).unwrap();
    assert_eq!(flagged, {
        let mut m = vec![a, b];
        m.sort();
        m
    });
    assert_eq!(ws.cull_flag(&a), CullFlag::Reject);
    assert_eq!(ws.cull_flag(&b), CullFlag::Reject);
    // The standalone asset is untouched by a stack flag.
    assert_eq!(ws.cull_flag(&standalone), CullFlag::Neutral);

    // Every member rejected → AllRejected.
    assert_eq!(
        ws.group_cull_state(stack_id),
        Some(GroupCullState::AllRejected)
    );
    // A single pick surfaces the whole group as a keeper → AnyPick.
    ws.set_cull(&a, CullFlag::Pick).unwrap();
    assert_eq!(ws.group_cull_state(stack_id), Some(GroupCullState::AnyPick));
}

// ── Labels on regions and stacks (#667) ─────────────────────────────────────────────

fn face() -> RegionShape {
    RegionShape::Rect {
        x: 0.2,
        y: 0.1,
        w: 0.3,
        h: 0.4,
    }
}

fn burst(stack_id: Uuid) -> Option<StackMembership> {
    use capsule_core::domain::StackType;
    use capsule_core::sidecar::sidecar_v1::StackRole;
    Some(StackMembership {
        stack_id,
        stack_type: StackType::Burst,
        role: StackRole::Member,
        member_index: None,
        unknown: Default::default(),
    })
}

/// Another device's hiding of a stack comes one record after the other, and an earlier build took a file
/// into a hidden stack without the mark. The stack counts as hidden all the same.
#[test]
fn a_stack_of_which_one_file_is_marked_counts_as_hidden() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Shoot").unwrap();
    let [a, b, other] = import_trio(&mut ws, album, src.path());
    let stack = burst(Uuid::now_v7());
    ws.set_stack_membership(&a, stack.clone()).unwrap();
    ws.set_stack_membership(&b, stack.clone()).unwrap();
    ws.set_hidden(&a, true).unwrap();
    assert!(ws.is_hidden(&a) && ws.is_hidden(&b) && !ws.is_hidden(&other));
    assert_eq!(ws.asset(&b).unwrap().sidecar.hidden.get(), None);
    // Hiding the stack marks the one that has no mark.
    let marked = ws.apply_bulk(&[a], BulkVerb::Hide, false).unwrap();
    assert_eq!(marked.iter().map(|c| c.asset_id).collect::<Vec<_>>(), [b]);
    // A hidden photo hides those it is stacked with, and one that joins a hidden stack is marked.
    ws.set_stack_membership(&other, stack).unwrap();
    assert_eq!(ws.asset(&other).unwrap().sidecar.hidden.get(), Some(&true));
}

/// The one marked file leaves the stack, goes to the trash or to another album. The others stay hidden,
/// in the index too, and so does what is copied out of the stack.
#[test]
fn a_stack_stays_hidden_without_the_file_that_was_marked() {
    type Way = fn(&mut Workspace, &Uuid, Uuid);
    let ways: [(&str, Way); 4] = [
        ("leave", |ws, id, _| {
            ws.set_stack_membership(id, None).unwrap();
        }),
        ("trash", |ws, id, _| ws.soft_delete(id, 30).unwrap()),
        ("bulk trash", |ws, id, _| {
            ws.apply_bulk(&[*id], BulkVerb::Trash(Some(30)), true)
                .unwrap();
        }),
        ("move", |ws, id, to| {
            ws.move_to_album(id, to).unwrap();
        }),
    ];
    for (way, take_away) in ways {
        let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let mut ws = fast_workspace(lib.path());
        let album = ws.create_album("Shoot").unwrap();
        let to = ws.create_album("Other").unwrap();
        let [marked, b, c] = import_trio(&mut ws, album, src.path());
        let stack = burst(Uuid::now_v7());
        for id in [&marked, &b, &c] {
            ws.set_stack_membership(id, stack.clone()).unwrap();
        }
        ws.set_hidden(&marked, true).unwrap();
        let shown = |ws: &Workspace| ws.db().query_timeline(0, 10).unwrap().len();
        assert_eq!(
            shown(&ws),
            0,
            "{way}: the rows of the others are hidden too"
        );
        crate::library::rebuild_index(&ws.library).unwrap();
        assert_eq!(shown(&ws), 0, "{way}: and after a rebuild");

        let copy = ws.add_to_album(&b, to).unwrap().asset_id;
        assert!(ws.is_hidden(&copy), "{way}: a copy is in no stack");
        // Deeper than its record, another device or a restore would refuse it.
        assert_eq!(ws.asset(&copy).unwrap().sidecar.deepest_write(), 1);
        ws.set_hidden(&copy, false).unwrap();
        assert!(!ws.is_hidden(&copy), "{way}: a copy can be shown again");
        ws.set_hidden(&copy, true).unwrap();

        take_away(&mut ws, &marked, to);
        for id in [&b, &c] {
            let mark = ws.asset(id).unwrap().sidecar.hidden.get();
            assert_eq!(mark, Some(&true), "{way}");
            assert_eq!(ws.verify(id).unwrap(), VerifyOutcome::Accept, "{way}");
        }
        assert_eq!(shown(&ws), 0, "{way}");
    }
}

/// Marked or not, what comes back from the trash and the stack it comes back to are hidden together, and
/// showing the stack shows a member in the trash too.
#[test]
fn a_restore_and_a_hidden_stack_go_together() {
    for marked_in_trash in [true, false] {
        let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let mut ws = fast_workspace(lib.path());
        let album = ws.create_album("Shoot").unwrap();
        let [a, b, _] = import_trio(&mut ws, album, src.path());
        let stack = burst(Uuid::now_v7());
        ws.set_stack_membership(&a, stack.clone()).unwrap();
        ws.set_stack_membership(&b, stack).unwrap();
        ws.soft_delete(&a, 30).unwrap();
        ws.set_hidden(if marked_in_trash { &a } else { &b }, true)
            .unwrap();
        assert_eq!(ws.is_hidden(&b), !marked_in_trash);

        ws.restore(&a).unwrap();
        for id in [&a, &b] {
            assert_eq!(ws.asset(id).unwrap().sidecar.hidden.get(), Some(&true));
        }

        ws.soft_delete(&a, 30).unwrap();
        ws.apply_bulk(&[b], BulkVerb::Unhide, false).unwrap();
        ws.restore(&a).unwrap();
        assert!(!ws.is_hidden(&a) && !ws.is_hidden(&b));
    }
}

/// A write that was cut before its index rows leaves them as they were. The next open sets them right,
/// in both directions.
#[test]
fn an_open_sets_the_hidden_rows_of_a_stack_right() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Shoot").unwrap();
    let ids = import_trio(&mut ws, album, src.path());
    let stack = burst(Uuid::now_v7());
    for id in &ids {
        ws.set_stack_membership(id, stack.clone()).unwrap();
    }
    for hidden in [true, false] {
        ws.set_hidden(&ids[0], hidden).unwrap();
        for id in &ids {
            ws.db()
                .update_asset_hidden(&id.to_string(), !hidden)
                .unwrap();
        }
        assert!(ws.reconcile_stacks());
        for id in &ids {
            let row = ws.db().find_by_uuid(&id.to_string()).unwrap().unwrap();
            assert_eq!(row.is_hidden, hidden);
        }
    }
}

/// Regions are signed `metadata-update`s: add, label, unlabel and delete each land in the
/// sidecar, the asset still verifies, and the regions survive a reopen.
#[test]
fn region_labels_round_trip_through_signed_metadata_updates() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Faces").unwrap();
    let [asset, _, _] = import_trio(&mut ws, album, src.path());

    let region = ws.add_region(&asset, face()).unwrap();
    ws.add_region_label(&asset, &region, "Alice").unwrap();
    ws.add_region_label(&asset, &region, "Bob").unwrap();
    assert_eq!(ws.remove_region_label(&asset, &region, "Bob").unwrap(), 1);
    assert_eq!(ws.verify(&asset).unwrap(), VerifyOutcome::Accept);

    let other = ws.add_region(&asset, face()).unwrap();
    ws.delete_region(&asset, &other).unwrap();
    assert!(matches!(
        ws.add_region_label(&asset, &other, "late"),
        Err(LifecycleError::NotFound(_))
    ));
    assert!(matches!(
        ws.add_region(
            &asset,
            RegionShape::Circle {
                cx: 2.0,
                cy: 0.5,
                r: 0.1
            }
        ),
        Err(LifecycleError::InvalidRegion(_))
    ));

    drop(ws);
    let ws = Workspace::open(lib.path(), b"passphrase", super::super::FAST_PARAMS).unwrap();
    let regions = ws.regions(&asset);
    assert_eq!(regions.len(), 1, "the deleted region is not live");
    assert_eq!(regions[0].0, region);
    assert_eq!(
        regions[0].1.labels.value().into_iter().collect::<Vec<_>>(),
        vec!["Alice".to_string()]
    );
    assert_eq!(ws.verify(&asset).unwrap(), VerifyOutcome::Accept);
}

/// The open-time counter reseed counts region labels, so a reopened device never re-issues
/// an `add_id` a region already holds.
#[test]
fn counter_reseed_counts_region_labels() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Faces").unwrap();
    let [asset, _, _] = import_trio(&mut ws, album, src.path());
    let region = ws.add_region(&asset, face()).unwrap();
    ws.add_region_label(&asset, &region, "Alice").unwrap();
    let issued = ws
        .asset(&asset)
        .unwrap()
        .sidecar
        .max_add_counter_for(&ws.device_id());

    drop(ws);
    let ws = Workspace::open(lib.path(), b"passphrase", super::super::FAST_PARAMS).unwrap();
    assert!(ws.counter.peek() > issued.unwrap());
}

/// A stack's labels live in its signed record, sealed under its album's AMK; every member
/// shares that album, so a join from another album is refused.
#[test]
fn stack_labels_live_in_the_record_and_members_share_one_album() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Burst").unwrap();
    let elsewhere = ws.create_album("Elsewhere").unwrap();
    let [a, b, _] = import_trio(&mut ws, album, src.path());
    let p = src.path().join("outsider.jpg");
    fs::write(&p, b"\xFF\xD8\xFF an asset in another album").unwrap();
    let outsider = ws.import_asset(elsewhere, &p).unwrap();

    let stack = Uuid::now_v7();
    assert!(matches!(
        ws.add_stack_label(stack, "empty"),
        Err(LifecycleError::NotFound(_))
    ));
    ws.set_stack_membership(&a, burst(stack)).unwrap();
    ws.set_stack_membership(&b, burst(stack)).unwrap();
    assert!(matches!(
        ws.set_stack_membership(&outsider, burst(stack)),
        Err(LifecycleError::StackAlbumMismatch { stack_album, asset_album, .. })
            if stack_album == album && asset_album == elsewhere
    ));

    ws.add_stack_label(stack, "hdr").unwrap();
    ws.add_stack_label(stack, "best").unwrap();
    assert_eq!(ws.remove_stack_label(stack, "best").unwrap(), 1);
    assert_eq!(
        ws.stack_labels(stack).unwrap(),
        std::collections::BTreeSet::from(["hdr".to_string()])
    );
    let doc = ws.stack_doc(stack).unwrap();
    assert_eq!(doc.album_id, album);
    assert!(doc.verify(ws.device_directory()));

    // The sealed record opens under the album's key and merges idempotently.
    let wire = ws.seal_stack_doc(stack).unwrap();
    ws.apply_remote_stack_doc(stack, album, &wire).unwrap();
    assert_eq!(
        ws.stack_labels(stack).unwrap(),
        std::collections::BTreeSet::from(["hdr".to_string()])
    );
    assert!(ws.apply_remote_stack_doc(stack, elsewhere, &wire).is_err());
}

/// A stack in `album` holding one member, labelled `hdr`.
fn labelled_stack(ws: &mut Workspace, album: Uuid, src: &Path) -> Uuid {
    let [member, _, _] = import_trio(ws, album, src);
    let stack = Uuid::now_v7();
    ws.set_stack_membership(&member, burst(stack)).unwrap();
    ws.add_stack_label(stack, "hdr").unwrap();
    stack
}

/// A remote stack record that opens under the album's AMK is still refused when another
/// account's identity key signed it, or when it places the stack in another album; nothing
/// is merged.
#[test]
fn a_remote_stack_record_another_account_signed_is_refused() {
    use capsule_core::crypto::keys::{HybridSigningKey, Signer};
    use capsule_core::metadata::crdt::AddId;

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Burst").unwrap();
    let elsewhere = ws.create_album("Elsewhere").unwrap();
    let stack = labelled_stack(&mut ws, album, src.path());
    let keys = ws.album(&album).unwrap();
    let amk = Amk::from_bytes(keys.amks[&keys.current_epoch]);
    let author = ws.author();
    let forge = |album_id: Uuid, signer: &dyn Signer| {
        let mut doc = StackDocV1::new(stack, album_id);
        doc.labels.add(
            "forged".into(),
            AddId {
                device: Uuid::from_u128(0xC),
                counter: 0,
            },
        );
        doc.sign(author, signer).unwrap();
        doc.seal(&amk, AmkVersion(1)).unwrap()
    };

    let foreign = forge(album, &HybridSigningKey::generate());
    assert!(matches!(
        ws.apply_remote_stack_doc(stack, album, &foreign),
        Err(LifecycleError::UnverifiedDocument(id)) if id == stack
    ));
    let misplaced = forge(elsewhere, ws.device_signer());
    assert!(matches!(
        ws.apply_remote_stack_doc(stack, album, &misplaced),
        Err(LifecycleError::UnverifiedDocument(id)) if id == stack
    ));
    assert_eq!(
        ws.stack_labels(stack).unwrap(),
        std::collections::BTreeSet::from(["hdr".to_string()])
    );
}

/// A persisted stack record that was altered after signing, or filed under another stack's
/// id, is refused when read rather than trusted.
#[test]
fn a_tampered_persisted_stack_record_is_refused() {
    use capsule_core::metadata::crdt::AddId;

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Burst").unwrap();
    let stack = labelled_stack(&mut ws, album, src.path());
    let path = stack_doc_path(lib.path(), &stack);

    let mut doc = ws.stack_doc(stack).unwrap();
    doc.labels.add(
        "injected".into(),
        AddId {
            device: Uuid::from_u128(0xC),
            counter: 0,
        },
    );
    fs::write(&path, doc.to_canonical_vec()).unwrap();
    assert!(matches!(
        ws.stack_doc(stack),
        Err(LifecycleError::UnverifiedDocument(id)) if id == stack
    ));

    let mut other = StackDocV1::new(Uuid::now_v7(), album);
    other.sign(ws.author(), ws.device_signer()).unwrap();
    fs::write(&path, other.to_canonical_vec()).unwrap();
    assert!(matches!(
        ws.stack_doc(stack),
        Err(LifecycleError::UnverifiedDocument(id)) if id == stack
    ));

    fs::write(&path, b"not a record").unwrap();
    assert!(matches!(
        ws.stack_doc(stack),
        Err(LifecycleError::Document(_))
    ));
}

/// Labels read for many stacks are those read for each, whatever became of its record, and take one
/// look at each asset and not one for each stack.
#[test]
fn the_labels_of_many_stacks_are_read_in_one_pass() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Burst").unwrap();
    let alone = |ws: &mut Workspace| {
        let stack = Uuid::now_v7();
        let photo = src.path().join(format!("{stack}.jpg"));
        let bytes = [b"\xFF\xD8\xFF", stack.as_bytes().as_slice()].concat();
        fs::write(&photo, bytes).expect("a photo");
        let member = ws.import_asset(album, &photo).expect("an import");
        ws.set_stack_membership(&member, burst(stack))
            .expect("a member");
        (stack, member)
    };
    let (labelled, _) = alone(&mut ws);
    ws.add_stack_label(labelled, "hdr").unwrap();
    let (without_record, _) = alone(&mut ws);
    let (in_trash, member) = alone(&mut ws);
    ws.soft_delete(&member, None).unwrap();
    let (labelled_in_trash, member) = alone(&mut ws);
    ws.add_stack_label(labelled_in_trash, "best").unwrap();
    ws.soft_delete(&member, None).unwrap();
    let (unreadable, _) = alone(&mut ws);
    fs::write(stack_doc_path(lib.path(), &unreadable), b"not a record").unwrap();
    let (misfiled, _) = alone(&mut ws);
    fs::copy(
        stack_doc_path(lib.path(), &labelled),
        stack_doc_path(lib.path(), &misfiled),
    )
    .unwrap();
    let stacks = [
        labelled,
        without_record,
        in_trash,
        labelled_in_trash,
        unreadable,
        misfiled,
        Uuid::now_v7(),
    ];

    let said = |read: Result<BTreeSet<String>>| read.map_err(|error| error.to_string());
    let each: Vec<_> = stacks.iter().map(|id| said(ws.stack_labels(*id))).collect();
    let before = ws.asset_visits();
    let read = ws.labels_of_stacks(&stacks);
    assert_eq!(ws.asset_visits() - before, ws.asset_ids().len());
    let read: Vec<_> = read.into_iter().map(said).collect();
    assert_eq!(read, each);
    let is_ok: Vec<bool> = read.iter().map(std::result::Result::is_ok).collect();
    assert_eq!(is_ok, [true, true, false, true, false, false, false]);

    let before = ws.asset_visits();
    assert!(ws.labels_of_stacks(&[]).is_empty());
    assert_eq!(ws.asset_visits(), before, "no stack, nothing to look for");
}
