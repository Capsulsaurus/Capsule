//! How often a folder is listed on this thread, and a way to have it listed for each question.

use std::cell::Cell;

thread_local! {
    static LISTED: Cell<usize> = const { Cell::new(0) };
    static KEEPS: Cell<bool> = const { Cell::new(true) };
}

pub(super) fn count() {
    LISTED.set(LISTED.get() + 1);
}

pub(super) fn keeps() -> bool {
    KEEPS.get()
}

/// What `work` gives, and how many listings it took.
pub(in crate::lifecycle) fn listings<T>(work: impl FnOnce() -> T) -> (T, usize) {
    let before = LISTED.get();
    let done = work();
    (done, LISTED.get() - before)
}

/// [`listings`] of `work` with nothing kept: a folder is listed for each question.
pub(in crate::lifecycle) fn listings_unkept<T>(work: impl FnOnce() -> T) -> (T, usize) {
    KEEPS.set(false);
    let done = listings(work);
    KEEPS.set(true);
    done
}
