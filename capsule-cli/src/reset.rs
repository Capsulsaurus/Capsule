//! `capsule reset`: delete the CLI's own directories. It never touches a library.

use std::path::{Path, PathBuf};

use colored::Colorize as _;
use eyre::{Result, eyre};
use serde::Serialize;

use crate::failure::{Failure, usage};
use crate::output::{self, finish};
use crate::utils::directories::{get_cache_dir, get_config_dir, get_data_dir};

/// Which directories to delete.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Chosen {
    pub(crate) config: bool,
    pub(crate) data: bool,
    pub(crate) cache: bool,
}

/// What became of one directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Removed,
    /// There was none.
    Absent,
    /// The user said no.
    Kept,
    Failed,
}

#[derive(Debug, Serialize)]
struct Directory {
    name: &'static str,
    path: PathBuf,
    outcome: Outcome,
    /// Why it was not deleted.
    error: Option<String>,
}

/// What `capsule reset --json` prints.
#[derive(Debug, Serialize)]
struct Report {
    directories: Vec<Directory>,
}

impl output::Report for Report {
    fn shortfall(&self) -> Option<Failure> {
        let left: Vec<_> = self
            .directories
            .iter()
            .filter(|directory| directory.error.is_some())
            .map(|directory| directory.name)
            .collect();
        (!left.is_empty())
            .then(|| Failure::partial(format!("reset: not deleted: {}", left.join(", "))))
    }
}

/// Delete the `chosen` directories, asking for each unless `yes`.
pub(crate) fn run(chosen: Chosen, yes: bool, json: bool) -> Result<()> {
    if !(chosen.config || chosen.data || chosen.cache) {
        return Err(usage(
            "No directories specified for reset. Use --all or specify at least one of --config, \
             --data, --cache.",
        ));
    }
    // Before anything is deleted: a script would otherwise fail half-way at the prompt.
    if !yes && !crate::ask::can_ask() {
        return Err(usage(
            "There is no terminal to ask at. Give --yes to delete without asking.",
        ));
    }
    let mut directories = Vec::new();
    for (wanted, name, path) in [
        (chosen.config, "config", get_config_dir()),
        (chosen.data, "data", get_data_dir()),
        (chosen.cache, "cache", get_cache_dir()),
    ] {
        if wanted {
            let path = path.ok_or_else(|| eyre!("Failed to get the {name} directory"))?;
            directories.push((name, path));
        }
    }
    let mut report = Report {
        directories: Vec::new(),
    };
    // Every question comes first, so an answer that cannot be read leaves everything as it was.
    let agreed = agreements(&directories, |name, path| {
        if yes { Ok(true) } else { confirm(name, path) }
    })?;
    for ((name, path), agreed) in directories.into_iter().zip(agreed) {
        let (outcome, error) = match remove(&path, agreed) {
            Ok(outcome) => (outcome, None),
            Err(error) => (Outcome::Failed, Some(error.to_string())),
        };
        tracing::info!(name, path = %path.display(), ?outcome, error, "reset: directory");
        report.directories.push(Directory {
            name,
            path,
            outcome,
            error,
        });
    }
    finish(json, &report, |report| {
        for directory in &report.directories {
            println!("{}", line(directory));
        }
    })
}

/// What the user says about each of `directories`. One that is not there is not asked about.
fn agreements(
    directories: &[(&'static str, PathBuf)],
    mut ask: impl FnMut(&str, &Path) -> Result<bool>,
) -> Result<Vec<bool>> {
    directories
        .iter()
        .map(|(name, path)| match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            _ => ask(name, path),
        })
        .collect()
}

/// Delete the directory at `path` when that is `agreed`. A link is deleted as a link, so what it
/// points to stays.
fn remove(path: &Path, agreed: bool) -> std::io::Result<Outcome> {
    let found = match path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Outcome::Absent),
        found => found?,
    };
    if !agreed {
        return Ok(Outcome::Kept);
    }
    if found.is_dir() {
        std::fs::remove_dir_all(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(Outcome::Removed)
}

/// Ask about one directory.
fn confirm(name: &str, path: &Path) -> Result<bool> {
    crate::ask::agrees(format!(
        "Are you sure you want to delete the {name} directory?\n  Path: {}",
        path.display()
    ))
}

fn line(directory: &Directory) -> colored::ColoredString {
    let Directory { name, path, .. } = directory;
    let path = path.display();
    match (&directory.error, directory.outcome) {
        (Some(error), _) => format!("The {name} directory {path} was not deleted: {error}").red(),
        (None, Outcome::Removed) => format!("Deleted the {name} directory {path}.").green(),
        (None, Outcome::Absent) => format!("There is no {name} directory {path}.").yellow(),
        (None, Outcome::Kept | Outcome::Failed) => {
            format!("Kept the {name} directory {path}.").cyan()
        }
    }
}

#[cfg(test)]
mod tests;
