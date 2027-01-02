//! Which album each folder went into, for `capsule import --folders-as-albums`: the same part of the
//! report of an import, of one with `--stream`, and of a dry run.

pub use capsule_app::import_report::folders::{AlbumRef, Filed, FolderLine, FolderReport};
use capsule_library::import::{FolderAlbums, ScanResult};
use eyre::Result;
use uuid::Uuid;

use crate::failure::usage;

/// The lines of a [`FolderReport`].
pub(crate) trait FolderLines {
    /// The lines a person reads.
    fn lines(&self) -> Vec<String>;
}

impl FolderLines for FolderReport {
    fn lines(&self) -> Vec<String> {
        let mut lines = vec!["By album:".to_owned()];
        for line in &self.folders {
            let folder = line.folder.as_deref().unwrap_or("(in no folder)");
            let new = if line.new { " (new)" } else { "" };
            lines.push(format!(
                "  {folder} -> {}{new}: {} file(s)",
                line.album, line.files
            ));
        }
        if self.in_other_album > 0 {
            lines.push(format!(
                "{} duplicate(s) of a photo that is not in the album of their folder. The photo \
                 stays where it is; `capsule album add` puts it in another album as well.",
                self.in_other_album
            ));
        }
        lines
    }
}

/// The album of each folder right below `sources`, when the user asked for them.
///
/// # Errors
///
/// A folder that has no one album, as the command given wrongly: nothing was imported.
pub(crate) fn map_folders(
    asked: bool,
    scan: &ScanResult,
    sources: &[std::path::PathBuf],
    albums: &[(Uuid, String)],
) -> Result<Option<FolderAlbums>> {
    let map = || {
        FolderAlbums::new(scan, sources, albums).map_err(|error| {
            usage(format!(
                "Nothing was imported: {error}. Rename the folder, or leave it out with \
                     --exclude and import it by itself into an album you pick with --album."
            ))
        })
    };
    asked.then(map).transpose()
}

#[cfg(test)]
mod tests;
