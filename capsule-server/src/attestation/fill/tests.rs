use capsule_core::crypto::keys::HybridSigningKey;

use super::*;
use crate::attestation::conformance::draft;
use crate::attestation::{InMemoryReceipts, LocalAttestationKey};
use crate::ledger::InMemoryLedger;
use crate::store::memory::ManualClock;

fn context(receipts: &Arc<InMemoryReceipts>, ledger: &Arc<InMemoryLedger>) -> AttestationContext {
    AttestationContext::new(
        receipts.clone(),
        Arc::new(LocalAttestationKey::new(
            "capsule.test",
            HybridSigningKey::from_seed64(&[4; 64]),
        )),
        Timestamp::UNIX_EPOCH,
    )
    .with_ledger(ledger.clone())
}

/// A comparison on a host without the attestation key.
fn looking<'a>(
    receipts: &'a InMemoryReceipts,
    ledger: &'a InMemoryLedger,
    clock: &'a ManualClock,
) -> Reconciliation<'a> {
    Reconciliation {
        receipts,
        ledger,
        attestation: None,
        clock,
        settled: Timestamp::MAX,
    }
}

/// #1602: what a crash left in the database alone reaches the ledger, and only then leaves the
/// database; what the ledger holds already is not written twice; and a lost copy is named.
#[tokio::test]
async fn every_receipt_ends_in_the_ledger_alone() {
    let receipts = Arc::new(InMemoryReceipts::new());
    let ledger = Arc::new(InMemoryLedger::new());
    let attestation = context(&receipts, &ledger);
    let clock = Arc::new(ManualClock::new(
        "2026-02-01T00:00:00Z".parse().expect("an instant"),
    ));
    let mut issued = Vec::new();
    for name in ["1", "2", "3"] {
        let draft = draft("fill", name, "asset", name.as_bytes());
        issued.push(
            receipts
                .issue(draft, attestation.signer())
                .await
                .expect("issued"),
        );
    }
    let owner = OwnerId::new(issued[0].core.owner_id.clone().expect("version 2"));
    // The first reached the ledger, and the server stopped before the database heard of it.
    let indexed = LedgerEvent::Indexed {
        upload_id: issued[0].core.upload_id.clone(),
        asset_id: issued[0].core.asset_id.clone(),
        sync_seq: None,
        album_seq: None,
        receipt: Some(Box::new(issued[0].clone())),
    };
    ledger
        .append(&owner, indexed, clock.now(), attestation.signer())
        .await
        .expect("an append lands");

    // Without a key nothing is written, and what is missing is named.
    let entries = ledger.scan(&owner).await.expect("a scan").entries;
    let found = reconcile(&looking(&receipts, &ledger, &clock), &owner, &entries)
        .await
        .expect("reconciled");
    assert_eq!(found.unledgered.len(), 2);
    assert_eq!((found.dropped, found.appended), (0, 0));

    at_boot(attestation.clone(), clock.clone()).await;
    let entries = ledger.scan(&owner).await.expect("a scan").entries;
    assert_eq!(
        entries.len(),
        4,
        "a checkpoint and the two missing, and not the first again"
    );
    let asset = crate::store::AssetId::new(issued[0].core.asset_id.clone());
    let filed = receipts.filed_for_asset(&asset).await.expect("read");
    let places: Vec<_> = filed.iter().map(|filed| filed.place.clone()).collect();
    assert_eq!(
        places,
        [1, 3, 4].map(ReceiptPlace::Ledger),
        "the database keeps where each is and no bytes"
    );
    assert_eq!(
        attestation.receipts_for_asset(&asset).await.expect("read"),
        issued,
        "and they are served from the ledger as they were signed"
    );
    assert!(receipts.owners(true).await.expect("read").is_empty());

    // The ledger loses its tail: the receipt it held is reported, and is not served as absent.
    let raw = ledger.raw(&owner);
    let kept: usize = entries[..3]
        .iter()
        .map(|entry| crate::ledger::encode_frame(entry).len())
        .sum();
    ledger.replace_raw(&owner, raw[..kept].to_vec());
    let found = reconcile(&looking(&receipts, &ledger, &clock), &owner, &entries[..3])
        .await
        .expect("reconciled");
    assert_eq!(found.lost.len(), 1);
    assert_eq!(found.lost[0].seq, 3);
    attestation
        .receipts_for_asset(&asset)
        .await
        .expect_err("a lost receipt is an error");
}
