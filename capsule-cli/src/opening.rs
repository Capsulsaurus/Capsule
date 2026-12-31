//! What the CLI says while a library takes long to open: the first time on a disk that seeks, and
//! after all its files were copied or restored.

use std::time::{Duration, Instant};

use capsule_library::lifecycle::OpenProgress;

use crate::output::tell;

/// How long an open may take without a word.
const QUIET: Duration = Duration::from_secs(3);

/// How often it says how far it is after that.
const EVERY: Duration = Duration::from_secs(10);

/// What to do about it, said once.
const HINT_KEPT: &str = "This library is read from its files, which takes long on a hard disk. The next \
                    time is faster. Ctrl-C stops it, and the next command goes on from there.";

/// The same where nothing of it is kept, so that neither is true.
const HINT: &str = "This library is read from its files, which takes long on a hard disk. The next \
                    time takes as long, because its disk or folder can keep no copy of the records.";

/// Prints how far an open is to stderr, so that the document of `--json` stays by itself.
pub(crate) fn told() -> impl FnMut(OpenProgress) {
    let begun = Instant::now();
    let mut opening = Opening::default();
    move |progress| {
        for line in opening.lines(progress, begun.elapsed()) {
            tell(&line);
        }
    }
}

/// What was said of an open so far.
#[derive(Debug, Default)]
struct Opening {
    /// Where the reading began, and when.
    read_from: Option<(usize, Duration)>,
    said: Option<Duration>,
    is_hinted: bool,
}

impl Opening {
    /// What there is to say of `progress`, which was made `after` the open began.
    fn lines(&mut self, progress: OpenProgress, after: Duration) -> Vec<String> {
        let (from, since) = match progress {
            OpenProgress::Listing { .. } => (0, Duration::ZERO),
            OpenProgress::Reading { done, .. } => *self.read_from.get_or_insert((done, after)),
        };
        if after < self.said.map_or(QUIET, |said| said + EVERY) {
            return Vec::new();
        }
        self.said = Some(after);
        let (line, hint) = match progress {
            OpenProgress::Listing { done, of } => {
                return vec![format!(
                    "Opening the library: looked at {done} of {of} files."
                )];
            }
            OpenProgress::Reading { done, of, is_kept } => {
                let millis = after.saturating_sub(since).as_millis().max(1);
                let rate = (done - from) as u128 * 1000 / millis;
                let line =
                    format!("Opening the library: {done} of {of} photos, {rate} each second.");
                (line, if is_kept { HINT_KEPT } else { HINT })
            }
        };
        let is_first = !std::mem::replace(&mut self.is_hinted, true);
        is_first
            .then(|| hint.to_owned())
            .into_iter()
            .chain([line])
            .collect()
    }
}

#[cfg(test)]
mod tests;
