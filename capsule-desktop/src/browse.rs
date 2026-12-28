//! What the grid and the single view go through: the photos of an open library, by date, by album or
//! as a search found them, and which of them is the current one.
//!
//! [`Shelves`] is read once, on the library's thread. [`Browser`] is a value: a step, a choice or a
//! jump costs no look at the disk, and none but a new choice depends on the size of the library.

use std::collections::HashMap;
use std::sync::Arc;

use capsule_app::catalogue::Catalogue;
use capsule_core::import::VIDEO_EXTS;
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
    /// The day it was taken, by the clock that recorded it. `None` where nobody knows.
    pub day: Option<Date>,
    /// Whether it is a video, by its name.
    pub is_video: bool,
}

/// A month with photos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Month {
    /// Its first day, or `None` for the photos without a date.
    pub first: Option<Date>,
    /// How many photos of the timeline are in it.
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

impl Album {
    /// How many photos are in it.
    #[must_use]
    pub fn len(&self) -> usize {
        self.photos.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.photos.is_empty()
    }
}

/// The photos of a library, and the lists they are in.
#[derive(Default, PartialEq, Eq)]
pub struct Shelves {
    photos: Vec<Photo>,
    at: HashMap<Uuid, u32>,
    timeline: Vec<u32>,
    months: Vec<Month>,
    albums: Vec<Album>,
}

impl std::fmt::Debug for Shelves {
    // Counts only: a trace of a window would carry the whole library.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shelves")
            .field("photos", &self.photos.len())
            .field("timeline", &self.timeline.len())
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
                let taken = asset.sidecar.effective_capture_time()?;
                day_of(taken.local_seconds())
            }),
            is_video: is_video(&entry.ext),
        });
        let albums = catalogue.albums().iter().map(|album| {
            let of = capsule_app::catalogue::View::Album(album.album_id);
            let ids = catalogue.page(of, 0, usize::MAX).entries;
            let ids = ids.into_iter().map(|entry| entry.asset_id).collect();
            (album.album_id, album.name.clone(), ids)
        });
        let shelves = Self::new(photos.collect(), catalogue.timeline(), albums);
        tracing::debug!(?shelves, months = shelves.months.len(), "library read");
        shelves
    }

    /// The lists over `photos`, newest first. An id that is not among them is left out.
    pub fn new(
        photos: Vec<Photo>,
        timeline: &[Uuid],
        albums: impl IntoIterator<Item = (Uuid, String, Vec<Uuid>)>,
    ) -> Self {
        let at: HashMap<Uuid, u32> = (0..).zip(&photos).map(|(at, p)| (p.id, at)).collect();
        let places = |ids: &[Uuid]| -> Vec<u32> {
            ids.iter().filter_map(|id| at.get(id).copied()).collect()
        };
        let timeline = places(timeline);
        let albums = albums.into_iter().map(|(id, name, ids)| Album {
            id,
            name,
            photos: places(&ids),
        });
        let albums = albums.collect();
        let mut counts: HashMap<Option<Date>, usize> = HashMap::new();
        for at in &timeline {
            *counts.entry(month_of(&photos[*at as usize])).or_default() += 1;
        }
        let mut months: Vec<Month> = counts
            .into_iter()
            .map(|(first, photos)| Month { first, photos })
            .collect();
        // The newest first, and those without a date last.
        months.sort_by_key(|month| std::cmp::Reverse(month.first));
        Self {
            photos,
            at,
            timeline,
            months,
            albums,
        }
    }

    /// How many photos and videos the timeline has.
    #[must_use]
    pub fn len(&self) -> usize {
        self.timeline.len()
    }

    /// Whether the timeline is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.timeline.is_empty()
    }

    /// The months of the timeline, newest first.
    #[must_use]
    pub fn months(&self) -> &[Month] {
        &self.months
    }

    /// The albums, in the library's order.
    #[must_use]
    pub fn albums(&self) -> &[Album] {
        &self.albums
    }

    fn list(&self, choice: &Choice) -> Vec<u32> {
        match choice {
            Choice::Everything => self.timeline.clone(),
            Choice::Month(first) => {
                let shown = self.timeline.iter().copied();
                shown
                    .filter(|at| month_of(&self.photos[*at as usize]) == *first)
                    .collect()
            }
            Choice::Album(id) => {
                let album = self.albums.iter().find(|album| album.id == *id);
                album.map_or_default(|album| album.photos.clone())
            }
            Choice::Found(ids) => {
                let mut found: Vec<u32> = ids
                    .iter()
                    .filter_map(|id| self.at.get(id).copied())
                    .collect();
                found.sort_unstable();
                found.dedup();
                found
            }
        }
    }
}

fn month_of(photo: &Photo) -> Option<Date> {
    photo.day.map(Date::first_of_month)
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
    /// The timeline.
    #[default]
    Everything,
    /// Those of the timeline that were taken in the month that starts on this day, or that have no
    /// date.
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

/// The photos that were chosen, and the current one.
#[derive(Debug, Clone)]
pub struct Browser {
    shelves: Arc<Shelves>,
    list: Vec<u32>,
    at: usize,
    /// Where the last step went, which is where the next one likely goes.
    heading: Step,
}

impl Browser {
    /// The timeline of `shelves`, from its newest photo on.
    #[must_use]
    pub fn new(shelves: Arc<Shelves>) -> Self {
        let list = shelves.list(&Choice::Everything);
        Self {
            shelves,
            list,
            at: 0,
            heading: Step::Next,
        }
    }

    /// The library.
    #[must_use]
    pub fn shelves(&self) -> &Shelves {
        &self.shelves
    }

    /// Go through the photos of `choice`. The current photo stays the current one if it is among
    /// them, and otherwise it is the first.
    pub fn choose(&mut self, choice: &Choice) {
        let current = self.list.get(self.at).copied();
        self.list = self.shelves.list(choice);
        // Every list is in the order of the library.
        let kept = current.and_then(|current| self.list.binary_search(&current).ok());
        self.at = kept.unwrap_or(0);
        self.heading = Step::Next;
        tracing::debug!(photos = self.list.len(), at = self.at, "a list was chosen");
    }

    /// How many photos the list has.
    #[must_use]
    pub fn len(&self) -> usize {
        self.list.len()
    }

    /// Whether the list has no photo.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The photo at `at` in the list.
    #[must_use]
    pub fn photo(&self, at: usize) -> Option<&Photo> {
        let place = *self.list.get(at)?;
        self.shelves.photos.get(place as usize)
    }

    /// Where the current photo is in the list.
    #[must_use]
    pub fn at(&self) -> usize {
        self.at
    }

    /// The current photo, unless the list is empty.
    #[must_use]
    pub fn current(&self) -> Option<&Photo> {
        self.photo(self.at)
    }

    /// Make the photo at `at` the current one. False when there is none.
    pub fn go_to(&mut self, at: usize) -> bool {
        let is_there = at < self.list.len();
        if is_there {
            self.at = at;
        }
        is_there
    }

    /// Whether there is a photo that way.
    #[must_use]
    pub fn can(&self, step: Step) -> bool {
        self.beyond(step, 1).is_some()
    }

    /// Go to the photo that way. False at the end of the list.
    pub fn step(&mut self, step: Step) -> bool {
        self.heading = step;
        let next = self.beyond(step, 1);
        self.at = next.unwrap_or(self.at);
        next.is_some()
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
            .filter_map(|at| self.photo(at))
            .map(|photo| photo.id)
            .collect()
    }

    fn beyond(&self, step: Step, by: usize) -> Option<usize> {
        let at = match step {
            Step::Next => self.at.checked_add(by)?,
            Step::Previous => self.at.checked_sub(by)?,
        };
        (at < self.list.len()).then_some(at)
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
