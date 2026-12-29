//! Deciding a whole export before a byte is written (rules A1, A3, O1, O2 and Z4).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use capsule_core::content_type::{VIDEO_TYPES, extension_for};
use capsule_core::domain::StackType;
use capsule_core::import::group::photo_of_sidecar;
use capsule_core::media::StillFormat;
use capsule_core::sidecar::{GpsSource, SidecarV1, StackRole};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::archive::ENTRY_OVERHEAD;
use super::document;
use super::names::{self, Taken};
use super::options::{ExportOptions, Selection, Stacks};
use crate::lifecycle::{AssetState, LifecycleError, Places, SearchScope, Workspace};

/// The most entries one archive holds, which bounds what its directory takes in memory.
const MOST_ENTRIES: usize = 250_000;
/// What an entry adds to the manifest and the checksums, beside its path twice.
const LISTED_BYTES: u64 = 800;

/// What a file of the export is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The imported file.
    Original,
    /// The photo in another format or size.
    Rendition,
    /// Its metadata as XMP.
    Xmp,
    /// Its metadata as JSON.
    Json,
}

/// One file of the export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Where, with `/` between folders.
    pub path: String,
    /// The asset it is made of.
    pub asset: Uuid,
    /// What it is.
    pub role: Role,
    /// Its size in bytes: exact for an original, and the most to expect for anything else.
    pub size: u64,
    /// Whether the original must be fetched first.
    pub remote: bool,
}

/// One archive, or the whole folder.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Part {
    /// The archive's file name; `None` for a folder.
    pub name: Option<String>,
    /// Its files, in the order they are written.
    pub entries: Vec<Entry>,
}

impl Part {
    /// The sum of its files.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.entries.iter().map(|entry| entry.size).sum()
    }
}

/// Why an asset the user asked for is not in the export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    /// No such asset.
    Unknown,
    /// It is hidden, and hidden assets were not asked for.
    Hidden,
    /// It is in the trash.
    Trashed,
    /// This build cannot decode it, so it can only leave as the original.
    NotRenderable,
    /// It came through an upload link, and this build would show it to the platform's decoder, so it
    /// can only leave as the original.
    FromGuest,
}

impl std::fmt::Display for RefusalReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unknown => "no such asset",
            Self::Hidden => "it is hidden",
            Self::Trashed => "it is in the trash",
            Self::NotRenderable => "this build cannot decode it",
            Self::FromGuest => {
                "it came through an upload link, and this build does not decode such a file from there"
            }
        })
    }
}

/// An asset that is left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// The asset.
    pub asset: Uuid,
    /// Why.
    pub reason: RefusalReason,
}

/// Everything about one export, decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// The job.
    pub id: Uuid,
    /// When it was planned, which is the time the manifest states.
    pub created: Timestamp,
    /// What was asked for.
    pub options: ExportOptions,
    /// The folder it is written to.
    pub destination: PathBuf,
    /// What is written.
    pub parts: Vec<Part>,
    /// What was asked for and is left out.
    pub refused: Vec<Refusal>,
    /// How many originals leave with the place their camera wrote into the file, which no option
    /// takes out of an original.
    pub with_embedded_location: usize,
    /// How many videos leave as they came in. Capsule does not read a place out of a video, so
    /// nothing says whether they hold one.
    #[serde(default)]
    pub videos_unexamined: usize,
    /// What the reader of a search has to know: a part of it that matched nothing or was read as
    /// something else, and a scan that stopped early.
    #[serde(default)]
    pub search_remarks: Vec<String>,
    /// The archives larger than the split size, each one group of files that belong together.
    pub oversized: Vec<String>,
}

impl Plan {
    /// Every file, in the order it is written.
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.parts.iter().flat_map(|part| &part.entries)
    }

    /// The assets whose original must be fetched, and how many bytes that is.
    #[must_use]
    pub fn remote(&self) -> (Vec<Uuid>, u64) {
        // An asset's files are neighbours.
        let mut assets: Vec<Uuid> = Vec::new();
        let mut bytes = 0;
        for entry in self.entries().filter(|entry| entry.remote) {
            if assets.last() != Some(&entry.asset) {
                assets.push(entry.asset);
                bytes += entry.size;
            }
        }
        (assets, bytes)
    }
}

/// Why nothing can be planned.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    /// This build has no encoder for the kind asked for.
    #[error("this build cannot write {0}")]
    UnavailableKind(&'static str),
    /// A size or a split of nothing.
    #[error("a size of zero")]
    ZeroSize,
    /// An original keeps its size.
    #[error("only a rendition can be made smaller; choose a kind")]
    SizeOfOriginal,
    /// The library could not be read.
    #[error(transparent)]
    Library(#[from] LifecycleError),
}

/// One photo on its way into the plan.
struct Item<'a> {
    asset: &'a AssetState,
    copy: SidecarV1,
    /// The files made of it: its extension, and what it is.
    media: (String, Role),
    /// The files attached to it, the newest version of each.
    attached: Vec<&'a AssetState>,
}

/// What the options ask for.
struct Selected<'a> {
    assets: Vec<&'a AssetState>,
    refused: Vec<Refusal>,
    search_remarks: Vec<String>,
}

/// Whether the two files of such a stack are one photo.
fn is_pair(kind: StackType) -> bool {
    matches!(kind, StackType::LivePhoto | StackType::RawJpeg)
}

fn is_video(asset: &AssetState) -> bool {
    VIDEO_TYPES.contains(&asset.sidecar.content_type.as_str())
        || asset.sidecar.content_type.starts_with("video/")
}

/// The extension of the bytes and never of the imported name. The library's own suffix stands in
/// for a type the table has no word for.
fn extension(asset: &AssetState) -> String {
    let known = extension_for(&asset.sidecar.content_type);
    let own = &asset.ext;
    let is_plain = (1..=8).contains(&own.len()) && own.bytes().all(|b| b.is_ascii_alphanumeric());
    if known == "bin" && is_plain {
        own.to_lowercase()
    } else {
        known.to_owned()
    }
}

/// Whether `file` was named after the whole name of `photo` and not after its stem, and what its
/// name added to that.
fn attached_name(file: &AssetState, photo: &AssetState) -> (bool, String) {
    let name = |asset: &AssetState| {
        let name = asset.sidecar.original_filename.as_deref()?;
        names::component(name)
    };
    let own = name(file).unwrap_or_default();
    let (before, suffix) = own.rsplit_once('.').unwrap_or((&own, &file.ext));
    let long = name(photo).is_some_and(|photo| photo.to_lowercase() == before.to_lowercase());
    let suffix = names::component(suffix).unwrap_or_else(|| file.ext.clone());
    (long, suffix)
}

fn stack_of(sidecar: &SidecarV1) -> Option<(Uuid, StackType, StackRole)> {
    let stack = sidecar.stack_membership.get()?.as_ref()?;
    Some((stack.stack_id, stack.stack_type, stack.role))
}

impl Workspace {
    /// Decide an export of `options` into `destination`, writing nothing. `places` answers for a
    /// place word in a search.
    ///
    /// # Errors
    ///
    /// [`PlanError`].
    #[tracing::instrument(skip_all, fields(container = ?options.container, kind = ?options.kind))]
    pub fn plan_export(
        &self,
        options: ExportOptions,
        destination: PathBuf,
        places: Places<'_>,
    ) -> Result<Plan, PlanError> {
        let format = options.kind.format(options.quality);
        if let Some(format) = format.filter(|format| !format.is_available()) {
            return Err(PlanError::UnavailableKind(format.extension()));
        }
        let limit = match options.size {
            super::Size::Full => None,
            super::Size::LongEdge(n) | super::Size::Width(n) | super::Size::Height(n) => Some(n),
        };
        if limit == Some(0) || options.split == Some(0) {
            return Err(PlanError::ZeroSize);
        }
        if limit.is_some() && format.is_none() {
            return Err(PlanError::SizeOfOriginal);
        }

        let Selected {
            assets: wanted,
            mut refused,
            search_remarks,
        } = self.select(&options, places)?;
        let photos = wanted.iter().map(|asset| asset.asset_id).collect();
        let mut attached = self.attached_by_photo(&photos);
        let mut items: Vec<Item<'_>> = Vec::with_capacity(wanted.len());
        for asset in wanted {
            let stack = stack_of(&asset.sidecar);
            let clip = is_video(asset);
            let left_out = match stack {
                Some((_, StackType::LivePhoto, _)) if options.still_only && clip => true,
                Some((_, _, role)) => {
                    options.stacks == Stacks::PrimaryOnly && role != StackRole::Primary
                }
                None => false,
            };
            if left_out {
                continue;
            }
            let media = match format {
                Some(format) if !clip => {
                    let still = StillFormat::from_extension(&extension(asset))
                        .filter(|still| still.is_decodable());
                    let reason = match still {
                        None => Some(RefusalReason::NotRenderable),
                        Some(still) if asset.is_withheld(still) => Some(RefusalReason::FromGuest),
                        Some(_) => None,
                    };
                    if let Some(reason) = reason {
                        refused.push(Refusal {
                            asset: asset.asset_id,
                            reason,
                        });
                        continue;
                    }
                    (format.extension().to_owned(), Role::Rendition)
                }
                // Video leaves as it came in.
                _ => (extension(asset), Role::Original),
            };
            let (copy, _) = document::strip(&asset.sidecar, &options);
            // What an editor wrote for the original says nothing of a copy in another format.
            let attached = match media.1 {
                Role::Original => attached.remove(&asset.asset_id).unwrap_or_default(),
                _ => Vec::new(),
            };
            let attached = self.in_versions(attached).into_iter();
            items.push(Item {
                asset,
                copy,
                media,
                attached: attached
                    .filter(|file| file.current)
                    .filter_map(|file| self.asset(&file.asset_id))
                    .collect(),
            });
        }
        let with_embedded_location = items
            .iter()
            .filter(|item| {
                let recorded = item.asset.sidecar.gps.as_ref();
                item.media.1 == Role::Original
                    && recorded.is_some_and(|gps| gps.source == GpsSource::Exif)
            })
            .count();
        let videos_unexamined = items.iter().filter(|item| is_video(item.asset)).count();

        let groups = self.lay_out(items, &options);
        let (parts, oversized) = split(groups, &options);
        refused.sort_by_key(|refusal| refusal.asset);
        let plan = Plan {
            id: Uuid::now_v7(),
            created: Timestamp::now(),
            options,
            destination,
            parts,
            refused,
            with_embedded_location,
            videos_unexamined,
            search_remarks,
            oversized,
        };
        tracing::info!(
            job = %plan.id,
            files = plan.entries().count(),
            parts = plan.parts.len(),
            refused = plan.refused.len(),
            search_remarks = plan.search_remarks.len(),
            "export: planned"
        );
        Ok(plan)
    }

    /// The assets asked for, oldest first, and those that may not leave. An asset the user named
    /// is refused aloud; one a wider selection takes in is simply not part of it.
    fn select(
        &self,
        options: &ExportOptions,
        places: Places<'_>,
    ) -> Result<Selected<'_>, PlanError> {
        let mut refused = Vec::new();
        let mut search_remarks = Vec::new();
        let every = || self.asset_ids();
        let ids = match &options.selection {
            Selection::Library => every(),
            Selection::Assets(ids) => ids.clone(),
            Selection::Albums(albums) => {
                let mut ids = every();
                ids.retain(|id| {
                    self.asset(id)
                        .is_some_and(|asset| albums.contains(&asset.album_id))
                });
                ids
            }
            Selection::Search(text) => {
                let (ids, remarks) = self.select_by_search(text, SearchScope::Library, places)?;
                search_remarks = remarks;
                ids
            }
            Selection::Dates(from, to) => {
                let mut ids = every();
                ids.retain(|id| {
                    let taken = self
                        .asset(id)
                        .and_then(|asset| names::local_time(&asset.sidecar));
                    taken.is_some_and(|taken| (*from..=*to).contains(&taken.date()))
                });
                ids
            }
        };
        let named = matches!(options.selection, Selection::Assets(_));
        // A file attached to a photo leaves with it, and for itself only when it is named alone.
        let mut ids = ids;
        let chosen: BTreeSet<Uuid> = ids.iter().copied().collect();
        ids.retain(|id| {
            self.photo_of(id)
                .is_none_or(|photo| named && !chosen.contains(&photo))
        });
        let mut found = BTreeMap::new();
        for id in ids {
            let (reason, asset) = match self.asset(&id) {
                None => (Some(RefusalReason::Unknown), None),
                Some(_) if self.is_trashed(&id) => (Some(RefusalReason::Trashed), None),
                Some(asset)
                    if !options.include_hidden && self.is_hidden_with_photo(&asset.asset_id) =>
                {
                    (Some(RefusalReason::Hidden), None)
                }
                asset => (None, asset),
            };
            if let Some(asset) = asset {
                let taken = asset.sidecar.effective_capture_time().map(|t| t.order());
                found.insert((taken, id), asset);
            } else if let Some(reason) = reason.filter(|_| named) {
                refused.push(Refusal { asset: id, reason });
            }
        }
        // An entry of each album is a photo of that album's folder. Elsewhere a photo is one file.
        if !options.folders.by_album() {
            let kept = self.one_per_photo(found.keys().map(|(_, id)| *id));
            let kept: std::collections::BTreeSet<Uuid> = kept.into_iter().collect();
            found.retain(|(_, id), _| kept.contains(id));
        }
        Ok(Selected {
            assets: found.into_values().collect(),
            refused,
            search_remarks,
        })
    }

    /// The names of the albums the JSON sidecar of `asset_id` lists: every one the photo is in for
    /// a copy of the whole library that is not sorted into albums, and else the asset's own, so
    /// that a copy of a part of it names no album beyond that part.
    pub(super) fn exported_albums(&self, asset_id: &Uuid, options: &ExportOptions) -> Vec<&str> {
        let own = || self.asset(asset_id).map(|asset| asset.album_id);
        let albums = if options.selection == Selection::Library && !options.folders.by_album() {
            self.photo_albums(asset_id)
        } else {
            own().into_iter().collect()
        };
        albums
            .iter()
            .filter_map(|album| self.album_name(album))
            .collect()
    }

    /// Name every file. The files of one photo are one group, which is never split.
    fn lay_out(&self, items: Vec<Item<'_>>, options: &ExportOptions) -> Vec<Vec<Entry>> {
        let mut groups: Vec<Vec<Item<'_>>> = Vec::with_capacity(items.len());
        let mut pairs: BTreeMap<Uuid, usize> = BTreeMap::new();
        for item in items {
            let pair = stack_of(&item.asset.sidecar)
                .filter(|(_, kind, _)| is_pair(*kind))
                .map(|(id, ..)| id);
            match pair.and_then(|id| pairs.get(&id).copied()) {
                // Two files of one name would not be told apart.
                Some(at) if groups[at].iter().all(|of| of.media.0 != item.media.0) => {
                    groups[at].push(item);
                }
                _ => {
                    if let Some(id) = pair {
                        pairs.insert(id, groups.len());
                    }
                    groups.push(vec![item]);
                }
            }
        }
        let width = groups.len().to_string().len();
        let mut taken = Taken::default();
        let mut out = Vec::with_capacity(groups.len());
        for (at, group) in groups.iter_mut().enumerate() {
            // The still or the RAW names the pair.
            group.sort_by_key(|item| {
                let role = stack_of(&item.asset.sidecar).map(|(_, _, role)| role);
                role != Some(StackRole::Primary)
            });
            let first = &group[0];
            let album = self.album_name(&first.asset.album_id);
            let folder = taken.folder(&names::folder(&first.copy, album, options.folders));
            let wanted = names::stem(&first.copy, &options.names, at + 1, width);
            // The next name too when a file of the photo would have the name of another's.
            let entries = loop {
                let stem = format!("{folder}{}", taken.stem(&folder, &wanted));
                let mut entries: Vec<Entry> = group
                    .iter()
                    .flat_map(|item| self.entries_of(item, &stem, group.len() == 1, options))
                    .collect();
                self.add_attached(group, &stem, &mut entries);
                if taken.files(entries.iter().map(|entry| entry.path.as_str())) {
                    break entries;
                }
            };
            out.push(entries);
        }
        out
    }

    /// Add the files attached to the photos of `group` to its `entries`, each under a name that says
    /// which photo it is of ([`photo_of_sidecar`]), so that an import attaches it again.
    fn add_attached(&self, group: &[Item<'_>], stem: &str, entries: &mut Vec<Entry>) {
        let media = |item: &Item<'_>| PathBuf::from(format!("{stem}.{}", item.media.0));
        let photos: Vec<PathBuf> = group.iter().map(media).collect();
        for (item, photo) in group.iter().zip(&photos) {
            for file in &item.attached {
                let (long, suffix) = attached_name(file, item.asset);
                let by_file = format!("{}.{suffix}", photo.display());
                let by_stem = format!("{stem}.{suffix}");
                let is_of = |name: &String| photo_of_sidecar(name.as_ref(), &photos) == Some(photo);
                let mut names = if long {
                    vec![by_file, by_stem]
                } else {
                    vec![by_stem, by_file]
                };
                names.retain(is_of);
                // Metadata that is written beside the photo may have either name.
                let numbered = (2..).map(|n| format!("{}.{n}.{suffix}", photo.display()));
                let path = names.into_iter().chain(numbered).find(|name| {
                    let folded = name.to_lowercase();
                    entries
                        .iter()
                        .all(|entry| entry.path.to_lowercase() != folded)
                });
                let recorded = file.chain.records().first();
                entries.push(Entry {
                    path: path.expect("the numbers do not end"),
                    asset: file.asset_id,
                    role: Role::Original,
                    size: recorded.map_or(0, |record| record.manifest.core.plaintext_size),
                    remote: !self.has_original(&file.asset_id),
                });
            }
        }
    }

    fn entries_of(
        &self,
        item: &Item<'_>,
        stem: &str,
        alone: bool,
        options: &ExportOptions,
    ) -> Vec<Entry> {
        let id = item.asset.asset_id;
        let (extension, role) = &item.media;
        let recorded = item.asset.chain.records().first();
        let original = recorded.map_or(0, |record| record.manifest.core.plaintext_size);
        let size = match role {
            // Nothing says how well a photo will compress. Its pixels are the most it takes.
            Role::Rendition => {
                let pixels = item.copy.dimensions.as_ref();
                let raw = pixels.map(|d| u64::from(d.width) * u64::from(d.height) * 3);
                raw.unwrap_or(original).max(original)
            }
            _ => original,
        };
        let entry = |path: String, role, size, remote| Entry {
            path,
            asset: id,
            role,
            size,
            remote,
        };
        let media = format!("{stem}.{extension}");
        let mut entries = vec![entry(media.clone(), *role, size, !self.has_original(&id))];
        if options.sidecars.xmp {
            // A photo whose own extension is `xmp` keeps it in the sidecar's name.
            let path = if alone && extension != "xmp" {
                stem
            } else {
                &media
            };
            let bytes = document::xmp(&item.copy, options.location).len() as u64;
            entries.push(entry(format!("{path}.xmp"), Role::Xmp, bytes, false));
        }
        if options.sidecars.json {
            let albums = self.exported_albums(&id, options);
            let bytes = document::json(&item.copy, albums, options.location).len() as u64;
            entries.push(entry(format!("{media}.json"), Role::Json, bytes, false));
        }
        entries
    }
}

/// Fill parts in order. A group that does not fit in what is left of one starts the next.
fn split(groups: Vec<Vec<Entry>>, options: &ExportOptions) -> (Vec<Part>, Vec<String>) {
    let Some(extension) = options.container.extension() else {
        let entries = groups.into_iter().flatten().collect();
        return (
            vec![Part {
                name: None,
                entries,
            }],
            Vec::new(),
        );
    };
    let limit = options.split.unwrap_or(u64::MAX);
    let cost =
        |entry: &Entry| entry.size + ENTRY_OVERHEAD + LISTED_BYTES + 5 * entry.path.len() as u64;
    let mut parts: Vec<Part> = Vec::new();
    let mut filled = 0;
    let mut oversized = Vec::new();
    for group in groups {
        let bytes: u64 = group.iter().map(cost).sum();
        let fits = parts.last().is_some_and(|part| {
            filled + bytes <= limit && part.entries.len() + group.len() + 2 <= MOST_ENTRIES
        });
        if !fits {
            parts.push(Part::default());
            filled = 0;
            if bytes > limit {
                oversized.push(parts.len() - 1);
            }
        }
        filled += bytes;
        if let Some(part) = parts.last_mut() {
            part.entries.extend(group);
        }
    }
    let name = names::component(&options.archive_name).unwrap_or_else(|| "export".to_owned());
    let digits = parts.len().to_string().len().max(3);
    let count = parts.len();
    for (at, part) in parts.iter_mut().enumerate() {
        part.name = Some(if count == 1 {
            format!("{name}.{extension}")
        } else {
            format!("{name}-{:0digits$}.{extension}", at + 1)
        });
    }
    let oversized = oversized
        .into_iter()
        .filter_map(|at| parts[at].name.clone())
        .collect();
    (parts, oversized)
}
