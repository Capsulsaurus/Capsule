//! What the grid and the single view go through: the photos of an open library, by date, by album or
//! as a search found them, less what the filter leaves out, and which of them is the current one.
//!
//! [`Shelves`] is read once, on the library's thread. [`Browser`] is a value, and holds the culling
//! pass over the list that is shown: a step or a verdict costs no look at the disk, and none but
//! another list, an open stack or an undo depends on the size of the library.
//!
//! A stack is one place in a list. It is listed whole when one of its photos is what the list is of,
//! because a flag given there is given to all of it. The rejects alone are listed photo by photo:
//! that list is looked through to see exactly what goes to the trash.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::RangeInclusive;

use capsule_app::catalogue::{Catalogue, StackPlace, View};
use capsule_app::pass::{self, CullingPass, Give, Grade, Undo, Verdict};
use capsule_core::import::VIDEO_EXTS;
use capsule_core::sidecar::{CullFlag, StackRole};
use capsule_library::lifecycle::{Places, SearchScope, Workspace};
use capsule_library::places::Languages;
use jiff::Timestamp;
use jiff::civil::Date;
use uuid::Uuid;

/// A photo or a video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Photo {
    /// The asset.
    pub id: Uuid,
    /// The day it was taken, by the clock that recorded it. `None` where nobody knows, also when its
    /// file or the import has a date: that says nothing of the photo.
    pub day: Option<Date>,
    /// Whether it is a video, by its name.
    pub is_video: bool,
    /// The flag and the stars it had when the library was read. The pass knows those of now.
    pub grade: Grade,
    /// Its stack.
    pub stack: Option<StackPlace>,
}

/// A photo, and where it is listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shelved {
    photo: Photo,
    /// The month it is listed in: that of the cover of its stack, so that a stack is in one month.
    month: Option<Date>,
    /// Whether any list has it. One that is hidden or in the trash is in none.
    is_listed: bool,
}

/// A month with photos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Month {
    /// Its first day, or `None` for the photos without a date.
    pub first: Option<Date>,
    /// How many photos are in it, a stack as one.
    pub photos: usize,
}

/// An album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Album {
    /// The album.
    pub id: Uuid,
    /// Its name.
    pub name: String,
    /// Its photos, newest first, as positions in the library.
    photos: Vec<u32>,
}

/// Which photos of a list are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Filter {
    /// Those with this flag.
    pub flag: Option<CullFlag>,
    /// Those with at least this many stars.
    pub stars: u8,
    /// Those of this kind.
    pub kind: Option<Kind>,
}

/// What a file shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A photo.
    Photo,
    /// A video.
    Video,
}

impl Filter {
    /// The rejects, to be looked through before they go to the trash.
    pub const REJECTS: Self = Self {
        flag: Some(CullFlag::Reject),
        stars: 0,
        kind: None,
    };

    /// Whether it shows the rejects, each on its own.
    #[must_use]
    pub fn is_of_rejects(&self) -> bool {
        self.flag == Some(CullFlag::Reject)
    }

    fn takes(&self, photo: &Photo, grade: Grade) -> bool {
        self.flag.is_none_or(|flag| grade.flag == flag)
            && grade.stars >= self.stars
            && self
                .kind
                .is_none_or(|kind| (kind == Kind::Video) == photo.is_video)
    }
}

/// The photos of a library, and the lists they are in.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Shelves {
    photos: Vec<Shelved>,
    at: HashMap<Uuid, u32>,
    /// What a culling pass over the library goes through, newest first.
    pass: Vec<u32>,
    albums: Vec<Album>,
}

impl std::fmt::Debug for Shelves {
    // Counts only: a trace of a window would carry the whole library.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shelves")
            .field("photos", &self.photos.len())
            .field("pass", &self.pass.len())
            .field("albums", &self.albums.len())
            .finish_non_exhaustive()
    }
}

impl Shelves {
    /// The lists of the open library, as `capsule-app` orders them. Writes nothing.
    #[tracing::instrument(level = "debug", skip_all)]
    #[must_use]
    pub fn read(ws: &Workspace) -> Self {
        let catalogue = Catalogue::read(ws);
        let photos = catalogue.entries().iter().map(|entry| Photo {
            id: entry.asset_id,
            day: ws.asset(&entry.asset_id).and_then(|asset| {
                if asset.sidecar.stand_in_date().is_some() {
                    return None;
                }
                let taken = asset.sidecar.effective_capture_time()?;
                day_of(taken.local_seconds())
            }),
            is_video: is_video(&entry.ext),
            grade: pass::Photo::from(entry).grade,
            stack: entry.stack,
        });
        let ids = |view| -> Vec<Uuid> {
            let entries = catalogue.page(view, 0, usize::MAX).entries;
            entries.into_iter().map(|entry| entry.asset_id).collect()
        };
        let albums = catalogue.albums().iter().map(|album| {
            let of = ids(View::AlbumPass(album.album_id));
            (album.album_id, album.name.clone(), of)
        });
        let shelves = Self::new(photos.collect(), &ids(View::Pass), albums);
        tracing::debug!(?shelves, "library read");
        shelves
    }

    /// The lists over `photos`, newest first: those of `pass`, and the albums. An id that is not among
    /// the photos is left out. Those without a date are at the end of each list.
    pub fn new(
        photos: Vec<Photo>,
        pass: &[Uuid],
        albums: impl IntoIterator<Item = (Uuid, String, Vec<Uuid>)>,
    ) -> Self {
        let at: HashMap<Uuid, u32> = (0..).zip(&photos).map(|(at, p)| (p.id, at)).collect();
        let places = |ids: &[Uuid]| -> Vec<u32> {
            ids.iter().filter_map(|id| at.get(id).copied()).collect()
        };
        let mut pass = places(pass);
        let albums = albums.into_iter().map(|(id, name, ids)| Album {
            id,
            name,
            photos: places(&ids),
        });
        let mut albums: Vec<Album> = albums.collect();
        let mut photos: Vec<Shelved> = photos
            .into_iter()
            .map(|photo| Shelved {
                photo,
                month: photo.day.map(Date::first_of_month),
                is_listed: false,
            })
            .collect();
        for at in pass.iter().chain(albums.iter().flat_map(|a| &a.photos)) {
            photos[*at as usize].is_listed = true;
        }
        let covers = covers(&photos);
        for shelved in &mut photos {
            let stack = shelved.photo.stack.map(|place| place.stack_id);
            if let Some(month) = stack.and_then(|id| covers.get(&id)) {
                shelved.month = *month;
            }
        }
        // Sorted and not made again, so that the others and each stack keep their order.
        let undated_last = |list: &mut Vec<u32>| {
            list.sort_by_key(|at| photos[*at as usize].month.is_none());
        };
        undated_last(&mut pass);
        for album in &mut albums {
            undated_last(&mut album.photos);
        }
        Self {
            photos,
            at,
            pass,
            albums,
        }
    }

    /// How many photos and videos there are, a stack as one.
    #[must_use]
    pub fn len(&self) -> usize {
        self.count(&Choice::Everything)
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.listed(&Choice::Everything).next().is_none()
    }

    /// How many places the list of `choice` has without a filter.
    #[must_use]
    pub fn count(&self, choice: &Choice) -> usize {
        let mut stacks = HashSet::new();
        self.listed(choice)
            .filter(|shelved| is_first(&mut stacks, &shelved.photo))
            .count()
    }

    /// The months, newest first, and the photos without a date last.
    #[must_use]
    pub fn months(&self) -> Vec<Month> {
        let mut counts: BTreeMap<Option<Date>, usize> = BTreeMap::new();
        let mut stacks = HashSet::new();
        for shelved in self.listed(&Choice::Everything) {
            if is_first(&mut stacks, &shelved.photo) {
                *counts.entry(shelved.month).or_default() += 1;
            }
        }
        let months = counts.into_iter().rev();
        months
            .map(|(first, photos)| Month { first, photos })
            .collect()
    }

    /// The albums, in the library's order.
    #[must_use]
    pub fn albums(&self) -> &[Album] {
        &self.albums
    }

    fn photo(&self, id: Uuid) -> Option<&Photo> {
        let at = *self.at.get(&id)?;
        self.photos.get(at as usize).map(|shelved| &shelved.photo)
    }

    /// The album that lists the photo.
    fn album_of(&self, id: Uuid) -> Option<Uuid> {
        let at = self.at.get(&id)?;
        let mut albums = self.albums.iter();
        let album = albums.find(|album| album.photos.contains(at))?;
        Some(album.id)
    }

    /// Take `ids` out of every list: they went to the trash.
    fn remove(&mut self, ids: &[Uuid]) {
        for id in ids {
            if let Some(at) = self.at.get(id) {
                self.photos[*at as usize].is_listed = false;
            }
        }
    }

    /// The photos of `choice`, newest first. For a search, all that it may have found.
    fn listed(&self, choice: &Choice) -> impl Iterator<Item = &Shelved> {
        // A search may find the entry of another album than the one the pass goes through.
        let everything = matches!(choice, Choice::Found(_));
        let places: &[u32] = match choice {
            Choice::Everything | Choice::Month(_) => &self.pass,
            Choice::Album(id) => {
                let album = self.albums.iter().find(|album| album.id == *id);
                album.map_or(&[], |album| &album.photos)
            }
            Choice::Found(_) => &[],
        };
        let month = match choice {
            Choice::Month(first) => Some(*first),
            _ => None,
        };
        let places = places.iter().map(|at| &self.photos[*at as usize]);
        let all = [true, false].into_iter().flat_map(move |is_dated| {
            let all = self.photos.iter().filter(move |_| everything);
            all.filter(move |shelved| shelved.month.is_some() == is_dated)
        });
        places.chain(all).filter(move |shelved| {
            shelved.is_listed && month.is_none_or(|month| shelved.month == month)
        })
    }

    /// What a pass over `choice` goes through under `filter`, given what `grade` says that a photo has
    /// now.
    fn list(
        &self,
        choice: &Choice,
        filter: Filter,
        grade: impl Fn(&Photo) -> Grade,
    ) -> Vec<pass::Photo> {
        let found: Option<HashSet<Uuid>> = match choice {
            Choice::Found(ids) => Some(ids.iter().copied().collect()),
            _ => None,
        };
        let takes = |photo: &Photo| {
            found.as_ref().is_none_or(|found| found.contains(&photo.id))
                && filter.takes(photo, grade(photo))
        };
        let photos: Vec<&Photo> = self.listed(choice).map(|shelved| &shelved.photo).collect();
        let is_apart = filter.is_of_rejects();
        let whole: HashSet<Uuid> = photos
            .iter()
            .filter(|photo| !is_apart && photo.stack.is_some() && takes(photo))
            .filter_map(|photo| photo.stack.map(|place| place.stack_id))
            .collect();
        let is_whole = |photo: &Photo| {
            let stack = photo.stack.map(|place| place.stack_id);
            stack.is_some_and(|id| whole.contains(&id))
        };
        photos
            .into_iter()
            .filter(|photo| is_whole(photo) || takes(photo))
            .map(|photo| pass::Photo {
                asset_id: photo.id,
                grade: photo.grade,
                stack: photo.stack.filter(|_| !is_apart),
            })
            .collect()
    }
}

/// Whether `photo` is the first of its stack to be asked about, or in none.
fn is_first(stacks: &mut HashSet<Uuid>, photo: &Photo) -> bool {
    photo
        .stack
        .is_none_or(|place| stacks.insert(place.stack_id))
}

/// The month of the photo that stands for each stack, by the order that the pass has.
fn covers(photos: &[Shelved]) -> HashMap<Uuid, Option<Date>> {
    let mut covers: HashMap<Uuid, ((bool, u32), Option<Date>)> = HashMap::new();
    for Shelved { photo, month, .. } in photos.iter().filter(|shelved| shelved.is_listed) {
        let Some(place) = photo.stack else { continue };
        let order = (
            place.role != StackRole::Primary,
            place.member_index.unwrap_or(u32::MAX),
        );
        let cover = covers.entry(place.stack_id).or_insert((order, *month));
        if order < cover.0 {
            *cover = (order, *month);
        }
    }
    let months = covers.into_iter();
    months.map(|(id, (_, month))| (id, month)).collect()
}

fn day_of(seconds: i64) -> Option<Date> {
    let shown = Timestamp::from_second(seconds).ok()?;
    Some(jiff::tz::Offset::UTC.to_datetime(shown).date())
}

/// Whether a file with this extension is a video.
#[must_use]
pub fn is_video(ext: &str) -> bool {
    VIDEO_EXTS.contains(&ext) || matches!(ext, "webm" | "qt")
}

/// Which photos to go through.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Choice {
    /// All of them.
    #[default]
    Everything,
    /// Those that were taken in the month that starts on this day, or that have no date. A stack is in
    /// the month of its cover.
    Month(Option<Date>),
    /// An album.
    Album(Uuid),
    /// What a search found. They are listed by date, like the others.
    Found(Vec<Uuid>),
}

/// A direction to go in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// To the next photo, an older one.
    Next,
    /// Back.
    Previous,
}

/// How many photos are made ready before the user reaches them.
const AHEAD: usize = 3;

/// The pass over the photos that were chosen, and how it is gone through.
#[derive(Debug, Clone)]
pub struct Browser {
    shelves: Shelves,
    pass: CullingPass,
    choice: Choice,
    filter: Filter,
    /// Where the last step went, which is where the next one likely goes.
    heading: Step,
}

impl Browser {
    /// Every photo of `shelves`, from the newest on.
    #[must_use]
    pub fn new(shelves: Shelves) -> Self {
        let mut browser = Self {
            shelves,
            pass: CullingPass::default(),
            choice: Choice::Everything,
            filter: Filter::default(),
            heading: Step::Next,
        };
        browser.choose(Choice::Everything, Filter::default());
        browser
    }

    /// The library.
    #[must_use]
    pub fn shelves(&self) -> &Shelves {
        &self.shelves
    }

    /// The pass: what is flagged, and what of it is saved.
    #[must_use]
    pub fn pass(&self) -> &CullingPass {
        &self.pass
    }

    /// The pass, to tell it what became of a write, or to open and close a stack.
    pub fn pass_mut(&mut self) -> &mut CullingPass {
        &mut self.pass
    }

    /// What is gone through.
    #[must_use]
    pub fn choice(&self) -> &Choice {
        &self.choice
    }

    /// Which of it is shown.
    #[must_use]
    pub fn filter(&self) -> Filter {
        self.filter
    }

    /// Go through the photos of `choice` that `filter` shows. The current photo stays the current one
    /// if it is among them, and otherwise it is the first.
    ///
    /// A photo is in the list by what it had now. One that is flagged later stays until a list is
    /// chosen again, so nothing moves under the user.
    pub fn choose(&mut self, choice: Choice, filter: Filter) {
        let pass = &self.pass;
        let now = |photo: &Photo| pass.grade_of(photo.id).unwrap_or(photo.grade);
        let list = self.shelves.list(&choice, filter, now);
        self.pass.relist(list);
        self.heading = Step::Next;
        tracing::debug!(
            places = self.len(),
            at = self.at(),
            ?filter,
            "a list was chosen"
        );
        (self.choice, self.filter) = (choice, filter);
    }

    /// The library was read again, after an import. The list, the current photo and what was decided
    /// stay, and what is new is in its place in the list.
    pub fn take_in(&mut self, shelves: Shelves) {
        self.shelves = shelves;
        self.choose(self.choice.clone(), self.filter);
    }

    /// How many places the list has.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pass.steps().len()
    }

    /// Whether the list has no photo.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pass.is_empty()
    }

    /// The photo at `at` in the list, which for a stack is its cover.
    #[must_use]
    pub fn photo(&self, at: usize) -> Option<&Photo> {
        self.shelves.photo(self.pass.photo(at)?.asset_id)
    }

    /// Where the current photo is in the list.
    #[must_use]
    pub fn at(&self) -> usize {
        self.pass.index()
    }

    /// The current photo, unless the list is empty.
    #[must_use]
    pub fn current(&self) -> Option<&Photo> {
        self.photo(self.at())
    }

    /// Make the photo at `at` the current one. False when there is none.
    pub fn go_to(&mut self, at: usize) -> bool {
        self.pass.go_to_step(at)
    }

    /// Where each of `photos` is in the list, in its order. Those that are not there are left out.
    #[must_use]
    pub fn places_of(&self, photos: &HashSet<Uuid>) -> Vec<usize> {
        let is_one = |at: &usize| {
            let photo = self.pass.photo(*at);
            photo.is_some_and(|photo| photos.contains(&photo.asset_id))
        };
        (0..self.len()).filter(is_one).collect()
    }

    /// How many photos the stack of the current photo has, or 0 when it is in none.
    #[must_use]
    pub fn versions(&self) -> usize {
        let step = self.pass.current();
        let group = step.map(|step| &self.pass.groups()[step.group]);
        group
            .filter(|group| group.is_stack())
            .map_or(0, |group| group.members.len())
    }

    /// Whether there is a photo that way.
    #[must_use]
    pub fn can(&self, step: Step) -> bool {
        self.beyond(step, 1).is_some()
    }

    /// Go to the photo that way. False at the end of the list.
    pub fn step(&mut self, step: Step) -> bool {
        self.heading = step;
        match step {
            Step::Next => self.pass.go_next(),
            Step::Previous => self.pass.go_previous(),
        }
    }

    /// Give the photos at `places` a flag or stars, and go on. Returns what to write.
    #[must_use = "the verdict is only shown until it is written"]
    pub fn give(&mut self, places: &[usize], give: Give) -> Option<Verdict> {
        self.heading = Step::Next;
        self.pass.verdict_on(places, give)
    }

    /// Take back the newest decision and return to its photo: in this list, in that of every photo
    /// when this one does not have it, or else in its album. Returns what to write.
    #[must_use = "the undo is only shown until it is written"]
    pub fn undo(&mut self) -> Option<Undo> {
        let undo = self.pass.undo()?;
        if !self.pass.go_to(undo.at) {
            self.choose(Choice::Everything, Filter::default());
            // Of a photo that is in several albums, that list has the entry of one.
            if !self.pass.go_to(undo.at)
                && let Some(album) = self.shelves.album_of(undo.at)
            {
                self.choose(Choice::Album(album), Filter::default());
                self.pass.go_to(undo.at);
            }
        }
        Some(undo)
    }

    /// The photos at `places` of the list, for an edit folder. Of a closed stack they are those that
    /// the list is of: the picks of a burst where the picks are shown, and else all of it.
    #[must_use]
    pub fn chosen(&self, places: &[usize]) -> Vec<Uuid> {
        let is_of_list = self.is_of_list();
        let mut chosen = Vec::new();
        for at in places {
            let members = self.members(*at);
            let fits: Vec<Uuid> = members.iter().copied().filter(&is_of_list).collect();
            // Chosen by hand, so what was decided since the list was made keeps none back.
            chosen.extend(if fits.is_empty() { members } else { fits });
        }
        chosen
    }

    /// Every photo that the list is of, by what it has now. Not all of a stack is that, as in the
    /// same search with the CLI.
    #[must_use]
    pub fn all_chosen(&self) -> Vec<Uuid> {
        let all = (0..self.len()).flat_map(|at| self.members(at));
        all.filter(self.is_of_list()).collect()
    }

    /// The photo at `at`, or all of the closed stack there.
    fn members(&self, at: usize) -> Vec<Uuid> {
        let Some(step) = self.pass.steps().get(at) else {
            return Vec::new();
        };
        let members = &self.pass.groups()[step.group].members;
        let members = step.member.map_or(&members[..], |at| &members[at..=at]);
        members.iter().map(|member| member.asset_id).collect()
    }

    /// Tells the photos that the list is of from those it has for their stack alone.
    fn is_of_list(&self) -> impl Fn(&Uuid) -> bool {
        let found: Option<HashSet<Uuid>> = match &self.choice {
            Choice::Found(ids) => Some(ids.iter().copied().collect()),
            _ => None,
        };
        move |id| {
            found.as_ref().is_none_or(|found| found.contains(id))
                && self.shelves.photo(*id).is_some_and(|photo| {
                    let grade = self.pass.grade_of(*id).unwrap_or(photo.grade);
                    self.filter.takes(photo, grade)
                })
        }
    }

    /// Photos went to the trash.
    pub fn remove(&mut self, ids: &[Uuid]) {
        self.shelves.remove(ids);
        self.pass.remove(ids);
    }

    /// The photos to make ready, the likeliest first: those the user is heading for, then the one
    /// just left.
    #[must_use]
    pub fn ahead(&self) -> Vec<Uuid> {
        let back = match self.heading {
            Step::Next => Step::Previous,
            Step::Previous => Step::Next,
        };
        let onward = (1..=AHEAD).filter_map(|by| self.beyond(self.heading, by));
        onward
            .chain(self.beyond(back, 1))
            .filter_map(|at| self.pass.photo(at))
            .map(|photo| photo.asset_id)
            .collect()
    }

    /// The photos past those at `shown`, as many again, the nearest first: after them where
    /// `is_down`, and before them otherwise.
    #[must_use]
    pub fn past(&self, shown: RangeInclusive<usize>, is_down: bool) -> Vec<Uuid> {
        let (first, last) = shown.into_inner();
        let count = (last + 1).saturating_sub(first);
        let id = |at| self.photo(at).map(|photo| photo.id);
        if is_down {
            let after = last + 1..(last + 1 + count).min(self.len());
            after.filter_map(id).collect()
        } else {
            let before = first.saturating_sub(count)..first.min(self.len());
            before.rev().filter_map(id).collect()
        }
    }

    fn beyond(&self, step: Step, by: usize) -> Option<usize> {
        let at = match step {
            Step::Next => self.at().checked_add(by)?,
            Step::Previous => self.at().checked_sub(by)?,
        };
        (at < self.len()).then_some(at)
    }
}

/// What a search found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The photos, the best match first.
    pub ids: Vec<Uuid>,
    /// Whether it stopped early, so that more may match.
    pub more: bool,
}

/// Search the library as `capsule search` does, but for one thing: a word is the name of a place only
/// where the library has named its photos' places already, because the app opens no place data.
///
/// # Errors
///
/// Why the index cannot be read, in English.
pub fn search(ws: &Workspace, text: &str) -> Result<Found, String> {
    let languages = Languages::new::<&str>([]).map_err(|error| error.to_string())?;
    let places = Places {
        finder: &(),
        languages: &languages,
    };
    let results = ws
        .search(text, SearchScope::Library, places)
        .map_err(|error| error.to_string())?;
    Ok(Found {
        ids: results.hits.iter().map(|hit| hit.id).collect(),
        more: results.more,
    })
}

#[cfg(test)]
mod tests;
