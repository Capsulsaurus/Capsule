//! Completing and correcting a name: a fuzzy prefix match over every key in the index
//! (SSoT: design/search § Suggestions: fst).
//!
//! An `fst` set answers for the names up to one id, and the names added since are compared one by
//! one. The set is a file beside the catalog, read whole and checked before use, and replaced by
//! rename. A library with few names has no file at all.

use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use fst::{IntoStreamer as _, Set, Streamer as _};
use levenshtein_automata::{Distance, LevenshteinAutomatonBuilder};
use sha2::{Digest as _, Sha256};

/// How many names may be newer than the map before it is built again.
pub(super) const REBUILD_AFTER: usize = 4096;
/// The most candidates one lookup keeps.
const KEPT: usize = 256;
/// The most keys one lookup reads.
const VISITED: usize = 65_536;
/// The longest text that is matched with edits, in characters.
const LONGEST: usize = 64;

const MAGIC: &[u8; 8] = b"CAPSNAM1";
const HEADER: usize = MAGIC.len() + 8 + 32;

/// Where a library keeps its map.
pub(super) fn map_path(root: &Path) -> PathBuf {
    root.join(".library").join("search-names.fst")
}

/// The keys of the names up to `through`.
#[derive(Debug, Default)]
pub(super) struct NameMap {
    keys: Set<Vec<u8>>,
    /// The newest name in it.
    pub through: i64,
}

fn digest(through: i64, keys: &[u8]) -> [u8; 32] {
    let mut digest = Sha256::new_with_prefix(through.to_le_bytes());
    digest.update(keys);
    digest.finalize().into()
}

impl NameMap {
    /// The map at `path`; an empty one when there is none, or when it is damaged.
    pub(super) fn read(path: &Path) -> Self {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Self::default(),
            Err(e) => {
                tracing::warn!(error = %e, "search: the suggestion map cannot be read");
                return Self::default();
            }
        };
        Self::decode(&bytes).unwrap_or_else(|| {
            tracing::warn!("search: the suggestion map is damaged and is not used");
            Self::default()
        })
    }

    /// The checksum comes first: an `fst` trusts its own bytes.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let (header, keys) = bytes.split_at_checked(HEADER)?;
        let (magic, header) = header.split_at(MAGIC.len());
        let (through, checksum) = header.split_at(8);
        let through = i64::from_le_bytes(through.try_into().ok()?);
        if magic != MAGIC || checksum != digest(through, keys) {
            return None;
        }
        Some(Self {
            keys: Set::new(keys.to_vec()).ok()?,
            through,
        })
    }

    /// A map of `keys`, which are sorted and distinct, written to `path`.
    pub(super) fn write(path: &Path, keys: &[String], through: i64) -> io::Result<Self> {
        let keys = Set::from_iter(keys).map_err(io::Error::other)?;
        let body = keys.as_fst().as_bytes();
        let directory = path.parent().unwrap_or(Path::new("."));
        let mut file = tempfile_in(directory)?;
        file.1.write_all(MAGIC)?;
        file.1.write_all(&through.to_le_bytes())?;
        file.1.write_all(&digest(through, body))?;
        file.1.write_all(body)?;
        file.1.sync_all()?;
        std::fs::rename(&file.0, path)?;
        tracing::debug!(
            keys = keys.len(),
            bytes = body.len(),
            "search: suggestion map written"
        );
        Ok(Self { keys, through })
    }

    /// Up to [`KEPT`] keys that `text`, already folded, is a prefix of within its budget of
    /// edits, with their distance, and whether every key was considered. `newer` are the keys
    /// added since the map was built. `alive` says whether a key still counts.
    pub(super) fn nearest(
        &self,
        text: &str,
        newer: &[String],
        mut alive: impl FnMut(&str) -> rusqlite::Result<bool>,
    ) -> rusqlite::Result<(Vec<(String, u8)>, bool)> {
        let mut found: BTreeMap<String, u8> = BTreeMap::new();
        let mut visited = 0;
        for edits in 0..=budget(text) {
            let automaton = LevenshteinAutomatonBuilder::new(edits, true).build_prefix_dfa(text);
            let mut from_map = self.keys.search(&automaton).into_stream();
            let mut from_newer = newer
                .iter()
                .filter(|key| automaton.eval(key.as_bytes()) != Distance::AtLeast(edits + 1));
            loop {
                let key = match from_map.next() {
                    Some(key) => String::from_utf8_lossy(key).into_owned(),
                    None => match from_newer.next() {
                        Some(key) => key.clone(),
                        None => break,
                    },
                };
                if visited == VISITED {
                    return Ok((ordered(found), false));
                }
                visited += 1;
                // An earlier pass found it closer.
                if !found.contains_key(&key) && alive(&key)? {
                    found.insert(key, edits);
                }
            }
            if found.len() >= KEPT {
                break;
            }
        }
        Ok((ordered(found), true))
    }
}

/// How many edits `text` is allowed.
fn budget(text: &str) -> u8 {
    match text.chars().count() {
        0..=3 => 0,
        4..=7 => 1,
        8..=LONGEST => 2,
        _ => 0,
    }
}

/// The closest first, then in key order. Cut by the caller, who ranks what is as close.
fn ordered(found: BTreeMap<String, u8>) -> Vec<(String, u8)> {
    let mut found: Vec<_> = found.into_iter().collect();
    found.sort_by_key(|(_, edits)| *edits);
    found
}

/// A new file beside the map. The library's lock means nobody else writes one.
fn tempfile_in(directory: &Path) -> io::Result<(PathBuf, std::fs::File)> {
    let path = directory.join("search-names.fst.new");
    let file = std::fs::File::create(&path)?;
    Ok((path, file))
}

#[cfg(test)]
mod tests;
