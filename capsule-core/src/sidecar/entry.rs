//! The metadata of a photo's entry in a further album, and what it takes from the entry it was
//! made from (SSoT: [Organization — Albums], A7 and A8).
//!
//! An entry starts as a copy of another's metadata. When that one leaves its album, whatever is
//! written on it after the copy has to reach the new one, whichever device wrote it and in
//! whatever order the devices hear of it. Two states alone cannot say what that is: a label only
//! the source has was added there, or was removed here. So a copy keeps what tells the two apart:
//!
//! - **Labels and regions** go under ids derived from their own ([`within`] and the id). One the
//!   entry has seen is held or tombstoned under that id, so it is taken once, a removal here
//!   stands, and a removal there finds what it removes and nothing else.
//! - **Registers** go under a stamp whose device is the link. A value that still has it was never
//!   changed on the entry, and follows the source. For one that was changed, `taken` says which of
//!   the source's values the entry has had. A rating keeps no log to find the user's own in, so one
//!   the source raises above it goes under a device of its own ([`raised`]): it no longer follows
//!   the source, and two histories that part can still tell it from what the user wrote.
//!
//! Everything taken is a function of the two states, so devices that take it apart write the same.
//!
//! [Organization — Albums]: https://docs/design/organization/#albums

use std::collections::BTreeSet;

use serde::Serialize;
use uuid::Uuid;

use super::region::{Region, Regions, live_region, write_region};
use super::sidecar_v1::SidecarV1;
use crate::cbor::{self, OpenValue, Unknown, open_record};
use crate::crypto::hash::{Hash32, hash_bytes};
use crate::metadata::crdt::{AddId, Lww, LwwLatest, OrSet, Stamp};

/// What an entry of a photo keeps of the entry it was made from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CopiedFrom {
    /// The pair of the two entries: a UUIDv5 of the new one's id under the other's. It names
    /// neither, and only who holds both can tell.
    #[cfg_attr(feature = "schema", schemars(extend("x-type" = "UUIDv5")))]
    pub link: Uuid,
    /// The values of the other entry's registers that this one has had, each as a SHA-256 that only
    /// who holds the other entry can compute. Merged as a union.
    pub taken: BTreeSet<Hash32>,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(CopiedFrom { required link, required taken, });

/// The link between `source` and the `entry` that is made from it.
#[must_use]
pub fn link(source: &Uuid, entry: &Uuid) -> Uuid {
    Uuid::new_v5(source, entry.as_bytes())
}

/// The device in the stamp of a rating the source raised above the user's own on the entry. It says
/// no more than the link, which the entry holds.
pub(super) fn raised(link: &Uuid) -> Uuid {
    Uuid::new_v5(link, b"raised rating")
}

/// What ids and hashes are derived under, which `entry` does not say: a rating is one of six
/// values and a device's id is known to whoever shares an album with it, so a member of the entry's
/// album could try them all against anything derived from the link alone.
fn within(source: &Uuid, entry: &Uuid) -> Uuid {
    Uuid::new_v5(source, link(source, entry).as_bytes())
}

/// Every register that is a value of the user's about the photo: all but the stack, which is one
/// album's.
macro_rules! each_register {
    ($apply:ident) => {
        $apply!(capture_timestamp_user);
        $apply!(caption);
        $apply!(rating);
        $apply!(cull);
        $apply!(hidden);
        $apply!(gps_user);
    };
}

impl SidecarV1 {
    /// The metadata the photo's new `entry` starts with: what the file says, and what the user
    /// wrote on `self`. A stack is one album's, so it does not go along, and the values an edit
    /// displaced stay behind. Unsigned.
    #[must_use]
    pub fn copied_to(&self, entry: Uuid) -> Self {
        let mut out = Self {
            uuid: entry,
            tags_user: OrSet::new(),
            tags_ai: OrSet::new(),
            regions: Regions::new(),
            rating: LwwLatest::new(),
            caption: Lww::new(),
            capture_timestamp_user: Lww::new(),
            gps_user: Lww::new(),
            cull: Lww::new(),
            hidden: Lww::new(),
            stack_membership: Lww::new(),
            attached_to: Lww::new(),
            copied_files: BTreeSet::new(),
            provenance_chain_hash: None,
            copied_from: Some(CopiedFrom {
                link: link(&self.uuid, &entry),
                taken: BTreeSet::new(),
                unknown: Unknown::default(),
            }),
            // A key a newer version wrote may name another album or asset. It stays where it was.
            unknown: std::collections::BTreeMap::new(),
            ..self.clone()
        };
        out.unsign();
        out.take_from(self, 1);
        out
    }

    /// Whether this is an entry that was made from the asset `source`.
    #[must_use]
    pub fn is_copy_of(&self, source: &Uuid) -> bool {
        self.copied_from
            .as_ref()
            .is_some_and(|from| from.link == link(source, &self.uuid))
    }

    /// Take what was written on `source`, which this entry was made from, and has not reached it
    /// yet, in the record at `depth`. Returns whether that changed anything; when it did, the
    /// result is unsigned. An entry that was not made from `source` takes nothing.
    ///
    /// A value nobody changed on this entry follows the source. One that was changed here stays,
    /// and the source's goes to its log. Of two ratings, which have none, the higher stands, and is
    /// the entry's own from then on: no later one of the source takes it down again.
    pub fn take_from(&mut self, source: &Self, depth: u64) -> bool {
        if !self.is_copy_of(&source.uuid) {
            return false;
        }
        let Some(mut from) = self.copied_from.take() else {
            return false;
        };
        let mut taking = Taking {
            link: from.link,
            within: within(&source.uuid, &self.uuid),
            depth,
            taken: &mut from.taken,
            changed: false,
        };
        macro_rules! take {
            ($field:ident) => {
                taking.register(stringify!($field), &mut self.$field, &source.$field)
            };
        }
        each_register!(take);
        taking.set(&mut self.tags_user, &source.tags_user);
        taking.set(&mut self.tags_ai, &source.tags_ai);
        taking.regions(&mut self.regions, &source.regions);
        let changed = taking.changed;
        self.copied_from = Some(from);
        if changed {
            self.unsign();
        }
        changed
    }
}

/// A register that keeps its displaced writes, or only the current one.
trait Register<T> {
    fn write(&self) -> Option<&crate::metadata::crdt::Stamped<T>>;
    fn put(&mut self, value: T, stamp: Stamp);
    /// The user's own write that one from the source displaced. Two devices that write a register
    /// apart, one of them taking, can put the taken value on top.
    fn displaced(&self, link: Uuid) -> Option<&crate::metadata::crdt::Stamped<T>>;
    /// Offer `value` beside the entry's own, which is at `own`.
    fn offer(&mut self, value: T, own: u64, depth: u64, by: (Uuid, &str));
}

impl<T: Clone + PartialEq + Serialize + OpenValue> Register<T> for Lww<T> {
    fn write(&self) -> Option<&crate::metadata::crdt::Stamped<T>> {
        self.current.as_ref()
    }

    fn put(&mut self, value: T, stamp: Stamp) {
        self.set(value, stamp);
    }

    fn displaced(&self, link: Uuid) -> Option<&crate::metadata::crdt::Stamped<T>> {
        self.superseded.iter().find(|write| write.by != link)
    }

    fn offer(&mut self, value: T, own: u64, _: u64, (link, ts): (Uuid, &str)) {
        // Only a create writes at the first depth, and what it copies follows the source.
        self.set(value, Stamp::new(own.saturating_sub(1).max(1), ts, link));
    }
}

impl<T: Clone + PartialOrd + Serialize + OpenValue> Register<T> for LwwLatest<T> {
    fn write(&self) -> Option<&crate::metadata::crdt::Stamped<T>> {
        self.current.as_ref()
    }

    fn put(&mut self, value: T, stamp: Stamp) {
        self.set(value, stamp);
    }

    fn displaced(&self, _: Uuid) -> Option<&crate::metadata::crdt::Stamped<T>> {
        None
    }

    fn offer(&mut self, value: T, _: u64, depth: u64, (link, ts): (Uuid, &str)) {
        // Under the link it would follow the source, down past what the user wrote too.
        if self.get().is_none_or(|own| value > *own) {
            self.set(value, Stamp::new(depth, ts, raised(&link)));
        }
    }
}

/// One entry taking from another.
struct Taking<'a> {
    link: Uuid,
    within: Uuid,
    depth: u64,
    taken: &'a mut BTreeSet<Hash32>,
    changed: bool,
}

impl Taking<'_> {
    fn register<T, R>(&mut self, key: &str, own: &mut R, source: &R)
    where
        T: Clone + PartialEq + Serialize,
        R: Register<T>,
    {
        let Some(theirs) = source.write().filter(|write| write.parses()) else {
            return;
        };
        let value =
            cbor::to_canonical_vec(&(self.within, key, &theirs.value)).expect("a value serializes");
        let new = self.taken.insert(hash_bytes(&value));
        self.changed |= new;
        let stamp = Stamp::new(self.depth, theirs.ts.clone(), self.link);
        if own.write().is_some_and(|held| held.by == self.link)
            && let Some(user) = own.displaced(self.link).cloned()
        {
            own.put(user.value, Stamp::new(self.depth, user.ts, user.by));
            self.changed = true;
        }
        match own.write() {
            Some(held) if held.value == theirs.value => {}
            Some(held) if held.by != self.link => {
                if new {
                    let depth = held.depth;
                    let by = (self.link, theirs.ts.as_str());
                    own.offer(theirs.value.clone(), depth, self.depth, by);
                }
            }
            _ => {
                own.put(theirs.value.clone(), stamp);
                self.changed = true;
            }
        }
    }

    fn set<T: Ord + Clone>(&mut self, own: &mut OrSet<T>, source: &OrSet<T>) {
        for (id, element) in source.entries() {
            let id = self.derived(id);
            if !own.observed(&id) {
                own.add(element, id);
                self.changed = true;
            }
        }
        for id in source.removed() {
            let id = self.derived(*id);
            if own.observed(&id) && !own.is_removed(&id) {
                own.remove(id).expect("the set holds it");
                self.changed = true;
            }
        }
    }

    fn regions(&mut self, own: &mut Regions, source: &Regions) {
        for (id, register) in source {
            let id = Uuid::new_v5(&self.within, id.as_bytes());
            let held = own
                .get_mut(&id)
                .map(|held| (live_region(held).cloned(), held));
            let Some(write) = register.current.as_ref().filter(|write| write.parses()) else {
                continue;
            };
            let stamp = Stamp::new(self.depth, write.ts.clone(), self.link);
            match (held, &write.value) {
                // Never here, and gone there; or gone here already, which is final.
                (None, None) | (Some((None, _)), _) => {}
                (Some((Some(_), held)), None) => {
                    write_region(held, None, stamp);
                    self.changed = true;
                }
                (None, Some(region)) => {
                    let mut copy = Region {
                        labels: OrSet::new(),
                        ..region.clone()
                    };
                    self.set(&mut copy.labels, &region.labels);
                    write_region(own.entry(id).or_default(), Some(copy), stamp);
                    self.changed = true;
                }
                (Some((Some(mut mine), held)), Some(region)) => {
                    let before = self.changed;
                    self.changed = false;
                    self.set(&mut mine.labels, &region.labels);
                    let follows = held.current.as_ref().is_some_and(|w| w.by == self.link);
                    let labels = self.changed;
                    if follows
                        && (mine.shape, &mine.shape_unknown)
                            != (region.shape, &region.shape_unknown)
                    {
                        mine.shape = region.shape;
                        mine.shape_unknown = region.shape_unknown.clone();
                        write_region(held, Some(mine), stamp);
                        self.changed = true;
                    } else if labels && let Some(current) = held.current.as_mut() {
                        // The labels merge whatever the stamp says, and the shape is not written.
                        current.value = Some(mine);
                    }
                    self.changed |= before;
                }
            }
        }
    }

    /// The id under which what has `id` on the source is on the entry. It does not name the device
    /// that wrote it, who may be in the source's album only.
    fn derived(&self, id: AddId) -> AddId {
        AddId {
            device: Uuid::new_v5(&self.within, id.device.as_bytes()),
            counter: id.counter,
        }
    }
}

#[cfg(test)]
mod tests;
