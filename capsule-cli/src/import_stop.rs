//! Ctrl-C during `capsule import` (SSoT: import/pipeline § Execute, rule E11).
//!
//! The first one ends the run after the file in hand, so that it can report what it did. The second
//! ends the process at once, which costs no more than a crash does. Before and after the files are
//! imported nothing has to be finished, so there Ctrl-C ends the process at once as it always does, and
//! what is left to do is to take the live line off the terminal.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use capsule_library::import::CancellationToken;

use crate::failure::{self, Failure};
use crate::output::{live_over, tell_aside};
use crate::run_log;

/// The status a shell gives a process that Ctrl-C ended.
const INTERRUPTED: u8 = 130;

/// The stop of one import run.
#[derive(Clone, Default)]
pub(crate) struct ImportStopper {
    /// What the executor asks between files.
    pub(crate) cancel: CancellationToken,
    /// Whether files are being imported.
    importing: Arc<AtomicBool>,
    /// Whether Ctrl-C is heard.
    listens: Arc<AtomicBool>,
}

impl ImportStopper {
    /// The files are imported from here on. Must be called on a runtime.
    pub(crate) fn begin(&self, json: bool) {
        self.importing.store(true, Ordering::Relaxed);
        self.listen(json);
    }

    /// Hear Ctrl-C from here on, which ends the process at once until the import
    /// [`begins`](Self::begin). Must be called on a runtime.
    pub(crate) fn listen(&self, json: bool) {
        if self.listens.swap(true, Ordering::Relaxed) {
            return;
        }
        let stopper = self.clone();
        tokio::spawn(async move {
            let ended = stopper.ended(tokio::signal::ctrl_c, || {
                tell_aside("Stopping after the file in hand. Press Ctrl-C again to stop at once.");
            });
            match ended.await {
                Ended::Late => {}
                Ended::CutOff => {
                    let cut_off = Failure::partial(
                        "The import was cut off; run the same command again to go on.",
                    );
                    failure::exit(json, &cut_off)
                }
            }
            live_over();
            run_log::end(INTERRUPTED);
            std::process::exit(INTERRUPTED.into());
        });
    }

    /// The last file is imported or the run has stopped.
    pub(crate) fn end(&self) {
        self.importing.store(false, Ordering::Relaxed);
    }

    /// Return when the process is to end. The first interrupt that `next` hears during the import
    /// is told to `stopping` and stops the run instead.
    async fn ended<F, Fut>(&self, mut next: F, stopping: impl Fn()) -> Ended
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = std::io::Result<()>>,
    {
        loop {
            if let Err(error) = next().await {
                tracing::warn!(%error, "import: Ctrl-C cannot be heard");
                return std::future::pending().await;
            }
            if !self.importing.load(Ordering::Relaxed) {
                return Ended::Late;
            }
            if self.cancel.is_cancelled() {
                return Ended::CutOff;
            }
            tracing::info!("import: stopping after the file in hand");
            self.cancel.cancel();
            stopping();
        }
    }
}

/// Which interrupt ends the process.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    /// The second one during the import.
    CutOff,
    /// One before or after the import.
    Late,
}

#[cfg(test)]
mod tests;
