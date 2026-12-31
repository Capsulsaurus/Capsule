//! Searching a workspace (SSoT: design/search).
//!
//! A query compiles to a predicate, the index narrows the library to the assets that may match,
//! and the core's own evaluation decides. Nothing leaves the device, and no query, name or place
//! is ever logged.

mod suggest;

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};

use capsule_core::domain::{GeoBox, Wgs84Location};
use capsule_core::search::compile::{NameKind, Names, Resolution, compile};
use capsule_core::search::{Compiled, Query, fold};
use capsule_core::sidecar::predicate::{
    AssetContext, SetMatch, Term, TextMatch, TimeMatch, camera_names, lens_names,
};
use capsule_core::sidecar::{AlbumDocV1, GpsTerm, LabelContext, Predicate, StackDocV1};
use serde::Serialize;
use uuid::Uuid;

use self::suggest::{NameMap, REBUILD_AFTER, map_path};
use super::album::{album_doc_path, stack_doc_path};
use super::locate::LocationQuery;
use super::{AssetState, LifecycleError, Result, Workspace, asset_is_deleted};
use crate::db::search::{NameRow, SearchRow, View};
use crate::library::{GatedView, ViewGuard};
use crate::places::{Languages, PlaceFinder};

/// The most places one word stands for.
const PLACES_PER_WORD: usize = 8;
/// The most albums one word stands for: the members a set operand takes.
const ALBUMS_PER_WORD: usize = capsule_core::sidecar::predicate::MAX_SET_MEMBERS;

/// Which assets a search looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchScope {
    /// Those in the library's default views.
    #[default]
    Library,
    /// Those in one gated view, which its guard proves was opened.
    Gated(ViewGuard),
}

impl SearchScope {
    fn view(self) -> View {
        match self {
            Self::Library => View::Visible,
            Self::Gated(guard) => match guard.view() {
                GatedView::Hidden => View::Hidden,
                GatedView::RecentlyDeleted => View::Trash,
            },
        }
    }
}

/// Where place names come from while a query compiles.
#[derive(Clone, Copy)]
pub struct Places<'a> {
    /// Finds a place by name.
    pub finder: &'a dyn PlaceFinder,
    /// The languages names are given in.
    pub languages: &'a Languages,
}

/// How well an asset's best word matched, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchClass {
    /// A name is the word.
    Exact,
    /// A name starts with it.
    Prefix,
    /// A name or place contains it.
    Substring,
    /// The caption contains it.
    Caption,
    /// The closest name was taken for it.
    Fuzzy,
}

/// A name that a search or a suggestion found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NameHit {
    /// What it names.
    pub kind: NameKind,
    /// The name, as written.
    pub name: String,
    /// How many assets of the view carry it.
    pub assets: u64,
}

/// One asset a search found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    /// The asset.
    pub id: Uuid,
    /// How it matched the free text; `None` when the query has none.
    pub matched: Option<MatchClass>,
}

/// What a search found.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchResults {
    /// The query as read.
    pub query: Query,
    /// The query as run.
    pub compiled: Compiled,
    /// The names that contain a word of the free text.
    pub names: Vec<NameHit>,
    /// The assets, best first.
    pub hits: Vec<SearchHit>,
    /// Whether a scan stopped early, so that more may match.
    pub more: bool,
}

/// Names to complete a word with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Suggestions {
    /// The names, best first.
    pub names: Vec<NameHit>,
    /// Whether every name was considered.
    pub complete: bool,
}

fn sql(error: rusqlite::Error) -> LifecycleError {
    LifecycleError::Db(error.to_string())
}

/// The album and stack records label terms read, each verified once.
#[derive(Default)]
pub(super) struct Records {
    albums: HashMap<Uuid, Option<AlbumDocV1>>,
    stacks: HashMap<Uuid, Option<StackDocV1>>,
}

impl Records {
    fn context<'a>(&'a mut self, ws: &Workspace, asset: &'a AssetState) -> AssetContext<'a> {
        let stack = asset
            .sidecar
            .stack_membership
            .get()
            .and_then(Option::as_ref)
            .map(|membership| membership.stack_id);
        // An album or stack with no record has no label, and reading one that is absent would
        // sign a new one.
        let album = self.albums.entry(asset.album_id).or_insert_with(|| {
            let kept = album_doc_path(&ws.root, &asset.album_id).exists();
            kept.then(|| ws.album_doc(&asset.album_id).ok()).flatten()
        });
        let stack = stack.and_then(|id| {
            self.stacks
                .entry(id)
                .or_insert_with(|| {
                    let kept = stack_doc_path(&ws.root, &id).exists();
                    kept.then(|| ws.stack_doc(id).ok()).flatten()
                })
                .as_ref()
        });
        AssetContext {
            labels: LabelContext {
                sidecar: &asset.sidecar,
                stack,
                album: album.as_ref(),
            },
            album_id: asset.album_id,
            gated: false,
        }
    }
}

fn view_of(ws: &Workspace, asset: &AssetState) -> View {
    if asset_is_deleted(asset) {
        View::Trash
    } else if ws.is_hidden(&asset.asset_id) {
        View::Hidden
    } else {
        View::Visible
    }
}

impl Workspace {
    /// Find what `text` asks for. A search of the library is remembered; one of a gated view
    /// never is.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Db`] when the index cannot be read.
    #[tracing::instrument(level = "debug", skip_all, fields(scope = ?scope))]
    pub fn search(
        &self,
        text: &str,
        scope: SearchScope,
        places: Places<'_>,
    ) -> Result<SearchResults> {
        let started = std::time::Instant::now();
        let query = Query::parse(text);
        let index = IndexNames::new(self, scope.view(), places);
        let compiled = compile(&query, &index, scope != SearchScope::Library);
        let mut classes: HashMap<Uuid, MatchClass> = HashMap::new();
        let mut names: Vec<NameHit> = Vec::new();
        for word in &compiled.words {
            let read = word.read_as.as_deref().unwrap_or(&word.text);
            let found = index.lookup(read);
            for (id, class) in found.classes {
                let class = word.read_as.as_ref().map_or(class, |_| MatchClass::Fuzzy);
                classes
                    .entry(id)
                    .and_modify(|best| *best = class.min(*best))
                    .or_insert(class);
            }
            names.extend(found.names.iter().map(hit));
        }
        names.sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));
        names.dedup();

        let mut hits = self.run(&compiled.predicate, scope, &index, |id| {
            // A place matches by where it is, which may take in a photo the cache has not named.
            let class = classes.get(&id).copied().unwrap_or(MatchClass::Substring);
            (!compiled.words.is_empty()).then_some(class)
        })?;
        self.keep_one_per_photo(&mut hits);
        let more = index.gave_up.get();
        index.check()?;
        if scope == SearchScope::Library && query.expr.is_some() {
            self.library
                .db
                .remember_search(&query.to_string())
                .map_err(sql)?;
        }
        tracing::debug!(
            hits = hits.len(),
            more,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "search finished"
        );
        Ok(SearchResults {
            query,
            compiled,
            names,
            hits,
            more,
        })
    }

    /// How `text` is read and what would run, without running it.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Db`] when the index cannot be read.
    pub fn explain_search(
        &self,
        text: &str,
        scope: SearchScope,
        places: Places<'_>,
    ) -> Result<(Query, Compiled)> {
        let query = Query::parse(text);
        let index = IndexNames::new(self, scope.view(), places);
        let compiled = compile(&query, &index, scope != SearchScope::Library);
        index.check()?;
        Ok((query, compiled))
    }

    /// What `text` finds, for a caller that acts on all of it, and what has to be said about the
    /// answer: the remarks on the query, the names read for others, and a scan that stopped early.
    pub(crate) fn select_by_search(
        &self,
        text: &str,
        scope: SearchScope,
        places: Places<'_>,
    ) -> Result<(Vec<Uuid>, Vec<String>)> {
        let query = Query::parse(text);
        let index = IndexNames::new(self, scope.view(), places);
        let compiled = compile(&query, &index, scope != SearchScope::Library);
        let hits = self.run(&compiled.predicate, scope, &index, |_| None)?;
        index.check()?;
        let mut remarks: Vec<String> = query
            .diagnostics
            .iter()
            .chain(&compiled.diagnostics)
            .map(|remark| match remark.text.as_str() {
                "" => remark.kind.to_string(),
                about => format!("{about}: {}", remark.kind),
            })
            .collect();
        remarks.extend(compiled.words.iter().filter_map(|word| {
            let read = word.read_as.as_ref()?;
            Some(format!(
                "nothing has {:?}, so {read:?} was taken",
                word.text
            ))
        }));
        if index.gave_up.get() {
            remarks.push("it stopped early on a very short word, so more may match".to_owned());
        }
        Ok((hits.into_iter().map(|hit| hit.id).collect(), remarks))
    }

    /// The members of `predicate` now, newest capture first: what a saved search returns.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Db`] when the index cannot be read.
    pub fn members(&self, predicate: &Predicate, scope: SearchScope) -> Result<Vec<Uuid>> {
        let languages = Languages::new::<&str>([]).expect("English is a language");
        let places = Places {
            finder: &(),
            languages: &languages,
        };
        let index = IndexNames::new(self, scope.view(), places);
        let mut hits = self.run(predicate, scope, &index, |_| None)?;
        index.check()?;
        self.keep_one_per_photo(&mut hits);
        Ok(hits.into_iter().map(|hit| hit.id).collect())
    }

    /// Answer a photo that is in several albums once: the best hit among its entries.
    fn keep_one_per_photo(&self, hits: &mut Vec<SearchHit>) {
        let kept: HashSet<Uuid> = self
            .one_per_photo(hits.iter().map(|hit| hit.id))
            .into_iter()
            .collect();
        hits.retain(|hit| kept.contains(&hit.id));
    }

    fn run(
        &self,
        predicate: &Predicate,
        scope: SearchScope,
        index: &IndexNames<'_>,
        class: impl Fn(Uuid) -> Option<MatchClass>,
    ) -> Result<Vec<SearchHit>> {
        let view = scope.view();
        let candidates = index.candidates(predicate).map_err(sql)?;
        let mut records = Records::default();
        let mut found = Vec::new();
        let mut confirm = |asset: &AssetState| {
            let attached = || self.photo_of(&asset.asset_id).is_some();
            if view_of(self, asset) != view || (!asset_is_deleted(asset) && attached()) {
                return;
            }
            let context = AssetContext {
                gated: scope != SearchScope::Library,
                ..records.context(self, asset)
            };
            if predicate.matches(&context) {
                let taken = asset.sidecar.effective_capture_time().map(|t| t.order());
                let hit = SearchHit {
                    id: asset.asset_id,
                    matched: class(asset.asset_id),
                };
                found.push((hit, taken));
            }
        };
        match &candidates {
            Some(ids) => ids
                .iter()
                .filter_map(|id| self.assets.get(id))
                .for_each(&mut confirm),
            None => self.assets.values().for_each(&mut confirm),
        }
        tracing::debug!(
            candidates = candidates.as_ref().map_or(self.assets.len(), HashSet::len),
            confirmed = found.len(),
            "search: candidates confirmed"
        );
        found.sort_by(|(a, a_taken), (b, b_taken)| {
            (a.matched, b_taken, a.id).cmp(&(b.matched, a_taken, b.id))
        });
        Ok(found.into_iter().map(|(hit, _)| hit).collect())
    }

    /// Names that `text` may be the start of, within a few typing errors, among `kinds` or among
    /// all of them when there are none.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Db`] when the index cannot be read.
    pub fn suggest(
        &self,
        text: &str,
        kinds: &[NameKind],
        scope: SearchScope,
        limit: usize,
    ) -> Result<Suggestions> {
        self.suggest_names(text, kinds, scope.view(), limit)
            .map_err(sql)
    }

    fn suggest_names(
        &self,
        text: &str,
        kinds: &[NameKind],
        view: View,
        limit: usize,
    ) -> rusqlite::Result<Suggestions> {
        let db = &self.library.db;
        let key = fold(text.trim());
        let (map, newer) = self.name_map()?;
        let mut rows: HashMap<String, Vec<NameRow>> = HashMap::new();
        let (found, complete) = map.nearest(&key, &newer, |key| {
            let of: Vec<NameRow> = db
                .names_with_key(key, view)?
                .into_iter()
                .filter(|name| kinds.is_empty() || kinds.contains(&name.kind))
                .collect();
            let alive = !of.is_empty();
            rows.insert(key.to_owned(), of);
            Ok(alive)
        })?;
        let mut ranked: Vec<(u8, NameRow)> = found
            .into_iter()
            .flat_map(|(key, edits)| {
                let of = rows.remove(&key).unwrap_or_default();
                of.into_iter().map(move |name| (edits, name))
            })
            .collect();
        ranked.sort_by(|(a_edits, a), (b_edits, b)| {
            (a_edits, a.kind, b.carriers, &a.key, &a.name)
                .cmp(&(b_edits, b.kind, a.carriers, &b.key, &b.name))
        });
        ranked.truncate(limit);
        Ok(Suggestions {
            names: ranked.iter().map(|(_, name)| hit(name)).collect(),
            complete,
        })
    }

    /// The suggestion map and the keys newer than it, building the map again when they are many.
    fn name_map(&self) -> rusqlite::Result<(NameMap, Vec<String>)> {
        let db = &self.library.db;
        let path = map_path(&self.root);
        let map = NameMap::read(&path);
        let newer = db.keys_after(map.through, REBUILD_AFTER)?;
        if newer.len() < REBUILD_AFTER {
            return Ok((map, newer));
        }
        let through = db.newest_name()?;
        let keys = db.keys_after(0, usize::MAX >> 1)?;
        match NameMap::write(&path, &keys, through) {
            Ok(map) => Ok((map, Vec::new())),
            Err(error) => {
                // Slower, and just as right.
                tracing::warn!(%error, "search: the suggestion map could not be written");
                Ok((NameMap::default(), keys))
            }
        }
    }

    /// The latest searches of the library, newest first.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Db`] when the catalog cannot be read.
    pub fn recent_searches(&self) -> Result<Vec<String>> {
        self.library.db.recent_searches().map_err(sql)
    }

    /// Forget the latest searches, returning how many there were.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Db`] when the catalog cannot be written.
    pub fn clear_recent_searches(&self) -> Result<usize> {
        self.library.db.forget_searches().map_err(sql)
    }

    fn search_row(&self, asset: &AssetState, records: &mut Records) -> SearchRow {
        let sidecar = &asset.sidecar;
        let labels = records.context(self, asset).labels.all();
        let album = self.albums.get(&asset.album_id).map(|a| a.name.clone());
        let of = |kind, names: Vec<String>| names.into_iter().map(move |name| (kind, name));
        let names: BTreeSet<(NameKind, String)> = labels
            .into_iter()
            .map(|label| (NameKind::Label, label))
            .chain(album.map(|name| (NameKind::Album, name)))
            .chain(of(NameKind::Camera, camera_names(sidecar)))
            .chain(of(NameKind::Lens, lens_names(sidecar)))
            .filter(|(_, name)| !name.is_empty())
            .collect();
        SearchRow {
            view: view_of(self, asset),
            caption: sidecar.caption.get().cloned().unwrap_or_default(),
            captured: sidecar
                .effective_capture_time()
                .map_or(i64::MIN, |time| time.local_seconds()),
            names,
        }
    }

    /// Bring `asset`'s rows in the search index in line with it. The caller holds the transaction
    /// that writes the asset's own row.
    pub(super) fn write_search_row(
        &self,
        asset: &AssetState,
        records: &mut Records,
    ) -> rusqlite::Result<()> {
        let row = self.search_row(asset, records);
        self.library.db.index_search(&asset.asset_id, &row)?;
        self.library.db.index_search_places(&asset.asset_id)
    }

    /// Index the assets `of` holds for again, after a name or a label they share has changed. A
    /// failure is a `warn`: the record is already written, and the next open repairs the index.
    pub(super) fn follow_record(&self, of: impl Fn(&AssetState) -> bool) {
        if let Err(error) = self.reindex_search(of) {
            tracing::warn!(%error, "search: the index does not have the changed record yet");
        }
    }

    fn reindex_search(&self, of: impl Fn(&AssetState) -> bool) -> Result<()> {
        let mut records = Records::default();
        self.library
            .db
            .with_transaction(|| {
                self.assets
                    .values()
                    .filter(|asset| of(asset))
                    .try_for_each(|asset| self.write_search_row(asset, &mut records))
            })
            .map_err(sql)
    }

    /// Bring the whole search index in line with the sidecars: after the upgrade that created it
    /// empty, a rebuild, or a crash between a sidecar's rename and the catalog write that follows
    /// it. A failure is a `warn`, never a failed open: the next open retries.
    #[tracing::instrument(skip_all, fields(root = %self.root.display()))]
    pub(super) fn reconcile_search(&self) {
        let db = &self.library.db;
        let repaired = self.reindex_search(|_| true).and_then(|()| {
            let gone: Vec<Uuid> = db
                .searchable_assets()
                .map_err(sql)?
                .into_iter()
                .filter(|id| !self.assets.contains_key(id))
                .collect();
            db.with_transaction(|| gone.iter().try_for_each(|id| db.remove_search(id)))
                .map_err(sql)?;
            Ok(gone.len())
        });
        match repaired {
            Ok(removed) => {
                tracing::debug!(removed, "reconcile: the search index matches the sidecars");
            }
            Err(error) => {
                tracing::warn!(%error, "reconcile: the search index could not be repaired");
            }
        }
    }
}

fn hit(name: &NameRow) -> NameHit {
    NameHit {
        kind: name.kind,
        name: name.name.clone(),
        assets: name.carriers,
    }
}

/// What one word finds in the index.
#[derive(Debug, Clone, Default)]
struct Lookup {
    names: Vec<NameRow>,
    /// The assets that carry one of the names or have the word in their caption.
    classes: HashMap<Uuid, MatchClass>,
}

/// The names one view holds, as the compiler asks for them. The trait has no way to fail, so the
/// first error is kept for [`check`](Self::check).
struct IndexNames<'a> {
    ws: &'a Workspace,
    view: View,
    places: Places<'a>,
    words: RefCell<HashMap<String, Lookup>>,
    gave_up: std::cell::Cell<bool>,
    failed: RefCell<Option<LifecycleError>>,
}

impl<'a> IndexNames<'a> {
    fn new(ws: &'a Workspace, view: View, places: Places<'a>) -> Self {
        Self {
            ws,
            view,
            places,
            words: RefCell::default(),
            gave_up: std::cell::Cell::new(false),
            failed: RefCell::default(),
        }
    }

    fn check(&self) -> Result<()> {
        self.failed.borrow_mut().take().map_or(Ok(()), Err)
    }

    fn or_default<T: Default>(&self, result: Result<T>) -> T {
        result.unwrap_or_else(|error| {
            self.failed.borrow_mut().get_or_insert(error);
            T::default()
        })
    }

    fn lookup(&self, text: &str) -> Lookup {
        let key = fold(text);
        if let Some(found) = self.words.borrow().get(&key) {
            return found.clone();
        }
        let found = self.or_default(self.read(&key).map_err(sql));
        self.words.borrow_mut().insert(key, found.clone());
        found
    }

    fn read(&self, key: &str) -> rusqlite::Result<Lookup> {
        // A lone accent folds to nothing, which every text contains.
        if key.is_empty() {
            return Ok(Lookup::default());
        }
        let db = &self.ws.library.db;
        let names = db.names_containing(key, self.view)?;
        let captions = db.captions_containing(key, self.view)?;
        if !(names.complete && captions.complete) {
            self.gave_up.set(true);
        }
        let mut classes: HashMap<Uuid, MatchClass> = captions
            .rows
            .into_iter()
            .map(|asset| (asset, MatchClass::Caption))
            .collect();
        let carriers = db.carriers(names.rows.iter().map(|name| name.id), self.view)?;
        for name in &names.rows {
            let class = if name.key == key {
                MatchClass::Exact
            } else if name.key.starts_with(key) {
                MatchClass::Prefix
            } else {
                MatchClass::Substring
            };
            for asset in &carriers[&name.id] {
                classes
                    .entry(*asset)
                    .and_modify(|best| *best = class.min(*best))
                    .or_insert(class);
            }
        }
        Ok(Lookup {
            names: names.rows,
            classes,
        })
    }

    /// The assets that may match `predicate`, never missing one that does; `None` when the index
    /// cannot narrow it.
    fn candidates(&self, predicate: &Predicate) -> rusqlite::Result<Option<HashSet<Uuid>>> {
        let db = &self.ws.library.db;
        Ok(match predicate {
            Predicate::All(of) => {
                let mut narrowed: Option<HashSet<Uuid>> = None;
                for child in of {
                    if let Some(ids) = self.candidates(child)? {
                        narrowed = Some(match narrowed {
                            Some(so_far) => so_far.intersection(&ids).copied().collect(),
                            None => ids,
                        });
                    }
                }
                narrowed
            }
            Predicate::Any(of) => {
                let mut any = HashSet::new();
                for child in of {
                    let Some(ids) = self.candidates(child)? else {
                        return Ok(None);
                    };
                    any.extend(ids);
                }
                Some(any)
            }
            Predicate::Not(_) => None,
            Predicate::Term(term) => match term {
                Term::Text(TextMatch::Matches(text) | TextMatch::Eq(text))
                | Term::Camera(TextMatch::Matches(text) | TextMatch::Eq(text))
                | Term::Lens(TextMatch::Matches(text) | TextMatch::Eq(text)) => {
                    Some(self.lookup(text).classes.into_keys().collect())
                }
                Term::Labels(SetMatch::Contains(label)) => {
                    let names = db.names_with_key(&fold(label), self.view)?;
                    let ids = names
                        .iter()
                        .filter(|name| name.kind == NameKind::Label)
                        .map(|name| name.id);
                    let carriers = db.carriers(ids, self.view)?;
                    Some(carriers.into_values().flatten().collect())
                }
                Term::CaptureTime(of) => match local_range(*of) {
                    Some((from, to)) => Some(db.captured_between(from, to, self.view)?),
                    None => None,
                },
                // The location index holds visible assets alone.
                Term::Gps(GpsTerm::Within(area)) if self.view == View::Visible => {
                    Some(LocationQuery::Within(*area).run(db)?)
                }
                Term::Gps(GpsTerm::Near(disc)) if self.view == View::Visible => {
                    Some(LocationQuery::Near(*disc).run(db)?)
                }
                _ => None,
            },
        })
    }

    /// Where the place `name` is: the one around the assets that carry it, or for one too large
    /// for a disc, or in no dataset, the box they lie in.
    fn locate(&self, name: &NameRow) -> Result<Option<GpsTerm>> {
        let db = &self.ws.library.db;
        let carriers = db.carriers([name.id], self.view).map_err(sql)?;
        let at: Vec<Wgs84Location> = carriers[&name.id]
            .iter()
            .filter_map(|id| self.ws.assets.get(id))
            .filter_map(|asset| asset.sidecar.effective_gps()?.normalized())
            .collect();
        let Some(first) = at.first().copied() else {
            return Ok(None);
        };
        let found = self
            .places
            .finder
            .find(&name.name, Some(first), self.places.languages)?;
        Ok(found.or_else(|| around(&at)))
    }
}

/// The wall-clock range of a time term, in seconds; `None` for one with an offset.
fn local_range(of: TimeMatch) -> Option<(i64, i64)> {
    Some(match of {
        TimeMatch::Before(end) => (i64::MIN, end.local_seconds()?),
        // One second past the last there is, since the range excludes its end.
        TimeMatch::After(start) => (start.local_seconds()?, i64::MAX),
        TimeMatch::InRange(start, end) => (start.local_seconds()?, end.local_seconds()?),
    })
}

/// A box a little larger than the one that holds `at`: what is known of a place that no dataset
/// can find by name.
fn around(at: &[Wgs84Location]) -> Option<GpsTerm> {
    const MARGIN: f64 = 0.01;
    let least = |values: &mut dyn Iterator<Item = f64>| values.fold(f64::INFINITY, f64::min);
    let most = |values: &mut dyn Iterator<Item = f64>| values.fold(f64::NEG_INFINITY, f64::max);
    let south = least(&mut at.iter().map(|p| p.lat()));
    let north = most(&mut at.iter().map(|p| p.lat()));
    let (mut west, mut east) = (
        least(&mut at.iter().map(|p| p.lon())),
        most(&mut at.iter().map(|p| p.lon())),
    );
    if east - west > 180.0 {
        // They lie on both sides of the antimeridian.
        west = least(&mut at.iter().map(|p| p.lon()).filter(|lon| *lon >= 0.0));
        east = most(&mut at.iter().map(|p| p.lon()).filter(|lon| *lon < 0.0));
    }
    GeoBox::new(
        (south - MARGIN).max(-90.0),
        (west - MARGIN).max(-180.0),
        (north + MARGIN).min(90.0),
        (east + MARGIN).min(180.0),
    )
    .ok()
    .map(GpsTerm::Within)
}

impl Names for IndexNames<'_> {
    fn word(&self, text: &str) -> Resolution {
        let found = self.lookup(text);
        let key = fold(text);
        if key.is_empty() {
            return Resolution::default();
        }
        // The albums the view shows, by the name the index has: one whose assets are all hidden
        // is known to nobody here.
        let named: HashSet<&str> = found
            .names
            .iter()
            .filter(|name| name.kind == NameKind::Album)
            .map(|name| name.name.as_str())
            .collect();
        let mut albums: Vec<Uuid> = self
            .ws
            .albums
            .iter()
            .filter(|(_, album)| named.contains(album.name.as_str()))
            .map(|(id, _)| *id)
            .collect();
        albums.sort_unstable();
        albums.truncate(ALBUMS_PER_WORD);
        // The place called exactly this first, then the ones most photographed.
        let mut places: Vec<&NameRow> = found
            .names
            .iter()
            .filter(|name| name.kind == NameKind::Place)
            .collect();
        places.sort_by_key(|name| (name.key != key, std::cmp::Reverse(name.carriers), name.id));
        let places = places
            .into_iter()
            .take(PLACES_PER_WORD)
            .filter_map(|name| self.or_default(self.locate(name)))
            .collect();
        Resolution {
            known: !found.classes.is_empty(),
            albums,
            places,
        }
    }

    fn albums(&self, name: &str) -> Vec<Uuid> {
        let key = fold(name);
        let mut albums: Vec<Uuid> = self
            .ws
            .albums
            .iter()
            .filter(|(_, album)| fold(&album.name) == key)
            .map(|(id, _)| *id)
            .collect();
        albums.sort_unstable();
        albums.truncate(ALBUMS_PER_WORD);
        albums
    }

    fn devices(&self, name: &str) -> Vec<Uuid> {
        // The directory has no names yet, so a device is called by its id.
        name.parse().into_iter().collect()
    }

    fn has_label(&self, name: &str) -> bool {
        let names = self
            .ws
            .library
            .db
            .names_with_key(&fold(name), self.view)
            .map_err(sql);
        self.or_default(names)
            .iter()
            .any(|name| name.kind == NameKind::Label)
    }

    fn place(&self, name: &str) -> Option<GpsTerm> {
        let db = &self.ws.library.db;
        let cached = self
            .or_default(db.names_with_key(&fold(name), self.view).map_err(sql))
            .into_iter()
            .filter(|name| name.kind == NameKind::Place)
            .max_by_key(|name| name.carriers);
        let found = match cached {
            Some(name) => self.locate(&name),
            None => self
                .places
                .finder
                .find(name, None, self.places.languages)
                .map_err(LifecycleError::from),
        };
        self.or_default(found)
    }

    fn nearest(&self, text: &str, kinds: &[NameKind]) -> Option<String> {
        let found = self
            .ws
            .suggest_names(text, kinds, self.view, 1)
            .map_err(sql);
        let found = self.or_default(found.map(Some))?;
        Some(found.names.into_iter().next()?.name)
    }
}

#[cfg(test)]
mod tests;
