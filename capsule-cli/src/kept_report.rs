//! The report of an import as the library keeps it (SSoT: import/pipeline § Import Record, rule J7).
//!
//! What an import prints is gone with its terminal, or with the program it was piped into, which
//! Ctrl-C ends too. So the same lines go into a file of the library first, and below them every file
//! of the run by name. The terminal names only the first few.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

use capsule_library::import::ImportRecords;
use colored::{ColoredString, Colorize as _};
use uuid::Uuid;

use crate::output::{reader_is_gone, say, tell};

/// What is kept of a run.
pub(crate) struct Kept<'a> {
    /// The run. `None` for one that never began, of which nothing is kept.
    pub(crate) run_id: Option<Uuid>,
    /// What was asked for, in one line.
    pub(crate) about: String,
    /// What is printed.
    pub(crate) lines: &'a [ColoredString],
    /// The imported files that were not checked for damage.
    pub(crate) not_checked: &'a [PathBuf],
    /// Every file with what became of it.
    pub(crate) files: Vec<String>,
}

impl Kept<'_> {
    fn text(&self, run_id: Uuid, ended: &str) -> String {
        let mut text = format!("{}\nRun {run_id}, ended {ended}\n\n", self.about);
        for line in self.lines {
            // Without its colour.
            let _ = writeln!(text, "{}", &**line);
        }
        if !self.not_checked.is_empty() {
            text.push_str("\nNot checked for damage:\n");
            for path in self.not_checked {
                let _ = writeln!(text, "  {}", path.display());
            }
        }
        if !self.files.is_empty() {
            text.push_str("\nEvery file:\n");
            for file in &self.files {
                let _ = writeln!(text, "{file}");
            }
        }
        text
    }

    /// Keep it in the library at `root`, and return where. An import that did its work is no failure
    /// because its report could not be kept: [`print()`] tells of it. `None` when there is no run.
    pub(crate) fn keep(&self, root: &Path) -> Option<io::Result<PathBuf>> {
        let run_id = self.run_id?;
        let ended = jiff::Timestamp::now().strftime("%Y-%m-%d %H:%M:%S UTC");
        let text = self.text(run_id, &ended.to_string());
        let kept = ImportRecords::of(root).keep_report(run_id, &text);
        if let Err(error) = &kept {
            tracing::warn!(%run_id, %error, "import: the report was not kept");
        }
        Some(kept)
    }
}

/// The file in `kept`, for the document of a run.
pub(crate) fn file_of(kept: Option<&io::Result<PathBuf>>) -> Option<String> {
    let path = kept?.as_ref().ok()?;
    Some(path.display().to_string())
}

/// Print the `lines` of a report, on stderr when nobody reads stdout any more, and then where it is
/// `kept`. That goes to stderr, which is the terminal also where stdout is piped.
pub(crate) fn print(lines: &[ColoredString], kept: Option<&io::Result<PathBuf>>) {
    for line in lines {
        say(line);
    }
    if reader_is_gone() {
        tell("Nothing reads the output of this command any more, so its report follows here.");
        for line in lines {
            tell(line);
        }
    }
    match kept {
        None => {}
        Some(Ok(path)) => tell(format!(
            "The whole report is in {}. 'capsule imports report' prints it again.",
            path.display()
        )),
        Some(Err(error)) => {
            let what = format!("The report of this import could not be kept in a file: {error}");
            tell(what.yellow());
        }
    }
}

#[cfg(test)]
mod tests;
