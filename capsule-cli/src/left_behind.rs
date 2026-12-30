//! Files that did not go to the trash, or come back from it, with their photo: what each command that
//! moves photos says of them.

use capsule_library::lifecycle::{LeftBehind, Workspace};
use colored::Colorize as _;
use serde::Serialize;
use uuid::Uuid;

/// One file, as `--json` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LeftFile {
    /// The file's own asset.
    pub asset_id: Uuid,
    /// The photo it is attached to.
    pub photo: Uuid,
    /// The name it was imported under.
    pub name: Option<String>,
    /// Whether the file is in the trash and the photo is not, or the other way round.
    pub in_trash: bool,
    /// Why, in English.
    pub reason: String,
}

impl From<LeftBehind> for LeftFile {
    fn from(file: LeftBehind) -> Self {
        Self {
            asset_id: file.asset_id,
            photo: file.photo,
            name: file.name,
            in_trash: file.in_trash,
            reason: file.reason,
        }
    }
}

/// The files that `photos` left behind.
pub(crate) fn of(ws: &Workspace, photos: &[Uuid]) -> Vec<LeftFile> {
    let left = ws.left_behind(photos).into_iter();
    left.map(LeftFile::from).collect()
}

/// The sentence for the exit status of a run that left `files` behind.
pub(crate) fn sentence(files: &[LeftFile]) -> Option<String> {
    (!files.is_empty()).then(|| {
        format!(
            "{} file(s) did not go where their photo went, to the trash or back from it",
            files.len()
        )
    })
}

/// What a person is told of `file`, and what to do.
pub(crate) fn line(file: &LeftFile) -> String {
    let LeftFile {
        asset_id,
        photo,
        reason,
        ..
    } = file;
    let name = file.name.as_deref().unwrap_or("a file without a name");
    if file.in_trash {
        format!(
            "{asset_id}: {name} is still in the trash and will be deleted for good when its time is \
             over, while its photo {photo} is back: {reason}. Run `capsule trash restore --asset \
             {photo}` again to bring it back"
        )
    } else {
        format!(
            "{asset_id}: {name} is not in the trash, while its photo {photo} is: {reason}. Run \
             `capsule trash delete --asset {photo}` again to move it there"
        )
    }
}

/// Print a [`line()`] for each of `files`.
pub(crate) fn show(files: &[LeftFile]) {
    for file in files {
        eprintln!("{}", line(file).red());
    }
}

#[cfg(test)]
pub(crate) mod tests;
