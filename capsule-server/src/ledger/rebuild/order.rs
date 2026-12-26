//! Which record of an asset the ledger makes its head, and what the row holds below it.
//!
//! The index numbers every write it takes, and the ledger records the number once the index has
//! answered. So the numbers order the writes, and the highest is the head. They do not always rise
//! along the ledger: writes that ran side by side are entered in any order, and an index that came
//! back from an older backup gives its later numbers out again. An entry without an answer may be a
//! write the index refused, and is followed only from the head that the answered ones decide.
//!
//! What the row holds is then read back from the head, along the record each one follows. Nothing
//! here reads a store.

use std::collections::{BTreeMap, BTreeSet};

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::provenance::{Action, Checkpoint, ManifestCore};
use jiff::{SignedDuration, Timestamp};

use crate::blob::ContentAddress;
use crate::index::{AssetState, DeleteTerms, NamedBlobs};
use crate::ledger::directory::Refusal;
use crate::store::{OwnerId, UserId, deadline};

/// The index's answer to a write, as the ledger recorded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Answer {
    /// The ledger position of the entry that holds it.
    pub(super) seq: u64,
    /// The number the write was given, when the row was published.
    pub(super) number: Option<u64>,
}

/// One ledger entry of a provenance record.
#[derive(Debug, Clone)]
pub(super) struct Entry {
    /// Its position in the ledger.
    pub(super) seq: u64,
    pub(super) answer: Option<Answer>,
    /// The upload that brought it, for a custody entry.
    pub(super) upload: Option<String>,
    /// The digest of the record, which is its address.
    pub(super) key: Hash32,
    pub(super) address: ContentAddress,
    /// The chain-head hash, when the ledger recorded one.
    pub(super) hash: Option<Hash32>,
    /// What the record says, or `None` when the store has lost it, as it does after a purge. It
    /// still has its place in the order.
    pub(super) core: Option<ManifestCore>,
    pub(super) size: u64,
    /// The original and the metadata blob the row is pointed at, each when this entry moves it.
    pub(super) names: NamedBlobs,
    /// The state it leaves the asset in, when it moves that, with the deadline the record signs.
    /// That is the asset's own only where the ledger has no [`Self::terms`].
    pub(super) state: Option<(AssetState, Option<Timestamp>)>,
    /// What a delete's window was judged with, and how long the window its record asks for is.
    pub(super) terms: Option<DeleteTerms>,
    pub(super) asked: Option<SignedDuration>,
    /// The account that made the asset, on the entry of a create the server knows the uploader of.
    pub(super) maker: Option<UserId>,
    /// A blob it names that the store does not hold.
    pub(super) lacks: Option<ContentAddress>,
    /// Whether it is no checkpoint, or one whose run is linked as it lists it.
    pub(super) linked: bool,
    /// Why its device signature is not vouched for.
    pub(super) refusal: Option<Refusal>,
    /// When the server took it, for a lifecycle write.
    pub(super) at: Option<Timestamp>,
    /// Whether it is a create that was uploaded again after the index had lost its row.
    pub(super) anew: bool,
}

impl Entry {
    fn action(&self) -> Option<Action> {
        self.core.as_ref().map(|core| core.action)
    }

    fn checkpoint(&self) -> Option<&Checkpoint> {
        self.core.as_ref()?.checkpoint.as_ref()
    }

    /// Whether `blob` is the record or one of the blobs it names.
    fn brings(&self, blob: &Hash32) -> bool {
        let named = [&self.names.original, &self.names.metadata];
        let mut named = named.into_iter().flatten();
        self.key == *blob || named.any(|named| named.as_str() == blob.to_hex())
    }

    fn follows(&self, key: &Hash32) -> bool {
        self.core.as_ref().is_some_and(|core| core.follows(key))
    }
}

/// Custody of one blob that the index answered.
#[derive(Debug, Clone, Copy)]
struct Sent {
    blob: Hash32,
    /// The ledger position of the custody entry.
    seq: u64,
    answer: Answer,
}

/// The entries of one asset, in ledger order.
#[derive(Debug, Default)]
pub(super) struct Entries {
    held: Vec<Entry>,
    /// The entries of each record.
    of: BTreeMap<Hash32, Vec<usize>>,
    /// What each upload brought, with the first ledger position of each. A re-announced row is one
    /// upload of many blobs.
    uploads: BTreeMap<String, BTreeMap<Hash32, u64>>,
    /// Every number the asset is known to have had, by any role, with the entry of the answer.
    numbers: Vec<Answer>,
    /// Custody of each blob that has an answer.
    blobs: Vec<Sent>,
    /// The custody entries of a blob that nothing answers, not even with a refusal.
    unanswered: Vec<(Hash32, u64)>,
    /// The last retention purge the index confirmed.
    pub(super) purge: Option<u64>,
    /// The last one the index was asked for, confirmed or not, and when. The retention floor had
    /// passed by then.
    elapsed: Option<(u64, Option<Timestamp>)>,
}

/// Where the entries stand, as far as their records do not say it.
#[derive(Debug, Default)]
struct Places {
    /// What an entry goes on from, when its own record is lost or names one the ledger lacks.
    after: BTreeMap<usize, usize>,
    /// The entries that made their record the head.
    heads: BTreeSet<usize>,
    /// Where the row came back after the index lost something.
    back: Vec<u64>,
}

/// The row the entries decide.
#[derive(Debug)]
pub(super) struct Decided<'a> {
    entries: &'a Entries,
    /// The head and the entries it goes back through, newest first.
    pub(super) below: Vec<&'a Entry>,
    /// Every record the head goes back through or stands for, as far as the ledger says.
    ancestry: BTreeSet<Hash32>,
    /// The records the index is known to have taken.
    taken: BTreeSet<Hash32>,
    /// The ledger position the row goes back to: later than the first entry when the index lost the
    /// row, or an older one came back.
    pub(super) since: u64,
    /// The position of the purge that emptied the row.
    pub(super) purged: Option<u64>,
    /// Whether the ledger lacks the answer to a write that the row went through.
    pub(super) unanswered: bool,
}

impl Entries {
    pub(super) fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    pub(super) fn push(&mut self, entry: Entry) {
        self.of.entry(entry.key).or_default().push(self.held.len());
        self.held.push(entry);
    }

    /// Note a blob of any role that the upload `upload` brought, as the entry at `seq` says.
    pub(super) fn brought(&mut self, upload: &str, blob: Hash32, seq: u64) {
        let blobs = self.uploads.entry(upload.to_owned()).or_default();
        blobs.entry(blob).or_insert(seq);
    }

    /// Note a number the asset was given.
    pub(super) fn numbered(&mut self, answer: Answer) {
        self.numbers.push(answer);
    }

    /// Note the answer to the custody of `blob` that the entry at `seq` took.
    pub(super) fn answered(&mut self, blob: Hash32, seq: u64, answer: Answer) {
        self.blobs.push(Sent { blob, seq, answer });
    }

    /// Note custody of `blob` that the ledger holds no answer to.
    pub(super) fn left_open(&mut self, blob: Hash32, seq: u64) {
        self.unanswered.push((blob, seq));
    }

    /// What the ledger says up to `signed`, the last position a signature covers, or `None` when it says
    /// nothing of the asset after that. For a caller that has not [closed](Self::close) these.
    pub(super) fn covered(&self, signed: u64) -> Option<Self> {
        let is_covered = |answer: &Answer| answer.seq <= signed;
        let entries = self.held.iter();
        let mut positions = entries
            .map(|entry| entry.seq)
            .chain(
                self.held
                    .iter()
                    .filter_map(|entry| entry.answer.map(|it| it.seq)),
            )
            .chain(self.blobs.iter().map(|sent| sent.answer.seq))
            .chain(self.unanswered.iter().map(|(_, seq)| *seq));
        if positions.all(|seq| seq <= signed) {
            return None;
        }
        let mut uploads = self.uploads.clone();
        for blobs in uploads.values_mut() {
            blobs.retain(|_, seq| *seq <= signed);
        }
        let mut covered = Self {
            uploads,
            numbers: self.numbers.iter().copied().filter(is_covered).collect(),
            // A purge carries its own signature, which covers what is before it.
            purge: self.purge,
            elapsed: self.elapsed,
            ..Self::default()
        };
        for entry in self.held.iter().filter(|entry| entry.seq <= signed) {
            covered.push(Entry {
                answer: entry.answer.filter(is_covered),
                ..entry.clone()
            });
        }
        for sent in self.blobs.iter().filter(|sent| sent.seq <= signed) {
            if is_covered(&sent.answer) {
                covered.blobs.push(*sent);
            } else {
                covered.unanswered.push((sent.blob, sent.seq));
            }
        }
        let open = self.unanswered.iter();
        let open = open.filter(|(_, seq)| *seq <= signed);
        covered.unanswered.extend(open);
        Some(covered)
    }

    /// Finish once every entry of the asset is here, before [`decide`](Self::decide).
    pub(super) fn close(&mut self) {
        self.join_announced();
        self.find_uploaded_again();
        self.find_lost_answer();
    }

    /// Mark each create that was uploaded again after the index had lost its row.
    ///
    /// The index numbers a row when the last blob it needs lands, and answers each one before that
    /// without a number. A row that is there answers a blob it holds with its number, and a purged one
    /// answers every blob without. So a create, and a blob it names, of which one is answered without
    /// a number and the other with one, are the upload of a row that the index did not have.
    ///
    /// The numbers are taken in the order they were answered, because the blobs of one row may land
    /// side by side. The first one of a row is what made it, and the answers without one may be
    /// entered after it.
    fn find_uploaded_again(&mut self) {
        let mut numbered = self.blobs.clone();
        numbered.retain(|sent| sent.answer.number.is_some());
        numbered.sort_by_key(|sent| sent.answer.seq);
        for last in numbered {
            let Some((create, begun)) = self.uploaded_by(&last) else {
                continue;
            };
            let entry = &mut self.held[create];
            entry.anew = true;
            // The row is there once its last blob is, and not when the create was answered.
            let answered = entry.answer.map_or(last.answer.seq, |own| own.seq);
            entry.answer = Some(Answer {
                seq: answered.max(last.answer.seq),
                ..last.answer
            });
            tracing::debug!(begun, seq = last.answer.seq, "the row was uploaded again");
        }
    }

    /// The create whose row the blob `last` completed, and since when that was being uploaded.
    fn uploaded_by(&self, last: &Sent) -> Option<(usize, u64)> {
        let number_before = |seq: u64| {
            let known = self.numbers.iter().filter(|it| it.number.is_some());
            known.map(|it| it.seq).filter(|known| *known < seq).max()
        };
        let creates = self.held.iter().enumerate();
        let mut creates = creates.rev().filter(|(_, entry)| {
            entry.action() == Some(Action::Create) && entry.brings(&last.blob)
        });
        let (create, begun, since) = if let Some((create, entry)) =
            (creates.clone()).find(|(_, entry)| entry.seq == last.seq && entry.key == last.blob)
        {
            // The create landed last, so another blob was answered without a number before it.
            let others = self.blobs.iter().filter(|sent| {
                sent.blob != entry.key
                    && entry.brings(&sent.blob)
                    && sent.answer.number.is_none()
                    && sent.seq < last.answer.seq
            });
            let begun = others.map(|sent| sent.seq).max()?;
            (create, begun, number_before(begun)?)
        } else {
            let (create, entry) = creates.find(|(_, entry)| {
                let unnumbered = entry.answer.is_some_and(|own| own.number.is_none());
                (unnumbered || entry.anew) && entry.seq < last.answer.seq
            })?;
            number_before(entry.seq)?;
            (create, entry.seq, entry.seq)
        };
        // A purged row answered this blob without a number too, and only then with the one it has.
        let is_purged = self.blobs.iter().any(|sent| {
            sent.blob == last.blob
                && sent.answer.number.is_none()
                && (since..last.answer.seq).contains(&sent.answer.seq)
        });
        (!is_purged && !self.held[create].anew).then_some((create, begun))
    }

    /// Make the deletes and restores of a row that was announced again part of that announcement.
    ///
    /// They are ledgered as ops at their place between its records, and answered after it. By their
    /// answers alone, a delete in the middle of the chain would be the last write.
    fn join_announced(&mut self) {
        let mut announced: BTreeMap<String, (u64, u64, Option<Answer>)> = BTreeMap::new();
        for entry in &self.held {
            let Some(upload) = entry.upload.as_ref().filter(|_| self.is_whole(entry)) else {
                continue;
            };
            let end = entry.answer.map_or(entry.seq, |answer| answer.seq);
            let known = announced.entry(upload.clone());
            let (_, last, answer) = known.or_insert((entry.seq, end, entry.answer));
            *last = end.max(*last);
            *answer = entry.answer;
        }
        for (upload, (first, last, answer)) in announced {
            for entry in &mut self.held {
                let number = |answer: Option<Answer>| answer.map(|answer| answer.number);
                let same = entry.answer.is_none() || number(entry.answer) == number(answer);
                if entry.upload.is_none() && (first..last).contains(&entry.seq) && same {
                    entry.upload = Some(upload.clone());
                    entry.answer = answer;
                }
            }
        }
    }

    /// Bring back a row that was uploaded again when only the last answer to that upload is missing.
    ///
    /// Every other part was answered without a number since the asset last had one, which a row that
    /// is there never does. A purged row does, so after a purge the last answer alone could tell. The
    /// row is then live: the bytes are here again, and a purge that was not needed can be made later.
    fn find_lost_answer(&mut self) {
        let create = (self.held.iter())
            .rposition(|entry| entry.action() == Some(Action::Create) && !entry.anew);
        let Some(create) = create else {
            return;
        };
        let entry = &self.held[create];
        let named = [&entry.names.original, &entry.names.metadata];
        let named = named.into_iter().flatten();
        let parts: Vec<Hash32> = (named.filter_map(|named| Hash32::from_hex(named.as_str()).ok()))
            .chain([entry.key])
            .collect();
        let open = |part: &Hash32, since: u64| {
            let mut open = self.unanswered.iter();
            open.any(|(blob, seq)| blob == part && *seq > since)
        };
        let given = |part: &Hash32, since: u64| {
            let mut blobs = self.blobs.iter();
            blobs.any(|sent| {
                sent.blob == *part && sent.answer.number.is_none() && sent.answer.seq > since
            })
        };
        let is_lost = parts.iter().any(|last| {
            let left = self.unanswered.iter().filter(|(blob, _)| blob == last);
            let Some(tried) = left.map(|(_, seq)| *seq).max() else {
                return false;
            };
            let known = self.numbers.iter().filter(|it| it.number.is_some());
            let Some(known) = known.map(|it| it.seq).filter(|seq| *seq < tried).max() else {
                return false;
            };
            let mut others = parts.iter().filter(|part| *part != last);
            parts.len() > 1 && others.all(|part| given(part, known) && !open(part, known))
        });
        if is_lost {
            let entry = &mut self.held[create];
            entry.anew = true;
            entry.answer.get_or_insert(Answer {
                seq: entry.seq,
                number: None,
            });
        }
    }

    /// Note a retention purge, and whether the index confirmed it.
    pub(super) fn purge(&mut self, seq: u64, at: Option<Timestamp>, confirmed: bool) {
        self.elapsed = Some((seq, at));
        if confirmed {
            self.purge = Some(seq);
        }
    }

    /// The first record of the asset that the store still has.
    pub(super) fn first(&self) -> Option<&ManifestCore> {
        self.held.iter().find_map(|entry| entry.core.as_ref())
    }

    /// The record `key`, as the ledger's entries of it have it.
    pub(super) fn record(&self, key: &Hash32) -> Option<&Entry> {
        self.of.get(key).map(|of| &self.held[of[0]])
    }

    /// An entry of each record that the store still has, in ledger order.
    pub(super) fn stored(&self) -> Vec<&Entry> {
        let held = self.held.iter();
        held.filter(|entry| entry.core.is_some()).collect()
    }

    /// Why no directory vouches for the record `key` at any of its entries, or `None` when one does.
    pub(super) fn refusal(&self, key: &Hash32) -> Option<Refusal> {
        let mut of = self.of.get(key)?.iter().map(|at| self.held[*at].refusal);
        let first = of.next()??;
        of.all(|refusal| refusal.is_some()).then_some(first)
    }

    /// The row these entries decide, or `None` when none of them is of a create or a replace.
    pub(super) fn decide(&self) -> Option<Decided<'_>> {
        if self.held.iter().all(|entry| entry.upload.is_none()) {
            return None;
        }
        let mut places = Places::default();
        let mut answered: Vec<(Answer, usize)> = (self.held.iter().enumerate())
            .filter_map(|(at, entry)| Some((entry.answer?, at)))
            .collect();
        answered.sort_by_key(|(answer, at)| (answer.seq, *at));
        let mut head: Option<usize> = None;
        // Where the row came back last, and the position it was surely not back at yet.
        let (mut since, mut gone) = (0, 0);
        for (_, at) in &answered {
            let Some(before) = head else {
                head = Some(*at);
                places.heads.insert(*at);
                continue;
            };
            if !self.outranks(*at, before, &places) {
                continue;
            }
            let entry = &self.held[*at];
            let number = |at: usize| self.held[at].answer.map(|answer| answer.number);
            // A lost record that was never answered is only known from what goes on from it.
            let down = self.back_from(*at, &places);
            if let Some(lost) = down.last().copied().filter(|last| last != at)
                && self.held[lost].core.is_none()
                && !self.is_create(&self.held[lost])
                && !self.is_whole(&self.held[lost])
                && !down.contains(&before)
                && !self.back_from(before, &places).contains(&lost)
            {
                // It was taken before what goes on from it.
                if let Some(lower) = self.below(before, *at, &places) {
                    places.after.insert(lost, lower);
                }
            }
            let is_create = self.is_create(entry);
            let with_before = entry.upload.is_some() && entry.upload == self.held[before].upload;
            let announced = entry.core.is_none() && self.is_whole(entry) && !with_before;
            let goes_on = !is_create && !announced;
            // The asset had this number, or a higher one, before the op was sent. Then an older index
            // came back after that answer, also where it was to a blob that was uploaded with `before`.
            let had = self.numbers.iter().filter(|had| {
                (since..entry.seq).contains(&had.seq)
                    && had.number.is_some()
                    && Some(had.number) >= number(*at)
            });
            let had = had.map(|had| had.seq).max().filter(|_| goes_on);
            // The row was not at `before`: it had been lost, or an older index came back.
            let came_back = !goes_on
                || had.is_some()
                || number(*at) < number(before)
                || entry.core.is_some() && !self.goes_back_to(*at, before, &places);
            let is_open = goes_on && self.before(*at, &places).is_none();
            let mut is_elsewhere = false;
            if is_open {
                let mut lower = self.below(before, *at, &places);
                // The records of one announced row share a number.
                if lower.is_none() && entry.core.is_some() && !with_before {
                    lower = self.elsewhere(*at, &places);
                    is_elsewhere = lower.is_some();
                }
                places.after.insert(*at, lower.unwrap_or(before));
            }
            if came_back && (!is_open || is_elsewhere || entry.core.is_none()) {
                // An older index came back after the head it lost was answered.
                let last = self.held[before].answer.filter(|_| goes_on);
                let last = last.map(|last| last.seq).max(had);
                since = last.map_or(entry.seq, |last| entry.seq.max(last + 1));
                gone = last.map_or(since, |last| last + 1);
                places.back.push(since);
            }
            // Two writes side by side are entered in any order, so the later one can be entered first.
            since = since.min(entry.seq.max(gone));
            head = Some(*at);
            places.heads.insert(*at);
        }

        let mut taken = head.map_or_else(BTreeSet::new, |head| self.ancestry(head, &places));
        taken.extend(answered.iter().map(|(_, at)| self.held[*at].key));

        let purge = self.purge.filter(|purge| *purge > since);
        if let Some(purge) = purge {
            head = self.purged_at(head, since, purge, &mut places);
        }
        let purged = purge.filter(|purge| {
            let below = head.map_or_else(Vec::new, |head| self.back_from(head, &places));
            let then = below.iter().position(|at| self.held[*at].seq < *purge);
            then.is_some_and(|then| {
                // The index restores a purged row only after another delete, and it is empty then. Any
                // other that was restored since came back older. The ledger may read the same, and
                // only the second has a photo to lose.
                let mut since = below[..then].iter().filter_map(|at| self.held[*at].state);
                let revived = since.any(|(state, _)| state == AssetState::Visible);
                let then = below[then];
                !revived && self.was_trashed(then, &places)
            })
        });
        if let Some(known) = head.filter(|_| purged.is_none()) {
            let known = self.let_go_by(known, &places).unwrap_or(known);
            let known = self
                .taken_unanswered(known, since, &places)
                .unwrap_or(known);
            self.restored_below(known, &mut places);
            head = Some(known);
        }
        let head = self.follow(head, since, purged.is_some(), &places)?;
        // A row needs its head's record, but for the one that a purge has emptied.
        let head = self.back_from(head, &places).into_iter().find(|at| {
            let entry = &self.held[*at];
            entry.core.is_some() || purged.is_some_and(|purge| entry.seq < purge)
        })?;

        let below: Vec<&Entry> = (self.back_from(head, &places).into_iter())
            .map(|at| &self.held[at])
            .collect();
        let answered = |entry: &&Entry| {
            let of = &self.of[&entry.key];
            of.iter().any(|at| self.held[*at].answer.is_some())
        };
        Some(Decided {
            entries: self,
            unanswered: !below.iter().all(answered),
            ancestry: self.ancestry(head, &places),
            below,
            taken,
            since,
            purged,
        })
    }

    /// Whether `entry` is of the asset's create. The record that says so may be lost, but no other
    /// record of an asset is uploaded before its create.
    fn is_create(&self, entry: &Entry) -> bool {
        let first = self.held.first().filter(|first| first.upload.is_some());
        let is_first = first.is_some_and(|first| first.key == entry.key);
        entry.action() == Some(Action::Create) || entry.core.is_none() && is_first
    }

    /// Whether `entry` is of a row that the index had lost: one that was announced again, which alone
    /// brings many blobs at once, or that was uploaded again.
    fn is_whole(&self, entry: &Entry) -> bool {
        if entry.anew {
            return true;
        }
        let brought = entry.upload.as_ref().and_then(|it| self.uploads.get(it));
        brought.is_some_and(|blobs| blobs.len() > 1)
    }

    /// Whether the answered entry `at` makes its record the head in place of `head`.
    fn outranks(&self, at: usize, head: usize, places: &Places) -> bool {
        let (entry, held) = (&self.held[at], &self.held[head]);
        // A re-announced row, which the index had lost, or a record that names the head.
        if self.is_whole(entry) || entry.follows(&held.key) {
            return true;
        }
        let (Some(answer), Some(last)) = (entry.answer, held.answer) else {
            return false;
        };
        let answered_before = |same: fn(&Answer, &Answer) -> bool| {
            let of = self.of[&entry.key].iter();
            of.filter_map(|at| self.held[*at].answer)
                .any(|before| before.seq < answer.seq && same(&before, &answer))
        };
        // Where a record between them is lost, the head may go back to it unseen.
        let unseen = || {
            let below = self.back_from(head, places);
            below.into_iter().any(|at| self.held[at].core.is_none())
        };
        // Whether this may be the answer to an earlier try, which had none of its own.
        let tried_before = || {
            let mut of = self.of[&entry.key].iter();
            answer.number < last.number
                && of.any(|of| {
                    let tried = &self.held[*of];
                    tried.answer.is_none_or(|it| it == answer) && tried.seq < last.seq
                })
        };
        let is_retry = (answered_before(|a, b| a.number == b.number) || tried_before()) && unseen();
        if is_retry {
            return false;
        }
        if !self.ancestry(head, places).contains(&entry.key) {
            // A lower number is an earlier write, unless it was sent after the head was answered.
            // Then an older index came back and gave the number out again.
            return answer.number >= last.number || entry.seq > last.seq;
        }
        // The head stands for it by a checkpoint and the ledger had not seen it, so it was sent to an
        // older index. Any other record that the head goes back to was taken before the head.
        let stood_for = || {
            let ancestry = self.ancestry(head, places);
            let mut runs = ancestry
                .iter()
                .filter_map(|key| self.record(key)?.checkpoint());
            runs.any(|run| run.replaced.contains(&entry.key))
        };
        let of = &self.of[&entry.key];
        if of.iter().all(|at| self.held[*at].seq > last.seq) && stood_for() {
            return true;
        }
        // The row holds it already, so this answers a retry with a number the asset has had. A new
        // number is given only to a write, which an older index took again.
        let earlier = |known: &&Answer| known.seq < answer.seq;
        let Some(number) = answer.number else {
            return false;
        };
        let had = (self.numbers.iter().filter(earlier)).any(|known| known.number == Some(number));
        !had && (Some(number) > last.number || answered_before(|_, _| true) && !tried_before())
    }

    /// The head before a purge the index confirmed: it was in the trash, so a delete that has no
    /// answer was taken when nothing else put it there. Where a record above that delete is lost, the
    /// delete has its place below it, and the head stands.
    fn purged_at(
        &self,
        head: Option<usize>,
        since: u64,
        purge: u64,
        places: &mut Places,
    ) -> Option<usize> {
        // What was written since the purge says nothing of the row it found.
        let then = head.and_then(|head| self.head_at(head, purge, places));
        if then.is_some_and(|then| self.was_trashed(then, places)) {
            return head;
        }
        // It was tried after the last restore that the head goes back to, which would have undone it.
        let below = then.map_or_else(Vec::new, |then| self.back_from(then, places));
        let set = (below.iter()).find(|at| self.held[**at].state.is_some());
        let since = set.map_or(since, |set| self.held[*set].seq.max(since));
        let tried = self.held.iter().enumerate().rev().find(|(at, entry)| {
            entry.answer.is_none()
                && (since..purge).contains(&entry.seq)
                && self.is_trashed(*at, places)
                && (entry.core.is_none()
                    || then.is_none_or(|then| self.goes_back_to(*at, then, places)))
        });
        let Some((tried, entry)) = tried else {
            return head;
        };
        let above = below.iter().rposition(|at| self.held[*at].seq > entry.seq);
        if let Some(above) = above
            && self.held[below[above]].core.is_none()
            && let Some(under) = below.get(above + 1)
        {
            places.after.insert(tried, *under);
            places.after.insert(below[above], tried);
            return head;
        }
        if then == head { Some(tried) } else { head }
    }

    /// Put a restore that nothing answered between the delete `head` goes back to and a lost record above
    /// that. The lost record may have followed it, and a photo that is wrongly in the trash is purged.
    fn restored_below(&self, head: usize, places: &mut Places) {
        let below = self.back_from(head, places);
        let set = below.iter().position(|at| self.held[*at].state.is_some());
        let Some(set) = set.filter(|set| self.is_trashed(below[*set], places)) else {
            return;
        };
        for at in 0..set {
            let (above, under) = (below[at], below[at + 1]);
            let gap = self.held[under].seq..self.held[above].seq;
            let restore = self.held.iter().enumerate().find(|(restore, entry)| {
                let mut tries = self.of[&entry.key].iter();
                entry.action() == Some(Action::TrashRestore)
                    && gap.contains(&entry.seq)
                    && tries.all(|at| self.held[*at].answer.is_none())
                    && (self.before(*restore, places))
                        .is_some_and(|prior| below[at + 1..=set].contains(&prior))
            });
            if self.held[above].core.is_none()
                && let Some((restore, _)) = restore
            {
                places.after.insert(above, restore);
                return;
            }
        }
    }

    /// Whether a purge can have found the row at `at`: in the trash, or at a record that is lost and so
    /// cannot say otherwise.
    fn was_trashed(&self, at: usize, places: &Places) -> bool {
        self.held[at].core.is_none() || self.is_trashed(at, places)
    }

    /// Where the row that is now at `head` was at the ledger position `seq`.
    fn head_at(&self, head: usize, seq: u64, places: &Places) -> Option<usize> {
        let mut below = self.back_from(head, places).into_iter();
        below.find(|at| self.held[*at].seq < seq)
    }

    /// Go on from `head` through the entries without an answer, as the index may have: each follows
    /// the one before it, and none was tried before the head was.
    fn follow(
        &self,
        head: Option<usize>,
        since: u64,
        purged: bool,
        places: &Places,
    ) -> Option<usize> {
        let open = || {
            let open = self.held.iter().enumerate();
            open.filter(|(_, entry)| entry.answer.is_none() && entry.core.is_some())
        };
        let mut head = head.or_else(|| Some(open().find(|(_, it)| it.upload.is_some())?.0))?;
        // The first time the head can have been taken, which is not before what it follows was, nor
        // before any write with a lower number.
        let first = |tried: u64, at: usize| {
            let of = self.of[&self.held[at].key].iter().map(|at| &self.held[*at]);
            // One with an answer was taken, even if what it follows was entered after it.
            let mut taken =
                of.filter(|of| of.seq >= tried || of.seq >= since && of.answer.is_some());
            taken.next().map_or(tried, |of| of.seq.max(tried))
        };
        let number = |at: usize| self.held[at].answer.and_then(|answer| answer.number);
        let lower = (0..self.held.len()).filter(|at| {
            self.held[*at].seq >= since && number(*at).is_some() && number(*at) < number(head)
        });
        let least = lower.map(|at| first(since, at)).max().unwrap_or(since);
        let below = self.back_from(head, places).into_iter().rev();
        let tried = below.fold(least, first);
        for (at, entry) in open().filter(|(_, entry)| entry.seq > tried) {
            let held = &self.held[head];
            let next = |entry: &Entry| {
                let prior = entry.core.as_ref().and_then(|it| it.prior_provenance_hash);
                prior == Some(held.key)
            };
            let revives = entry.checkpoint().is_some()
                || matches!(entry.state, Some((AssetState::Visible, _)));
            // A purge that the index confirmed refuses what would bring the asset back.
            if entry.action() == Some(Action::Create) || purged && revives {
                continue;
            }
            let follows = if entry.checkpoint().is_none() {
                next(entry) || entry.upload.is_some() && entry.upload == held.upload
            } else {
                // A checkpoint is taken only when nothing else goes on from the head.
                let else_next = |(_, other): (usize, &Entry)| {
                    other.seq > entry.seq && other.checkpoint().is_none() && next(other)
                };
                entry.linked && entry.follows(&held.key) && !open().any(else_next)
            };
            if follows && !self.goes_back_to(head, at, places) {
                head = at;
            }
        }
        Some(head)
    }

    /// Where the row is when the store has lost the record of `head`, the last one known. Only a
    /// checkpoint or a purge lets go of a record, so the index has a checkpoint that stands for it: one
    /// it had before, and an older index came back, or one that nothing answered. The row is then at
    /// the last write the index is known to have had on top of the last such checkpoint.
    fn let_go_by(&self, head: usize, places: &Places) -> Option<usize> {
        let Entry {
            key: lost, core, ..
        } = &self.held[head];
        if core.is_some() {
            return None;
        }
        let stands = |at: &usize| {
            let run = self.held[*at].checkpoint();
            run.is_some_and(|run| run.replaced.contains(lost))
        };
        let last = (0..self.held.len()).rev().find(stands)?;
        let mut heads: Vec<usize> = places.heads.iter().copied().collect();
        heads.sort_by_key(|at| self.held[*at].answer.map(|answer| answer.seq));
        let above = heads.into_iter().rev().find(|at| {
            self.held[*at].core.is_some() && self.back_from(*at, places).contains(&last)
        });
        Some(above.unwrap_or(last))
    }

    /// The last checkpoint tried after `head` that nothing answered and the index took all the same: it
    /// stands for a record ledgered before it that the store has lost. No checkpoint the index is known
    /// to have taken stands for that record, and no purge was asked for since it was tried.
    fn taken_unanswered(&self, head: usize, since: u64, places: &Places) -> Option<usize> {
        let ancestry = self.ancestry(head, places);
        let known = self.held.iter().filter(|entry| {
            let is_taken = entry.answer.is_some() || ancestry.contains(&entry.key);
            is_taken || entry.seq < since
        });
        let explained: BTreeSet<&Hash32> = (known.filter_map(Entry::checkpoint))
            .flat_map(|run| &run.replaced)
            .collect();
        let first = since.max(self.held[head].seq);
        let asked = self.elapsed.map_or(0, |(purge, _)| purge);
        (0..self.held.len()).rev().find(|at| {
            let entry = &self.held[*at];
            let Some(run) = entry.checkpoint() else {
                return false;
            };
            let is_told = |key: &Hash32| {
                let tries = asked..entry.seq;
                let lost = self.record(key).filter(|lost| tries.contains(&lost.seq));
                !explained.contains(key) && lost.is_some_and(|lost| lost.core.is_none())
            };
            entry.answer.is_none()
                && entry.seq >= first
                && ancestry.contains(&run.after)
                && !ancestry.contains(&entry.key)
                && run.replaced.iter().any(is_told)
        })
    }

    /// The entry that `at` goes on from: the last one before its answer of the record it names.
    fn before(&self, at: usize, places: &Places) -> Option<usize> {
        let entry = &self.held[at];
        let until = entry.answer.map_or(entry.seq, |answer| answer.seq);
        let named = entry.core.as_ref().and_then(ManifestCore::kept_prior);
        let named = named.and_then(|prior| {
            let of = self.of.get(&prior)?.iter().rev().copied();
            let of = of.filter(|at| self.held[*at].seq < until);
            // The one that made it the head, of those since the row came back. A retry says nothing
            // of its place.
            let back = places.back.iter().rev().find(|back| **back < until);
            let since = |at: &usize| back.is_none_or(|back| self.held[*at].seq >= *back);
            let head = |at: &usize| places.heads.contains(at);
            let known = |at: &usize| self.held[*at].core.is_some() || places.after.contains_key(at);
            // What follows an op has a higher number. An op with one that is not lower was taken again
            // later, or by an index that is gone.
            let number = |at: usize| self.held[at].answer.and_then(|answer| answer.number);
            let later = |of: &usize| number(at).is_some() && number(*of) >= number(at);
            let newest = |mut of: Vec<usize>| {
                of.sort_by_key(|at| (later(at), !head(at), !known(at)));
                of.first().copied()
            };
            newest(of.clone().filter(since).collect()).or_else(|| newest(of.collect()))
        });
        named.or_else(|| places.after.get(&at).copied())
    }

    /// The first entry from `head` down that has a lower number than the one at `at`, which goes on
    /// from it when nothing says what it follows: what an op follows has a lower number.
    fn below(&self, head: usize, at: usize, places: &Places) -> Option<usize> {
        let number = self.held[at].answer.map(|answer| answer.number);
        let mut below = self.back_from(head, places).into_iter();
        below.find(|under| {
            let under = self.held[*under].answer;
            under.is_some_and(|it| Some(it.number) < number)
        })
    }

    /// What the entry at `at` goes on from when all that the head goes back through has a higher number:
    /// the index that had those is gone. It is what another write on the same record went on from, or
    /// else the last head with a lower number.
    ///
    /// Only for an entry whose record is there and names one that the chain lacks. A lost record names
    /// nothing, so it does not show that it left the chain.
    fn elsewhere(&self, at: usize, places: &Places) -> Option<usize> {
        let prior = |at: usize| {
            self.held[at]
                .core
                .as_ref()
                .and_then(ManifestCore::kept_prior)
        };
        let number = |at: usize| self.held[at].answer.and_then(|answer| answer.number);
        let is_lower = |of: &usize| number(*of).is_some() && number(*of) < number(at);
        let beside = (places.after.iter().rev())
            .filter(|(other, _)| prior(at).is_some() && prior(**other) == prior(at))
            .map(|(_, after)| *after)
            .find(is_lower);
        beside.or_else(|| places.heads.iter().rev().copied().find(is_lower))
    }

    /// `from` and every entry it goes back through, newest first.
    fn back_from(&self, from: usize, places: &Places) -> Vec<usize> {
        let mut seen = BTreeSet::new();
        std::iter::successors(Some(from), |at| self.before(*at, places))
            .take_while(|at| seen.insert(*at))
            .collect()
    }

    fn is_trashed(&self, at: usize, places: &Places) -> bool {
        let below = self.back_from(at, places);
        let state = below.into_iter().find_map(|at| self.held[at].state);
        state.is_some_and(|(state, _)| state == AssetState::Tombstoned)
    }

    /// Every record that `from` goes back through or stands for, and itself.
    fn ancestry(&self, from: usize, places: &Places) -> BTreeSet<Hash32> {
        let mut ancestry = BTreeSet::new();
        let mut open: Vec<Hash32> = (self.back_from(from, places).into_iter())
            .map(|at| self.held[at].key)
            .collect();
        while let Some(key) = open.pop() {
            if ancestry.insert(key)
                && let Some(core) = self.record(&key).and_then(|it| it.core.as_ref())
            {
                open.extend(core.predecessors());
            }
        }
        ancestry
    }

    fn goes_back_to(&self, from: usize, to: usize, places: &Places) -> bool {
        let to = self.held[to].key;
        self.held[from].follows(&to) || self.ancestry(from, places).contains(&to)
    }
}

impl<'a> Decided<'a> {
    pub(super) fn head(&self) -> &'a Entry {
        self.below[0]
    }

    /// The newest record of the head's chain that the store has, or else the asset's first.
    pub(super) fn core(&self) -> Option<&'a ManifestCore> {
        let held = self.below.iter().find_map(|entry| entry.core.as_ref());
        held.or_else(|| self.entries.first())
    }

    /// The state of the row, which is `owner`'s, with its retention floor.
    pub(super) fn state(&self, owner: &OwnerId) -> (AssetState, Option<Timestamp>) {
        let set = self.below.iter().find(|entry| entry.state.is_some());
        let state =
            (set.and_then(|entry| entry.state)).map_or(AssetState::Visible, |(state, _)| state);
        if self.purged.is_none() && self.may_be_restored() {
            return (AssetState::Visible, None);
        }
        // A purge the index confirmed found the asset in the trash, whatever is left to say so.
        let is_purged = self.purged.is_some() && set.is_none_or(|entry| !self.keeps(entry.seq));
        if state == AssetState::Visible && !is_purged {
            return (state, None);
        }
        let window = self.window(owner, 0);
        let floor = window.and_then(|window| self.unless_another(owner, window));
        // The purge lets go of the delete's record, and the floor it set is gone with it. The row
        // still needs one, or a late restore would be taken.
        let first = set.filter(|entry| entry.core.is_none());
        let first = first.and_then(|entry| self.entries.record(&entry.key));
        let elapsed = (self.entries.elapsed)
            .filter(|(purge, _)| is_purged || first.is_some_and(|entry| entry.seq < *purge));
        let floor = floor.or(elapsed.and_then(|(_, at)| at));
        (AssetState::Tombstoned, floor)
    }

    /// Whether this row, which is `owner`'s, takes from the photo what `covered` leaves it: it is in the
    /// trash and was live, or is due for purging earlier.
    pub(super) fn takes_from(&self, covered: &Self, owner: &OwnerId) -> bool {
        let (state, until) = self.state(owner);
        let (before, floor) = covered.state(owner);
        let is_earlier = || until.is_some_and(|until| floor.is_none_or(|floor| until < floor));
        state == AssetState::Tombstoned && (before != AssetState::Tombstoned || is_earlier())
    }

    /// Whether a restore may have undone the delete that the state is read from: one that nothing
    /// answered and whose record is lost, in a gap of the chain above the delete. The photo is then
    /// live, because a photo that is wrongly in the trash is purged.
    fn may_be_restored(&self) -> bool {
        let at = self.below.iter().position(|entry| entry.state.is_some());
        self.below[..at.map_or(0, |at| at + 1)]
            .windows(2)
            .any(|pair| {
                let gap = pair[1].seq..pair[0].seq;
                pair[0].core.is_none()
                    && self.entries.held.iter().any(|entry| {
                        entry.core.is_none()
                            && entry.answer.is_none()
                            && gap.contains(&entry.seq)
                            && entry
                                .state
                                .is_some_and(|(state, _)| state == AssetState::Visible)
                            && !self.taken.contains(&entry.key)
                    })
            })
    }

    /// The account that made the asset, as far as the server knows it.
    pub(super) fn made_by(&self) -> Option<&'a UserId> {
        let below = self
            .below
            .iter()
            .rev()
            .find_map(|entry| entry.maker.as_ref());
        below.or_else(|| {
            self.entries
                .held
                .iter()
                .find_map(|entry| entry.maker.as_ref())
        })
    }

    /// The deadline of the trash the row was in at `below[at]`, or `None` where it was live. Each
    /// delete is judged over the one before it, as the index judged it. Where a record between them is
    /// lost, that one may not have been running: the row was restored, or an older index came back.
    /// Then the later end of the two counts.
    fn window(&self, owner: &OwnerId, at: usize) -> Option<Option<Timestamp>> {
        let mut running = None;
        let mut is_linked = true;
        for entry in self.below[at..].iter().rev() {
            is_linked &= entry.core.is_some();
            match entry.state {
                Some((AssetState::Tombstoned, _)) => {
                    let mut until = self.deadline(owner, entry, running);
                    if running.is_some() && !is_linked {
                        until = later(until, self.deadline(owner, entry, None));
                    }
                    is_linked = true;
                    // What the delete signed is lost with its record. A purge asked for since then
                    // shows that its window was over.
                    let lost = until.is_none() && entry.core.is_none();
                    let asked = (self.entries.elapsed).filter(|(purge, _)| *purge > entry.seq);
                    running = Some(until.or(asked.filter(|_| lost).and_then(|(_, at)| at)));
                }
                Some(_) => running = None,
                None => {}
            }
        }
        running
    }

    /// The deadline that the delete at `entry` left, over the one that was `running`.
    ///
    /// The index may have taken any try that has no answer. One that has an answer may be a retry, or
    /// an older index took the delete again under the number it had, and the ledger reads the same. So
    /// the latest end that any try gives counts: the photo may be kept longer than the server said, and
    /// is never purged earlier.
    fn deadline(
        &self,
        owner: &OwnerId,
        entry: &Entry,
        running: Option<Option<Timestamp>>,
    ) -> Option<Timestamp> {
        let of = |entry: &Entry| {
            let signed = entry.state.and_then(|(_, signed)| signed);
            let (Some(terms), Some(at)) = (&entry.terms, entry.at) else {
                return signed;
            };
            let asked = entry.asked.map(|asked| deadline(at, asked));
            terms.deadline(owner, self.made_by(), running, asked, at)
        };
        let tries = self.entries.of[&entry.key].iter();
        (tries.map(|at| of(&self.entries.held[*at]))).fold(of(entry), later)
    }

    /// `floor`, or a later one where a write that the ledger leaves open as well would have left it.
    ///
    /// Of two writes on one head, neither answered, the first is followed, and either may be the one
    /// the index took. The photo must not be purged earlier than the live row's may be.
    fn unless_another(&self, owner: &OwnerId, mut floor: Option<Timestamp>) -> Option<Timestamp> {
        let answered = |entry: &Entry| {
            let of = &self.entries.of[&entry.key];
            of.iter().any(|at| self.entries.held[*at].answer.is_some())
        };
        let open = self
            .below
            .iter()
            .take_while(|entry| !answered(entry))
            .count();
        for at in 1..=open.min(self.below.len() - 1) {
            let head = self.below[at].key;
            let others = self.entries.held.iter().filter(|other| {
                let prior = other
                    .core
                    .as_ref()
                    .and_then(|core| core.prior_provenance_hash);
                prior == Some(head)
                    && other.linked
                    && other.upload.is_none()
                    && other.seq >= self.since
                    && !self.ancestry.contains(&other.key)
                    && !answered(other)
            });
            for other in others {
                let running = self.window(owner, at);
                floor = later(
                    floor,
                    match other.state {
                        Some((AssetState::Tombstoned, _)) => self.deadline(owner, other, running),
                        Some(_) => None,
                        None => running.flatten(),
                    },
                );
            }
        }
        floor
    }

    /// The original and the metadata blob the row names.
    pub(super) fn names(&self) -> NamedBlobs {
        let named = |of: fn(&NamedBlobs) -> &Option<ContentAddress>| {
            (self.below.iter()).find_map(|entry| of(&entry.names).clone())
        };
        // Below a lost record, or one the ledger has no entry of, may be another original, and the next
        // record signs which one it was.
        let mut signed = None;
        let original = self.below.iter().enumerate().find_map(|(at, entry)| {
            let under = self.below.get(at + 1).map(|under| under.key);
            let prior = entry.core.as_ref().and_then(ManifestCore::kept_prior);
            let lost = entry.core.is_none() || prior.is_some() && under != prior;
            signed = entry
                .core
                .as_ref()
                .map(|core| core.ciphertext_hash)
                .or(signed);
            let next = signed.filter(|_| lost).map(|hash| hash.to_hex());
            let next = next.and_then(|hash| ContentAddress::parse(&hash).ok());
            entry.names.original.clone().or(next)
        });
        NamedBlobs {
            original,
            metadata: named(|names| &names.metadata),
        }
    }

    /// Whether the store lacks the metadata blob that the row names.
    pub(super) fn lacks_metadata(&self) -> bool {
        let named = self.names().metadata;
        let mut below = self.below.iter();
        named.is_some() && below.any(|entry| entry.lacks == named)
    }

    /// Whether the ledger holds an entry at `seq` that a purge has not emptied.
    pub(super) fn keeps(&self, seq: u64) -> bool {
        self.purged.is_none_or(|purge| seq > purge)
    }

    /// Whether the index took the record `key`, as far as the ledger says.
    pub(super) fn took(&self, key: &Hash32) -> bool {
        self.taken.contains(key) || self.ancestry.contains(key)
    }

    /// The records the row refers to in its own right, oldest first and the head last: each one the
    /// index is known to have taken, whether or not the head goes back to it, and each one the head
    /// does go back to.
    pub(super) fn roots(&self) -> Vec<&'a Entry> {
        let mut seen = BTreeSet::from([self.head().key]);
        let mut roots: Vec<&Entry> = (self.entries.held.iter())
            .filter(|entry| entry.core.is_some())
            .filter(|entry| self.took(&entry.key))
            .filter(|entry| self.keeps(entry.seq))
            .filter(|entry| seen.insert(entry.key))
            .collect();
        let of_head = &self.entries.of[&self.head().key];
        if of_head
            .iter()
            .any(|at| self.keeps(self.entries.held[*at].seq))
        {
            roots.push(self.head());
        }
        roots
    }

    /// Whether a checkpoint that the index is known to have taken stands for the record `address`.
    pub(super) fn released(&self, address: &ContentAddress) -> bool {
        let stands = |key: &Hash32| {
            let run = self.entries.record(key)?.checkpoint()?;
            let mut replaced = run.replaced.iter();
            Some(replaced.any(|hash| hash.to_hex() == address.as_str()))
        };
        self.taken.iter().any(|key| stands(key) == Some(true))
    }

    /// The records of the head's chain that no directory vouched for at any of their entries.
    pub(super) fn refused(&self) -> Vec<(ContentAddress, Refusal)> {
        let refused = |key: &Hash32| {
            let refusal = self.entries.refusal(key)?;
            Some((self.entries.record(key)?.address.clone(), refusal))
        };
        self.ancestry.iter().filter_map(refused).collect()
    }

    /// The highest of `numbers`, each beside the ledger position of its answer, that the row had
    /// since it last came back.
    pub(super) fn number(&self, numbers: &[(u64, u64)]) -> Option<u64> {
        let since = numbers.iter().filter(|(seq, _)| *seq >= self.since);
        since.map(|(_, number)| *number).max()
    }
}

/// The later of two ends of a window, `None` being never.
fn later(a: Option<Timestamp>, b: Option<Timestamp>) -> Option<Timestamp> {
    a.zip(b).map(|(a, b)| a.max(b))
}

#[cfg(test)]
mod tests;
