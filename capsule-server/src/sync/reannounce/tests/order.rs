//! Which write a rebuild makes the head, where the ledger's order is not the index's.

use super::*;

/// The index takes `record`, which its row's head leads to, and nothing is ledgered of it.
async fn take(server: &Server, asset: &Asset, record: &[u8]) -> FeedPosition {
    let core = manifest::parse_valid(record).expect("a record").core;
    let action = match core.action {
        Action::Delete => OpAction::Delete,
        Action::TrashRestore => OpAction::TrashRestore,
        _ => OpAction::MetadataUpdate,
    };
    let row = row_of(&server.index, asset).await;
    let op = LifecycleOp {
        asset_id: row.asset_id.clone(),
        owner_id: row.owner_id.clone(),
        album_id: row.album_id.clone(),
        action,
        manifest_hash: hash_bytes(record),
        prior_provenance_hash: core.prior_provenance_hash,
        amk_version: 0,
        provenance: OpBlob {
            address: address(record),
            size: record.len() as u64,
        },
        metadata: None,
        original: None,
        releases: None,
        retention_until: asked_until(&core, at()),
        terms: alices_terms(),
        at: at(),
    };
    let outcome = server.index.apply_op(op).await.expect("decided");
    let OpOutcome::Applied { row, .. } = outcome else {
        panic!("it is applied: {outcome:?}");
    };
    row.position().expect("a position")
}

/// Ledger the index's answer to `record`.
async fn answer(server: &Server, asset: &Asset, record: &[u8], position: FeedPosition) {
    let signed = manifest::parse_valid(record).expect("a record").core.action;
    let event = LedgerEvent::Lifecycle {
        asset_id: asset.asset_id().as_str().to_owned(),
        action: op_token(signed)
            .unwrap_or(OpAction::MetadataUpdate.as_str())
            .to_owned(),
        manifest_hash: Some(hash_bytes(record)),
        sync_seq: Some(position.owner),
        album_seq: Some(position.album),
        terms: (signed == Action::Delete).then(alices_terms),
    };
    let owner = OwnerId::new(alice().to_string());
    let ledger = &server.ledger;
    ledger
        .append(&owner, event, at(), server.signer.as_ref())
        .await
        .expect("ledgered");
}

/// The rebuilt row is the live one, and lacks no record that the live one holds.
async fn assert_rebuilt_as_live(server: &Server, asset: &Asset, case: &str) -> AssetRow {
    let live = row_of(&server.index, asset).await;
    let rebuilt = row_of(&*server.rebuilt().await, asset).await;
    assert_eq!(rebuilt.chain_head, live.chain_head, "{case}");
    assert_eq!(
        (rebuilt.state, rebuilt.retention_until, rebuilt.position()),
        (live.state, live.retention_until, live.position()),
        "{case}"
    );
    for held in live.chain() {
        assert!(rebuilt.chain().any(|kept| kept == held), "{case}: {held}");
    }
    rebuilt
}

/// The index loses a row that the ledger has, and a client announces it again: the ledger then
/// holds the chain twice, from its create on.
#[tokio::test]
async fn a_row_announced_again_after_it_was_lost_is_rebuilt_at_the_record_announced() {
    let moves = [Action::Delete, Action::TrashRestore];
    let mut wrong = Vec::new();
    for (case, ledgered, announced) in [
        ("create and delete", 2, 1),
        ("create, delete and restore", 3, 2),
        ("at its delete after a ledgered restore", 3, 1),
    ] {
        let server = Server::new();
        let asset = Asset::new(case);
        asset.hold(&server).await;
        let (chain, _) = moved(&asset, &moves);
        announce_all(&server, &chain[..ledgered]).await;
        server.index.lose(&asset.asset_id());
        announce_all(&server, &chain[announced..=announced]).await;
        let check = async move { assert_rebuilt_as_live(&server, &asset, case).await };
        if tokio::spawn(check).await.is_err() {
            wrong.push(case);
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// A database backup older than the ledger is restored, so the index no longer has a delete that
/// the ledger holds. Another device's edit is then accepted on the record before it.
#[tokio::test]
async fn an_edit_accepted_after_an_older_backup_came_back_outlives_the_lost_delete() {
    // The edit's number is below, at and above the delete's.
    for others in 0..3 {
        let server = Server::new();
        let (asset, other) = (Asset::new("rolled-back"), Asset::new("beside-it"));
        asset.hold(&server).await;
        other.hold(&server).await;
        let (chain, _) = moved(&asset, &[Action::Delete]);
        announce_all(&server, &chain[..1]).await;
        let backup = server.index.backup();
        announce_all(&server, &[other.create()]).await;
        announce_all(&server, &chain[1..]).await;
        backup(&server.index);
        let (beside, _) = moved(&other, &[Action::DerivativeAdd]);
        announce_all(&server, &beside[..others]).await;

        let edit = asset.after(&chain[0], Action::MetadataUpdate);
        announce_all(&server, std::slice::from_ref(&edit)).await;
        assert_eq!(
            row_of(&server.index, &asset).await.state,
            AssetState::Visible
        );
        let rebuilt = assert_rebuilt_as_live(&server, &asset, &format!("{others} others")).await;
        // The server did accept the delete, so a rebuild does not let go of its record either.
        assert!(rebuilt.superseded.contains(&address(&chain[1])));
    }
}

/// Two writes of one asset reach the ledger in the opposite order to the index. Their numbers say
/// which was last.
#[tokio::test]
async fn concurrent_writes_are_ordered_by_their_numbers() {
    for answered_in_order in [true, false] {
        let server = Server::new();
        let asset = Asset::new("concurrent");
        asset.hold(&server).await;
        let (chain, _) = moved(&asset, &[Action::Delete, Action::TrashRestore]);
        announce_all(&server, &chain[..1]).await;
        let (delete, restore) = (&chain[1], &chain[2]);
        ledger_unanswered(&server, &asset, restore).await;
        ledger_unanswered(&server, &asset, delete).await;
        let deleted = take(&server, &asset, delete).await;
        let restored = take(&server, &asset, restore).await;
        if answered_in_order {
            answer(&server, &asset, delete, deleted).await;
            answer(&server, &asset, restore, restored).await;
        } else {
            answer(&server, &asset, restore, restored).await;
            answer(&server, &asset, delete, deleted).await;
        }
        assert_rebuilt_as_live(&server, &asset, "the restore was last").await;
    }
}

/// The history of seed 2426 of the model as it was: an op the index refused leads the ledger, then a
/// delete and its restore whose answers were lost, a checkpoint that leaves the delete out, and the
/// restore's answered retry. The retry says nothing for the checkpoint tried in between.
#[tokio::test]
async fn an_answered_retry_never_makes_a_stale_checkpoint_the_head() {
    let server = Server::new();
    let asset = Asset::new("retried-before-a-gap");
    asset.hold(&server).await;
    let (chain, _) = moved(&asset, &[Action::Delete, Action::TrashRestore]);
    announce_all(&server, &chain[..1]).await;
    let refused = asset.after(&chain[0], Action::MetadataUpdate);
    ledger_unanswered(&server, &asset, &refused).await;
    let restore = &chain[2];
    for record in &chain[1..] {
        ledger_unanswered(&server, &asset, record).await;
    }
    let mut gap = checkpoint_core(&asset, &chain);
    let replaced = &mut gap.checkpoint.as_mut().expect("a checkpoint").replaced;
    replaced.remove(0);
    ledger_unanswered(&server, &asset, &asset.record(gap)).await;
    take(&server, &asset, &chain[1]).await;
    let position = take(&server, &asset, restore).await;
    ledger_unanswered(&server, &asset, restore).await;
    answer(&server, &asset, restore, position).await;
    assert_rebuilt_as_live(&server, &asset, "the retried restore").await;
}

/// The index comes back without the row, and the device pushes the photo as it did the first time
/// instead of announcing it. The create is then ledgered again, and its row starts there: whatever the
/// ledger holds from before the loss, the photo is live and nothing of a window is left to purge it by.
#[tokio::test]
async fn a_photo_uploaded_again_after_its_row_was_lost_is_rebuilt_live() {
    use BlobRole::{Metadata, Original, Provenance};
    let deleted = &[Action::Delete][..];
    let restored = &[Action::Delete, Action::TrashRestore][..];
    let mut wrong = Vec::new();
    for (case, moves, is_purged) in [
        ("after a delete", deleted, false),
        ("after a confirmed purge", deleted, true),
        ("after a delete and a restore", restored, false),
    ] {
        for roles in [
            [Provenance, Metadata, Original],
            [Metadata, Provenance, Original],
            [Original, Metadata, Provenance],
        ] {
            // An older dump that lacks the row gives its numbers out again, and a lost row does not.
            for older in [true, false] {
                let server = Server::new();
                let asset = Asset::new("uploaded again");
                asset.hold(&server).await;
                let dump = server.index.backup();
                let (chain, _) = moved(&asset, moves);
                announce_all(&server, &chain).await;
                if is_purged {
                    purge(&server, &asset).await;
                }
                if older {
                    dump(&server.index);
                } else {
                    server.index.lose(&asset.asset_id());
                }
                upload_anew(&server, &asset, &roles, true).await;
                let what = format!("{case}, {roles:?}, older {older}");
                let live = row_of(&server.index, &asset).await;
                assert_eq!(live.state, AssetState::Visible, "{what}");
                let shown = what.clone();
                let check = async move {
                    let row = assert_rebuilt_as_live(&server, &asset, &shown).await;
                    assert_eq!(roles_of(&row), 3, "{shown}");
                };
                if tokio::spawn(check).await.is_err() {
                    wrong.push(what);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Two devices push the lost photo at once, so its blobs are stored, indexed and answered in any
/// order, and the one that completes the row may be ledgered first. The photo is live all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_photo_uploaded_again_side_by_side_is_rebuilt_live() {
    let deleted = &[Action::Delete][..];
    let restored = &[Action::Delete, Action::TrashRestore][..];
    let mut cases = Vec::new();
    for (case, moves, is_purged) in [
        ("after a delete", deleted, false),
        ("after a confirmed purge", deleted, true),
        ("after a delete and a restore", restored, false),
    ] {
        for custody in orders() {
            for index in orders() {
                for answers in [index, custody] {
                    let what = format!("{case}: {custody:?}, {index:?}, {answers:?}");
                    let check = async move {
                        let server = Server::new();
                        let asset = Asset::new("side by side");
                        asset.hold(&server).await;
                        let (chain, _) = moved(&asset, moves);
                        announce_all(&server, &chain).await;
                        if is_purged {
                            purge(&server, &asset).await;
                        }
                        server.index.lose(&asset.asset_id());
                        upload_side_by_side(&server, &asset, [custody, index, answers]).await;
                        let row = assert_rebuilt_as_live(&server, &asset, "side by side").await;
                        assert_eq!(row.state, AssetState::Visible);
                        assert_eq!(roles_of(&row), 3);
                    };
                    cases.push((what, tokio::spawn(check)));
                }
            }
        }
    }
    let mut wrong = Vec::new();
    for (what, check) in cases {
        if check.await.is_err() {
            wrong.push(what);
        }
    }
    assert!(wrong.is_empty(), "{} orders: {wrong:#?}", wrong.len());
}

/// The three blobs of a photo in each order.
fn orders() -> [[BlobRole; 3]; 6] {
    use BlobRole::{Metadata as M, Original as O, Provenance as P};
    [
        [P, M, O],
        [P, O, M],
        [M, P, O],
        [M, O, P],
        [O, P, M],
        [O, M, P],
    ]
}

/// Push the photo of `asset` with all its blobs in flight at once: stored, then indexed, then
/// answered, each in its own order.
async fn upload_side_by_side(server: &Server, asset: &Asset, steps: [[BlobRole; 3]; 3]) {
    let [custody, index, answers] = steps;
    reserve_anew(server, asset).await;
    let mut uploads = BTreeMap::new();
    for role in custody {
        uploads.insert(role, take_custody(server, asset, role).await);
    }
    let mut positions = BTreeMap::new();
    for role in index {
        positions.insert(role, index_blob(server, asset, role).await);
    }
    for role in answers {
        let upload = uploads.remove(&role).expect("in custody");
        answer_upload(server, asset, upload, positions[&role]).await;
    }
}

/// A purged row answers a blob that is sent again without a number too, but it stays purged.
#[tokio::test]
async fn an_upload_onto_a_purged_row_does_not_bring_it_back() {
    let server = Server::new();
    let asset = Asset::new("purged and pushed");
    asset.hold(&server).await;
    let (chain, _) = moved(&asset, &[Action::Delete]);
    announce_all(&server, &chain).await;
    purge(&server, &asset).await;
    let roles = [BlobRole::Provenance, BlobRole::Metadata, BlobRole::Original];
    upload_anew(&server, &asset, &roles, true).await;
    let live = row_of(&server.index, &asset).await;
    let rebuilt = row_of(&*server.rebuilt().await, &asset).await;
    assert_eq!(live.state, AssetState::Tombstoned);
    assert_eq!(rebuilt.state, AssetState::Tombstoned);
    assert_eq!(rebuilt.chain_head, live.chain_head);
}

/// How many roles `row` holds a blob of.
fn roles_of(row: &AssetRow) -> usize {
    roles(row)
        .into_iter()
        .map(|(role, _)| role)
        .collect::<BTreeSet<_>>()
        .len()
}

/// The retention worker purges `asset`, and the index confirms it.
async fn purge(server: &Server, asset: &Asset) {
    use crate::ledger::rebuild::{PURGE, PURGED};
    let owner = OwnerId::new(alice().to_string());
    let event = |action: &str, sync_seq| LedgerEvent::Lifecycle {
        asset_id: asset.asset_id().as_str().to_owned(),
        action: action.to_owned(),
        manifest_hash: None,
        sync_seq,
        album_seq: None,
        terms: None,
    };
    let append = async |event| {
        let entry = server
            .ledger
            .append(&owner, event, at(), server.signer.as_ref());
        entry.await.expect("ledgered").core.seq
    };
    let entry = append(event(PURGE, None)).await;
    let late = "2026-03-01T00:00:00Z".parse().expect("an instant");
    let purged = server.index.purge(&asset.asset_id(), late).await;
    assert!(matches!(purged, Ok(crate::index::PurgeOutcome::Purged(_))));
    append(event(PURGED, Some(entry))).await;
}
