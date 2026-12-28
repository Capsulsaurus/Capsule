//! The culling pass: one sequence of photos, gone through one at a time, as a value.
//!
//! It follows `CullingPass.swift`, so a pass behaves alike on every client: where the user is, which
//! stacks are open, and the flags as the user last set them. It writes nothing. Each verb changes
//! what the pass shows and returns what a [`Session`](crate::session::Session) must write; the
//! outcome comes back through [`settle`](CullingPass::settle) or [`revert`](CullingPass::revert).
//!
//! - A verdict on a collapsed stack flags every member, those not loaded here too, and any verdict
//!   goes on to the next step. The last step stays.
//! - A failed write puts back the flag last known stored, on the photos no later verdict touched. What
//!   it wrote before it failed is shown, and can be undone.
//! - Undo takes back the newest decision and returns to its photo. It is a decision with a write of
//!   its own, so the pass shows it at once and the flags on disk follow in order.
//! - An open stack has a step per member, from the cover on. Closing it returns to the stack.
//! - The sweep takes the rejects of the pass and nothing outside it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use capsule_core::culling::GroupCullState;
use capsule_core::sidecar::{CullFlag, StackRole};
use uuid::Uuid;

use crate::catalogue::{Entry, StackPlace};

/// Everything a pass can be asked to do, named once for the keys, the buttons and the menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verb {
    /// Keep it.
    Pick,
    /// Clear the flag.
    Neutral,
    /// Out with it.
    Reject,
    /// On to the next step.
    Next,
    /// Back to the previous step.
    Previous,
    /// Go through a stack member by member.
    ExpandStack,
    /// Take the stack as one again.
    CollapseStack,
    /// Take back the newest decision.
    Undo,
    /// Move the rejects to the trash.
    Sweep,
}

impl Verb {
    /// Every verb.
    pub const ALL: [Self; 9] = [
        Self::Pick,
        Self::Neutral,
        Self::Reject,
        Self::Next,
        Self::Previous,
        Self::ExpandStack,
        Self::CollapseStack,
        Self::Undo,
        Self::Sweep,
    ];

    /// The flag a verdict writes. `None` for a verb that is no verdict.
    #[must_use]
    pub const fn flag(self) -> Option<CullFlag> {
        match self {
            Self::Pick => Some(CullFlag::Pick),
            Self::Neutral => Some(CullFlag::Neutral),
            Self::Reject => Some(CullFlag::Reject),
            _ => None,
        }
    }
}

/// One photo of the pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Photo {
    /// The asset.
    pub asset_id: Uuid,
    /// The flag it shows.
    pub flag: CullFlag,
    /// Its stack.
    pub stack: Option<StackPlace>,
}

impl From<&Entry> for Photo {
    fn from(entry: &Entry) -> Self {
        Self {
            asset_id: entry.asset_id,
            flag: entry.flag,
            stack: entry.stack,
        }
    }
}

impl Photo {
    /// The order in a stack: the cover, then by member index.
    fn order(&self) -> (bool, u32) {
        self.stack.map_or((true, u32::MAX), |place| {
            let cover = place.role == StackRole::Primary;
            (!cover, place.member_index.unwrap_or(u32::MAX))
        })
    }
}

/// One unit of the pass: a photo on its own, or a stack shown by its cover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// The stack its members share.
    pub stack_id: Option<Uuid>,
    /// Never empty. The cover first, then by member index, then as they arrived.
    pub members: Vec<Photo>,
    /// Whether the members are gone through one by one.
    pub expanded: bool,
}

impl Group {
    /// A stack with more than one member here, the only kind with anything to expand.
    #[must_use]
    pub fn is_stack(&self) -> bool {
        self.stack_id.is_some() && self.members.len() > 1
    }

    /// What stands for the group.
    #[must_use]
    pub fn cover(&self) -> &Photo {
        &self.members[0]
    }

    /// The state its members' flags give it. A stack stores no flag.
    #[must_use]
    pub fn state(&self) -> GroupCullState {
        GroupCullState::derive(self.members.iter().map(|member| member.flag))
            .unwrap_or(GroupCullState::Mixed)
    }
}

/// One position of the pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    /// The group.
    pub group: usize,
    /// The member of an expanded stack, or `None` for the group as a whole.
    pub member: Option<usize>,
}

/// The flag a step shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepFlag {
    /// Of one photo.
    Photo(CullFlag),
    /// Of a collapsed stack.
    Stack {
        /// What its members come to.
        state: GroupCullState,
        /// How many there are here.
        members: usize,
    },
}

/// A decision, as it must be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// Orders the decisions of one pass. The outcome of the write carries it back.
    pub serial: u64,
    /// The flag.
    pub flag: CullFlag,
    /// The stack to flag whole, or `None` for one photo.
    pub stack_id: Option<Uuid>,
    /// The photos of the pass it flagged.
    pub targets: Vec<Uuid>,
}

/// A decision taken back, as it must be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undo {
    /// The serial of the undo itself.
    pub serial: u64,
    /// The serial of the verdict it takes back.
    pub of: u64,
    /// The photos of the pass it changes.
    pub targets: Vec<Uuid>,
}

/// The flag of a photo on disk after a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stored {
    /// The photo.
    pub asset_id: Uuid,
    /// Its flag before.
    pub before: CullFlag,
    /// Its flag now.
    pub flag: CullFlag,
}

/// A flag, and the decision that set it. Serial 0 is the flag a photo arrived with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mark {
    serial: u64,
    flag: CullFlag,
}

/// A verdict that can be taken back.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Decision {
    stack_id: Option<Uuid>,
    /// Where the user was.
    at: Uuid,
    /// The flag each photo it changed showed before.
    before: BTreeMap<Uuid, CullFlag>,
}

/// The pass.
#[derive(Debug, Clone, Default)]
pub struct CullingPass {
    groups: Vec<Group>,
    steps: Vec<Step>,
    /// The current step. Valid unless the pass is empty.
    index: usize,
    /// Where each photo is.
    group_of: HashMap<Uuid, usize>,
    /// Where each stack is.
    stack_at: HashMap<Uuid, usize>,
    /// The serial given last.
    serial: u64,
    /// The newest decision on each photo, written or not. It wins over a page read before the write.
    shown: HashMap<Uuid, Mark>,
    /// The flag each photo is known to have on disk: what a failed write puts back.
    stored: HashMap<Uuid, Mark>,
    /// The newest verdict on each collapsed stack, for a member whose page arrives after it.
    stack_shown: HashMap<Uuid, Mark>,
    /// What can be undone, by serial.
    history: BTreeMap<u64, Decision>,
    /// What is being undone, by the serial of the undo, with that of the verdict.
    undoing: BTreeMap<u64, (u64, Decision)>,
    /// The decisions whose write has no outcome yet.
    pending: BTreeSet<u64>,
}

impl CullingPass {
    /// A pass over `photos`, in this order.
    #[must_use]
    pub fn new(photos: impl IntoIterator<Item = Photo>) -> Self {
        let mut pass = Self::default();
        pass.append(photos);
        pass
    }

    // ── Reading ──────────────────────────────────────────────────────────────

    /// Whether there is nothing to go through.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// The groups, in order.
    #[must_use]
    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    /// The steps, in order.
    #[must_use]
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// The current step.
    #[must_use]
    pub fn current(&self) -> Option<Step> {
        self.steps.get(self.index).copied()
    }

    /// The photo the current step shows.
    #[must_use]
    pub fn current_photo(&self) -> Option<&Photo> {
        self.current().map(|step| self.photo_at(step))
    }

    /// The photo `count` steps on, for a client that reads pictures ahead.
    #[must_use]
    pub fn photo_ahead(&self, count: usize) -> Option<&Photo> {
        let step = self.steps.get(self.index.checked_add(count)?)?;
        Some(self.photo_at(*step))
    }

    /// The flag the current step shows.
    #[must_use]
    pub fn current_flag(&self) -> Option<StepFlag> {
        let step = self.current()?;
        let group = &self.groups[step.group];
        Some(if step.member.is_none() && group.is_stack() {
            StepFlag::Stack {
                state: group.state(),
                members: group.members.len(),
            }
        } else {
            StepFlag::Photo(self.photo_at(step).flag)
        })
    }

    /// The current step counted from 1, and how many there are.
    #[must_use]
    pub fn position(&self) -> (usize, usize) {
        let at = if self.is_empty() { 0 } else { self.index + 1 };
        (at, self.steps.len())
    }

    /// The flag the pass shows on `asset_id`.
    #[must_use]
    pub fn flag_of(&self, asset_id: Uuid) -> Option<CullFlag> {
        let group = &self.groups[*self.group_of.get(&asset_id)?];
        let member = group.members.iter().find(|m| m.asset_id == asset_id);
        member.map(|member| member.flag)
    }

    /// Whether the flag shown on `asset_id` is on disk, and not only on its way there.
    #[must_use]
    pub fn is_saved(&self, asset_id: Uuid) -> bool {
        self.shown
            .get(&asset_id)
            .is_none_or(|mark| !self.pending.contains(&mark.serial))
    }

    /// How many decisions wait for the outcome of their write.
    #[must_use]
    pub fn unsaved(&self) -> usize {
        self.pending.len()
    }

    /// Every reject of the pass, in order.
    #[must_use]
    pub fn sweep_candidates(&self) -> Vec<Uuid> {
        self.rejects().collect()
    }

    /// Whether `verb` would do anything here.
    #[must_use]
    pub fn accepts(&self, verb: Verb) -> bool {
        if verb == Verb::Undo {
            return !self.history.is_empty();
        }
        let Some(step) = self.current() else {
            return false;
        };
        match verb {
            Verb::Pick | Verb::Neutral | Verb::Reject => true,
            Verb::Next => self.index + 1 < self.steps.len(),
            Verb::Previous => self.index > 0,
            Verb::ExpandStack => step.member.is_none() && self.groups[step.group].is_stack(),
            Verb::CollapseStack => step.member.is_some(),
            Verb::Undo => !self.history.is_empty(),
            Verb::Sweep => self.rejects().next().is_some(),
        }
    }

    // ── Building ─────────────────────────────────────────────────────────────

    /// Add photos at the end. A member of a stack that is here joins it, wherever its page comes, and
    /// a photo that is here already is left as it is. One that was given a flag before its page
    /// arrived, through its stack, shows that flag.
    pub fn append(&mut self, photos: impl IntoIterator<Item = Photo>) {
        let anchor = self.current_photo().map(|photo| photo.asset_id);
        for mut photo in photos {
            if self.group_of.contains_key(&photo.asset_id) {
                continue;
            }
            self.adopt_stack_verdict(&photo);
            if let Some(mark) = self.shown.get(&photo.asset_id) {
                photo.flag = mark.flag;
            }
            let stack_id = photo.stack.map(|place| place.stack_id);
            let held = stack_id.and_then(|id| self.stack_at.get(&id).copied());
            let at = held.unwrap_or(self.groups.len());
            self.group_of.insert(photo.asset_id, at);
            if held.is_some() {
                let members = &mut self.groups[at].members;
                // After its equals, so that ties stay in the order they arrived in.
                let slot = members.partition_point(|m| m.order() <= photo.order());
                members.insert(slot, photo);
            } else {
                if let Some(id) = stack_id {
                    self.stack_at.insert(id, at);
                }
                self.groups.push(Group {
                    stack_id,
                    members: vec![photo],
                    expanded: false,
                });
            }
        }
        self.rebuild(anchor);
    }

    /// Drop photos that left the pass, swept to the trash for one. A decision on none but them can no
    /// longer be undone.
    pub fn remove(&mut self, ids: &[Uuid]) {
        let gone: HashSet<Uuid> = ids.iter().copied().collect();
        if gone.is_empty() {
            return;
        }
        let anchor = self.current_photo().map(|photo| photo.asset_id);
        for group in &mut self.groups {
            group.members.retain(|m| !gone.contains(&m.asset_id));
        }
        self.groups.retain(|group| !group.members.is_empty());
        self.group_of.clear();
        self.stack_at.clear();
        for (at, group) in self.groups.iter().enumerate() {
            self.stack_at.extend(group.stack_id.map(|id| (id, at)));
            let members = group.members.iter();
            self.group_of.extend(members.map(|m| (m.asset_id, at)));
        }
        self.history.retain(|_, decision| {
            decision.before.retain(|id, _| !gone.contains(id));
            !decision.before.is_empty()
        });
        self.rebuild(anchor);
    }

    // ── Verbs ────────────────────────────────────────────────────────────────

    /// Give the current step a flag and go on. Returns what to write, or `None` for an empty pass.
    #[must_use = "the verdict is only shown until it is written"]
    pub fn verdict(&mut self, flag: CullFlag) -> Option<Verdict> {
        let step = self.current()?;
        let at = self.photo_at(step).asset_id;
        let group = &self.groups[step.group];
        let flagged = match step.member {
            Some(member) => &group.members[member..=member],
            None => &group.members[..],
        };
        let before: BTreeMap<Uuid, CullFlag> =
            flagged.iter().map(|m| (m.asset_id, m.flag)).collect();
        let stack_id = group.stack_id.filter(|_| step.member.is_none());
        let targets = flagged.iter().map(|m| m.asset_id).collect();
        let verdict = Verdict {
            serial: self.next_serial(),
            flag,
            stack_id,
            targets,
        };
        let mark = Mark {
            serial: verdict.serial,
            flag,
        };
        for (id, was) in &before {
            self.stored.entry(*id).or_insert(Mark {
                serial: 0,
                flag: *was,
            });
            self.show(*id, mark);
        }
        if let Some(stack_id) = verdict.stack_id {
            self.stack_shown.insert(stack_id, mark);
        }
        let decision = Decision {
            stack_id: verdict.stack_id,
            at,
            before,
        };
        self.history.insert(verdict.serial, decision);
        self.go_next();
        Some(verdict)
    }

    /// Take back the newest decision and return to its photo. Returns what to write, or `None` when
    /// there is nothing to undo.
    #[must_use = "the undo is only shown until it is written"]
    pub fn undo(&mut self) -> Option<Undo> {
        let (of, decision) = self.history.pop_last()?;
        let serial = self.next_serial();
        // Every later decision was taken back before this one, so none of these flags is newer.
        for (id, flag) in &decision.before {
            let flag = *flag;
            self.show(*id, Mark { serial, flag });
        }
        self.forget_stack_verdict(decision.stack_id, of);
        self.go_to(decision.at);
        let undo = Undo {
            serial,
            of,
            targets: decision.before.keys().copied().collect(),
        };
        self.undoing.insert(serial, (of, decision));
        Some(undo)
    }

    /// Take over the outcome of the write of `serial`: `stored` is what is on disk now, of every
    /// photo it was about, loaded here or not. A photo with a later decision goes on showing that.
    pub fn settle(&mut self, serial: u64, stored: &[Stored]) {
        self.pending.remove(&serial);
        self.undoing.remove(&serial);
        for photo in stored {
            let mark = self.learn(serial, photo);
            let id = photo.asset_id;
            if self.shown.get(&id).is_none_or(|held| held.serial <= serial) {
                self.show(id, mark);
            }
            // Also of a verdict whose undo is on its way, and may fail.
            let undoing = self.undoing.values_mut();
            let undoing = undoing.filter(|(of, _)| *of == serial).map(|(_, d)| d);
            for decision in self.history.get_mut(&serial).into_iter().chain(undoing) {
                decision.before.insert(id, photo.before);
            }
        }
    }

    /// Take back what the pass shows of `serial`, because its write failed: each photo without a
    /// later decision shows the flag last known stored. The user stays where they are.
    ///
    /// `stored` is what is on disk now, as for [`settle`](Self::settle), or empty when nothing was
    /// written. A verdict that changed some photos before it failed can be undone. An undo that
    /// failed can be asked for again, unless each photo has its earlier flag.
    pub fn revert(&mut self, serial: u64, stored: &[Stored]) {
        let is_undo = self.undoing.contains_key(&serial);
        if !is_undo && stored.iter().any(|photo| photo.before != photo.flag) {
            self.settle(serial, stored);
            return;
        }
        self.pending.remove(&serial);
        for photo in stored {
            self.learn(serial, photo);
        }
        if let Some(decision) = self.history.remove(&serial) {
            self.forget_stack_verdict(decision.stack_id, serial);
        }
        // Never written, so there is nothing an undo of it could be asked to take back again.
        self.undoing.retain(|_, (of, _)| *of != serial);
        if let Some((of, decision)) = self.undoing.remove(&serial) {
            let is_back = |photo: &Stored| {
                let before = decision.before.get(&photo.asset_id);
                before.is_none_or(|before| *before == photo.flag)
            };
            if stored.is_empty() || !stored.iter().all(is_back) {
                self.history.insert(of, decision);
            }
        }
        let showing: Vec<Uuid> = self
            .shown
            .iter()
            .filter(|(_, mark)| mark.serial == serial)
            .map(|(id, _)| *id)
            .collect();
        for id in showing {
            if let Some(stored) = self.stored.get(&id).copied() {
                self.show(id, stored);
            }
        }
    }

    /// [`revert`](Self::revert) every decision without an outcome, newest first: nothing will write
    /// them any more.
    pub fn revert_unsaved(&mut self) {
        while let Some(serial) = self.pending.last().copied() {
            self.revert(serial, &[]);
        }
    }

    /// Go to the next step. False at the end.
    pub fn go_next(&mut self) -> bool {
        let can = self.accepts(Verb::Next);
        self.index += usize::from(can);
        can
    }

    /// Go to the previous step. False at the start.
    pub fn go_previous(&mut self) -> bool {
        let can = self.accepts(Verb::Previous);
        self.index -= usize::from(can);
        can
    }

    /// Open the collapsed stack here, at its cover. False where there is none.
    pub fn expand_stack(&mut self) -> bool {
        self.open_stack(Verb::ExpandStack, true)
    }

    /// Close the open stack here, and return to it. False where there is none.
    pub fn collapse_stack(&mut self) -> bool {
        self.open_stack(Verb::CollapseStack, false)
    }

    // ── Internals ────────────────────────────────────────────────────────────

    fn photo_at(&self, step: Step) -> &Photo {
        let group = &self.groups[step.group];
        step.member
            .map_or_else(|| group.cover(), |member| &group.members[member])
    }

    fn rejects(&self) -> impl Iterator<Item = Uuid> {
        let members = self.groups.iter().flat_map(|group| &group.members);
        members
            .filter(|member| member.flag == CullFlag::Reject)
            .map(|member| member.asset_id)
    }

    fn next_serial(&mut self) -> u64 {
        self.serial += 1;
        self.pending.insert(self.serial);
        self.serial
    }

    /// Remember what is on disk of a photo since the write of `serial`.
    fn learn(&mut self, serial: u64, photo: &Stored) -> Mark {
        let mark = Mark {
            serial,
            flag: photo.flag,
        };
        let held = self.stored.get(&photo.asset_id);
        if held.is_none_or(|held| held.serial < serial) {
            self.stored.insert(photo.asset_id, mark);
        }
        mark
    }

    /// Show `mark` on the photo, here now or when its page arrives.
    fn show(&mut self, asset_id: Uuid, mark: Mark) {
        self.shown.insert(asset_id, mark);
        if let Some(at) = self.group_of.get(&asset_id) {
            let mut members = self.groups[*at].members.iter_mut();
            if let Some(member) = members.find(|m| m.asset_id == asset_id) {
                member.flag = mark.flag;
            }
        }
    }

    /// Give an arriving member the verdict its stack got, when that is newer than any of its own.
    fn adopt_stack_verdict(&mut self, photo: &Photo) {
        let id = photo.asset_id;
        let stack_id = photo.stack.map(|place| place.stack_id);
        let Some(mark) = stack_id.and_then(|id| self.stack_shown.get(&id).copied()) else {
            return;
        };
        if self
            .shown
            .get(&id)
            .is_some_and(|own| own.serial >= mark.serial)
        {
            return;
        }
        self.stored.entry(id).or_insert(Mark {
            serial: 0,
            flag: photo.flag,
        });
        if let Some(decision) = self.history.get_mut(&mark.serial) {
            decision.before.entry(id).or_insert(photo.flag);
        }
        self.shown.insert(id, mark);
    }

    fn forget_stack_verdict(&mut self, stack_id: Option<Uuid>, serial: u64) {
        if let Some(id) = stack_id
            && self
                .stack_shown
                .get(&id)
                .is_some_and(|m| m.serial == serial)
        {
            self.stack_shown.remove(&id);
        }
    }

    fn open_stack(&mut self, verb: Verb, expanded: bool) -> bool {
        let Some(step) = self.current().filter(|_| self.accepts(verb)) else {
            return false;
        };
        self.groups[step.group].expanded = expanded;
        self.rebuild(None);
        let landing = Step {
            group: step.group,
            member: expanded.then_some(0),
        };
        if let Some(at) = self.steps.iter().position(|step| *step == landing) {
            self.index = at;
        }
        true
    }

    /// Go to the step that shows `asset_id`, or the collapsed stack it is in.
    fn go_to(&mut self, asset_id: Uuid) {
        let Some(group) = self.group_of.get(&asset_id).copied() else {
            return;
        };
        let found = self.steps.iter().position(|step| {
            step.group == group
                && step
                    .member
                    .is_none_or(|m| self.groups[group].members[m].asset_id == asset_id)
        });
        self.index = found.unwrap_or(self.index);
    }

    /// Recompute the steps. The user stays on the photo `anchor` when it is still a step, and
    /// otherwise on the step that took its place.
    fn rebuild(&mut self, anchor: Option<Uuid>) {
        self.steps.clear();
        for (group, held) in self.groups.iter().enumerate() {
            if held.expanded && held.is_stack() {
                let members = (0..held.members.len()).map(Some);
                self.steps
                    .extend(members.map(|member| Step { group, member }));
            } else {
                self.steps.push(Step {
                    group,
                    member: None,
                });
            }
        }
        self.index = self.index.min(self.steps.len().saturating_sub(1));
        if let Some(anchor) = anchor {
            self.go_to(anchor);
        }
    }
}

#[cfg(test)]
mod tests;
