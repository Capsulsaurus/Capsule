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
/// pattern is an absolute path, with the whole path. `*` stops at a `/` and `**` does not. A folder
/// that matches is left out with all it holds, and a `/` at the end matches folders only. The case
/// of ASCII letters makes no difference, because cameras write `.MOV` where a user types `.mov`.
#[derive(Debug, Clone, Default)]
pub struct Exclusions {
    /// What leaves out a file, or a folder with all it holds.
    any: Globs,
    /// What leaves out a folder with all it holds, but not a file of the same path.
    folders: Globs,
}

/// Patterns by the path they are matched with.
#[derive(Debug, Clone, Default)]
struct Globs {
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
    /// The first of `patterns` that is empty or no glob.
    pub fn new<S: AsRef<str>>(patterns: &[S]) -> Result<Self, BadPattern> {
        let mut any = GlobsBuilder::new();
        let mut folders = GlobsBuilder::new();
        for given in patterns.iter().map(AsRef::as_ref) {
            let bad = |reason: String| BadPattern {
                pattern: given.to_owned(),
                reason,
            };
            let (pattern, folders_only) = match given.strip_suffix('/') {
                Some(folder) => (folder, true),
                None => (given, false),
            };
            // `./*.mov` is the path of a file right in the source, not a name.
            let is_path = pattern.contains('/');
            let mut pattern = pattern;
            while let Some(rest) = pattern.strip_prefix("./") {
                pattern = rest.trim_start_matches('/');
            }
            if pattern.is_empty() || pattern == "." {
                return Err(bad("it names nothing".to_owned()));
            }
            let (scope, pattern) = if Path::new(pattern).is_absolute() {
                let resolved = without_parents(Path::new(pattern));
                (Scope::Whole, resolved.to_string_lossy().into_owned())
            } else if is_path {
                (Scope::Below, pattern.to_owned())
            } else {
                (Scope::Names, format!("**/{pattern}"))
            };
            let itself = (!folders_only).then(|| pattern.clone());
            for glob in itself.into_iter().chain([format!("{pattern}/**")]) {
                any.add(scope, &glob).map_err(bad)?;
            }
            for glob in [pattern.as_str(), emptied_by(&pattern, folders_only)] {
                folders.add(scope, glob).map_err(bad)?;
            }
        }
        Ok(Self {
            any: any.build()?,
            folders: folders.build()?,
        })
    }

    /// Whether no pattern was given.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.any.is_empty()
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

impl Globs {
    fn is_empty(&self) -> bool {
        self.names.is_empty() && self.below.is_empty() && self.whole.is_empty()
    }
}

/// Which of the [`Globs`] a pattern belongs to.
#[derive(Debug, Clone, Copy)]
enum Scope {
    Names,
    Below,
    Whole,
}

struct GlobsBuilder {
    names: GlobSetBuilder,
    below: GlobSetBuilder,
    whole: GlobSetBuilder,
}

impl GlobsBuilder {
    fn new() -> Self {
        Self {
            names: GlobSetBuilder::new(),
            below: GlobSetBuilder::new(),
            whole: GlobSetBuilder::new(),
        }
    }

    /// Add `glob`, or say why it is none.
    fn add(&mut self, scope: Scope, glob: &str) -> Result<(), String> {
        let glob = GlobBuilder::new(glob)
            .literal_separator(true)
            .case_insensitive(true)
            .build()
            .map_err(|e| e.kind().to_string())?;
        let set = match scope {
            Scope::Names => &mut self.names,
            Scope::Below => &mut self.below,
            Scope::Whole => &mut self.whole,
        };
        set.add(glob);
        Ok(())
    }

    fn build(self) -> Result<Globs, BadPattern> {
        let build = |set: GlobSetBuilder| {
            set.build().map_err(|e| BadPattern {
                pattern: e.glob().unwrap_or_default().to_owned(),
                reason: e.kind().to_string(),
            })
        };
        Ok(Globs {
            names: build(self.names)?,
            below: build(self.below)?,
            whole: build(self.whole)?,
        })
    }
}

/// The folder that `pattern` leaves nothing in: `x` for `x/*` and `x/**`, or else `pattern`. With
/// `folders_only`, `x/*` leaves the files right in `x`.
fn emptied_by(pattern: &str, folders_only: bool) -> &str {
    let entries = if folders_only {
        None
    } else {
        pattern.strip_suffix("/*")
    };
    let mut folder = entries.unwrap_or(pattern);
    while let Some(parent) = folder.strip_suffix("/**") {
        folder = parent;
    }
    folder
}

/// [`Exclusions`] and the sources they apply to.
#[derive(Debug, Default)]
pub(crate) struct Excluder {
    exclusions: Exclusions,
    sources: Vec<PathBuf>,
}

impl Excluder {
    /// Whether the folder at `path` is left out with all it holds.
    pub(crate) fn excludes_folder(&self, path: &Path) -> bool {
        self.excludes(path)
            || self.matches(&self.exclusions.folders, path, |folders, inside| {
                // `./*/` is any folder in the source, and `*` matches the empty path of the source.
                !inside.as_os_str().is_empty() && folders.is_match(inside)
            })
    }

    /// Whether the file at `path` is left out. Every source that holds it is asked, so the answer
    /// is the same whichever of two overlapping sources led to it.
    pub(crate) fn excludes(&self, path: &Path) -> bool {
        self.matches(&self.exclusions.any, path, |below, inside| {
            below.is_match(inside)
        })
    }

    /// Whether one of `globs` matches `path`, with `is_below` to match the path below a source.
    fn matches(
        &self,
        globs: &Globs,
        path: &Path,
        is_below: impl Fn(&GlobSet, &Path) -> bool,
    ) -> bool {
        if globs.is_empty() {
            return false;
        }
        let path = absolute(path);
        globs.whole.is_match(&path)
            || self.sources.iter().any(|source| {
                let Ok(inside) = path.strip_prefix(source) else {
                    return false;
                };
                let named = source.parent().and_then(|p| path.strip_prefix(p).ok());
                globs.names.is_match(named.unwrap_or(inside)) || is_below(&globs.below, inside)
            })
    }
}

fn absolute(path: &Path) -> PathBuf {
    without_parents(&std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
}

/// `path`, which is absolute, with each `..` resolved as the file system does: the parent of a link
/// to a folder is the one its target is in. Other links stay as they are written.
fn without_parents(path: &Path) -> PathBuf {
    if !path.components().any(|part| part == Component::ParentDir) {
        return path.to_path_buf();
    }
    let mut resolved = PathBuf::new();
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
