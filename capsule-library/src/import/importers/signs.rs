//! The signs of another service's export among files that are read as ordinary ones (SSoT:
//! import/pipeline § Scan & Extract, rule S12).
//!
//! Read as ordinary files, an export loses for good what its records say of the photos: the date of
//! each photo that has none in itself, its place, its caption and its album. So a scan that no
//! provider was chosen for looks for such records first. Google Takeout is the one exporter with an
//! adapter, so it is the one looked for. Capsule's own export needs no looking for: the scan reads it.
//!
//! A folder's name alone is no sign. Once a record is found, the names and what else is there say which
//! folder is the export ([`Survey::place`]). An import with the provider takes a folder with all it
//! holds, so a folder is named only when most photos in it are the export's, and it has nothing that the
//! provider would read wrongly. Records in any other are named one by one.
//!
//! A source can be a drive, so nothing here goes through all files again for each file, record, folder or
//! source. The tests count the steps ([`steps`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, Read as _};
use std::ops::Bound;
use std::path::{Component, Path, PathBuf};

use capsule_core::import::group::may_be_sidecar;
use capsule_core::import::scan::{ScanNote, SourceRoot};
use serde::Deserialize;
use serde::de::IgnoredAny;
use thiserror::Error;

use super::takeout::{
    ManifestDate, Marked, NameOf, can_be_cut_to, can_be_translated_manifest, export_folder,
    is_album_manifest, is_own_file, is_part_archive, name_of_record, record_stem, stems,
    title_of_whole_manifest, whole_stems,
};
use crate::import::archive::SourceFile;
use crate::import::exclude::{literally, pattern_of_folder};
use crate::import::json_text::{as_utf8, from_object, has_key, is_no_object};
use crate::import::roots::{SourceGone, unless_gone};
use crate::import::steady::is_unread;

/// The largest JSON file that is read whole to see whether it is a record. A real one is a few
/// kilobytes.
const MAX_RECORD_BYTES: u64 = 64 * 1024;

/// How much of a larger one is searched for the key of a record, which can come after a long
/// description.
const MAX_SEARCHED_BYTES: u64 = 8 * 1024 * 1024;

/// What tells a record of a photo from any other JSON file: when the photo was taken.
const TAKEN: &str = "photoTakenTime";

/// The most paths a message lists.
const NAMED: usize = 10;

/// What an import does with another service's export among its sources.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ForeignExports {
    /// End the scan with [`ExportFound`].
    #[default]
    Refuse,
    /// The user said that they are ordinary files.
    AsFiles,
}

/// A Google Takeout export, or a part of one, that can be imported as one by its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundExport {
    /// The folder that holds it, or an archive of it. It is absolute.
    pub path: PathBuf,
    /// How many records of photos and albums it holds. None are counted in an archive.
    pub records: usize,
    /// Whether it is an archive.
    pub is_archive: bool,
}

impl FoundExport {
    /// The pattern that leaves it out of an import. `None` for one whose name is not text.
    #[must_use]
    pub fn pattern(&self) -> Option<String> {
        let whole = std::path::absolute(&self.path).unwrap_or_else(|_| self.path.clone());
        let path = whole.to_str()?;
        if self.is_archive {
            Some(literally(path))
        } else {
            pattern_of_folder(path)
        }
    }
}

/// The sources hold an export of Google Takeout, and nobody said to read it as one. Nothing was
/// imported.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub struct ExportFound {
    /// What can be imported as an export, in the order of the paths.
    pub exports: Vec<FoundExport>,
    /// Records in folders of ordinary files, by their absolute paths. No folder can be named for them,
    /// because the ordinary files would be read as part of the export. Not both lists are empty.
    pub loose: Vec<PathBuf>,
}

/// The first of `paths`, and how many more there are.
fn first<'a>(paths: impl ExactSizeIterator<Item = &'a Path>) -> (Vec<String>, usize) {
    let more = paths.len().saturating_sub(NAMED);
    let first = paths.take(NAMED).map(|path| path.display().to_string());
    (first.collect(), more)
}

impl ExportFound {
    /// The records in all folders.
    #[must_use]
    pub fn records(&self) -> usize {
        let in_exports: usize = self.exports.iter().map(|export| export.records).sum();
        in_exports + self.loose.len()
    }

    /// The first folders and archives to import as an export, and how many more there are.
    #[must_use]
    pub fn export_lines(&self) -> (Vec<String>, usize) {
        first(self.exports.iter().map(|export| export.path.as_path()))
    }

    /// The first records that lie among ordinary files, and how many more there are.
    #[must_use]
    pub fn loose_lines(&self) -> (Vec<String>, usize) {
        first(self.loose.iter().map(PathBuf::as_path))
    }
}

impl std::fmt::Display for ExportFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let archives = self.exports.iter().filter(|export| export.is_archive);
        write!(
            f,
            "the source holds a Google Takeout export or files of one: {} record(s) of photos and albums, \
             and {} archive(s). As ordinary files, its photos would lose the dates, places, captions and \
             albums in them, so nothing was imported.",
            self.records(),
            archives.count()
        )?;
        for (what, (paths, more)) in [
            ("The export is in:", self.export_lines()),
            (
                "Among other files are these records of it:",
                self.loose_lines(),
            ),
        ] {
            if paths.is_empty() {
                continue;
            }
            write!(f, "\n{what}")?;
            for path in paths {
                write!(f, "\n  {path}")?;
            }
            if more > 0 {
                write!(f, "\n  and {more} more")?;
            }
        }
        Ok(())
    }
}

/// The keys that tell a record of a photo.
#[derive(Deserialize)]
struct Record {
    #[serde(rename = "photoTakenTime")]
    taken: Option<IgnoredAny>,
}

/// What an album's `metadata.json` holds. An older export has all of it, and a newer one a title.
#[derive(Deserialize)]
struct Album {
    title: String,
    access: Option<String>,
    date: Option<ManifestDate>,
}

/// What a JSON file is, by what it holds and its name.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Json {
    /// The record of a photo.
    Record,
    /// The manifest of an album, with all that an older export writes in it.
    Album,
    /// A `metadata.json` with this title and no date of an album. Other programs write such files.
    Titled {
        title: String,
        /// It says who may see something, as an album's does.
        has_access: bool,
    },
    /// Something else.
    Other,
}

/// What [`refuse`] found when there is no export.
#[derive(Debug, Default)]
pub(crate) struct Unread {
    /// The JSON files that a failing read kept from being known, with the reason.
    pub(crate) json: BTreeMap<PathBuf, String>,
    /// The photos that each of them can be the record of.
    pub(crate) beside: BTreeMap<PathBuf, PathBuf>,
}

/// Refuse `files` when an export of another service is among them, or when the record of one of them is
/// beside it and is left out, as `notes` say, or was not named. Otherwise return what could not be read.
///
/// # Errors
///
/// [`ExportFound`] in the inner result, and [`SourceGone`] when a file could not be read because its
/// source is no longer there.
pub(crate) fn refuse(
    files: &[PathBuf],
    notes: &BTreeMap<PathBuf, ScanNote>,
    sources: &[PathBuf],
    roots: &[SourceRoot],
) -> Result<Result<Unread, ExportFound>, SourceGone> {
    let excluded = notes
        .iter()
        .filter(|(_, note)| **note == ScanNote::Excluded);
    let excluded: Vec<PathBuf> = excluded.map(|(path, _)| path.clone()).collect();
    let beside = beside_single_files(files, sources);
    let mut survey = Survey::new(files, &excluded, &beside, sources);
    let beside = &beside.files;
    let mut unread = Unread::default();
    for path in files.iter().filter(|path| is_json(path)) {
        match unless_gone(roots, path, look_at(path))? {
            Ok(json) => survey.add(path, json, true),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "import scan: a JSON file could not be read");
                let photos = survey.described_by(path);
                let photos = photos.into_iter();
                let photos = photos.map(|photo| (photo.to_path_buf(), path.clone()));
                unread.beside.extend(photos);
                unread.json.insert(path.clone(), error.to_string());
            }
        }
    }
    for path in excluded.iter().chain(beside).filter(|path| is_json(path)) {
        let has_a_photo = survey.has_a_photo_for(path);
        let can_be_album = can_be_translated_manifest(path) && survey.has_photos_beside(path);
        if !has_a_photo && !can_be_album {
            continue;
        }
        match unless_gone(roots, path, look_at(path))? {
            Ok(json) if has_a_photo || json == Json::Album => survey.add(path, json, false),
            Ok(_) => {}
            // Leaving it out is how a photo is imported whose record never reads.
            Err(error) => {
                tracing::debug!(path = %path.display(), %error, "import scan: a JSON file that is not to be imported could not be read");
            }
        }
    }
    let Some(found) = survey.found() else {
        return Ok(Ok(unread));
    };
    tracing::warn!(
        folders = found.exports.len(),
        records = found.records(),
        loose = found.loose.len(),
        "import scan: refused, because an export would be read as ordinary files"
    );
    Ok(Err(found))
}

fn is_json(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

/// What is in the folder of a file that is a source itself, and is no source.
#[derive(Debug, Default)]
struct Beside {
    files: Vec<PathBuf>,
    /// What is in them is not known.
    folders: Vec<PathBuf>,
}

/// What is beside the files that are sources themselves (`capsule import Trip/*.jpg`), and not in `files`.
fn beside_single_files(files: &[PathBuf], sources: &[PathBuf]) -> Beside {
    let known: HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
    let single = sources.iter().filter(|source| known.contains(&***source));
    let folders: BTreeSet<&Path> = single.map(|source| folder_of(source)).collect();
    let mut beside = Beside::default();
    for folder in folders {
        let here = if folder.as_os_str().is_empty() {
            Path::new(".")
        } else {
            folder
        };
        let entries = match std::fs::read_dir(here) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(folder = %here.display(), %error, "import scan: the folder of a file could not be looked at for records");
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = folder.join(entry.file_name());
            if known.contains(path.as_path()) {
                continue;
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                beside.folders.push(path);
            } else {
                beside.files.push(path);
            }
        }
    }
    beside
}

fn folder_of(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

/// Whether `path` is `folder` or in it. The folder of a file that was given by its bare name is empty, which
/// [`Path::starts_with`] takes for the start of every path.
fn is_in(path: &Path, folder: &Path) -> bool {
    if folder.as_os_str().is_empty() {
        let start = path.components().next();
        return !path.has_root() && start != Some(Component::ParentDir);
    }
    path.starts_with(folder)
}

/// `path` as it is from any folder.
fn whole(path: &Path) -> PathBuf {
    let whole = if path.as_os_str().is_empty() {
        std::env::current_dir()
    } else {
        std::path::absolute(path)
    };
    whole.unwrap_or_else(|_| path.to_path_buf())
}

/// The sources with all that is in them, and the signs among it.
struct Survey<'a> {
    sources: HashSet<&'a Path>,
    /// Every file, imported or not, and the folders beside a file that is a source.
    all: BTreeSet<&'a Path>,
    /// Those folders. What is in them is not known.
    unknown: HashSet<&'a Path>,
    /// The files to import that are no JSON, by their folder.
    photos: HashMap<&'a Path, Vec<&'a Path>>,
    /// The same of each folder that was asked for, by the names their records can have.
    by_stem: HashMap<&'a Path, BTreeMap<String, Vec<&'a Path>>>,
    signs: BTreeMap<&'a Path, Json>,
    /// What the records of each folder say their photos are named.
    described: HashMap<&'a Path, HashSet<String>>,
    /// The folders with the manifest of an album.
    albums: HashSet<&'a Path>,
}

/// What is to be named for a sign.
enum Place {
    /// It is in this export.
    In(PathBuf),
    /// It is among ordinary files.
    Loose,
}

impl<'a> Survey<'a> {
    fn new(
        files: &'a [PathBuf],
        excluded: &'a [PathBuf],
        beside: &'a Beside,
        sources: &'a [PathBuf],
    ) -> Self {
        let mut photos: HashMap<&Path, Vec<&Path>> = HashMap::new();
        for file in files.iter().filter(|file| !is_json(file)) {
            photos.entry(folder_of(file)).or_default().push(file);
        }
        let all = files.iter().chain(excluded).chain(&beside.files);
        let all = all.chain(&beside.folders);
        Self {
            sources: sources.iter().map(PathBuf::as_path).collect(),
            all: all.map(PathBuf::as_path).collect(),
            unknown: beside.folders.iter().map(PathBuf::as_path).collect(),
            photos,
            by_stem: HashMap::new(),
            signs: BTreeMap::new(),
            described: HashMap::new(),
            albums: HashSet::new(),
        }
    }

    /// The files to import that the JSON file at `path` can be the record of, by its name.
    fn described_by(&mut self, path: &'a Path) -> Vec<&'a Path> {
        if is_album_manifest(path) {
            let beside = self.photos.get(folder_of(path));
            return beside.cloned().unwrap_or_default();
        }
        let Some(stem) = record_stem(path) else {
            return Vec::new();
        };
        let photos = self.stems_in(folder_of(path));
        with_stem(photos, &stem).collect()
    }

    fn has_a_photo_for(&mut self, path: &'a Path) -> bool {
        if is_album_manifest(path) {
            return self.has_photos_beside(path);
        }
        record_stem(path).is_some_and(|stem| {
            let photos = self.stems_in(folder_of(path));
            with_stem(photos, &stem).next().is_some()
        })
    }

    /// Whether a photo to import is in the folder of the file at `path`.
    fn has_photos_beside(&self, path: &Path) -> bool {
        self.photos.contains_key(folder_of(path))
    }

    /// The photos to import in `folder`, by their [`whole_stems`].
    fn stems_in(&mut self, folder: &'a Path) -> &BTreeMap<String, Vec<&'a Path>> {
        self.by_stem.entry(folder).or_insert_with(|| {
            let mut by_stem: BTreeMap<String, Vec<&Path>> = BTreeMap::new();
            for photo in self.photos.get(folder).into_iter().flatten() {
                steps::one();
                for stem in whole_stems(photo) {
                    by_stem.entry(stem).or_default().push(photo);
                }
            }
            by_stem
        })
    }

    fn add(&mut self, path: &'a Path, json: Json, is_imported: bool) {
        if json == Json::Other {
            return;
        }
        tracing::debug!(path = %path.display(), ?json, is_imported, "import scan: a sign of an export");
        let folder = folder_of(path);
        if json == Json::Record {
            let described = self.described.entry(folder).or_default();
            described.extend(record_stem(path));
        } else {
            self.albums.insert(folder);
        }
        self.signs.insert(path, json);
    }

    /// Whether `file` is a photo that a record or an album of its folder speaks of.
    fn is_described(&self, file: &Path) -> bool {
        let folder = folder_of(file);
        self.albums.contains(folder)
            || (self.described.get(folder))
                .is_some_and(|known| stems(file).iter().any(|stem| known.contains(stem)))
    }

    /// Everything in `folder`, at any depth. A path comes right before those in it.
    fn below<'s>(&'s self, folder: &'s Path) -> impl Iterator<Item = &'a Path> + 's {
        let from = (Bound::Included(folder), Bound::Unbounded);
        let from = self.all.range::<Path, _>(from).copied();
        // Every path starts with the empty one, and those of other places are among them.
        let within = from.take_while(move |path| path.starts_with(folder));
        within
            .inspect(|_| steps::one())
            .filter(move |path| is_in(path, folder))
    }

    /// The exporter's own folder around `path`, in the innermost source that holds it.
    fn marked(&self, path: &'a Path) -> Option<Marked<'a>> {
        let mut above = path.ancestors().skip(1);
        let source = above.find(|folder| {
            steps::one();
            self.sources.contains(folder)
        });
        export_folder(folder_of(path), source)
    }

    /// Whether `folder`, which is named like that of Google's photos, holds more of them than of
    /// anything else. Some photos of an export have no record.
    fn is_of_google(&self, folder: &Path) -> bool {
        let files = self.below(folder).filter(|file| !is_json(file));
        let (theirs, others): (Vec<&Path>, Vec<&Path>) =
            files.partition(|file| is_own_file(file) || self.is_described(file));
        theirs.len() >= others.len()
    }

    /// The exporter's folder that `path` is a sign in. `known` has what [`Self::is_of_google`] said of a
    /// folder, which holds many signs.
    fn exporters_folder(
        &self,
        path: &'a Path,
        known: &mut HashMap<&'a Path, bool>,
    ) -> Option<&'a Path> {
        match self.marked(path)? {
            Marked::Takeout(folder) => Some(folder),
            Marked::Google(folder) => {
                let is_googles = known.entry(folder);
                let is_googles = is_googles.or_insert_with(|| self.is_of_google(folder));
                is_googles.then_some(folder)
            }
        }
    }

    /// Whether `folder` is an export without the exporter's own folders around it: a record speaks of most
    /// photos in it and in each folder below, since an export has some without one. A file that the provider
    /// would read wrongly makes it an ordinary folder, and so does an export of its own in it.
    fn is_an_export(&self, folder: &'a Path) -> bool {
        // How many photos of each folder have a record, and how many have none.
        let mut photos: HashMap<&Path, (usize, usize)> = HashMap::new();
        for file in self.below(folder) {
            if self.marked(file).is_some() || self.unknown.contains(file) || is_part_archive(file) {
                return false;
            }
            if is_own_file(file) || self.signs.contains_key(file) {
                continue;
            }
            if is_json(file) || may_be_sidecar(file) {
                return false;
            }
            let (with, without) = photos.entry(folder_of(file)).or_default();
            *(if self.is_described(file) {
                with
            } else {
                without
            }) += 1;
        }
        photos
            .values()
            .all(|(with, without)| *without == 0 || with > without)
    }

    /// Whether a `metadata.json` with this title and no date is the manifest of an album. Many programs write
    /// such a file.
    fn is_titled_album(&self, path: &'a Path, title: &str, has_access: bool) -> bool {
        // The folder of an album has its title, cut short and without some signs.
        let is_of_its_folder = || {
            let letters = |text: &str| -> String {
                let letters = text.chars().filter(|sign| sign.is_alphanumeric());
                letters.flat_map(char::to_lowercase).collect()
            };
            let folder = folder_of(path).file_name().unwrap_or_default();
            let folder = letters(&folder.to_string_lossy());
            !folder.is_empty() && letters(title).starts_with(&folder)
        };
        match self.marked(path) {
            Some(Marked::Takeout(_)) => true,
            Some(Marked::Google(_)) => is_of_its_folder(),
            None => has_access && self.has_photos_beside(path) && is_of_its_folder(),
        }
    }

    fn found(mut self) -> Option<ExportFound> {
        let titled = self.signs.iter().filter_map(|(path, json)| match json {
            Json::Titled { title, has_access }
                if !self.is_titled_album(path, title, *has_access) =>
            {
                Some(*path)
            }
            // An album without a photo beside its manifest loses nothing, but in a part of an export.
            Json::Album if self.marked(path).is_none() && !self.has_photos_beside(path) => {
                Some(*path)
            }
            _ => None,
        });
        let none: Vec<&Path> = titled.collect();
        for path in none {
            self.signs.remove(path);
        }
        let of_albums = self.signs.iter().filter(|(_, json)| **json != Json::Record);
        self.albums = of_albums.map(|(path, _)| folder_of(path)).collect();

        let mut exports: BTreeMap<PathBuf, FoundExport> = BTreeMap::new();
        let mut loose = Vec::new();
        let mut googles = HashMap::new();
        let archives = self.photos.values().flatten().copied();
        for archive in archives.filter(|file| is_part_archive(file)) {
            let path = self.exporters_folder(archive, &mut googles);
            let path = path.unwrap_or(archive);
            exports.entry(whole(path)).or_insert(FoundExport {
                path: whole(path),
                records: 0,
                is_archive: path == archive,
            });
        }
        // The records of a folder are in one place.
        let mut places: HashMap<&Path, Place> = HashMap::new();
        for path in self.signs.keys().copied() {
            let folder = folder_of(path);
            let place = places
                .entry(folder)
                .or_insert_with(|| self.place(path, &mut googles));
            match place {
                Place::In(export) => {
                    let export = exports
                        .entry(export.clone())
                        .or_insert_with(|| FoundExport {
                            path: export.clone(),
                            records: 0,
                            is_archive: false,
                        });
                    export.records += 1;
                }
                Place::Loose => loose.push(whole(path)),
            }
        }
        let is_any = !exports.is_empty() || !loose.is_empty();
        is_any.then(|| ExportFound {
            exports: outermost(exports),
            loose,
        })
    }

    /// Where the sign at `path` is: in the exporter's own folder, in a folder that is an export without it,
    /// or among other files.
    fn place(&self, path: &'a Path, googles: &mut HashMap<&'a Path, bool>) -> Place {
        if let Some(folder) = self.exporters_folder(path, googles) {
            return Place::In(whole(folder));
        }
        let folder = folder_of(path);
        if self.is_an_export(folder) {
            Place::In(whole(folder))
        } else {
            Place::Loose
        }
    }
}

/// Those of `photos` that a record named `stem` can be of: of the whole name, or of its start when the
/// record's was cut short.
fn with_stem<'s, 'a>(
    photos: &'s BTreeMap<String, Vec<&'a Path>>,
    stem: &'s str,
) -> impl Iterator<Item = &'a Path> + 's {
    let from = (Bound::Included(stem), Bound::Unbounded);
    let from = photos.range::<str, _>(from).take_while(move |(known, _)| {
        steps::one();
        *known == stem || (can_be_cut_to(stem) && known.starts_with(stem))
    });
    from.flat_map(|(_, photos)| photos.iter().copied())
}

/// How many files a search looked at, for the tests to count. Nothing of it is in a build that is not a
/// test.
mod steps {
    #[cfg(test)]
    thread_local! {
        static TAKEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(super) fn one() {
        #[cfg(test)]
        TAKEN.set(TAKEN.get() + 1);
    }

    /// The count of this thread since the last call.
    #[cfg(test)]
    pub(super) fn taken() -> usize {
        TAKEN.replace(0)
    }
}

/// `found` without what lies in another folder of it, which holds their records then. A folder comes
/// right before what is in it.
fn outermost(found: BTreeMap<PathBuf, FoundExport>) -> Vec<FoundExport> {
    let mut exports: Vec<FoundExport> = Vec::new();
    for export in found.into_values() {
        match exports.last_mut() {
            Some(outer) if export.path.starts_with(&outer.path) => outer.records += export.records,
            _ => exports.push(export),
        }
    }
    exports
}

/// What the JSON file at `path` is.
///
/// # Errors
///
/// It could not be read, which says nothing of it.
fn look_at(path: &Path) -> io::Result<Json> {
    let name = name_of_record(path);
    if name == NameOf::Record {
        return Ok(Json::Record);
    }
    let what = SourceFile::open(path).and_then(|mut file| {
        if file.len()? > MAX_RECORD_BYTES {
            let mut start = Vec::new();
            file.by_ref().take(1024).read_to_end(&mut start)?;
            let is_record = !is_album_manifest(path)
                && !is_no_object(&start)
                && has_key(start.chain(file).take(MAX_SEARCHED_BYTES), TAKEN)?;
            return Ok(if is_record { Json::Record } else { Json::Other });
        }
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES).read_to_end(&mut bytes)?;
        Ok(what_is(path, name, &as_utf8(bytes)))
    });
    match what {
        Err(error) if is_unread(&error) => Err(error),
        // Such as a damaged entry of an archive.
        Err(_) => Ok(Json::Other),
        Ok(what) => Ok(what),
    }
}

/// What a JSON file is that holds `bytes`.
fn what_is(path: &Path, name: NameOf, bytes: &[u8]) -> Json {
    if is_no_object(bytes) {
        return Json::Other;
    }
    if is_album_manifest(path) {
        let Ok(album) = from_object::<Album>(bytes) else {
            return Json::Other;
        };
        return if album.date.is_some_and(|date| date.is_exporters()) {
            Json::Album
        } else {
            Json::Titled {
                title: album.title,
                has_access: album.access.is_some(),
            }
        };
    }
    if can_be_translated_manifest(path) && title_of_whole_manifest(bytes).is_some() {
        return Json::Album;
    }
    let is_record = match from_object::<Record>(bytes) {
        Ok(record) => record.taken.is_some(),
        // What there is of it still tells. Of one that ends too early, so does a name that is cut short as
        // an exporter does. Other programs have such names too, for text that is whole.
        Err(error) => {
            (name == NameOf::CutShort && error.is_eof()) || has_key(bytes, TAKEN).unwrap_or(false)
        }
    };
    if is_record { Json::Record } else { Json::Other }
}

#[cfg(test)]
mod tests;
