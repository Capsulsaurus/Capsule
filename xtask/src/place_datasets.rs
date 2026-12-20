//! `place-datasets <index-v3.json>`: the index of place-name datasets a build pins.
//!
//! Reads the index a placewise data release publishes and writes
//! `capsule-library/src/places/datasets.json`, which is compiled into every client: what
//! `capsule_library::places::datasets` needs of each file, its SHA-256 above all. It leaves out
//! the kinds no place name is made from (parks, postcodes, landmarks), the dataset that is
//! already inside the program, and every share-alike one (design/places N7 and N9, licensing W3).
//! Check the index's own provenance before running it: from here on its hashes are trusted.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use eyre::{Context as _, ContextCompat as _, Result, ensure};
use serde_json::{Map, Value, json};

/// The file this writes, from the repository's root.
pub(crate) const PINNED: &str = "capsule-library/src/places/datasets.json";

/// The kinds of dataset a name is made from.
const KINDS: [&str; 5] = ["base", "country", "towns", "water", "names"];

/// What a client reads of a dataset.
const FIELDS: [&str; 9] = [
    "url",
    "sha256",
    "size_bytes",
    "installed_bytes",
    "kind",
    "covers",
    "languages",
    "requires",
    "fallback",
];

/// Write the pinned index from the one at `source`.
pub(crate) fn run(root: &Path, source: &Path) -> Result<()> {
    let text = fs::read_to_string(source).wrap_err_with(|| format!("read {}", source.display()))?;
    let pinned = pin(&text)?;
    let count = pinned["packs"].as_object().map_or(0, Map::len);
    let path = root.join(PINNED);
    fs::write(&path, render(&pinned)?).wrap_err_with(|| format!("write {}", path.display()))?;
    println!(
        "Wrote {PINNED}: {count} datasets of release {}",
        pinned["version"]
    );
    Ok(())
}

/// The document with a line for each mirror, source and dataset: small enough to compile in, and
/// a new release still reads as a diff.
fn render(pinned: &Value) -> Result<String> {
    let mut out = String::from("{");
    for (i, (key, value)) in pinned.as_object().into_iter().flatten().enumerate() {
        out.push_str(if i == 0 { "\n" } else { ",\n" });
        write!(out, "  {}: ", json!(key))?;
        match value {
            Value::Object(entries) => {
                let lines: Vec<String> = entries
                    .iter()
                    .map(|(name, entry)| format!("    {}: {entry}", json!(name)))
                    .collect();
                write!(out, "{{\n{}\n  }}", lines.join(",\n"))?;
            }
            _ => write!(out, "{value}")?,
        }
    }
    out.push_str("\n}\n");
    Ok(out)
}

/// The pinned form of the release index `text`.
pub(crate) fn pin(text: &str) -> Result<Value> {
    let index: Value = serde_json::from_str(text).wrap_err("the index is not JSON")?;
    ensure!(index["schema"] == 3, "the index's schema is not 3");
    let mirrors = index["mirrors"].as_array().wrap_err("no `mirrors`")?;
    ensure!(!mirrors.is_empty(), "`mirrors` is empty");
    for mirror in mirrors {
        let address = mirror.as_str().unwrap_or_default();
        ensure!(address.starts_with("https://"), "{mirror} is not https");
    }
    let packs = index["packs"].as_object().wrap_err("no `packs`")?;
    let sources = index["sources"].as_object().wrap_err("no `sources`")?;

    let mut kept = Map::new();
    let mut used = BTreeSet::new();
    for (name, pack) in packs {
        let wanted = pack["kind"].as_str().is_some_and(|k| KINDS.contains(&k));
        if !wanted || share_alike(name, pack) {
            continue;
        }
        for key in ["url", "sha256", "size_bytes"] {
            ensure!(!pack[key].is_null(), "{name} has no `{key}`");
        }
        for id in pack["sources"].as_array().into_iter().flatten() {
            used.insert(id.as_str().wrap_err("a source id is not text")?);
        }
        let fields = FIELDS
            .iter()
            .filter(|key| !pack[**key].is_null())
            .map(|key| ((*key).to_owned(), pack[*key].clone()));
        kept.insert(name.clone(), Value::Object(fields.collect()));
    }
    // A dataset can name one that was left out, which the resolver would refuse.
    let names: BTreeSet<String> = kept.keys().cloned().collect();
    kept.retain(|_, pack| list(&pack["requires"]).all(|needed| names.contains(needed)));
    let names: BTreeSet<String> = kept.keys().cloned().collect();
    for pack in kept.values_mut() {
        let fallback: Vec<Value> = list(&pack["fallback"])
            .filter(|name| names.contains(*name))
            .map(Value::from)
            .collect();
        pack["fallback"] = Value::Array(fallback);
    }
    let mut credits = Map::new();
    for id in used {
        let source = sources
            .get(id)
            .wrap_err_with(|| format!("no source {id}"))?;
        let licence = source["licence"].as_str().unwrap_or_default();
        ensure!(
            !licence.contains("-SA") && !licence.starts_with("ODbL"),
            "{id} is share-alike ({licence}) but its dataset is not marked so"
        );
        credits.insert(id.to_owned(), source.clone());
    }
    Ok(json!({
        "schema": 3,
        "version": index["version"],
        "mirrors": mirrors,
        "sources": credits,
        "packs": kept,
    }))
}

fn share_alike(name: &str, pack: &Value) -> bool {
    name.ends_with("-sa") || pack["share_alike"] == true
}

fn list(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

#[cfg(test)]
mod tests;
