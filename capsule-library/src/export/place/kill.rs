//! Killing a run at a step of its file writing, for tests.

use std::cell::Cell;

thread_local! {
    static LEFT: Cell<Option<usize>> = const { Cell::new(None) };
    static SKIPPED: Cell<usize> = const { Cell::new(0) };
}

/// What the panic of a killed run says.
pub(in crate::export) struct Killed;

pub(in crate::export) fn step() {
    match LEFT.get() {
        Some(0) => {
            LEFT.set(None);
            std::panic::resume_unwind(Box::new(Killed));
        }
        left => LEFT.set(left.map(|left| left - 1)),
    }
}

pub(in crate::export) fn ways_skipped() -> usize {
    SKIPPED.get()
}

/// Run `run`, which is killed at its step `at` if it has that many. `skipped` ways of moving
/// a file are not there.
pub(in crate::export) fn killed_at<T>(
    at: usize,
    skipped: usize,
    run: impl FnOnce() -> T,
) -> Option<T> {
    LEFT.set(Some(at));
    SKIPPED.set(skipped);
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    LEFT.set(None);
    SKIPPED.set(0);
    match ended {
        Ok(ended) => Some(ended),
        Err(why) if why.is::<Killed>() => None,
        Err(why) => std::panic::resume_unwind(why),
    }
}
