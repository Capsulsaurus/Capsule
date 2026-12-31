mod scale;

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use capsule_core::domain::GpsDatum;
use capsule_core::search::DiagnosticKind;
use capsule_core::sidecar::CullFlag;
use rusqlite::Connection;
use tempfile::TempDir;

use super::super::{FAST_PARAMS, fast_workspace};
use super::*;
use crate::db::location::LocationRow;
use crate::library::{GateKeeper, LocalAuthError, LocalAuthGate, open_library, rebuild_index};
use crate::places::OfflineGeocoder;

const PARIS: (f64, f64) = (48.8584, 2.2945);
const TORONTO: (f64, f64) = (43.6532, -79.3832);

fn english() -> Languages {
    Languages::new(["en"]).unwrap()
}

/// `n` photos in an album called Trip, taken a day apart from 2024-06-01.
fn workspace(lib: &TempDir, n: u8) -> (Workspace, Uuid, Vec<Uuid>) {
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let ids = (0..n)
        .map(|i| {
            let path = src.path().join(format!("{i}.jpg"));
            std::fs::write(&path, [0xFF, 0xD8, 0xFF, i]).unwrap();
            let id = ws.import_asset(album, &path).unwrap();
            let taken = format!("2024-06-{:02}T10:00:00Z", i + 1);
            ws.set_capture_timestamp(&id, taken.parse().unwrap())
                .unwrap();
            id
        })
        .collect();
    (ws, album, ids)
}

fn search_in(ws: &Workspace, text: &str, scope: SearchScope) -> SearchResults {
    let geocoder = OfflineGeocoder::bundled().unwrap();
    let places = Places {
        finder: &geocoder,
        languages: &english(),
    };
    ws.search(text, scope, places).unwrap()
}

fn search(ws: &Workspace, text: &str) -> SearchResults {
    search_in(ws, text, SearchScope::Library)
}

fn ids(results: &SearchResults) -> Vec<Uuid> {
    results.hits.iter().map(|hit| hit.id).collect()
}

struct Allow;

impl LocalAuthGate for Allow {
    fn authenticate(&self, _: GatedView) -> std::result::Result<(), LocalAuthError> {
        Ok(())
    }
}

fn gated(view: GatedView) -> SearchScope {
    let mut keeper = GateKeeper::new();
    keeper.open(view, &Allow).unwrap();
    SearchScope::Gated(keeper.guard(view).unwrap())
}

/// Every row of the index, by what it says and not by its ids.
fn index(root: &TempDir) -> BTreeMap<String, Vec<String>> {
    let conn = Connection::open(root.path().join("index/library.sqlite")).unwrap();
    let list = |sql: &str| -> Vec<String> {
        conn.prepare(sql)
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    BTreeMap::from([
        (
            "names".to_owned(),
            list("SELECT kind || '|' || key || '|' || name || '|' || visible || '|' || hidden || '|' || trashed
                  FROM search_names ORDER BY kind, name"),
        ),
        (
            "assets".to_owned(),
            list("SELECT hex(asset) || '|' || view || '|' || caption || '|' || captured
                  FROM search_assets ORDER BY asset"),
        ),
        (
            "carriers".to_owned(),
            list("SELECT hex(a.asset) || '|' || n.kind || '|' || n.name
                  FROM search_carriers c JOIN search_assets a ON a.id = c.asset_id
                  JOIN search_names n ON n.id = c.name_id ORDER BY 1"),
        ),
    ])
}

#[test]
fn results_are_ordered_by_how_they_match_and_then_by_date() {
    let lib = TempDir::new().unwrap();
    let (mut ws, _, photos) = workspace(&lib, 6);
    ws.set_caption(&photos[0], "A day at the beach").unwrap();
    ws.tag_add(&photos[1], "Long beach").unwrap();
    ws.tag_add(&photos[2], "Beach house").unwrap();
    ws.tag_add(&photos[3], "BEACH").unwrap();
    ws.tag_add(&photos[4], "beach").unwrap();

    let found = search(&ws, "beach");
    assert_eq!(
        ids(&found),
        [photos[4], photos[3], photos[2], photos[1], photos[0]]
    );
    assert_eq!(found.hits[0].matched, Some(MatchClass::Exact));
    assert_eq!(found.hits[4].matched, Some(MatchClass::Caption));
    assert_eq!(found.names.len(), 4);
    assert!(!found.more);

    // Without free text the order is by date alone.
    assert_eq!(ids(&search(&ws, "in:trip on:2024-06-03")), [photos[2]]);
    let all = search(&ws, "");
    assert_eq!(all.hits[0].id, photos[5]);
    assert_eq!((all.hits.len(), all.hits[0].matched), (6, None));
}

#[test]
fn a_typing_error_finds_the_closest_name_and_says_so() {
    let lib = TempDir::new().unwrap();
    let (mut ws, _, photos) = workspace(&lib, 2);
    ws.tag_add(&photos[0], "Sunset").unwrap();
    let found = search(&ws, "sunste");
    assert_eq!(ids(&found), [photos[0]]);
    assert_eq!(found.compiled.words[0].read_as.as_deref(), Some("Sunset"));
    assert_eq!(found.hits[0].matched, Some(MatchClass::Fuzzy));

    let offered = search(&ws, "@sunste");
    assert!(offered.hits.is_empty());
    assert_eq!(
        offered.compiled.diagnostics[0].kind,
        DiagnosticKind::Unresolved {
            suggestion: Some("Sunset".into())
        }
    );
}

/// Whatever the index narrows to, the core's evaluation of every asset gives the same set, and
/// the predicate a saved search keeps gives it again.
#[test]
fn the_index_equals_brute_force_and_a_saved_search_equals_the_live_one() {
    let lib = TempDir::new().unwrap();
    let (mut ws, _, mut photos) = workspace(&lib, 6);
    let other = ws.create_album("Málaga 2023").unwrap();
    let file = lib.path().join("elsewhere.jpg");
    std::fs::write(&file, [0xFF, 0xD8, 0xFF, 99]).unwrap();
    photos.push(ws.import_asset(other, &file).unwrap());
    ws.tag_add(&photos[0], "Beach").unwrap();
    ws.add_album_label(other, "España").unwrap();
    ws.set_caption(&photos[1], "Straße am Meer").unwrap();
    ws.set_cull(&photos[2], CullFlag::Pick).unwrap();
    ws.set_location(&photos[3], PARIS.0, PARIS.1, GpsDatum::Wgs84)
        .unwrap();
    ws.set_hidden(&photos[4], true).unwrap();
    ws.soft_delete(&photos[5], 30).unwrap();

    for text in [
        "",
        "beach",
        "-beach",
        "espana",
        "malaga",
        "STRASSE",
        "st",
        "beach OR meer",
        "trip -(beach OR is:pick)",
        "is:pick",
        "is:neutral",
        "rating:<1",
        "after:2024-06-02 before:2024-06-08",
        "on:2024-06-04 has:location",
        "in:\"malaga 2023\" #espana",
        "nothing-has-this",
        "camera:x100",
    ] {
        let found = search(&ws, text);
        let mut records = Records::default();
        let brute: HashSet<Uuid> = ws
            .assets
            .values()
            .filter(|asset| view_of(&ws, asset) == View::Visible)
            .filter(|asset| {
                found
                    .compiled
                    .predicate
                    .matches(&records.context(&ws, asset))
            })
            .map(|asset| asset.asset_id)
            .collect();
        assert_eq!(
            ids(&found).into_iter().collect::<HashSet<_>>(),
            brute,
            "{text}"
        );

        let json = serde_json::to_string(&found.compiled.predicate).unwrap();
        let saved: Predicate = serde_json::from_str(&json).unwrap();
        let members = ws.members(&saved, SearchScope::Library).unwrap();
        assert_eq!(members.into_iter().collect::<HashSet<_>>(), brute, "{text}");
        assert!(
            !brute.contains(&photos[4]) && !brute.contains(&photos[5]),
            "{text}"
        );
    }
    assert_eq!(ids(&search(&ws, "espana")), [photos[6]]);
}

/// Nothing a default search or suggestion says depends on a hidden or trashed photo.
#[test]
fn hidden_and_trashed_photos_leave_no_trace_outside_their_view() {
    let lib = TempDir::new().unwrap();
    let (mut ws, _, photos) = workspace(&lib, 4);
    ws.tag_add(&photos[0], "Surprise").unwrap();
    ws.set_caption(&photos[0], "secret plan").unwrap();
    ws.tag_add(&photos[1], "Receipts").unwrap();
    ws.set_hidden(&photos[0], true).unwrap();
    ws.soft_delete(&photos[1], 30).unwrap();

    for text in [
        "surprise",
        "surprize",
        "receipts",
        "secret",
        "se",
        "#surprise",
        "@surprise",
        "is:hidden",
    ] {
        let found = search(&ws, text);
        let never = search(&ws, "qqqqqq");
        assert_eq!(
            (&found.hits, &found.names),
            (&never.hits, &never.names),
            "{text}"
        );
        assert!(
            found
                .compiled
                .words
                .iter()
                .all(|word| word.read_as.is_none())
        );
        for diagnostic in found.compiled.diagnostics {
            let silent = DiagnosticKind::Unresolved { suggestion: None };
            assert!(
                diagnostic.kind == silent || diagnostic.kind == DiagnosticKind::HiddenElsewhere,
                "{text}"
            );
        }
    }
    let suggest = |text, scope| ws.suggest(text, &[], scope, 10).unwrap().names;
    assert_eq!(suggest("surp", SearchScope::Library), []);
    assert_eq!(suggest("rece", SearchScope::Library), []);

    let hidden = gated(GatedView::Hidden);
    assert_eq!(
        ids(&search_in(&ws, "surprise is:hidden", hidden)),
        [photos[0]]
    );
    assert_eq!(suggest("surp", hidden).len(), 1);
    let trash = gated(GatedView::RecentlyDeleted);
    assert_eq!(ids(&search_in(&ws, "", trash)), [photos[1]]);
    let recent = ws.recent_searches().unwrap();
    assert!(
        !recent.contains(&"surprise is:hidden".to_owned()),
        "{recent:?}"
    );
    assert_eq!(recent[0], "qqqqqq");
}

#[test]
fn every_edit_keeps_the_index_in_step_and_a_rebuild_reproduces_it() {
    let lib = TempDir::new().unwrap();
    let (mut ws, album, photos) = workspace(&lib, 6);
    let geocoder = OfflineGeocoder::bundled().unwrap();
    ws.tag_add(&photos[0], "Beach").unwrap();
    ws.tag_add(&photos[1], "Beach").unwrap();
    ws.tag_remove(&photos[1], "Beach").unwrap();
    ws.set_caption(&photos[2], "One").unwrap();
    ws.set_caption(&photos[2], "Two").unwrap();
    ws.set_location(&photos[3], PARIS.0, PARIS.1, GpsDatum::Wgs84)
        .unwrap();
    ws.set_location(&photos[4], TORONTO.0, TORONTO.1, GpsDatum::Wgs84)
        .unwrap();
    ws.name_places(&geocoder, &english(), |_| ControlFlow::Continue(()))
        .unwrap();
    ws.add_album_label(album, "Summer").unwrap();
    ws.rename_album(album, "Holiday").unwrap();
    ws.set_hidden(&photos[0], true).unwrap();
    ws.soft_delete(&photos[5], 0).unwrap();
    ws.purge(&photos[5]).unwrap();

    assert_eq!(ids(&search(&ws, "france")), [photos[3]]);
    assert_eq!(ids(&search(&ws, "canada")), [photos[4]]);
    assert_eq!(ids(&search(&ws, "near:France")), [photos[3]]);
    assert_eq!(search(&ws, "summer").hits.len(), 4);
    assert_eq!(search(&ws, "holiday").hits.len(), 4);
    assert!(search(&ws, "in:trip").hits.is_empty());
    assert!(search(&ws, "one").hits.is_empty());

    // Moving a photo takes its old place with it.
    ws.set_location(&photos[4], PARIS.0, PARIS.1, GpsDatum::Wgs84)
        .unwrap();
    assert!(search(&ws, "canada").hits.is_empty());
    drop(ws);

    let written = index(&lib);
    std::fs::remove_file(lib.path().join("index/library.sqlite")).unwrap();
    let library = open_library(lib.path()).unwrap();
    rebuild_index(&library).unwrap();
    library.close().unwrap();
    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS);
    let ws = ws.unwrap();
    ws.name_places(&geocoder, &english(), |_| ControlFlow::Continue(()))
        .unwrap();
    drop(ws);
    assert_eq!(index(&lib), written);
}

/// A finder that knows one Paris, and refuses to be asked about France.
struct OneParis;

impl PlaceFinder for OneParis {
    fn find(
        &self,
        name: &str,
        _: Option<Wgs84Location>,
        _: &Languages,
    ) -> std::result::Result<Option<GpsTerm>, crate::places::PlaceError> {
        let disc = capsule_core::domain::GeoDisc::new(PARIS.0, PARIS.1, 10_000.0).unwrap();
        Ok((fold(name) == "paris").then_some(GpsTerm::Near(disc)))
    }
}

#[test]
fn a_place_word_becomes_the_place() {
    let lib = TempDir::new().unwrap();
    let (mut ws, _, photos) = workspace(&lib, 3);
    for (photo, at) in photos.iter().zip([PARIS, (43.2965, 5.3698)]) {
        ws.set_location(photo, at.0, at.1, GpsDatum::Wgs84).unwrap();
    }
    let run = |ws: &Workspace, text: &str| {
        let places = Places {
            finder: &OneParis,
            languages: &english(),
        };
        ws.search(text, SearchScope::Library, places).unwrap()
    };
    // Before any place is named, only the finder knows Paris.
    let near = run(&ws, "near:paris");
    assert_eq!(ids(&near), [photos[0]]);
    assert!(run(&ws, "near:france").hits.is_empty());

    let geocoder = OfflineGeocoder::bundled().unwrap();
    ws.name_places(&geocoder, &english(), |_| ControlFlow::Continue(()))
        .unwrap();
    let france = run(&ws, "near:france");
    assert_eq!(ids(&france), [photos[1], photos[0]]);
    assert!(matches!(
        france.compiled.predicate,
        Predicate::Term(Term::Gps(GpsTerm::Within(_)))
    ));
    // What was compiled needs neither the finder nor the cache.
    Connection::open(lib.path().join("index/library.sqlite"))
        .unwrap()
        .execute_batch("DELETE FROM search_carriers; DELETE FROM search_names;")
        .unwrap();
    for frozen in [near, france] {
        let members = ws
            .members(&frozen.compiled.predicate, SearchScope::Library)
            .unwrap();
        assert_eq!(members, ids(&frozen));
    }
}

#[test]
fn opening_repairs_rows_that_disagree_with_the_sidecars() {
    let lib = TempDir::new().unwrap();
    let (mut ws, _, photos) = workspace(&lib, 2);
    ws.tag_add(&photos[0], "Beach").unwrap();
    let written = index(&lib);
    let ghost = SearchRow {
        view: View::Visible,
        caption: "gone".into(),
        captured: 0,
        names: BTreeSet::from([(NameKind::Label, "Ghost".to_owned())]),
    };
    ws.db().index_search(&photos[0], &ghost).unwrap();
    ws.db().index_search(&Uuid::now_v7(), &ghost).unwrap();
    assert_ne!(index(&lib), written);
    drop(ws);
    drop(Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap());
    assert_eq!(index(&lib), written);
}

/// The names behind the map and those since are suggested alike.
#[test]
fn suggestions_are_the_same_with_and_without_a_map() {
    let lib = TempDir::new().unwrap();
    let (mut ws, _, photos) = workspace(&lib, 2);
    ws.tag_add(&photos[0], "Sunset").unwrap();
    ws.tag_add(&photos[0], "Sunrise").unwrap();
    ws.tag_add(&photos[1], "Sunrise").unwrap();
    let names = |ws: &Workspace| {
        let found = ws.suggest("sun", &[], SearchScope::Library, 10).unwrap();
        found
            .names
            .into_iter()
            .map(|n| (n.name, n.assets))
            .collect::<Vec<_>>()
    };
    let expected = [("Sunrise".to_owned(), 2), ("Sunset".to_owned(), 1)];
    assert_eq!(names(&ws), expected);

    ws.db()
        .connection()
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
             INSERT INTO search_names (kind, key, name, visible) SELECT 0, 'n' || i, 'n' || i, 1 FROM n",
            [REBUILD_AFTER as i64],
        )
        .unwrap();
    assert_eq!(names(&ws), expected);
    assert!(map_path(ws.root()).exists());
    assert_eq!(names(&ws), expected);
    std::fs::write(map_path(ws.root()), b"damaged").unwrap();
    assert_eq!(names(&ws), expected);
}

/// A photo in two albums is one result of a search of the library, and each album finds its own.
#[test]
fn a_photo_in_two_albums_is_one_result() {
    let lib = TempDir::new().unwrap();
    let (mut ws, trip, photos) = workspace(&lib, 2);
    let family = ws.create_album("Family").unwrap();
    let entry = ws.add_to_album(&photos[0], family).unwrap().asset_id;

    let found = search(&ws, "is:photo");
    assert_eq!(found.hits.len(), 2, "{found:?}");
    assert!(ids(&found).contains(&photos[1]));
    assert_eq!(ids(&search(&ws, "in:Family")), [entry]);
    assert_eq!(ids(&search(&ws, "in:Trip")).len(), 2);
    assert_eq!(ws.photo_albums(&entry), [trip, family]);
}

/// The rows of an edit are more than the one of the photo: its words, its place and its tags too.
#[test]
fn the_next_edit_writes_all_rows_that_were_refused() {
    use crate::import::record::tests::{allow_rows, refuse_rows};

    let lib = TempDir::new().unwrap();
    let (mut ws, _, photos) = workspace(&lib, 2);
    let (one, two) = (photos[0], photos[1]);
    refuse_rows(&ws);
    ws.set_caption(&one, "harbour").expect_err("refused");
    ws.tag_add(&one, "boats").expect_err("refused");
    ws.set_location(&one, PARIS.0, PARIS.1, GpsDatum::Wgs84)
        .expect_err("refused");
    allow_rows(&ws);
    assert!(search(&ws, "harbour").hits.is_empty());
    let place_of = |ws: &Workspace| ws.db().location_rows().unwrap().remove(&one);
    assert_eq!(place_of(&ws), None);

    ws.set_rating(&two, 3).unwrap();
    for text in ["harbour", "boats"] {
        assert_eq!(ids(&search(&ws, text)), [one], "{text}");
    }
    let asset = &ws.assets[&one];
    let place = LocationRow::project(&asset.sidecar, false).unwrap();
    assert_eq!(place_of(&ws), Some(place.columns()));
    let tags = ws.db().tags_for(&one.to_string()).unwrap();
    assert_eq!(tags, ["boats"]);
    assert!(!ws.lacks_rows());
}

/// A photo whose first row the index refused, or lost with a batch, gets all its rows with the next
/// edit, and not only the one that lists it.
#[test]
fn the_next_edit_writes_all_rows_of_a_photo_that_had_none() {
    use crate::import::record::tests::{allow_rows, refuse_rows};

    for case in ["added", "moved", "lost with a batch"] {
        let lib = TempDir::new().unwrap();
        let (mut ws, _, photos) = workspace(&lib, 2);
        let (one, two) = (photos[0], photos[1]);
        let family = ws.create_album("Family").unwrap();
        ws.set_caption(&one, "harbour").unwrap();
        ws.set_location(&one, PARIS.0, PARIS.1, GpsDatum::Wgs84)
            .unwrap();
        if case == "lost with a batch" {
            ws.db().begin_batch().unwrap();
        } else {
            refuse_rows(&ws);
        }
        let entry = if case == "moved" {
            ws.move_to_album(&one, family).unwrap().asset_id
        } else {
            ws.add_to_album(&one, family).unwrap().asset_id
        };
        if case == "lost with a batch" {
            ws.db().connection().execute_batch("ROLLBACK").unwrap();
            ws.note_missing_rows();
        } else {
            allow_rows(&ws);
        }
        assert!(ws.db().find_by_uuid(&entry.to_string()).unwrap().is_none());

        ws.set_rating(&two, 3).unwrap();
        // A photo in two albums is one hit, so the album is named.
        let found = ids(&search(&ws, "in:Family harbour"));
        assert_eq!(found, [entry], "{case}: its words");
        let place = LocationRow::project(&ws.assets[&entry].sidecar, false).unwrap();
        assert_eq!(
            ws.db().location_rows().unwrap().remove(&entry),
            Some(place.columns()),
            "{case}: its place"
        );
        assert!(!ws.lacks_rows(), "{case}");
    }
}
