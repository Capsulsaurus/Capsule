//! Which album each folder went into, for `capsule import --folders-as-albums`: the same part of the
//! report of an import, of one with `--stream`, and of a dry run.

use std::collections::{BTreeMap, HashMap};

use capsule_library::import::{FolderAlbum, FolderAlbums, ImportActionPlan, ScanResult};
use capsule_library::lifecycle::Workspace;
use eyre::Result;
use serde::Serialize;
use uuid::Uuid;

use crate::failure::usage;

/// One folder right below a source, or all the files that are in none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FolderLine {
    /// The folder, or `null` for the files that are in none.
    pub folder: Option<String>,
    /// The name of its album.
    pub album: String,
    /// The album, or `null` when the library has none of that name, or has no account yet to give
    /// its default album an id.
    pub album_id: Option<String>,
    /// Whether the import makes the album.
    pub new: bool,
    /// How many of its files are imported.
    pub files: usize,
}

/// The folders of an import and their albums.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FolderReport {
    /// Every folder that holds a file, by path, and last the files that are in none.
    pub folders: Vec<FolderLine>,
    /// Files in a folder that are duplicates of a photo that is not in the folder's album. The
    /// photo stays where it is.
    pub in_other_album: usize,
}

/// What became of one file, as far as its album goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Filed {
    /// It went into the album of its folder.
    Imported,
    /// This asset has its bytes already.
    HeldBy(Uuid),
    /// The file at this path has the same bytes, and is imported.
    CopyOf(String),
}

/// An album as the report compares two: by id, or by name where one is not made yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumRef {
    /// The album, or `None` when it is not made yet.
    pub id: Option<Uuid>,
    /// Its name.
    pub name: String,
}

impl FolderReport {
    /// The report of `folders` for the files of `plan`, whose paths `files` has as the report
    /// writes them. `loose` is the album of the files in no folder, `made` finds an album the
    /// import made, and `albums_of` says which albums an asset's photo is in.
    pub fn new(
        folders: &FolderAlbums,
        plan: &ImportActionPlan,
        loose: &AlbumRef,
        files: impl IntoIterator<Item = (String, Filed)>,
        made: impl Fn(&str) -> Option<Uuid>,
        albums_of: impl Fn(&Uuid) -> Vec<Uuid>,
    ) -> Self {
        let album_ref = |album: &FolderAlbum| AlbumRef {
            id: album.album.or_else(|| made(&album.name)),
            name: album.name.clone(),
        };
        let mut place: HashMap<String, Option<(String, AlbumRef)>> = HashMap::new();
        for (candidate, _) in &plan.actions {
            let folder = folders
                .of(candidate)
                .map(|(folder, album)| (folder.display().to_string(), album_ref(album)));
            for path in &candidate.source_paths {
                place.insert(path.display().to_string(), folder.clone());
            }
        }
        let mut imported: BTreeMap<Option<String>, usize> = BTreeMap::new();
        let mut in_other_album = 0;
        for (path, filed) in files {
            // What is not of a candidate, such as a file left out, goes nowhere.
            let Some(folder) = place.get(&path) else {
                continue;
            };
            let elsewhere = match (&filed, folder) {
                (Filed::Imported, folder) => {
                    let folder = folder.as_ref().map(|(folder, _)| folder.clone());
                    *imported.entry(folder).or_default() += 1;
                    false
                }
                (_, None) => false,
                (Filed::HeldBy(asset), Some((_, album))) => {
                    !albums_of(asset).iter().any(|id| Some(*id) == album.id)
                }
                (Filed::CopyOf(first), Some((_, album))) => {
                    let of = place.get(first).and_then(Option::as_ref);
                    of.map_or(loose, |(_, album)| album) != album
                }
            };
            in_other_album += usize::from(elsewhere);
        }

        let mut lines: Vec<FolderLine> = folders
            .iter()
            .map(|(folder, album)| {
                let folder = folder.display().to_string();
                let AlbumRef { id, name } = album_ref(album);
                let files = imported.remove(&Some(folder.clone())).unwrap_or_default();
                FolderLine {
                    folder: Some(folder),
                    album: name,
                    album_id: id.map(|id| id.to_string()),
                    new: album.album.is_none() && files > 0,
                    files,
                }
            })
            .collect();
        if place.values().any(Option::is_none) {
            lines.push(FolderLine {
                folder: None,
                album: loose.name.clone(),
                album_id: loose.id.map(|id| id.to_string()),
                new: false,
                files: imported.remove(&None).unwrap_or_default(),
            });
        }
        Self {
            folders: lines,
            in_other_album,
        }
    }

    /// [`new`](Self::new) for an import that has run in `ws`.
    pub(crate) fn of_run(
        folders: &FolderAlbums,
        plan: &ImportActionPlan,
        ws: &Workspace,
        loose: Uuid,
        files: impl IntoIterator<Item = (String, Filed)>,
    ) -> Self {
        let albums = ws.albums();
        let made = |name: &str| {
            let album = albums.iter().find(|(_, held)| held == name);
            album.map(|(id, _)| *id)
        };
        let loose = AlbumRef {
            id: Some(loose),
            name: ws.album_name(&loose).unwrap_or_default().to_owned(),
        };
        Self::new(folders, plan, &loose, files, made, |asset| {
            ws.photo_albums(asset)
        })
    }

    /// The lines a person reads.
    pub(crate) fn lines(&self) -> Vec<String> {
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
