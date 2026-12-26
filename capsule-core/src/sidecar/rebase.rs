//! Making an edit again on the history that was accepted (SSoT: [Merge rules — Register order]).
//!
//! Two devices edit one asset from the same record. The server accepts one of the two records,
//! and the other device's names a head that is no longer the head. That device merges its sidecar
//! into the accepted one here, and signs the result as the next record.
//!
//! [Merge rules — Register order]: https://docs/design/metadata/merge/#register-order

use serde::Serialize;
use uuid::Uuid;

use super::region::write_regions_again;
use super::sidecar_v1::SidecarV1;
use super::signed_doc::merge_unknown;
use super::{Regions, merge_regions};
use crate::cbor::OpenValue;
use crate::metadata::crdt::{Lww, LwwLatest, Stamp};

/// Where the merging device's history left the accepted one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fork {
    /// The depth of the last record both histories hold.
    pub shared: u64,
    /// The depth of the accepted record the edits are made again on.
    pub accepted: u64,
    /// The device whose edits after `shared` were never accepted.
    pub device: Uuid,
}

impl Fork {
    /// The depth of the record that seals the result.
    #[must_use]
    pub fn next(&self) -> u64 {
        self.accepted + 1
    }

    /// Move `register`'s writes that no accepted record holds to the first depth after the fork.
    /// Their own depths count records that never became history.
    fn unaccepted<T: Clone + PartialEq>(&self, register: &Lww<T>) -> Lww<T> {
        let mut register = register.clone();
        for write in register.writes_mut() {
            write.depth = write.depth.min(self.shared + 1);
        }
        register
    }

    fn join<T: Clone + PartialEq + Serialize + OpenValue>(
        &self,
        accepted: &mut Lww<T>,
        mine: &Lww<T>,
    ) {
        let mine = self.unaccepted(mine);
        let theirs = accepted.clone();
        accepted.merge(&mine);
        accepted.write_again(&mine, &theirs, self.device, self.next());
    }

    /// As [`join`](Self::join), for a register with no log. What the accepted history overwrote is
    /// not in it, so where the write was made says whether that history had seen it.
    fn join_latest<T: Clone + PartialEq + Serialize + OpenValue>(
        &self,
        accepted: &mut LwwLatest<T>,
        mine: &LwwLatest<T>,
    ) {
        let mut mine = mine.clone();
        let made = mine.current.as_mut().map(|write| {
            let at = write.depth;
            write.depth = at.min(self.shared + 1);
            at
        });
        accepted.merge(&mine);
        if let Some(write) = mine.current
            && write.by == self.device
            && made > Some(self.shared)
            && accepted.get() != Some(&write.value)
        {
            let again = Stamp::new(self.next(), write.ts, self.device);
            accepted.set(write.value, again);
        }
    }

    /// As [`join_latest`](Self::join_latest), for the rating of an entry that follows another. One
    /// side took a rating from the source (written by `link`) while the other had the user's own
    /// written on the entry. As in [`SidecarV1::take_from`] the higher stands and is the user's, or
    /// the entry would follow the source below what they wrote. Where the user's side had taken
    /// everything the other did (`saw_all`), they wrote it knowing the source's, and it stands.
    fn join_rating(
        &self,
        accepted: &mut LwwLatest<u8>,
        mine: &LwwLatest<u8>,
        link: Option<Uuid>,
        saw_all: impl Fn(Side) -> bool,
    ) {
        let after = |register: &LwwLatest<u8>| {
            let write = register.current.clone();
            write.filter(|write| write.depth > self.shared)
        };
        let (user, taken, side) = match (after(accepted), after(mine)) {
            (Some(theirs), Some(own)) if Some(own.by) == link && Some(theirs.by) != link => {
                (theirs, own, Side::Accepted)
            }
            (Some(theirs), Some(own)) if Some(theirs.by) == link && Some(own.by) != link => {
                (own, theirs, Side::Mine)
            }
            _ => return self.join_latest(accepted, mine),
        };
        let value = if saw_all(side) {
            user.value
        } else {
            user.value.max(taken.value)
        };
        accepted.unknown.merge(&mine.unknown);
        if side == Side::Mine || value != user.value {
            accepted.set(value, Stamp::new(self.next(), user.ts, user.by));
        }
    }
}

/// One of the two histories of a [`Fork`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Accepted,
    Mine,
}

impl SidecarV1 {
    /// `self`, which the server accepted, with the edits in `mine` that it has not seen: unsigned,
    /// and still naming the chain head it was sealed on. Equal to `self` in every field when
    /// `mine` adds nothing.
    ///
    /// Sets keep the adds and the removes of both. A register keeps the higher write, and one the
    /// device made itself is made again where it lost, so the edit accepted last wins. What import
    /// recorded is taken from the accepted sidecar.
    #[must_use]
    pub fn with_unaccepted(&self, mine: &Self, fork: Fork) -> Self {
        let mut out = self.clone();
        fork.join(
            &mut out.capture_timestamp_user,
            &mine.capture_timestamp_user,
        );
        fork.join(&mut out.caption, &mine.caption);
        let (theirs, own) = (&self.copied_from, &mine.copied_from);
        let taken = theirs.as_ref().zip(own.as_ref());
        let taken = taken.filter(|(theirs, own)| theirs.link == own.link);
        fork.join_rating(
            &mut out.rating,
            &mine.rating,
            taken.map(|(theirs, _)| theirs.link),
            |side| {
                taken.is_some_and(|(theirs, own)| match side {
                    Side::Accepted => own.taken.is_subset(&theirs.taken),
                    Side::Mine => theirs.taken.is_subset(&own.taken),
                })
            },
        );
        fork.join(&mut out.stack_membership, &mine.stack_membership);
        fork.join(&mut out.cull, &mine.cull);
        fork.join(&mut out.hidden, &mine.hidden);
        fork.join(&mut out.gps_user, &mine.gps_user);
        out.tags_user.merge(&mine.tags_user);
        out.tags_ai.merge(&mine.tags_ai);
        let regions: Regions = mine
            .regions
            .iter()
            .map(|(id, register)| (*id, fork.unaccepted(register)))
            .collect();
        merge_regions(&mut out.regions, &regions);
        write_regions_again(
            &mut out.regions,
            &regions,
            fork.device,
            fork.shared,
            fork.next(),
        );
        if let (Some(from), Some(mine)) = (&mut out.copied_from, &mine.copied_from)
            && from.link == mine.link
        {
            from.taken.extend(&mine.taken);
            from.unknown.merge(&mine.unknown);
        }
        merge_unknown(&mut out.unknown, &mine.unknown);
        if out != *self {
            out.unsign();
        }
        out
    }

    /// The sidecar with every write past the depth `shared` made at the next one, for records past
    /// `shared` that never became history and are signed again as one. Each register keeps its
    /// value. What a write past `shared` displaced past it too is let go: nobody was ever sent it.
    #[must_use]
    pub fn sealed_after(&self, shared: u64) -> Self {
        fn settle<T: Clone + PartialEq>(register: &mut Lww<T>, shared: u64) {
            register.superseded.retain(|write| write.depth <= shared);
            if let Some(write) = &mut register.current {
                write.depth = write.depth.min(shared + 1);
            }
        }
        let mut out = self.clone();
        settle(&mut out.capture_timestamp_user, shared);
        settle(&mut out.caption, shared);
        settle(&mut out.stack_membership, shared);
        settle(&mut out.cull, shared);
        settle(&mut out.hidden, shared);
        settle(&mut out.gps_user, shared);
        if let Some(write) = &mut out.rating.current {
            write.depth = write.depth.min(shared + 1);
        }
        for register in out.regions.values_mut() {
            settle(register, shared);
        }
        out.unsign();
        out
    }

    /// The depth of the deepest register write the sidecar holds. A record cannot seal a write
    /// deeper than itself.
    #[must_use]
    pub fn deepest_write(&self) -> u64 {
        let regions = self.regions.values().map(Lww::deepest);
        [
            self.capture_timestamp_user.deepest(),
            self.caption.deepest(),
            self.rating.deepest(),
            self.stack_membership.deepest(),
            self.cull.deepest(),
            self.hidden.deepest(),
            self.gps_user.deepest(),
        ]
        .into_iter()
        .chain(regions)
        .max()
        .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests;
