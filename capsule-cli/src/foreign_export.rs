//! What `capsule import` says when its sources hold another service's export that nobody said to read
//! as one (SSoT: import/pipeline § Scan & Extract, rule S12).

use std::path::{Path, PathBuf};

use capsule_app::import_report::foreign_export::{command, whole, word};
use capsule_library::import::{ExportFound, FoundExport};

/// Why the import of `sources` into `library` was refused, and the ways on. The export comes first in
/// them, because the library keeps what the first import said of a photo and skips the second.
pub(crate) fn ways_on(found: &ExportFound, sources: &[PathBuf], library: &Path) -> String {
    let mut said = vec![capitalised(&found.to_string())];
    if !found.loose.is_empty() {
        said.push(
            "Move each of the records that lie among other files, together with its photo, into a new folder \
             of their own. Make one for each folder they come from, so that no file writes over another of \
             the same name. On the same disk, moving copies nothing. Then run your command again: it names \
             the new folders as an export."
                .to_owned(),
        );
    }
    if let Some(command) = command(found, library) {
        let together = if found.exports.len() > 1 {
            ", all of it in one command"
        } else {
            ""
        };
        said.push(format!(
            "To keep what the records say, import the export as one{together}. It is copied, not moved, so \
             the library's disk needs room for all its photos and videos, and about a tenth more:\n  \
             {command}"
        ));
        let is_export = |source: &PathBuf| {
            let source = whole(source);
            found.exports.iter().any(|e| source.starts_with(&e.path))
        };
        if !sources.iter().all(is_export) {
            let patterns = found.exports.iter().filter_map(FoundExport::pattern);
            let left_out: Vec<String> = patterns
                .map(|pattern| format!("--exclude {}", word(&pattern)))
                .collect();
            said.push(format!(
                "After that, import the other files: run your command again with\n  {}\nKeep this order. Of \
                 a photo that is in both, the library keeps what the first import says of it.",
                left_out.join(" ")
            ));
        }
    }
    said.push(
        "If these are ordinary files to you, and what the records say does not matter, run your command \
         again with --as-files."
            .to_owned(),
    );
    said.join("\n")
}

fn capitalised(text: &str) -> String {
    let mut signs = text.chars();
    signs.next().map_or_default(|first| {
        let first: String = first.to_uppercase().collect();
        first + signs.as_str()
    })
}

#[cfg(test)]
mod tests;
