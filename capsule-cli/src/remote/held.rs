//! Held lifecycle records: what of an asset's signed chain goes to the server, and when
//! (Organization — Deletion State Machine, "An upload in flight is redacted").
//!
//! The server never sees a `delete` for an asset it has not indexed. So a lifecycle record is
//! sent only once the server's feed lists the asset, whichever device uploaded its create, and
//! then as the stretch of the chain after the head the server holds, in chain order, so each op
//! chains onto the one before (invariant 17). Until then the record is **held**.
//!
//! What is sent is never read from anywhere but the asset's own provenance chain in the
//! library ([`local_chain`]): a live or trashed asset's, or the chain a purge keeps as the
//! tombstone, so a held delete and the shorter-retention re-issue an early purge appended
//! outlive the purge and are sent once another device's upload of the create is indexed. The
//! delegation ledger keeps a copy of a delegated asset's stretch only to know which
//! assets wait on a hand-off's custody; its delivery, like `capsule trash` and `capsule push`,
//! re-derives what to send by comparing the chain with the head a fresh feed drain names
//! ([`ServerChains`]), so a lost upload queue or ledger, a reinstall that keeps the library, or a
//! crash between signing and sending loses nothing.
//!
//! A held delete has no window running: the server starts it when the delete arrives, so a restore
//! made after it is in time however long both were held, and goes in the same stretch. Only a
//! restore that undoes a held `delete` which asks for no window is never sent
//! ([`HoldReason::RestoreTooLate`]): the server would apply the delete and refuse the restore. It
//! keeps the asset live at the head it holds, and the library keeps every record.
//!
//! Both rules are the SDK's, defined once for every client that sends a lifecycle record
//! ([`capsule_sdk::albums::plan_delivery`]): the CLI and the FFI lane hold and withhold the
//! same stretches. What this module adds is the CLI's reading of the library and the feed.

use std::collections::{HashMap, HashSet};

use capsule_core::cbor;
use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::provenance::{DerivativeManifest, DerivativeRole, ProvenanceRecord};
use capsule_library::lifecycle::Workspace;
pub use capsule_sdk::albums::HoldReason;
// What a run does with one asset's chain, and the rule that decides it.
pub(crate) use capsule_sdk::albums::{HeldDelivery as Delivery, plan_delivery as plan};
use capsule_sdk::sync::{ChangeKind, FeedEntry};
use uuid::Uuid;

/// An asset's provenance chain as a delivery reads it from the library.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalChain<'a> {
    /// The chain, oldest first.
    pub(crate) records: &'a [ProvenanceRecord],
    /// The sealed metadata blob the library holds for the asset, which a record that binds it
    /// carries; `None` for a purged asset, whose blob the purge removed. A `delete` binds none.
    pub(crate) metadata_blob: Option<&'a [u8]>,
}

/// `asset_id`'s chain in `workspace`: the asset's own while the library holds it (live or in
/// the trash), otherwise the chain its purge kept ([`Workspace::purged_chain`]). `None` for an
/// asset the library never held.
pub(crate) fn local_chain<'a>(workspace: &'a Workspace, asset_id: &Uuid) -> Option<LocalChain<'a>> {
    if let Some(asset) = workspace.asset(asset_id) {
        return Some(LocalChain {
            records: asset.chain.records(),
            metadata_blob: Some(&asset.metadata_blob),
        });
    }
    workspace.purged_chain(asset_id).map(|records| LocalChain {
        records,
        metadata_blob: None,
    })
}

/// The server's chain head for every asset its feed lists, read off one fresh drain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ServerChains {
    /// Every asset the feed lists — the assets the server has indexed — with the hash of the
    /// head record its latest entry carries, or `None` for an entry that carries none (a purged
    /// asset, or a server that could not produce the record).
    heads: HashMap<Uuid, Option<Hash32>>,
    /// When the server purges each asset in its trash, counted from its receipt of the delete.
    deadlines: HashMap<Uuid, jiff::Timestamp>,
    /// The assets it has purged.
    purged: HashSet<Uuid>,
    /// The tiers the feed lists derivative manifests of, for each asset it lists. One that does not
    /// decode may be of any tier. `None` for a deleted asset, of which the feed lists none.
    tiers: HashMap<Uuid, Option<HashSet<DerivativeRole>>>,
}

/// The tier `manifest` is of, or every tier where that does not tell.
fn tiers_of(manifest: &[u8]) -> Vec<DerivativeRole> {
    match cbor::from_slice::<DerivativeManifest>(manifest) {
        Ok(manifest) => vec![manifest.core.role],
        Err(error) => {
            tracing::debug!(%error, "held records: a listed derivative manifest does not decode");
            vec![DerivativeRole::Thumbnail, DerivativeRole::Preview]
        }
    }
}

impl ServerChains {
    /// Fold a drain's entries, in feed order: an asset's latest entry names its head.
    pub(crate) fn from_feed(entries: &[FeedEntry]) -> Self {
        let mut chains = Self::default();
        for entry in entries {
            let Some(asset_id) = std::str::from_utf8(&entry.asset_id)
                .ok()
                .and_then(|id| Uuid::parse_str(id).ok())
            else {
                tracing::debug!("held records: a feed entry names no asset id this library uses");
                continue;
            };
            // The feed serves the head record's canonical CBOR unchanged, and a record's hash
            // is the digest of exactly that encoding.
            let head = (!entry.manifest_cbor.is_empty()).then(|| hash_bytes(&entry.manifest_cbor));
            chains.heads.insert(asset_id, head);
            let tiers = (entry.kind != ChangeKind::Deleted).then(|| {
                let manifests = entry.derivative_manifests.iter();
                manifests.flat_map(|manifest| tiers_of(manifest)).collect()
            });
            chains.tiers.insert(asset_id, tiers);
            chains.deadlines.remove(&asset_id);
            chains.purged.remove(&asset_id);
            if let Some(deadline) = entry.trash_deadline() {
                chains.deadlines.insert(asset_id, deadline);
            }
            if entry.purged {
                chains.purged.insert(asset_id);
            }
        }
        tracing::debug!(
            indexed = chains.heads.len(),
            in_trash = chains.deadlines.len(),
            "held records: the server's chain heads read off the feed"
        );
        chains
    }

    /// Tell `workspace` which of `asset_ids` the feed lists, and with which tiers.
    pub(crate) fn note_in(&self, workspace: &Workspace, asset_ids: &[Uuid]) {
        for asset_id in asset_ids {
            match self.tiers.get(asset_id) {
                None => {}
                Some(None) => workspace.note_sent([*asset_id]),
                Some(Some(tiers)) => workspace.note_listed(*asset_id, tiers.iter().copied()),
            }
        }
    }

    /// Whether the server has indexed `asset_id`, and if so the head it holds.
    pub(crate) fn head(&self, asset_id: &Uuid) -> Option<Option<Hash32>> {
        self.heads.get(asset_id).copied()
    }

    /// Whether the server already holds the head of `records`, `asset_id`'s chain: nothing of it
    /// is left to send.
    pub(crate) fn is_level(&self, asset_id: &Uuid, records: &[ProvenanceRecord]) -> bool {
        records
            .last()
            .is_some_and(|head| self.head(asset_id) == Some(Some(head.record_hash())))
    }

    /// Whether the server takes no restore of `asset_id` any more at `now`: it purged the asset, or
    /// the window it counts has closed. It has no window for a delete it was not sent.
    pub(crate) fn past_restore(&self, asset_id: &Uuid, now: jiff::Timestamp) -> bool {
        let deadline = self.deadlines.get(asset_id);
        self.purged.contains(asset_id) || deadline.is_some_and(|deadline| now >= *deadline)
    }
}

/// The records of `records` (a chain, oldest first) the server lacks when it holds `head`, by
/// the SDK's one rule for every client ([`capsule_sdk::albums::chain_after`]): [`plan`] sends
/// it, and the delegation ledger holds it until a hand-off's custody
/// ([`super::lifecycle_ops_after`]).
pub(crate) use capsule_sdk::albums::chain_after as after_head;

#[cfg(test)]
mod tests;
