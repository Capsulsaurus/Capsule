//! What the library browser shows: a plain snapshot of one library, read once when it opens.
//!
//! [`collect`] is the only code here that touches a [`Workspace`]; it runs inside the port, and
//! what it returns is a [`Catalogue`] of owned values the reducer and the view work from without
//! any I/O. The workspace is closed again as soon as the snapshot is taken: it holds the
//! library's lock, which the import and push screens need to take while the browser is open.
//!
//! The per-asset rows come from [`crate::info::rows`], so the detail pane and `capsule show`
//! word every field the same way.
//!
//! `capsule library list` is the browser's scriptable twin: it takes the same snapshot and
//! prints one of its views through [`listing`], so the subcommand and the screen list the same
//! entries in the same order.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;

pub use capsule_app::catalogue::{AlbumEntry, StackEntry};
use capsule_app::catalogue::{Entry, Index, Placed};
use capsule_core::domain::GpsDatum;
use capsule_core::sidecar::{GpsSource, RegionShape, StackRole};
use capsule_library::lifecycle::{AssetState, Workspace};
use capsule_library::places::Languages;
use jiff::Timestamp;
use serde::Serialize;
use uuid::Uuid;

pub use crate::show::HistoryEntry;
use crate::show::{Fix, MADE_BY_NEWER, NEWER_VERSION_ADVICE, StackReport, stack_role_name};

/// One library as the browser shows it.
///
/// Built once per snapshot by [`Catalogue::new`], which also indexes it by id: every lookup a
/// frame or a key press makes ([`asset`](Self::asset), [`album`](Self::album),
/// [`stack`](Self::stack), [`album_assets`](Self::album_assets), [`timeline`](Self::timeline))
/// is a hash lookup or a borrowed slice, never a scan of the whole library.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Catalogue {
    /// Every asset the workspace manages, newest capture first (ties by id), trashed and
    /// hidden ones included: each view decides what it leaves out.
    assets: Vec<AssetEntry>,
    /// Every album the workspace holds keys for, in the library's album order (most recent first).
    albums: Vec<AlbumEntry>,
    /// Every stack an asset is a member of, newest first by its newest member's capture (where
    /// that member falls in `assets`), whichever role that member holds.
    stacks: Vec<StackEntry>,
    /// The origin ledger's line for each asset handed to another device whose custody is not
    /// confirmed yet ([`crate::peer::delegation_lines`]); a released one has none.
    delegations: BTreeMap<Uuid, String>,
    /// The assets a newer version of Capsule wrote, those this one cannot read among them.
    newer: BTreeSet<Uuid>,
    /// The assets whose original came through an upload link.
    guests: BTreeSet<Uuid>,
    /// How many assets [`without`](Self::without) left out.
    left_out: usize,
    /// The lookups by id, boxed so a catalogue in flight as an action stays small.
    index: Box<Index>,
}

/// One asset: what the lists need, the detail rows, and its provenance history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetEntry {
    /// The asset id.
    pub asset_id: Uuid,
    /// The owning album.
    pub album_id: Uuid,
    /// The effective capture instant (a user's correction when one is recorded); `None` when
    /// the signed value does not parse as RFC 3339, which sorts it last.
    pub captured: Option<Timestamp>,
    /// The original's file extension, lowercase.
    pub ext: String,
    /// The plaintext original on disk, which the preview decodes.
    pub original: Option<PathBuf>,
    /// Hidden from default views.
    pub hidden: bool,
    /// Currently in trash.
    pub in_trash: bool,
    /// The stack this asset is placed in, and its role there.
    pub stack: Option<(Uuid, StackRole)>,
    /// The labelled rows `capsule show` prints for this asset.
    pub rows: Vec<(&'static str, String)>,
    /// The provenance chain, oldest record first.
    pub history: Vec<HistoryEntry>,
    /// The asset's own user labels, sorted.
    pub labels: Vec<String>,
    /// The asset's live regions, by id.
    pub regions: Vec<RegionEntry>,
    /// The capture instant as signed (the user's correction when one is recorded), RFC 3339.
    pub capture_text: String,
    /// The as-imported capture instant, present only beside a user correction.
    pub capture_imported: Option<String>,
    /// The effective location: the user's edit when one is recorded (which may be none),
    /// else the as-imported fix.
    pub location: Option<Place>,
    /// The as-imported location, which an edit never overwrites.
    pub location_imported: Option<Place>,
    /// Whether a user location edit is recorded.
    pub location_edited: bool,
}

/// A location fix, compared by the bits of its coordinates so a snapshot stays `Eq`.
#[derive(Debug, Clone, Copy)]
pub struct Place {
    /// Latitude, in `datum`.
    pub lat: f64,
    /// Longitude, in `datum`.
    pub lon: f64,
    /// The datum the coordinates are in, stored verbatim.
    pub datum: GpsDatum,
    /// Where the fix came from.
    pub source: GpsSource,
}

impl PartialEq for Place {
    fn eq(&self, other: &Self) -> bool {
        self.lat.to_bits() == other.lat.to_bits()
            && self.lon.to_bits() == other.lon.to_bits()
            && self.datum == other.datum
            && self.source == other.source
    }
}

impl Eq for Place {}

impl From<Fix> for Place {
    fn from(fix: Fix) -> Self {
        Self {
            lat: fix.lat,
            lon: fix.lon,
            datum: fix.datum,
            source: fix.source,
        }
    }
}

/// A region's outline, compared by the bits of its coordinates so a snapshot stays `Eq`.
#[derive(Debug, Clone, Copy)]
pub struct Outline(pub RegionShape);

impl Outline {
    fn bits(self) -> [u32; 4] {
        match self.0 {
            RegionShape::Circle { cx, cy, r } => {
                [cx.to_bits(), cy.to_bits(), r.to_bits(), u32::MAX]
            }
            RegionShape::Rect { x, y, w, h } => {
                [x.to_bits(), y.to_bits(), w.to_bits(), h.to_bits()]
            }
        }
    }
}

impl PartialEq for Outline {
    fn eq(&self, other: &Self) -> bool {
        matches!(
            (self.0, other.0),
            (RegionShape::Circle { .. }, RegionShape::Circle { .. })
                | (RegionShape::Rect { .. }, RegionShape::Rect { .. })
        ) && self.bits() == other.bits()
    }
}

impl Eq for Outline {}

/// One live region of an asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionEntry {
    /// The region id.
    pub region_id: Uuid,
    /// Its outline.
    pub outline: Outline,
    /// Its labels, sorted.
    pub labels: Vec<String>,
}

impl AssetEntry {
    fn placed(&self) -> Placed {
        Placed {
            asset_id: self.asset_id,
            album_id: self.album_id,
            hidden: self.hidden,
            in_trash: self.in_trash,
            role: self.stack.map(|(_, role)| role),
        }
    }

    /// Whether the timeline lists it: not in trash, not hidden, and not a stack member other
    /// than the stack's primary (the primary stands for its stack).
    #[must_use]
    pub fn in_timeline(&self) -> bool {
        self.placed().in_timeline()
    }
}

impl std::fmt::Debug for Catalogue {
    // Counts only: every action is traced, and a whole library's rows would swamp the log. The
    // index is derived from the lists and left out.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Catalogue")
            .field("assets", &self.assets.len())
            .field("albums", &self.albums.len())
            .field("stacks", &self.stacks.len())
            .field("delegations", &self.delegations.len())
            .finish_non_exhaustive()
    }
}

impl Catalogue {
    /// A catalogue of `assets` (newest first), `albums` and `stacks`, in the order each view
    /// lists them, indexed by id. The first entry wins where an id repeats.
    #[must_use]
    pub fn new(assets: Vec<AssetEntry>, albums: Vec<AlbumEntry>, stacks: Vec<StackEntry>) -> Self {
        let index = Index::new(
            assets.iter().map(AssetEntry::placed),
            albums.iter().map(|album| album.album_id),
            stacks.iter().map(|stack| stack.stack_id),
        );
        Self {
            assets,
            albums,
            stacks,
            delegations: BTreeMap::new(),
            newer: BTreeSet::new(),
            guests: BTreeSet::new(),
            left_out: 0,
            index: Box::new(index),
        }
    }

    /// This catalogue with `lines` as each delegated asset's status line, replacing any it had.
    #[must_use]
    pub fn with_delegations(mut self, lines: BTreeMap<Uuid, String>) -> Self {
        self.delegations = lines;
        self
    }

    /// The status line for `asset_id` while it is handed to another device and its custody is
    /// not confirmed; `None` for an asset never delegated, or one the server holds.
    #[must_use]
    pub fn delegation(&self, asset_id: Uuid) -> Option<&str> {
        self.delegations.get(&asset_id).map(String::as_str)
    }

    /// This catalogue with only `kept` of its timeline: one entry of each photo that is in
    /// several albums. Every album still lists its own.
    #[must_use]
    pub fn with_timeline(mut self, kept: Vec<Uuid>) -> Self {
        self.index.keep_timeline(kept);
        self
    }

    /// This catalogue with `newer` as the assets a newer version of Capsule wrote.
    #[must_use]
    pub fn with_newer(mut self, newer: BTreeSet<Uuid>) -> Self {
        self.newer = newer;
        self
    }

    /// Whether a newer version of Capsule wrote `asset_id`, so it is shown and not edited.
    #[must_use]
    pub fn is_newer(&self, asset_id: Uuid) -> bool {
        self.newer.contains(&asset_id)
    }

    /// This catalogue with `guests` as the assets whose original came through an upload link.
    #[must_use]
    pub fn with_guests(mut self, guests: BTreeSet<Uuid>) -> Self {
        self.guests = guests;
        self
    }

    /// Whether the original of `asset_id` came through an upload link, so that no decoder outside
    /// this program may read it.
    #[must_use]
    pub fn is_from_guest(&self, asset_id: Uuid) -> bool {
        self.guests.contains(&asset_id)
    }

    /// This catalogue without the assets in `gated`, and without a stack that then has no member:
    /// what the browser shows of a library that was opened without its passphrase.
    #[must_use]
    pub fn without(self, gated: &HashSet<Uuid>) -> Self {
        let stays = |id: &Uuid| !gated.contains(id);
        let timeline = self.timeline().iter().copied().filter(stays).collect();
        let Self {
            mut assets,
            albums,
            mut stacks,
            mut delegations,
            mut newer,
            mut guests,
            left_out,
            index: _,
        } = self;
        let listed = assets.len();
        assets.retain(|asset| stays(&asset.asset_id));
        let left_out = left_out + listed - assets.len();
        for stack in &mut stacks {
            stack.members.retain(|(id, _)| stays(id));
        }
        stacks.retain(|stack| !stack.members.is_empty());
        delegations.retain(|id, _| stays(id));
        // One that stayed here would count as an asset that cannot be read.
        newer.retain(stays);
        guests.retain(stays);
        let kept = Self::new(assets, albums, stacks)
            .with_delegations(delegations)
            .with_newer(newer)
            .with_guests(guests)
            .with_timeline(timeline);
        Self { left_out, ..kept }
    }

    /// How many assets [`without`](Self::without) left out.
    #[must_use]
    pub fn left_out(&self) -> usize {
        self.left_out
    }

    /// The assets a newer version wrote that this one cannot read: no view has an entry for them.
    pub fn unreadable(&self) -> impl Iterator<Item = Uuid> {
        self.newer
            .iter()
            .copied()
            .filter(|&asset_id| self.asset(asset_id).is_none())
    }

    /// Every asset, newest capture first, trashed and hidden ones included.
    #[must_use]
    pub fn assets(&self) -> &[AssetEntry] {
        &self.assets
    }

    /// Every album, in the library's album order.
    #[must_use]
    pub fn albums(&self) -> &[AlbumEntry] {
        &self.albums
    }

    /// Every stack, newest first by its newest member's capture (where that member falls in
    /// [`assets`](Self::assets)), whichever role that member holds.
    #[must_use]
    pub fn stacks(&self) -> &[StackEntry] {
        &self.stacks
    }

    /// The asset with `asset_id`, if the library has it.
    #[must_use]
    pub fn asset(&self, asset_id: Uuid) -> Option<&AssetEntry> {
        self.index.asset_at(asset_id).map(|at| &self.assets[at])
    }

    /// The album with `album_id`, if the workspace holds its keys.
    #[must_use]
    pub fn album(&self, album_id: Uuid) -> Option<&AlbumEntry> {
        self.index.album_at(album_id).map(|at| &self.albums[at])
    }

    /// The stack with `stack_id`, if any asset is placed in it.
    #[must_use]
    pub fn stack(&self, stack_id: Uuid) -> Option<&StackEntry> {
        self.index.stack_at(stack_id).map(|at| &self.stacks[at])
    }

    /// The timeline: every asset [`AssetEntry::in_timeline`] admits, newest first.
    #[must_use]
    pub fn timeline(&self) -> &[Uuid] {
        self.index.timeline()
    }

    /// An album's assets that are not in trash, newest first.
    #[must_use]
    pub fn album_assets(&self, album_id: Uuid) -> &[Uuid] {
        self.index.album_assets(album_id)
    }
}

/// Which of the browser's views `capsule library list` prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListView {
    /// The timeline: [`Catalogue::timeline`]'s assets, newest first.
    #[default]
    Timeline,
    /// Every album, with its labels and the assets it lists.
    Albums,
    /// Every stack, with its labels and its members.
    Stacks,
}

/// One asset as `capsule library list` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListedAsset {
    /// The asset id.
    pub asset_id: Uuid,
    /// The owning album.
    pub album_id: Uuid,
    /// The effective capture instant, RFC 3339 as signed.
    pub capture_timestamp: String,
    /// The original's file extension, lowercase.
    pub ext: String,
    /// The asset's user labels, sorted.
    pub labels: Vec<String>,
    /// The stack placement, when the asset is a stack member.
    pub stack: Option<StackReport>,
    /// Whether a newer version of Capsule wrote it, so this one shows it and refuses to edit it.
    pub newer_version: bool,
}

/// One album as `capsule library list --view albums` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListedAlbum {
    /// The album id.
    pub album_id: Uuid,
    /// Its name.
    pub name: String,
    /// Its labels, sorted; `null` when its label record could not be read.
    pub labels: Option<Vec<String>>,
    /// Why its label record could not be read, beside a `null` `labels` only.
    pub labels_error: Option<String>,
    /// Its assets not in trash, newest first.
    pub assets: Vec<Uuid>,
}

/// One stack member: the asset and its role in the stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListedMember {
    /// The member asset.
    pub asset_id: Uuid,
    /// `primary`, `member` or `proxy`.
    pub role: &'static str,
}

/// One stack as `capsule library list --view stacks` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListedStack {
    /// The stack id.
    pub stack_id: Uuid,
    /// Its labels, sorted; `null` when its label record could not be read.
    pub labels: Option<Vec<String>>,
    /// Why its label record could not be read, beside a `null` `labels` only.
    pub labels_error: Option<String>,
    /// Its members: the primary first, then by capture, newest first.
    pub members: Vec<ListedMember>,
}

/// What `capsule library list` prints: one of the browser's three views, tagged by `view`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "view", rename_all = "lowercase")]
pub enum Listing {
    /// The timeline.
    Timeline {
        /// The assets the timeline lists, newest first.
        assets: Vec<ListedAsset>,
        /// The assets a newer version of Capsule wrote that this one cannot read, so nothing but
        /// their ids is known.
        newer_version: Vec<Uuid>,
    },
    /// The albums.
    Albums {
        /// Every album, in the library's album order.
        albums: Vec<ListedAlbum>,
    },
    /// The stacks.
    Stacks {
        /// Every stack, newest first by its newest member's capture (ties by that
        /// member's id), whichever role that member holds.
        stacks: Vec<ListedStack>,
    },
}

impl Listing {
    /// Keep only the timeline's assets in `assets`, in the order they were listed. An album or a
    /// stack is not an asset, so those views are left as they are.
    pub fn keep(&mut self, assets: &HashSet<Uuid>) {
        if let Self::Timeline { assets: listed, .. } = self {
            listed.retain(|asset| assets.contains(&asset.asset_id));
        }
    }

    /// Take the ids of `assets` out of the albums and the stacks, and a stack that then has no member.
    /// Returns how many places they were in. The timeline has no hidden photo and none in the trash.
    pub(crate) fn leave_out(&mut self, assets: &HashSet<Uuid>) -> usize {
        let mut left_out = 0;
        let mut stays = |id: &Uuid| {
            let stays = !assets.contains(id);
            left_out += usize::from(!stays);
            stays
        };
        match self {
            Self::Timeline { .. } => {}
            Self::Albums { albums } => {
                for album in albums {
                    album.assets.retain(&mut stays);
                }
            }
            Self::Stacks { stacks } => {
                for stack in &mut *stacks {
                    stack.members.retain(|member| stays(&member.asset_id));
                }
                stacks.retain(|stack| !stack.members.is_empty());
            }
        }
        left_out
    }

    /// Whether the view lists nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Timeline {
                assets,
                newer_version,
            } => assets.is_empty() && newer_version.is_empty(),
            Self::Albums { albums } => albums.is_empty(),
            Self::Stacks { stacks } => stacks.is_empty(),
        }
    }
}

/// A label record's outcome as the listing prints it: `(labels, error)`, one of them set.
fn split_labels(labels: &Result<Vec<String>, String>) -> (Option<Vec<String>>, Option<String>) {
    match labels {
        Ok(labels) => (Some(labels.clone()), None),
        Err(reason) => (None, Some(reason.clone())),
    }
}

/// Project `catalogue` onto `view`, exactly as the browser lists it.
#[must_use]
pub fn listing(catalogue: &Catalogue, view: ListView) -> Listing {
    match view {
        ListView::Timeline => Listing::Timeline {
            assets: catalogue
                .timeline()
                .iter()
                .filter_map(|&id| catalogue.asset(id))
                .map(|asset| ListedAsset {
                    asset_id: asset.asset_id,
                    album_id: asset.album_id,
                    capture_timestamp: asset.capture_text.clone(),
                    ext: asset.ext.clone(),
                    labels: asset.labels.clone(),
                    stack: asset.stack.map(StackReport::from),
                    newer_version: catalogue.is_newer(asset.asset_id),
                })
                .collect(),
            newer_version: catalogue.unreadable().collect(),
        },
        ListView::Albums => Listing::Albums {
            albums: catalogue
                .albums()
                .iter()
                .map(|album| {
                    let (labels, labels_error) = split_labels(&album.labels);
                    ListedAlbum {
                        album_id: album.album_id,
                        name: album.name.clone(),
                        labels,
                        labels_error,
                        assets: catalogue.album_assets(album.album_id).to_vec(),
                    }
                })
                .collect(),
        },
        ListView::Stacks => Listing::Stacks {
            stacks: catalogue
                .stacks()
                .iter()
                .map(|stack| {
                    let (labels, labels_error) = split_labels(&stack.labels);
                    ListedStack {
                        stack_id: stack.stack_id,
                        labels,
                        labels_error,
                        members: stack
                            .members
                            .iter()
                            .map(|&(asset_id, role)| ListedMember {
                                asset_id,
                                role: stack_role_name(role),
                            })
                            .collect(),
                    }
                })
                .collect(),
        },
    }
}

/// A listed label set as one text column: comma-separated, `-` when there are none, the
/// reason when the record could not be read.
fn labels_column(labels: Option<&[String]>, error: Option<&str>) -> String {
    match (labels, error) {
        (Some([]), _) | (None, None) => "-".to_owned(),
        (Some(labels), _) => labels.join(", "),
        (None, Some(reason)) => format!("labels unreadable: {reason}"),
    }
}

/// Render `listing` as the lines `capsule library list` prints without `--json`: one line per
/// entry, a stack's members indented under it, and one line saying so when the view is empty.
#[must_use]
pub fn render_listing(listing: &Listing) -> String {
    let mut out = String::new();
    match listing {
        Listing::Timeline { .. } if listing.is_empty() => {
            out.push_str("The timeline is empty.\n");
        }
        Listing::Timeline {
            assets,
            newer_version,
        } => {
            for asset in assets {
                let _ = writeln!(
                    out,
                    "{}  {}  {}  {}",
                    asset.asset_id,
                    asset.capture_timestamp,
                    asset.ext,
                    labels_column(Some(&asset.labels), None)
                );
                if asset.newer_version {
                    let _ = writeln!(out, "  {MADE_BY_NEWER}. {NEWER_VERSION_ADVICE}");
                }
            }
            for asset_id in newer_version {
                let _ = writeln!(out, "{asset_id}  {MADE_BY_NEWER}. {NEWER_VERSION_ADVICE}");
            }
        }
        Listing::Albums { albums } if albums.is_empty() => out.push_str("No albums.\n"),
        Listing::Albums { albums } => {
            for album in albums {
                let _ = writeln!(
                    out,
                    "{}  {}  {} asset(s)  {}",
                    album.album_id,
                    album.name,
                    album.assets.len(),
                    labels_column(album.labels.as_deref(), album.labels_error.as_deref())
                );
            }
        }
        Listing::Stacks { stacks } if stacks.is_empty() => out.push_str("No stacks.\n"),
        Listing::Stacks { stacks } => {
            for stack in stacks {
                let _ = writeln!(
                    out,
                    "{}  {} member(s)  {}",
                    stack.stack_id,
                    stack.members.len(),
                    labels_column(stack.labels.as_deref(), stack.labels_error.as_deref())
                );
                for member in &stack.members {
                    let _ = writeln!(out, "  {} ({})", member.asset_id, member.role);
                }
            }
        }
    }
    out
}

/// The assets of `ws` that only the passphrase shows: the hidden photos with the files attached to
/// them, and the trash.
pub(crate) fn gated(ws: &Workspace) -> HashSet<Uuid> {
    ws.asset_ids()
        .into_iter()
        .filter(|id| ws.is_hidden_with_photo(id) || ws.is_trashed(id))
        .collect()
}

/// Take the snapshot of `ws` the browser shows. Reads the in-memory sidecars and chains, and
/// the album and stack label records on disk; writes nothing.
#[tracing::instrument(level = "debug", skip_all)]
pub fn collect(ws: &Workspace) -> Catalogue {
    let region = crate::info::region();
    // The order and the views are every client's; the details are the browser's own.
    let shared = capsule_app::catalogue::Catalogue::read(ws);
    let assets: Vec<AssetEntry> = shared
        .entries()
        .iter()
        .filter_map(|listed| entry(ws, listed, &region))
        .collect();
    let guests: BTreeSet<Uuid> = assets
        .iter()
        .map(|asset| asset.asset_id)
        .filter(|id| ws.asset(id).is_some_and(AssetState::is_from_guest))
        .collect();
    tracing::debug!(
        target: "capsule_cli::tui",
        assets = assets.len(),
        guests = guests.len(),
        "library catalogue collected"
    );
    Catalogue::new(assets, shared.albums().to_vec(), shared.stacks().to_vec())
        .with_newer(shared.newer().clone())
        .with_guests(guests)
        .with_timeline(shared.timeline().to_vec())
}

/// One asset's entry, or `None` for an id the workspace does not manage.
fn entry(ws: &Workspace, listed: &Entry, region: &str) -> Option<AssetEntry> {
    let asset_id = listed.asset_id;
    // A name is a convenience of the pane: a catalog that cannot give one hides nothing else.
    let place = Languages::new::<&str>([])
        .ok()
        .and_then(|english| ws.place_of(&asset_id, &english).ok().flatten());
    let view = crate::show::collect_alone(ws, &asset_id, place.map(Into::into))?;
    let asset = ws.asset(&asset_id)?;
    let history = crate::show::history(asset);
    let mut regions: Vec<RegionEntry> = ws
        .regions(&asset_id)
        .into_iter()
        .map(|(region_id, region)| RegionEntry {
            region_id,
            outline: Outline(region.shape),
            labels: region.labels.value().into_iter().collect(),
        })
        .collect();
    // UUIDv7 ids sort by creation: the regions list in the order they were drawn.
    regions.sort_by_key(|r| r.region_id);
    Some(AssetEntry {
        asset_id,
        album_id: view.album_id,
        captured: listed.captured,
        ext: listed.ext.clone(),
        original: ws.original_path(&asset_id),
        hidden: listed.hidden,
        in_trash: listed.in_trash,
        stack: view.stack,
        rows: crate::info::rows(&view.info, region),
        history,
        labels: view.tags_user.clone(),
        regions,
        capture_text: view.capture_timestamp.clone(),
        capture_imported: view.capture_timestamp_imported.clone(),
        location: view.gps.map(Place::from),
        location_imported: view.gps_imported.map(Place::from),
        location_edited: view.location_edited,
    })
}

#[cfg(test)]
mod tests;
