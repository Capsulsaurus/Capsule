//! Reading a verified ledger back as the custody facts it records.
//!
//! A finalization writes a [`LedgerEvent::Custody`] entry and then resolves it with an
//! [`LedgerEvent::Indexed`] or a [`LedgerEvent::Refused`] entry for the same upload, or with
//! nothing when the process died between the two ([the module docs](super)). Rebuild and the
//! scrub's ledger check both need the pairing, so it is made here once: two readers pairing
//! entries two ways would disagree about which writes a rebuild replays.

use std::collections::{BTreeMap, BTreeSet};

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::receipts::CustodyReceipt;

use super::rebuild::{PURGE, PURGED};
use super::{
    ChainReport, LedgerEntry, LedgerEvent, LedgerHead, LedgerScan, verify_chain, verify_links,
};
use crate::attestation::PublishedKey;
use crate::index::{DeleteTerms, OpAction};
use crate::store::OwnerId;

/// How a custody entry was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// The index committed the write. `sync_seq` is the asset's position after it, when the
    /// write minted or found one.
    Indexed {
        /// The asset's `sync_seq` after the write.
        sync_seq: Option<u64>,
        /// The asset's `album_seq` after the write.
        album_seq: Option<u64>,
    },
    /// The index refused the write. Never replayed.
    Refused,
    /// Nothing resolved it: the process stopped between the custody entry and the next, or the
    /// append after the index write failed. Whether the row committed is unknown, so a rebuild
    /// replays it and cannot prove its sequence number.
    Unresolved,
}

/// One custody entry, paired with what resolved it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Custody {
    /// The custody entry's own position in the ledger.
    pub ledger_seq: u64,
    /// The session that produced custody.
    pub upload_id: String,
    /// The asset the blob belongs to.
    pub asset_id: String,
    /// The blob's role, as the wire spells it.
    pub blob_role: String,
    /// The content address the server recomputed.
    pub content_hash: Hash32,
    /// The blob's length.
    pub size: u64,
    /// The SHA-256 of the signed manifest, when the blob is one.
    pub manifest_sha256: Option<Hash32>,
    /// The account the storage is attributed to.
    pub upload_user_id: String,
    /// The server's clock at the commit.
    pub received_at: String,
    /// Whether a client re-announced the record rather than uploaded the blob.
    pub reannounced: bool,
    /// What resolved it.
    pub resolution: Resolution,
    /// The position of the entry that resolved it.
    pub resolved_at: Option<u64>,
}

/// What makes a purge entry one a rebuild may act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PurgeProof {
    /// Its own signature, which the walk verified.
    Signature,
    /// Its position, at or before the entry the database's anchor confirmed. All a host that holds
    /// no key can go by.
    AnchoredThrough(u64),
}

/// An entry that a rebuild reports because no signature vouches for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unvouched {
    /// Its position.
    pub ledger_seq: u64,
    /// [`LedgerEvent::kind`], or a lifecycle entry's action.
    pub what: String,
    /// Whether it was replayed all the same.
    pub applied: bool,
}

/// Split the verified `entries` into those to replay and those to report, given that a signature
/// covers the first `signed` of them.
///
/// An unsigned entry can restore and never remove, so what is ignored is closed: a purge without
/// its proof wherever it stands, and after the last signature a `refused`, whose write is then
/// decided again; a `delete`; and a later lifecycle entry of an asset whose `delete` was ignored,
/// because it follows a state that was not replayed.
pub fn admit(
    entries: &[LedgerEntry],
    signed: usize,
    purges: PurgeProof,
) -> (Vec<&LedgerEntry>, Vec<Unvouched>) {
    let mut admitted = Vec::with_capacity(entries.len());
    let mut unvouched = Vec::new();
    let mut undeleted: BTreeSet<&str> = BTreeSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let unsigned = index >= signed;
        let event = &entry.core.event;
        let applied = match event {
            _ if event.is_purge() => match purges {
                PurgeProof::Signature => entry.server_sig.is_some(),
                PurgeProof::AnchoredThrough(seq) => entry.core.seq <= seq,
            },
            LedgerEvent::Refused { .. } => !unsigned,
            LedgerEvent::Lifecycle {
                asset_id, action, ..
            } => {
                if unsigned && action == OpAction::Delete.as_str() {
                    undeleted.insert(asset_id);
                }
                !undeleted.contains(asset_id.as_str())
            }
            LedgerEvent::Custody { .. }
            | LedgerEvent::Indexed { .. }
            | LedgerEvent::Directory { .. }
            | LedgerEvent::Receipt { .. }
            | LedgerEvent::Checkpoint => true,
        };
        if applied {
            admitted.push(entry);
        }
        if unsigned || !applied {
            tracing::warn!(
                ledger_seq = entry.core.seq,
                kind = event.kind(),
                applied,
                "no signature vouches for an owner-ledger entry"
            );
            unvouched.push(Unvouched {
                ledger_seq: entry.core.seq,
                what: match event {
                    LedgerEvent::Lifecycle { action, .. } => action.clone(),
                    _ => event.kind().to_owned(),
                },
                applied,
            });
        }
    }
    (admitted, unvouched)
}

/// Every custody entry in `entries`, in ledger order, paired with its resolution.
///
/// A resolving entry names the upload; the first one after the custody entry for the same
/// upload resolves it. A retried finalization of the same upload writes a second custody entry,
/// and each is resolved by the first resolving entry that follows it.
pub fn custody<'a>(entries: impl IntoIterator<Item = &'a LedgerEntry>) -> Vec<Custody> {
    let mut out: Vec<Custody> = Vec::new();
    // The open custody entries, by upload, as indexes into `out`.
    let mut open: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for entry in entries {
        match &entry.core.event {
            LedgerEvent::Custody {
                upload_id,
                asset_id,
                blob_role,
                content_hash,
                size,
                manifest_sha256,
                upload_user_id,
                received_at,
                reannounced,
                ..
            } => {
                open.entry(upload_id.as_str()).or_default().push(out.len());
                out.push(Custody {
                    ledger_seq: entry.core.seq,
                    upload_id: upload_id.clone(),
                    asset_id: asset_id.clone(),
                    blob_role: blob_role.clone(),
                    content_hash: *content_hash,
                    size: *size,
                    manifest_sha256: *manifest_sha256,
                    upload_user_id: upload_user_id.clone(),
                    received_at: received_at.clone(),
                    reannounced: *reannounced,
                    resolution: Resolution::Unresolved,
                    resolved_at: None,
                });
            }
            LedgerEvent::Indexed {
                upload_id,
                sync_seq,
                album_seq,
                ..
            } => resolve(
                &mut out,
                &mut open,
                upload_id,
                entry.core.seq,
                Resolution::Indexed {
                    sync_seq: *sync_seq,
                    album_seq: *album_seq,
                },
            ),
            LedgerEvent::Refused { upload_id, .. } => {
                let seq = entry.core.seq;
                resolve(&mut out, &mut open, upload_id, seq, Resolution::Refused);
            }
            LedgerEvent::Directory { .. }
            | LedgerEvent::Lifecycle { .. }
            | LedgerEvent::Receipt { .. }
            | LedgerEvent::Checkpoint => {}
        }
    }
    out
}

/// One lifecycle op, paired with the entry that recorded its sequence number.
///
/// A lifecycle op appends a [`LedgerEvent::Lifecycle`] with no `sync_seq` before the index call
/// and a second one carrying the position once the index has applied it (#753). The pair shares
/// the asset and the manifest hash, which is the index's replay key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lifecycle {
    /// The first entry's position in the ledger.
    pub ledger_seq: u64,
    /// The asset the op applies to.
    pub asset_id: String,
    /// The op, as the wire spells it.
    pub action: String,
    /// The SHA-256 of the manifest that authorised it, which is also its blob's address.
    pub manifest_hash: Option<Hash32>,
    /// `Some(position)` once the index applied it; `None` when nothing recorded a position —
    /// the index refused it, or the process stopped, or the second append was lost.
    pub sync_seq: Option<u64>,
    /// The album position recorded with it.
    pub album_seq: Option<u64>,
    /// The ledger position of the entry that recorded them.
    pub answered_at: Option<u64>,
    /// What a `delete`'s retention window was judged with.
    pub terms: Option<DeleteTerms>,
    /// The server's clock when the first entry was written: when the op was accepted.
    pub recorded_at: String,
    /// For a retention purge ([`PURGE`]), whether a [`PURGED`] entry confirmed the index applied
    /// it (#811). Always `false` for every other action.
    pub confirmed: bool,
}

/// Every lifecycle op in `entries`, in ledger order, paired with the entry that recorded its
/// sequence number.
///
/// An entry that already carries a `sync_seq` with no open op before it (a server that wrote
/// one entry per op) stands on its own. A [`PURGED`] entry is never an op of its own: it
/// confirms the [`PURGE`] of the same asset at the ledger position its `sync_seq` names, and
/// one that names no such purge (or names none) confirms nothing.
pub fn lifecycle<'a>(entries: impl IntoIterator<Item = &'a LedgerEntry>) -> Vec<Lifecycle> {
    let mut out: Vec<Lifecycle> = Vec::new();
    for entry in entries {
        let LedgerEvent::Lifecycle {
            asset_id,
            action,
            manifest_hash,
            sync_seq,
            album_seq,
            terms,
        } = &entry.core.event
        else {
            continue;
        };
        if action == PURGED {
            if let Some(purge_seq) = sync_seq
                && let Some(purge) = out.iter_mut().rev().find(|op| {
                    op.ledger_seq == *purge_seq && op.action == PURGE && op.asset_id == *asset_id
                })
            {
                purge.confirmed = true;
            }
            continue;
        }
        if let Some(seq) = sync_seq
            && let Some(open) = out.iter_mut().rev().find(|op| {
                op.sync_seq.is_none()
                    && op.asset_id == *asset_id
                    && op.manifest_hash == *manifest_hash
            })
        {
            open.sync_seq = Some(*seq);
            open.album_seq = *album_seq;
            open.answered_at = Some(entry.core.seq);
            continue;
        }
        out.push(Lifecycle {
            ledger_seq: entry.core.seq,
            asset_id: asset_id.clone(),
            action: action.clone(),
            manifest_hash: *manifest_hash,
            sync_seq: *sync_seq,
            album_seq: *album_seq,
            answered_at: sync_seq.map(|_| entry.core.seq),
            terms: terms.clone(),
            recorded_at: entry.core.recorded_at.clone(),
            confirmed: false,
        });
    }
    out
}

/// One device-directory publish the ledger recorded: an offer, which the store may have
/// refused after the entry was written ([`crate::routes::directory`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryOffer {
    /// The entry's position in the ledger.
    pub ledger_seq: u64,
    /// The account whose directory it is.
    pub user_id: String,
    /// The version it offered.
    pub directory_version: u64,
    /// The hash of the signed document, which is also its attachment's key.
    pub document_hash: Hash32,
    /// The server's clock when the entry was written.
    pub recorded_at: String,
}

/// Every device-directory offer in `entries`, in ledger order.
pub fn directory(entries: &[LedgerEntry]) -> Vec<DirectoryOffer> {
    entries
        .iter()
        .filter_map(|entry| match &entry.core.event {
            LedgerEvent::Directory {
                user_id,
                directory_version,
                document_hash,
            } => Some(DirectoryOffer {
                ledger_seq: entry.core.seq,
                user_id: user_id.clone(),
                directory_version: *directory_version,
                document_hash: *document_hash,
                recorded_at: entry.core.recorded_at.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// Resolve every open custody entry for `upload` with `resolution`, which the entry at `seq` holds.
fn resolve(
    out: &mut [Custody],
    open: &mut BTreeMap<&str, Vec<usize>>,
    upload: &str,
    seq: u64,
    resolution: Resolution,
) {
    if let Some(pending) = open.remove(upload) {
        for at in pending {
            out[at].resolution = resolution;
            out[at].resolved_at = Some(seq);
        }
    }
}

/// The published attestation keys a ledger is verified under, when the caller holds them.
///
/// Empty on a host given no key: verification then checks links and positions only
/// ([`verify_links`]), and the report a caller prints says so.
#[derive(Debug, Clone, Default)]
pub struct LedgerKeys(Vec<PublishedKey>);

impl LedgerKeys {
    /// Verify under `keys`.
    pub fn new(keys: Vec<PublishedKey>) -> Self {
        Self(keys)
    }

    /// Whether signatures are checked.
    pub fn checks_signatures(&self) -> bool {
        !self.0.is_empty()
    }

    /// Whether one of these keys signed `receipt`.
    pub fn signed(&self, receipt: &CustodyReceipt) -> bool {
        self.0.iter().any(|key| {
            key.key_id == receipt.core.server_key_id && receipt.verify_under(&key.public)
        })
    }

    /// Verify `owner`'s scanned ledger as far as these keys allow, against `anchor`.
    ///
    /// `anchor` is the head the index recorded ([`crate::index::AssetIndex::ledger_head`]); with
    /// it, a tail cut exactly at an entry boundary is [`super::ChainFault::BehindAnchor`] on a
    /// key-less host as on a keyed one. `None` checks the chain alone.
    pub fn verify(
        &self,
        owner: &OwnerId,
        scan: &LedgerScan,
        anchor: Option<LedgerHead>,
    ) -> ChainReport {
        if self.0.is_empty() {
            return verify_links(owner, scan, anchor);
        }
        verify_chain(
            owner,
            scan,
            &|key_id| {
                self.0
                    .iter()
                    .find(|key| &key.key_id == key_id)
                    .map(|key| key.public.clone())
            },
            anchor,
        )
    }
}

#[cfg(test)]
mod tests;
