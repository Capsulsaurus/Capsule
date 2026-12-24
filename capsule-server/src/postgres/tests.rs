use server_migration::MigratorTrait as _;

use super::{
    CHECKSUM_LEDGER, EXPECTED_MIGRATIONS, ExpectedMigration, PostgresError, assert_schema_current,
    check_applied, check_checksums, testing,
};

/// The compiled-in list is the migration crate's list, names and checksums both.
///
/// `capsule-server` cannot link the migrator in a normal build, so the list it refuses to
/// boot on is a copy. This is the assertion that keeps the copy honest — and it needs no
/// container, so it runs on every ordinary test pass. A failure prints the list to paste.
#[test]
fn the_expected_migrations_are_the_migrations_that_exist() {
    let defined: Vec<String> = server_migration::Migrator::migrations()
        .iter()
        .map(|migration| migration.name().to_owned())
        .collect();
    let checksums = server_migration::checksums();
    assert_eq!(
        checksums.iter().map(|(name, _)| name).collect::<Vec<_>>(),
        defined.iter().collect::<Vec<_>>(),
        "the migration crate's checksums are its migrations'"
    );
    let compiled: Vec<(String, String)> = EXPECTED_MIGRATIONS
        .iter()
        .map(|migration| (migration.name.to_owned(), migration.checksum.to_owned()))
        .collect();
    let paste = checksums
        .iter()
        .fold(String::new(), |mut paste, (name, checksum)| {
            use std::fmt::Write as _;
            let _ = write!(
                paste,
                "    ExpectedMigration {{\n        name: \"{name}\",\n        checksum: \
                 \"{checksum}\",\n    }},\n"
            );
            paste
        });
    assert_eq!(
        compiled, checksums,
        "`postgres::EXPECTED_MIGRATIONS` is what `serve` refuses to boot without; it has \
             drifted from `capsule-server-migration`. If a migration was *added*, replace the \
             list with:\n{paste}\nIf an applied migration was *edited*, revert the edit and add \
             a new migration instead."
    );
}

#[test]
fn the_checksum_ledger_is_the_one_the_migration_crate_writes() {
    assert_eq!(CHECKSUM_LEDGER, server_migration::CHECKSUM_LEDGER);
}

const ONE: ExpectedMigration = ExpectedMigration {
    name: "m1",
    checksum: "aaaa",
};
const TWO: ExpectedMigration = ExpectedMigration {
    name: "m2",
    checksum: "bbbb",
};

fn recorded(rows: &[(&str, Option<&str>)]) -> Vec<(String, Option<String>)> {
    rows.iter()
        .map(|(version, checksum)| ((*version).to_owned(), checksum.map(str::to_owned)))
        .collect()
}

#[test]
fn a_missing_ordinal_is_not_current_and_names_the_migration_command() {
    let error = check_applied(&[ONE, TWO], &["m1".to_owned()]).expect_err("m2 is missing");
    assert!(matches!(error, PostgresError::Schema { .. }), "{error:?}");
    let rendered = format!("{error}");
    assert!(rendered.contains("m2 has not been applied"), "{rendered}");
    assert!(
        rendered.contains("capsule-server-migration up"),
        "{rendered}"
    );
}

#[test]
fn an_ordinal_ahead_of_the_binary_is_not_fatal() {
    check_applied(&[ONE], &["m1".to_owned(), "m9".to_owned()]).expect("a newer schema");
    check_checksums(
        &[ONE],
        &recorded(&[("m1", Some("aaaa")), ("m9", Some("anything"))]),
    )
    .expect("an unknown ordinal's checksum is not this binary's to judge");
}

#[test]
fn matching_checksums_are_current() {
    check_checksums(
        &[ONE, TWO],
        &recorded(&[("m2", Some("bbbb")), ("m1", Some("aaaa"))]),
    )
    .expect("every checksum matches");
}

#[test]
fn an_edited_migration_is_drift_and_does_not_send_the_operator_to_migrate() {
    let error = check_checksums(
        &[ONE, TWO],
        &recorded(&[("m1", Some("aaaa")), ("m2", Some("cccc"))]),
    )
    .expect_err("m2 was edited");
    assert!(
        matches!(error, PostgresError::SchemaDrift { .. }),
        "{error:?}"
    );
    let rendered = format!("{error}");
    assert!(
        rendered.contains("m2 was applied with checksum cccc, this binary expects bbbb"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("m1"),
        "only the drifted ordinal: {rendered}"
    );
    assert!(
        !rendered.contains("capsule-server-migration up"),
        "migrating does not fix drift: {rendered}"
    );
}

#[test]
fn an_applied_migration_without_a_checksum_is_drift() {
    let error = check_checksums(&[ONE, TWO], &recorded(&[("m1", Some("aaaa"))]))
        .expect_err("m2 has no row");
    assert!(
        matches!(error, PostgresError::SchemaDrift { .. }),
        "{error:?}"
    );
    assert!(
        format!("{error}").contains("m2 has no recorded checksum"),
        "{error}"
    );
    let error = check_checksums(&[ONE], &recorded(&[("m1", None)])).expect_err("a null row");
    assert!(
        matches!(error, PostgresError::SchemaDrift { .. }),
        "{error:?}"
    );
}

mod postgres_conformance {
    use sea_orm::ConnectionTrait as _;
    use server_migration::MigratorTrait as _;

    use super::{
        CHECKSUM_LEDGER, EXPECTED_MIGRATIONS, PostgresError, assert_schema_current, testing,
    };

    /// Run one statement against the test database.
    async fn execute(connection: &sea_orm::DatabaseConnection, sql: &str) {
        connection
            .execute_unprepared(sql)
            .await
            .unwrap_or_else(|error| panic!("`{sql}` failed: {error}"));
    }

    /// Every applied migration's checksum is recorded as it is applied, and a recorded
    /// checksum that is not the binary's — an edited migration — refuses to boot.
    #[tokio::test]
    async fn a_drifted_checksum_refuses() {
        let Some(database) = testing::start("the checksum drift refusal").await else {
            return;
        };
        let connection = database.connection();

        let rows = connection
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Postgres,
                format!("SELECT version, checksum FROM {CHECKSUM_LEDGER} ORDER BY version"),
            ))
            .await
            .expect("the checksum ledger is readable");
        let recorded: Vec<(String, String)> = rows
            .iter()
            .map(|row| {
                (
                    row.try_get("", "version").expect("a version column"),
                    row.try_get("", "checksum").expect("a checksum column"),
                )
            })
            .collect();
        let expected: Vec<(String, String)> = EXPECTED_MIGRATIONS
            .iter()
            .map(|migration| (migration.name.to_owned(), migration.checksum.to_owned()))
            .collect();
        assert_eq!(recorded, expected, "applying records every checksum");

        let edited = EXPECTED_MIGRATIONS[1].name;
        execute(
            connection,
            &format!("UPDATE {CHECKSUM_LEDGER} SET checksum = 'edited' WHERE version = '{edited}'"),
        )
        .await;
        let error = assert_schema_current(connection)
            .await
            .expect_err("an edited migration is not current");
        assert!(
            matches!(error, PostgresError::SchemaDrift { .. }),
            "{error:?}"
        );
        assert!(format!("{error}").contains(edited), "{error}");

        execute(
            connection,
            &format!("DELETE FROM {CHECKSUM_LEDGER} WHERE version = '{edited}'"),
        )
        .await;
        let error = assert_schema_current(connection)
            .await
            .expect_err("an unrecorded migration is not current");
        assert!(
            matches!(error, PostgresError::SchemaDrift { .. }),
            "{error:?}"
        );
    }

    /// A database migrated before the checksum ledger existed is backfilled by `000017`, not
    /// refused for the checksums nobody recorded.
    #[tokio::test]
    async fn a_database_migrated_before_the_ledger_is_backfilled() {
        let Some(database) = testing::start("the checksum ledger backfill").await else {
            return;
        };
        let connection = database.connection();

        // The state a pre-#524 database is in: `000001`–`000016` applied, no ledger. Every
        // ordinal after `000017` rolls back with it, so the step count is derived from the
        // list rather than written down, and a new ordinal cannot leave `000017` applied.
        let ledger = EXPECTED_MIGRATIONS
            .iter()
            .position(|migration| migration.name == "m20260902_000017_migration_checksums")
            .expect("`000017` is an expected migration");
        let steps = u32::try_from(EXPECTED_MIGRATIONS.len() - ledger)
            .expect("the migration count fits a u32");
        server_migration::Migrator::down(connection, Some(steps))
            .await
            .expect("`000017` and every later ordinal roll back");
        execute(connection, &format!("DROP TABLE {CHECKSUM_LEDGER}")).await;
        let error = assert_schema_current(connection)
            .await
            .expect_err("the backfill is pending");
        assert!(matches!(error, PostgresError::Schema { .. }), "{error:?}");

        server_migration::Migrator::up(connection, None)
            .await
            .expect("`000017` applies");
        assert_schema_current(connection)
            .await
            .expect("the backfill recorded every checksum");
    }

    /// Up, down, up: the schema a rollback leaves behind is one the next deploy can build on.
    #[tokio::test]
    async fn the_migrations_apply_and_roll_back() {
        let Some(database) = testing::start("the migration round trip").await else {
            return;
        };
        let connection = database.connection();

        assert_schema_current(connection)
            .await
            .expect("a freshly migrated database is current");

        server_migration::Migrator::down(connection, None)
            .await
            .expect("every migration rolls back");
        let error = assert_schema_current(connection)
            .await
            .expect_err("a rolled-back schema is not current");
        assert!(
            format!("{error}").contains("capsule-server-migration up"),
            "the refusal must name the command that fixes it, got {error}"
        );
        // Each rollback removed its own checksum with it.
        let left = connection
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Postgres,
                format!("SELECT version FROM {CHECKSUM_LEDGER}"),
            ))
            .await
            .expect("the checksum ledger is readable");
        assert!(
            left.is_empty(),
            "{} checksum rows outlived a full rollback",
            left.len()
        );

        server_migration::Migrator::up(connection, None)
            .await
            .expect("every migration re-applies");
        assert_schema_current(connection)
            .await
            .expect("the schema is current again");

        // And the ledger holds exactly the ordinals the server was built against — not an
        // extra one a partially-applied `down` left behind.
        let rows = connection
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Postgres,
                "SELECT version FROM seaql_migrations ORDER BY version".to_owned(),
            ))
            .await
            .expect("the ledger is readable");
        let applied: Vec<String> = rows
            .iter()
            .map(|row| row.try_get("", "version").expect("a version column"))
            .collect();
        let expected: Vec<&str> = EXPECTED_MIGRATIONS
            .iter()
            .map(|migration| migration.name)
            .collect();
        assert_eq!(applied, expected);
    }

    /// Roll `name` and every later ordinal back.
    async fn roll_back_to_before(
        connection: &sea_orm::DatabaseConnection,
        name: &str,
    ) -> Result<(), sea_orm::DbErr> {
        let at = EXPECTED_MIGRATIONS
            .iter()
            .position(|migration| migration.name == name)
            .expect("an expected migration");
        let steps = u32::try_from(EXPECTED_MIGRATIONS.len() - at).expect("the count fits a u32");
        server_migration::Migrator::down(connection, Some(steps)).await
    }

    /// `000049` turns the two recovery blobs of an account into the one unsigned record a client
    /// reads as generation 0, whatever their lengths, and rolls back only while none is stored.
    #[tokio::test]
    async fn the_signed_escrow_migration_keeps_every_recovery_blob() {
        use capsule_core::crypto::escrow_write::RootEscrow;

        let Some(database) = testing::start("the signed escrow migration").await else {
            return;
        };
        let connection = database.connection();
        roll_back_to_before(connection, "m20260902_000049_signed_escrows")
            .await
            .expect("nothing is stored");
        let lengths = [1_usize, 23, 24, 255, 256, 65_535];
        for length in lengths {
            execute(
                connection,
                &format!(
                    "INSERT INTO escrows (user_id, blob, stored_at) \
                       VALUES ('u{length}', convert_to(repeat('w', {length}), 'UTF8'), 1); \
                     INSERT INTO sealed_identities (user_id, blob, stored_at) \
                       VALUES ('u{length}', convert_to(repeat('s', {length}), 'UTF8'), 2)"
                ),
            )
            .await;
        }
        execute(
            connection,
            "INSERT INTO escrows (user_id, blob, stored_at) VALUES ('alone', 'w', 1)",
        )
        .await;
        server_migration::Migrator::up(connection, None)
            .await
            .expect("applies");

        let store = crate::escrow::PostgresEscrow::new(connection.clone());
        let read = async |user: String| {
            let slot = crate::escrow::EscrowStore::fetch_root(
                &store,
                &crate::store::UserId::new(user),
                jiff::Timestamp::UNIX_EPOCH,
            )
            .await
            .expect("answers")
            .expect("held");
            assert_eq!(slot.current.generation, 0);
            RootEscrow::from_bytes(&slot.current.escrow).expect("a record")
        };
        for length in lengths {
            let escrow = read(format!("u{length}")).await;
            assert_eq!(escrow.blobs.wrapped_master, vec![b'w'; length]);
            assert_eq!(escrow.blobs.sealed_identity, vec![b's'; length]);
            assert_eq!(escrow.write, None);
        }
        let alone = read("alone".to_owned()).await;
        assert_eq!(alone.blobs.sealed_identity, Vec::<u8>::new());

        roll_back_to_before(connection, "m20260902_000049_signed_escrows")
            .await
            .expect_err("a record cannot be split again");
    }

    /// `000038` keeps every receipt of the server-wide chain, byte for byte, and gives it its
    /// owner (#1242). It rolls back until a receipt exists that the old table cannot hold.
    #[tokio::test]
    async fn the_receipt_chain_migration_keeps_every_old_receipt() {
        use capsule_core::crypto::keys::HybridSigningKey;
        use capsule_core::crypto::signed_kind::SignedKind;

        use crate::attestation::{
            LocalAttestationKey, PostgresReceipts, ReceiptLog as _, ReceiptPlace,
            ReceiptSigner as _, sign_receipt,
        };
        use crate::index::postgres::PostgresAssetIndex;
        use crate::index::{AssetIndex as _, conformance};

        const NAME: &str = "m20260902_000038_receipt_chains";
        let Some(database) = testing::start("the receipt chain migration").await else {
            return;
        };
        let connection = database.connection();
        let row = conformance::pending("chains", 1);
        let (asset, owner) = (row.asset_id.clone(), row.owner_id.clone());
        PostgresAssetIndex::new(connection.clone())
            .reserve(row)
            .await
            .expect("an asset to receipt");
        roll_back_to_before(connection, NAME)
            .await
            .expect("an unused table rolls back");

        let key = LocalAttestationKey::new("capsule.test", HybridSigningKey::from_seed64(&[3; 64]));
        let old = |name: &str, seq| {
            let mut draft = crate::attestation::conformance::draft("chains", name, "x", b"one");
            draft.asset_id = asset.clone();
            let mut receipt = sign_receipt(draft, &key, seq, None);
            receipt.core.version = "custody-receipt/v1".to_owned();
            receipt.core.owner_id = None;
            receipt.server_sig =
                key.sign(SignedKind::CustodyReceipt, &receipt.core.signing_bytes());
            receipt
        };
        let receipts = [old("1", 41), old("2", 97)];
        for receipt in &receipts {
            connection
                .execute_raw(sea_orm::Statement::from_sql_and_values(
                    sea_orm::DbBackend::Postgres,
                    "INSERT INTO custody_receipts (receipt_seq, upload_id, asset_id, receipt) \
                     VALUES ($1, $2, $3, $4)",
                    [
                        sea_orm::Value::from(i64::try_from(receipt.core.receipt_seq).unwrap()),
                        sea_orm::Value::from(receipt.core.upload_id.clone()),
                        sea_orm::Value::from(receipt.core.asset_id.clone()),
                        sea_orm::Value::from(receipt.to_canonical_cbor()),
                    ],
                ))
                .await
                .expect("a receipt of the old chain");
        }

        for _ in 0..2 {
            server_migration::Migrator::up(connection, None)
                .await
                .expect("the migration applies over receipts");
            let filed = PostgresReceipts::new(connection.clone())
                .page(&owner, None, 10)
                .await
                .expect("the receipts read back under their owner");
            let kept: Vec<_> = filed
                .into_iter()
                .map(|filed| (filed.version, filed.seq, filed.place))
                .collect();
            assert_eq!(
                kept,
                receipts.clone().map(|receipt| (
                    1,
                    receipt.core.receipt_seq,
                    ReceiptPlace::Held(Box::new(receipt))
                ))
            );
            roll_back_to_before(connection, NAME)
                .await
                .expect("version 1 receipts fit the old table");
        }

        server_migration::Migrator::up(connection, None)
            .await
            .expect("the migration applies again");
        let draft = crate::attestation::conformance::draft("chains", "3", "x", b"three");
        PostgresReceipts::new(connection.clone())
            .issue(draft, &key)
            .await
            .expect("a receipt of the owner's own chain");
        roll_back_to_before(connection, NAME)
            .await
            .expect_err("the old table cannot hold it, so the rollback refuses");
    }

    /// `000042` turns every hex address into its 32 bytes and back without losing one, and changes
    /// nothing at all when a value is no address (#1600). Which columns those are is read from the
    /// checks it leaves behind, so the test covers each of them.
    #[tokio::test]
    async fn addresses_become_bytes_and_go_back_without_loss() {
        const NAME: &str = "m20260902_000042_binary_addresses";
        let Some(database) = testing::start("the binary address migration").await else {
            return;
        };
        let connection = database.connection();
        let run = |sql: String| async move { connection.execute_unprepared(&sql).await };
        let read = |sql: String| async move {
            let rows = connection
                .query_all_raw(sea_orm::Statement::from_string(
                    sea_orm::DbBackend::Postgres,
                    sql,
                ))
                .await
                .expect("a query");
            rows.iter()
                .map(|row| {
                    let first: String = row.try_get_by_index(0).expect("a first column");
                    let second: String = row.try_get_by_index(1).expect("a second column");
                    (first, second)
                })
                .collect::<Vec<_>>()
        };
        let checked = read(
            "SELECT c.conrelid::regclass::text, a.attname::text FROM pg_constraint c \
             JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = c.conkey[1] \
             WHERE c.conname LIKE '%_is_32_bytes' ORDER BY 1, 2"
                .to_owned(),
        )
        .await;
        roll_back_to_before(connection, NAME)
            .await
            .expect("empty tables roll back");
        let mut columns = Vec::new();
        for (table, column) in checked {
            let kind = read(format!(
                "SELECT data_type::text, column_name::text FROM information_schema.columns \
                 WHERE table_name = '{table}' AND column_name = '{column}'"
            ))
            .await;
            if kind[0].0 == "text" {
                columns.push((table, column));
            }
        }
        assert_eq!(columns.len(), 17, "{columns:?}");

        // One row in each table: its addresses distinct, and whatever else it must hold filled
        // with anything that fits. Foreign keys are off, since the rows refer to nothing.
        let hex = |n: usize| format!("{:02x}{}", n + 0x9a, "0f".repeat(31));
        let mut tables: Vec<&String> = columns.iter().map(|(table, _)| table).collect();
        tables.dedup();
        for table in tables {
            let required = read(format!(
                "SELECT column_name::text, data_type::text FROM information_schema.columns \
                 WHERE table_name = '{table}' AND is_nullable = 'NO' AND column_default IS NULL \
                   AND is_identity = 'NO'"
            ))
            .await;
            let mut row: std::collections::BTreeMap<String, String> = required
                .into_iter()
                .map(|(column, kind)| {
                    let value = match (column.as_str(), kind.as_str()) {
                        ("status", _) => "'pending'",
                        (_, "text" | "character varying") => "'x'",
                        (_, "boolean") => "true",
                        (_, "bytea") => "decode(repeat('00', 32), 'hex')",
                        _ => "1",
                    };
                    (column, value.to_owned())
                })
                .collect();
            for (n, (owner, column)) in columns.iter().enumerate() {
                if owner == table {
                    row.insert(column.clone(), format!("'{}'", hex(n)));
                }
            }
            let (names, values): (Vec<_>, Vec<_>) = row.into_iter().unzip();
            run(format!(
                "BEGIN; SET LOCAL session_replication_role = replica; \
                 INSERT INTO {table} ({}) VALUES ({}); COMMIT",
                names.join(", "),
                values.join(", ")
            ))
            .await
            .unwrap_or_else(|error| panic!("a row in {table}: {error}"));
        }

        for _ in 0..2 {
            server_migration::Migrator::up(connection, None)
                .await
                .expect("the addresses convert");
            for (n, (table, column)) in columns.iter().enumerate() {
                assert_eq!(
                    read(format!(
                        "SELECT encode({column}, 'hex'), octet_length({column})::text FROM {table}"
                    ))
                    .await,
                    [(hex(n), "32".to_owned())],
                    "{table}.{column}"
                );
                run(format!("UPDATE {table} SET {column} = '\\x00'::bytea"))
                    .await
                    .expect_err("an address of another length is refused");
            }
            roll_back_to_before(connection, NAME)
                .await
                .expect("the addresses convert back");
            for (n, (table, column)) in columns.iter().enumerate() {
                assert_eq!(
                    read(format!("SELECT {column}, 'kept' FROM {table}")).await,
                    [(hex(n), "kept".to_owned())],
                    "{table}.{column}"
                );
            }
        }

        let (table, column) = columns.last().expect("a column");
        run(format!("UPDATE {table} SET {column} = upper({column})"))
            .await
            .expect("text takes anything");
        let refusal = server_migration::Migrator::up(connection, None)
            .await
            .expect_err("a value that is no address stops the migration");
        assert!(
            refusal.to_string().contains(&format!("{table}.{column}")),
            "{refusal}"
        );
        let (table, column) = &columns[0];
        assert_eq!(
            read(format!("SELECT {column}, 'kept' FROM {table}")).await,
            [(hex(0), "kept".to_owned())],
            "and nothing was converted"
        );
    }

    /// `000045` revokes every upload link made before it, at the time of the migration unless the
    /// owner had revoked it already, forgets their passphrase verifiers, and leaves what guests
    /// sent through them in the inbox with zeroes where the descriptor was not kept (#1511, #1637).
    #[tokio::test]
    async fn the_drop_fields_migration_revokes_earlier_links_and_keeps_their_drops() {
        const NAME: &str = "m20260902_000045_drop_bound_fields";
        let Some(database) = testing::start("the drop fields migration").await else {
            return;
        };
        let connection = database.connection();
        roll_back_to_before(connection, NAME)
            .await
            .expect("empty tables roll back");
        connection
            .execute_unprepared(
                "INSERT INTO drop_links (opaque_id, owner_id, crypto_suite_id, protocol_version, \
                   single_use, passphrase_verifier, used_bytes, used_files, revoked_at) VALUES \
                   ('open', 'ada', 1, '1', false, '\\x0102', 7, 1, NULL), \
                   ('revoked', 'ada', 1, '1', false, NULL, 0, 0, 41); \
                 INSERT INTO drop_pending (upload_id, drop_id, opaque_id, owner_id, kem_ct, \
                   content_type, suggested_filename, size) VALUES \
                   ('session', 'arriving', 'open', 'ada', '\\x03', 'image/jpeg', 'a.jpg', 5); \
                 INSERT INTO drop_inbox (drop_id, owner_id, opaque_id, address, size, \
                   content_type, kem_ct, suggested_filename, received_at, adopting) VALUES \
                   ('waiting', 'ada', 'open', decode(repeat('0f', 32), 'hex'), 7, 'image/jpeg', \
                    '\\x04', 'b.jpg', 43, false)",
            )
            .await
            .expect("rows of the old shape");
        let read = async |sql: &str| {
            connection
                .query_all_raw(sea_orm::Statement::from_string(
                    sea_orm::DbBackend::Postgres,
                    sql.to_owned(),
                ))
                .await
                .expect("a query")
                .iter()
                .map(|row| row.try_get_by_index::<String>(0).expect("a text column"))
                .collect::<Vec<_>>()
        };

        let before = jiff::Timestamp::now().as_microsecond();
        server_migration::Migrator::up(connection, None)
            .await
            .expect("the migration applies over links and drops");
        let after = jiff::Timestamp::now().as_microsecond();

        assert_eq!(
            read(
                "SELECT concat_ws(' ', opaque_id, revoked_at = created_at, \
                   passphrase_verifier IS NULL, sealed_drop_key IS NULL, used_bytes, used_files) \
                 FROM drop_links ORDER BY opaque_id"
            )
            .await,
            ["open t t t 7 1", "revoked f t t 0 0"]
        );
        assert_eq!(
            read("SELECT revoked_at::text FROM drop_links WHERE opaque_id = 'revoked'").await,
            ["41"],
            "a revocation keeps its own time"
        );
        // The time comes from the database's clock, which is this machine's but is read apart.
        let slack = 60_000_000;
        let revoked: i64 = read("SELECT revoked_at::text FROM drop_links WHERE opaque_id = 'open'")
            .await[0]
            .parse()
            .expect("microseconds");
        assert!(
            (before - slack..=after + slack).contains(&revoked),
            "{revoked} is not the time of the migration, {before} to {after}"
        );
        for (table, kept) in [
            ("drop_pending", "arriving open ada 5 03 0 0 00000000000000"),
            ("drop_inbox", "waiting open ada 7 04 0 0 00000000000000"),
        ] {
            assert_eq!(
                read(&format!(
                    "SELECT concat_ws(' ', drop_id, opaque_id, owner_id, size, \
                       encode(kem_ct, 'hex'), plaintext_size, chunk_size, \
                       encode(nonce_prefix, 'hex')) FROM {table}"
                ))
                .await,
                [kept],
                "{table}"
            );
        }
    }

    /// `000046` carries over the two blobs a purged row still names, and nothing an asset holds
    /// (#1372).
    #[tokio::test]
    async fn the_let_go_migration_carries_over_what_purged_rows_name() {
        const NAME: &str = "m20260902_000046_let_go_addresses";
        let Some(database) = testing::start("the let-go migration").await else {
            return;
        };
        let connection = database.connection();
        roll_back_to_before(connection, NAME)
            .await
            .expect("an empty table rolls back");
        connection
            .execute_unprepared(
                "INSERT INTO assets (asset_id, owner_id, album_id, state, protocol_version, \
                   crypto_suite_id, amk_version, created_at, updated_at, named_original, \
                   named_metadata) \
                 SELECT id, 'ada', 'album', state, '1', 1, 1, 0, 0, \
                   decode(repeat(original, 32), 'hex'), decode(repeat(metadata, 32), 'hex') \
                 FROM (VALUES ('purged', 'tombstoned', '01', '02'), \
                   ('trashed', 'tombstoned', '03', '04'), ('live', 'visible', '05', '06')) \
                   AS a (id, state, original, metadata); \
                 INSERT INTO asset_blobs (asset_id, role, address, size) VALUES \
                   ('trashed', 'original', decode(repeat('03', 32), 'hex'), 1)",
            )
            .await
            .expect("rows of the old shape");
        server_migration::Migrator::up(connection, None)
            .await
            .expect("the migration applies over purged rows");

        let index = crate::index::postgres::PostgresAssetIndex::new(connection.clone());
        for (byte, expected) in [
            ("01", true),
            ("02", true),
            ("03", false),
            ("04", false),
            ("05", false),
        ] {
            let address = crate::blob::ContentAddress::parse(&byte.repeat(32)).expect("an address");
            let let_go = crate::index::AssetIndex::let_go(&index, &address)
                .await
                .expect("the index answers");
            assert_eq!(let_go, expected, "{byte}");
        }
    }

    /// The versions `ledger` records, oldest first.
    async fn ledger_versions(
        connection: &sea_orm::DatabaseConnection,
        ledger: &str,
    ) -> Vec<String> {
        connection
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Postgres,
                format!("SELECT version FROM {ledger} ORDER BY version"),
            ))
            .await
            .expect("the ledger is readable")
            .iter()
            .map(|row| row.try_get("", "version").expect("a version column"))
            .collect()
    }

    /// One step down removes the newest migration from both ledgers in the transaction that
    /// rolls it back, `status` reports exactly that migration pending, and one step up restores
    /// both rows.
    #[tokio::test]
    async fn one_step_down_and_up_moves_both_ledgers_and_the_status() {
        let Some(database) = testing::start("the one-step migration round trip").await else {
            return;
        };
        let connection = database.connection();
        let names: Vec<String> = EXPECTED_MIGRATIONS
            .iter()
            .map(|migration| migration.name.to_owned())
            .collect();
        let (newest, older) = names.split_last().expect("at least one migration");

        let status = server_migration::Migrator::status(connection)
            .await
            .expect("the status of a migrated database");
        assert!(
            status
                .iter()
                .all(|(_, status)| *status == server_migration::MigrationStatus::Applied),
            "{status:?}"
        );
        assert_eq!(ledger_versions(connection, "seaql_migrations").await, names);
        assert_eq!(ledger_versions(connection, CHECKSUM_LEDGER).await, names);

        server_migration::Migrator::down(connection, Some(1))
            .await
            .expect("the newest migration rolls back");
        assert_eq!(ledger_versions(connection, "seaql_migrations").await, older);
        assert_eq!(ledger_versions(connection, CHECKSUM_LEDGER).await, older);
        let status = server_migration::Migrator::status(connection)
            .await
            .expect("the status after one rollback");
        let pending: Vec<&str> = status
            .iter()
            .filter(|(_, status)| *status == server_migration::MigrationStatus::Pending)
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(pending, [newest.as_str()]);
        assert_eq!(
            status.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            names.iter().collect::<Vec<_>>(),
            "status lists every migration, oldest first"
        );

        server_migration::Migrator::up(connection, Some(1))
            .await
            .expect("the newest migration re-applies");
        assert_eq!(ledger_versions(connection, "seaql_migrations").await, names);
        assert_eq!(ledger_versions(connection, CHECKSUM_LEDGER).await, names);
        assert_schema_current(connection)
            .await
            .expect("the schema is current again");
    }

    /// Two runs started together apply each migration once: the second waits for the first and
    /// finds nothing left to do (operations.md, M4). Without the lock both plan from an empty
    /// ledger and one fails on the other's tables.
    #[tokio::test]
    async fn concurrent_migration_runs_are_serialized() {
        let Some(database) = testing::start("the concurrent migration runs").await else {
            return;
        };
        database.roll_back().await;
        let other = crate::postgres::connect(database.url())
            .await
            .expect("a second connection pool");

        let (one, two) = tokio::join!(
            server_migration::Migrator::up(database.connection(), None),
            server_migration::Migrator::up(&other, None),
        );
        one.expect("the first run finishes");
        two.expect("the second run finishes");
        assert_schema_current(database.connection())
            .await
            .expect("the schema is current");

        let (down, up) = tokio::join!(
            server_migration::Migrator::down(database.connection(), None),
            server_migration::Migrator::up(&other, None),
        );
        down.expect("the rollback finishes");
        up.expect("the run beside it finishes");
    }

    /// Whether `share_serves` carries an index named `idx_share_serves_address` whose only
    /// key is `address`.
    async fn has_address_index(connection: &sea_orm::DatabaseConnection) -> bool {
        let rows = connection
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Postgres,
                "SELECT indexdef FROM pg_indexes \
                     WHERE tablename = 'share_serves' AND indexname = 'idx_share_serves_address'"
                    .to_owned(),
            ))
            .await
            .expect("pg_indexes is readable");
        rows.iter().any(|row| {
            let definition: String = row.try_get("", "indexdef").expect("an indexdef column");
            definition.ends_with("(address)")
        })
    }

    /// `000019` indexes `share_serves` by address — what the collector's live-link check
    /// probes for every blob no asset holds (#659) — and its rollback drops that index alone.
    #[tokio::test]
    async fn share_serves_is_indexed_by_address() {
        let Some(database) = testing::start("the share_serves address index").await else {
            return;
        };
        let connection = database.connection();

        assert!(
            has_address_index(connection).await,
            "a migrated database indexes share_serves by address"
        );

        // Every ordinal after `000019` rolls back with it, so the step count is derived from
        // the list rather than written down, and a new ordinal cannot leave `000019` applied.
        let index = EXPECTED_MIGRATIONS
            .iter()
            .position(|migration| migration.name == "m20260902_000019_share_serves_address_index")
            .expect("`000019` is an expected migration");
        let steps = u32::try_from(EXPECTED_MIGRATIONS.len() - index)
            .expect("the migration count fits a u32");
        server_migration::Migrator::down(connection, Some(steps))
            .await
            .expect("`000019` and every later ordinal roll back");
        assert!(
            !has_address_index(connection).await,
            "rolling back `000019` drops the index"
        );

        server_migration::Migrator::up(connection, None)
            .await
            .expect("`000019` re-applies");
        assert!(has_address_index(connection).await);
        assert_schema_current(connection)
            .await
            .expect("the schema is current again");
    }
}
