//! The deterministic in-memory owner ledger.
//!
//! It keeps each owner's ledger as the same byte stream the filesystem adapter writes — frames
//! of canonical CBOR — rather than as a list of entries, so the conformance suite's tampering
//! cases (a flipped byte, a cut tail) mean exactly what they mean on disk, and the decoder the
//! two adapters share is exercised by both.

use std::collections::BTreeMap;
use std::sync::Mutex;

use capsule_core::crypto::hash::Hash32;
use jiff::Timestamp;

use super::{
    ChainFault, LedgerEntry, LedgerError, LedgerEvent, LedgerFuture, LedgerHead, LedgerScan,
    OwnerLedger, Unsigned, UnsignedLedgers, check_attachment_size, check_owner_id, decode_frames,
    encode_frame, link_check, next_entry, trailing_unsigned,
};
use crate::attestation::ReceiptSigner;
use crate::store::OwnerId;

/// A deterministic in-memory ledger.
#[derive(Debug, Default)]
pub struct InMemoryLedger {
    owners: Mutex<BTreeMap<OwnerId, Log>>,
    attachments: Mutex<BTreeMap<(OwnerId, Hash32), Vec<u8>>>,
    unsigned: UnsignedLedgers,
}

/// One owner's bytes, and the head an append extends.
#[derive(Debug, Default)]
struct Log {
    bytes: Vec<u8>,
    /// `None` until an append has checked the bytes; reset whenever a test rewrites them.
    head: Option<Option<LedgerHead>>,
    /// How many of the last entries no signature covers. Read with `head`.
    unsigned: u64,
}

impl InMemoryLedger {
    /// An empty ledger.
    pub fn new() -> Self {
        Self::default()
    }

    /// `owner`'s raw bytes, for a test that tampers with them.
    pub fn raw(&self, owner: &OwnerId) -> Vec<u8> {
        lock(&self.owners)
            .get(owner)
            .map_or_default(|log| log.bytes.clone())
    }

    /// Replace `owner`'s raw bytes, as tampering or a crash would.
    ///
    /// The cached head is dropped, so the next append re-reads what is there, exactly as a
    /// restarted filesystem adapter would.
    pub fn replace_raw(&self, owner: &OwnerId, bytes: Vec<u8>) {
        lock(&self.owners).insert(
            owner.clone(),
            Log {
                bytes,
                ..Log::default()
            },
        );
    }
}

/// Take the lock, recovering from a poisoned mutex.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Read `log`'s head, cutting a torn tail off it first, as a restarted adapter would.
fn load_head(owner: &OwnerId, log: &mut Log) -> Result<Option<LedgerHead>, LedgerError> {
    let decoded = decode_frames(&log.bytes);
    match decoded.damage {
        None => {}
        Some(ChainFault::TornTail { .. }) => {
            tracing::warn!(
                %owner,
                cut = log.bytes.len() - decoded.whole_len,
                "cut a torn tail off an owner ledger before appending"
            );
            log.bytes.truncate(decoded.whole_len);
        }
        Some(fault) => {
            return Err(LedgerError::Damaged {
                owner: owner.clone(),
                fault,
            });
        }
    }
    log.unsigned = trailing_unsigned(&decoded.entries);
    link_check(owner, &decoded.entries).map_err(|fault| LedgerError::Damaged {
        owner: owner.clone(),
        fault,
    })
}

impl InMemoryLedger {
    /// Write one entry at the end of `owner`'s ledger. `None` only for a checkpoint with nothing to
    /// cover.
    fn write(
        &self,
        owner: &OwnerId,
        event: LedgerEvent,
        recorded_at: Timestamp,
        signer: &dyn ReceiptSigner,
    ) -> Result<Option<LedgerEntry>, LedgerError> {
        check_owner_id(owner)?;
        let mut owners = lock(&self.owners);
        let log = owners.entry(owner.clone()).or_default();
        let head = if let Some(head) = log.head {
            head
        } else {
            load_head(owner, log)?
        };
        if event == LedgerEvent::Checkpoint && log.unsigned == 0 {
            return Ok(None);
        }

        let entry = next_entry(owner, head, log.unsigned, event, recorded_at, signer);
        log.bytes.extend_from_slice(&encode_frame(&entry));
        log.head = Some(Some(LedgerHead {
            seq: entry.core.seq,
            hash: entry.chain_hash(),
        }));
        log.unsigned = if entry.server_sig.is_some() {
            0
        } else {
            log.unsigned + 1
        };
        self.unsigned.set(owner, log.unsigned);
        tracing::debug!(
            %owner,
            seq = entry.core.seq,
            kind = entry.core.event.kind(),
            "appended to an in-memory owner ledger"
        );
        Ok(Some(entry))
    }
}

impl OwnerLedger for InMemoryLedger {
    fn append<'a>(
        &'a self,
        owner: &'a OwnerId,
        event: LedgerEvent,
        recorded_at: Timestamp,
        signer: &'a dyn ReceiptSigner,
    ) -> LedgerFuture<'a, LedgerEntry> {
        Box::pin(async move {
            self.write(owner, event, recorded_at, signer)?
                .ok_or_else(|| LedgerError::Backend {
                    operation: "append",
                    detail: "the entry was not written".to_owned(),
                })
        })
    }

    fn checkpoint<'a>(
        &'a self,
        owner: &'a OwnerId,
        recorded_at: Timestamp,
        signer: &'a dyn ReceiptSigner,
    ) -> LedgerFuture<'a, Option<LedgerEntry>> {
        Box::pin(async move { self.write(owner, LedgerEvent::Checkpoint, recorded_at, signer) })
    }

    fn entry<'a>(&'a self, owner: &'a OwnerId, seq: u64) -> LedgerFuture<'a, Option<LedgerEntry>> {
        Box::pin(async move {
            check_owner_id(owner)?;
            Ok(decode_frames(&self.raw(owner))
                .entries
                .into_iter()
                .find(|entry| entry.core.seq == seq))
        })
    }

    fn unsigned(&self) -> Vec<Unsigned> {
        self.unsigned.list()
    }

    fn scan<'a>(&'a self, owner: &'a OwnerId) -> LedgerFuture<'a, LedgerScan> {
        Box::pin(async move {
            check_owner_id(owner)?;
            let decoded = decode_frames(&self.raw(owner));
            Ok(LedgerScan {
                entries: decoded.entries,
                damage: decoded.damage,
            })
        })
    }

    fn owners(&self) -> LedgerFuture<'_, Vec<OwnerId>> {
        Box::pin(async move {
            Ok(lock(&self.owners)
                .iter()
                .filter(|(_, log)| !log.bytes.is_empty())
                .map(|(owner, _)| owner.clone())
                .collect())
        })
    }

    fn attach<'a>(
        &'a self,
        owner: &'a OwnerId,
        key: Hash32,
        bytes: Vec<u8>,
    ) -> LedgerFuture<'a, ()> {
        Box::pin(async move {
            check_owner_id(owner)?;
            check_attachment_size(bytes.len() as u64)?;
            tracing::debug!(%owner, %key, bytes = bytes.len(), "attached a document to an in-memory owner ledger");
            lock(&self.attachments).insert((owner.clone(), key), bytes);
            Ok(())
        })
    }

    fn attachment<'a>(
        &'a self,
        owner: &'a OwnerId,
        key: &'a Hash32,
    ) -> LedgerFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            check_owner_id(owner)?;
            Ok(lock(&self.attachments).get(&(owner.clone(), *key)).cloned())
        })
    }
}
