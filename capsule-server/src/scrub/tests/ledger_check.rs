//! Check 6: every owner ledger verifies, and every write it records has its row.

use capsule_core::crypto::keys::HybridSigningKey;

use super::*;
use crate::attestation::{LocalAttestationKey, PublishedKey, ReceiptSigner as _};
use crate::ledger::replay::LedgerKeys;
use crate::ledger::{ChainFault, InMemoryLedger, LedgerEvent};

fn signer(seed: u8) -> LocalAttestationKey {
    LocalAttestationKey::new("server.test", HybridSigningKey::from_seed64(&[seed; 64]))
}

fn keys(signer: &LocalAttestationKey) -> LedgerKeys {
    LedgerKeys::new(vec![PublishedKey {
        key_id: signer.key_id(),
        public: signer.verifying_key(),
        active_from: Timestamp::UNIX_EPOCH,
        active_to: None,
        succession: None,
    }])
}

fn custody(upload: &str, asset: &AssetId) -> LedgerEvent {
    LedgerEvent::Custody {
        upload_id: upload.to_owned(),
        asset_id: asset.as_str().to_owned(),
        blob_role: "metadata".to_owned(),
        content_hash: hash_bytes(upload.as_bytes()),
        size: 1,
        manifest_sha256: None,
        upload_user_id: "scrub-owner".to_owned(),
        uploader_device: None,
        received_at: "2026-01-01T00:00:00Z".to_owned(),
        reannounced: false,
    }
}

fn indexed(upload: &str, asset: &AssetId) -> LedgerEvent {
    LedgerEvent::Indexed {
        upload_id: upload.to_owned(),
        asset_id: asset.as_str().to_owned(),
        sync_seq: Some(1),
        album_seq: Some(1),
        receipt: None,
    }
}

async fn append(ledger: &InMemoryLedger, signer: &LocalAttestationKey, event: LedgerEvent) {
    ledger
        .append(
            &OwnerId::new("scrub-owner"),
            event,
            Timestamp::UNIX_EPOCH,
            signer,
        )
        .await
        .expect("an append lands");
}

#[tokio::test]
async fn a_ledger_whose_writes_all_have_rows_is_clean() {
    let h = Harness::new();
    h.publish("ledgered").await;
    let signer = signer(9);
    let ledger = Arc::new(InMemoryLedger::new());
    let id = asset_id("ledgered");
    append(&ledger, &signer, custody("u1", &id)).await;
    append(&ledger, &signer, indexed("u1", &id)).await;

    let context = h.context.clone().with_ledger(ledger, keys(&signer));
    let report = scrub(&context, Depth::Structural).await.expect("a pass");
    assert!(report.is_clean(), "found {:?}", report.findings);
    assert!(!report.ledger_links_only);
}

#[tokio::test]
async fn a_ledgered_write_without_its_row_is_reported_once_and_a_refused_one_is_not() {
    let h = Harness::new();
    let signer = signer(9);
    let ledger = Arc::new(InMemoryLedger::new());
    let lost = AssetId::new("lost-asset");
    let refused = AssetId::new("refused-asset");
    append(&ledger, &signer, custody("u1", &lost)).await;
    append(&ledger, &signer, indexed("u1", &lost)).await;
    append(&ledger, &signer, custody("u2", &lost)).await;
    append(&ledger, &signer, custody("u3", &refused)).await;
    append(
        &ledger,
        &signer,
        LedgerEvent::Refused {
            upload_id: "u3".to_owned(),
            asset_id: refused.as_str().to_owned(),
            reason: "conflict".to_owned(),
        },
    )
    .await;
    let before = h.snapshot().await;

    let context = h.context.clone().with_ledger(ledger, keys(&signer));
    let report = scrub(&context, Depth::Structural).await.expect("a pass");
    assert_eq!(
        report.findings,
        vec![Finding::LedgerEntryUnindexed {
            owner: OwnerId::new("scrub-owner"),
            ledger_seq: 1,
            asset: lost,
        }]
    );
    assert_eq!(h.snapshot().await, before, "the scrub changed the store");
}

#[tokio::test]
async fn a_broken_ledger_is_reported_and_nothing_after_the_break_is_trusted() {
    let h = Harness::new();
    let signer = signer(9);
    let owner = OwnerId::new("scrub-owner");
    let first = AssetId::new("first");
    let after = AssetId::new("after-the-break");
    // The second entry is signed by a key this server never published: a forgery.
    let ledger = Arc::new(InMemoryLedger::new());
    append(&ledger, &signer, custody("u1", &first)).await;
    let forged = LedgerEvent::Lifecycle {
        terms: None,
        asset_id: first.as_str().to_owned(),
        action: crate::gc::PURGE_ACTION.to_owned(),
        manifest_hash: None,
        sync_seq: None,
        album_seq: None,
    };
    append(&ledger, &self::signer(3), forged).await;
    append(&ledger, &signer, custody("u2", &after)).await;

    let context = h.context.clone().with_ledger(ledger.clone(), keys(&signer));
    let report = scrub(&context, Depth::Structural).await.expect("a pass");
    assert_eq!(
        report.findings.first(),
        Some(&Finding::LedgerBroken {
            owner,
            verified: 1,
            fault: ChainFault::UnknownKey { seq: 2 },
        })
    );
    // `first` has no row and is inside the verified prefix; `after` is past the break.
    assert_eq!(report.count("ledger_entry_unindexed"), 1);
}

#[tokio::test]
async fn without_keys_the_check_verifies_links_and_says_so() {
    let h = Harness::new();
    let context = h
        .context
        .clone()
        .with_ledger(Arc::new(InMemoryLedger::new()), LedgerKeys::default());
    let report = scrub(&context, Depth::Structural).await.expect("a pass");
    assert!(report.ledger_links_only);
    assert!(report.is_clean());
}

/// An owner whose ledger lost every entry is not listed by the ledger; its anchor is, so the
/// cut at position 0 is still reported.
#[tokio::test]
async fn a_ledger_that_lost_every_entry_is_reported_from_its_anchor() {
    use crate::index::AssetIndex as _;
    use crate::ledger::LedgerHead;

    let h = Harness::new();
    let owner = OwnerId::new("emptied-owner");
    h.index
        .record_ledger_head(
            &owner,
            LedgerHead {
                seq: 2,
                hash: hash_bytes(b"the entry that was lost"),
            },
            jiff::Timestamp::UNIX_EPOCH,
        )
        .await
        .expect("anchored");
    let context = h
        .context
        .clone()
        .with_ledger(Arc::new(InMemoryLedger::new()), LedgerKeys::default());
    let report = scrub(&context, Depth::Structural).await.expect("a pass");
    assert_eq!(
        report.findings,
        vec![Finding::LedgerBroken {
            owner,
            verified: 0,
            fault: ChainFault::BehindAnchor {
                found: 0,
                anchored: 2,
            },
        }]
    );
}

/// A ledger cut at an entry boundary is a valid shorter chain; against the head the index
/// recorded it is a break, with the keys and without them, and the scrub moves no anchor (#757).
#[tokio::test]
async fn a_boundary_cut_is_reported_against_the_recorded_head() {
    use crate::index::AssetIndex as _;
    use crate::ledger::{LedgerHead, OwnerLedger as _};

    let h = Harness::new();
    h.publish("ledgered").await;
    let signer = signer(9);
    let owner = OwnerId::new("scrub-owner");
    let id = asset_id("ledgered");
    let ledger = Arc::new(InMemoryLedger::new());
    append(&ledger, &signer, custody("u1", &id)).await;
    append(&ledger, &signer, indexed("u1", &id)).await;
    // The entry that was cut away: written, anchored, then lost with the tail.
    let lost = InMemoryLedger::new();
    for event in [custody("u1", &id), indexed("u1", &id), custody("u2", &id)] {
        append(&lost, &signer, event).await;
    }
    let gone = lost.scan(&owner).await.expect("scan").entries[2].clone();
    let anchor = LedgerHead {
        seq: gone.core.seq,
        hash: gone.chain_hash(),
    };
    h.index
        .record_ledger_head(&owner, anchor, jiff::Timestamp::UNIX_EPOCH)
        .await
        .expect("anchored");

    for keys in [keys(&signer), LedgerKeys::default()] {
        let context = h.context.clone().with_ledger(ledger.clone(), keys);
        let report = scrub(&context, Depth::Structural).await.expect("a pass");
        assert_eq!(
            report.findings,
            vec![Finding::LedgerBroken {
                owner: owner.clone(),
                verified: 2,
                fault: ChainFault::BehindAnchor {
                    found: 2,
                    anchored: 3,
                },
            }]
        );
    }
    assert_eq!(
        h.index.ledger_head(&owner).await.expect("read"),
        Some(anchor),
        "the scrub moved the anchor"
    );
}

/// Check 9: a receipt a crash kept from the ledger is appended by a host with the key and reported
/// by one without, and one that neither side holds is a finding (#1602).
#[tokio::test]
async fn a_receipt_the_ledger_lacks_is_appended_or_reported() {
    use crate::attestation::conformance::draft;
    use crate::attestation::{AttestationContext, InMemoryReceipts, ReceiptLog as _};

    let h = Harness::new();
    let key = signer(9);
    let keys = keys(&key);
    let ledger = Arc::new(InMemoryLedger::new());
    let receipts = Arc::new(InMemoryReceipts::new());
    let issued = receipts
        .issue(draft("scrub", "1", "asset", b"one"), &key)
        .await
        .expect("issued");
    let attestation =
        AttestationContext::new(receipts.clone(), Arc::new(key), Timestamp::UNIX_EPOCH)
            .with_ledger(ledger.clone());
    let scrubbed = async |attestation| {
        let context = h
            .context
            .clone()
            .with_ledger(ledger.clone(), keys.clone())
            .with_receipts(receipts.clone(), attestation);
        scrub(&context, Depth::Structural).await.expect("a pass")
    };

    h.clock
        .advance(jiff::SignedDuration::from_hours(24 * 365 * 60));
    let report = scrubbed(None).await;
    assert_eq!(report.count("receipt_unledgered"), 1);
    assert_eq!(report.receipts_ledgered, 0);

    let report = scrubbed(Some(attestation)).await;
    assert_eq!(report.count("receipt_unledgered"), 0);
    assert_eq!(report.receipts_ledgered, 1);
    let owner = OwnerId::new(issued.core.owner_id.expect("version 2"));
    assert!(scrubbed(None).await.is_clean());

    ledger.replace_raw(&owner, Vec::new());
    assert_eq!(scrubbed(None).await.count("receipt_lost"), 1);
}
