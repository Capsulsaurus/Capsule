//! What `capsule library check` says beside damage: records the library should hold and does not,
//! thumbnails and previews to make, and files nothing needs (design/filesystem/maintenance, rules L10
//! and L11). The library finds them.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use capsule_library::lifecycle::{DerivativesToMake, LostRecords};
use uuid::Uuid;

use crate::integrity::quoted;

/// The lines of the report about `lost`. Empty when nothing is missing.
#[must_use]
pub(crate) fn render(lost: &LostRecords) -> String {
    let mut out = String::new();
    let certain: [(&str, &[Uuid]); 3] = [
        (
            "the metadata its creation signed is gone, so it cannot be uploaded. The photo itself is \
             not affected",
            &lost.create_metadata,
        ),
        (
            "the document with this album's name and labels is gone",
            &lost.album_documents,
        ),
        (
            "the document with this stack's labels is gone",
            &lost.stack_documents,
        ),
    ];
    for (what, ids) in certain {
        for id in ids {
            let _ = writeln!(out, "LOST {id}: {what}");
        }
    }
    if lost.certain() > 0 {
        out.push_str(
            "These files are in `media/` and `.library/docs/`. Capsule cannot make them again: bring \
             them back from a copy of the library.\n",
        );
    }
    for id in &lost.albums_without_document {
        let _ = writeln!(
            out,
            "note {id}: this album has no document with its name and labels. An import that was cut \
             while it made the album leaves it so. Its photos and its name are not affected."
        );
    }
    if !lost.not_in_an_import_record.is_empty() {
        let _ = writeln!(
            out,
            "note: no import record names {} photo(s) of this device, so where they came from is not \
             known. A file of `.library/imports/` may be missing, or an earlier build collected them \
             from an edit folder. '--json' names them.",
            lost.not_in_an_import_record.len()
        );
    }
    for unread in &lost.unread {
        let _ = writeln!(out, "note: not checked: {unread}");
    }
    out
}

/// What to run for the thumbnails and previews of the library at `root`. Empty when it has them all.
#[must_use]
pub(crate) fn render_to_make(to_make: DerivativesToMake, root: &Path) -> String {
    let mut out = String::new();
    if to_make.photos > 0 {
        let _ = writeln!(
            out,
            "{} photo(s) lack a thumbnail or a preview: {} thumbnail(s) and {} preview(s) not made \
             yet, {} and {} torn or gone. The photos are not affected. To make them, run:\n  capsule \
             library previews --library {}",
            to_make.photos,
            to_make.thumbnails_missing,
            to_make.previews_missing,
            to_make.thumbnails_torn,
            to_make.previews_torn,
            quoted(root)
        );
    }
    if to_make.maybe_sent > 0 {
        let _ = writeln!(
            out,
            "note: {} photo(s) lack a thumbnail or a preview that may have been sent. Nothing here \
             says whether the server has it, so it is not made here. The photos are not affected.",
            to_make.maybe_sent
        );
    }
    if to_make.unread > 0 {
        let _ = writeln!(
            out,
            "note: the record of thumbnails of {} photo(s) cannot be read. A newer version of Capsule \
             may have written it, so they are left as they are.",
            to_make.unread
        );
    }
    out
}

/// The files that nothing needs. Empty when there are none.
#[must_use]
pub(crate) fn render_leftovers(leftovers: &[PathBuf]) -> String {
    let mut out = String::new();
    for path in leftovers {
        let _ = writeln!(
            out,
            "note: harmless leftover of a photo that never came in: {}",
            path.display()
        );
    }
    out
}

#[cfg(test)]
mod tests;
