//! How often a folder is listed on this thread, and a way to have it listed for each question.

use std::cell::Cell;
use std::io;

thread_local! {
    static LISTED: Cell<usize> = const { Cell::new(0) };
    static KEEPS: Cell<bool> = const { Cell::new(true) };
    static PASSES: Cell<Option<usize>> = const { Cell::new(None) };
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

/// Let only the next `passes` entries of listings through, and fail those after them. `None` lets all
/// through again.
pub(super) fn fail_after(passes: Option<usize>) {
    PASSES.set(passes);
}

/// `entry`, unless the entries that are let through are used up.
pub(super) fn pass<T>(entry: T) -> io::Result<T> {
    match PASSES.get() {
        Some(0) => Err(io::Error::from_raw_os_error(5)),
        left => {
            PASSES.set(left.map(|left| left - 1));
            Ok(entry)
        }
    }
}
