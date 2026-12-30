//! What the library lists, compared with what was generated: which file is with which photo, and
//! which files a search finds.

use std::collections::{BTreeMap, BTreeSet};

use eyre::{ContextCompat as _, Result, ensure};
use serde_json::Value;

use super::source::{Kind, SourceFile};
use super::{check, list, text};

/// The ids of the assets a document lists. A search says how many there are, and has to list all.
pub(super) fn ids(document: &Value) -> Result<BTreeSet<String>> {
    let assets = list(document, "assets")?;
    if let Some(total) = document.get("total") {
        ensure!(
            total.as_u64() == Some(assets.len() as u64),
            "the search finds {total} and lists {}",
            assets.len()
        );
    }
    assets.iter().map(|asset| text(asset, "asset_id")).collect()
}

/// That a list has exactly the assets that were chosen.
pub(super) fn chosen(
    what: &str,
    wanted: &BTreeSet<String>,
    found: &BTreeSet<String>,
) -> Result<()> {
    ensure!(!wanted.is_empty(), "nothing was chosen for {what}");
    let once = |ids: &BTreeSet<String>| ids.iter().map(|id| (id.clone(), ())).collect();
    check::same(what, &once(wanted), &once(found))
}

/// The members of each stack, by its id.
pub(super) fn stacks(document: &Value) -> Result<BTreeMap<String, BTreeSet<String>>> {
    list(document, "stacks")?
        .iter()
        .map(|stack| {
            let members = list(stack, "members")?
                .iter()
                .map(|member| text(member, "asset_id"))
                .collect::<Result<_>>()?;
            Ok((text(stack, "stack_id")?, members))
        })
        .collect()
}

/// That each RAW is in one stack with its JPEG and nothing else, each sidecar is on its photo, and
/// all others are on the timeline by themselves.
pub(super) fn grouped(
    files: &[SourceFile],
    assets: &BTreeMap<&str, &str>,
    stacks: &BTreeMap<String, BTreeSet<String>>,
    timeline: &BTreeSet<String>,
    records: &BTreeMap<String, check::Record>,
) -> Result<()> {
    let asset_of = |file: &SourceFile| {
        let asset = assets.get(file.sha256.as_str());
        asset
            .map(|asset| (*asset).to_owned())
            .with_context(|| format!("{} has no asset", file.path))
    };
    let mut photos = BTreeMap::new();
    for file in files.iter().filter(|file| file.kind == Kind::Photo) {
        photos.insert(file.group(), asset_of(file)?);
    }
    let (mut alone, mut together) = (BTreeSet::new(), BTreeSet::new());
    for file in files {
        let asset = asset_of(file)?;
        let photo = photos.get(file.group());
        let on = &records
            .get(&asset)
            .with_context(|| format!("{} has no record", file.path))?
            .photo;
        let wanted = match file.kind {
            Kind::Sidecar => {
                Some(photo.with_context(|| format!("{} has no photo beside it", file.path))?)
            }
            _ => None,
        };
        ensure!(
            on.as_ref() == wanted,
            "{} is attached to {on:?}, and {wanted:?} was expected",
            file.path
        );
        match (file.kind, photo) {
            (Kind::Sidecar, _) => {}
            (Kind::Raw, Some(photo)) => {
                together.insert(BTreeSet::from([asset, photo.clone()]));
            }
            _ => {
                alone.insert(asset);
            }
        }
    }
    chosen("the timeline", &alone, timeline)?;
    let found: BTreeSet<BTreeSet<String>> = stacks.values().cloned().collect();
    ensure!(
        !together.is_empty() && found == together && stacks.len() == together.len(),
        "{} stacks are not as {} RAWs stand beside their photos, such as {:?}",
        stacks.len(),
        together.len(),
        found.symmetric_difference(&together).next()
    );
    Ok(())
}

/// That each exported file has exactly the name it was imported with, or is in the `renamed` list of
/// the `report` for a reason that holds, and that each sidecar is beside its photo under that one's
/// name. `exported` has the hash of each file by its path. Returns how many have another name.
pub(super) fn exported(
    files: &[SourceFile],
    exported: &BTreeMap<String, String>,
    report: &Value,
) -> Result<usize> {
    let mut names: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for file in files {
        let names = names.entry(&file.sha256).or_default();
        names.insert(name_of(&file.path));
    }
    let mut renamed = BTreeMap::new();
    for file in list(report, "renamed")? {
        let said = (text(file, "imported")?, text(file, "reason")?);
        renamed.insert(text(file, "path")?, said);
    }
    let others = renamed.len();
    let mut path_of = BTreeMap::new();
    for (path, hash) in exported {
        let names = names
            .get(hash.as_str())
            .with_context(|| format!("{path} is no file of the source"))?;
        path_of.insert(hash.as_str(), path.as_str());
        let Some((imported, reason)) = renamed.remove(path) else {
            ensure!(
                names.contains(name_of(path)),
                "{path} was imported as {names:?}, and the report does not say it was renamed"
            );
            continue;
        };
        let taken = || {
            let wanted = path
                .strip_suffix(name_of(path))
                .unwrap_or_default()
                .to_owned()
                + &imported;
            exported
                .keys()
                .any(|other| other != path && other.to_lowercase() == wanted.to_lowercase())
        };
        let holds = match reason.as_str() {
            "clash" => taken(),
            // The place a rehearsal exports to is no file system of Windows.
            "not_held" => imported.len() > 220 || imported.contains(char::is_control),
            // Its place is looked at below.
            "follows_photo" => files
                .iter()
                .any(|file| file.kind == Kind::Sidecar && file.sha256 == *hash),
            _ => false,
        };
        ensure!(
            names.contains(imported.as_str()) && name_of(path) != imported && holds,
            "{path}, imported as {names:?}, is said to be {imported:?} renamed for {reason}"
        );
    }
    ensure!(
        renamed.is_empty(),
        "the report names files as renamed that are not there: {renamed:?}"
    );

    let photos: BTreeMap<&str, &str> = files
        .iter()
        .filter(|file| file.kind == Kind::Photo)
        .map(|file| (file.group(), file.sha256.as_str()))
        .collect();
    for file in files.iter().filter(|file| file.kind == Kind::Sidecar) {
        let Some(path) = path_of.get(file.sha256.as_str()) else {
            continue;
        };
        let photo = photos
            .get(file.group())
            .and_then(|hash| path_of.get(hash))
            .with_context(|| format!("{path} was exported without its photo"))?;
        let stem = photo.rsplit_once('.').map_or(*photo, |(stem, _)| stem);
        let rest = path.strip_prefix(photo).or_else(|| path.strip_prefix(stem));
        let ending = name_of(&file.path).rsplit('.').next().unwrap_or_default();
        ensure!(
            rest.and_then(|rest| rest.strip_prefix('.')) == Some(ending),
            "{path} is not beside its photo {photo}"
        );
    }
    Ok(others)
}

/// The last part of a path.
fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

#[cfg(test)]
mod tests;
