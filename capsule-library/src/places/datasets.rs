//! The place-name datasets a client can fetch, and those it holds (SSoT: design/places, rules N7
//! to N9).
//!
//! [`Catalogue::pinned`] is one data release's index, compiled into the program: every file's
//! size and SHA-256, the mirrors that serve them, and the credit each source asks for.
//! `cargo run -p xtask -- place-datasets` writes it, already without the datasets no name is made
//! from and the share-alike ones. Nothing here opens a network connection: the fetch itself is
//! `capsule_sdk::places`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::{fs, io};

use placewise::pack::pw::Pw;
use placewise_store::resolver::{Preferences, Region, resolve};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Languages, OfflineGeocoder, PlaceError, WORLD, identity, pack};
use crate::utils::hash_file;

/// The kinds of dataset a name is made from, besides the languages' own.
const KINDS: [&str; 4] = ["base", "country", "towns", "water"];

/// An installed dataset's file extension.
const EXTENSION: &str = "pw";

/// The release this build accepts datasets from.
#[derive(Debug)]
pub struct Catalogue {
    /// The document, as the geocoder's own resolver reads it.
    document: Value,
    index: Index,
}

#[derive(Debug, Deserialize)]
struct Index {
    version: String,
    mirrors: Vec<String>,
    packs: BTreeMap<String, Entry>,
    sources: BTreeMap<String, Source>,
}

#[derive(Debug, Deserialize)]
struct Entry {
    url: String,
    sha256: String,
    size_bytes: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct Source {
    title: String,
    url: String,
    licence: String,
    licence_url: Option<String>,
    credit: String,
    notice: Option<String>,
}

/// One file to fetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Dataset {
    /// Its name, such as `world` or `can`.
    pub name: String,
    /// The file's name, on a mirror and on this device.
    pub file: String,
    /// The SHA-256 it must have, in lowercase hex.
    pub sha256: String,
    /// Its size in bytes.
    pub size_bytes: u64,
}

/// What the user wants names for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    /// Countries to have in full detail, as ISO 3166-1 alpha-2 codes. The rest of the world is
    /// always there, with its larger cities.
    pub regions: Vec<String>,
    /// The languages to have names in, besides each place's own and English.
    pub languages: Languages,
}

/// The datasets a [`Selection`] needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    /// The release they are from.
    pub version: String,
    /// Those this device already holds, whole.
    pub held: Vec<Dataset>,
    /// Those to fetch, in the order to fetch them.
    pub missing: Vec<Dataset>,
    /// What was asked for that no dataset has, in English.
    pub gaps: Vec<String>,
}

impl Plan {
    /// How many bytes a fetch transfers.
    #[must_use]
    pub fn download_bytes(&self) -> u64 {
        self.missing.iter().map(|d| d.size_bytes).sum()
    }
}

/// The credit a source asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Credit {
    /// The source's name.
    pub title: String,
    /// Its page.
    pub url: String,
    /// Its licence, as an SPDX identifier.
    pub licence: String,
    /// The licence's page.
    pub licence_url: Option<String>,
    /// The line to show.
    pub credit: String,
    /// What the licence wants shown besides the line.
    pub notice: Option<String>,
    /// What users must know about the data taken from it.
    pub caveats: Vec<String>,
    /// The datasets it is in.
    pub datasets: Vec<String>,
}

impl Catalogue {
    /// The release pinned in this build.
    #[must_use]
    pub fn pinned() -> &'static Self {
        static PINNED: LazyLock<Catalogue> = LazyLock::new(|| {
            Catalogue::parse(include_str!("datasets.json"))
                .expect("the committed index is valid: a test parses it")
        });
        &PINNED
    }

    /// Read an `index-v3.json` that `xtask place-datasets` prepared.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Dataset`] when it is not one, or names a file or mirror no client may use.
    pub fn parse(json: &str) -> Result<Self, PlaceError> {
        let bad = |what: String| PlaceError::Dataset(format!("the index of datasets: {what}"));
        let document: Value = serde_json::from_str(json).map_err(|e| bad(e.to_string()))?;
        let index = Index::deserialize(&document).map_err(|e| bad(e.to_string()))?;
        for (name, entry) in &index.packs {
            // The name becomes a path on this device and the end of a URL.
            if entry.url != format!("{name}-{}.{EXTENSION}", index.version)
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            {
                return Err(bad(format!("{name} has a file name that is not its own")));
            }
        }
        if index.mirrors.is_empty() {
            return Err(bad("it lists no mirror".to_owned()));
        }
        Ok(Self { document, index })
    }

    /// The release's version.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.index.version
    }

    /// The addresses that serve the release's files, in the order to try them.
    #[must_use]
    pub fn mirrors(&self) -> &[String] {
        &self.index.mirrors
    }

    /// The datasets `selection` needs, and which of them `store` lacks. A file there that is
    /// damaged counts as missing, so every one is read in full.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Dataset`] for a region that is no country code, or when a file cannot be
    /// read.
    pub fn plan(&self, selection: &Selection, store: &DatasetStore) -> Result<Plan, PlaceError> {
        let mut regions = Vec::new();
        for region in &selection.regions {
            let code = region.trim().to_ascii_uppercase();
            if code.len() != 2 || !code.bytes().all(|b| b.is_ascii_uppercase()) {
                return Err(PlaceError::Region(region.clone()));
            }
            regions.push(Region::Code(code));
        }
        let wanted = Preferences {
            languages: selection.languages.0.clone(),
            regions,
            kinds: KINDS.map(str::to_owned).to_vec(),
            ..Preferences::default()
        };
        let resolution = resolve(&self.document, &wanted, &BTreeMap::new(), true)
            .map_err(|e| PlaceError::Dataset(e.to_string()))?;
        let mut plan = Plan {
            version: resolution.version,
            held: Vec::new(),
            missing: Vec::new(),
            gaps: resolution.gaps.into_iter().map(|g| g.note).collect(),
        };
        for choice in resolution.packs {
            let entry = &self.index.packs[&choice.name];
            let dataset = Dataset {
                name: choice.name,
                file: entry.url.clone(),
                sha256: entry.sha256.clone(),
                size_bytes: entry.size_bytes,
            };
            if store.holds(&dataset)? {
                plan.held.push(dataset);
            } else {
                plan.missing.push(dataset);
            }
        }
        Ok(plan)
    }
}

/// The directory a device keeps its fetched datasets in.
#[derive(Debug, Clone)]
pub struct DatasetStore {
    root: PathBuf,
}

impl DatasetStore {
    /// The store at `root`, which need not exist yet.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where `dataset` is, or belongs.
    #[must_use]
    pub fn path(&self, dataset: &Dataset) -> PathBuf {
        self.root.join(&dataset.file)
    }

    /// Whether `dataset` is here with exactly the bytes it must have.
    fn holds(&self, dataset: &Dataset) -> Result<bool, PlaceError> {
        let failed = |e: io::Error| PlaceError::Dataset(format!("{}: {e}", dataset.file));
        let path = self.path(dataset);
        match fs::metadata(&path) {
            Ok(found) if found.len() == dataset.size_bytes => {}
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(failed(e)),
        }
        Ok(hash_file(&path).map_err(failed)?.to_hex() == dataset.sha256)
    }

    /// The files in use: those of the newest release whose world dataset is here. A release this
    /// build no longer pins stays in use until the next one is whole, because its files were
    /// checked against the pin of the build that fetched them.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Dataset`] when the directory cannot be read.
    pub fn in_use(&self) -> Result<Vec<PathBuf>, PlaceError> {
        let mut releases = self.releases()?;
        let newest = releases
            .iter()
            .filter(|(_, files)| files.contains_key(WORLD))
            .map(|(version, _)| version.clone())
            .max_by_key(|version| release_order(version));
        Ok(newest
            .and_then(|version| releases.remove(&version))
            .map_or_else(Vec::new, |files| files.into_values().collect()))
    }

    /// Every release's files here, by name.
    fn releases(&self) -> Result<BTreeMap<String, BTreeMap<String, PathBuf>>, PlaceError> {
        let failed = |e: io::Error| PlaceError::Dataset(e.to_string());
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(failed(e)),
        };
        let mut releases: BTreeMap<String, BTreeMap<String, PathBuf>> = BTreeMap::new();
        for entry in entries {
            let path = entry.map_err(failed)?.path();
            if path.extension().is_none_or(|e| e != EXTENSION) {
                continue;
            }
            let stem = path.file_stem().and_then(|s| s.to_str());
            if let Some((name, version)) = stem.and_then(|s| s.rsplit_once('-')) {
                let files = releases.entry(version.to_owned()).or_default();
                files.insert(name.to_owned(), path.clone());
            }
        }
        Ok(releases)
    }

    /// Remove the files of every release but the one in use. Called once a fetch is whole; on
    /// Unix a geocoder that has one mapped keeps reading it.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Dataset`] when the directory cannot be read or a file cannot be removed.
    pub fn remove_superseded(&self) -> Result<(), PlaceError> {
        let keep: BTreeSet<PathBuf> = self.in_use()?.into_iter().collect();
        if keep.is_empty() {
            return Ok(());
        }
        for path in self
            .releases()?
            .into_values()
            .flat_map(BTreeMap::into_values)
        {
            if !keep.contains(&path) {
                fs::remove_file(&path).map_err(|e| PlaceError::Dataset(e.to_string()))?;
                tracing::info!(file = %path.display(), "places: superseded dataset removed");
            }
        }
        Ok(())
    }

    /// The geocoder over the datasets in use, or over the bundled one when there are none.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Dataset`] when one cannot be read.
    pub fn geocoder(&self) -> Result<OfflineGeocoder, PlaceError> {
        OfflineGeocoder::open(self.in_use()?)
    }

    /// The credits of the datasets in use, read from the datasets themselves (rule N9), sorted by
    /// title. The bundled one is always credited, because it is always in the program.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Dataset`] when one cannot be read.
    pub fn credits(&self, catalogue: &Catalogue) -> Result<Vec<Credit>, PlaceError> {
        let bundled: BTreeMap<String, Source> =
            serde_json::from_str(placewise_world_admin::SOURCES_JSON)
                .map_err(|e| PlaceError::Dataset(e.to_string()))?;
        let mut credits: BTreeMap<String, Credit> = BTreeMap::new();
        let mut add = |manifest: &Value, dataset: &str| {
            let caveats = &manifest["caveats"];
            for id in manifest["sources"].as_array().into_iter().flatten() {
                let Some(id) = id.as_str() else { continue };
                let known = catalogue.index.sources.get(id).or_else(|| bundled.get(id));
                let credit = credits
                    .entry(id.to_owned())
                    .or_insert_with(|| Credit::of(id, known));
                credit.datasets.push(dataset.to_owned());
                if let Some(caveat) = caveats[id].as_str()
                    && !credit.caveats.iter().any(|c| c == caveat)
                {
                    credit.caveats.push(caveat.to_owned());
                }
            }
        };
        let static_pack = Pw::open_static(placewise_world_admin::PACK)?;
        add(static_pack.manifest(), "world-admin");
        for path in self.in_use()? {
            let pack = pack(Box::new(placewise_files::map_file(&path)?))?;
            add(pack.manifest(), &identity(&pack).0);
        }
        let mut credits: Vec<Credit> = credits.into_values().collect();
        credits.sort_by(|a, b| a.title.cmp(&b.title));
        Ok(credits)
    }
}

impl Credit {
    /// The credit for source `id`. A dataset from an older release can name one this build does
    /// not know; its id is still shown, because leaving a source out would hide it.
    fn of(id: &str, known: Option<&Source>) -> Self {
        let text =
            |field: fn(&Source) -> &String| known.map_or_else(String::new, |s| field(s).clone());
        Self {
            title: known.map_or_else(|| id.to_owned(), |s| s.title.clone()),
            url: text(|s| &s.url),
            licence: text(|s| &s.licence),
            licence_url: known.and_then(|s| s.licence_url.clone()),
            credit: text(|s| &s.credit),
            notice: known.and_then(|s| s.notice.clone()),
            caveats: Vec::new(),
            datasets: Vec::new(),
        }
    }
}

/// A release's place in order: `2026.12.1` is after `2026.12`, and `2027.2` before `2027.10`.
fn release_order(version: &str) -> Vec<u64> {
    version
        .split('.')
        .map(|part| part.parse().unwrap_or_default())
        .collect()
}

#[cfg(test)]
mod tests;
