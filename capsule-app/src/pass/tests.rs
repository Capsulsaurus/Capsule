//! The rules of the pass, as values. The first part is `CullingPassTests.swift`, case by case.

use std::collections::BTreeSet;

use super::*;

const STACK: Uuid = Uuid::from_u128(0x0192_f0c0_9999_7000_8000_0000_0000_0009);

const fn id(number: u128) -> Uuid {
    Uuid::from_u128(0x0192_f0c0_0000_7000_8000_0000_0000_0000 + number)
}

fn flagged(flag: CullFlag) -> Grade {
    Grade { flag, stars: 0 }
}

fn flag_of(pass: &CullingPass, id: Uuid) -> Option<CullFlag> {
    pass.grade_of(id).map(|grade| grade.flag)
}

fn photo(number: u128, flag: CullFlag) -> Photo {
    Photo {
        asset_id: id(number),
        grade: flagged(flag),
        stack: None,
    }
}

fn plain(numbers: impl IntoIterator<Item = u128>) -> CullingPass {
    let photos = numbers.into_iter().map(|n| photo(n, CullFlag::Neutral));
    CullingPass::new(photos)
}

/// A burst whose first member is the cover, numbered as given.
fn stack(members: &[u128], flag: CullFlag) -> Vec<Photo> {
    let place = |at: usize| StackPlace {
        stack_id: STACK,
        role: if at == 0 {
            StackRole::Primary
        } else {
            StackRole::Member
        },
        member_index: u32::try_from(at).ok(),
    };
    let members = members.iter().enumerate();
    members
        .map(|(at, number)| Photo {
            stack: Some(place(at)),
            ..photo(*number, flag)
        })
        .collect()
}

fn give(pass: &mut CullingPass, flag: CullFlag) -> Verdict {
    pass.verdict(flag).expect("the pass is not empty")
}

fn at(pass: &CullingPass) -> Option<Uuid> {
    pass.current_photo().map(|photo| photo.asset_id)
}

fn flags(pass: &CullingPass) -> Vec<CullFlag> {
    let members = pass.groups().iter().flat_map(|group| &group.members);
    members.map(|member| member.grade.flag).collect()
}

/// What a write of `flag` over `before` leaves on disk.
fn written(ids: &[Uuid], before: CullFlag, flag: CullFlag) -> Vec<Stored> {
    let stored = |asset_id: &Uuid| Stored {
        asset_id: *asset_id,
        before: flagged(before),
        now: flagged(flag),
    };
    ids.iter().map(stored).collect()
}

// ── Verdicts ─────────────────────────────────────────────────────────────────

#[test]
fn a_verdict_flags_the_photo_and_goes_on() {
    let mut pass = plain([1, 2, 3]);
    let verdict = give(&mut pass, CullFlag::Pick);
    assert_eq!(verdict.targets, [id(1)]);
    assert!(verdict.stacks.is_empty());
    assert_eq!(at(&pass), Some(id(2)));
    assert_eq!(flag_of(&pass, id(1)), Some(CullFlag::Pick));
    assert_eq!(pass.position(), (2, 3));
    assert_eq!(
        pass.photo(pass.index() + 1).map(|p| p.asset_id),
        Some(id(3))
    );
    assert_eq!(pass.photo(3), None);
}

#[test]
fn a_verdict_on_the_last_photo_stays() {
    let mut pass = plain([1, 2]);
    assert!(pass.go_next());
    let verdict = give(&mut pass, CullFlag::Reject);
    assert_eq!(verdict.targets, [id(2)]);
    assert_eq!(at(&pass), Some(id(2)));
    assert_eq!(pass.current_flag(), Some(StepFlag::Photo(CullFlag::Reject)));
}

#[test]
fn neutral_clears_a_flag() {
    let mut pass = CullingPass::new([photo(1, CullFlag::Reject)]);
    let _ = give(&mut pass, CullFlag::Neutral);
    assert_eq!(
        pass.current_flag(),
        Some(StepFlag::Photo(CullFlag::Neutral))
    );
    assert!(pass.sweep_candidates().is_empty());
}

#[test]
fn a_failed_write_is_taken_back_without_moving_the_user() {
    let mut pass = CullingPass::new([photo(1, CullFlag::Pick), photo(2, CullFlag::Neutral)]);
    let verdict = give(&mut pass, CullFlag::Reject);
    pass.revert(verdict.serial, &[]);
    assert_eq!(flag_of(&pass, id(1)), Some(CullFlag::Pick));
    assert_eq!(at(&pass), Some(id(2)));
    assert!(!pass.accepts(Verb::Undo), "nothing was decided");
}

#[test]
fn a_failed_write_leaves_a_later_written_verdict() {
    let mut pass = CullingPass::new([photo(1, CullFlag::Pick), photo(2, CullFlag::Neutral)]);
    let first = give(&mut pass, CullFlag::Reject);
    pass.go_previous();
    let second = give(&mut pass, CullFlag::Neutral);
    let stored = written(&second.targets, CullFlag::Pick, CullFlag::Neutral);
    pass.settle(second.serial, &stored);
    pass.revert(first.serial, &[]);
    assert_eq!(flag_of(&pass, id(1)), Some(CullFlag::Neutral));
}

#[test]
fn a_failed_write_puts_back_what_is_stored_and_no_unwritten_verdict() {
    let mut pass = CullingPass::new([photo(1, CullFlag::Pick), photo(2, CullFlag::Neutral)]);
    let first = give(&mut pass, CullFlag::Reject);
    pass.go_previous();
    let second = give(&mut pass, CullFlag::Neutral);
    pass.revert(first.serial, &[]);
    assert_eq!(
        flag_of(&pass, id(1)),
        Some(CullFlag::Neutral),
        "the later one"
    );
    pass.revert(second.serial, &[]);
    assert_eq!(flag_of(&pass, id(1)), Some(CullFlag::Pick));
}

#[test]
fn an_outcome_after_a_later_verdict_leaves_the_later_one() {
    let mut pass = plain([1, 2]);
    let first = give(&mut pass, CullFlag::Reject);
    pass.go_previous();
    let second = give(&mut pass, CullFlag::Pick);
    let one = [id(1)];
    pass.settle(
        second.serial,
        &written(&one, CullFlag::Reject, CullFlag::Pick),
    );
    pass.settle(
        first.serial,
        &written(&one, CullFlag::Neutral, CullFlag::Reject),
    );
    assert_eq!(flag_of(&pass, id(1)), Some(CullFlag::Pick));

    pass.go_previous();
    let third = give(&mut pass, CullFlag::Neutral);
    pass.revert(third.serial, &[]);
    assert_eq!(
        flag_of(&pass, id(1)),
        Some(CullFlag::Pick),
        "the newer write is what is stored, whichever was heard of last"
    );
}

// ── Paging ───────────────────────────────────────────────────────────────────

#[test]
fn next_and_previous_stop_at_the_ends() {
    let mut pass = plain([1, 2]);
    assert!(!pass.accepts(Verb::Previous));
    assert!(!pass.go_previous());
    assert!(pass.go_next());
    assert!(!pass.go_next());
    assert!(!pass.accepts(Verb::Next));
    assert!(pass.go_previous());
    assert_eq!(at(&pass), Some(id(1)));
}

#[test]
fn an_empty_pass_accepts_nothing() {
    let mut pass = CullingPass::default();
    assert!(pass.is_empty());
    assert_eq!(pass.position(), (0, 0));
    assert!(Verb::ALL.iter().all(|verb| !pass.accepts(*verb)));
    assert_eq!(pass.verdict(CullFlag::Pick), None);
    assert_eq!(pass.undo(), None);
    assert_eq!(pass.current_flag(), None);
    assert!(!pass.expand_stack() && !pass.collapse_stack());
}

// ── Stacks ───────────────────────────────────────────────────────────────────

/// The burst 10, 11, 12 and then the photo 1.
fn burst_and_one() -> CullingPass {
    let mut photos = stack(&[10, 11, 12], CullFlag::Neutral);
    photos.push(photo(1, CullFlag::Neutral));
    CullingPass::new(photos)
}

fn stack_flag(state: GroupCullState, members: usize) -> Option<StepFlag> {
    Some(StepFlag::Stack { state, members })
}

#[test]
fn a_collapsed_stack_is_one_step_with_a_state_of_its_members() {
    let pass = burst_and_one();
    assert_eq!(pass.steps().len(), 2);
    assert_eq!(at(&pass), Some(id(10)));
    assert_eq!(pass.current_flag(), stack_flag(GroupCullState::Mixed, 3));
    assert!(pass.accepts(Verb::ExpandStack));
    assert!(!pass.accepts(Verb::CollapseStack));
}

#[test]
fn a_verdict_on_a_collapsed_stack_flags_every_member() {
    let mut pass = burst_and_one();
    let verdict = give(&mut pass, CullFlag::Reject);
    assert_eq!(verdict.stacks, [STACK]);
    assert_eq!(verdict.targets, [id(10), id(11), id(12)]);
    assert_eq!(at(&pass), Some(id(1)));
    pass.go_previous();
    assert_eq!(
        pass.current_flag(),
        stack_flag(GroupCullState::AllRejected, 3)
    );
}

#[test]
fn a_verdict_on_a_stack_reaches_members_that_arrive_later() {
    let members = stack(&[10, 11, 12, 13], CullFlag::Neutral);
    let one = photo(1, CullFlag::Neutral);
    let mut pass = CullingPass::new([members[0].clone(), members[2].clone(), one]);
    let verdict = give(&mut pass, CullFlag::Pick);
    assert_eq!(verdict.targets, [id(10), id(12)]);

    pass.append([members[1].clone()]);
    assert_eq!(
        flag_of(&pass, id(11)),
        Some(CullFlag::Pick),
        "a page read before the write shows the verdict"
    );
    let all = [id(10), id(11), id(12), id(13)];
    let stored = written(&all, CullFlag::Neutral, CullFlag::Pick);
    pass.settle(verdict.serial, &stored);
    pass.append([members[3].clone()]);
    assert_eq!(flags(&pass)[..4], [CullFlag::Pick; 4]);
}

#[test]
fn a_failed_write_of_a_stack_is_taken_back_on_late_members() {
    let members = stack(&[10, 11, 12], CullFlag::Pick);
    let one = photo(1, CullFlag::Neutral);
    let mut pass = CullingPass::new([members[0].clone(), one]);
    let verdict = give(&mut pass, CullFlag::Reject);
    pass.append([members[1].clone()]);
    pass.revert(verdict.serial, &[]);
    assert_eq!(flags(&pass)[..2], [CullFlag::Pick; 2]);
    pass.append([members[2].clone()]);
    assert_eq!(flag_of(&pass, id(12)), Some(CullFlag::Pick), "not adopted");
}

#[test]
fn an_open_stack_goes_member_by_member() {
    let mut pass = burst_and_one();
    assert!(pass.expand_stack());
    assert_eq!(pass.steps().len(), 4);
    assert_eq!(at(&pass), Some(id(10)));
    let verdict = give(&mut pass, CullFlag::Pick);
    assert_eq!((verdict.targets, verdict.stacks), (vec![id(10)], vec![]));
    assert_eq!(at(&pass), Some(id(11)));
    assert!(pass.accepts(Verb::CollapseStack));

    assert!(pass.collapse_stack());
    assert_eq!(pass.position(), (1, 2));
    assert_eq!(pass.current_flag(), stack_flag(GroupCullState::AnyPick, 3));
}

#[test]
fn a_photo_alone_and_a_stack_of_one_do_not_open() {
    let mut photos = vec![photo(1, CullFlag::Neutral)];
    photos.extend(stack(&[10], CullFlag::Neutral));
    let mut pass = CullingPass::new(photos);
    assert!(!pass.expand_stack());
    pass.go_next();
    assert!(!pass.accepts(Verb::ExpandStack));
    assert_eq!(
        pass.current_flag(),
        Some(StepFlag::Photo(CullFlag::Neutral))
    );
}

#[test]
fn members_stand_cover_first_whatever_order_they_arrive_in() {
    let mut members = stack(&[10, 11, 12], CullFlag::Neutral);
    members.reverse();
    let pass = CullingPass::new(members);
    let ids: Vec<Uuid> = pass.groups()[0]
        .members
        .iter()
        .map(|m| m.asset_id)
        .collect();
    assert_eq!(pass.groups().len(), 1);
    assert_eq!(ids, [id(10), id(11), id(12)]);
}

#[test]
fn a_stack_split_over_pages_is_one_step_and_the_user_stays() {
    let members = stack(&[10, 11, 12], CullFlag::Neutral);
    let mut pass = CullingPass::new([photo(1, CullFlag::Neutral), members[1].clone()]);
    pass.go_next();
    let two = photo(2, CullFlag::Neutral);
    pass.append([two, members[0].clone(), members[2].clone()]);
    assert_eq!(pass.position(), (2, 3));
    assert_eq!(
        at(&pass),
        Some(id(10)),
        "the cover arrived, and stands for it"
    );
    assert_eq!(pass.current_flag(), stack_flag(GroupCullState::Mixed, 3));
}

/// Photos imported meanwhile are added by listing the library again, which names the old ones too.
#[test]
fn a_photo_that_is_here_already_is_not_added_twice() {
    let mut pass = plain([1, 2]);
    let _ = give(&mut pass, CullFlag::Pick);
    pass.append([1, 2, 3].map(|n| photo(n, CullFlag::Neutral)));
    assert_eq!(pass.position(), (2, 3));
    assert_eq!(flag_of(&pass, id(1)), Some(CullFlag::Pick));
}

// ── Sweep ────────────────────────────────────────────────────────────────────

#[test]
fn the_sweep_takes_the_rejects_of_the_pass_and_they_leave_it() {
    let mut photos = vec![photo(1, CullFlag::Reject), photo(2, CullFlag::Pick)];
    photos.extend(stack(&[10, 11], CullFlag::Reject));
    photos.push(photo(3, CullFlag::Neutral));
    let mut pass = CullingPass::new(photos);
    pass.go_next();
    assert!(pass.accepts(Verb::Sweep));
    let swept = pass.sweep_candidates();
    assert_eq!(swept, [id(1), id(10), id(11)]);

    pass.remove(&swept);
    assert_eq!(pass.steps().len(), 2);
    assert_eq!(at(&pass), Some(id(2)), "the user stays");
    assert!(!pass.accepts(Verb::Sweep));
    pass.go_next();
    assert_eq!(at(&pass), Some(id(3)));
    let _ = give(&mut pass, CullFlag::Pick);
    assert_eq!(
        flag_of(&pass, id(3)),
        Some(CullFlag::Pick),
        "found where it is now"
    );
}

#[test]
fn sweeping_the_photo_in_view_lands_on_what_took_its_place() {
    let mut pass = CullingPass::new([photo(1, CullFlag::Neutral), photo(2, CullFlag::Reject)]);
    pass.go_next();
    pass.remove(&[id(2)]);
    assert_eq!(at(&pass), Some(id(1)));
    assert_eq!(pass.position(), (1, 1));
}

#[test]
fn the_verdicts_are_three_flags_and_five_stars_or_none() {
    let given: Vec<Give> = Verb::ALL.iter().filter_map(|verb| verb.give()).collect();
    let flags = [CullFlag::Pick, CullFlag::Neutral, CullFlag::Reject].map(Give::Flag);
    assert_eq!(given[..3], flags);
    assert_eq!(given[3..], [0, 1, 2, 3, 4, 5].map(Give::Stars));
}

// ── Undo ─────────────────────────────────────────────────────────────────────

#[test]
fn undo_puts_the_flag_back_and_returns_to_the_photo() {
    let mut pass = CullingPass::new([photo(1, CullFlag::Pick), photo(2, CullFlag::Neutral)]);
    let first = give(&mut pass, CullFlag::Reject);
    let second = give(&mut pass, CullFlag::Reject);

    let undo = pass.undo().expect("two decisions");
    assert_eq!((undo.of, &undo.targets[..]), (second.serial, &[id(2)][..]));
    assert!(undo.serial > second.serial);
    assert_eq!(at(&pass), Some(id(2)));
    assert_eq!(flag_of(&pass, id(2)), Some(CullFlag::Neutral));

    let undo = pass.undo().expect("one decision");
    assert_eq!(undo.of, first.serial);
    assert_eq!(at(&pass), Some(id(1)));
    assert_eq!(flag_of(&pass, id(1)), Some(CullFlag::Pick));
    assert!(!pass.accepts(Verb::Undo));
}

/// The members had flags of their own, one of them on a page not read yet.
#[test]
fn undo_gives_each_member_of_a_stack_its_own_flag_again() {
    let mut members = stack(&[10, 11, 12], CullFlag::Neutral);
    members[0].grade.flag = CullFlag::Pick;
    members[2].grade.flag = CullFlag::Pick;
    let mut pass = CullingPass::new(members[..2].to_vec());
    let verdict = give(&mut pass, CullFlag::Reject);
    let stored = |number, before| Stored {
        asset_id: id(number),
        before: flagged(before),
        now: flagged(CullFlag::Reject),
    };
    pass.settle(
        verdict.serial,
        &[
            stored(10, CullFlag::Pick),
            stored(11, CullFlag::Neutral),
            stored(12, CullFlag::Pick),
        ],
    );
    let undo = pass.undo().expect("a decision");
    assert_eq!(undo.targets, [id(10), id(11), id(12)]);
    pass.append([members[2].clone()]);
    assert_eq!(
        flags(&pass),
        [CullFlag::Pick, CullFlag::Neutral, CullFlag::Pick]
    );
}

#[test]
fn a_failed_undo_shows_the_verdict_and_can_be_asked_for_again() {
    let mut pass = plain([1, 2]);
    let verdict = give(&mut pass, CullFlag::Reject);
    let undo = pass.undo().expect("a decision");
    // The outcome of the verdict comes after the undo was given.
    let one = [id(1)];
    pass.settle(
        verdict.serial,
        &written(&one, CullFlag::Neutral, CullFlag::Reject),
    );
    assert_eq!(flag_of(&pass, id(1)), Some(CullFlag::Neutral));
    pass.revert(undo.serial, &[]);
    assert_eq!(flag_of(&pass, id(1)), Some(CullFlag::Reject));
    let again = pass.undo().expect("it is back");
    assert_eq!(again.of, verdict.serial);
    assert_eq!(flag_of(&pass, id(1)), Some(CullFlag::Neutral));
}

/// The user undid a verdict whose write then failed. What is on disk decides, not what was shown.
#[test]
fn an_undo_of_an_unwritten_verdict_shows_what_is_on_disk() {
    let mut pass = plain([1]);
    let first = give(&mut pass, CullFlag::Pick);
    let second = give(&mut pass, CullFlag::Reject);
    let undo = pass.undo().expect("a decision");
    assert_eq!(flag_of(&pass, id(1)), Some(CullFlag::Pick));
    pass.revert(first.serial, &[]);
    pass.revert(second.serial, &[]);
    let one = [id(1)];
    pass.settle(
        undo.serial,
        &written(&one, CullFlag::Neutral, CullFlag::Neutral),
    );
    assert_eq!(flag_of(&pass, id(1)), Some(CullFlag::Neutral));
    assert!(!pass.accepts(Verb::Undo));
    assert_eq!(pass.unsaved(), 0);
}

#[test]
fn a_swept_photo_cannot_be_undone() {
    let mut pass = plain([1, 2]);
    let _ = give(&mut pass, CullFlag::Reject);
    let kept = give(&mut pass, CullFlag::Pick);
    pass.remove(&[id(1)]);
    assert_eq!(pass.undo().map(|undo| undo.of), Some(kept.serial));
    assert_eq!(pass.undo(), None);
}

#[test]
fn undoing_a_range_whose_first_photo_was_swept_leads_to_one_that_is_left() {
    // Listed against the order of the ids, so that the first is the first of the list.
    let mut pass = plain([5, 4, 3, 2, 1]);
    let _ = pass.verdict_on(&[0, 1, 2, 3], CullFlag::Reject);
    for rescued in [id(3), id(2)] {
        assert!(pass.go_to(rescued));
        let _ = give(&mut pass, CullFlag::Neutral);
    }
    let swept = pass.sweep_candidates();
    assert_eq!(swept, [id(5), id(4)]);
    pass.remove(&swept);
    for rescued in [id(2), id(3)] {
        assert_eq!(pass.undo().map(|undo| undo.at), Some(rescued));
    }
    pass.go_to(id(1));
    let undo = pass.undo().expect("two of the range are left");
    assert_eq!((undo.at, undo.targets), (id(3), vec![id(2), id(3)]));
    assert_eq!(at(&pass), Some(id(3)));
}

#[test]
fn an_undo_that_fails_after_a_sweep_is_of_the_photos_that_are_left() {
    let mut pass = plain([1, 2]);
    let _ = give(&mut pass, CullFlag::Pick);
    let _ = pass.verdict_on(&[0, 1], CullFlag::Reject);
    let range = pass.undo().expect("the range");
    pass.remove(&[id(1)]);
    pass.revert(range.serial, &[]);
    assert_eq!(pass.undo().map(|undo| undo.at), Some(id(2)));

    let mut pass = plain([1, 2]);
    let _ = give(&mut pass, CullFlag::Reject);
    let only = pass.undo().expect("the reject");
    pass.remove(&[id(1)]);
    pass.revert(only.serial, &[]);
    assert!(!pass.accepts(Verb::Undo));
}

/// Undoing a verdict on a stack that was opened since lands in it, and the other way round.
#[test]
fn undo_finds_the_photo_whether_its_stack_is_open_or_not() {
    let mut pass = burst_and_one();
    let _ = give(&mut pass, CullFlag::Reject);
    pass.go_previous();
    pass.expand_stack();
    pass.go_next();
    let _ = give(&mut pass, CullFlag::Pick);
    pass.collapse_stack();
    pass.go_next();
    let _ = pass.undo();
    assert_eq!(pass.position(), (1, 2), "the member's stack");
    assert_eq!(flag_of(&pass, id(11)), Some(CullFlag::Reject));
    pass.expand_stack();
    pass.go_next();
    let _ = pass.undo();
    assert_eq!(at(&pass), Some(id(10)));
    assert_eq!(flags(&pass), [CullFlag::Neutral; 4]);
}

// ── What is saved ────────────────────────────────────────────────────────────

#[test]
fn a_flag_is_saved_once_its_write_is_heard_of() {
    let mut pass = plain([1, 2]);
    assert!(pass.is_saved(id(1)));
    let verdict = give(&mut pass, CullFlag::Pick);
    assert!(!pass.is_saved(id(1)) && pass.is_saved(id(2)));
    assert_eq!(pass.unsaved(), 1);
    let stored = written(&verdict.targets, CullFlag::Neutral, CullFlag::Pick);
    pass.settle(verdict.serial, &stored);
    assert!(pass.is_saved(id(1)));
}

/// The session ended with three decisions on their way.
#[test]
fn what_was_never_written_is_taken_back_whole() {
    let mut pass = plain([1, 2]);
    let first = give(&mut pass, CullFlag::Pick);
    let one = [id(1)];
    let stored = written(&one, CullFlag::Neutral, CullFlag::Pick);
    pass.settle(first.serial, &stored);
    pass.go_previous();
    let _ = give(&mut pass, CullFlag::Reject);
    let _ = give(&mut pass, CullFlag::Reject);
    let _ = pass.undo();
    pass.revert_unsaved();
    assert_eq!(flags(&pass), [CullFlag::Pick, CullFlag::Neutral]);
    assert_eq!(pass.unsaved(), 0);
    let left: BTreeSet<u64> = std::iter::from_fn(|| pass.undo().map(|undo| undo.of)).collect();
    assert_eq!(left, BTreeSet::from([first.serial]));
}

/// The write of a stack stops after one of its photos.
#[test]
fn a_verdict_written_in_part_shows_what_is_stored_and_can_be_undone() {
    let mut pass = burst_and_one();
    let all: Vec<Uuid> = pass.groups()[0]
        .members
        .iter()
        .map(|m| m.asset_id)
        .collect();
    let before: Vec<CullFlag> = all.iter().filter_map(|id| flag_of(&pass, *id)).collect();
    assert_eq!(before, [CullFlag::Neutral; 3]);
    let verdict = give(&mut pass, CullFlag::Reject);
    let mut stored = written(&all, CullFlag::Neutral, CullFlag::Neutral);
    stored[0].now.flag = CullFlag::Reject;
    pass.revert(verdict.serial, &stored);
    assert_eq!(pass.unsaved(), 0);
    let expected = [CullFlag::Reject, CullFlag::Neutral, CullFlag::Neutral];
    assert_eq!(flags(&pass)[..3], expected);

    // The undo fails before it writes: the reject is still there, and so is the undo.
    let undo = pass.undo().expect("a flag to put back");
    let same = written(&all[..1], CullFlag::Reject, CullFlag::Reject);
    pass.revert(undo.serial, &same);
    assert_eq!(flags(&pass)[..3], expected);
    // It fails after it wrote: nothing is left to undo.
    let undo = pass.undo().expect("asked for again");
    assert_eq!(undo.of, verdict.serial);
    let back = written(&all[..1], CullFlag::Reject, CullFlag::Neutral);
    pass.revert(undo.serial, &back);
    assert_eq!(flags(&pass)[..3], [CullFlag::Neutral; 3]);
    assert!(!pass.accepts(Verb::Undo));
}

// ── Stars ────────────────────────────────────────────────────────────────────

#[test]
fn stars_and_a_flag_stand_beside_each_other_and_are_undone_apart() {
    let mut pass = plain([1, 2]);
    let _ = give(&mut pass, CullFlag::Pick);
    pass.go_previous();
    let stars = pass.verdict(Give::Stars(3)).expect("a photo");
    assert_eq!(
        (stars.give, &stars.targets[..]),
        (Give::Stars(3), &[id(1)][..])
    );
    assert_eq!(at(&pass), Some(id(2)), "stars go on too");
    let both = Grade {
        flag: CullFlag::Pick,
        stars: 3,
    };
    assert_eq!(pass.grade_of(id(1)), Some(both));
    let _ = pass.undo();
    assert_eq!(pass.grade_of(id(1)), Some(flagged(CullFlag::Pick)));
    let _ = pass.undo();
    assert_eq!(pass.grade_of(id(1)), Some(Grade::default()));
}

/// The flag was never written, and the stars after it were.
#[test]
fn a_failed_flag_leaves_the_stars_that_were_given_after_it() {
    let mut pass = plain([1]);
    let flag = give(&mut pass, CullFlag::Pick);
    let stars = pass.verdict(Give::Stars(2)).expect("a photo");
    pass.revert(flag.serial, &[]);
    let now = Grade {
        flag: CullFlag::Neutral,
        stars: 2,
    };
    let stored = Stored {
        asset_id: id(1),
        before: Grade::default(),
        now,
    };
    pass.settle(stars.serial, &[stored]);
    assert_eq!(pass.grade_of(id(1)), Some(now));
    let _ = pass.undo();
    assert_eq!(pass.grade_of(id(1)), Some(Grade::default()));
}

#[test]
fn stars_on_a_collapsed_stack_are_its_covers() {
    let mut pass = burst_and_one();
    let verdict = pass.verdict(Give::Stars(5)).expect("a stack");
    assert_eq!((verdict.targets, verdict.stacks), (vec![id(10)], vec![]));
    let stars = |number| pass.grade_of(id(number)).map(|grade| grade.stars);
    assert_eq!([10, 11, 12].map(stars), [Some(5), Some(0), Some(0)]);
}

// ── Several at once ──────────────────────────────────────────────────────────

#[test]
fn a_range_is_flagged_as_one_decision_with_its_stacks_whole() {
    let mut photos = vec![photo(1, CullFlag::Neutral), photo(2, CullFlag::Reject)];
    photos.extend(stack(&[10, 11], CullFlag::Neutral));
    photos.extend([photo(3, CullFlag::Neutral), photo(4, CullFlag::Neutral)]);
    let mut pass = CullingPass::new(photos);
    // Out of order, twice, and one that is not there.
    let range = [2, 1, 2, 3, 99];
    assert_eq!(pass.would_change(&range, CullFlag::Reject), 3);
    assert_eq!(
        pass.would_change(&range, Give::Stars(1)),
        3,
        "one is a stack"
    );
    let verdict = pass.verdict_on(&range, CullFlag::Reject).expect("a range");
    assert_eq!(verdict.targets, [id(2), id(10), id(11), id(3)]);
    assert_eq!(verdict.stacks, [STACK]);
    assert_eq!(at(&pass), Some(id(4)), "after the last of them");
    assert_eq!(pass.sweep_candidates().len(), 4);

    let undo = pass.undo().expect("one decision");
    assert_eq!((undo.of, undo.at), (verdict.serial, id(2)));
    assert_eq!(at(&pass), Some(id(2)), "the first of them");
    assert_eq!(pass.sweep_candidates(), [id(2)]);
    assert_eq!(pass.undo(), None);
    assert_eq!(pass.verdict_on(&[99], CullFlag::Pick), None);
}

// ── Another list ─────────────────────────────────────────────────────────────

/// The list is read from a snapshot that knows of no decision.
#[test]
fn another_list_shows_what_was_decided_and_can_undo_it() {
    let mut pass = burst_and_one();
    let _ = give(&mut pass, CullFlag::Pick);
    let _ = pass.verdict(Give::Stars(4));
    pass.relist([photo(2, CullFlag::Neutral), photo(1, CullFlag::Neutral)]);
    assert_eq!(pass.position(), (2, 2), "the user stays on the photo");
    assert_eq!(pass.grade_of(id(1)).map(|grade| grade.stars), Some(4));

    pass.relist([photo(3, CullFlag::Neutral), photo(2, CullFlag::Neutral)]);
    assert_eq!(pass.position(), (1, 2), "or begins at the first");
    let _ = pass.undo();
    let undo = pass.undo().expect("the flag of the stack");
    assert_eq!(undo.targets, [id(10), id(11), id(12)]);
    assert!(!pass.go_to(undo.at), "it is in another list");
    pass.relist(stack(&[10, 11, 12], CullFlag::Neutral));
    assert_eq!(flags(&pass), [CullFlag::Neutral; 3]);
}
