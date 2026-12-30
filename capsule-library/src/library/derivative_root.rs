//! Where the pictures of the thumbnails and previews are: a tree of its own beside `media/`, with the
//! same months. The signed record of them is in `media/`, beside the others. This is the one place that says so.
//!
//! Nothing may take this tree and `media/` for one file system, or need it to be there. No file is
//! renamed or linked from one to the other, a `.tmp` lies beside its target, and a tree that is
//! missing, unreadable or damaged costs pictures that can be made again and nothing else.

use std::path::{Path, PathBuf};

use uuid::Uuid;

use super::media_name::id_of;
use super::paths::month_in;

/// The root of the tree, handed to whoever needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DerivativeRoot(PathBuf);

impl DerivativeRoot {
    /// That of the library at `root`.
    pub(crate) fn of_library(root: &Path) -> Self {
        Self(root.join("derivatives"))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// `{YYYY}/{YYYY-MM}` of the instant `capture_utc`, in seconds: the month that `media/` has for it.
    pub(crate) fn month(&self, capture_utc: i64) -> PathBuf {
        month_in(&self.0, capture_utc)
    }
}

/// What a file in the tree is by its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DerivativeName {
    /// `{id}.{tier}.{format}`, of any tier and format: a later version may have more of both.
    Whole,
    /// What is left of a write of one that did not finish.
    Unfinished,
}

/// The asset the file `name` is a derivative of. `None` for a file that Capsule does not write here.
pub(crate) fn classify_derivative(name: &str) -> Option<(Uuid, DerivativeName)> {
    let (stem, rest) = name.split_once('.')?;
    let asset_id = id_of(stem)?;
    let (rest, kind) = rest
        .strip_suffix(".tmp")
        .filter(|target| is_derivative(target))
        .map_or((rest, DerivativeName::Whole), |target| {
            (target, DerivativeName::Unfinished)
        });
    is_derivative(rest).then_some((asset_id, kind))
}

/// Whether `rest`, which follows the first dot of a name, is `{tier}.{format}`.
fn is_derivative(rest: &str) -> bool {
    let is_word = |word: &str| {
        let is_own = |byte: u8| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        };
        !word.is_empty() && word.bytes().all(is_own)
    };
    rest.split_once('.')
        .is_some_and(|(tier, format)| is_word(tier) && is_word(format) && format != "tmp")
}

#[cfg(test)]
mod tests;
