//! What a check says beside damage: records that a library should hold and does not, thumbnails and
//! previews to make again, and files nothing needs (design/filesystem/maintenance, rules L10 and L11).
//!
//! Losing one of these files damages no photo, so nothing else notices: a photo opens, is shown and
//! verifies without the metadata blob of its creation, without its album's document, and without the
//! record of its import. Only reads: no such record can be made again from what is left.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::{fs, io};

use capsule_core::crypto::provenance::{DerivativeRole, KeyMode};
use serde::Serialize;
use uuid::Uuid;

use super::album::{album_doc_path, docs_dir};
use super::{AssetState, CREATE_METADATA_DIR, IntegrityReport, LifecycleError, Workspace};
use crate::import::ImportRecords;
use crate::library::media_name::{Record, asset_of_record};

/// What [`Workspace::lost_records`] found, each list in the order of its ids.
///
/// The first three are certain. The last two can have a harmless reason, which a library does not
/// record, and [`certain`](Self::certain) leaves them out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LostRecords {
    /// Photos of this device that no server has taken yet, and whose creation signs a metadata blob
    /// that is gone. They cannot be uploaded without it.
    pub create_metadata: Vec<Uuid>,
    /// Albums whose signed document (name, labels) is gone while the list of its versions is there.
    pub album_documents: Vec<Uuid>,
    /// The same of stacks.
    pub stack_documents: Vec<Uuid>,
    /// Albums with a photo of this device and no trace of a document.
    pub albums_without_document: Vec<Uuid>,
    /// Photos this device imported that no import record names. Empty when a record could not be
    /// read, since it may name them.
    pub not_in_an_import_record: Vec<Uuid>,
    /// What could not be looked at, and why.
    pub unread: Vec<String>,
}

impl LostRecords {
    /// How many records are certainly lost.
    #[must_use]
    pub fn certain(&self) -> usize {
        self.create_metadata.len() + self.album_documents.len() + self.stack_documents.len()
    }
}

/// The thumbnails and previews that `capsule library previews` is there to make. A power cut can
/// leave those of a recent import torn, and an import leaves its previews for later. No original
/// depends on them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct DerivativesToMake {
    /// Photos that lack one or more.
    pub photos: usize,
    /// Thumbnails never made, or of which every trace is gone.
    pub thumbnails_missing: usize,
    /// Thumbnails that were made and are gone, empty or short.
    pub thumbnails_torn: usize,
    /// Previews never made, or of which every trace is gone.
    pub previews_missing: usize,
    /// Previews that were made and are gone, empty or short.
    pub previews_torn: usize,
    /// Photos that lack one that is not made, because it may have been sent and the record of it is
    /// lost.
    pub maybe_sent: usize,
    /// Photos whose record of thumbnails cannot be read, as one of a newer version. They are left.
    pub unread: usize,
}

impl IntegrityReport {
    /// Take the kept metadata blobs of creations out of the strays. A power cut during an import can
    /// leave one of a photo that never came in, and nothing reads it.
    ///
    /// One whose photo has a finding stays a stray, since the photo's other files may only have
    /// other names, and so do all while a part of `media/` could not be read.
    pub fn take_harmless_leftovers(&mut self) -> Vec<PathBuf> {
        if !self.unread.is_empty() {
            return Vec::new();
        }
        let found: HashSet<Uuid> = self.findings.iter().map(|found| found.asset_id).collect();
        let is_leftover = |path: &Path| {
            path.parent()
                .is_some_and(|dir| dir.ends_with(CREATE_METADATA_DIR))
                && asset_of_record(path, Record::CreateMetadata)
                    .is_some_and(|id| !found.contains(&id))
        };
        let (leftovers, strays) = std::mem::take(&mut self.strays)
            .into_iter()
            .partition::<Vec<_>, _>(|stray| is_leftover(&stray.path));
        self.strays = strays;
        leftovers.into_iter().map(|stray| stray.path).collect()
    }
}

impl Workspace {
    /// Count the thumbnails and previews to make. Pictures are read only with `content`, which also
    /// finds one that has its size and not its bytes.
    #[must_use]
    #[tracing::instrument(skip(self))]
    pub fn derivatives_to_make(&self, content: bool) -> DerivativesToMake {
        let mut to_make = DerivativesToMake::default();
        for asset in self.assets.values() {
            let (gaps, withheld) = match self.derivative_gaps(asset, content) {
                Ok(found) => found,
                Err(reason) => {
                    tracing::warn!(asset_id = %asset.asset_id, %reason, "library check: thumbnails not judged");
                    to_make.unread += 1;
                    continue;
                }
            };
            // A photo has one thumbnail to a person, however many formats it is in.
            let count = |role: DerivativeRole| {
                let of_role = || gaps.iter().filter(move |(of, _)| *of == role);
                let torn = of_role().any(|(_, was_made)| *was_made);
                (
                    usize::from(torn),
                    usize::from(!torn && of_role().next().is_some()),
                )
            };
            let (torn, missing) = count(DerivativeRole::Thumbnail);
            to_make.thumbnails_torn += torn;
            to_make.thumbnails_missing += missing;
            let (torn, missing) = count(DerivativeRole::Preview);
            to_make.previews_torn += torn;
            to_make.previews_missing += missing;
            to_make.photos += usize::from(!gaps.is_empty());
            to_make.maybe_sent += usize::from(withheld);
        }
        tracing::info!(
            ?to_make,
            "library check: looked for thumbnails and previews"
        );
        to_make
    }

    /// Look for records that this library should hold and does not. Reads no original.
    #[must_use]
    #[tracing::instrument(skip_all)]
    pub fn lost_records(&self) -> LostRecords {
        let mut lost = LostRecords::default();
        for (kind, found) in [
            ("albums", &mut lost.album_documents),
            ("stacks", &mut lost.stack_documents),
        ] {
            let dir = docs_dir(&self.root, kind);
            match documents_outlived_by_their_versions(&dir) {
                Ok(ids) => *found = ids,
                Err(error) => lost.unread.push(format!("{}: {error}", dir.display())),
            }
        }

        let own = || {
            self.assets
                .values()
                .filter(|asset| asset.sidecar.device_id == self.account.device.device_id)
        };
        for asset in own() {
            match self.lacks_create_metadata(asset) {
                Ok(true) => lost.create_metadata.push(asset.asset_id),
                Ok(false) => {}
                Err(error) => lost.unread.push(error.to_string()),
            }
        }
        lost.create_metadata.sort_unstable();

        let albums: BTreeSet<Uuid> = own().map(|asset| asset.album_id).collect();
        lost.albums_without_document = albums
            .into_iter()
            .filter(|id| !lost.album_documents.contains(id))
            .filter(|id| !album_doc_path(&self.root, id).exists())
            .collect();

        match recorded_assets(&self.root) {
            Ok(recorded) => {
                lost.not_in_an_import_record = own()
                    .filter(|asset| is_imported(asset) && !recorded.contains(&asset.asset_id))
                    .map(|asset| asset.asset_id)
                    .collect();
                lost.not_in_an_import_record.sort_unstable();
            }
            Err(why) => lost.unread.push(why),
        }
        tracing::info!(
            create_metadata = lost.create_metadata.len(),
            album_documents = lost.album_documents.len(),
            stack_documents = lost.stack_documents.len(),
            albums_without_document = lost.albums_without_document.len(),
            not_in_an_import_record = lost.not_in_an_import_record.len(),
            unread = lost.unread.len(),
            "library check: looked for lost records"
        );
        lost
    }

    /// Whether `asset` still has to be uploaded and the metadata blob its creation signs is gone.
    fn lacks_create_metadata(&self, asset: &AssetState) -> Result<bool, LifecycleError> {
        let mut bindings = asset
            .chain
            .records()
            .iter()
            .map(|record| record.manifest.core.metadata_blob_hash);
        let bound = bindings.next().flatten();
        // Until an edit binds another, the check itself looks for this one.
        let was_replaced = bindings.flatten().any(|later| Some(later) != bound);
        if bound.is_none()
            || !was_replaced
            || !self.is_in_place(&asset.asset_id)
            || self.has_receipt(asset)
        {
            return Ok(false);
        }
        match self.create_metadata_blob(asset, bound) {
            Ok(_) => Ok(false),
            Err(LifecycleError::CreateMetadataSuperseded(_)) => Ok(true),
            Err(error) => Err(error),
        }
    }
}

/// Whether `asset` came from a file that an import took: no guest sent it, and it is not a photo of
/// another album over again.
fn is_imported(asset: &AssetState) -> bool {
    let is_derived = asset
        .chain
        .records()
        .first()
        .is_some_and(|record| record.manifest.core.key_mode == KeyMode::Derived);
    is_derived && asset.sidecar.copied_from.is_none() && asset.sidecar.original_filename.is_some()
}

/// The ids in `dir` that have a list of versions and no document. The document is written first, so
/// a crash between the two leaves no such list.
fn documents_outlived_by_their_versions(dir: &Path) -> io::Result<Vec<Uuid>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut lost = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ending| ending == "versions")
            && !path.with_extension("cbor").exists()
            && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
            && let Ok(id) = Uuid::parse_str(stem)
        {
            lost.push(id);
        }
    }
    lost.sort_unstable();
    Ok(lost)
}

/// Every asset that an import record names, or why that cannot be told: a record, or a line of one,
/// could not be read.
fn recorded_assets(root: &Path) -> Result<HashSet<Uuid>, String> {
    let records = ImportRecords::of(root);
    let runs = records
        .run_ids()
        .map_err(|error| format!("the import records: {error}"))?;
    let mut named = HashSet::new();
    for run_id in runs {
        let run = records
            .run(run_id)
            .map_err(|error| format!("import record {run_id}: {error}"))?;
        if run.damaged_lines > 0 {
            return Err(format!(
                "import record {run_id}: {} line(s) are damaged",
                run.damaged_lines
            ));
        }
        named.extend(run.files.into_iter().filter_map(|file| file.asset_id));
    }
    Ok(named)
}

#[cfg(test)]
mod tests;
