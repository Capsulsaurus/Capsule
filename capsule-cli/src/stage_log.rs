//! `capsule import --stage-log`: every stage of every imported file, one JSON object per line
//! (SSoT: development/performance M7).

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use capsule_library::import::{ImportStage, StageEvent, StageObserver};

/// Writes each event to a file as it happens. Times count from the log's creation.
#[derive(Debug)]
pub struct StageLog {
    opened: Instant,
    out: Mutex<BufWriter<File>>,
}

impl StageLog {
    /// Create the log. An existing file is refused, so a mistyped path costs nothing.
    ///
    /// # Errors
    ///
    /// The file exists or cannot be created.
    pub fn create(path: &Path) -> std::io::Result<Self> {
        Ok(Self {
            opened: Instant::now(),
            out: Mutex::new(BufWriter::new(File::create_new(path)?)),
        })
    }
}

impl StageObserver for StageLog {
    fn now(&self) -> Duration {
        self.opened.elapsed()
    }

    fn stage(&self, event: StageEvent) {
        let mut out = self.out.lock().unwrap_or_else(PoisonError::into_inner);
        let written = serde_json::to_writer(&mut *out, &event)
            .map_err(std::io::Error::from)
            .and_then(|()| out.write_all(b"\n"))
            .and_then(|()| match event.stage {
                ImportStage::Done | ImportStage::Failed => out.flush(),
                _ => Ok(()),
            });
        if let Err(error) = written {
            tracing::warn!(%error, "import: a stage could not be logged");
        }
    }
}
