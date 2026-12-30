//! The culling pass: one sequence of photos, gone through one at a time, as a value.
//!
//! It follows `CullingPass.swift`, so a pass behaves alike on every client: where the user is, which
//! stacks are open, and the flags as the user last set them. It writes nothing. Each verb changes
//! what the pass shows and returns what a [`Session`](crate::session::Session) must write; the
//! outcome comes back through [`settle`](CullingPass::settle) or [`revert`](CullingPass::revert).
//!
//! - A verdict is a flag or a number of stars. A flag on a collapsed stack is given to every member,
//!   those not loaded here too. Stars are for one photo, so there they are given to the cover.
//! - Any verdict goes on to the next step, and one on several steps to the step after the last of
//!   them. The last step stays.
//! - A failed write puts back the flag last known stored, on the photos no later verdict touched. What
//!   it wrote before it failed is shown, and can be undone.
//! - Undo takes back the newest decision and returns to its photo. It is a decision with a write of
//!   its own, so the pass shows it at once and the flags on disk follow in order.
//! - An open stack has a step per member, from the cover on. Closing it returns to the stack.
//! - The sweep takes the rejects of the pass and nothing outside it.
//! - Another list of photos can take the place of this one. What was decided stays decided, and can
//!   be undone.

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
    /// This many stars, 0 for none.
    Stars(u8),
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
    pub const ALL: [Self; 15] = [
        Self::Pick,
        Self::Neutral,
        Self::Reject,
        Self::Stars(0),
        Self::Stars(1),
        Self::Stars(2),
        Self::Stars(3),
        Self::Stars(4),
        Self::Stars(5),
        Self::Next,
        Self::Previous,
        Self::ExpandStack,
        Self::CollapseStack,
        Self::Undo,
        Self::Sweep,
    ];

    /// What a verdict gives. `None` for a verb that is no verdict.
    #[must_use]
    pub const fn give(self) -> Option<Give> {
        match self {
            Self::Pick => Some(Give::Flag(CullFlag::Pick)),
            Self::Neutral => Some(Give::Flag(CullFlag::Neutral)),
            Self::Reject => Some(Give::Flag(CullFlag::Reject)),
            Self::Stars(stars) => Some(Give::Stars(stars)),
            _ => None,
        }
    }
}

/// What a verdict gives a photo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Give {
    /// A flag.
    Flag(CullFlag),
    /// Stars, 0 for none.
    Stars(u8),
}

impl From<CullFlag> for Give {
    fn from(flag: CullFlag) -> Self {
        Self::Flag(flag)
    }
}

/// What a photo was given: its flag and its stars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Grade {
    /// The flag.
    pub flag: CullFlag,
    /// The stars, 0 for a photo without any.
    pub stars: u8,
}

impl Grade {
    /// This, after `give`.
    #[must_use]
    pub const fn with(self, give: Give) -> Self {
        match give {
            Give::Flag(flag) => Self { flag, ..self },
            Give::Stars(stars) => Self { stars, ..self },
        }
    }
}

/// One photo of the pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Photo {
    /// The asset.
    pub asset_id: Uuid,
    /// The flag and the stars it shows.
    pub grade: Grade,
    /// Its stack.
    pub stack: Option<StackPlace>,
}

impl From<&Entry> for Photo {
    fn from(entry: &Entry) -> Self {
        Self {
            asset_id: entry.asset_id,
            grade: Grade {
                flag: entry.flag,
                stars: entry.rating.unwrap_or_default(),
            },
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
        GroupCullState::derive(self.members.iter().map(|member| member.grade.flag))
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
    /// What it gives.
    pub give: Give,
    /// The stacks to flag whole. A target that is in none of them is one photo.
    pub stacks: Vec<Uuid>,
    /// The photos of the pass it is about.
    pub targets: Vec<Uuid>,
}

/// A decision taken back, as it must be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undo {
    /// The serial of the undo itself.
    pub serial: u64,
    /// The serial of the verdict it takes back.
    pub of: u64,
    /// The photo the verdict was given on, the first of several.
    pub at: Uuid,
    /// The photos of the pass it changes.
    pub targets: Vec<Uuid>,
}

/// What a photo has on disk after a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stored {
    /// The photo.
    pub asset_id: Uuid,
    /// What it had before.
    pub before: Grade,
    /// What it has now.
    pub now: Grade,
}

impl Stored {
    /// Whether the write changed it.
    #[must_use]
    pub fn is_changed(&self) -> bool {
        self.before != self.now
    }
}

/// A grade, and the decision that set it. Serial 0 is what a photo arrived with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mark {
    serial: u64,
    grade: Grade,
}

/// A verdict that can be taken back.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Decision {
    stacks: Vec<Uuid>,
    /// The photo it was given on, the first of several.
    at: Uuid,
    /// What each photo it changed showed before.
    before: BTreeMap<Uuid, Grade>,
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
    /// What each photo is known to have on disk: what a failed write puts back.
    stored: HashMap<Uuid, Mark>,
    /// The newest flag given to each collapsed stack, and by which decision, for a member whose page
    /// arrives after it.
    stack_shown: HashMap<Uuid, (u64, CullFlag)>,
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

    /// Where the current step is among the steps.
    #[must_use]
    pub fn index(&self) -> usize {
        self.index
    }

    /// The photo that the step at `at` shows.
    #[must_use]
    pub fn photo(&self, at: usize) -> Option<&Photo> {
        self.steps.get(at).map(|step| self.photo_at(*step))
    }

    /// The flag the current step shows.
    #[must_use]
    pub fn current_flag(&self) -> Option<StepFlag> {
        self.flag_at(self.index)
    }

    /// The flag that the step at `at` shows.
    #[must_use]
    pub fn flag_at(&self, at: usize) -> Option<StepFlag> {
        let step = *self.steps.get(at)?;
        let group = &self.groups[step.group];
        Some(if step.member.is_none() && group.is_stack() {
            StepFlag::Stack {
                state: group.state(),
                members: group.members.len(),
            }
        } else {
            StepFlag::Photo(self.photo_at(step).grade.flag)
        })
    }

    /// The current step counted from 1, and how many there are.
    #[must_use]
    pub fn position(&self) -> (usize, usize) {
        let at = if self.is_empty() { 0 } else { self.index + 1 };
        (at, self.steps.len())
    }

    /// What the pass shows on `asset_id`: of a photo that is not in its list, what was decided since
    /// it began.
    #[must_use]
    pub fn grade_of(&self, asset_id: Uuid) -> Option<Grade> {
        let shown = self.shown.get(&asset_id).map(|mark| mark.grade);
        shown.or_else(|| {
            let group = &self.groups[*self.group_of.get(&asset_id)?];
            let member = group.members.iter().find(|m| m.asset_id == asset_id);
            member.map(|member| member.grade)
        })
    }

    /// Whether what is shown on `asset_id` is on disk, and not only on its way there.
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
            Verb::Pick | Verb::Neutral | Verb::Reject | Verb::Stars(_) => true,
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
                photo.grade = mark.grade;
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

    /// Go through `photos` instead. What was decided is shown on them too, and can still be undone.
    /// The user stays on the current photo if it is among them, and otherwise begins at the first.
    pub fn relist(&mut self, photos: impl IntoIterator<Item = Photo>) {
        let anchor = self.current_photo().map(|photo| photo.asset_id);
        self.groups.clear();
        self.steps.clear();
        self.group_of.clear();
        self.stack_at.clear();
        self.index = 0;
        self.append(photos);
        if let Some(anchor) = anchor {
            self.go_to(anchor);
        }
    }

    /// Drop photos that left the pass, swept to the trash for one. A decision on none but them can no
    /// longer be undone, and the undo of another leads to a photo that is left.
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
        let place = |id: &Uuid| self.group_of.get(id).copied().unwrap_or(usize::MAX);
        // Also what is being undone: an undo that fails can be asked for again.
        let undoing = self.undoing.values_mut().map(|(_, decision)| decision);
        for decision in self.history.values_mut().chain(undoing) {
            decision.before.retain(|id, _| !gone.contains(id));
            if gone.contains(&decision.at) {
                // To the first that is left, so that an undo leads to a photo it changes.
                let left = decision.before.keys().min_by_key(|id| place(id));
                decision.at = left.copied().unwrap_or(decision.at);
            }
        }
        self.history
            .retain(|_, decision| !decision.before.is_empty());
        self.rebuild(anchor);
    }

    // ── Verbs ────────────────────────────────────────────────────────────────

    /// Give the current step a flag or stars, and go on. Returns what to write, or `None` for an empty
    /// pass.
    #[must_use = "the verdict is only shown until it is written"]
    pub fn verdict(&mut self, give: impl Into<Give>) -> Option<Verdict> {
        self.verdict_on(&[self.index], give)
    }

    /// Give each of `steps` a flag or stars, as one decision, and go on from the last of them. Returns
    /// what to write, or `None` when none of them is there.
    #[must_use = "the verdict is only shown until it is written"]
    pub fn verdict_on(&mut self, steps: &[usize], give: impl Into<Give>) -> Option<Verdict> {
        let give = give.into();
        let steps = self.those_there(steps);
        let (first, last) = (*steps.first()?, *steps.last()?);
        let at = self.photo(first)?.asset_id;
        let (stacks, before) = self.reached(&steps, give);
        let verdict = Verdict {
            serial: self.next_serial(),
            give,
            stacks,
            targets: before.iter().map(|(id, _)| *id).collect(),
        };
        let serial = verdict.serial;
        for (id, was) in &before {
            self.stored.entry(*id).or_insert(Mark {
                serial: 0,
                grade: *was,
            });
            let grade = was.with(give);
            self.show(*id, Mark { serial, grade });
        }
        if let Give::Flag(flag) = give {
            let whole = verdict.stacks.iter().map(|id| (*id, (serial, flag)));
            self.stack_shown.extend(whole);
        }
        let decision = Decision {
            stacks: verdict.stacks.clone(),
            at,
            before: before.into_iter().collect(),
        };
        self.history.insert(serial, decision);
        self.index = last;
        self.go_next();
        Some(verdict)
    }

    /// How many photos [`verdict_on`](Self::verdict_on) would change, for a client that asks before it
    /// changes many.
    #[must_use]
    pub fn would_change(&self, steps: &[usize], give: impl Into<Give>) -> usize {
        let give = give.into();
        let (_, reached) = self.reached(&self.those_there(steps), give);
        let changed = reached.iter().filter(|(_, was)| was.with(give) != *was);
        changed.count()
    }

    /// Take back the newest decision and return to its photo. Returns what to write, or `None` when
    /// there is nothing to undo.
    #[must_use = "the undo is only shown until it is written"]
    pub fn undo(&mut self) -> Option<Undo> {
        let (of, decision) = self.history.pop_last()?;
        let serial = self.next_serial();
        // Every later decision was taken back before this one, so nothing shown here is newer.
        for (id, grade) in &decision.before {
            let grade = *grade;
            self.show(*id, Mark { serial, grade });
        }
        self.forget_stack_verdicts(&decision.stacks, of);
        self.go_to(decision.at);
        let undo = Undo {
            serial,
            of,
            at: decision.at,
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

    /// [`settle`](Self::settle) of a write that left the photos `refused` out. An undo can be asked for
    /// again while one of them has not got its earlier grade.
    pub fn settle_without(&mut self, serial: u64, stored: &[Stored], refused: &[Uuid]) {
        let undone = self.undoing.get(&serial).cloned();
        self.settle(serial, stored);
        let Some((of, decision)) = undone else {
            return;
        };
        let is_owed = |photo: &Stored| {
            let before = decision.before.get(&photo.asset_id);
            refused.contains(&photo.asset_id) && before.is_some_and(|before| *before != photo.now)
        };
        if stored.iter().any(is_owed) {
            self.history.insert(of, decision);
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
        if !is_undo && stored.iter().any(Stored::is_changed) {
            self.settle(serial, stored);
            return;
        }
        self.pending.remove(&serial);
        for photo in stored {
            self.learn(serial, photo);
        }
        if let Some(decision) = self.history.remove(&serial) {
            self.forget_stack_verdicts(&decision.stacks, serial);
        }
        // Never written, so there is nothing an undo of it could be asked to take back again.
        self.undoing.retain(|_, (of, _)| *of != serial);
        if let Some((of, decision)) = self.undoing.remove(&serial) {
            let is_back = |photo: &Stored| {
                let before = decision.before.get(&photo.asset_id);
                before.is_none_or(|before| *before == photo.now)
            };
            // Empty when all of its photos were swept meanwhile.
            let is_left = !decision.before.is_empty();
            if is_left && (stored.is_empty() || !stored.iter().all(is_back)) {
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

    /// Go to the step at `at`. False when there is none.
    pub fn go_to_step(&mut self, at: usize) -> bool {
        let is_there = at < self.steps.len();
        if is_there {
            self.index = at;
        }
        is_there
    }

    /// Go to the step that shows `asset_id`, or the collapsed stack it is in. False when neither is
    /// here.
    pub fn go_to(&mut self, asset_id: Uuid) -> bool {
        let Some(group) = self.group_of.get(&asset_id).copied() else {
            return false;
        };
        let found = self.steps.iter().position(|step| {
            step.group == group
                && step
                    .member
                    .is_none_or(|m| self.groups[group].members[m].asset_id == asset_id)
        });
        self.index = found.unwrap_or(self.index);
        found.is_some()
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
            .filter(|member| member.grade.flag == CullFlag::Reject)
            .map(|member| member.asset_id)
    }

    /// Those of `steps` that there are, in order and once each.
    fn those_there(&self, steps: &[usize]) -> Vec<usize> {
        let steps = steps.iter().copied().filter(|at| *at < self.steps.len());
        steps.collect::<BTreeSet<_>>().into_iter().collect()
    }

    /// What `give` reaches at `steps`: the stacks it takes whole, and the photos with what they show.
    fn reached(&self, steps: &[usize], give: Give) -> (Vec<Uuid>, Vec<(Uuid, Grade)>) {
        let (mut stacks, mut photos) = (Vec::new(), Vec::new());
        for at in steps {
            let step = self.steps[*at];
            let group = &self.groups[step.group];
            let members = match (step.member, give) {
                (Some(member), _) => &group.members[member..=member],
                (None, Give::Stars(_)) => &group.members[..1],
                (None, Give::Flag(_)) => {
                    stacks.extend(group.stack_id);
                    &group.members[..]
                }
            };
            photos.extend(members.iter().map(|m| (m.asset_id, m.grade)));
        }
        (stacks, photos)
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
            grade: photo.now,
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
                member.grade = mark.grade;
            }
        }
    }

    /// Give an arriving member the flag its stack got, when that is newer than any verdict of its own.
    fn adopt_stack_verdict(&mut self, photo: &Photo) {
        let id = photo.asset_id;
        let stack_id = photo.stack.map(|place| place.stack_id);
        let Some((serial, flag)) = stack_id.and_then(|id| self.stack_shown.get(&id).copied())
        else {
            return;
        };
        let own = self.shown.get(&id).copied();
        if own.is_some_and(|own| own.serial >= serial) {
            return;
        }
        let was = own.map_or(photo.grade, |own| own.grade);
        self.stored.entry(id).or_insert(Mark {
            serial: 0,
            grade: photo.grade,
        });
        if let Some(decision) = self.history.get_mut(&serial) {
            decision.before.entry(id).or_insert(was);
        }
        let grade = Grade { flag, ..was };
        self.shown.insert(id, Mark { serial, grade });
    }

    fn forget_stack_verdicts(&mut self, stacks: &[Uuid], serial: u64) {
        for id in stacks {
            if self
                .stack_shown
                .get(id)
                .is_some_and(|(of, _)| *of == serial)
            {
                self.stack_shown.remove(id);
            }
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
