//! A clock that a test moves on, so that it does not wait for files to settle.

use std::cell::Cell;

thread_local! {
    static AHEAD: Cell<i64> = const { Cell::new(0) };
}

pub(super) fn ahead() -> i64 {
    AHEAD.get()
}

/// Do `work` as if it were a minute later: what was written before is settled.
pub(in crate::lifecycle) fn a_minute_later<T>(work: impl FnOnce() -> T) -> T {
    let before = AHEAD.replace(AHEAD.get() + 60_000_000_000);
    let done = work();
    AHEAD.set(before);
    done
}
