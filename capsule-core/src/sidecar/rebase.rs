//! Making an edit again on the history that was accepted (SSoT: [Merge rules — Register order]).
//!
//! Two devices edit one asset from the same record. The server accepts one of the two records,
//! and the other device's names a head that is no longer the head. That device merges its sidecar
//! into the accepted one here, and signs the result as the next record.
//!
//! [Merge rules — Register order]: https://docs/design/metadata/merge/#register-order

use serde::Serialize;
use uuid::Uuid;

use super::entry::{CopiedFrom, raised};
use super::region::write_regions_again;
use super::sidecar_v1::SidecarV1;
use super::signed_doc::merge_unknown;
use super::{Regions, merge_regions};
use crate::cbor::OpenValue;
use crate::metadata::crdt::{Lww, LwwLatest, Stamp, Stamped};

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

    /// As [`join_latest`](Self::join_latest), for the rating of an entry that follows another. Each
    /// side gives what it took from that one (`theirs` and `own`).
    ///
    /// Where a rating that one side took meets one that was written or raised on the other, neither
    /// is the later one: as in [`SidecarV1::take_from`] the higher stands, and is the entry's own.
    /// Only a side that had taken everything the other did settled its rating knowing the source's,
    /// and that one stands also when it is lower.
    fn join_rating(
        &self,
        accepted: &mut LwwLatest<u8>,
        mine: &LwwLatest<u8>,
        theirs: &CopiedFrom,
        own: &CopiedFrom,
    ) {
        let (link, raised) = (theirs.link, raised(&theirs.link));
        let after = |register: &LwwLatest<u8>| {
            let write = register.current.clone();
            write.filter(|write| write.depth > self.shared)
        };
        let follows = |write: &Stamped<u8>| write.by == link;
        let from_source = |write: &Stamped<u8>| follows(write) || write.by == raised;
        let (a, b) = match (after(accepted), after(mine)) {
            (Some(a), Some(b))
                if (from_source(&a) || from_source(&b)) && !(follows(&a) && follows(&b)) =>
            {
                (a, b)
            }
            _ => return self.join_latest(accepted, mine),
        };
        let a_knew = !follows(&a) && from_source(&b) && own.taken.is_subset(&theirs.taken);
        let b_knew = !follows(&b) && from_source(&a) && theirs.taken.is_subset(&own.taken);
        let mine_stands = if a_knew == b_knew {
            // Of two alike, the one that does not follow the source.
            (b.value, !follows(&b)) > (a.value, !follows(&a))
        } else {
            b_knew
        };
        accepted.unknown.merge(&mine.unknown);
        let stands = if mine_stands { b } else { a };
        if mine_stands || follows(&stands) {
            let by = if follows(&stands) { raised } else { stands.by };
            accepted.set(stands.value, Stamp::new(self.next(), stands.ts, by));
        }
    }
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
        match (&self.copied_from, &mine.copied_from) {
            (Some(theirs), Some(own)) if theirs.link == own.link => {
                fork.join_rating(&mut out.rating, &mine.rating, theirs, own);
            }
            _ => fork.join_latest(&mut out.rating, &mine.rating),
        }
        fork.join(&mut out.stack_membership, &mine.stack_membership);
        fork.join(&mut out.attached_to, &mine.attached_to);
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
        out.copied_files.extend(&mine.copied_files);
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
        settle(&mut out.attached_to, shared);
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
            self.attached_to.deepest(),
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
