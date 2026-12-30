//! What `capsule import --exclude` leaves out (SSoT: import/pipeline § Scan & Extract).

use std::path::{Component, Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use thiserror::Error;

/// A pattern that is no glob.
#[derive(Debug, Error)]
#[error("{pattern:?} is not a pattern this can match with: {reason}")]
pub struct BadPattern {
    /// The pattern as it was given.
    pub pattern: String,
    /// What is wrong with it.
    pub reason: String,
}

/// The patterns of the files an import is told to leave out. The default leaves nothing out.
///
/// A pattern without a `/` is matched with the name of every file and folder, and of each source
/// itself. One with a `/`, also `./*.mov`, is matched with the path below the source, or, where the
/// pattern is an absolute path, with the whole path. A repeated `/` and a `.` part are dropped. A
/// `..` part is resolved in an absolute pattern and refused in any other. `*` stops at a `/` and `**` does not. A folder
/// that matches is left out with all it holds, and a `/` at the end matches folders only. The case
/// of ASCII letters makes no difference, because cameras write `.MOV` where a user types `.mov`. In an
/// absolute pattern it does: that is the path of one folder, and another can differ in the case alone.
#[derive(Debug, Clone, Default)]
pub struct Exclusions {
    /// Matched with the path below the source, the source's own name in front.
    names: GlobSet,
    /// Matched with the path below the source.
    below: GlobSet,
    /// Matched with the absolute path.
    whole: GlobSet,
}

impl Exclusions {
    /// The exclusions `patterns` ask for.
    ///
    /// # Errors
    ///
    /// The first of `patterns` that is empty, no glob, or not absolute and holds a `..` part.
    pub fn new<S: AsRef<str>>(patterns: &[S]) -> Result<Self, BadPattern> {
        let mut names = GlobSetBuilder::new();
        let mut below = GlobSetBuilder::new();
        let mut whole = GlobSetBuilder::new();
        for given in patterns.iter().map(AsRef::as_ref) {
            let bad = |reason: String| BadPattern {
                pattern: given.to_owned(),
                reason,
            };
            let pattern = given.trim_end_matches('/');
            let folders_only = pattern.len() < given.len();
            // `./*.mov` is the path of a file right in the source, not a name.
            let is_path = pattern.contains('/');
            // Not `is_absolute`: on Windows `/x` has no drive, and it is not below the source either.
            let is_whole = Path::new(pattern).has_root();
            let (set, pattern) = if is_whole {
                let resolved = normalised(Path::new(pattern));
                if resolved.parent().is_none() {
                    return Err(bad("it names nothing".to_owned()));
                }
                (&mut whole, resolved.to_string_lossy().into_owned())
            } else {
                let parts: Vec<&str> = pattern
                    .split('/')
                    .filter(|part| !matches!(*part, "" | "."))
                    .collect();
                if parts.is_empty() {
                    return Err(bad("it names nothing".to_owned()));
                }
                // Where it leads depends on the source, and on links in it.
                if parts.contains(&"..") {
                    return Err(bad(
                        "`..` is allowed only in an absolute path; write the path below the source \
                         without it"
                            .to_owned(),
                    ));
                }
                let pattern = parts.join("/");
                if is_path {
                    (&mut below, pattern)
                } else {
                    (&mut names, format!("**/{pattern}"))
                }
            };
            let itself = (!folders_only).then(|| pattern.clone());
            for glob in itself.into_iter().chain([format!("{pattern}/**")]) {
                let glob = GlobBuilder::new(&glob)
                    .literal_separator(true)
                    .case_insensitive(!is_whole)
                    .build()
                    .map_err(|e| bad(e.kind().to_string()))?;
                set.add(glob);
            }
        }
        let build = |set: GlobSetBuilder| {
            set.build().map_err(|e| BadPattern {
                pattern: e.glob().unwrap_or_default().to_owned(),
                reason: e.kind().to_string(),
            })
        };
        Ok(Self {
            names: build(names)?,
            below: build(below)?,
            whole: build(whole)?,
        })
    }

    /// Whether no pattern was given.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.below.is_empty() && self.whole.is_empty()
    }

    /// These exclusions for an import of `sources`.
    pub(crate) fn within(&self, sources: &[PathBuf]) -> Excluder {
        Excluder {
            exclusions: self.clone(),
            sources: if self.is_empty() {
                Vec::new()
            } else {
                sources.iter().map(|source| absolute(source)).collect()
            },
        }
    }
}

/// The pattern of the folder at this path, which is absolute or below the source, and all it holds.
/// `None` for one whose name is not text, which no pattern can write.
#[must_use]
pub fn pattern_of_folder(folder: &str) -> Option<String> {
    let is_text = !folder.contains(char::REPLACEMENT_CHARACTER);
    is_text.then(|| format!("{}/", literally(folder)))
}

/// A pattern that matches `text` and nothing else.
#[must_use]
pub fn literally(text: &str) -> String {
    let mut pattern = String::new();
    for sign in text.chars() {
        if matches!(sign, '*' | '?' | '[' | ']' | '{' | '}' | '\\') {
            pattern.extend(['[', sign, ']']);
        } else {
            pattern.push(sign);
        }
    }
    pattern
}

/// [`Exclusions`] and the sources they apply to.
#[derive(Debug, Default)]
pub(crate) struct Excluder {
    exclusions: Exclusions,
    sources: Vec<PathBuf>,
}

impl Excluder {
    /// Whether the folder at `path` is left out with all it holds: whether a file in it would be,
    /// whatever its name. No glob says that of itself, so names that have nothing in common are
    /// tried. `_*` and `?` match some of them, and `*`, `?*` and `{*,b}` match all.
    pub(crate) fn excludes_folder(&self, path: &Path) -> bool {
        unlike_names().all(|name| self.excludes(&path.join(name)))
    }

    /// Whether the file at `path` is left out. Every source that holds it is asked, so the answer
    /// is the same whichever of two overlapping sources led to it.
    pub(crate) fn excludes(&self, path: &Path) -> bool {
        let Exclusions {
            names,
            below,
            whole,
        } = &self.exclusions;
        if self.exclusions.is_empty() {
            return false;
        }
        let path = absolute(path);
        whole.is_match(&path)
            || self.sources.iter().any(|source| {
                let Ok(inside) = path.strip_prefix(source) else {
                    return false;
                };
                let named = source.parent().and_then(|p| path.strip_prefix(p).ok());
                names.is_match(named.unwrap_or(inside)) || below.is_match(inside)
            })
    }
}

/// File names of which no pattern matches all, unless it matches nearly every name there is: each
/// sign alone and repeated, every time to another length, and a hidden file.
fn unlike_names() -> impl Iterator<Item = String> {
    // Not a separator, and not a sign that is dropped from the end of a name on Windows.
    let signs = ('!'..='~').filter(|sign| !matches!(sign, '/' | '\\' | '.'));
    let repeated = signs
        .clone()
        .enumerate()
        .map(|(at, sign)| sign.to_string().repeat(at + 2));
    signs
        .map(String::from)
        .chain(repeated)
        .chain([".hidden".to_owned(), "é".to_owned()])
}

fn absolute(path: &Path) -> PathBuf {
    normalised(&std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
}

/// `path`, which is absolute, in the one form a source, a file and a pattern are compared in. A
/// repeated `/`, also at the start, and a `.` part are dropped. Each `..` is resolved as the file
/// system does: the parent of a link to a folder is the one its target is in. Other links stay as
/// they are written.
fn normalised(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    // `components` gives no empty part and no `.` of an absolute path.
    for part in path.components() {
        if part != Component::ParentDir {
            resolved.push(part);
            continue;
        }
        if resolved.is_symlink()
            && let Ok(target) = std::fs::canonicalize(&resolved)
        {
            resolved = target;
        }
        resolved.pop();
    }
    resolved
}

#[cfg(test)]
mod tests;
