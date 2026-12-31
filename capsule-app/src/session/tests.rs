//! The session over a real library: what is written, in which order, and what is heard of it.

use std::ops::ControlFlow;
use std::path::Path;
use std::sync::mpsc;

use capsule_core::sidecar::CullFlag::{Neutral, Pick, Reject};
use capsule_library::export::{self, Container, ExportOptions, OriginalsHere, Selection};
use capsule_library::lifecycle::{CULL_BATCH, Places};
use capsule_library::places::Languages;

use super::*;
use crate::catalogue::{Catalogue, View};
use crate::pass::{CullingPass, Grade, Photo};
use crate::testing::{Scratch, break_index, burst, mend_index, png};

struct Desk {
    session: Session,
    events: mpsc::Receiver<Event>,
}

impl Desk {
    fn new(ws: Workspace) -> Self {
        Self::with_cap(ws, BULK_CAP)
    }

    fn with_cap(ws: Workspace, cap: usize) -> Self {
        let (heard, events) = mpsc::channel();
        let session = Session::start_capped(ws, cap, move |event| {
            let _ = heard.send(event);
        });
        Self {
            session: session.expect("a thread"),
            events,
        }
    }

    /// The next event that is not the progress of an import.
    fn next(&self) -> Event {
        loop {
            match self.events.recv().expect("the session goes on") {
                Event::ImportProgress(_) | Event::ImportPlanned(_) => {}
                event => return event,
            }
        }
    }

    /// Take the outcome of `serial` into `pass`.
    fn settle(&self, pass: &mut CullingPass, serial: u64) -> (Vec<Stored>, Vec<Refused>) {
        match self.next() {
            Event::Saved {
                serial: of,
                stored,
                refused,
            } => {
                assert_eq!(of, serial);
                let left_out: Vec<Uuid> = refused.iter().map(|photo| photo.asset_id).collect();
                pass.settle_without(serial, &stored, &left_out);
                (stored, refused)
            }
            event => panic!("{event:?}"),
        }
    }

    /// Ask the workspace something.
    fn ask<T: Send + 'static>(&self, ask: impl FnOnce(&mut Workspace) -> T + Send + 'static) -> T {
        let (answer, heard) = mpsc::channel();
        let task = move |ws: &mut Workspace| answer.send(ask(ws)).expect("somebody waits");
        self.session.run(task).expect("the session goes on");
        heard.recv().expect("an answer")
    }

    fn flags(&self, ids: &[Uuid]) -> Vec<CullFlag> {
        let ids = ids.to_vec();
        self.ask(move |ws| ids.iter().map(|id| ws.cull_flag(id)).collect())
    }
}

fn pass_over(ws: &Workspace) -> CullingPass {
    let catalogue = Catalogue::read(ws);
    let page = catalogue.page(View::Pass, 0, usize::MAX);
    CullingPass::new(page.entries.into_iter().map(Photo::from))
}

fn verdict(pass: &mut CullingPass, flag: CullFlag) -> Verdict {
    pass.verdict(flag).expect("the pass is not empty")
}

fn flag_of(pass: &CullingPass, id: Uuid) -> Option<CullFlag> {
    pass.grade_of(id).map(|grade| grade.flag)
}

fn alone(serial: u64, id: Uuid, flag: CullFlag) -> Verdict {
    Verdict {
        serial,
        give: flag.into(),
        stacks: vec![],
        targets: vec![id],
    }
}

/// How many signed records the photo has: one more for each write.
fn records(ws: &Workspace, id: &Uuid) -> usize {
    ws.asset(id).expect("a photo").chain.records().len()
}

// ── Verdicts ─────────────────────────────────────────────────────────────────

#[test]
fn verdicts_are_written_in_order_and_stay() {
    let scratch = Scratch::new();
    let (ws, ids) = scratch.with_photos(3);
    let mut pass = pass_over(&ws);
    let desk = Desk::new(ws);
    let mut serials = Vec::new();
    for flag in [Pick, Reject, Pick] {
        let verdict = verdict(&mut pass, flag);
        serials.push(verdict.serial);
        desk.session.flag(verdict, false).unwrap();
    }
    // Back to the last photo, and another word on it: the later one stays.
    let last = verdict(&mut pass, Neutral);
    serials.push(last.serial);
    desk.session.flag(last, false).unwrap();
    for serial in serials {
        desk.settle(&mut pass, serial);
    }
    assert_eq!(pass.unsaved(), 0);
    let shown: Vec<CullFlag> = ids.iter().filter_map(|id| flag_of(&pass, *id)).collect();
    desk.session.close();
    let ws = scratch.open();
    let stored: Vec<CullFlag> = ids.iter().map(|id| ws.cull_flag(id)).collect();
    assert_eq!(stored, shown);
    assert_eq!(ws.assets_by_cull(Reject).len(), 1);
}

#[test]
fn a_flag_that_is_there_already_is_not_written_again() {
    let scratch = Scratch::new();
    let (mut ws, ids) = scratch.with_photos(1);
    ws.set_cull(&ids[0], Pick).unwrap();
    let before = records(&ws, &ids[0]);
    let desk = Desk::new(ws);
    desk.session.flag(alone(1, ids[0], Pick), false).unwrap();
    assert!(matches!(desk.next(), Event::Saved { serial: 1, .. }));
    let id = ids[0];
    assert_eq!(desk.ask(move |ws| records(ws, &id)), before);
}

/// The pass holds the cover only. The hidden member and the one in the trash keep their flags.
#[test]
fn a_stack_is_written_whole_and_undone_whole() {
    let scratch = Scratch::new();
    let (mut ws, ids) = scratch.with_photos(5);
    burst(&mut ws, &ids);
    ws.set_cull(&ids[1], Pick).unwrap();
    ws.set_hidden(&ids[3], true).unwrap();
    ws.soft_delete(&ids[4], None).unwrap();
    let catalogue = Catalogue::read(&ws);
    let cover = catalogue.entry(ids[0]).map(Photo::from);
    let late = catalogue.entry(ids[1]).map(Photo::from);
    let mut pass = CullingPass::new(cover);
    let desk = Desk::new(ws);

    let given = verdict(&mut pass, Reject);
    let serial = given.serial;
    desk.session.flag(given, false).unwrap();
    let (stored, refused) = desk.settle(&mut pass, serial);
    assert_eq!((stored.len(), refused.len()), (3, 0));
    let expected = [Reject, Reject, Reject, Neutral, Neutral];
    assert_eq!(desk.flags(&ids), expected);
    pass.append(late);
    assert_eq!(flag_of(&pass, ids[1]), Some(Reject));

    let undo = pass.undo().unwrap();
    let serial = undo.serial;
    desk.session.undo(undo).unwrap();
    desk.settle(&mut pass, serial);
    let expected = [Neutral, Pick, Neutral, Neutral, Neutral];
    assert_eq!(desk.flags(&ids), expected);
    assert_eq!(flag_of(&pass, ids[1]), Some(Pick));
}

#[test]
fn a_member_of_an_open_stack_is_written_alone() {
    let scratch = Scratch::new();
    let (mut ws, ids) = scratch.with_photos(2);
    burst(&mut ws, &ids);
    let mut pass = pass_over(&ws);
    pass.expand_stack();
    let desk = Desk::new(ws);
    let given = verdict(&mut pass, Pick);
    let serial = given.serial;
    desk.session.flag(given, false).unwrap();
    desk.settle(&mut pass, serial);
    assert_eq!(desk.flags(&ids), [Pick, Neutral]);
}

#[test]
fn an_undo_leaves_a_flag_that_was_changed_since() {
    let scratch = Scratch::new();
    let (ws, ids) = scratch.with_photos(1);
    let mut pass = pass_over(&ws);
    let desk = Desk::new(ws);
    let given = verdict(&mut pass, Reject);
    let serial = given.serial;
    desk.session.flag(given, false).unwrap();
    desk.settle(&mut pass, serial);
    let id = ids[0];
    desk.ask(move |ws| ws.set_cull(&id, Pick).unwrap());
    let undo = pass.undo().unwrap();
    let serial = undo.serial;
    desk.session.undo(undo).unwrap();
    desk.settle(&mut pass, serial);
    assert_eq!(desk.flags(&ids), [Pick]);
    assert_eq!(
        flag_of(&pass, id),
        Some(Pick),
        "the pass shows what is stored"
    );
}

/// The write fails in the library, and nothing is claimed for it.
#[test]
fn a_write_that_fails_is_heard_of_and_undoes_to_nothing() {
    let scratch = Scratch::new();
    let (ws, ids) = scratch.with_photos(1);
    let desk = Desk::new(ws);
    let unknown = alone(1, Uuid::now_v7(), Pick);
    desk.session.flag(unknown, false).unwrap();
    let Event::NotSaved {
        serial: 1,
        stored,
        error,
    } = desk.next()
    else {
        panic!("an unknown photo was flagged");
    };
    assert!(stored.is_empty());
    let not_found = matches!(error, WriteError::Library(LifecycleError::NotFound(_)));
    assert!(not_found, "{error}");
    let undo = Undo {
        serial: 2,
        of: 1,
        at: ids[0],
        targets: ids.clone(),
    };
    desk.session.undo(undo).unwrap();
    let Event::Saved { stored, .. } = desk.next() else {
        panic!("there was nothing to put back");
    };
    assert_eq!(stored.len(), 1);
    assert_eq!(
        (stored[0].before.flag, stored[0].now.flag),
        (Neutral, Neutral)
    );
}

#[test]
fn a_photo_of_a_newer_version_is_refused_and_keeps_its_flag() {
    let scratch = Scratch::new();
    let (mut ws, ids) = scratch.with_photos(2);
    burst(&mut ws, &ids);
    ws.hold_newer(vec![ids[1]]);
    let mut pass = pass_over(&ws);
    let desk = Desk::new(ws);
    let given = verdict(&mut pass, Pick);
    let serial = given.serial;
    desk.session.flag(given, false).unwrap();
    let (_, refused) = desk.settle(&mut pass, serial);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].asset_id, ids[1]);
    assert_eq!(flag_of(&pass, ids[0]), Some(Pick));
    assert_eq!(
        flag_of(&pass, ids[1]),
        Some(Neutral),
        "shown as it is stored"
    );
}

/// The photo's record is on disk before the index is written. So the flag is there when that fails,
/// and is told, shown and undone as any other.
#[test]
fn a_flag_that_failed_at_the_index_is_told_and_can_be_undone() {
    let scratch = Scratch::new();
    let (ws, ids) = scratch.with_photos(1);
    let mut pass = pass_over(&ws);
    let desk = Desk::new(ws);
    break_index(&scratch, None);
    let given = verdict(&mut pass, Reject);
    desk.session.flag(given, false).unwrap();
    let Event::NotSaved {
        serial,
        stored,
        error,
    } = desk.next()
    else {
        panic!("the index was written");
    };
    assert!(matches!(error, WriteError::Library(LifecycleError::Db(_))));
    let there = Stored {
        asset_id: ids[0],
        before: Grade::default(),
        now: Grade {
            flag: Reject,
            stars: 0,
        },
    };
    assert_eq!(stored, [there]);
    pass.revert(serial, &stored);
    assert_eq!(flag_of(&pass, ids[0]), Some(Reject));

    mend_index(&scratch);
    let undo = pass.undo().expect("a flag to put back");
    let serial = undo.serial;
    desk.session.undo(undo).unwrap();
    desk.settle(&mut pass, serial);
    assert_eq!(flag_of(&pass, ids[0]), Some(Neutral));
    desk.session.close();
    assert_eq!(scratch.open().cull_flag(&ids[0]), Neutral);
}

#[test]
fn a_photo_in_the_trash_keeps_its_flag() {
    let scratch = Scratch::new();
    let (ws, ids) = scratch.with_photos(1);
    let mut pass = pass_over(&ws);
    let desk = Desk::new(ws);
    let given = verdict(&mut pass, Reject);
    let serial = given.serial;
    desk.session.flag(given, false).unwrap();
    desk.settle(&mut pass, serial);
    let id = ids[0];
    let written = desk.ask(move |ws| {
        ws.soft_delete(&id, None).unwrap();
        records(ws, &id)
    });

    let given = verdict(&mut pass, Pick);
    let serial = given.serial;
    desk.session.flag(given, false).unwrap();
    let (stored, refused) = desk.settle(&mut pass, serial);
    assert_eq!(
        (stored[0].before.flag, stored[0].now.flag),
        (Reject, Reject)
    );
    assert!(refused.is_empty());
    assert_eq!(flag_of(&pass, id), Some(Reject), "shown as it is stored");

    // The newest decision changed nothing. The one before it did, and is not put back either.
    for _ in 0..2 {
        let undo = pass.undo().unwrap();
        let serial = undo.serial;
        desk.session.undo(undo).unwrap();
        desk.settle(&mut pass, serial);
    }
    assert_eq!(flag_of(&pass, id), Some(Reject));
    assert_eq!(desk.flags(&ids), [Reject]);
    assert_eq!(desk.ask(move |ws| records(ws, &id)), written);
}

#[test]
fn an_undo_leaves_a_photo_this_device_may_not_change() {
    let scratch = Scratch::new();
    let (mut ws, ids) = scratch.with_photos(2);
    burst(&mut ws, &ids);
    let mut pass = pass_over(&ws);
    let desk = Desk::new(ws);
    let given = verdict(&mut pass, Pick);
    let serial = given.serial;
    desk.session.flag(given, false).unwrap();
    desk.settle(&mut pass, serial);
    let newer = ids[1];
    desk.ask(move |ws| ws.hold_newer(vec![newer]));
    let undo = pass.undo().unwrap();
    let serial = undo.serial;
    desk.session.undo(undo).unwrap();
    let (_, refused) = desk.settle(&mut pass, serial);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].asset_id, newer);
    assert_eq!(desk.flags(&ids), [Neutral, Pick]);
    assert_eq!(flag_of(&pass, newer), Some(Pick), "shown as it is stored");

    // The decision is kept until the photo has its earlier flag too.
    desk.ask(|ws| ws.hold_newer(vec![]));
    let again = pass.undo().expect("it can be undone again");
    let serial = again.serial;
    desk.session.undo(again).unwrap();
    let (_, refused) = desk.settle(&mut pass, serial);
    assert!(refused.is_empty());
    assert_eq!(desk.flags(&ids), [Neutral, Neutral]);
    assert_eq!(flag_of(&pass, newer), Some(Neutral));
    assert!(pass.undo().is_none(), "nothing is left to undo");
}

/// Stars go to the cover of a stack alone, are written beside the flag, and are put back without it.
#[test]
fn stars_are_written_and_undone_and_leave_the_flag() {
    let scratch = Scratch::new();
    let (mut ws, ids) = scratch.with_photos(3);
    burst(&mut ws, &ids[..2]);
    ws.set_rating(&ids[0], 2).unwrap();
    let mut pass = pass_over(&ws);
    pass.go_to(ids[0]);
    let desk = Desk::new(ws);
    let stars = |desk: &Desk| {
        let ids = ids.clone();
        desk.ask(move |ws| ids.iter().map(|id| grade(ws, id).stars).collect::<Vec<_>>())
    };
    let given = pass.verdict(Give::Stars(5)).unwrap();
    let serial = given.serial;
    desk.session.flag(given, false).unwrap();
    desk.settle(&mut pass, serial);
    assert_eq!(stars(&desk), [5, 0, 0]);

    // The flag came by another way after the stars, so undoing them leaves it.
    let id = ids[0];
    desk.ask(move |ws| ws.set_cull(&id, Pick).unwrap());
    let undo = pass.undo().unwrap();
    let serial = undo.serial;
    desk.session.undo(undo).unwrap();
    desk.settle(&mut pass, serial);
    assert_eq!(stars(&desk), [2, 0, 0]);
    let left = Grade {
        flag: Pick,
        stars: 2,
    };
    assert_eq!(pass.grade_of(id), Some(left));

    // More than the scale has are refused, and nothing is claimed.
    let given = pass.verdict(Give::Stars(6)).unwrap();
    desk.session.flag(given, false).unwrap();
    let Event::NotSaved { stored, error, .. } = desk.next() else {
        panic!("six stars were written");
    };
    assert!(matches!(
        error,
        WriteError::Library(LifecycleError::InvalidRating(6))
    ));
    assert!(stored.iter().all(|photo| !photo.is_changed()));
}

/// One decision over a stack, a member of an open one, and a photo alone.
#[test]
fn a_range_is_written_and_undone_as_one() {
    let scratch = Scratch::new();
    let (mut ws, ids) = scratch.with_photos(5);
    burst(&mut ws, &ids[..2]);
    burst(&mut ws, &ids[2..4]);
    let mut pass = pass_over(&ws);
    pass.go_to(ids[2]);
    pass.expand_stack();
    // Every step but the second member of the open stack.
    let steps: Vec<usize> = (0..pass.steps().len())
        .filter(|at| {
            pass.photo(*at)
                .is_some_and(|photo| photo.asset_id != ids[3])
        })
        .collect();
    assert_eq!(steps.len(), 3);
    let desk = Desk::new(ws);
    let given = pass.verdict_on(&steps, Reject).unwrap();
    let serial = given.serial;
    desk.session.flag(given, false).unwrap();
    desk.settle(&mut pass, serial);
    assert_eq!(desk.flags(&ids), [Reject, Reject, Reject, Neutral, Reject]);
    let undo = pass.undo().unwrap();
    let serial = undo.serial;
    desk.session.undo(undo).unwrap();
    desk.settle(&mut pass, serial);
    assert_eq!(desk.flags(&ids), [Neutral; 5]);
}

// ── Sweep ────────────────────────────────────────────────────────────────────

#[test]
fn a_sweep_takes_what_is_still_a_reject() {
    let scratch = Scratch::new();
    let (mut ws, ids) = scratch.with_photos(3);
    ws.set_cull(&ids[0], Reject).unwrap();
    ws.set_cull(&ids[1], Reject).unwrap();
    let desk = Desk::new(ws);
    // Given before the sweep, so the sweep must see it.
    desk.session.flag(alone(1, ids[1], Pick), false).unwrap();
    let sweep = Sweep {
        ids: ids.clone(),
        ..Sweep::default()
    };
    desk.session.sweep(sweep).unwrap();
    assert!(matches!(desk.next(), Event::Saved { .. }));
    let Event::Swept {
        ids: swept,
        refused,
        error,
    } = desk.next()
    else {
        panic!("no sweep");
    };
    assert_eq!(swept, ids[..1]);
    assert!(refused.is_empty() && error.is_none());
    let trashed = desk.ask(move |ws| ids.iter().map(|id| ws.is_trashed(id)).collect::<Vec<_>>());
    assert_eq!(trashed, [true, false, false]);
}

/// The cover of an open stack is rejected alone and swept. The next photo of the stack is its cover
/// then, in the timeline and in the pass, now and after the library is opened again.
#[test]
fn a_swept_cover_leaves_the_next_photo_as_the_cover() {
    let scratch = Scratch::new();
    let (mut ws, ids) = scratch.with_photos(3);
    burst(&mut ws, &ids);
    let mut pass = pass_over(&ws);
    pass.expand_stack();
    let desk = Desk::new(ws);
    let given = verdict(&mut pass, Reject);
    let serial = given.serial;
    desk.session.flag(given, false).unwrap();
    desk.settle(&mut pass, serial);
    assert_eq!(pass.sweep_candidates(), ids[..1]);
    assert_eq!(swept(&desk, &ids, false).0, ids[..1]);
    let covers = |ws: &Workspace| {
        let catalogue = Catalogue::read(ws);
        (catalogue.timeline().to_vec(), pass_over(ws).steps().len())
    };
    let expected = (vec![ids[1]], 1);
    let read = desk.ask(move |ws| covers(ws));
    assert_eq!(read, expected);
    drop(desk.session);
    assert_eq!(covers(&scratch.open()), expected);
}

/// Ask for a sweep of `ids`, and hear how it went.
fn swept(
    desk: &Desk,
    ids: &[Uuid],
    confirmed: bool,
) -> (Vec<Uuid>, Vec<Refused>, Option<WriteError>) {
    let sweep = Sweep {
        ids: ids.to_vec(),
        confirmed,
        ..Sweep::default()
    };
    desk.session.sweep(sweep).unwrap();
    match desk.next() {
        Event::Swept {
            ids,
            refused,
            error,
        } => (ids, refused, error),
        event => panic!("{event:?}"),
    }
}

fn in_trash(desk: &Desk, ids: &[Uuid]) -> usize {
    let ids = ids.to_vec();
    desk.ask(move |ws| ids.iter().filter(|id| ws.is_trashed(id)).count())
}

/// A file that cannot go to the trash with its photo is named by a sweep, in the session and in the
/// command alike.
#[test]
fn a_sweep_names_a_file_that_stays_out_of_the_trash() {
    let attached = |scratch: &Scratch| {
        let (mut ws, ids) = scratch.with_photos(2);
        let (photo, file) = (ids[0], ids[1]);
        ws.set_attachment(&file, Some(photo)).unwrap();
        ws.set_cull(&photo, Reject).unwrap();
        ws.hold_newer(vec![file]);
        (ws, photo, file)
    };
    let scratch = Scratch::new();
    let (ws, photo, file) = attached(&scratch);
    let desk = Desk::new(ws);
    let (gone, refused, error) = swept(&desk, &[photo], false);
    assert_eq!((gone, error.is_none()), (vec![photo], true));
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].asset_id, file);

    let scratch = Scratch::new();
    let (mut ws, photo, file) = attached(&scratch);
    let request = crate::cull::CullRequest {
        sweep: true,
        ..Default::default()
    };
    let languages = Languages::new(["en"]).unwrap();
    let places = Places {
        finder: &(),
        languages: &languages,
    };
    let summary = crate::cull::apply(&mut ws, &request, places).unwrap();
    assert_eq!(summary.swept, [photo]);
    let left: Vec<Uuid> = summary.refused.iter().map(|left| left.asset_id).collect();
    assert_eq!(left, [file]);
    assert!(summary.refused[0].reason.contains(&photo.to_string()));
}

#[test]
fn a_sweep_leaves_a_photo_this_device_may_not_change() {
    let scratch = Scratch::new();
    let (mut ws, ids) = scratch.with_photos(2);
    for id in &ids {
        ws.set_cull(id, Reject).unwrap();
    }
    ws.hold_newer(vec![ids[1]]);
    let desk = Desk::new(ws);
    let (gone, refused, error) = swept(&desk, &ids, false);
    assert_eq!(gone, ids[..1]);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].asset_id, ids[1]);
    assert!(error.is_none());
    assert_eq!(in_trash(&desk, &ids), 1);
}

#[test]
fn a_verdict_and_a_sweep_over_the_cap_wait_for_a_word_from_the_user() {
    let scratch = Scratch::new();
    let (ws, ids) = scratch.with_photos(3);
    let desk = Desk::with_cap(ws, 2);
    let reject = |serial| Verdict {
        serial,
        give: Reject.into(),
        stacks: vec![],
        targets: ids.clone(),
    };
    desk.session.flag(reject(1), false).unwrap();
    let Event::NotSaved { stored, error, .. } = desk.next() else {
        panic!("nobody agreed to that many");
    };
    assert!(stored.is_empty());
    assert!(matches!(error, WriteError::OverCap { changes: 3 }));
    assert_eq!(desk.flags(&ids), [Neutral; 3]);
    desk.session.flag(reject(2), true).unwrap();
    assert!(matches!(desk.next(), Event::Saved { serial: 2, .. }));

    let (gone, _, error) = swept(&desk, &ids, false);
    assert!(gone.is_empty());
    assert!(matches!(error, Some(WriteError::OverCap { changes: 3 })));
    assert_eq!(in_trash(&desk, &ids), 0);
    let (gone, _, error) = swept(&desk, &ids, true);
    assert_eq!((gone.len(), error.is_none()), (3, true));
}

/// It stops in the first of its two batches, at the index. The photos of that batch are in the trash
/// all the same, so they are told of.
#[test]
fn a_sweep_that_stops_part_way_tells_every_photo_in_the_trash() {
    let scratch = Scratch::new();
    let (mut ws, mut ids) = scratch.with_photos(CULL_BATCH + 1);
    let flags = ids.iter().map(|id| (*id, Reject)).collect();
    ws.write_cull(&flags, |_| {}).unwrap();
    let desk = Desk::new(ws);
    // Batches are filled in the order of the ids.
    ids.sort();
    break_index(&scratch, Some(ids[0]));
    let (gone, _, error) = swept(&desk, &ids, false);
    let failed = matches!(error, Some(WriteError::Library(LifecycleError::Db(_))));
    assert!(failed, "{error:?}");
    assert_eq!(gone, ids[..CULL_BATCH]);
    assert_eq!(in_trash(&desk, &ids), CULL_BATCH);

    mend_index(&scratch);
    let (rest, _, error) = swept(&desk, &ids, false);
    assert!(error.is_none());
    assert_eq!(rest, ids[CULL_BATCH..]);
}

// ── The end ──────────────────────────────────────────────────────────────────

/// Closing writes what was asked before it, and the library is free when the end is heard of.
#[test]
fn closing_writes_what_was_asked_and_gives_the_library_back() {
    let scratch = Scratch::new();
    let (ws, ids) = scratch.with_photos(3);
    let library = scratch.library();
    let (heard, reopened) = mpsc::channel();
    let session = Session::start(ws, move |event| {
        if matches!(event, Event::Ended) {
            let ws = crate::testing::open(&library);
            heard.send(ws.assets_by_cull(Pick).len()).unwrap();
        }
    });
    let session = session.unwrap();
    for (serial, id) in (1..).zip(&ids) {
        session.flag(alone(serial, *id, Pick), false).unwrap();
    }
    session.close();
    assert_eq!(reopened.try_recv(), Ok(3));
}

#[test]
fn a_crash_of_the_thread_is_heard_of() {
    let scratch = Scratch::new();
    let (ws, ids) = scratch.with_photos(1);
    let desk = Desk::new(ws);
    desk.session.run(|_| panic!("a task that crashes")).unwrap();
    assert!(matches!(desk.next(), Event::Ended));
    // The thread may take a moment to let go of its inbox: until then a job is taken and lost, which
    // is why an outcome is only believed when it is heard of.
    let _ = desk.session.flag(alone(1, ids[0], Pick), false);
    desk.session.close();
    assert_eq!(scratch.open().cull_flag(&ids[0]), Neutral);
}

// ── Import ───────────────────────────────────────────────────────────────────

fn import_of(folder: &Path) -> Import {
    Import {
        sources: vec![folder.to_path_buf()],
        ..Import::default()
    }
}

/// Files `new/0.jpg` and on, in a folder.
fn folder(scratch: &Scratch, files: usize) -> PathBuf {
    for n in 0..files {
        scratch.photo(&format!("new/{n}.jpg"));
    }
    scratch.path("new")
}

/// Verdicts given while files are imported are saved between them, not after them.
#[test]
fn a_pass_goes_on_while_an_import_runs() {
    let scratch = Scratch::new();
    let (ws, ids) = scratch.with_photos(1);
    let new = folder(&scratch, 6);
    let (heard, events) = mpsc::channel();
    let (go, gate) = mpsc::channel::<()>();
    let session = Session::start(ws, move |event| {
        let started = matches!(
            event,
            Event::ImportProgress(ImportProgressEvent::CandidateStarted { index: 0, .. })
        );
        heard.send(event).unwrap();
        if started {
            // Hold the import at its first file until the verdict was given.
            gate.recv().unwrap();
        }
    });
    let session = session.unwrap();
    session.import(import_of(&new)).unwrap();
    assert_eq!(
        session.import(import_of(&new)).err(),
        Some(ImportRefused::Running)
    );
    let mut order = Vec::new();
    for event in &events {
        match event {
            Event::ImportPlanned(counts) => assert_eq!(counts.to_import, 6),
            Event::ImportProgress(ImportProgressEvent::CandidateStarted { index: 0, .. }) => {
                session.flag(alone(1, ids[0], Reject), false).unwrap();
                go.send(()).unwrap();
            }
            Event::ImportProgress(ImportProgressEvent::CandidateCompleted { .. }) => {
                order.push("file");
            }
            Event::Saved { stored, .. } => {
                assert_eq!(stored[0].now.flag, Reject);
                order.push("flag");
            }
            Event::ImportFinished { outcome, cancelled } => {
                assert_eq!(outcome.unwrap().imported_count(), 6);
                assert!(!cancelled);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(order[..3], ["file", "flag", "file"]);
    assert_eq!(order.len(), 7);
    session.import(import_of(&new)).expect("the next may start");
    session.close();
    let ws = scratch.open();
    assert_eq!(ws.asset_ids().len(), 7);
    assert_eq!(ws.cull_flag(&ids[0]), Reject);
}

#[test]
fn a_cancelled_import_keeps_what_it_has_and_the_session_goes_on() {
    let scratch = Scratch::new();
    let (ws, ids) = scratch.with_photos(1);
    let new = folder(&scratch, 4);
    let (heard, events) = mpsc::channel();
    let (give, token) = mpsc::channel::<CancellationToken>();
    let session = Session::start(ws, move |event| {
        if let Event::ImportProgress(ImportProgressEvent::CandidateCompleted { index: 1, .. }) =
            event
        {
            token.recv().unwrap().cancel();
        }
        heard.send(event).unwrap();
    });
    let session = session.unwrap();
    give.send(session.import(import_of(&new)).unwrap()).unwrap();
    let finished = events.iter().find_map(|event| match event {
        Event::ImportFinished { outcome, cancelled } => Some((outcome, cancelled)),
        _ => None,
    });
    let (outcome, cancelled) = finished.unwrap();
    assert_eq!(outcome.unwrap().imported_count(), 2);
    assert!(cancelled);
    session.flag(alone(1, ids[0], Pick), false).unwrap();
    assert!(matches!(events.recv(), Ok(Event::Saved { .. })));
    session.close();
    assert_eq!(scratch.open().asset_ids().len(), 3);
}

/// What a user wrote on a photo.
#[derive(Debug, PartialEq)]
struct Written {
    caption: Option<String>,
    labels: BTreeSet<String>,
    stars: Option<u8>,
}

/// [`Written`] of every photo, by the digest of its original.
fn written(ws: &Workspace) -> BTreeMap<String, Written> {
    let of = |id: &Uuid| {
        let sidecar = &ws.asset(id).expect("a photo").sidecar;
        let written = Written {
            caption: sidecar.caption.get().cloned(),
            labels: sidecar.tags_user.value(),
            stars: sidecar.rating.get().copied(),
        };
        (sidecar.hash.to_string(), written)
    };
    ws.asset_ids().iter().map(of).collect()
}

/// The files that carry the metadata are read, and are no photos of their own.
#[test]
fn an_export_is_imported_with_its_captions_labels_and_ratings() {
    let old = Scratch::new();
    let (mut ws, ids) = old.with_photos(2);
    ws.set_caption(&ids[0], "Dinner").unwrap();
    ws.tag_add(&ids[0], "Family").unwrap();
    ws.tag_add(&ids[0], "Food").unwrap();
    ws.set_rating(&ids[0], 4).unwrap();
    let mut options = ExportOptions::archive(Selection::Library);
    options.container = Container::Folder;
    let languages = Languages::new(["en"]).unwrap();
    let places = Places {
        finder: &(),
        languages: &languages,
    };
    let out = old.path("leaving");
    let plan = ws.plan_export(options, out.clone(), places).unwrap();
    let go_on = &mut |_: export::Event<'_>| ControlFlow::Continue(());
    let report = ws.export(&plan, &mut OriginalsHere, go_on).unwrap();
    // Each photo with its JSON and XMP sidecars.
    assert_eq!((report.files, report.is_complete()), (6, true));

    let new = Scratch::new();
    let desk = Desk::new(new.create());
    desk.session.import(import_of(&out)).unwrap();
    let Event::ImportFinished { outcome, .. } = desk.next() else {
        panic!("no end of the import");
    };
    let summary = outcome.unwrap();
    assert_eq!((summary.outcomes.len(), summary.imported_count()), (2, 2));
    desk.session.close();

    let expected = written(&ws);
    assert_eq!(expected.len(), 2);
    assert_eq!(written(&new.open()), expected);
}

/// It is told as a source that is gone, so that the import can go on once it is back.
#[test]
fn a_source_that_is_not_there_is_told_and_does_not_stop_the_session() {
    let scratch = Scratch::new();
    let desk = Desk::new(scratch.create());
    for _ in 0..2 {
        let missing = scratch.path("nowhere");
        desk.session.import(import_of(&missing)).unwrap();
        let Event::ImportFinished { outcome, cancelled } = desk.next() else {
            panic!("no end of the import");
        };
        let gone = ImportFailure::SourceGone(SourceGone(missing, None));
        assert_eq!(outcome.unwrap_err(), gone);
        assert!(!cancelled);
    }
}

/// Without an end of it, no import could start again in this session.
#[test]
fn an_import_whose_planning_crashes_is_over_and_the_next_may_start() {
    let scratch = Scratch::new();
    let desk = Desk::new(scratch.create());
    let token = CancellationToken::new();
    *lock(&desk.session.running) = Some(token.clone());
    plan_apart(&token, &desk.session.jobs, || panic!("a file that crashes")).unwrap();
    let Event::ImportFinished { outcome, cancelled } = desk.next() else {
        panic!("no end of the import");
    };
    assert!(outcome.is_err() && !cancelled);
    let new = folder(&scratch, 1);
    desk.session.import(import_of(&new)).unwrap();
    let Event::ImportFinished { outcome, .. } = desk.next() else {
        panic!("no end of the import");
    };
    assert_eq!(outcome.unwrap().imported_count(), 1);
}

/// The outcome of `import`, waited for.
fn imported(desk: &Desk, import: Import) -> Result<ImportExecutionSummary, ImportFailure> {
    desk.session.import(import).unwrap();
    let Event::ImportFinished { outcome, .. } = desk.next() else {
        panic!("no end of the import");
    };
    outcome
}

/// The options of `capsule import`, in a session.
#[test]
fn an_import_leaves_out_makes_albums_and_flags_as_it_is_told() {
    let scratch = Scratch::new();
    for name in ["new/loose.jpg", "new/Trip/a.jpg", "new/Trip/clip.mov"] {
        scratch.photo(name);
    }
    let desk = Desk::new(scratch.create());
    let import = || Import {
        exclusions: Exclusions::new(&["*.mov"]).unwrap(),
        folders_as_albums: true,
        config: ImportConfig {
            cull: Pick,
            ..ImportConfig::default()
        },
        ..import_of(&scratch.path("new"))
    };
    let summary = imported(&desk, import()).unwrap();
    assert_eq!((summary.imported_count(), summary.excluded_count()), (2, 1));
    let albums = desk.ask(|ws| {
        let mut albums = Vec::new();
        for id in ws.asset_ids() {
            assert_eq!(ws.cull_flag(&id), Pick);
            for album in ws.photo_albums(&id) {
                albums.push(ws.album_name(&album).unwrap().to_owned());
            }
        }
        albums.sort();
        albums
    });
    assert_eq!(albums, ["Imports", "Trip"]);

    // Two albums of the folder's name: nothing says which is meant.
    desk.ask(|ws| ws.create_album("Trip").map(|_| ())).unwrap();
    let refused = imported(&desk, import()).unwrap_err();
    assert!(matches!(refused, ImportFailure::Folder(_)), "{refused}");
}

/// Going on after a stop does not read again what the library holds already.
#[test]
fn an_import_that_skips_unchanged_files_goes_by_their_size_and_time() {
    let scratch = Scratch::new();
    let new = folder(&scratch, 2);
    let desk = Desk::new(scratch.create());
    assert_eq!(
        imported(&desk, import_of(&new)).unwrap().imported_count(),
        2
    );
    // Other bytes of the same size and time, which only reading them shows.
    let file = std::fs::File::options().write(true).open(new.join("0.jpg"));
    let mut file = file.unwrap();
    let time = file.metadata().unwrap().modified().unwrap();
    std::io::Write::write_all(&mut file, b"\xFF\xD8\xFF\xD9 NEW").unwrap();
    file.set_modified(time).unwrap();
    drop(file);
    for (skip_unchanged, found) in [(true, 0), (false, 1)] {
        let import = Import {
            skip_unchanged,
            ..import_of(&new)
        };
        assert_eq!(imported(&desk, import).unwrap().imported_count(), found);
    }
}

#[test]
fn why_an_import_ended_is_told_by_kind() {
    type Cause = Box<dyn std::error::Error + Send + Sync>;
    let gone = SourceGone("/mnt/nas".into(), None);
    let library = capsule_library::library::LibraryGone("/mnt/usb".into());
    let found = ExportFound {
        exports: Vec::new(),
        loose: Vec::new(),
    };
    let space = NotEnoughSpace {
        needed: 2,
        available: 1,
        no_more_files: false,
    };
    for (cause, failure) in [
        (Cause::from(gone.clone()), ImportFailure::SourceGone(gone)),
        (Cause::from(space), ImportFailure::NoSpace(space)),
        (Cause::from(found.clone()), ImportFailure::Export(found)),
        (
            Cause::from(library.clone()),
            ImportFailure::LibraryGone(library),
        ),
        ("else".into(), ImportFailure::Other("else".to_owned())),
    ] {
        let failure_of = ImportFailure::from(cause);
        assert_eq!(failure_of, failure);
        // Once the disk it names is back or has room, the same import goes on.
        let is_of_a_disk = !matches!(failure, ImportFailure::Other(_) | ImportFailure::Export(_));
        assert_eq!(failure_of.can_go_on(), is_of_a_disk);
    }
}

/// What is asked meanwhile is done between two photos, and a photo that went to the trash meanwhile
/// gets no picture.
#[test]
fn missing_pictures_are_made_beside_a_pass() {
    let scratch = Scratch::new();
    let mut ws = scratch.create();
    let album = ws.default_album_id();
    let ids = [900, 1000, 1100].map(|width| {
        let photo = scratch.path(&format!("{width}.png"));
        std::fs::write(&photo, png(width, 600)).unwrap();
        ws.import_asset(album, &photo).unwrap()
    });
    std::fs::remove_dir_all(scratch.library().join("derivatives")).unwrap();
    let (heard, events) = mpsc::channel();
    let (go, gate) = mpsc::channel::<()>();
    let session = Session::start(ws, move |event| {
        let found = matches!(event, Event::PicturesProgress(MissingEvent::Found(_)));
        heard.send(event).unwrap();
        if found {
            // Hold the run before its first photo until the photo was swept. The next one is not
            // held, because nobody is there to let it go.
            let _ = gate.recv();
        }
    });
    let session = session.unwrap();
    session.make_pictures(Vec::new, |_| ()).unwrap();
    assert_eq!(
        session.make_pictures(Vec::new, |_| ()).err(),
        Some(ImportRefused::Running)
    );
    let mut order = Vec::new();
    for event in &events {
        match event {
            Event::PicturesProgress(MissingEvent::Found(found)) => {
                assert_eq!(found, 3);
                assert!(session.is_reading_for_pictures());
                session.flag(alone(1, ids[1], Reject), false).unwrap();
                let ids = vec![ids[1]];
                let swept = Sweep {
                    ids,
                    ..Sweep::default()
                };
                session.sweep(swept).unwrap();
                go.send(()).unwrap();
            }
            Event::PicturesProgress(MissingEvent::Done(_)) => order.push("photo"),
            Event::Saved { .. } => order.push("flag"),
            Event::Swept { ids: swept, .. } => {
                assert_eq!(swept, [ids[1]]);
                order.push("sweep");
            }
            Event::PicturesMade { outcome, cancelled } => {
                let made = outcome.unwrap();
                assert_eq!((made.thumbnails, made.elsewhere, made.remaining), (2, 1, 0));
                assert!(!cancelled);
                assert!(!session.is_reading_for_pictures());
                break;
            }
            event => panic!("{event:?}"),
        }
    }
    assert_eq!(order, ["flag", "sweep", "photo", "photo", "photo"]);
    drop(go);
    let stop = session
        .make_pictures(Vec::new, |_| ())
        .expect("the next may start");
    stop.cancel();
    session.close();
    assert_eq!(scratch.open().cull_flag(&ids[1]), Reject);
}

/// A window that is closed waits for the photo that is read, which is none after a crash.
#[test]
fn a_crash_while_pictures_are_made_leaves_none_to_wait_for() {
    let scratch = Scratch::new();
    let mut ws = scratch.create();
    let album = ws.default_album_id();
    let photo = scratch.path("0.png");
    std::fs::write(&photo, png(900, 600)).unwrap();
    ws.import_asset(album, &photo).unwrap();
    std::fs::remove_dir_all(scratch.library().join("derivatives")).unwrap();
    let (heard, events) = mpsc::channel();
    let (go, gate) = mpsc::channel::<()>();
    let session = Session::start(ws, move |event| {
        let found = matches!(event, Event::PicturesProgress(MissingEvent::Found(_)));
        heard.send(event).unwrap();
        if found {
            let _ = gate.recv();
        }
    });
    let session = session.unwrap();
    session.make_pictures(Vec::new, |_| ()).unwrap();
    for event in &events {
        match event {
            Event::PicturesProgress(MissingEvent::Found(1)) => {
                assert!(session.is_reading_for_pictures());
                session.run(|_| panic!("a task that crashes")).unwrap();
                go.send(()).unwrap();
            }
            Event::Ended => break,
            event => panic!("{event:?}"),
        }
    }
    assert!(!session.is_reading_for_pictures());
}

/// Somebody waits for an import, and nobody for the pictures: they stop, and what is asked after the
/// import is done as before.
#[test]
fn the_making_of_pictures_gives_way_to_an_import() {
    let scratch = Scratch::new();
    let mut ws = scratch.create();
    let album = ws.default_album_id();
    let ids = [900, 1000].map(|width| {
        let photo = scratch.path(&format!("{width}.png"));
        std::fs::write(&photo, png(width, 600)).unwrap();
        ws.import_asset(album, &photo).unwrap()
    });
    std::fs::remove_dir_all(scratch.library().join("derivatives")).unwrap();
    let new = scratch.path("new");
    std::fs::create_dir(&new).unwrap();
    std::fs::write(new.join("0.png"), png(1200, 600)).unwrap();
    let (heard, events) = mpsc::channel();
    let (go, gate) = mpsc::channel::<()>();
    let session = Session::start(ws, move |event| {
        let found = matches!(event, Event::PicturesProgress(MissingEvent::Found(_)));
        heard.send(event).unwrap();
        if found {
            let _ = gate.recv();
        }
    });
    let session = session.unwrap();
    let stop = session.make_pictures(Vec::new, |_| ()).unwrap();
    let mut order = Vec::new();
    for event in &events {
        match event {
            Event::PicturesProgress(MissingEvent::Found(_)) => {
                session.flag(alone(1, ids[0], Pick), false).unwrap();
                session.import(import_of(&new)).unwrap();
                assert!(stop.is_cancelled());
                let refused = session.make_pictures(Vec::new, |_| ()).err();
                assert_eq!(refused, Some(ImportRefused::Running));
                go.send(()).unwrap();
            }
            Event::PicturesProgress(MissingEvent::Done(_)) => panic!("a photo after the stop"),
            Event::Saved { .. } => order.push("flag"),
            Event::PicturesMade { outcome, cancelled } => {
                assert!(cancelled);
                assert_eq!(outcome.unwrap().remaining, 2);
                order.push("pictures");
            }
            Event::ImportPlanned(_) | Event::ImportProgress(_) => {}
            Event::ImportFinished { outcome, cancelled } => {
                assert!(!cancelled);
                assert_eq!(outcome.unwrap().imported_count(), 1);
                break;
            }
            event => panic!("{event:?}"),
        }
    }
    assert_eq!(order, ["flag", "pictures"]);
    session
        .make_pictures(Vec::new, |_| ())
        .expect("the import is over");
}
