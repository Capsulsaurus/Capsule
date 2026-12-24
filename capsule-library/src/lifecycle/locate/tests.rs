use std::collections::BTreeMap;

use capsule_core::domain::GpsDatum;
use capsule_core::sidecar::GpsTerm;
use capsule_core::sidecar::sidecar_v1::{Gps, GpsSource, SidecarV1};
use proptest::prelude::*;
use rusqlite::Connection;
use tempfile::TempDir;

use super::super::{FAST_PARAMS, fast_workspace};
use super::*;
use crate::library::{open_library, rebuild_index};

const PARIS: (f64, f64) = (48.8584, 2.2945);

/// A workspace with `n` imported assets, none located.
fn workspace(lib: &TempDir, n: u8) -> (Workspace, Vec<Uuid>) {
    let src = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("A").unwrap();
    let ids = (0..n)
        .map(|i| {
            let path = src.path().join(format!("{i}.jpg"));
            std::fs::write(&path, [0xFF, 0xD8, 0xFF, i]).unwrap();
            ws.import_asset(album, &path).unwrap()
        })
        .collect();
    (ws, ids)
}

fn near(at: (f64, f64), radius_m: f64) -> LocationQuery {
    LocationQuery::Near(GeoDisc::new(at.0, at.1, radius_m).unwrap())
}

fn set(ids: &[Uuid]) -> HashSet<Uuid> {
    ids.iter().copied().collect()
}

/// Every column of every index row, so a comparison cannot miss one.
type Rows = BTreeMap<Vec<u8>, (i64, u64, u64, bool, i64)>;

fn rows(root: &TempDir) -> Rows {
    let conn = Connection::open(root.path().join("index/library.sqlite")).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT uuid, cell, latitude, longitude, approximate, capture_utc FROM asset_locations",
        )
        .unwrap();
    stmt.query_map([], |r| {
        let bits = |v: f64| v.to_bits();
        Ok((
            r.get(0)?,
            (
                r.get(1)?,
                bits(r.get(2)?),
                bits(r.get(3)?),
                r.get(4)?,
                r.get(5)?,
            ),
        ))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

#[test]
fn every_edit_keeps_the_index_in_step_and_a_rebuild_reproduces_it() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = workspace(&lib, 6);
    for (i, id) in ids.iter().enumerate().take(5) {
        let datum = if i == 1 {
            GpsDatum::Gcj02
        } else {
            GpsDatum::Wgs84
        };
        ws.set_location(id, 39.9, 116.4, datum).unwrap();
    }
    let world = LocationQuery::Within(GeoBox::new(-90.0, -180.0, 90.0, 180.0).unwrap());
    assert_eq!(ws.assets_at(world).unwrap(), set(&ids[..5]));

    ws.set_location(&ids[0], PARIS.0, PARIS.1, GpsDatum::Wgs84)
        .unwrap();
    assert_eq!(ws.assets_at(near(PARIS, 50.0)).unwrap(), set(&ids[..1]));

    ws.set_hidden(&ids[1], true).unwrap();
    ws.soft_delete(&ids[2], 30).unwrap();
    assert_eq!(
        ws.assets_at(world).unwrap(),
        set(&[ids[0], ids[3], ids[4]]),
        "a hidden or trashed asset is nowhere"
    );
    ws.set_hidden(&ids[1], false).unwrap();
    ws.restore(&ids[2]).unwrap();
    assert_eq!(ws.assets_at(world).unwrap(), set(&ids[..5]));

    ws.clear_location(&ids[3]).unwrap();
    ws.soft_delete(&ids[4], 0).unwrap();
    ws.purge(&ids[4]).unwrap();
    assert_eq!(ws.assets_at(world).unwrap(), set(&ids[..3]));
    drop(ws);

    let written = rows(&lib);
    assert_eq!(written.len(), 3);
    assert_eq!(written.values().filter(|r| r.3).count(), 1, "one GCJ-02");
    std::fs::remove_file(lib.path().join("index/library.sqlite")).unwrap();
    let library = open_library(lib.path()).unwrap();
    rebuild_index(&library).unwrap();
    library.close().unwrap();
    assert_eq!(rows(&lib), written);
}

/// A rebuild forgets an asset whose files are gone, rather than keep placing it.
#[test]
fn a_rebuild_drops_rows_with_no_sidecar() {
    let lib = TempDir::new().unwrap();
    let (ws, _) = workspace(&lib, 1);
    let ghost = LocationRow {
        location: Wgs84Location::normalize(1.0, 1.0, GpsDatum::Wgs84).unwrap(),
        capture_utc: 0,
    };
    ws.library
        .db
        .replace_location(&Uuid::now_v7(), Some(&ghost))
        .unwrap();
    rebuild_index(&ws.library).unwrap();
    assert_eq!(ws.library.db.location_rows().unwrap().len(), 0);
}

/// The upgrade: a v8 catalog has the assets and no location index. Opening the workspace fills it.
#[test]
fn opening_a_v8_library_fills_the_index() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = workspace(&lib, 3);
    for id in &ids[..2] {
        ws.set_location(id, PARIS.0, PARIS.1, GpsDatum::Wgs84)
            .unwrap();
    }
    drop(ws);
    let before = rows(&lib);
    Connection::open(lib.path().join("index/library.sqlite"))
        .unwrap()
        .execute_batch("DROP TABLE asset_locations; PRAGMA user_version = 8;")
        .unwrap();

    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.assets_at(near(PARIS, 10.0)).unwrap(), set(&ids[..2]));
    drop(ws);
    assert_eq!(rows(&lib), before);
}

/// A crash between a sidecar's rename and the catalog write leaves the old row behind. The number
/// of rows is right, so only comparing the rows themselves finds it.
#[test]
fn reopening_repairs_rows_that_disagree_with_the_sidecars() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = workspace(&lib, 4);
    for id in &ids[..3] {
        ws.set_location(id, PARIS.0, PARIS.1, GpsDatum::Wgs84)
            .unwrap();
    }
    drop(ws);
    let correct = rows(&lib);
    let key = |id: &Uuid| id.as_bytes().to_vec();

    let conn = Connection::open(lib.path().join("index/library.sqlite")).unwrap();
    for (sql, id) in [
        (
            "UPDATE asset_locations SET cell = 0, latitude = 1.0 WHERE uuid = ?1",
            &ids[0],
        ),
        (
            "UPDATE asset_locations SET capture_utc = 7 WHERE uuid = ?1",
            &ids[1],
        ),
        // One row lost and one that should not exist: the count still matches.
        (
            "UPDATE asset_locations SET uuid = zeroblob(16) WHERE uuid = ?1",
            &ids[2],
        ),
    ] {
        assert_eq!(conn.execute(sql, [key(id)]).unwrap(), 1, "{sql}");
    }
    drop(conn);
    assert_eq!(rows(&lib).len(), correct.len());

    drop(Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap());
    assert_eq!(rows(&lib), correct);
}

#[test]
fn both_filters_must_match() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = workspace(&lib, 3);
    for (id, lon) in ids.iter().zip([0.0, 0.01, 1.0]) {
        ws.set_location(id, 0.0, lon, GpsDatum::Wgs84).unwrap();
    }
    let area = GeoBox::new(-1.0, 0.005, 1.0, 2.0).unwrap();
    for (radius_m, want) in [(5_000.0, &ids[1..2]), (20_000_000.0, &ids[1..])] {
        let disc = GeoDisc::new(0.0, 0.0, radius_m).unwrap();
        let both = LocationQuery::new(Some(area), Some(disc)).unwrap();
        assert_eq!(ws.assets_at(both).unwrap(), set(want), "{radius_m}");
    }
    assert_eq!(LocationQuery::new(None, None), None);
}

/// Points and edges crowd where a grid goes wrong: the antimeridian, both poles, the Mercator
/// limit, and the box GCJ-02 is shifted in.
fn place() -> impl Strategy<Value = (f64, f64)> {
    prop_oneof![
        (-90.0..=90.0f64, -180.0..=180.0f64),
        (
            -1.0..=1.0f64,
            prop_oneof![179.5..=180.0f64, -180.0..=-179.5f64]
        ),
        (
            prop_oneof![84.9..=90.0f64, -90.0..=-84.9f64],
            -180.0..=180.0f64
        ),
        (20.0..=45.0f64, 75.0..=130.0f64),
        prop::sample::select(vec![
            (90.0, 10.0),
            (-90.0, -170.0),
            (0.0, 180.0),
            (0.0, -180.0)
        ]),
    ]
}

/// A real signed sidecar to vary: the oracle and the projection both read it.
fn template() -> SidecarV1 {
    let lib = TempDir::new().unwrap();
    let (ws, ids) = workspace(&lib, 1);
    ws.asset(&ids[0]).unwrap().sidecar.clone()
}

proptest! {
    /// The index answers exactly as reading every sidecar would.
    #[test]
    fn the_index_equals_brute_force(
        assets in prop::collection::vec(
            (prop::option::weighted(0.9, (place(), any::<bool>())), prop::bool::weighted(0.1), prop::bool::weighted(0.1)),
            1..60,
        ),
        (a, b, centre) in (place(), place(), place()),
        radius in prop_oneof![1.0..=200_000.0f64, 200_000.0..=20_000_000.0f64],
    ) {
        static TEMPLATE: std::sync::LazyLock<SidecarV1> = std::sync::LazyLock::new(template);
        let db = DatabaseDriver::open_in_memory().unwrap();
        let mut visible = Vec::new();
        for (i, (fix, hidden, trashed)) in assets.into_iter().enumerate() {
            let mut sidecar = TEMPLATE.clone();
            sidecar.uuid = Uuid::from_u128(i as u128 + 1);
            sidecar.gps = fix.map(|((lat, lon), china)| Gps {
                lat,
                lon,
                source: GpsSource::Exif,
                datum: if china { GpsDatum::Gcj02 } else { GpsDatum::Wgs84 }, unknown: Default::default(),
            });
            if hidden {
                let device = sidecar.device_id;
                sidecar.hidden.set(true, capsule_core::metadata::crdt::Stamp::new(1, "2026-08-01T00:00:00Z", device));
            }
            let row = LocationRow::project(&sidecar, trashed);
            db.replace_location(&sidecar.uuid, row.as_ref()).unwrap();
            if !hidden && !trashed {
                visible.push(sidecar);
            }
        }
        let area = GeoBox::new(a.0.min(b.0), a.1, a.0.max(b.0), b.1).unwrap();
        let disc = GeoDisc::new(centre.0, centre.1, radius).unwrap();
        let (within, near) = (GpsTerm::Within(area), GpsTerm::Near(disc));
        let brute = |terms: &[&GpsTerm]| -> HashSet<Uuid> {
            visible
                .iter()
                .filter(|s| terms.iter().all(|t| t.matches(s)))
                .map(|s| s.uuid)
                .collect()
        };
        prop_assert_eq!(LocationQuery::Within(area).run(&db).unwrap(), brute(&[&within]));
        prop_assert_eq!(LocationQuery::Near(disc).run(&db).unwrap(), brute(&[&near]));
        prop_assert_eq!(LocationQuery::Both(area, disc).run(&db).unwrap(), brute(&[&within, &near]));
    }
}
