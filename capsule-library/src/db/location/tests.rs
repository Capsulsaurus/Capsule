use capsule_core::domain::GpsDatum;

use super::*;

fn row(lat: f64, lon: f64) -> LocationRow {
    LocationRow {
        location: Wgs84Location::normalize(lat, lon, GpsDatum::Wgs84).unwrap(),
        capture_utc: 7,
    }
}

const EVERYWHERE: RangeInclusive<u64> = 0..=(1 << 36) - 1;

#[test]
fn a_location_is_replaced_removed_and_cleared() {
    let db = DatabaseDriver::open_in_memory().unwrap();
    let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
    db.replace_location(&a, Some(&row(1.0, 2.0))).unwrap();
    db.replace_location(&b, Some(&row(3.0, 4.0))).unwrap();
    db.replace_location(&a, Some(&row(-5.25, 6.5))).unwrap();
    assert_eq!(db.location_rows().unwrap().len(), 2);

    let cell = row(-5.25, 6.5).location.cell().id();
    let here = |cell| std::iter::once(cell..=cell).collect::<Vec<_>>();
    assert_eq!(db.locations_in(&here(cell)).unwrap(), [(a, -5.25, 6.5)]);

    db.replace_location(&a, None).unwrap();
    assert_eq!(db.locations_in(&[EVERYWHERE]).unwrap(), [(b, 3.0, 4.0)]);
    db.clear_locations().unwrap();
    assert_eq!(db.location_rows().unwrap().len(), 0);
}

#[test]
fn hiding_trashing_and_purging_an_asset_drop_its_location() {
    let db = DatabaseDriver::open_in_memory().unwrap();
    let drops: [fn(&DatabaseDriver, &str) -> rusqlite::Result<()>; 3] = [
        |db, id| db.update_asset_hidden(id, true),
        |db, id| db.soft_delete(id, 1),
        DatabaseDriver::purge_asset,
    ];
    for drop_row in drops {
        let id = Uuid::now_v7();
        db.replace_location(&id, Some(&row(1.0, 2.0))).unwrap();
        db.update_asset_hidden(&id.to_string(), false).unwrap();
        assert_eq!(
            db.location_rows().unwrap().len(),
            1,
            "unhiding removes nothing"
        );
        drop_row(&db, &id.to_string()).unwrap();
        assert_eq!(db.location_rows().unwrap().len(), 0);
    }
}

#[test]
fn a_location_query_seeks_the_cell_index() {
    let db = DatabaseDriver::open_in_memory().unwrap();
    let plan: String = db
        .connection()
        .query_row(
            &format!("EXPLAIN QUERY PLAN {LOCATIONS_IN_SQL}"),
            params![0, 1],
            |r| r.get("detail"),
        )
        .unwrap();
    assert!(
        plan.contains("SEARCH") && plan.contains("idx_asset_locations_cell"),
        "{plan}"
    );
}
