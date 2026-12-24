//! Custody pairing and key-scoped verification.

use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::keys::HybridSigningKey;
use jiff::Timestamp;

use super::*;
use crate::attestation::{LocalAttestationKey, ReceiptSigner as _};
use crate::ledger::{ChainFault, InMemoryLedger, OwnerLedger as _};

fn signer(seed: u8) -> LocalAttestationKey {
    LocalAttestationKey::new("server.test", HybridSigningKey::from_seed64(&[seed; 64]))
}

fn published(signer: &LocalAttestationKey) -> PublishedKey {
    PublishedKey {
        key_id: signer.key_id(),
        public: signer.verifying_key(),
        active_from: Timestamp::UNIX_EPOCH,
        active_to: None,
        succession: None,
    }
}

fn custody_event(upload: &str) -> LedgerEvent {
    LedgerEvent::Custody {
        upload_id: upload.to_owned(),
        asset_id: format!("asset-{upload}"),
        blob_role: "metadata".to_owned(),
        content_hash: hash_bytes(upload.as_bytes()),
        size: 7,
        manifest_sha256: None,
        upload_user_id: "user-1".to_owned(),
        uploader_device: None,
        received_at: "2026-01-01T00:00:00Z".to_owned(),
        reannounced: false,
    }
}

fn indexed(upload: &str, sync_seq: Option<u64>) -> LedgerEvent {
    LedgerEvent::Indexed {
        upload_id: upload.to_owned(),
        asset_id: format!("asset-{upload}"),
        sync_seq,
        album_seq: sync_seq,
        receipt: None,
    }
}

async fn ledger_of(events: Vec<LedgerEvent>, signer: &LocalAttestationKey) -> LedgerScan {
    let ledger = InMemoryLedger::new();
    let owner = OwnerId::new("owner-1");
    for event in events {
        ledger
            .append(&owner, event, Timestamp::UNIX_EPOCH, signer)
            .await
            .expect("an append lands");
    }
    ledger.scan(&owner).await.expect("a scan reads")
}

#[tokio::test]
async fn each_custody_entry_is_paired_with_what_resolved_it() {
    let key = signer(1);
    let scan = ledger_of(
        vec![
            custody_event("a"),
            indexed("a", Some(3)),
            custody_event("b"),
            LedgerEvent::Refused {
                upload_id: "b".to_owned(),
                asset_id: "asset-b".to_owned(),
                reason: "conflict".to_owned(),
            },
            custody_event("c"),
        ],
        &key,
    )
    .await;

    let found = custody(&scan.entries);
    let resolutions: Vec<_> = found
        .iter()
        .map(|record| (record.upload_id.as_str(), record.resolution))
        .collect();
    assert_eq!(
        resolutions,
        vec![
            (
                "a",
                Resolution::Indexed {
                    sync_seq: Some(3),
                    album_seq: Some(3)
                }
            ),
            ("b", Resolution::Refused),
            ("c", Resolution::Unresolved),
        ]
    );
    assert_eq!(found[0].ledger_seq, 1);
    assert_eq!(found[0].content_hash, hash_bytes(b"a"));
}

#[tokio::test]
async fn a_resolution_before_its_custody_entry_resolves_nothing() {
    let key = signer(1);
    let scan = ledger_of(vec![indexed("a", Some(1)), custody_event("a")], &key).await;
    assert_eq!(custody(&scan.entries)[0].resolution, Resolution::Unresolved);
}

#[tokio::test]
async fn a_retried_custody_entry_is_resolved_by_the_one_resolution_after_both() {
    let key = signer(1);
    let scan = ledger_of(
        vec![
            custody_event("a"),
            custody_event("a"),
            indexed("a", Some(2)),
        ],
        &key,
    )
    .await;
    let found = custody(&scan.entries);
    assert_eq!(found.len(), 2);
    assert!(found.iter().all(|record| record.resolution
        == Resolution::Indexed {
            sync_seq: Some(2),
            album_seq: Some(2)
        }));
}

fn op(asset: &str, manifest: &[u8], sync_seq: Option<u64>) -> LedgerEvent {
    LedgerEvent::Lifecycle {
        terms: None,
        asset_id: asset.to_owned(),
        action: "delete".to_owned(),
        manifest_hash: Some(hash_bytes(manifest)),
        sync_seq,
        album_seq: sync_seq,
    }
}

#[tokio::test]
async fn each_lifecycle_op_is_paired_with_the_entry_that_recorded_its_position() {
    let key = signer(1);
    let scan = ledger_of(
        vec![
            op("asset-a", b"m1", None),
            custody_event("x"),
            op("asset-a", b"m1", Some(4)),
            op("asset-b", b"m2", None),
        ],
        &key,
    )
    .await;
    let found = lifecycle(&scan.entries);
    assert_eq!(found.len(), 2);
    assert_eq!(
        (found[0].ledger_seq, found[0].sync_seq),
        (1, Some(4)),
        "the op committed at 4"
    );
    assert_eq!(found[1].asset_id, "asset-b");
    assert_eq!(
        found[1].sync_seq, None,
        "nothing recorded the second op's position"
    );
}

fn purge(asset: &str) -> LedgerEvent {
    LedgerEvent::Lifecycle {
        terms: None,
        asset_id: asset.to_owned(),
        action: crate::ledger::rebuild::PURGE.to_owned(),
        manifest_hash: None,
        sync_seq: None,
        album_seq: None,
    }
}

fn purged(asset: &str, purge_seq: Option<u64>) -> LedgerEvent {
    LedgerEvent::Lifecycle {
        terms: None,
        asset_id: asset.to_owned(),
        action: crate::ledger::rebuild::PURGED.to_owned(),
        manifest_hash: None,
        sync_seq: purge_seq,
        album_seq: None,
    }
}

#[tokio::test]
async fn a_purged_entry_confirms_exactly_the_purge_it_names() {
    let key = signer(1);
    let scan = ledger_of(
        vec![
            // 1: confirmed by 4, although 3 is the latest unconfirmed purge of the asset by then.
            purge("asset-a"),
            // 2
            purge("asset-b"),
            // 3: refused by the index; nothing names it.
            purge("asset-a"),
            purged("asset-a", Some(1)),
            // A confirmation naming another asset's purge, one naming no entry, and one naming
            // nothing confirm nothing.
            purged("asset-c", Some(2)),
            purged("asset-b", Some(99)),
            purged("asset-b", None),
        ],
        &key,
    )
    .await;
    let found = lifecycle(&scan.entries);
    assert_eq!(
        found
            .iter()
            .map(|op| (op.ledger_seq, op.asset_id.as_str(), op.confirmed))
            .collect::<Vec<_>>(),
        vec![
            (1, "asset-a", true),
            (2, "asset-b", false),
            (3, "asset-a", false)
        ],
        "a confirmation is never an op of its own"
    );
}

#[tokio::test]
async fn keys_check_signatures_and_no_keys_check_links_only() {
    let key = signer(1);
    let owner = OwnerId::new("owner-1");
    let events = vec![
        custody_event("a"),
        indexed("a", Some(1)),
        LedgerEvent::Checkpoint,
    ];
    let scan = ledger_of(events, &key).await;

    let with = LedgerKeys::new(vec![published(&key)]);
    assert!(with.checks_signatures());
    let report = with.verify(&owner, &scan, None);
    assert_eq!((report.verified, report.fault), (3, None));

    // A key this server never published: the signatures cannot be trusted.
    let wrong = LedgerKeys::new(vec![published(&signer(2))]);
    let report = wrong.verify(&owner, &scan, None);
    assert_eq!((report.signed, report.verified), (0, 2));
    assert!(matches!(
        report.fault,
        Some(ChainFault::UnknownKey { seq: 3 })
    ));

    // No key at all: the links hold, so the chain verifies as far as links can say.
    let none = LedgerKeys::default();
    assert!(!none.checks_signatures());
    let report = none.verify(&owner, &scan, None);
    assert_eq!((report.verified, report.fault), (3, None));
}

#[tokio::test]
async fn links_alone_still_catch_a_removed_entry() {
    let key = signer(1);
    let owner = OwnerId::new("owner-1");
    let mut scan = ledger_of(
        vec![
            custody_event("a"),
            indexed("a", Some(1)),
            custody_event("b"),
        ],
        &key,
    )
    .await;
    scan.entries.remove(1);
    let report = LedgerKeys::default().verify(&owner, &scan, None);
    assert_eq!(report.verified, 1);
    assert_eq!(
        report.fault,
        Some(ChainFault::SequenceGap {
            expected: 2,
            found: 3
        })
    );
}

/// A tail cut at an entry boundary leaves a valid shorter chain; the anchor exposes it, with
/// the published keys and without them alike.
#[tokio::test]
async fn an_anchor_exposes_a_boundary_cut_with_or_without_keys() {
    let key = signer(1);
    let owner = OwnerId::new("owner-1");
    let mut scan = ledger_of(
        vec![
            custody_event("a"),
            indexed("a", Some(1)),
            custody_event("b"),
        ],
        &key,
    )
    .await;
    let anchor = LedgerHead {
        seq: 3,
        hash: scan.entries[2].chain_hash(),
    };
    scan.entries.truncate(2);
    let cut = Some(ChainFault::BehindAnchor {
        found: 2,
        anchored: 3,
    });

    for keys in [
        LedgerKeys::new(vec![published(&key)]),
        LedgerKeys::default(),
    ] {
        let blind = keys.verify(&owner, &scan, None);
        assert_eq!(
            (blind.verified, blind.fault),
            (2, None),
            "without an anchor a boundary cut reads as a shorter ledger"
        );
        let anchored = keys.verify(&owner, &scan, Some(anchor));
        assert_eq!(anchored.verified, 2);
        assert_eq!(
            anchored.fault,
            cut,
            "signatures checked: {}",
            keys.checks_signatures()
        );
    }
}

/// An entry at the anchored position that is not the anchored one is a rewrite, and the walk
/// stops before it, with the published keys and without them alike.
#[tokio::test]
async fn an_anchor_exposes_a_rewritten_position_with_or_without_keys() {
    let key = signer(1);
    let owner = OwnerId::new("owner-1");
    let scan = ledger_of(
        vec![
            custody_event("a"),
            indexed("a", Some(1)),
            custody_event("b"),
        ],
        &key,
    )
    .await;
    let anchor = LedgerHead {
        seq: 2,
        hash: hash_bytes(b"some other entry"),
    };
    for keys in [
        LedgerKeys::new(vec![published(&key)]),
        LedgerKeys::default(),
    ] {
        let report = keys.verify(&owner, &scan, Some(anchor));
        assert_eq!(report.verified, 1);
        assert_eq!(report.fault, Some(ChainFault::AnchorMismatch { seq: 2 }));
    }
}

/// #1695: after the last signature an entry may restore and never remove, and a purge counts only
/// with its own proof, wherever it stands.
#[tokio::test]
async fn an_unvouched_entry_restores_and_never_removes() {
    let key = signer(1);
    let lifecycle = |asset: &str, action: &str| LedgerEvent::Lifecycle {
        terms: None,
        asset_id: asset.to_owned(),
        action: action.to_owned(),
        manifest_hash: Some(hash_bytes(action.as_bytes())),
        sync_seq: None,
        album_seq: None,
    };
    let refused = LedgerEvent::Refused {
        upload_id: "a".to_owned(),
        asset_id: "asset-a".to_owned(),
        reason: "conflict".to_owned(),
    };
    let mut entries = ledger_of(
        vec![
            lifecycle("asset-z", "delete"),
            lifecycle("asset-z", "purge"),
            custody_event("a"),
            indexed("a", Some(1)),
            refused,
            lifecycle("asset-a", "metadata-update"),
            lifecycle("asset-a", "delete"),
            lifecycle("asset-a", "trash-restore"),
            lifecycle("asset-b", "trash-restore"),
        ],
        &key,
    )
    .await
    .entries;
    let ignored = |entries: &[LedgerEntry], purges| -> Vec<u64> {
        let (admitted, unvouched) = admit(entries, 2, purges);
        let ignored = unvouched.iter().filter(|entry| !entry.applied).count();
        assert_eq!(
            admitted.len() + ignored,
            entries.len(),
            "each entry has one fate"
        );
        unvouched
            .iter()
            .filter(|entry| !entry.applied)
            .map(|entry| entry.ledger_seq)
            .collect()
    };

    assert_eq!(ignored(&entries, PurgeProof::Signature), [5, 7, 8]);
    assert_eq!(
        ignored(&entries, PurgeProof::AnchoredThrough(1)),
        [2, 5, 7, 8],
        "past the anchor, and no key to check the signature with"
    );
    assert_eq!(ignored(&entries, PurgeProof::AnchoredThrough(2)), [5, 7, 8]);
    entries[1].server_sig = None;
    assert_eq!(
        ignored(&entries, PurgeProof::Signature),
        [2, 5, 7, 8],
        "a later signature does not vouch for a purge"
    );
}
