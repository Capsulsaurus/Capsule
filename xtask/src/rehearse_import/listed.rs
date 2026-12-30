//! What the library lists, compared with what was generated: which file is with which photo, and
//! which files a search finds.

use std::collections::{BTreeMap, BTreeSet};

use eyre::{ContextCompat as _, Result, ensure};
use serde_json::Value;
use unicode_normalization::UnicodeNormalization as _;

use super::source::{Kind, SourceFile};
use super::{check, list, text};

/// The bytes an export keeps of a name that is too long (rule N1).
const LONGEST: usize = 220;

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
    let others: BTreeMap<String, String> = renamed
        .iter()
        .map(|(path, (_, reason))| (path.clone(), reason.clone()))
        .collect();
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
        // The new name of a sidecar is that of its photo, which is looked at below.
        let is_sidecar = files
            .iter()
            .any(|file| file.kind == Kind::Sidecar && file.sha256 == *hash);
        let holds = match reason.as_str() {
            "clash" => taken() && (is_sidecar || is_numbered(name_of(path), &imported)),
            // The place a rehearsal exports to is no file system of Windows.
            "not_held" => {
                (imported.len() > LONGEST || imported.contains(char::is_control))
                    && (is_sidecar || is_cut(name_of(path), &imported))
            }
            "follows_photo" => is_sidecar,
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
    let media: BTreeSet<&str> = files
        .iter()
        .filter(|file| file.kind != Kind::Sidecar)
        .filter_map(|file| path_of.get(file.sha256.as_str()).copied())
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
        // Where two photos share a stem, only the whole name of one says which the sidecar is of.
        let tells_apart = || {
            let shares = |other: &&str| *other != *photo && stem_key(other) == stem_key(photo);
            path.starts_with(*photo) && media.iter().any(shares)
        };
        ensure!(
            others.get(*path).is_none_or(|why| why != "follows_photo")
                || others.contains_key(*photo)
                || tells_apart(),
            "{path} is said to be renamed for its photo {photo}, which has its own name and stem"
        );
    }
    Ok(others.len())
}

/// `name` before its ending, and the ending with its dot. A first dot begins none.
fn split(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(at) if at > 0 => name.split_at(at),
        _ => (name, ""),
    }
}

/// What the paths of two photos have in common that a sidecar named by the stem could be of.
fn stem_key(path: &str) -> String {
    let stem = path.strip_suffix(split(name_of(path)).1).unwrap_or(path);
    stem.nfc().collect::<String>().to_lowercase()
}

/// `stem` without a counter such as ` (2)` at its end, and whether it had one.
fn without_number(stem: &str) -> (&str, bool) {
    let number = |counter: &str| counter.parse::<usize>().is_ok_and(|number| number > 1);
    match stem
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
    {
        Some((before, counter)) if number(counter) => (before, true),
        _ => (stem, false),
    }
}

/// Whether `name` is `imported` with a counter before the ending, and nothing else changed.
fn is_numbered(name: &str, imported: &str) -> bool {
    let ((stem, ending), (wanted, same)) = (split(name), split(imported));
    without_number(stem) == (wanted, true) && ending == same
}

/// Whether `name` is what is left of an `imported` name that no place holds: all of it or its first
/// [`LONGEST`] bytes, with `_` for some characters, a counter if need be, and the same ending if that
/// is one an original keeps. A name that Windows takes for a device gets a `_` more, which this does
/// not know: no file of a rehearsal has one.
fn is_cut(name: &str, imported: &str) -> bool {
    let ((stem, ending), (wanted, same)) = (split(name), split(imported));
    let is_kept = (2..=17).contains(&same.len())
        && same
            .bytes()
            .skip(1)
            .all(|byte| byte.is_ascii_alphanumeric());
    // An imported name may itself end in what looks like a counter.
    [stem, without_number(stem).0].into_iter().any(|stem| {
        if is_kept {
            ending == same && is_beginning(stem, wanted)
        } else {
            is_beginning(&format!("{stem}{ending}"), imported)
        }
    })
}

/// Whether `text` is as much of `whole` as [`LONGEST`] bytes hold, without spaces around it and dots
/// at its end, and with `_` for some characters.
fn is_beginning(text: &str, whole: &str) -> bool {
    let whole: String = whole.trim().nfc().collect();
    let mut rest = whole.chars();
    let is_same = text
        .chars()
        .all(|now| rest.next().is_some_and(|was| now == was || now == '_'));
    // Dots and spaces at the cut are dropped too, so what follows them is what had no room.
    let is_dropped = |c: char| c == '.' || c.is_whitespace();
    let rest = rest.as_str();
    let after = rest.trim_start_matches(is_dropped);
    let next = after.chars().next().map_or(0, char::len_utf8);
    let reached = text.len() + rest.len() - after.len() + next;
    is_same && !text.is_empty() && text.len() <= LONGEST && (after.is_empty() || reached > LONGEST)
}

/// The last part of a path.
fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

#[cfg(test)]
mod tests;
