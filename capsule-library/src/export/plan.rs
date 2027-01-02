//! Deciding a whole export before a byte is written (rules A1, A3, O1, O2 and Z4).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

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
use super::names::{self, Taken, Target};
use super::options::{ExportOptions, NameScheme, Selection, Sidecars, Stacks};
use crate::decoder::SystemDecoder;
use crate::library::media_name::{NO_ENDING, original_ending};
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

/// Why an original does not leave under the name it was imported with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenameReason {
    /// The place it goes to cannot hold the name.
    NotHeld,
    /// Another file there has the name, at most in another case.
    Clash,
    /// It is attached to a photo, and its imported name would not say to which.
    FollowsPhoto,
}

impl std::fmt::Display for RenameReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotHeld => "the destination cannot hold that name",
            Self::Clash => "another file has that name",
            Self::FollowsPhoto => "it is named after its photo",
        })
    }
}

/// An original that leaves under another name than the one it was imported with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Renamed {
    /// The asset.
    pub asset: Uuid,
    /// The name it was imported with.
    pub imported: String,
    /// Where it is written.
    pub path: String,
    /// Why.
    pub reason: RenameReason,
}

impl Renamed {
    /// `None` when `path` ends in the `imported` name.
    fn if_so(
        asset: &AssetState,
        path: &Path,
        imported: &str,
        reason: RenameReason,
    ) -> Option<Self> {
        (path.file_name() != Some(imported.as_ref())).then(|| Self {
            asset: asset.asset_id,
            imported: imported.to_owned(),
            path: path.display().to_string(),
            reason,
        })
    }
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
    /// The originals that leave under another name than the one they were imported with, where the
    /// options ask for that one.
    #[serde(default)]
    pub renamed: Vec<Renamed>,
    /// The archives larger than the split size, each one group of files that belong together.
    pub oversized: Vec<String>,
}

impl Plan {
    /// Every file, in the order it is written.
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.parts.iter().flat_map(|part| &part.entries)
    }

    /// For how many photos Capsule's XMP has a name that no other program looks for, because a file of
    /// the user has the name of the whole photo and the shorter one is not free either.
    #[must_use]
    pub fn xmp_aside(&self) -> usize {
        let aside: HashSet<&str> = self
            .entries()
            .filter(|entry| entry.role == Role::Xmp)
            .filter_map(|entry| entry.path.strip_suffix(document::XMP_ASIDE))
            .collect();
        // A photo can have such an ending in its own name, and its XMP is then a usual one.
        let is_photo = |entry: &&Entry| {
            matches!(entry.role, Role::Original | Role::Rendition)
                && aside.contains(entry.path.as_str())
        };
        self.entries().filter(is_photo).count()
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
    /// Its imported name where it leaves with that: what is before the ending, and the ending.
    own: Option<(String, String)>,
    /// The files attached to it, the newest version of each.
    attached: Vec<&'a AssetState>,
}

impl Item<'_> {
    /// The name it was imported with, where the options ask for that one.
    fn imported_name(&self) -> Option<&str> {
        self.own.as_ref()?;
        self.asset.sidecar.original_filename.as_deref()
    }

    /// Whether one of its attached files ends in `ending`, as a sidecar of Capsule's does, and may
    /// have the name of that one.
    fn has_attached(&self, ending: &str) -> bool {
        let suffix = |file: &&AssetState| attached_name(file, self.asset).1;
        self.attached
            .iter()
            .any(|file| suffix(file).eq_ignore_ascii_case(ending))
    }

    /// Whether both files, and their sidecars, have different names under one stem.
    fn can_share_a_stem_with(&self, other: &Self) -> bool {
        let ending = |item: &Self| match &item.own {
            Some((_, ending)) => names::key(ending),
            None => format!(".{}", item.media.0),
        };
        let (one, two) = (ending(self), ending(other));
        let is_beside = |one: &str, two: &str| one.is_empty() && matches!(two, ".json" | ".xmp");
        one != two && !is_beside(&one, &two) && !is_beside(&two, &one)
    }
}

/// What a plan goes by beside its options.
pub(super) struct Place {
    /// The names it can hold.
    pub target: Target,
    /// The names it has already.
    pub taken: Taken,
    /// The assets that are there, which are left out of the plan.
    pub there: BTreeSet<Uuid>,
    /// Whether no two photos may have names that differ in their endings alone, but for those of one
    /// pair. What another program makes of a photo often has its name with another ending.
    pub one_stem_each: bool,
}

impl Place {
    fn empty(target: Target) -> Self {
        Self {
            target,
            taken: Taken::default(),
            there: BTreeSet::new(),
            one_stem_each: false,
        }
    }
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

/// The extension of the bytes, for a file that does not leave under its imported name. The
/// library's own suffix stands in for a type the table has no word for.
fn extension(asset: &AssetState) -> String {
    let known = extension_for(&asset.sidecar.content_type);
    if known == NO_ENDING {
        original_ending(Path::new(&format!("original.{}", asset.ext)))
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
        let place = Place::empty(Target::of(options.container, &destination));
        let (plan, _) = self.plan_in(options, destination, places, place)?;
        Ok(plan)
    }

    /// [`plan_export`](Self::plan_export) into a `place` that has files already. With the plan come
    /// the assets that were asked for and are there.
    pub(super) fn plan_in(
        &self,
        options: ExportOptions,
        destination: PathBuf,
        places: Places<'_>,
        place: Place,
    ) -> Result<(Plan, Vec<Uuid>), PlanError> {
        let Place {
            target,
            taken,
            there,
            one_stem_each,
        } = place;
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
        let (sent, wanted): (Vec<_>, Vec<_>) = wanted
            .into_iter()
            .partition(|asset| there.contains(&asset.asset_id));
        let sent = sent.into_iter().map(|asset| asset.asset_id).collect();
        let photos = wanted.iter().map(|asset| asset.asset_id).collect();
        let mut attached = self.attached_by_photo(&photos);
        let mut items: Vec<Item<'_>> = Vec::with_capacity(wanted.len());
        for asset in wanted {
            let stack = stack_of(&asset.sidecar);
            let clip = is_video(asset);
            // The one that is shown, which is another than the register's where that is in the trash.
            let shown = self.stack_place(&asset.asset_id).map(|place| place.role);
            let left_out = match stack {
                Some((_, StackType::LivePhoto, _)) if options.still_only && clip => true,
                Some(_) => {
                    options.stacks == Stacks::PrimaryOnly && shown != Some(StackRole::Primary)
                }
                None => false,
            };
            if left_out {
                continue;
            }
            let media = match format {
                Some(format) if !clip => {
                    let still = StillFormat::from_extension(&extension(asset))
                        .filter(|still| SystemDecoder::reads(*still));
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
            let own = (media.1 == Role::Original && options.names == NameScheme::Original)
                .then_some(copy.original_filename.as_deref())
                .flatten()
                .and_then(|name| names::imported(name, target));
            items.push(Item {
                asset,
                copy,
                media,
                own,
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

        let (groups, renamed) = self.lay_out(items, &options, (target, one_stem_each), taken);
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
            renamed,
            oversized,
        };
        tracing::info!(
            job = %plan.id,
            files = plan.entries().count(),
            parts = plan.parts.len(),
            refused = plan.refused.len(),
            search_remarks = plan.search_remarks.len(),
            renamed = plan.renamed.len(),
            xmp_aside = plan.xmp_aside(),
            "export: planned"
        );
        Ok((plan, sent))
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
    ///
    /// The photos are named first, with the sidecar names that follow from theirs. The other names
    /// depend on which photos share a stem, so they are given once every photo has its own. The files
    /// of the user come before the sidecars that Capsule writes, which take names they leave.
    fn lay_out(
        &self,
        items: Vec<Item<'_>>,
        options: &ExportOptions,
        (target, one_stem_each): (Target, bool),
        mut taken: Taken,
    ) -> (Vec<Vec<Entry>>, Vec<Renamed>) {
        let mut groups: Vec<Vec<Item<'_>>> = Vec::with_capacity(items.len());
        let mut pairs: BTreeMap<Uuid, usize> = BTreeMap::new();
        for item in items {
            let pair = stack_of(&item.asset.sidecar)
                .filter(|(_, kind, _)| is_pair(*kind))
                .map(|(id, ..)| id);
            match pair.and_then(|id| pairs.get(&id).copied()) {
                // Two files of one name would not be told apart.
                Some(at) if groups[at].iter().all(|of| of.can_share_a_stem_with(&item)) => {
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
        let mut named: Vec<Vec<PathBuf>> = Vec::with_capacity(groups.len());
        for (at, group) in groups.iter_mut().enumerate() {
            // The still or the RAW names the pair.
            group.sort_by_key(|item| {
                let role = stack_of(&item.asset.sidecar).map(|(_, _, role)| role);
                role != Some(StackRole::Primary)
            });
            let first = &group[0];
            let album = self.album_name(&first.asset.album_id);
            let folder = taken.folder(&names::folder(&first.copy, album, options.folders));
            let wanted = names::stem(&first.copy, &options.names, at + 1, width, target);
            named.push(name_media(
                group,
                &folder,
                &wanted,
                &mut taken,
                options.sidecars,
                one_stem_each,
            ));
        }

        let mut beside: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        for photo in named.iter().flatten() {
            beside
                .entry(stem_key(photo))
                .or_default()
                .push(photo.clone());
        }
        let mut renamed = Vec::new();
        let mut out = Vec::with_capacity(groups.len());
        for (group, photos) in groups.iter().zip(&named) {
            let (mut attached, mut attached_renamed) = (Vec::new(), Vec::new());
            for (item, photo) in group.iter().zip(photos) {
                // These were kept for the photo, and its own files may want them.
                if options.sidecars.xmp {
                    taken.release(&format!("{}.xmp", photo.display()));
                }
                if options.sidecars.json {
                    taken.release(&format!("{}.json", photo.display()));
                }
                let beside = &beside[&stem_key(photo)];
                for file in &item.attached {
                    let (entry, rename) =
                        self.attach(file, item, photo, beside, &mut taken, target);
                    attached.push(entry);
                    attached_renamed.extend(rename);
                }
            }
            let mut entries = Vec::new();
            for (item, photo) in group.iter().zip(photos) {
                let alone = beside[&stem_key(photo)].len() == 1 && group.len() == 1;
                entries.extend(self.entries_of(item, photo, alone, &mut taken, options));
                if let Some(imported) = item.imported_name() {
                    let reason = if target.holds(imported) {
                        RenameReason::Clash
                    } else {
                        RenameReason::NotHeld
                    };
                    renamed.extend(Renamed::if_so(item.asset, photo, imported, reason));
                }
            }
            entries.extend(attached);
            renamed.extend(attached_renamed);
            out.push(entries);
        }
        (out, renamed)
    }

    /// Name a `file` attached to the photo of `item`, which leaves as `photo`. The name says which
    /// of the photos `beside` it is of ([`photo_of_sidecar`]), so that an import attaches it again.
    fn attach(
        &self,
        file: &AssetState,
        item: &Item<'_>,
        photo: &Path,
        beside: &[PathBuf],
        taken: &mut Taken,
        target: Target,
    ) -> (Entry, Option<Renamed>) {
        let (long, suffix) = attached_name(file, item.asset);
        let whole = photo.display().to_string();
        let by_file = format!("{whole}.{suffix}");
        let by_stem = format!("{}.{suffix}", photo.with_extension("").display());
        let is_of = |name: &str| photo_of_sidecar(name.as_ref(), beside).map(PathBuf::as_path);
        // No name is of a photo that an import would not take for one.
        let can_be_of = beside
            .iter()
            .any(|of| is_of(&format!("{}.{suffix}", of.display())) == Some(photo));
        let imported = item
            .own
            .as_ref()
            .and(file.sidecar.original_filename.as_deref());
        let own = imported
            .and_then(|name| names::imported(name, target))
            .map(|(stem, ending)| {
                let folder = whole.rfind('/').map_or("", |at| &whole[..=at]);
                format!("{folder}{stem}{ending}")
            })
            .filter(|name| is_of(name) == Some(photo));
        let is_own = own.is_some();
        let mut names = if long {
            vec![by_file, by_stem]
        } else {
            vec![by_stem, by_file]
        };
        names.retain(|name| !can_be_of || is_of(name) == Some(photo));
        // Another file, of the user or of another photo, may have either name.
        let numbered = (2..).map(|n| format!("{whole}.{n}.{suffix}"));
        let path = own
            .into_iter()
            .chain(names)
            .chain(numbered)
            .find(|name| taken.file(name))
            .expect("the numbers do not end");
        let renamed = imported.and_then(|imported| {
            let reason = if !target.holds(imported) {
                RenameReason::NotHeld
            } else if is_own {
                RenameReason::Clash
            } else {
                RenameReason::FollowsPhoto
            };
            Renamed::if_so(file, Path::new(&path), imported, reason)
        });
        let recorded = file.chain.records().first();
        let entry = Entry {
            path,
            asset: file.asset_id,
            role: Role::Original,
            size: recorded.map_or(0, |record| record.manifest.core.plaintext_size),
            remote: !self.has_original(&file.asset_id),
        };
        (entry, renamed)
    }

    /// The photo of `item`, which leaves as `photo`, and what is written of its metadata. It is
    /// `alone` when no other photo shares its stem. Its attached files have their names already.
    fn entries_of(
        &self,
        item: &Item<'_>,
        photo: &Path,
        alone: bool,
        taken: &mut Taken,
        options: &ExportOptions,
    ) -> Vec<Entry> {
        let id = item.asset.asset_id;
        let role = item.media.1;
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
        let media = photo.display().to_string();
        let mut entries = vec![entry(media.clone(), role, size, !self.has_original(&id))];
        if options.sidecars.xmp {
            let long = format!("{media}.xmp");
            let short = format!("{}.xmp", photo.with_extension("").display());
            let path = if alone && short != long && taken.file(&short) {
                short
            } else if taken.file(&long) {
                long
            } else {
                // Kept with the name of the photo, because it has an XMP of the user's.
                format!("{media}{}", document::XMP_ASIDE)
            };
            let bytes = document::xmp(&item.copy, options.location).len() as u64;
            entries.push(entry(path, Role::Xmp, bytes, false));
        }
        if options.sidecars.json {
            let albums = self.exported_albums(&id, options);
            let bytes = document::json(&item.copy, albums, options.location).len() as u64;
            let usual = format!("{media}.json");
            let path = if taken.file(&usual) {
                usual
            } else {
                // Kept with the name of the photo, because it has a JSON of the user's.
                let aside = format!("{media}{}", document::JSON_ASIDE);
                tracing::debug!(asset = %id, "export: a file of the user has the name of the JSON sidecar, which gets another");
                aside
            };
            entries.push(entry(path, Role::Json, bytes, false));
        }
        entries
    }
}

/// Give each photo of `group` its path in `folder`, one counter for all of them, and keep the names
/// of the sidecars that follow from it. One without a name of its own is called `wanted`.
fn name_media(
    group: &[Item<'_>],
    folder: &str,
    wanted: &str,
    taken: &mut Taken,
    sidecars: Sidecars,
    one_stem_each: bool,
) -> Vec<PathBuf> {
    let path = |item: &Item<'_>, counter: &str| match &item.own {
        Some((stem, ending)) => format!("{folder}{stem}{counter}{ending}"),
        None => format!("{folder}{wanted}{counter}.{}", item.media.0),
    };
    let is_generated = group.iter().any(|item| item.own.is_none());
    let label = if is_generated {
        format!("{folder}{wanted}")
    } else {
        path(&group[0], "")
    };
    loop {
        let counter = taken.counter(&label);
        // Two photos never share a stem that Capsule made up.
        if is_generated && !taken.stem(&format!("{folder}{wanted}{counter}")) {
            continue;
        }
        let photos: Vec<String> = group.iter().map(|item| path(item, &counter)).collect();
        let is_free = |photo: &String| taken.is_free_stem(&stem_of(Path::new(photo)));
        // Each keeps its own stem where nothing was made up above.
        if one_stem_each && !is_generated && !photos.iter().all(is_free) {
            continue;
        }
        let mut kept = photos.clone();
        for (is_written, ending, aside) in [
            (sidecars.xmp, "xmp", &[document::XMP_ASIDE][..]),
            // An import would take a file with the second for the photo of the first.
            (
                sidecars.json,
                "json",
                &[document::JSON_ASIDE, document::JSON_ASIDE_PHOTO],
            ),
        ] {
            if !is_written {
                continue;
            }
            kept.extend(photos.iter().map(|photo| format!("{photo}.{ending}")));
            let with_users = group
                .iter()
                .zip(&photos)
                .filter(|(item, _)| item.has_attached(ending));
            let asides = with_users
                .flat_map(|(_, photo)| aside.iter().map(move |end| format!("{photo}{end}")));
            kept.extend(asides);
        }
        if taken.files(kept.iter().map(String::as_str)) {
            let photos: Vec<PathBuf> = photos.into_iter().map(PathBuf::from).collect();
            for photo in &photos {
                taken.stem(&stem_of(photo));
            }
            return photos;
        }
    }
}

/// The path of `photo` without its ending.
pub(super) fn stem_of(photo: &Path) -> String {
    photo.with_extension("").display().to_string()
}

/// What the photos that share a stem have in common.
fn stem_key(photo: &Path) -> PathBuf {
    names::key(&stem_of(photo)).into()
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
