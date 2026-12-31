//! A pseudo-terminal for the real `capsule` binary.

use std::fs::File;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

/// How long one look at the terminal waits for the command to write something.
const LOOK_MILLIS: libc::c_int = 5;

/// The two ends of a new pseudo-terminal: the test's, and the command's.
pub(crate) fn terminal() -> (File, OwnedFd) {
    let (mut ours, mut theirs) = (-1, -1);
    // SAFETY: `openpty` writes two descriptors it opened into the two out-parameters, and the null
    // name, termios and winsize pointers are documented as "not wanted".
    let opened = unsafe {
        libc::openpty(
            &raw mut ours,
            &raw mut theirs,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: both descriptors were just opened by `openpty` and nothing else owns them.
    unsafe { (File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) }
}

/// Whether `terminal` has something to read, or was closed at its other end, within [`LOOK_MILLIS`].
pub(crate) fn is_readable(terminal: &File) -> bool {
    let mut looked_at = libc::pollfd {
        fd: terminal.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the pointer is to one `pollfd`, which is as many as the count says.
    unsafe { libc::poll(&raw mut looked_at, 1, LOOK_MILLIS) > 0 }
}
