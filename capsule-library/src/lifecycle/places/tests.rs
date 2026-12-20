use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::path::Path;

use capsule_core::crypto::keys::MasterKey;
use capsule_core::domain::{GeoBox, GpsDatum};
use rusqlite::Connection;
use tempfile::TempDir;

use super::super::{FAST_PARAMS, fast_workspace};
use super::*;
use crate::library::rebuild_index;
use crate::places::{Dataset, OfflineGeocoder, PlaceName, Tier};

/// A world with one border, a meridian: west of it is "West", east of it "East". It proves a cell
/// uniform only when the border is outside it, as the real one does.
struct Fake {
    border: f64,
    dataset: Dataset,
    /// Cell and point lookups left before the resolver fails, as a crash mid-pass would stop it.
    budget: Cell<usize>,
    /// The point lookups made.
    points: Cell<usize>,
    cells: RefCell<Vec<u64>>,
}

impl Fake {
    fn new(border: f64) -> Self {
        Self {
            border,
            dataset: Dataset {
                name: "fake",
                version: "1".into(),
                tier: Tier::Bundled,
            },
            budget: Cell::new(usize::MAX),
            points: Cell::new(0),
            cells: RefCell::default(),
        }
    }

    fn version(mut self, version: &str) -> Self {
        self.dataset.version = version.into();
        self
    }

    fn spend(&self) -> std::result::Result<(), PlaceError> {
        let left = self.budget.get();
        if left == 0 {
            return Err(PlaceError::Dataset("stopped".into()));
        }
        self.budget.set(left - 1);
        Ok(())
    }

    fn name(&self, lon: f64, languages: &Languages) -> PlaceName {
        let side = if lon < self.border { "West" } else { "East" };
        PlaceName {
            label: format!("{side} v{} {languages}", self.dataset.version),
            country: Some(side.into()),
            admin1: None,
            city: None,
        }
    }
}

impl PlaceResolver for Fake {
    fn dataset(&self) -> &Dataset {
        &self.dataset
    }

    fn cell(
        &self,
        area: GeoBox,
        languages: &Languages,
    ) -> std::result::Result<CellAnswer, PlaceError> {
        self.spend()?;
        let [south, west, _, east] = area.edges();
        self.cells.borrow_mut().push(south.to_bits());
        Ok(if west < self.border && self.border <= east {
            CellAnswer::Straddles
        } else {
            CellAnswer::Uniform(Some(self.name(west, languages)))
        })
    }

    fn point(
        &self,
        _lat: f64,
        lon: f64,
        languages: &Languages,
    ) -> std::result::Result<Option<PlaceName>, PlaceError> {
        self.spend()?;
        self.points.set(self.points.get() + 1);
        Ok(Some(self.name(lon, languages)))
    }
}

/// A border through the middle of a leaf cell that is itself inside its level-16 cell: 0.0001
/// degrees either side of it is the same leaf, and 0.002 another leaf of the same cell.
const BORDER: f64 = 145_637.5 / 262_144.0 * 360.0 - 180.0;

fn english() -> Languages {
    Languages::new(["en"]).unwrap()
}

/// A workspace with an asset at each place.
fn workspace(lib: &TempDir, places: &[(f64, f64)]) -> (Workspace, Vec<Uuid>) {
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("A").unwrap();
    let ids = places
        .iter()
        .enumerate()
        .map(|(i, &(lat, lon))| {
            let path = src.path().join(format!("{i}.jpg"));
            std::fs::write(&path, [0xFF, 0xD8, 0xFF, i as u8]).unwrap();
            let id = ws.import_asset(album, &path).unwrap();
            ws.set_location(&id, lat, lon, GpsDatum::Wgs84).unwrap();
            id
        })
        .collect();
    (ws, ids)
}

fn pass(ws: &Workspace, resolver: &dyn PlaceResolver) -> NamingProgress {
    ws.name_places(resolver, &english(), |_| ControlFlow::Continue(()))
        .unwrap()
}

fn label(ws: &Workspace, asset: &Uuid) -> Option<String> {
    ws.place_of(asset, &english())
        .unwrap()
        .map(|p| p.name.label)
}

/// Rows of the cache, however many keys a level has.
fn cached(ws: &Workspace) -> u64 {
    Connection::open(ws.root().join("index/library.sqlite"))
        .unwrap()
        .query_row("SELECT COUNT(*) FROM place_names", [], |r| {
            r.get::<_, i64>(0).map(|n| n as u64)
        })
        .unwrap()
}

#[test]
fn one_lookup_names_every_asset_of_a_uniform_cell() {
    let lib = TempDir::new().unwrap();
    let (ws, ids) = workspace(
        &lib,
        &[(10.0001, 20.0001), (10.0002, 20.0002), (40.0, 20.0)],
    );
    let fake = Fake::new(0.0);
    let done = pass(&ws, &fake);
    assert_eq!((done.cells, done.resolved, done.straddling), (2, 2, 0));
    assert_eq!(fake.cells.borrow().len(), 2);
    for id in &ids {
        assert_eq!(label(&ws, id).as_deref(), Some("East v1 en"));
    }
    assert_eq!(
        pass(&ws, &fake),
        NamingProgress::default(),
        "nothing is left"
    );
}

/// The border splits a level-16 cell and one leaf inside it: only assets in that leaf cost a
/// lookup of their own, and every asset still gets the name of its exact location.
#[test]
fn a_straddling_cell_is_descended_to_the_asset() {
    let lib = TempDir::new().unwrap();
    let (ws, ids) = workspace(
        &lib,
        &[
            (10.0, BORDER - 0.0001),
            (10.0, BORDER + 0.0001),
            (10.0, BORDER - 0.002),
            (10.0, BORDER + 0.002),
        ],
    );
    let fake = Fake::new(BORDER);
    let done = pass(&ws, &fake);
    assert_eq!((done.straddling, done.assets), (1, 2));
    assert_eq!(fake.points.get(), 2);
    let names: Vec<_> = ids.iter().map(|id| label(&ws, id).unwrap()).collect();
    assert_eq!(
        names,
        ["West v1 en", "East v1 en", "West v1 en", "East v1 en"]
    );
}

/// The edge rows hold every location up to the pole, so their own box cannot stand for them.
#[test]
fn a_cell_beyond_the_mercator_limit_is_named_per_asset() {
    let lib = TempDir::new().unwrap();
    let (ws, ids) = workspace(&lib, &[(89.0, 10.0), (-90.0, 10.0)]);
    let fake = Fake::new(0.0);
    assert_eq!(pass(&ws, &fake).assets, 2);
    assert!(fake.cells.borrow().is_empty());
    assert_eq!(label(&ws, &ids[0]).as_deref(), Some("East v1 en"));
}

/// A pass that dies keeps its finished batches; reopened, the next one asks only for the rest.
#[test]
fn a_pass_stopped_midway_resumes_at_the_first_unresolved_cell() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let count = BATCH + 10;
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("A").unwrap();
    let path = src.path().join("0.jpg");
    std::fs::write(&path, [0xFF, 0xD8, 0xFF, 0]).unwrap();
    let asset = ws.import_asset(album, &path).unwrap();
    // Rows are enough to occupy cells, and a library of them opens no faster than it must.
    let place = |i: usize| crate::db::LocationRow {
        location: capsule_core::domain::Wgs84Location::normalize(10.0, i as f64, GpsDatum::Wgs84)
            .unwrap(),
        capture_utc: 0,
    };
    let fill = |ws: &Workspace| {
        for i in 0..count {
            ws.db()
                .replace_location(&Uuid::from_u128(i as u128 + 1), Some(&place(i)))
                .unwrap();
        }
    };
    fill(&ws);

    let fake = Fake::new(-1.0);
    fake.budget.set(BATCH + 3);
    let mut heard = Vec::new();
    let stopped = ws.name_places(&fake, &english(), |p| {
        heard.push(p.resolved);
        ControlFlow::Continue(())
    });
    assert!(
        matches!(stopped, Err(LifecycleError::Place(_))),
        "{stopped:?}"
    );
    assert_eq!(heard, [BATCH as u64], "only a durable batch is reported");
    drop(ws);
    let kept = Connection::open(lib.path().join("index/library.sqlite"))
        .unwrap()
        .query_row("SELECT COUNT(*) FROM place_names", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    assert_eq!(kept, BATCH as i64);

    // Opening drops the rows no sidecar backs, and with them their cells' names; put them back
    // only to occupy what the stopped pass had not reached.
    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(cached(&ws), 0, "a name never outlives its assets");
    assert!(ws.asset(&asset).is_some());
    fill(&ws);
    let first = Fake::new(-1.0);
    let mut batches = 0;
    let stopped = ws
        .name_places(&first, &english(), |_| {
            batches += 1;
            ControlFlow::Break(())
        })
        .unwrap();
    assert_eq!(
        (batches, stopped.resolved, stopped.cells),
        (1, BATCH as u64, count as u64)
    );
    let rest = Fake::new(-1.0);
    let done = pass(&ws, &rest);
    assert_eq!((done.cells, done.resolved), (10, 10));
    assert_eq!(rest.cells.borrow().len(), 10);
}

/// A pass over a real library that dies and is reopened keeps its names.
#[test]
fn names_survive_reopening() {
    let lib = TempDir::new().unwrap();
    let (ws, ids) = workspace(&lib, &[(10.0, 20.0)]);
    pass(&ws, &Fake::new(0.0));
    drop(ws);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(label(&ws, &ids[0]).as_deref(), Some("East v1 en"));
    assert_eq!(pass(&ws, &Fake::new(0.0)).cells, 0);
}

#[test]
fn a_new_dataset_or_language_is_resolved_and_the_old_name_shown_until_then() {
    let lib = TempDir::new().unwrap();
    let (ws, ids) = workspace(&lib, &[(10.0, 20.0)]);
    pass(&ws, &Fake::new(0.0));

    let chinese = Languages::new(["zh-hans", "en"]).unwrap();
    assert_eq!(ws.place_of(&ids[0], &chinese).unwrap(), None);
    ws.name_places(&Fake::new(0.0), &chinese, |_| ControlFlow::Continue(()))
        .unwrap();
    let place = ws.place_of(&ids[0], &chinese).unwrap().unwrap();
    assert_eq!(place.name.label, "East v1 zh-Hans,en");
    assert_eq!(
        (place.version.as_str(), place.language.as_str()),
        ("1", "zh-Hans,en")
    );

    let next = Fake::new(0.0).version("2");
    assert_eq!(label(&ws, &ids[0]).as_deref(), Some("East v1 en"));
    assert_eq!(pass(&ws, &next).cells, 1);
    assert_eq!(label(&ws, &ids[0]).as_deref(), Some("East v2 en"));
    assert_eq!(cached(&ws), 2, "one row for each language");
}

/// What an edit does to the cache: a moved asset leaves nothing behind, and one that comes to a
/// straddling cell queues it.
#[test]
fn an_edit_forgets_the_old_place_and_queues_the_new_one() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = workspace(
        &lib,
        &[
            (10.0, BORDER - 0.0001),
            (50.0, 60.0),
            (50.0, 60.0),
            (50.0, 61.0),
        ],
    );
    let fake = Fake::new(BORDER);
    pass(&ws, &fake);

    ws.set_caption(&ids[0], "x").unwrap();
    assert_eq!(
        pass(&ws, &fake).cells,
        0,
        "an edit elsewhere queues nothing"
    );

    ws.set_location(&ids[1], 10.0, BORDER + 0.0001, GpsDatum::Wgs84)
        .unwrap();
    assert_eq!(
        label(&ws, &ids[1]),
        None,
        "not named yet, and never its neighbour's name"
    );
    assert_eq!(pass(&ws, &fake).cells, 1);
    assert_eq!(label(&ws, &ids[1]).as_deref(), Some("East v1 en"));
    assert_eq!(label(&ws, &ids[0]).as_deref(), Some("West v1 en"));

    ws.set_location(&ids[2], 50.0, 61.0, GpsDatum::Wgs84)
        .unwrap();
    assert_eq!(
        label(&ws, &ids[2]).as_deref(),
        Some("East v1 en"),
        "a uniform cell names it"
    );
    assert_eq!(pass(&ws, &fake).cells, 0);
}

/// C3: a hidden or trashed asset has no name, and the last one to leave takes the cell's with it.
#[test]
fn hidden_and_trashed_assets_are_not_cached() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = workspace(&lib, &[(50.0, 60.0), (50.0, 60.0), (10.0, BORDER - 0.0001)]);
    pass(&ws, &Fake::new(BORDER));
    ws.set_hidden(&ids[0], true).unwrap();
    assert_eq!(label(&ws, &ids[0]), None);
    assert_eq!(label(&ws, &ids[1]).as_deref(), Some("East v1 en"));
    ws.soft_delete(&ids[1], 30).unwrap();
    ws.set_hidden(&ids[2], true).unwrap();
    assert_eq!(cached(&ws), 0);
    assert_eq!(pass(&ws, &Fake::new(BORDER)).cells, 0);

    ws.set_hidden(&ids[0], false).unwrap();
    assert_eq!(pass(&ws, &Fake::new(BORDER)).cells, 1);
    assert!(label(&ws, &ids[0]).is_some());
}

/// C2: dropping the table loses nothing a pass does not bring back.
#[test]
fn a_rebuild_empties_the_cache_and_a_pass_fills_it_again() {
    let lib = TempDir::new().unwrap();
    let (ws, ids) = workspace(&lib, &[(10.0, 20.0)]);
    pass(&ws, &Fake::new(0.0));
    rebuild_index(&ws.library).unwrap();
    assert_eq!(label(&ws, &ids[0]), None);
    assert_eq!(pass(&ws, &Fake::new(0.0)).cells, 1);
    assert_eq!(label(&ws, &ids[0]).as_deref(), Some("East v1 en"));
}

fn files_with(root: &Path, needle: &[u8]) -> BTreeSet<String> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(std::result::Result::ok)
        .filter(|e| e.file_type().is_file())
        .filter(|e| {
            let bytes = std::fs::read(e.path()).unwrap();
            bytes.windows(needle.len()).any(|w| w == needle)
        })
        .map(|e| {
            let path = e.path().strip_prefix(root).unwrap();
            path.to_string_lossy().into_owned()
        })
        .collect()
}

/// C2: a name is in the catalog and nowhere else: no file of the library holds it, a sidecar is
/// unchanged by a pass, and a restored backup has none.
#[test]
fn a_name_reaches_no_sidecar_and_no_backup() {
    let lib = TempDir::new().unwrap();
    let (ws, ids) = workspace(&lib, &[(10.0, 20.0)]);
    let before = ws.asset(&ids[0]).unwrap().sidecar.clone();
    pass(&ws, &Fake::new(0.0));
    assert_eq!(ws.asset(&ids[0]).unwrap().sidecar, before);
    for file in files_with(lib.path(), b"East v1") {
        assert!(
            file.starts_with("index/library.sqlite"),
            "{file} holds a place name"
        );
    }

    let out = TempDir::new().unwrap();
    let archive = out.path().join("backup");
    ws.export_backup_with_params(&archive, b"backup", FAST_PARAMS)
        .unwrap();
    let other = TempDir::new().unwrap();
    let mut restored = Workspace::create_from_master(
        other.path(),
        b"device b",
        FAST_PARAMS,
        MasterKey::from_bytes(*ws.account.master.as_bytes()),
        ws.user_id(),
        &ws.sealed_identity(),
    )
    .unwrap();
    restored.extend_account_directory(&ws.directory).unwrap();
    restored
        .import_backup(&archive, b"backup", &ws.exporter_verifying_key())
        .unwrap();
    assert!(restored.asset(&ids[0]).is_some());
    assert_eq!(cached(&restored), 0);
    assert!(files_with(other.path(), b"East v1").is_empty());
}

/// The real geocoder: outside a straddle, the name a cell gives is the name every point of it has.
#[test]
fn per_cell_names_equal_per_asset_names() {
    let geocoder = OfflineGeocoder::bundled().unwrap();
    // Borders, coasts and the antimeridian, where a cell is most likely to be wrong.
    let around = [
        (47.5596, 7.5886),
        (51.4406, 4.9301),
        (22.2855, 114.1577),
        (43.5, -78.0),
        (-16.8, 179.99),
        (40.66, -74.04),
    ];
    let lib = TempDir::new().unwrap();
    let places: Vec<(f64, f64)> = around
        .iter()
        .flat_map(|&(lat, lon)| {
            (0..12).map(move |i| {
                let turn = f64::from(i) * 2.399_963;
                let out = 0.002 * f64::from(i);
                let lon: f64 = lon + out * turn.cos();
                (
                    lat + out * turn.sin(),
                    if lon > 180.0 { lon - 360.0 } else { lon },
                )
            })
        })
        .collect();
    let (ws, ids) = workspace(&lib, &places);
    let done = pass(&ws, &geocoder);
    assert!(
        0 < done.straddling && done.straddling < done.cells,
        "{done:?}"
    );
    for (id, (lat, lon)) in ids.iter().zip(places) {
        let exact = geocoder.point(lat, lon, &english()).unwrap();
        let stored = ws.place_of(id, &english()).unwrap().map(|p| p.name);
        // `PlaceName` prints nothing, so a failure says where by its fields.
        assert_eq!(
            stored.as_ref().map(|n| &n.label),
            exact.as_ref().map(|n| &n.label),
            "{lat}, {lon}"
        );
        assert!(stored == exact, "{lat}, {lon}");
    }
}
