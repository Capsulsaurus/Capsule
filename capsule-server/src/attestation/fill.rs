//! Keeping the owner ledger the one durable copy of every receipt (#1602).
//!
//! The database files a receipt in the transaction that indexes its blob, and the ledger gets it a
//! moment later in the `indexed` entry, after which the database drops its own bytes. A crash or a
//! failed append between the two leaves the receipt in the database alone, and receipts from
//! before this rule are all in both. [`reconcile`] finds each and finishes the move: at boot for
//! the owners the database still holds bytes for ([`at_boot`]), and in every scrub.
//!
//! The ledger is filled before the bytes are dropped, never the other way round.

use std::collections::BTreeMap;
use std::sync::Arc;

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::receipts::CustodyReceipt;
use jiff::Timestamp;

use super::{AttestationContext, FiledReceipt, ReceiptLog, ReceiptPlace, chain_hash};
use crate::ledger::{LedgerEntry, LedgerError, LedgerEvent, OwnerLedger};
use crate::store::{Clock, OwnerId, StoreError};

/// How many filed receipts are read at a time.
const PAGE: usize = 256;

/// What [`reconcile`] found and did for one owner.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// Receipts the ledger already held, whose bytes the database now dropped.
    pub dropped: usize,
    /// Receipts appended to the ledger, whose bytes the database then dropped.
    pub appended: usize,
    /// Receipts the ledger lacks and nobody appended.
    pub unledgered: Vec<FiledReceipt>,
    /// Receipts whose bytes the database dropped and the ledger does not hold: evidence that is gone.
    pub lost: Vec<FiledReceipt>,
    /// Positions of the owner's own chain that are missing or do not name their predecessor.
    pub broken: Vec<u64>,
}

/// The receipts `entries` hold, by hash, with the position of the first entry that holds each.
pub fn ledgered_in(entries: &[LedgerEntry]) -> BTreeMap<Hash32, (u64, &CustodyReceipt)> {
    let mut held = BTreeMap::new();
    for entry in entries {
        if let Some(receipt) = entry.core.event.receipt() {
            held.entry(chain_hash(receipt))
                .or_insert((entry.core.seq, receipt));
        }
    }
    held
}

/// What [`reconcile`] works with.
#[derive(Debug)]
pub struct Reconciliation<'a> {
    /// The receipt log.
    pub receipts: &'a dyn ReceiptLog,
    /// The ledger the entries were read from.
    pub ledger: &'a dyn OwnerLedger,
    /// What appends a receipt the ledger lacks. Without it nothing is written, and it is reported.
    pub attestation: Option<&'a AttestationContext>,
    /// The time an entry is stamped with.
    pub clock: &'a dyn Clock,
    /// A receipt from this instant on is left alone: the finalization that issued it is still on
    /// its way to the ledger.
    pub settled: Timestamp,
}

/// Compare every receipt filed for `owner` with `entries`, its verified ledger.
///
/// # Errors
///
/// Propagates the first failure of the receipt log or the ledger.
pub async fn reconcile(
    context: &Reconciliation<'_>,
    owner: &OwnerId,
    entries: &[LedgerEntry],
) -> Result<Reconciled, StoreError> {
    let Reconciliation {
        receipts,
        ledger,
        attestation,
        clock,
        settled,
    } = *context;
    let held = ledgered_in(entries);
    let mut found = Reconciled::default();
    let mut after = None;
    let mut prior: Option<(u64, Hash32)> = None;
    loop {
        let page = receipts.page(owner, after, PAGE).await?;
        let Some(last) = page.last() else {
            break;
        };
        after = Some((last.version, last.seq));
        for filed in page {
            if filed.version > 1 {
                let link = match (&filed.place, held.get(&filed.hash)) {
                    (ReceiptPlace::Held(receipt), _) => Some(receipt.core.prior_receipt_hash),
                    (ReceiptPlace::Ledger(_), Some((_, receipt))) => {
                        Some(receipt.core.prior_receipt_hash)
                    }
                    (ReceiptPlace::Ledger(_), None) => None,
                };
                let expected = prior.map_or(1, |(seq, _)| seq + 1);
                if filed.seq != expected
                    || link.is_some_and(|link| link != prior.map(|(_, hash)| hash))
                {
                    tracing::error!(%owner, receipt_seq = filed.seq, "an owner's receipt chain is broken");
                    found.broken.push(filed.seq);
                }
                prior = Some((filed.seq, filed.hash));
            }
            match (&filed.place, held.get(&filed.hash)) {
                (ReceiptPlace::Ledger(_), Some(_)) => {}
                (ReceiptPlace::Ledger(ledger_seq), None) => {
                    // An entry appended since `entries` were read is not in them.
                    let appended = ledger
                        .entry(owner, *ledger_seq)
                        .await
                        .map_err(unavailable)?;
                    if appended
                        .as_ref()
                        .and_then(|entry| entry.core.event.receipt())
                        .is_some_and(|receipt| chain_hash(receipt) == filed.hash)
                    {
                        continue;
                    }
                    tracing::error!(
                        %owner,
                        receipt_seq = filed.seq,
                        asset = %filed.asset_id,
                        ledger_seq,
                        "a custody receipt is in neither the database nor the owner ledger"
                    );
                    found.lost.push(filed);
                }
                (ReceiptPlace::Held(_), Some((ledger_seq, _))) => {
                    if attestation.is_some() {
                        receipts.ledgered(&filed.hash, *ledger_seq).await?;
                        found.dropped += 1;
                    }
                }
                (ReceiptPlace::Held(receipt), None) => {
                    if receipt
                        .core
                        .received_at
                        .parse::<Timestamp>()
                        .is_ok_and(|received| received >= settled)
                    {
                        continue;
                    }
                    let Some(attestation) = attestation else {
                        found.unledgered.push(filed);
                        continue;
                    };
                    let event = LedgerEvent::Receipt {
                        receipt: receipt.clone(),
                    };
                    // Appending drops the database's bytes once the entry is durable.
                    attestation
                        .append_to_ledger(owner, event, clock.now())
                        .await
                        .map_err(unavailable)?;
                    found.appended += 1;
                }
            }
        }
    }
    if found != Reconciled::default() {
        tracing::info!(
            %owner,
            dropped = found.dropped,
            appended = found.appended,
            unledgered = found.unledgered.len(),
            lost = found.lost.len(),
            broken = found.broken.len(),
            "compared an owner's receipts with its ledger"
        );
    }
    Ok(found)
}

/// A ledger failure, as the store error this module answers with.
fn unavailable(error: LedgerError) -> StoreError {
    StoreError::Unavailable {
        store: "ledger",
        detail: error.to_string(),
    }
}

/// Finish every move a stopped server left, and cover each ledger it left unsigned.
///
/// A failure is one owner's: it is logged and the rest go on.
pub async fn at_boot(attestation: AttestationContext, clock: Arc<dyn Clock>) {
    let settled = clock.now();
    match attestation.ledger().owners().await {
        Ok(owners) => {
            for owner in owners {
                if let Err(error) = attestation
                    .ledger()
                    .checkpoint(&owner, clock.now(), attestation.signer())
                    .await
                {
                    tracing::warn!(%owner, %error, "an owner ledger was not checkpointed at boot");
                }
            }
        }
        Err(error) => tracing::error!(%error, "the owner ledgers could not be listed"),
    }
    let owners = match attestation.receipts().owners(true).await {
        Ok(owners) => owners,
        Err(error) => {
            tracing::error!(%error, "the receipts the ledger lacks could not be listed");
            return;
        }
    };
    tracing::info!(
        owners = owners.len(),
        "moving receipts into the owner ledgers"
    );
    for owner in owners {
        let scan = match attestation.ledger().scan(&owner).await {
            Ok(scan) if scan.damage.is_none() => scan,
            Ok(scan) => {
                tracing::error!(%owner, damage = ?scan.damage, "a damaged owner ledger takes no receipts");
                continue;
            }
            Err(error) => {
                tracing::error!(%owner, %error, "an owner ledger could not be read");
                continue;
            }
        };
        if let Err(error) = reconcile(
            &Reconciliation {
                receipts: attestation.receipts(),
                ledger: attestation.ledger(),
                attestation: Some(&attestation),
                clock: clock.as_ref(),
                settled,
            },
            &owner,
            &scan.entries,
        )
        .await
        {
            tracing::error!(%owner, %error, "an owner's receipts could not all be moved; the next start tries again");
        }
    }
}

#[cfg(test)]
mod tests;
