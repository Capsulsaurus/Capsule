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

#[cfg(test)]
mod tests;
