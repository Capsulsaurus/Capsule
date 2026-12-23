//! Whether the blob root's device has failed a flush in this process.
//!
//! After an `fsync` reports an error the kernel may mark the lost pages clean, so a later `fsync`
//! can succeed over data that is gone. Nothing this process writes to the root afterwards can be
//! trusted, so the first failed flush marks the whole root and only a restart clears the mark
//! (design/transfer/index.md, F4). The blob store and the owner ledgers of one root share one
//! [`RootFaults`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The mark one blob root's writers share. Clones are the same mark.
#[derive(Debug, Clone, Default)]
pub struct RootFaults {
    degraded: Arc<AtomicBool>,
}

impl RootFaults {
    /// Record that a flush under the root failed.
    pub fn flush_failed(&self, operation: &'static str, error: &std::io::Error) {
        let first = !self.degraded.swap(true, Ordering::SeqCst);
        tracing::error!(
            operation,
            %error,
            first,
            "a flush of the blob root failed; the root is degraded and takes no writes until \
             the process restarts. Check the disk before restarting it"
        );
    }

    /// Forget the failure, as the next process does.
    #[cfg(test)]
    pub(super) fn clear(&self) {
        self.degraded.store(false, Ordering::SeqCst);
    }

    /// Whether a flush has failed since this process opened the root.
    #[must_use]
    pub fn degraded(&self) -> bool {
        self.degraded.load(Ordering::SeqCst)
    }
}
