use super::{KEEP_REPAIRED, Standing, prune};
use crate::blob::{BlobStore as _, QuarantineReason};
use crate::gc::tests::Harness;
use crate::gc::{Mode, collect};
use crate::index::AssetIndex as _;

/// Quarantine `address` as damaged, now.
async fn damage(h: &Harness, address: &crate::blob::ContentAddress) {
    let reason = QuarantineReason {
        code: "test".to_owned(),
        detail: "damaged".to_owned(),
        at: h.clock.now(),
    };
    assert!(h.blobs.quarantine(address, reason).await.expect("held"));
}

use crate::store::Clock as _;

#[tokio::test]
async fn a_repaired_address_gives_up_its_damaged_bytes_after_30_days_and_no_other_does() {
    let h = Harness::new();
    let repaired = h.publish("repaired", b"repaired").await;
    let lost = h.publish("lost", b"lost").await;
    for address in [&repaired, &lost] {
        damage(&h, address).await;
        h.index
            .record_loss(address, h.clock.now())
            .await
            .expect("a loss");
    }
    h.blobs.put(&repaired, b"repaired").await.expect("repair");
    h.index
        .record_repair(&repaired, h.clock.now())
        .await
        .expect("a repair");

    h.clock
        .advance(KEEP_REPAIRED - jiff::SignedDuration::from_secs(1));
    let early = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert!(early.released.is_empty());

    h.clock.advance(jiff::SignedDuration::from_secs(1));
    let dry = collect(&h.context, Mode::DryRun).await.expect("a pass");
    assert_eq!(dry.released, vec![repaired.clone()]);
    assert_eq!(h.blobs.quarantined().await.expect("held").len(), 2);

    let applied = collect(&h.context, Mode::Apply).await.expect("a pass");
    assert_eq!(applied.released, vec![repaired.clone()]);
    let held = h.blobs.quarantined().await.expect("held");
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].address, lost);
    assert_eq!(h.index.losses().await.expect("losses").len(), 1);
    assert!(h.blobs.stat(&repaired).await.expect("stat").is_some());
}

#[tokio::test]
async fn a_prune_lists_first_and_deletes_only_what_is_old_enough() {
    let h = Harness::new();
    let old = h.publish("old", b"old").await;
    damage(&h, &old).await;
    h.index
        .record_loss(&old, h.clock.now())
        .await
        .expect("a loss");
    let day = jiff::SignedDuration::from_hours(24);
    h.clock.advance(day * 10);
    let new = h.publish("new", b"new").await;
    damage(&h, &new).await;

    for mode in [Mode::DryRun, Mode::Apply] {
        let held = h.blobs.quarantined().await.expect("held").len();
        assert_eq!(held, 2, "a listing deletes nothing");
        let report = prune(&h.context, day * 10, mode).await.expect("a prune");
        assert_eq!(report.younger, 1);
        assert_eq!(report.chosen.len(), 1);
        assert_eq!(report.chosen[0].0.address, old);
        assert_eq!(report.chosen[0].1, Standing::Lost);
    }
    let held = h.blobs.quarantined().await.expect("held");
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].address, new);
}
