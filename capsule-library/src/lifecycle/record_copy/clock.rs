//! A clock that a test moves on, so that it does not wait for files to settle, or stops, so that they
//! do not settle on a slow machine.

use std::cell::Cell;

thread_local! {
    static AHEAD: Cell<i64> = const { Cell::new(0) };
    static STOPPED: Cell<Option<i64>> = const { Cell::new(None) };
}

/// What the clock shows when it is `now`.
pub(super) fn shown(now: i64) -> i64 {
    STOPPED.get().unwrap_or(now).saturating_add(AHEAD.get())
}

/// Do `work` as if it took no time: nothing that it writes is settled at its end.
pub(super) fn in_no_time<T>(work: impl FnOnce() -> T) -> T {
    let before = STOPPED.replace(Some(super::now().saturating_sub(AHEAD.get())));
    let done = work();
    STOPPED.set(before);
    done
}

/// Do `work` as if it were a minute later: what was written before is settled.
pub(in crate::lifecycle) fn a_minute_later<T>(work: impl FnOnce() -> T) -> T {
    let before = AHEAD.replace(AHEAD.get() + 60_000_000_000);
    let done = work();
    AHEAD.set(before);
    done
}
