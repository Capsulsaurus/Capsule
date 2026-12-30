//! Files in the source that no import may take: what an operating system or an editor wrote beside
//! the photos, names that the library keeps for its own files, and another library. An import that
//! moves its files has to name each, because whoever deletes the source afterwards reads there what
//! is still in it.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use eyre::{Context, ContextCompat as _, Result, ensure};
use serde_json::Value;

use super::check;

/// The reason a report gives for a file that is never imported, whatever the mode.
pub(super) const NEVER: &str = "never_imported";
/// The reason for a name that the library takes for one of its own.
const RESERVED: &str = "reserved_name";
/// The reason for a file of another library.
pub(super) const OTHER_LIBRARY: &str = "other_library";

/// The files beside the photos, and the reason for each.
const BESIDE: &[(&str, &str)] = &[
    (".DS_Store", NEVER),
    ("._IMG_0000.jpg", NEVER),
    ("Old disk/Thumbs.db", NEVER),
    ("Old disk/desktop.ini", NEVER),
    ("Old disk/._IMG_0001.jpg", NEVER),
    ("Old disk/Edit.dra/.dra/project.db", NEVER),
    ("Old disk/Edit.dra/.dra/deep/still.jpg", NEVER),
    ("unfinished.tmp", RESERVED),
    ("Old disk/IMG_9999.jpg.tmp", RESERVED),
    ("Old disk/record.cbor", RESERVED),
];

/// One file that stays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stray {
    pub sha256: String,
    /// Why, as the report says it.
    pub because: &'static str,
}

/// The files that stay, by their path in the source.
pub(super) type Strays = BTreeMap<String, Stray>;

/// Write the files beside the photos below `root`. Without `all`, only those that a copying import
/// leaves out too.
pub(super) fn plant(root: &Path, all: bool) -> Result<Strays> {
    let mut strays = Strays::new();
    for &(path, because) in BESIDE.iter().filter(|(_, why)| all || *why == NEVER) {
        let at = root.join(path);
        let folder = at.parent().context("a stray is in a folder")?;
        fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
        let content = format!("a stray called {path}");
        fs::write(&at, content).with_context(|| format!("writing {}", at.display()))?;
        let sha256 = check::hash(&at)?;
        strays.insert(path.to_owned(), Stray { sha256, because });
    }
    Ok(strays)
}

/// Every file of the library in `folder` of the source, which another import must leave whole.
pub(super) fn of_library(root: &Path, folder: &str) -> Result<Strays> {
    let because = OTHER_LIBRARY;
    Ok(check::hashes(&root.join(folder))?
        .into_iter()
        .map(|(path, sha256)| (format!("{folder}/{path}"), Stray { sha256, because }))
        .collect())
}

/// Take `strays` out of the hashes of the source, each of which has to be there as it was.
pub(super) fn without(
    strays: &Strays,
    mut at_source: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut found = BTreeMap::new();
    for path in strays.keys() {
        if let Some(sha256) = at_source.remove(path) {
            found.insert(path.clone(), sha256);
        }
    }
    let wanted = strays
        .iter()
        .map(|(path, stray)| (path.clone(), stray.sha256.clone()))
        .collect();
    check::same("the files that no import takes", &wanted, &found)?;
    Ok(at_source)
}

/// That `report` names each of `strays` with its reason, and no other file as left behind.
pub(super) fn named(report: &Value, source: &Path, strays: &Strays) -> Result<()> {
    let outcomes = report["outcomes"]
        .as_array()
        .context("the report has no list `outcomes`")?;
    let mut found = BTreeMap::new();
    for outcome in outcomes {
        if outcome["status"] == "left_in_place" {
            let path = outcome["path"].as_str().context("an outcome has no path")?;
            let because = outcome["left_because"].as_str().unwrap_or("no reason");
            found.insert(path.to_owned(), because.to_owned());
        }
    }
    let wanted = strays
        .iter()
        .map(|(path, stray)| {
            let path = source.join(path).to_string_lossy().into_owned();
            (path, stray.because.to_owned())
        })
        .collect();
    check::same("the files the report says it left", &wanted, &found)?;
    ensure!(
        report["left_in_place"].as_u64() == Some(strays.len() as u64),
        "`left_in_place` is {}, and {} files are named",
        report["left_in_place"],
        strays.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests;
