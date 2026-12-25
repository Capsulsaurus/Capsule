//! What the web client's sync judges a resync by: where a served record stands in its asset's
//! chain ([Sync — cursor authenticity and anti-rewind]).
//!
//! The browser holds no keys and verifies no record. It follows links by content address, which
//! is enough to know that an entry is newer than what is held here, and not an older one served
//! again under a new number.
//!
//! [Sync — cursor authenticity and anti-rewind]: https://docs/design/sync/#cursor-authenticity-and-anti-rewind

use std::ops::ControlFlow;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::provenance::ProvenanceRecord;
use capsule_core::crypto::provenance::continuity::{
    Continuity, HeldHead, MAX_HISTORY_RECORDS, ServedEntry,
};
use wasm_bindgen::prelude::*;

/// The chain head an entry of the feed serves for `asset_id`, as lowercase hex: `undefined` for
/// a `manifest_cbor` (base64) that is no record of that asset.
#[wasm_bindgen(js_name = servedHead)]
#[must_use]
pub fn served_head(asset_id: &str, manifest_cbor: &str) -> Option<String> {
    let record = BASE64.decode(manifest_cbor).ok()?;
    let entry = ServedEntry {
        asset_id: asset_id.as_bytes(),
        record: &record,
        deleted: false,
        purged: false,
    };
    entry.head().map(|head| head.to_hex())
}

/// What an entry of a resync is judged by: the entry, and the head held for its asset.
#[wasm_bindgen]
pub struct ResyncedEntry {
    asset_id: String,
    record: Vec<u8>,
    deleted: bool,
    purged: bool,
    held: Option<HeldHead>,
}

#[wasm_bindgen]
impl ResyncedEntry {
    /// The entry of `asset_id` carrying `manifest_cbor` (base64, or none), which deletes the
    /// asset or not, and was purged or not.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new(
        asset_id: String,
        manifest_cbor: Option<String>,
        deleted: bool,
        purged: bool,
    ) -> Self {
        let record = manifest_cbor.and_then(|text| BASE64.decode(text).ok());
        Self {
            asset_id,
            record: record.unwrap_or_default(),
            deleted,
            purged,
            held: None,
        }
    }

    /// Judge it against the head `hash` (lowercase hex), which deleted the asset here or not.
    /// Throws for a `hash` that is none.
    pub fn against(&mut self, hash: &str, deleted: bool) -> Result<(), JsError> {
        let mut bytes = [0; 32];
        hex::decode_to_slice(hash, &mut bytes).map_err(|error| JsError::new(&error.to_string()))?;
        self.held = Some(HeldHead {
            hash: Hash32::from_bytes(bytes),
            deleted,
        });
        Ok(())
    }
}

impl ResyncedEntry {
    pub(crate) fn standing(&self) -> Continuity {
        ServedEntry {
            asset_id: self.asset_id.as_bytes(),
            record: &self.record,
            deleted: self.deleted,
            purged: self.purged,
        }
        .continuity(self.held.as_ref())
    }

    /// A walk back from the entry's record, when only that can prove it follows the held head.
    pub(crate) fn walk(&self) -> Option<Walk> {
        let entry = ServedEntry {
            asset_id: self.asset_id.as_bytes(),
            record: &self.record,
            deleted: self.deleted,
            purged: self.purged,
        };
        entry.head()?;
        let prior = ProvenanceRecord::decode(&self.record)
            .ok()?
            .manifest
            .core
            .kept_prior()?;
        Some(Walk {
            held: self.held?.hash,
            next: prior,
            steps: 0,
        })
    }
}

/// A walk along a chain, one record at a time, towards the held head.
pub(crate) struct Walk {
    held: Hash32,
    next: Hash32,
    steps: usize,
}

impl Walk {
    /// The address of the record to read next.
    pub(crate) fn address(&self) -> String {
        self.next.to_hex()
    }

    /// Take the record read at [`address`](Self::address): `Break` once the walk knows whether
    /// the chain holds the held head. Bytes that are not at that address prove nothing.
    pub(crate) fn step(&mut self, record: &[u8]) -> ControlFlow<bool> {
        self.steps += 1;
        if hash_bytes(record) != self.next || self.steps > MAX_HISTORY_RECORDS {
            return ControlFlow::Break(false);
        }
        if self.next == self.held {
            return ControlFlow::Break(true);
        }
        let Ok(record) = ProvenanceRecord::decode(record) else {
            return ControlFlow::Break(false);
        };
        let core = &record.manifest.core;
        // A checkpoint stands for the held head: the server no longer has to serve it.
        if core.follows(&self.held) {
            return ControlFlow::Break(true);
        }
        match core.kept_prior() {
            Some(prior) => {
                self.next = prior;
                ControlFlow::Continue(())
            }
            None => ControlFlow::Break(false),
        }
    }
}

#[cfg(test)]
mod tests;
