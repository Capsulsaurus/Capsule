//! What a library holds, in the order a screen lists it.
//!
//! [`Catalogue::read`] takes a snapshot with a small entry for each photo: what a grid, a filter and
//! a culling pass need. The lists are read a [`page`](Catalogue::page) at a time, and what only a
//! detail pane shows is read from the workspace for the photo it shows.
//!
//! [`Index`] holds the views themselves, so a client with larger entries of its own, as the TUI has,
//! lists the same photos in the same order.

use std::collections::{BTreeSet, HashMap, HashSet};

use capsule_core::sidecar::{CullFlag, StackRole};
use capsule_library::lifecycle::Workspace;
use jiff::Timestamp;
use uuid::Uuid;

/// A photo's place in a stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackPlace {
    /// The stack.
    pub stack_id: Uuid,
    /// What the photo is in it.
    pub role: StackRole,
    /// Where it stands in it, when the stack has an order.
    pub member_index: Option<u32>,
}

/// One photo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The asset.
    pub asset_id: Uuid,
    /// The album it is in.
    pub album_id: Uuid,
    /// When it was taken, a user's correction first. `None` when the signed value does not parse,
    /// which sorts it last.
    pub captured: Option<Timestamp>,
    /// The original's file extension, lowercase.
    pub ext: String,
    /// The culling flag.
    pub flag: CullFlag,
    /// The stars, when it was rated.
    pub rating: Option<u8>,
    /// Hidden from default views.
    pub hidden: bool,
    /// Currently in the trash.
    pub in_trash: bool,
    /// Its stack.
    pub stack: Option<StackPlace>,
}

/// One album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumEntry {
    /// The album id.
    pub album_id: Uuid,
    /// Its name.
    pub name: String,
    /// Its labels, or why its label record could not be read.
    pub labels: Result<Vec<String>, String>,
}

/// One stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackEntry {
    /// The stack id.
    pub stack_id: Uuid,
    /// Its members with their roles: the primary first, then by capture, newest first.
    pub members: Vec<(Uuid, StackRole)>,
    /// Its labels, or why its label record could not be read.
    pub labels: Result<Vec<String>, String>,
}

/// What of a photo decides the views it is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    /// The asset.
    pub asset_id: Uuid,
    /// The album it is in.
    pub album_id: Uuid,
    /// Hidden from default views.
    pub hidden: bool,
    /// Currently in the trash.
    pub in_trash: bool,
    /// Its role in its stack.
    pub role: Option<StackRole>,
}

impl Placed {
    /// Whether the timeline lists it: not in the trash, not hidden, and not a stack member other
    /// than the stack's primary, which stands for its stack.
    #[must_use]
    pub fn in_timeline(&self) -> bool {
        !self.in_trash && !self.hidden && self.role.is_none_or(|role| role == StackRole::Primary)
    }
}

impl From<&Entry> for Placed {
    fn from(entry: &Entry) -> Self {
        Self {
            asset_id: entry.asset_id,
            album_id: entry.album_id,
            hidden: entry.hidden,
            in_trash: entry.in_trash,
            role: entry.stack.map(|place| place.role),
        }
    }
}

/// The views of a list of photos, and where each photo, album and stack is in its list. Every
/// lookup is one of a hash or a borrowed slice, never a scan of the library.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Index {
    asset_at: HashMap<Uuid, usize>,
    album_at: HashMap<Uuid, usize>,
    stack_at: HashMap<Uuid, usize>,
    timeline: Vec<Uuid>,
    album_assets: HashMap<Uuid, Vec<Uuid>>,
}

impl Index {
    /// Index `assets`, newest first, with the ids of `albums` and `stacks` in the order of their
    /// lists. The first wins where an id repeats.
    #[must_use]
    pub fn new(
        assets: impl IntoIterator<Item = Placed>,
        albums: impl IntoIterator<Item = Uuid>,
        stacks: impl IntoIterator<Item = Uuid>,
    ) -> Self {
        let mut index = Self {
            album_at: positions(albums),
            stack_at: positions(stacks),
            ..Self::default()
        };
        for (at, asset) in assets.into_iter().enumerate() {
            index.asset_at.entry(asset.asset_id).or_insert(at);
            if asset.in_timeline() {
                index.timeline.push(asset.asset_id);
            }
            if !asset.in_trash {
                let album = index.album_assets.entry(asset.album_id).or_default();
                album.push(asset.asset_id);
            }
        }
        index
    }

    /// Keep only `kept` in the timeline: one entry of each photo that is in several albums. Every
    /// album still lists its own.
    pub fn keep_timeline(&mut self, kept: Vec<Uuid>) {
        self.timeline = kept;
    }

    /// Where `asset_id` is in the list of photos.
    #[must_use]
    pub fn asset_at(&self, asset_id: Uuid) -> Option<usize> {
        self.asset_at.get(&asset_id).copied()
    }

    /// Where `album_id` is in the list of albums.
    #[must_use]
    pub fn album_at(&self, album_id: Uuid) -> Option<usize> {
        self.album_at.get(&album_id).copied()
    }

    /// Where `stack_id` is in the list of stacks.
    #[must_use]
    pub fn stack_at(&self, stack_id: Uuid) -> Option<usize> {
        self.stack_at.get(&stack_id).copied()
    }

    /// The timeline, newest first.
    #[must_use]
    pub fn timeline(&self) -> &[Uuid] {
        &self.timeline
    }

    /// An album's photos that are not in the trash, newest first.
    #[must_use]
    pub fn album_assets(&self, album_id: Uuid) -> &[Uuid] {
        self.album_assets.get(&album_id).map_or(&[], Vec::as_slice)
    }
}

/// Where each of `ids` is.
fn positions(ids: impl IntoIterator<Item = Uuid>) -> HashMap<Uuid, usize> {
    let mut at = HashMap::new();
    for (position, id) in ids.into_iter().enumerate() {
        at.entry(id).or_insert(position);
    }
    at
}

/// A list of photos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// Every photo that is not hidden or in the trash, once, a stack as its primary.
    Timeline,
    /// An album's photos that are not in the trash.
    Album(Uuid),
    /// What a culling pass goes through: the timeline with every member of each stack, because the
    /// pass groups them itself ([`crate::pass::CullingPass`]). A stack is left out when each of its
    /// photos is in the timeline as an entry of another album.
    Pass,
    /// The same of one album.
    AlbumPass(Uuid),
}

/// Part of a view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<'a> {
    /// The photos of this part, in order.
    pub entries: Vec<&'a Entry>,
    /// How many the view has.
    pub total: usize,
}

/// A snapshot of one library.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Catalogue {
    /// Every photo, newest first (ties by id), trashed and hidden ones included.
    entries: Vec<Entry>,
    albums: Vec<AlbumEntry>,
    stacks: Vec<StackEntry>,
    newer: BTreeSet<Uuid>,
    index: Index,
    /// [`View::Pass`], in the order of `entries`.
    pass: Vec<Uuid>,
}

impl std::fmt::Debug for Catalogue {
    // Counts only: a trace of every event would carry the whole library.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Catalogue")
            .field("entries", &self.entries.len())
            .field("albums", &self.albums.len())
            .field("stacks", &self.stacks.len())
            .finish_non_exhaustive()
    }
}

impl Catalogue {
    /// Take a snapshot of `ws`. Reads the sidecars in memory, and the label records of the albums
    /// and stacks on disk. Writes nothing.
    #[tracing::instrument(level = "debug", skip_all)]
    #[must_use]
    pub fn read(ws: &Workspace) -> Self {
        // A file attached to a photo is not one, except in the trash, which lists every file.
        let mut ids = ws.asset_ids();
        ids.retain(|id| ws.photo_of(id).is_none() || ws.is_trashed(id));
        let mut entries: Vec<Entry> = ids.iter().filter_map(|id| entry(ws, id)).collect();
        entries.sort_by(|a, b| {
            b.captured
                .cmp(&a.captured)
                .then_with(|| a.asset_id.cmp(&b.asset_id))
        });
        let labels = |read: Result<BTreeSet<String>, _>| {
            read.map(|labels| labels.into_iter().collect())
                .map_err(|error: capsule_library::lifecycle::LifecycleError| error.to_string())
        };
        // In the library's own order, the album with the newest photo first.
        let albums: Vec<AlbumEntry> = ws
            .albums()
            .into_iter()
            .map(|(album_id, name)| AlbumEntry {
                album_id,
                name,
                labels: labels(ws.album_labels(&album_id)),
            })
            .collect();
        let mut stacks = stacks(&entries);
        let ids: Vec<Uuid> = stacks.iter().map(|stack| stack.stack_id).collect();
        for (stack, read) in stacks.iter_mut().zip(ws.labels_of_stacks(&ids)) {
            stack.labels = labels(read);
        }
        let mut index = Index::new(
            entries.iter().map(Placed::from),
            albums.iter().map(|album| album.album_id),
            stacks.iter().map(|stack| stack.stack_id),
        );
        index.keep_timeline(ws.one_per_photo(index.timeline().iter().copied()));
        let pass = pass_order(ws, &entries, &stacks, &index);
        tracing::debug!(
            entries = entries.len(),
            albums = albums.len(),
            stacks = stacks.len(),
            pass = pass.len(),
            "library catalogue read"
        );
        Self {
            entries,
            albums,
            stacks,
            newer: ws.newer_assets().clone(),
            index,
            pass,
        }
    }

    /// Every photo, newest first, trashed and hidden ones included.
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Every album, in the library's album order.
    #[must_use]
    pub fn albums(&self) -> &[AlbumEntry] {
        &self.albums
    }

    /// Every stack, newest first by its newest member, whichever role that member has.
    #[must_use]
    pub fn stacks(&self) -> &[StackEntry] {
        &self.stacks
    }

    /// The photo with `asset_id`, if the library has it.
    #[must_use]
    pub fn entry(&self, asset_id: Uuid) -> Option<&Entry> {
        self.index.asset_at(asset_id).map(|at| &self.entries[at])
    }

    /// The album with `album_id`, if this device holds its keys.
    #[must_use]
    pub fn album(&self, album_id: Uuid) -> Option<&AlbumEntry> {
        self.index.album_at(album_id).map(|at| &self.albums[at])
    }

    /// The stack with `stack_id`, if a photo is in it.
    #[must_use]
    pub fn stack(&self, stack_id: Uuid) -> Option<&StackEntry> {
        self.index.stack_at(stack_id).map(|at| &self.stacks[at])
    }

    /// The timeline, newest first.
    #[must_use]
    pub fn timeline(&self) -> &[Uuid] {
        self.index.timeline()
    }

    /// Whether a newer version of Capsule wrote `asset_id`, so it is shown and not edited.
    #[must_use]
    pub fn is_newer(&self, asset_id: Uuid) -> bool {
        self.newer.contains(&asset_id)
    }

    /// The assets a newer version wrote, those this one cannot read, which have no entry, included.
    #[must_use]
    pub fn newer(&self) -> &BTreeSet<Uuid> {
        &self.newer
    }

    /// At most `limit` photos of `view`, from the one at `offset` on. An album that is not here is
    /// empty.
    #[must_use]
    pub fn page(&self, view: View, offset: usize, limit: usize) -> Page<'_> {
        let part = |ids: &mut dyn Iterator<Item = &Uuid>| {
            let entries = ids.filter_map(|id| self.entry(*id));
            entries.skip(offset).take(limit).collect()
        };
        match view {
            View::Timeline => Page {
                entries: part(&mut self.timeline().iter()),
                total: self.timeline().len(),
            },
            View::Pass => Page {
                entries: part(&mut self.pass.iter()),
                total: self.pass.len(),
            },
            View::Album(id) => Page {
                entries: part(&mut self.index.album_assets(id).iter()),
                total: self.index.album_assets(id).len(),
            },
            View::AlbumPass(id) => {
                let shown: Vec<&Entry> = self
                    .index
                    .album_assets(id)
                    .iter()
                    .filter_map(|id| self.entry(*id))
                    .filter(|entry| !entry.hidden)
                    .collect();
                Page {
                    total: shown.len(),
                    entries: shown.into_iter().skip(offset).take(limit).collect(),
                }
            }
        }
    }

    /// Take over flags that were written since the snapshot. One of an unknown photo is left out.
    pub fn set_flags(&mut self, flags: &[(Uuid, CullFlag)]) {
        for (asset_id, flag) in flags {
            if let Some(at) = self.index.asset_at(*asset_id) {
                self.entries[at].flag = *flag;
            }
        }
    }
}

/// The entry of `asset_id`, or `None` for one the workspace does not manage.
fn entry(ws: &Workspace, asset_id: &Uuid) -> Option<Entry> {
    let asset = ws.asset(asset_id)?;
    let sidecar = &asset.sidecar;
    let membership = sidecar.stack_membership.get().and_then(Option::as_ref);
    Some(Entry {
        asset_id: *asset_id,
        album_id: asset.album_id,
        captured: sidecar.effective_capture_time().map(|time| time.order()),
        ext: asset.ext.clone(),
        flag: ws.cull_flag(asset_id),
        rating: sidecar.rating.get().copied(),
        hidden: ws.is_hidden(asset_id),
        in_trash: ws.is_trashed(asset_id),
        stack: membership.map(|m| StackPlace {
            stack_id: m.stack_id,
            role: m.role,
            member_index: m.member_index,
        }),
    })
}

/// The stacks of `entries`, in the order their first member appears there, each with its primary
/// moved to the front. Their labels are read later.
fn stacks(entries: &[Entry]) -> Vec<StackEntry> {
    let mut stacks: Vec<StackEntry> = Vec::new();
    let mut stack_at: HashMap<Uuid, usize> = HashMap::new();
    for entry in entries {
        let Some(StackPlace { stack_id, role, .. }) = entry.stack else {
            continue;
        };
        let member = (entry.asset_id, role);
        match stack_at.get(&stack_id).map(|&at| &mut stacks[at]) {
            Some(stack) if role == StackRole::Primary => stack.members.insert(0, member),
            Some(stack) => stack.members.push(member),
            None => {
                stack_at.insert(stack_id, stacks.len());
                stacks.push(StackEntry {
                    stack_id,
                    members: vec![member],
                    labels: Ok(Vec::new()),
                });
            }
        }
    }
    stacks
}

/// The photos of [`View::Pass`]: the timeline's, and the other members of the stacks it shows. A
/// stack whose primary is hidden or in the trash is in no timeline, and its other members are here
/// all the same, because nobody would review them otherwise.
///
/// The timeline may have the photo of a primary as an entry of another album. The stack is then here
/// if a photo of it is nowhere in the timeline, and whole, because a verdict writes its primary too.
fn pass_order(
    ws: &Workspace,
    entries: &[Entry],
    stacks: &[StackEntry],
    index: &Index,
) -> Vec<Uuid> {
    let shown: HashSet<Uuid> = index.timeline().iter().copied().collect();
    let in_view = |id: &Uuid| {
        let entry = index.asset_at(*id).map(|at| &entries[at]);
        entry.is_some_and(|entry| !entry.hidden && !entry.in_trash)
    };
    // The members in view of the stacks whose primary is in the timeline from another album, each
    // with its stack.
    let elsewhere: HashMap<Uuid, Uuid> = stacks
        .iter()
        .filter(|stack| {
            let mut primaries = stack
                .members
                .iter()
                .filter(|(id, role)| *role == StackRole::Primary && in_view(id))
                .peekable();
            primaries.peek().is_some() && !primaries.any(|(id, _)| shown.contains(id))
        })
        .flat_map(|stack| stack.members.iter().map(|(id, _)| (*id, stack.stack_id)))
        .filter(|(id, _)| in_view(id))
        .collect();
    // The timeline comes first, so a member that is kept is a photo that the timeline does not have.
    // The members follow in the order of `entries`, not of the map: of two stacks that share such a
    // photo, every read then has the same one.
    let members = entries
        .iter()
        .map(|entry| entry.asset_id)
        .filter(|id| elsewhere.contains_key(id));
    let candidates = index.timeline().iter().copied().chain(members);
    let whole: HashSet<Uuid> = ws
        .one_per_photo(candidates)
        .into_iter()
        .filter(|id| !shown.contains(id))
        .filter_map(|id| elsewhere.get(&id).copied())
        .collect();
    entries
        .iter()
        .filter(|entry| in_view(&entry.asset_id))
        .filter(|entry| {
            shown.contains(&entry.asset_id)
                || entry.stack.is_some_and(|place| {
                    if elsewhere.contains_key(&entry.asset_id) {
                        whole.contains(&place.stack_id)
                    } else {
                        place.role != StackRole::Primary
                    }
                })
        })
        .map(|entry| entry.asset_id)
        .collect()
}

#[cfg(test)]
mod tests;
