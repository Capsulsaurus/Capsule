//! Covering unsigned entries by time (#1695).
//!
//! A signature covers every entry before it, so an adapter signs one entry in
//! [`CHECKPOINT_ENTRIES`](super::CHECKPOINT_ENTRIES) and leaves the rest to it. A ledger that then
//! goes quiet would keep its last entries unsigned, so [`spawn`] writes each such ledger a
//! [`LedgerEvent::Checkpoint`](super::LedgerEvent::Checkpoint) before they are
//! [`CHECKPOINT_AGE`] old, and a stopping server writes them all ([`cover`]).

use std::sync::Arc;
use std::time::Duration;

use crate::attestation::AttestationContext;
use crate::store::Clock;

/// The longest an entry stays covered by no signature while the server runs.
pub const CHECKPOINT_AGE: Duration = Duration::from_secs(5);

/// How often the unsigned ledgers are looked at.
const TICK: Duration = Duration::from_secs(1);

/// How old an unsigned entry is when it is covered: early enough that a tick later is still
/// inside [`CHECKPOINT_AGE`].
const COVER_AFTER: Duration = Duration::from_secs(3);

/// Write a checkpoint to every ledger whose oldest unsigned entry is at least `age` old, and
/// answer how many were written.
///
/// A checkpoint that fails is logged at `ERROR` once the bound has passed, and tried again on the
/// next call. The entries stand; only their signature is late.
pub async fn cover(attestation: &AttestationContext, clock: &dyn Clock, age: Duration) -> usize {
    let mut written = 0;
    for unsigned in attestation.ledger().unsigned() {
        let waited = unsigned.since.elapsed();
        if waited < age {
            continue;
        }
        let owner = &unsigned.owner;
        match attestation
            .ledger()
            .checkpoint(owner, clock.now(), attestation.signer())
            .await
        {
            Ok(Some(entry)) => {
                tracing::debug!(%owner, covered = unsigned.entries, ledger_seq = entry.core.seq, "checkpointed an owner ledger");
                written += 1;
            }
            Ok(None) => {}
            Err(error) if waited > CHECKPOINT_AGE => tracing::error!(
                %owner,
                ledger_unsigned_entries = unsigned.entries,
                age_ms = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
                %error,
                "an owner ledger's last entries are past the time a signature must cover them"
            ),
            Err(error) => {
                tracing::warn!(%owner, %error, "a checkpoint failed; the next tick tries again");
            }
        }
    }
    written
}

/// Cover the ledgers for the life of the process.
pub fn spawn(
    attestation: AttestationContext,
    clock: Arc<dyn Clock>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            cover(&attestation, clock.as_ref(), COVER_AFTER).await;
        }
    })
}

#[cfg(test)]
mod tests;
