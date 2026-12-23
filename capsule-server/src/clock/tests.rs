use capsule_core::crypto::hash::hash_bytes;

use super::*;
use crate::index::memory::InMemoryAssetIndex;
use crate::ledger::LedgerHead;
use crate::store::OwnerId;

fn at(seconds: i64) -> Timestamp {
    Timestamp::from_second(seconds).expect("a small instant")
}

/// An index whose one owner recorded `seconds`.
async fn recorded(seconds: i64) -> InMemoryAssetIndex {
    let index = InMemoryAssetIndex::new();
    record(&index, 1, seconds).await;
    index
}

async fn record(index: &InMemoryAssetIndex, seq: u64, seconds: i64) {
    let head = LedgerHead {
        seq,
        hash: hash_bytes(b"entry"),
    };
    index
        .record_ledger_head(&OwnerId::new("owner"), head, at(seconds))
        .await
        .expect("the in-memory index records");
}

#[tokio::test]
async fn a_clock_behind_what_was_recorded_is_refused_naming_both_instants() {
    let index = recorded(10_000).await;
    check_recorded(&index, at(20_000), None)
        .await
        .expect("a clock ahead is not checked");
    check_recorded(&index, at(9_700), None)
        .await
        .expect("five minutes behind is the tolerance");

    let refused = check_recorded(&index, at(9_699), None)
        .await
        .expect_err("past the tolerance");
    let message = refused.to_string();
    for named in [at(9_699), at(10_000)] {
        assert!(message.contains(&named.to_string()), "{message}");
    }

    check_recorded(&InMemoryAssetIndex::new(), at(0), None)
        .await
        .expect("a new server has nothing to compare with");
}

/// CK4: exactly that instant, once, and never a later fault.
#[tokio::test]
async fn an_acknowledgement_names_the_instant_and_does_not_outlive_it() {
    let index = recorded(10_000).await;
    let refused = check_recorded(&index, at(1_000), Some(at(9_999)))
        .await
        .expect_err("another instant acknowledges nothing");
    assert!(refused.to_string().contains("which is not it"), "{refused}");

    check_recorded(&index, at(1_000), Some(at(10_000)))
        .await
        .expect("the operator named it");
    check_recorded(&index, at(1_001), None)
        .await
        .expect("and need not again");

    // The clock is right now and records on; then it falls back. The old setting is still there.
    record(&index, 2, 5_000).await;
    check_recorded(&index, at(2_000), Some(at(10_000)))
        .await
        .expect_err("a later fault is a different instant");
}

#[test]
fn only_a_backward_step_past_the_tolerance_is_reported() {
    let start = Instant::now();
    let mut watch = StepWatch::new(at(1_000), start);
    let after = |seconds| start + Duration::from_secs(seconds);

    assert_eq!(watch.observe(at(1_005), after(5)), None, "in step");
    assert_eq!(watch.observe(at(1_009), after(10)), None, "a second behind");
    assert_eq!(watch.observe(at(9_000), after(15)), None, "a step forward");
    assert_eq!(
        watch.observe(at(8_000), after(20)),
        Some(SignedDuration::from_secs(1_005))
    );
    assert_eq!(watch.observe(at(8_005), after(25)), None, "reported once");
}
