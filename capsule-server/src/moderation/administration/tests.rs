use super::*;
use crate::index::conformance::publish;
use crate::index::memory::InMemoryAssetIndex;
use crate::moderation::InMemoryModeration;
use crate::moderation::conformance::signer;
use crate::store::memory::ManualClock;

struct Harness {
    operator: ModerationAdministration,
    store: Arc<InMemoryModeration>,
    index: Arc<dyn AssetIndex>,
}

fn harness(signer: Option<Arc<dyn ReceiptSigner>>) -> Harness {
    let store = Arc::new(InMemoryModeration::new());
    let index: Arc<dyn AssetIndex> = Arc::new(InMemoryAssetIndex::default());
    store.hold_in(&index);
    let clock = Arc::new(ManualClock::default());
    Harness {
        operator: ModerationAdministration::new(store.clone(), index.clone(), signer, clock),
        store,
        index,
    }
}

fn signing() -> Harness {
    harness(Some(Arc::new(signer())))
}

impl Harness {
    async fn actions(&self, user: &str) -> Vec<(ModerationAction, bool)> {
        let events = self.store.events_for_user(&UserId::new(user)).await;
        events
            .expect("the record reads")
            .into_iter()
            .map(|recorded| (recorded.event.action, recorded.entry.is_some()))
            .collect()
    }

    async fn held(&self, asset: &AssetId) -> Option<ServingHold> {
        let row = self.index.read(asset).await.expect("the index reads");
        row.expect("the asset is there").hold
    }
}

#[tokio::test]
async fn a_suspension_and_its_end_are_recorded_once_each() {
    let h = signing();
    let user = UserId::new("ada");
    for (suspend, changed) in [(true, true), (true, false), (false, true), (false, false)] {
        let done = h.operator.suspend(&user, suspend, None, Mode::Apply).await;
        assert_eq!(done.expect("it is applied"), changed);
        let standing = h.store.standing(&user).await.expect("the standing reads");
        assert_eq!(standing.may_write(), !suspend);
    }
    assert_eq!(
        h.actions("ada").await,
        [
            (ModerationAction::Suspended, true),
            (ModerationAction::Reinstated, true)
        ]
    );
}

/// A dry run writes nothing and needs no key. An applied act without the key is refused, since it
/// could not be recorded.
#[tokio::test]
async fn nothing_is_done_that_cannot_be_recorded() {
    let h = harness(None);
    let user = UserId::new("ada");
    let (asset, _) = publish(h.index.as_ref(), "unsigned", 1).await;
    let takedown = Some(ServingHold::Takedown);

    let dry = h.operator.suspend(&user, true, None, Mode::DryRun).await;
    assert!(dry.expect("a dry run answers"));
    let dry = h.operator.hold(&asset, takedown, None, Mode::DryRun).await;
    assert!(matches!(dry, Ok(HoldReport::Applied(_))), "{dry:?}");

    let refused = h.operator.suspend(&user, true, None, Mode::Apply).await;
    assert!(matches!(refused, Err(ActError::NoSigner)), "{refused:?}");
    let refused = h.operator.hold(&asset, takedown, None, Mode::Apply).await;
    assert!(matches!(refused, Err(ActError::NoSigner)), "{refused:?}");

    let standing = h.store.standing(&user).await.expect("the standing reads");
    assert!(standing.may_write());
    assert_eq!(h.held(&asset).await, None);
    assert!(h.actions("unsigned-owner").await.is_empty());
}

/// Holding one asset lists the others with its bytes and leaves them as they are.
#[tokio::test]
async fn a_hold_lists_the_others_with_the_bytes_and_leaves_them() {
    let h = signing();
    let index = h.index.as_ref();
    let (asset, _) = publish(index, "first", 1).await;
    let (other, _) = publish(index, "second", 1).await;
    let shared = crate::index::conformance::blob(crate::store::BlobRole::Original, "shared-bytes");
    for holder in [&asset, &other] {
        let recorded = index.record_blob(holder, shared.clone()).await;
        recorded.expect("the original is recorded");
    }

    let reason = Some("copyright".to_owned());
    let takedown = Some(ServingHold::Takedown);
    let report = h.operator.hold(&asset, takedown, reason, Mode::Apply).await;
    let Ok(HoldReport::Applied(held)) = report else {
        panic!("the hold is applied: {report:?}")
    };
    assert_eq!(held.owner_id.as_str(), "first-owner");
    let others: Vec<_> = held.others.iter().map(|h| &h.asset_id).collect();
    assert_eq!(others, [&other]);
    assert_eq!(held.others[0].album_id.as_str(), "second-album");
    assert_eq!(h.held(&asset).await, takedown);
    assert_eq!(h.held(&other).await, None);

    let again = h.operator.hold(&asset, takedown, None, Mode::Apply).await;
    assert!(matches!(again, Ok(HoldReport::Unchanged(_))), "{again:?}");
    let lifted = h.operator.hold(&asset, None, None, Mode::Apply).await;
    assert!(matches!(lifted, Ok(HoldReport::Applied(_))), "{lifted:?}");
    assert_eq!(h.held(&asset).await, None);
    assert_eq!(
        h.actions("first-owner").await,
        [
            (ModerationAction::TakenDown, true),
            (ModerationAction::HoldLifted, true)
        ]
    );
    assert!(h.actions("second-owner").await.is_empty());

    let holders = h.operator.holders(&shared.address).await;
    assert_eq!(holders.expect("the index answers").len(), 2);
    let nowhere = AssetId::new("nowhere");
    let missing = h.operator.hold(&nowhere, takedown, None, Mode::Apply).await;
    assert!(matches!(missing, Ok(HoldReport::NoSuchAsset)));
    assert_eq!(h.held(&other).await, None);
}
