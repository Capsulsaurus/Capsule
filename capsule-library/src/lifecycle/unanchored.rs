//! Sidecars that no provenance chain anchors.
//!
//! [`Workspace::open`] restores an asset from its `.provenance.cbor`; a `{uuid}.sidecar.cbor` under
//! `media/` with no chain beside it is invisible to every signed operation — it cannot be
//! verified, exported, or uploaded. Such a file is debris: the signed sidecar of a write that
//! died after the sidecar rename and before the chain rename (the chain lands last, so a
//! crash leaves this rather than a torn chain), a torn or foreign file, or a retired unsigned
//! pre-signed-path record. None of them is restorable without discarding or inventing signed
//! state, so each is reported — by `open`, and keylessly by [`unanchored_sidecars`] — and
//! never touched.

use std::io;
use std::path::{Path, PathBuf};

use capsule_core::sidecar::shape::{self, SidecarShape};
use uuid::Uuid;
use walkdir::WalkDir;

use super::Workspace;
use crate::bounded::read_whole;
use crate::library::media_name::{Record, asset_of_record};

/// The shape of a `{uuid}.sidecar.cbor` under `media/` that no `.provenance.cbor` anchors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnanchoredShape {
    /// A signed sidecar whose chain is missing — a write interrupted before its chain landed
    /// — with the `sidecar_schema` it carries.
    SignedWithoutChain {
        /// The value at the sidecar's integer key `0`.
        schema: u16,
    },
    /// Not a signed sidecar: not CBOR, not a map, a torn write, or a retired unsigned
    /// pre-signed-path record. Reported so it is never silently skipped, and never touched.
    Unknown,
}

/// One sidecar file under `media/` that no provenance chain anchors — an asset the workspace
/// cannot see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnanchoredSidecar {
    /// The `{uuid}.sidecar.cbor` file.
    pub path: PathBuf,
    /// The asset it is named for.
    pub asset_id: Uuid,
    /// Which shape the bytes have.
    pub shape: UnanchoredShape,
}

impl UnanchoredSidecar {
    /// The sidecar at `path`, probed for its shape by what was `read` from it.
    pub(super) fn of(path: PathBuf, asset_id: Uuid, read: &io::Result<Vec<u8>>) -> Self {
        let shape = match read {
            Ok(bytes) => match shape::probe(bytes) {
                SidecarShape::Signed { schema } => UnanchoredShape::SignedWithoutChain { schema },
                SidecarShape::Unknown => UnanchoredShape::Unknown,
            },
            Err(e) => {
                tracing::warn!(sidecar = %path.display(), error = %e, "unreadable sidecar file");
                UnanchoredShape::Unknown
            }
        };
        Self {
            path,
            asset_id,
            shape,
        }
    }
}

/// Every sidecar under `root/media` with the asset it is named for.
fn sidecar_files(root: &Path) -> Vec<(PathBuf, Uuid)> {
    let media = root.join("media");
    if !media.exists() {
        return Vec::new();
    }
    let mut out: Vec<(PathBuf, Uuid)> = WalkDir::new(&media)
        .into_iter()
        .filter_map(std::result::Result::ok)
        .filter_map(|e| {
            let asset_id = asset_of_record(e.path(), Record::Sidecar)?;
            Some((e.into_path(), asset_id))
        })
        // Last, because the name is known and this has to be read from the disk.
        .filter(|(path, _)| path.is_file())
        .collect();
    // Deterministic order regardless of directory-walk order.
    out.sort();
    out
}

/// The sidecars under `root/media` with no `.provenance.cbor` sibling, each probed for its
/// shape, in path order. [`Workspace::open`] finds the same in its one walk.
fn find_unanchored(root: &Path) -> Vec<UnanchoredSidecar> {
    let mut out = Vec::new();
    for (path, asset_id) in sidecar_files(root) {
        let dir = path.parent().unwrap_or(root);
        if Record::Chain.path_in(dir, &asset_id).exists() {
            continue;
        }
        let read = read_whole(&path);
        out.push(UnanchoredSidecar::of(path, asset_id, &read));
    }
    out
}

/// The sidecars under the library at `root` that no provenance chain anchors — the set
/// [`Workspace::open`] reports through [`Workspace::unanchored_sidecars`], found without a
/// passphrase or any key material.
///
/// The scan only walks `root/media` and probes each unanchored file's shape, so a keyless
/// caller (`capsule library info`, which opens the library without unlocking it) can report
/// it. A missing `media/` directory is an empty library, not an error; an unreadable sidecar
/// is reported as [`UnanchoredShape::Unknown`], never skipped.
#[must_use]
pub fn unanchored_sidecars(root: &Path) -> Vec<UnanchoredSidecar> {
    let found = find_unanchored(root);
    tracing::debug!(
        library = %root.display(),
        count = found.len(),
        "keyless unanchored-sidecar scan"
    );
    found
}

impl Workspace {
    /// The sidecar files [`open`](Self::open) found under `media/` that no provenance chain
    /// anchors — assets this workspace cannot see, verify, export, or upload. Empty for a
    /// library with no debris.
    pub fn unanchored_sidecars(&self) -> &[UnanchoredSidecar] {
        &self.unanchored
    }
}

#[cfg(test)]
mod tests;
