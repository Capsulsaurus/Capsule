//! The CLI database migrator: a fresh create, the adoption of a sea-orm database in place, the
//! refusals that leave a database untouched, and the peering triggers holding on both paths.

use std::fmt::Write as _;

use sha2::{Digest, Sha256};

use super::*;

/// SHA-256 (hex) of each shipped step's rendering, parallel to [`STEPS`]. Append only.
const STEP_FINGERPRINTS: &[&str] = &[
    "305f683eb803a3c66af88948bf388571eedefc87b9ced828d2b4c743dce1a226",
    "6d8664762888e8677fd8801a3c2d537847e176fb2dfe68b2371ab7d4066ffb00",
    "57c48ee34e6023aca54a0550f97e39ad789ff7cebfae02e2eef7c67b08ea6bcf",
    "ca7d549aa6770971ea8e2dc8cc84f1d4cdd9d85c6154e5e2afb61804f1d5d049",
    "654ddc54c5e30c5d574f35518de795884f0574870e3d840e2cc1e310dfbd6b39",
    "c6952ee7231c6d354532d8561fce145eac32221cf7d7dbfdaf444117fbd456aa",
    "3d49fcc62cc42e52818d6f575066449c27a10b69e637efad5922442b02c159a6",
    "0e8cc8c39c9e50ed1c3be08e482fac42fcdf989a7c550b950ffca1dcd318132e",
];

fn render(step: &Step) -> String {
    let mut out = format!("{}->{} {}\n", step.from, step.to, step.name);
    for ddl in step.ddl {
        match ddl {
            Ddl::Always(sql) => writeln!(out, "A|{sql}").expect("writing to a String"),
            Ddl::IfColumnMissing { table, column, sql } => {
                writeln!(out, "M|{table}.{column}|{sql}").expect("writing to a String");
            }
        }
    }
    out
}

fn fingerprint(step: &Step) -> String {
    hex::encode(Sha256::digest(render(step).as_bytes()))
}

#[test]
fn shipped_steps_are_immutable() {
    assert_eq!(
        STEPS.len(),
        STEP_FINGERPRINTS.len(),
        "a step was added without its fingerprint, or a fingerprint without its step"
    );
    for (step, expected) in STEPS.iter().zip(STEP_FINGERPRINTS) {
        assert_eq!(
            &fingerprint(step),
            expected,
            "step {} was edited after it shipped; add a new step instead",
            step.name
        );
    }
}

#[test]
fn steps_form_a_contiguous_chain_to_the_current_version() {
    for (idx, step) in STEPS.iter().enumerate() {
        assert_eq!(step.from, idx as u32);
        assert_eq!(step.to, step.from + 1);
    }
    assert_eq!(STEPS.last().map(|s| s.to), Some(SCHEMA_VERSION));
}

fn memory() -> Connection {
    Connection::open_in_memory().expect("an in-memory database")
}

fn tables(conn: &Connection) -> Vec<String> {
    user_tables(conn).expect("lists tables")
}

fn triggers(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' ORDER BY name")
        .expect("prepares");
    stmt.query_map([], |row| row.get(0))
        .expect("queries")
        .collect::<Result<_, _>>()
        .expect("reads")
}

fn indexes(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%' \
             ORDER BY name",
        )
        .expect("prepares");
    stmt.query_map([], |row| row.get(0))
        .expect("queries")
        .collect::<Result<_, _>>()
        .expect("reads")
}

const CURRENT_TABLES: &[&str] = &[
    "peering_floor",
    "peering_tombstones",
    "sync_completed",
    "sync_cursor",
    "sync_marks",
    "synced_assets",
    "synced_held",
];

const CURRENT_TRIGGERS: &[&str] = &[
    "peering_floor_insert_never_lowers",
    "peering_floor_never_deleted",
    "peering_floor_never_lowers",
    "peering_tombstones_never_deleted",
    "peering_tombstones_never_updated",
];

/// The floor and tombstone triggers refuse what they refuse.
fn assert_triggers_hold(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO peering_floor VALUES ('d', 5);
         INSERT INTO peering_tombstones VALUES ('a', '2026-01-01T00:00:00Z');",
    )
    .expect("writes");
    conn.execute("INSERT INTO peering_floor VALUES ('d', 3)", [])
        .expect("a lower insert is skipped, not an error");
    let floor: i64 = conn
        .query_row(
            "SELECT directory_version FROM peering_floor WHERE device_id = 'd'",
            [],
            |row| row.get(0),
        )
        .expect("reads");
    assert_eq!(floor, 5);
    assert!(
        conn.execute("UPDATE peering_floor SET directory_version = 1", [])
            .is_err()
    );
    assert!(conn.execute("DELETE FROM peering_floor", []).is_err());
    assert!(conn.execute("DELETE FROM peering_tombstones", []).is_err());
    assert!(
        conn.execute("UPDATE peering_tombstones SET recorded_at = 'x'", [])
            .is_err()
    );
}

#[test]
fn a_fresh_database_gets_the_current_schema_and_stamp() {
    let mut conn = memory();
    let outcome = migrate(&mut conn).expect("migrates");
    assert_eq!(
        outcome,
        Outcome {
            from: 0,
            to: SCHEMA_VERSION,
            adopted: false,
            applied: STEPS.iter().map(|step| step.name).collect(),
        }
    );
    assert_eq!(read_user_version(&conn).expect("reads"), SCHEMA_VERSION);
    assert_eq!(tables(&conn), CURRENT_TABLES);
    assert_eq!(triggers(&conn), CURRENT_TRIGGERS);
    assert_eq!(
        indexes(&conn),
        ["idx_synced_assets_album_id", "idx_synced_assets_tombstoned"]
    );
    assert!(has_column(&conn, "synced_assets", "retention_until").expect("reads"));
    assert_triggers_hold(&conn);
}

#[test]
fn a_current_database_is_reopened_without_a_write() {
    let mut conn = memory();
    migrate(&mut conn).expect("migrates");
    conn.execute("INSERT INTO sync_cursor (id, cursor) VALUES (0, x'01')", [])
        .expect("writes");
    let outcome = migrate(&mut conn).expect("reopens");
    assert!(outcome.applied.is_empty());
    assert!(!outcome.adopted);
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM sync_cursor", [], |row| row.get(0))
        .expect("reads");
    assert_eq!(count, 1);
}

/// A version-1 database keeps its rows, with no epoch and no head, not verified. Its cursor goes
/// back to the start under a resync, so each asset is served again and judged.
#[test]
fn a_version_one_sync_store_gains_its_continuity_columns_with_its_data() {
    let mut conn = memory();
    for ddl in STEP_0_TO_1.ddl {
        let (Ddl::Always(sql) | Ddl::IfColumnMissing { sql, .. }) = ddl;
        conn.execute_batch(sql).expect("builds version 1");
    }
    conn.execute_batch(
        "INSERT INTO sync_cursor VALUES (0, x'0102');
         INSERT INTO synced_assets VALUES ('YQ==', 'Yg==', 7, 'deleted', 1, 1, 9);
         PRAGMA user_version = 1;",
    )
    .expect("writes version 1 rows");
    let outcome = migrate(&mut conn).expect("migrates");
    assert_eq!(
        outcome.applied,
        STEPS[1..].iter().map(|step| step.name).collect::<Vec<_>>()
    );
    let cursor: (Vec<u8>, Option<i64>, bool) = conn
        .query_row(
            "SELECT cursor, epoch, resyncing FROM sync_cursor",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("reads");
    assert_eq!(
        cursor,
        (Vec::new(), None, true),
        "the feed is drained again, so every asset is judged"
    );
    let asset: (i64, bool, Option<i64>, Option<Vec<u8>>) = conn
        .query_row(
            "SELECT sync_seq, tombstoned, retention_until, head FROM synced_assets",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("reads");
    assert_eq!(asset, (0, true, Some(9), None));
    let verified: bool = conn
        .query_row("SELECT verified FROM synced_assets", [], |row| row.get(0))
        .expect("reads");
    assert!(!verified, "nothing verified it, so it is not listed");
}

/// A version-4 database keeps its held entry, marked where a newer version made it, and the highest
/// position of each album.
#[test]
fn a_version_four_held_entry_and_the_marks_are_kept() {
    for (reason, newer) in [("newer_version", true), ("awaiting_keys", false)] {
        let mut conn = memory();
        for step in &STEPS[..4] {
            let tx = conn.transaction().expect("begins");
            apply_step(&tx, step).expect("applies");
            tx.commit().expect("commits");
        }
        conn.execute(
            "INSERT INTO synced_assets (asset_id, album_id, sync_seq, kind, original_held, tombstoned) \
             VALUES ('YQ==', 'Yg==', 7, 'created', 1, 0)",
            [],
        )
        .expect("writes");
        conn.execute(
            "INSERT INTO synced_held VALUES ('YQ==', 'Yg==', 9, 'created', 1, NULL, x'0a', \
             'pending', ?1, 'why', 5)",
            [reason],
        )
        .expect("writes");
        conn.execute_batch("PRAGMA user_version = 4;")
            .expect("stamps");
        migrate(&mut conn).expect("migrates");
        let held: (Vec<u8>, String, Option<i64>, bool, bool) = conn
            .query_row(
                "SELECT record, reason, waiting_since, newer, passed FROM synced_held",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("reads");
        assert_eq!(held, (vec![0x0a], reason.to_owned(), Some(5), newer, false));
        let mark: (String, i64) = conn
            .query_row("SELECT album_id, sync_seq FROM sync_marks", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("reads");
        assert_eq!(mark, ("Yg==".to_owned(), 9));
    }
}

/// The shape the sea-orm migrations left, as their SQLite DDL rendered it, with data in every
/// table that matters.
fn sea_orm_database(listed: &[&str]) -> Connection {
    let conn = memory();
    conn.execute_batch(
        r#"
        CREATE TABLE seaql_migrations ("version" varchar NOT NULL PRIMARY KEY, "applied_at" bigint NOT NULL);
        CREATE TABLE IF NOT EXISTS "profiles" ("id" char(21) NOT NULL PRIMARY KEY, "username" varchar(64) NOT NULL, "name" varchar NOT NULL);
        CREATE INDEX IF NOT EXISTS "idx_username" ON "profiles" ("username");
        CREATE TABLE IF NOT EXISTS "albums" ("id" char(21) NOT NULL PRIMARY KEY, "owner_id" char(21) NOT NULL, "name" varchar NOT NULL, "description" text NOT NULL, "created_at" timestamp_with_timezone_text NOT NULL DEFAULT CURRENT_TIMESTAMP, "modified_at" timestamp_with_timezone_text NOT NULL DEFAULT CURRENT_TIMESTAMP, "deleted_at" timestamp_with_timezone_text NULL, CONSTRAINT "fk_albums_owner_id" FOREIGN KEY ("owner_id") REFERENCES "profiles" ("id") ON DELETE RESTRICT);
        CREATE INDEX IF NOT EXISTS "idx_owner_id" ON "albums" ("owner_id");
        CREATE INDEX IF NOT EXISTS "idx_name" ON "albums" ("name");
        CREATE TABLE IF NOT EXISTS "assets" ("id" char(21) NOT NULL PRIMARY KEY, "owner_id" char(21) NOT NULL, "album_id" char(21) NULL, "width" integer NOT NULL, "height" integer NOT NULL, "date" timestamp_with_timezone_text NOT NULL, "uploaded_at" timestamp_with_timezone_text NOT NULL, "modified_at" timestamp_with_timezone_text NOT NULL, "deleted_at" timestamp_with_timezone_text NULL);
        CREATE INDEX IF NOT EXISTS "idx_album_id" ON "assets" ("album_id");
        CREATE TABLE IF NOT EXISTS "sync_cursor" ("id" integer NOT NULL PRIMARY KEY, "cursor" blob NOT NULL);
        CREATE TABLE IF NOT EXISTS "synced_assets" ("asset_id" varchar NOT NULL PRIMARY KEY, "album_id" varchar NOT NULL, "sync_seq" bigint NOT NULL, "kind" varchar NOT NULL, "original_held" boolean NOT NULL, "tombstoned" boolean NOT NULL);
        CREATE INDEX IF NOT EXISTS "idx_synced_assets_album_id" ON "synced_assets" ("album_id");
        CREATE INDEX IF NOT EXISTS "idx_synced_assets_tombstoned" ON "synced_assets" ("tombstoned");
        INSERT INTO sync_cursor VALUES (0, x'0102');
        INSERT INTO synced_assets VALUES ('YQ==', 'Yg==', 7, 'created', 1, 0);
        "#,
    )
    .expect("builds the sea-orm tables");
    if listed.contains(&"m20261023_000000_peering_state") {
        conn.execute_batch(PEERING_STATE)
            .expect("builds the peering tables");
        conn.execute_batch(
            "INSERT INTO peering_floor VALUES ('dev', 9);
             INSERT INTO peering_tombstones VALUES ('t', '2026-01-01T00:00:00Z');",
        )
        .expect("writes peering state");
    }
    if listed.contains(&SEAQL_RETENTION) {
        conn.execute_batch(SYNC_RETENTION)
            .expect("adds the retention column");
        conn.execute("UPDATE synced_assets SET retention_until = 42", [])
            .expect("writes");
    }
    for (applied_at, version) in listed.iter().enumerate() {
        conn.execute(
            "INSERT INTO seaql_migrations VALUES (?1, ?2)",
            rusqlite::params![version, applied_at as i64],
        )
        .expect("lists a migration");
    }
    conn
}

const ALL_SEAQL: &[&str] = &[
    "m20250718_000000_initialize",
    "m20260710_000000_sync_store",
    "m20261023_000000_peering_state",
    "m20261024_000000_sync_retention",
];

#[test]
fn a_sea_orm_database_is_adopted_in_place_with_its_data() {
    let mut conn = sea_orm_database(ALL_SEAQL);
    let outcome = migrate(&mut conn).expect("adopts");
    assert!(outcome.adopted);
    assert_eq!(outcome.to, SCHEMA_VERSION);
    assert_eq!(read_user_version(&conn).expect("reads"), SCHEMA_VERSION);
    assert_eq!(
        tables(&conn),
        CURRENT_TABLES,
        "the dormant tables and seaql_migrations are gone"
    );
    assert_eq!(triggers(&conn), CURRENT_TRIGGERS);

    let floor: i64 = conn
        .query_row(
            "SELECT directory_version FROM peering_floor WHERE device_id = 'dev'",
            [],
            |row| row.get(0),
        )
        .expect("the floor survives");
    assert_eq!(floor, 9);
    let tombstone: String = conn
        .query_row("SELECT asset_id FROM peering_tombstones", [], |row| {
            row.get(0)
        })
        .expect("the tombstone survives");
    assert_eq!(tombstone, "t");
    let (seq, held, retention): (i64, bool, Option<i64>) = conn
        .query_row(
            "SELECT sync_seq, original_held, retention_until FROM synced_assets",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the synced asset survives");
    assert_eq!((seq, held, retention), (0, true, Some(42)));
    let cursor: Vec<u8> = conn
        .query_row("SELECT cursor FROM sync_cursor WHERE id = 0", [], |row| {
            row.get(0)
        })
        .expect("the cursor row survives");
    assert!(cursor.is_empty(), "the feed is drained again");

    assert_triggers_hold(&conn);
    let again = migrate(&mut conn).expect("reopens");
    assert!(!again.adopted && again.applied.is_empty());
}

#[test]
fn a_sea_orm_database_an_older_build_left_short_is_completed() {
    let mut conn = sea_orm_database(&ALL_SEAQL[..2]);
    let outcome = migrate(&mut conn).expect("adopts");
    assert!(outcome.adopted);
    assert_eq!(tables(&conn), CURRENT_TABLES);
    assert_eq!(triggers(&conn), CURRENT_TRIGGERS);
    assert!(has_column(&conn, "synced_assets", "retention_until").expect("reads"));
    assert_triggers_hold(&conn);
}

/// A refusal leaves every table, row and the stamp exactly as they were.
fn assert_untouched(conn: &Connection, tables_before: &[String], version: u32) {
    assert_eq!(tables(conn), tables_before);
    assert_eq!(read_user_version(conn).expect("reads"), version);
}

#[test]
fn a_sea_orm_database_listing_an_unknown_migration_is_refused_untouched() {
    let mut conn = sea_orm_database(ALL_SEAQL);
    conn.execute(
        "INSERT INTO seaql_migrations VALUES ('m20270101_000000_future', 9)",
        [],
    )
    .expect("lists a future migration");
    let before = tables(&conn);
    let error = migrate(&mut conn).expect_err("refused");
    assert!(
        matches!(&error, MigrationError::UnknownSeaOrmMigration { migration } if migration == "m20270101_000000_future"),
        "{error}"
    );
    assert_untouched(&conn, &before, 0);
}

#[test]
fn a_sea_orm_database_missing_a_listed_table_is_refused_untouched() {
    let mut conn = sea_orm_database(ALL_SEAQL);
    conn.execute_batch("DROP TABLE peering_floor;")
        .expect("drops");
    let before = tables(&conn);
    let error = migrate(&mut conn).expect_err("refused");
    assert!(
        matches!(&error, MigrationError::AdoptionIncomplete { missing, .. } if missing == "peering_floor"),
        "{error}"
    );
    assert_untouched(&conn, &before, 0);
}

#[test]
fn a_newer_database_is_refused_untouched() {
    let mut conn = memory();
    migrate(&mut conn).expect("migrates");
    conn.execute_batch(&format!("PRAGMA user_version = {};", SCHEMA_VERSION + 1))
        .expect("stamps");
    let before = tables(&conn);
    let error = migrate(&mut conn).expect_err("refused");
    assert!(
        matches!(error, MigrationError::TooNew { found, supported } if found == SCHEMA_VERSION + 1 && supported == SCHEMA_VERSION)
    );
    assert_untouched(&conn, &before, SCHEMA_VERSION + 1);
}

#[test]
fn an_unstamped_database_with_unknown_tables_is_refused_untouched() {
    let mut conn = memory();
    conn.execute_batch("CREATE TABLE stranger (x INTEGER);")
        .expect("creates");
    let error = migrate(&mut conn).expect_err("refused");
    assert!(matches!(error, MigrationError::Unrecognised { .. }));
    assert_untouched(&conn, &["stranger".to_owned()], 0);
}
