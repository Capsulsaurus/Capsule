//! The lifecycle op's client-side shape, shared by every client that sends one: the
//! server-visible projection of a signed lifecycle manifest ([`op_envelope`]), which records
//! of an asset's chain go to the server when it holds a given head ([`chain_after`],
//! [`stretch_after`]), and whether they may go now ([`plan_delivery`]).
//!
//! # Held records
//!
//! The server never sees a lifecycle record of an asset it has not indexed (Organization —
//! Deletion State Machine), so a stretch is sent only once the server's feed lists the asset,
//! and until then it is **held** ([`HoldReason::NotIndexed`]).
//!
//! A held `delete` has no window running: the server starts it when the delete arrives. So a restore
//! made after it goes in the same stretch, and is in time however long both were held. One stretch
//! is never sent: a `trash-restore` that undoes a held `delete` which asks for no time at all. The
//! server would apply the delete, refuse the restore and purge the asset. The pair is withheld
//! instead ([`HoldReason::RestoreTooLate`]): the server keeps the asset live at the head it holds,
//! and the library keeps every record. The chain is hash-linked, so nothing after the pair can be
//! sent either.
//!
//! One copy, so the CLI and the FFI lane send the same envelope and the same stretch for the
//! same chain; a second copy could drift and send a purge from one client that the other would
//! have held or ordered differently.

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::provenance::{Action, ManifestCore, ProvenanceRecord};
use serde::Serialize;

use crate::client::absent_unless;
use crate::rest::Nullable;
use crate::rest::types::ManifestEnvelope;

/// The server-visible projection of a lifecycle manifest: every field verbatim, naming the
/// original's ciphertext, and no derivative (the server refuses the pair on a lifecycle write).
#[must_use]
pub fn op_envelope(core: &ManifestCore) -> ManifestEnvelope {
    let wire = |value: serde_json::Result<serde_json::Value>| {
        value
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default()
    };
    ManifestEnvelope {
        crypto_suite_id: core.crypto_suite_id,
        protocol_version: core.protocol_version.clone(),
        album_id: Nullable::Value(core.album_id.to_string()),
        file_id: core.file_id.to_string(),
        amk_version: core.amk_version.0,
        ciphertext_hash: core.ciphertext_hash.to_hex(),
        plaintext_size: core.plaintext_size,
        chunk_size: core.chunk_size,
        key_mode: wire(serde_json::to_value(core.key_mode)),
        metadata_blob_hash: absent_unless(core.metadata_blob_hash.map(|h| h.to_hex())),
        original_blob_hash: Nullable::Absent,
        derivative_role: Nullable::Absent,
        derivative_format: Nullable::Absent,
        created_by_user: core.created_by_user.to_string(),
        created_by_device: core.created_by_device.to_string(),
        client_version: core.client_version.clone(),
        timestamp: core.timestamp.clone(),
        action: wire(serde_json::to_value(core.action)),
        prior_provenance_hash: absent_unless(core.prior_provenance_hash.map(|h| h.to_hex())),
        retention_until: absent_unless(core.retention_until.clone()),
    }
}

/// The records of `records` (a chain, oldest first) the server lacks when it holds `head`: those
/// after it, which is none when `head` already is the last; or the last record alone when
/// `head` is unknown or not in the chain, which the server judges (a stale chain is refused,
/// never applied).
#[must_use]
pub fn chain_after(records: &[ProvenanceRecord], head: Option<Hash32>) -> &[ProvenanceRecord] {
    let start = head
        .and_then(|head| {
            records
                .iter()
                .position(|r| r.record_hash() == head)
                .map(|at| at + 1)
                // A head this device never held is behind the checkpoint that stands for it.
                .or_else(|| records.iter().position(|r| r.manifest.core.follows(&head)))
        })
        .unwrap_or_else(|| records.len().saturating_sub(1));
    records.get(start..).unwrap_or_default()
}

/// The stretch a delivery sends when the server holds `head`: [`chain_after`], except that a
/// server level with the chain is sent the last record alone, which it answers as a replay (a
/// send whose answer was lost). Empty only for an empty chain.
#[must_use]
pub fn stretch_after(records: &[ProvenanceRecord], head: Option<Hash32>) -> &[ProvenanceRecord] {
    let after = chain_after(records, head);
    if after.is_empty() {
        records
            .get(records.len().saturating_sub(1)..)
            .unwrap_or_default()
    } else {
        after
    }
}

/// Why an asset's records were not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldReason {
    /// The server's feed does not list the asset: its create is not indexed there, so no
    /// lifecycle record of it may be sent yet. Sent by the first delivery that finds it indexed.
    NotIndexed,
    /// A restore undoes a delete the server has not seen, and that delete asks for no window:
    /// sent, the server would apply the delete and refuse the restore. Withheld for good; the
    /// server keeps the asset live at the head it holds.
    RestoreTooLate,
}

/// What a delivery does with one asset's chain ([`plan_delivery`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldDelivery<'a> {
    /// Nothing is sent, for this reason; `retention_until` is the signed window (RFC 3339) of a
    /// [`HoldReason::RestoreTooLate`].
    Held {
        /// Why nothing is sent.
        reason: HoldReason,
        /// The withheld `delete`'s signed window, for a [`HoldReason::RestoreTooLate`].
        retention_until: Option<String>,
    },
    /// Send these records, in order, each once the one before it was applied.
    Send(&'a [ProvenanceRecord]),
}

/// Decide what of `records` (an asset's chain, oldest first) goes to the server, given what its
/// feed lists for the asset (`server`: `None` when it does not list it, otherwise the hash of
/// the head it holds, `None` for an entry that carries no record).
///
/// - Not listed: held ([`HoldReason::NotIndexed`]).
/// - Listed: the [`stretch_after`] the server's head, unless a `trash-restore` in it undoes a
///   `delete` of the same stretch that asks for no window, which holds it
///   ([`HoldReason::RestoreTooLate`]).
#[must_use]
pub fn plan_delivery(
    records: &[ProvenanceRecord],
    server: Option<Option<Hash32>>,
) -> HeldDelivery<'_> {
    let Some(server_head) = server else {
        return HeldDelivery::Held {
            reason: HoldReason::NotIndexed,
            retention_until: None,
        };
    };
    let stretch = stretch_after(records, server_head);
    if let Some(until) = restore_too_late(stretch) {
        return HeldDelivery::Held {
            reason: HoldReason::RestoreTooLate,
            retention_until: Some(until),
        };
    }
    HeldDelivery::Send(stretch)
}

/// The window of a `delete` in `stretch` that asks for no time and that a later `trash-restore` of
/// the same stretch undoes, when there is one.
fn restore_too_late(stretch: &[ProvenanceRecord]) -> Option<String> {
    let mut undone: Option<&ProvenanceRecord> = None;
    for record in stretch {
        match record.manifest.core.action {
            Action::Delete => undone = Some(record),
            Action::TrashRestore => {
                let closed = undone
                    .map(|delete| &delete.manifest.core)
                    .filter(|core| core.retention_window().is_some_and(|asked| asked.is_zero()));
                if let Some(core) = closed {
                    return core.retention_until.clone();
                }
                undone = None;
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests;
