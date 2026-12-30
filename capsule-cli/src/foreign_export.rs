//! What `capsule import` says when its sources hold another service's export that nobody said to read
//! as one (SSoT: import/pipeline § Scan & Extract, rule S12).

use std::path::{Path, PathBuf};

use capsule_library::import::{ExportFound, pattern_of_folder};

/// The command that imports `found` with its records. A folder of more than are named has a placeholder.
#[must_use]
pub fn command(found: &ExportFound) -> String {
    let (shown, more) = found.folder_lines();
    let folders = found.exports.iter().take(shown.len());
    let folders: Vec<String> = folders.map(|export| quoted(&export.folder)).collect();
    let others = if more > 0 { " <EACH OTHER FOLDER>" } else { "" };
    format!(
        "capsule import {}{others} --provider takeout --library <LIBRARY>",
        folders.join(" ")
    )
}

/// Why the import of `sources` was refused, and the ways on. The export comes first in them, because
/// the library keeps what the first import said of a photo and skips the second.
pub(crate) fn ways_on(found: &ExportFound, sources: &[PathBuf]) -> String {
    let (shown, more) = found.folder_lines();
    let folders: Vec<&Path> = found.exports.iter().map(|e| e.folder.as_path()).collect();
    let folders = &folders[..shown.len()];
    let mut said = vec![capitalised(&found.to_string())];
    let together = if found.exports.len() > 1 {
        ", all of it in one command"
    } else {
        ""
    };
    said.push(format!(
        "To keep them, import the export as one{together}. It is copied, not moved:\n  {}",
        command(found)
    ));
    let is_export = |source: &PathBuf| found.exports.iter().any(|e| e.folder == *source);
    if !sources.iter().all(is_export) {
        let patterns = folders.iter().filter_map(|folder| {
            let whole = std::path::absolute(folder).unwrap_or_else(|_| folder.to_path_buf());
            pattern_of_folder(&whole.to_string_lossy())
        });
        let left_out: Vec<String> = patterns
            .map(|pattern| format!("--exclude {}", quoted(Path::new(&pattern))))
            .collect();
        let others = if more > 0 {
            " --exclude <EACH OTHER FOLDER>"
        } else {
            ""
        };
        said.push(format!(
            "After that, import the other files: run your command again with\n  {}{others}\nKeep this order. \
             Of a photo that is in both, the library keeps what the first import says of it.",
            left_out.join(" ")
        ));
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

/// `path` as a shell takes it for one word.
fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests;
