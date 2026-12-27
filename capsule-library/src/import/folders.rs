//! Which album each folder of the sources goes into (SSoT: import/pipeline § Folders as Albums).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use capsule_core::import::scan::{ImportCandidate, ScanResult};
use capsule_core::sidecar::{LabelError, normalize_label};
use thiserror::Error;
use uuid::Uuid;

use crate::lifecycle::{LifecycleError, Workspace};

/// Why the folders of a source cannot be given albums. Nothing has been imported.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FolderAlbumError {
    /// The library has more than one album of the folder's name.
    #[error(
        "the folder {} fits {} albums named {name:?}, and nothing says which; rename all but one \
         ({})",
        .folder.display(),
        .albums.len(),
        .albums.iter().map(Uuid::to_string).collect::<Vec<_>>().join(", ")
    )]
    SeveralAlbums {
        /// The folder.
        folder: PathBuf,
        /// The name they share.
        name: String,
        /// The albums.
        albums: Vec<Uuid>,
    },
    /// The folder's name is not text, so an album cannot have it.
    #[error("the name of the folder {} is not valid UTF-8, so no album can have it; rename it", .0.display())]
    NotText(PathBuf),
    /// The folder's name is not one an album may have.
    #[error("no album can have the name of the folder {}: {reason}", .folder.display())]
    BadName {
        /// The folder.
        folder: PathBuf,
        /// What the label rule says.
        reason: LabelError,
    },
}

/// The album one folder goes into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderAlbum {
    /// Its name: the folder's, as the label rule writes it.
    pub name: String,
    /// The album, or `None` when the library has none of that name yet. The import makes it with
    /// its first file.
    pub album: Option<Uuid>,
}

/// The folders right below the sources, each with its album.
///
/// A folder that holds no file of the scan is not here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderAlbums {
    /// The sources, a source before those inside it.
    sources: Vec<PathBuf>,
    folders: BTreeMap<PathBuf, FolderAlbum>,
}

impl FolderAlbums {
    /// Give each folder right below `sources` that holds a candidate of `scan` the album of its
    /// name among `albums`.
    ///
    /// # Errors
    ///
    /// [`FolderAlbumError`], for the first folder in the order of paths that has no one album.
    pub fn new(
        scan: &ScanResult,
        sources: &[PathBuf],
        albums: &[(Uuid, String)],
    ) -> Result<Self, FolderAlbumError> {
        let mut sources = sources.to_vec();
        sources.sort_by_key(|source| source.components().count());
        let mut by_name: HashMap<String, Vec<Uuid>> = HashMap::new();
        for (id, name) in albums {
            let name = normalize_label(name).unwrap_or_else(|_| name.clone());
            by_name.entry(name).or_default().push(*id);
        }
        let mut found = Self {
            sources,
            folders: BTreeMap::new(),
        };
        let folders: std::collections::BTreeSet<PathBuf> = scan
            .candidates
            .iter()
            .filter_map(|candidate| found.folder(candidate.primary_path()))
            .collect();
        for folder in folders {
            let name = folder.file_name().unwrap_or_default();
            let Some(name) = name.to_str() else {
                return Err(FolderAlbumError::NotText(folder));
            };
            let name = match normalize_label(name) {
                Ok(name) => name,
                Err(reason) => return Err(FolderAlbumError::BadName { folder, reason }),
            };
            let album = match by_name.get(&name).map(Vec::as_slice) {
                None | Some([]) => None,
                Some([album]) => Some(*album),
                Some(several) => {
                    let mut albums = several.to_vec();
                    albums.sort_unstable();
                    return Err(FolderAlbumError::SeveralAlbums {
                        folder,
                        name,
                        albums,
                    });
                }
            };
            tracing::debug!(folder = %folder.display(), ?album, "import: a folder has its album");
            found.folders.insert(folder, FolderAlbum { name, album });
        }
        tracing::info!(
            folders = found.folders.len(),
            new = found.folders.values().filter(|f| f.album.is_none()).count(),
            "import: folders mapped to albums"
        );
        Ok(found)
    }

    /// The folder right below a source that `path` is in, at any depth. Of sources inside each
    /// other the outermost counts, so the answer does not depend on their order.
    fn folder(&self, path: &Path) -> Option<PathBuf> {
        let (source, below) = self
            .sources
            .iter()
            .find_map(|source| Some((source, path.strip_prefix(source).ok()?)))?;
        let mut parts = below.components();
        let folder = parts.next()?;
        parts.next()?;
        Some(source.join(folder))
    }

    /// The folder `candidate` is in and its album, or `None` for a file that is in no folder. A
    /// stack is in one album, so its primary file decides for all of it.
    #[must_use]
    pub fn of(&self, candidate: &ImportCandidate) -> Option<(&Path, &FolderAlbum)> {
        let folder = self.folder(candidate.primary_path())?;
        let (folder, album) = self.folders.get_key_value(&folder)?;
        Some((folder, album))
    }

    /// Every folder with its album, by path.
    pub fn iter(&self) -> impl Iterator<Item = (&Path, &FolderAlbum)> {
        self.folders
            .iter()
            .map(|(folder, album)| (folder.as_path(), album))
    }
}

/// Where the files of one run go, shared by both executors.
pub(crate) struct Destinations<'a> {
    /// The album of every file that no folder gives one.
    loose: Uuid,
    folders: Option<&'a FolderAlbums>,
    /// The albums this run made, by name.
    made: HashMap<&'a str, Uuid>,
}

impl<'a> Destinations<'a> {
    pub(crate) fn new(loose: Uuid, folders: Option<&'a FolderAlbums>) -> Self {
        Self {
            loose,
            folders,
            made: HashMap::new(),
        }
    }

    fn folder_album(&self, candidate: &ImportCandidate) -> Option<&'a FolderAlbum> {
        self.folders?.of(candidate).map(|(_, album)| album)
    }

    /// The album of `candidate`, if it exists.
    pub(crate) fn existing(&self, candidate: &ImportCandidate) -> Option<Uuid> {
        match self.folder_album(candidate) {
            None => Some(self.loose),
            Some(folder) => folder
                .album
                .or_else(|| self.made.get(folder.name.as_str()).copied()),
        }
    }

    /// The album of `candidate`, made now if the library has none of its folder's name.
    pub(crate) fn ensure(
        &mut self,
        workspace: &mut Workspace,
        candidate: &ImportCandidate,
    ) -> Result<Uuid, LifecycleError> {
        if let Some(album) = self.existing(candidate) {
            return Ok(album);
        }
        let Some(folder) = self.folder_album(candidate) else {
            return Ok(self.loose);
        };
        let album = Uuid::now_v7();
        if let Err(error) = workspace.create_album_with_id(album, &folder.name) {
            if !workspace.has_album(&album) {
                return Err(error);
            }
            // It has its keys and its name on disk, and only its label record is missing, which
            // the next edit of it writes. Making it again would leave two albums of one name.
            tracing::warn!(album_id = %album, %error, "import: the album has no label record yet");
        }
        tracing::info!(album_id = %album, "import: an album made for a folder");
        self.made.insert(&folder.name, album);
        Ok(album)
    }
}

#[cfg(test)]
mod tests;
