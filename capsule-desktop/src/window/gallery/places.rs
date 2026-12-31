//! The places that the user went away from, and the way back to each: from the rejects and from a
//! search to the list before it, with the filter, the photo and the selection that it had.

use std::collections::HashSet;

use gtk4::prelude::*;
use uuid::Uuid;

use super::Gallery;
use crate::browse::{Choice, Filter};

/// A list as the user left it.
#[derive(Debug)]
pub(super) struct Place {
    choice: Choice,
    heading: (String, &'static str),
    pub(super) filter: Filter,
    /// The current photo, and where it was in case it is gone.
    current: Option<Uuid>,
    at: usize,
    selected: HashSet<Uuid>,
    /// What was searched for, when it was the list of a search.
    search: String,
}

impl Gallery {
    fn here(&self) -> Place {
        let selected = self.selected();
        let browser = self.browser.borrow();
        let id_at = |at: usize| browser.pass().photo(at).map(|photo| photo.asset_id);
        Place {
            choice: browser.choice().clone(),
            heading: self.heading.borrow().clone(),
            filter: browser.filter(),
            current: id_at(browser.at()),
            at: browser.at(),
            selected: selected.into_iter().filter_map(id_at).collect(),
            search: if matches!(browser.choice(), Choice::Found(_)) {
                self.searched.borrow().clone()
            } else {
                String::new()
            },
        }
    }

    /// Keep the way back to this list, because a search shows another. A search after a search goes
    /// back to where the first was made.
    pub(super) fn keep_place(&self) {
        if self.is_review.get() {
            // The rejects may be those of a search, which this one takes the place of.
            let mut places = self.places.borrow_mut();
            let is_search = |place: &Place| matches!(place.choice, Choice::Found(_));
            while places.len() > 1 && places.last().is_some_and(is_search) {
                places.pop();
            }
        } else if !matches!(self.browser.borrow().choice(), Choice::Found(_)) {
            let here = self.here();
            self.places.borrow_mut().push(here);
        }
    }

    /// The filter for the next list. The rejects are a page of their own, and not a filter that goes
    /// along from there.
    pub(super) fn next_filter(&self) -> Filter {
        if self.is_review.replace(false) {
            let places = self.places.borrow();
            places.last().map_or_default(|place| place.filter)
        } else {
            self.browser.borrow().filter()
        }
    }

    /// Show the rejects of this list.
    pub(super) fn show_rejects(&self) {
        let here = self.here();
        tracing::debug!(at = here.at, "the rejects are shown");
        self.places.borrow_mut().push(here);
        self.is_review.set(true);
        self.empty_search();
        let choice = self.browser.borrow().choice().clone();
        self.browser.borrow_mut().choose(choice, Filter::REJECTS);
        self.lists.unselect_all();
        self.show_list(true);
    }

    /// Go back one level: from several photos to one, and from the rejects or a search to the list
    /// before. False where there is none.
    pub(in crate::window) fn back(&self) -> bool {
        if self.selected().len() > 1 {
            let at = self.browser.borrow().at();
            self.select(at, true);
            self.tell_position();
            return true;
        }
        let place = self.places.borrow_mut().pop();
        if let Some(place) = place {
            self.go_back_to(place);
            return true;
        }
        false
    }

    /// Go back from the rejects, whatever is selected there.
    pub(super) fn leave_rejects(&self) {
        let place = self.places.borrow_mut().pop();
        if let Some(place) = place {
            self.go_back_to(place);
        }
    }

    /// Leave the list of a search, if one is shown, because its field was emptied.
    pub(super) fn leave_search(&self) {
        self.forget_search();
        let is_search = matches!(self.browser.borrow().choice(), Choice::Found(_));
        let was_searched = !self.searched.take().is_empty();
        // The rejects of a search were asked for since, and have their own way back.
        if !is_search || !was_searched || self.is_review.get() {
            return;
        }
        let before = self.places.borrow_mut().pop();
        match before {
            Some(place) => self.go_back_to(place),
            None => self.choose_row(0),
        }
    }

    /// Empty the search field without going anywhere.
    pub(super) fn empty_search(&self) {
        self.forget_search();
        // Before the field, which tells of its change a moment later.
        self.searched.take();
        self.search.set_text("");
    }

    fn go_back_to(&self, place: Place) {
        tracing::debug!(at = place.at, "back to the list before");
        self.is_review.set(false);
        self.empty_search();
        if !place.search.is_empty() {
            self.searched.replace(place.search.clone());
            self.search.set_text(&place.search);
        }
        self.heading.replace(place.heading);
        self.filters.show(place.filter);
        let selected = {
            let mut browser = self.browser.borrow_mut();
            browser.choose(place.choice, place.filter);
            let is_there = place
                .current
                .is_some_and(|current| browser.pass_mut().go_to(current));
            if !is_there {
                let last = browser.len().saturating_sub(1);
                browser.go_to(place.at.min(last));
            }
            if place.selected.len() > 1 {
                browser.places_of(&place.selected)
            } else {
                Vec::new()
            }
        };
        match self.row_shown() {
            Some(row) => self.select_row(row),
            None => self.lists.unselect_all(),
        }
        self.show_list(true);
        for at in selected.into_iter().filter_map(|at| u32::try_from(at).ok()) {
            self.selection.select_item(at, false);
        }
    }
}
