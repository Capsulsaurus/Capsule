use std::sync::Arc;

use capsule_core::crypto::keys::HybridSigningKey;
use jiff::Timestamp;

use super::*;
use crate::attestation::{InMemoryReceipts, LocalAttestationKey};
use crate::ledger::{InMemoryLedger, LedgerEvent, OwnerLedger};
use crate::store::OwnerId;
use crate::store::memory::ManualClock;

/// #1695: a ledger that goes quiet is covered by its own checkpoint, once, whatever it holds.
#[tokio::test]
async fn a_quiet_ledger_is_checkpointed_once_its_entries_are_old_enough() {
    let ledger = Arc::new(InMemoryLedger::new());
    let key = Arc::new(LocalAttestationKey::new(
        "capsule.test",
        HybridSigningKey::generate(),
    ));
    let clock = ManualClock::new(Timestamp::UNIX_EPOCH);
    let attestation = AttestationContext::new(
        Arc::new(InMemoryReceipts::new()),
        key,
        Timestamp::UNIX_EPOCH,
    )
    .with_ledger(ledger.clone());
    let owner = OwnerId::new("quiet");
    for version in 1..=2 {
        let event = LedgerEvent::Directory {
            user_id: "quiet".to_owned(),
            directory_version: version,
            document_hash: capsule_core::crypto::hash::hash_bytes(b"document"),
        };
        attestation
            .append_to_ledger(&owner, event, clock.now())
            .await
            .expect("an append lands");
    }

    assert_eq!(cover(&attestation, &clock, CHECKPOINT_AGE).await, 0);
    assert_eq!(cover(&attestation, &clock, Duration::ZERO).await, 1);
    assert_eq!(cover(&attestation, &clock, Duration::ZERO).await, 0);

    let entries = ledger.scan(&owner).await.expect("a scan").entries;
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[2].core.event, LedgerEvent::Checkpoint);
    assert!(entries[2].server_sig.is_some());
    assert!(entries[..2].iter().all(|entry| entry.server_sig.is_none()));
}
