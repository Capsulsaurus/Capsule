//! Last-writer-wins register with a bounded log of displaced writes (SSoT: [Merge rules —
//! Register order]).
//!
//! A single-value collaborative field (caption, rating) holds the write with the highest stamp.
//! A write's stamp is its **depth** in the signed history that carries it, then the writing
//! device, then the SHA-256 of its canonical value. The writer's clock is recorded beside it and
//! orders nothing. The highest displaced writes are kept, so an edit another device overrode can
//! be offered back.
//!
//! The current write and the log are the highest stamps of every write the register has seen, so
//! its state depends on that set and not on the order the writes arrived in.
//!
//! [Merge rules — Register order]: https://docs/design/metadata/merge/#register-order

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cbor;
use crate::crypto::hash::{Hash32, hash_bytes};

/// How many displaced writes a register keeps.
pub const SUPERSEDED_CAP: usize = 16;

/// A value, where in signed history it was written, and by which device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(rename = "Stamped_{T}"))]
pub struct Stamped<T> {
    /// The value.
    pub value: T,
    /// How deep in the signed history the write is: the position of the record that seals it in
    /// the asset's provenance chain, or the version of the document that carries it, both counted
    /// from 1. The deeper write wins, and a register deeper than its carrier is refused.
    pub depth: u64,
    /// The writing device. Decides between two writes of one depth.
    #[cfg_attr(feature = "schema", schemars(extend("x-type" = "UUIDv4")))]
    pub by: Uuid,
    /// When the writer says it wrote. Audit-only (L4): it orders nothing.
    #[cfg_attr(feature = "schema", schemars(extend("x-type" = "RFC3339")))]
    pub ts: String,
}

/// Where a write is made: everything of a [`Stamped`] but its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    /// See [`Stamped::depth`].
    pub depth: u64,
    /// See [`Stamped::by`].
    pub by: Uuid,
    /// See [`Stamped::ts`].
    pub ts: String,
}

impl Stamp {
    /// A write at `depth` by the device `by`, whose clock says `ts`.
    pub fn new(depth: u64, ts: impl Into<String>, by: Uuid) -> Self {
        Self {
            depth,
            by,
            ts: ts.into(),
        }
    }

    /// `value`, written here.
    pub fn on<T>(self, value: T) -> Stamped<T> {
        Stamped {
            value,
            depth: self.depth,
            by: self.by,
            ts: self.ts,
        }
    }
}

impl<T: Serialize> Stamped<T> {
    /// What orders two writes: depth, then device, then the hash of the value.
    pub(crate) fn order(&self) -> (u64, Uuid, Hash32) {
        let value = cbor::to_canonical_vec(&self.value).expect("a register value serializes");
        (self.depth, self.by, hash_bytes(&value))
    }
}

impl<T> Stamped<T> {
    /// Whether the stamp is one a writer can have made: history starts at depth 1, and the time
    /// is RFC 3339.
    pub(crate) fn parses(&self) -> bool {
        self.depth > 0 && self.ts.parse::<jiff::Timestamp>().is_ok()
    }
}

/// An LWW register that also retains displaced writes, highest stamp first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(rename = "Lww_{T}", extend("x-crdt" = "lww")))]
pub struct Lww<T: Clone + PartialEq> {
    /// The current authoritative value, if any.
    pub current: Option<Stamped<T>>,
    /// Displaced writes, highest stamp first, without duplicates, at most 16.
    ///
    /// Capped at [`SUPERSEDED_CAP`].
    pub superseded: Vec<Stamped<T>>,
}

impl<T: Clone + PartialEq> Lww<T> {
    /// An empty register.
    pub fn new() -> Self {
        Self {
            current: None,
            superseded: Vec::new(),
        }
    }

    /// The current value, if any.
    pub fn get(&self) -> Option<&T> {
        self.current.as_ref().map(|s| &s.value)
    }

    /// Every write the register holds, the current one first.
    pub fn writes(&self) -> impl Iterator<Item = &Stamped<T>> {
        self.current.iter().chain(&self.superseded)
    }

    /// Every write the register holds, to change.
    pub fn writes_mut(&mut self) -> impl Iterator<Item = &mut Stamped<T>> {
        self.current.iter_mut().chain(&mut self.superseded)
    }

    /// The depth of the deepest write the register holds; 0 when it was never written.
    pub fn deepest(&self) -> u64 {
        self.writes().map(|write| write.depth).max().unwrap_or(0)
    }
}

impl<T: Clone + PartialEq + Serialize> Lww<T> {
    /// Apply a write. The highest stamp is current, and the others are displaced. Returns whether
    /// the stamp parses; one that does not changes nothing.
    pub fn set(&mut self, value: T, stamp: Stamp) -> bool {
        let write = stamp.on(value);
        if !write.parses() {
            tracing::debug!(by = %write.by, depth = write.depth, "a register write whose stamp does not parse was ignored");
            return false;
        }
        self.keep_highest(vec![write]);
        true
    }

    /// Merge another replica's register: the highest stamps of what either has seen.
    pub fn merge(&mut self, other: &Self) {
        self.keep_highest(other.writes().cloned().collect());
    }

    /// Hold the highest stamps of what the register has seen and `incoming`.
    fn keep_highest(&mut self, mut incoming: Vec<Stamped<T>>) {
        incoming.extend(self.current.take());
        incoming.append(&mut self.superseded);
        incoming.retain(Stamped::parses);
        // One write with two times is one write: the later-sorting time is kept, so that every
        // replica keeps the same one.
        incoming.sort_by_cached_key(|write| std::cmp::Reverse((write.order(), write.ts.clone())));
        incoming.dedup_by_key(|write| write.order());
        incoming.truncate(1 + SUPERSEDED_CAP);
        let mut highest = incoming.into_iter();
        self.current = highest.next();
        self.superseded = highest.collect();
    }

    /// Whether this replica has seen `write`: it holds it, or its log is full of higher ones.
    pub fn has_seen(&self, write: &Stamped<T>) -> bool {
        let order = write.order();
        self.writes().any(|held| held.order() == order)
            || (self.superseded.len() == SUPERSEDED_CAP
                && self.writes().all(|held| held.order() > order))
    }

    /// After merging `other` into what was `before`: write `device`'s own value again at `depth`,
    /// where `other` had not seen it and the merge displaced it. Returns whether it did.
    ///
    /// A write made on a base that has moved is made again on the current one, which is what lets
    /// the edit accepted last win. Another device's write is that device's to repeat.
    pub fn write_again(&mut self, before: &Self, other: &Self, device: Uuid, depth: u64) -> bool {
        let Some(mine) = &before.current else {
            return false;
        };
        if mine.by != device || self.get() == Some(&mine.value) || other.has_seen(mine) {
            return false;
        }
        self.set(
            mine.value.clone(),
            Stamp::new(depth, mine.ts.clone(), device),
        )
    }
}

#[cfg(test)]
mod tests;
