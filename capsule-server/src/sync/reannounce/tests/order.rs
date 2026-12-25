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
