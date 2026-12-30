//! What a rehearsal compares: the originals a library holds, the files it was given, and what it
//! exported. The files are hashed here, so the library is not asked whether it is whole.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use capsule_core::sidecar::{SIDECAR_SCHEMA_V1, SidecarV1};
use eyre::{Context, ContextCompat as _, Result, bail, ensure};
use sha2::{Digest as _, Sha256};

use super::source::SourceFile;

/// The endings of what the library writes about an asset, each after `{id}.`. These, [`media`],
/// [`asset_of_original`] and [`ending`] are all the tool knows of the names in a library.
const RECORD: &str = "sidecar.cbor";
const CHAIN: &str = "provenance.cbor";

/// The folder of the originals and of what is written about them.
pub(super) fn media(library: &Path) -> PathBuf {
    library.join("media")
}

/// The SHA-256 of each file below `root`, by its path there. A `root` that is not there is empty.
pub(super) fn hashes(root: &Path) -> Result<BTreeMap<String, String>> {
    let mut paths = Vec::new();
    files_below(root, &mut paths)?;
    let workers = std::thread::available_parallelism().map_or(1, usize::from);
    let each = paths.len().div_ceil(workers).max(1);
    let hashed = std::thread::scope(|scope| {
        let workers: Vec<_> = paths
            .chunks(each)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|path| Ok((relative(root, path), hash(path)?)))
                        .collect::<Result<Vec<_>>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("a hashing thread does not panic"))
            .collect::<Result<Vec<_>>>()
    })?;
    Ok(hashed.into_iter().flatten().collect())
}

fn files_below(folder: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    if !folder.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(folder).with_context(|| format!("listing {}", folder.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("listing {}", folder.display()))?;
        if entry.file_type()?.is_dir() {
            files_below(&entry.path(), found)?;
        } else {
            found.push(entry.path());
        }
    }
    Ok(())
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// The SHA-256 of the file at `path`.
pub(super) fn hash(path: &Path) -> Result<String> {
    let read = || -> std::io::Result<String> {
        let mut hasher = Sha256::new();
        let mut file = File::open(path)?;
        let mut buffer = vec![0; 1 << 20];
        loop {
            match file.read(&mut buffer)? {
                0 => return Ok(hex::encode(hasher.finalize())),
                read => hasher.update(&buffer[..read]),
            }
        }
    };
    read().with_context(|| format!("hashing {}", path.display()))
}

/// The originals below a library's `media` folder: the hash of each, by the id of its asset.
pub(super) fn originals(library: &Path) -> Result<BTreeMap<String, String>> {
    let found = hashes(&media(library))?;
    let mut originals = BTreeMap::new();
    for (path, sha256) in found {
        let Some(asset) = asset_of_original(&path) else {
            continue;
        };
        if originals.insert(asset.clone(), sha256).is_some() {
            bail!("asset {asset} has two originals");
        }
    }
    Ok(originals)
}

/// The asset whose original the file at `path` is: `{id}.{ending}`, with one dot. What the library
/// writes about it has more.
fn asset_of_original(path: &str) -> Option<String> {
    let (_, name) = path.rsplit_once('/')?;
    let (id, ending) = name.split_once('.')?;
    if ending.contains('.') {
        return None;
    }
    let id: uuid::Uuid = id.parse().ok()?;
    Some(id.to_string())
}

/// The ending the original of a file called `name` has to have in the library: the last part of the
/// name in lowercase if that is 1 to 16 letters and digits, and `bin` otherwise.
fn ending(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ending))
            if !stem.is_empty()
                && (1..=16).contains(&ending.len())
                && ending.bytes().all(|byte| byte.is_ascii_alphanumeric()) =>
        {
            ending.to_ascii_lowercase()
        }
        _ => "bin".to_owned(),
    }
}

/// The originals of a library that have no chain beside them, by the id of the asset: what an import
/// that was cut had not finished. Each with its hash.
pub(super) fn unchained(library: &Path) -> Result<BTreeMap<String, String>> {
    let media = media(library);
    let mut paths = Vec::new();
    files_below(&media, &mut paths)?;
    let mut found = BTreeMap::new();
    for path in paths {
        let Some(asset) = asset_of_original(&relative(&media, &path)) else {
            continue;
        };
        if !path.with_file_name(own_file(&asset, CHAIN)).exists() {
            found.insert(asset, hash(&path)?);
        }
    }
    Ok(found)
}

/// The name of the file with `ending` that the library writes about `asset`.
fn own_file(asset: &str, ending: &str) -> String {
    format!("{}.{ending}", asset.replace('-', ""))
}

/// Whether `file` was between its two places when the import was killed: gone from the source, and in
/// the library without a chain.
pub(super) fn is_between(
    file: &SourceFile,
    at_source: &BTreeMap<String, String>,
    unchained: &BTreeMap<String, String>,
) -> bool {
    !at_source.contains_key(&file.path) && unchained.values().any(|hash| *hash == file.sha256)
}

/// That the open after a kill put `file` back, and left no original without a chain.
pub(super) fn put_back(
    file: &SourceFile,
    at_source: &BTreeMap<String, String>,
    unchained: &BTreeMap<String, String>,
) -> Result<()> {
    ensure!(
        at_source.get(&file.path) == Some(&file.sha256),
        "{} is not back at the source",
        file.path
    );
    ensure!(
        unchained.is_empty(),
        "{} original(s) are in the library without a chain",
        unchained.len()
    );
    Ok(())
}

/// That a killed run had said of every file it finished that it was done. `gained` is how many
/// originals with a chain the library has more than before it; the last of them may be unsaid.
pub(super) fn said(done: usize, gained: usize) -> Result<()> {
    ensure!(
        gained <= done + 1,
        "the library has {gained} more files, and the log of the stages says that {done} are done"
    );
    Ok(())
}

/// What is said of an original beside it, and by its own name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Record {
    /// The photo it is a sidecar of.
    pub photo: Option<String>,
    /// The name it had, from its signed record.
    pub name: Option<String>,
    /// How its file in the library ends.
    pub ending: String,
}

/// The records beside the originals of a library, by the id of the asset.
pub(super) fn records(library: &Path) -> Result<BTreeMap<String, Record>> {
    let media = media(library);
    let mut paths = Vec::new();
    files_below(&media, &mut paths)?;
    let mut found = BTreeMap::new();
    for path in paths {
        let Some(asset) = asset_of_original(&relative(&media, &path)) else {
            continue;
        };
        let record = path.with_file_name(own_file(&asset, RECORD));
        let bytes = fs::read(&record).with_context(|| format!("reading {}", record.display()))?;
        let record = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1)
            .map_err(|error| eyre::eyre!("{}: {error}", record.display()))?;
        let ending = path.extension().unwrap_or_default();
        let record = Record {
            photo: record.photo().map(|photo| photo.to_string()),
            name: record.original_filename.clone(),
            ending: ending.to_string_lossy().into_owned(),
        };
        found.insert(asset, record);
    }
    Ok(found)
}

/// That the record of each original has the name of the file it was, and its file in the library the
/// ending of that name. One that was in two places has either name.
pub(super) fn named(
    files: &[SourceFile],
    originals: &BTreeMap<String, String>,
    records: &BTreeMap<String, Record>,
) -> Result<()> {
    let mut names: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for file in files {
        let name = file.path.rsplit('/').next().unwrap_or(&file.path);
        names.entry(&file.sha256).or_default().insert(name);
    }
    for (asset, hash) in originals {
        let names = names
            .get(hash.as_str())
            .with_context(|| format!("asset {asset} is no file of the source"))?;
        let record = records
            .get(asset)
            .with_context(|| format!("asset {asset}, which was {names:?}, has no record"))?;
        let name = record.name.as_deref().unwrap_or_default();
        ensure!(
            names.contains(name) && record.ending == ending(name),
            "asset {asset} was {names:?}, and is called {name:?} and ends in {:?}",
            record.ending
        );
    }
    Ok(())
}

/// That each file the rehearsal made is whole in the library or, with `at_source`, still where it
/// was made.
pub(super) fn nothing_lost(
    files: &[SourceFile],
    at_source: &BTreeMap<String, String>,
    originals: &BTreeMap<String, String>,
) -> Result<()> {
    let held: BTreeSet<&String> = originals.values().collect();
    let lost: Vec<&str> = files
        .iter()
        .filter(|file| at_source.get(&file.path) != Some(&file.sha256))
        .filter(|file| !held.contains(&file.sha256))
        .map(|file| file.path.as_str())
        .collect();
    ensure!(
        lost.is_empty(),
        "{} file(s) are neither whole at the source nor in the library: {}",
        lost.len(),
        some(&lost)
    );
    Ok(())
}

/// That a copying import left every source as it was.
pub(super) fn source_untouched(
    files: &[SourceFile],
    at_source: &BTreeMap<String, String>,
) -> Result<()> {
    let made: BTreeMap<String, String> = files
        .iter()
        .map(|file| (file.path.clone(), file.sha256.clone()))
        .collect();
    same("the source", &made, at_source)
}

/// That an import which moves files has each of them whole in one of its two places and not in both,
/// and nothing else at the source.
pub(super) fn in_one_place(
    files: &[SourceFile],
    at_source: &BTreeMap<String, String>,
    originals: &BTreeMap<String, String>,
) -> Result<()> {
    let left: Vec<SourceFile> = files
        .iter()
        .filter(|file| at_source.contains_key(&file.path))
        .cloned()
        .collect();
    source_untouched(&left, at_source)?;
    let mut wanted = BTreeMap::new();
    for file in files {
        *wanted.entry(file.sha256.clone()).or_insert(0) += 1;
    }
    let mut found = BTreeMap::new();
    for hash in at_source.values().chain(originals.values()) {
        *found.entry(hash.clone()).or_insert(0) += 1;
    }
    same("the source and the library together", &wanted, &found)
}

/// What the file system calls each file below `root`. A rename keeps it, and a copy has another.
pub(super) fn inodes(root: &Path) -> Result<BTreeSet<u64>> {
    let mut paths = Vec::new();
    files_below(root, &mut paths)?;
    paths
        .iter()
        .map(|path| inode(path).with_context(|| format!("looking at {}", path.display())))
        .collect()
}

#[cfg(unix)]
fn inode(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt as _;
    Ok(fs::symlink_metadata(path)?.ino())
}

#[cfg(not(unix))]
fn inode(_: &Path) -> std::io::Result<u64> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// That the library has each distinct file once, and nothing else.
pub(super) fn whole_library(
    files: &[SourceFile],
    originals: &BTreeMap<String, String>,
) -> Result<()> {
    let once = |hashes: Vec<&String>| {
        let mut counts = BTreeMap::new();
        for hash in hashes {
            *counts.entry(hash.clone()).or_insert(0) += 1;
        }
        counts
    };
    let made: BTreeMap<String, i32> = files.iter().map(|file| (file.sha256.clone(), 1)).collect();
    same("the originals", &made, &once(originals.values().collect()))
}

/// That `found` is `wanted`, or an error that names what differs.
pub(super) fn same<V: PartialEq + std::fmt::Debug>(
    what: &str,
    wanted: &BTreeMap<String, V>,
    found: &BTreeMap<String, V>,
) -> Result<()> {
    let missing: Vec<&str> = keys_not_in(wanted, found);
    let extra: Vec<&str> = keys_not_in(found, wanted);
    let changed: Vec<String> = wanted
        .iter()
        .filter_map(|(key, value)| Some((key, value, found.get(key)?)))
        .filter(|(_, value, now)| value != now)
        .map(|(key, value, now)| format!("{key}: {value:?} is now {now:?}"))
        .collect();
    let changed: Vec<&str> = changed.iter().map(String::as_str).collect();
    ensure!(
        missing.is_empty() && extra.is_empty() && changed.is_empty(),
        "{what}: {} missing ({}), {} too many ({}), {} different ({})",
        missing.len(),
        some(&missing),
        extra.len(),
        some(&extra),
        changed.len(),
        some(&changed)
    );
    Ok(())
}

fn keys_not_in<'a, V>(these: &'a BTreeMap<String, V>, those: &BTreeMap<String, V>) -> Vec<&'a str> {
    these
        .keys()
        .filter(|key| !those.contains_key(*key))
        .map(String::as_str)
        .collect()
}

/// The first few of `items`.
fn some(items: &[&str]) -> String {
    const SHOWN: usize = 5;
    let mut shown = items[..items.len().min(SHOWN)].join(", ");
    if items.len() > SHOWN {
        shown.push_str(", ...");
    }
    shown
}

#[cfg(test)]
mod tests;
