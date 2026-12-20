use super::*;
use crate::places::Tier;

/// The queue query reads the cell index, not the table, however the planner is asked.
#[test]
fn the_unnamed_cells_are_distinct_in_order_and_limited() {
    let db = DatabaseDriver::open_in_memory().unwrap();
    let dataset = Dataset {
        name: "fake",
        version: "1".into(),
        tier: Tier::Bundled,
    };
    for (i, leaf) in [0x35_i64, 0x30, 0x10, 0x11, 0x1F, 0x90]
        .into_iter()
        .enumerate()
    {
        db.conn
            .execute(
                "INSERT INTO asset_locations VALUES (?1, ?2, 0.0, 0.0, 0, 0)",
                params![Uuid::from_u128(i as u128).as_bytes(), leaf],
            )
            .unwrap();
    }
    let cells = |from, limit| db.unnamed_cells(from, "en", &dataset, limit).unwrap();
    assert_eq!(cells(0, 10), [1, 3, 9]);
    assert_eq!(cells(0, 2), [1, 3]);
    assert_eq!(cells(4, 10), [9]);
    assert_eq!(db.count_unnamed_cells("en", &dataset).unwrap(), 3);

    let three = GridCell::new(CELL_LEVEL, 3).unwrap();
    let rows = [(NameKey::Cell(three), NameEntry::Named(None))];
    db.replace_place_names(three, "en", &dataset, &rows)
        .unwrap();
    db.replace_place_names(three, "en", &dataset, &rows)
        .unwrap();
    assert_eq!(cells(0, 10), [1, 9]);
    assert_eq!(db.unnamed_cells(0, "fr", &dataset, 10).unwrap(), [1, 3, 9]);
}
