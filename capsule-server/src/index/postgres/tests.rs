/// The suite, against a real Postgres.
///
/// One case, running the whole list in one pass, because nextest runs a process per test and
/// a container per case would be thirty containers rather than one. `index/conformance.rs`
/// said as much before this adapter existed: *"a Postgres-backed smoke test is one `run_all`
/// call"*.
mod postgres_conformance {
    use super::super::PostgresAssetIndex;
    use crate::index::conformance;
    use crate::postgres::testing;

    /// The stores the index decides a write's authority on, over one database.
    struct Stores {
        directories: crate::directory::PostgresDeviceDirectory,
        albums: crate::album::PostgresAlbums,
        members: crate::membership::PostgresMembership,
    }

    impl Stores {
        fn over(database: &testing::TestDatabase) -> Self {
            let connection = || database.connection().clone();
            Self {
                directories: crate::directory::PostgresDeviceDirectory::new(connection()),
                albums: crate::album::PostgresAlbums::new(connection()),
                members: crate::membership::PostgresMembership::new(connection()),
            }
        }

        fn stand(&self) -> conformance::Stand<'_> {
            conformance::Stand {
                directories: &self.directories,
                albums: &self.albums,
                members: &self.members,
            }
        }
    }

    /// A change to a write's authority that is committing when the index transaction starts is
    /// waited for and seen: the write is refused, and leaves neither row nor receipt.
    ///
    /// The change is written and left uncommitted under the lock its own writer takes, the write
    /// is started, and the change commits only once Postgres reports the write waiting on it.
    #[tokio::test]
    async fn a_change_of_authority_in_flight_is_waited_for_and_refuses_the_write() {
        use sea_orm::{ConnectionTrait, DbBackend, Statement, TransactionTrait, Value};

        use crate::attestation::{PostgresReceipts, ReceiptLog as _};
        use crate::index::authority::AuthorityFault;
        use crate::index::{AssetIndex, BlobOutcome, Custody, OpAction, OpOutcome};
        use crate::store::BlobRole;

        let Some(database) = testing::start("the Postgres write-authority races").await else {
            return;
        };
        let index = PostgresAssetIndex::new(database.connection().clone());
        let receipts = PostgresReceipts::new(database.connection().clone());
        let signer = conformance::suite_signer();
        let stores = Stores::over(&database);

        for (case, fault) in [
            ("race-device", AuthorityFault::DeviceNotAuthorized),
            ("race-album", AuthorityFault::AlbumNotWritable),
            ("race-writer", AuthorityFault::AlbumNotWritable),
        ] {
            let authority = stores.stand().provision(case).await;
            let (asset, _) = conformance::publish(&index, case, 1).await;
            let head = conformance::head_of(&index, &asset).await;
            let before = conformance::ok(index.read(&asset).await, "read");
            let revoked = conformance::stand_directory(&authority.uploader, 2, true, true).document;
            let user = Value::from(authority.uploader.as_str().to_owned());
            let album = Value::from(authority.album.as_str().to_owned());
            let (locks, change, waits) = match case {
                "race-device" => (
                    Some(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        "SELECT pg_advisory_xact_lock(hashtext('device_directories:' || $1))",
                        [user.clone()],
                    )),
                    Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        "UPDATE device_directories SET document = $2, directory_version = 2 \
                         WHERE user_id = $1",
                        [user, Value::from(revoked)],
                    ),
                    "%lock_shared(hashtext('device_directories%",
                ),
                "race-album" => (
                    None,
                    Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        "UPDATE albums SET owner_id = 'somebody-else' WHERE album_id = $1",
                        [album],
                    ),
                    "%FROM albums%FOR SHARE%",
                ),
                _ => (
                    Some(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        "SELECT pg_advisory_xact_lock(hashtext($1))",
                        [album.clone()],
                    )),
                    Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        "UPDATE album_members SET role = 'reader' \
                         WHERE album_id = $1 AND user_id = $2",
                        [album, user],
                    ),
                    "%lock_shared(hashtext($1))%",
                ),
            };

            let begin_change = || async {
                let transaction = database.connection().begin().await.expect("begin");
                if let Some(locks) = &locks {
                    transaction.execute_raw(locks.clone()).await.expect("lock");
                }
                let changed = transaction
                    .execute_raw(change.clone())
                    .await
                    .expect("change");
                assert_eq!(changed.rows_affected(), 1, "{case}: the change lands");
                transaction
            };

            // A blob.
            let original = conformance::blob(BlobRole::Original, &format!("{case}-o"));
            let draft = conformance::draft(case, 1, "u1", &original);
            let transaction = begin_change().await;
            let (recorded, ()) = tokio::join!(
                index.record_blob_with_receipt(
                    &asset,
                    original,
                    Custody {
                        draft: &draft,
                        signer: &signer,
                        authority: &authority,
                    },
                ),
                async {
                    testing::until_waiting(&database, waits).await;
                    transaction.rollback().await.expect("roll the change back");
                }
            );
            // The change that did not commit does not refuse the write.
            let recorded = conformance::ok(recorded, "record a blob");
            assert!(
                matches!(recorded.outcome, BlobOutcome::Recorded { .. }),
                "{case}: {:?}",
                recorded.outcome
            );
            let held = conformance::ok(index.read(&asset).await, "read");
            assert_ne!(held, before);

            let derivative = conformance::blob(BlobRole::Derivative, &format!("{case}-d"));
            let refused_draft = conformance::draft(case, 1, "u2", &derivative);
            let transaction = begin_change().await;
            let (refused, ()) = tokio::join!(
                index.record_blob_with_receipt(
                    &asset,
                    derivative,
                    Custody {
                        draft: &refused_draft,
                        signer: &signer,
                        authority: &authority,
                    },
                ),
                async {
                    testing::until_waiting(&database, waits).await;
                    transaction.commit().await.expect("commit the change");
                }
            );
            let refused = conformance::ok(refused, "record a blob");
            assert_eq!(refused.outcome, BlobOutcome::Unauthorized(fault), "{case}");
            assert_eq!(refused.receipt, None);
            assert_eq!(
                conformance::ok(
                    receipts.filed_for_upload(&refused_draft.upload_id).await,
                    "read the log"
                ),
                None
            );

            // And every later write, an op among them.
            let hash = capsule_core::crypto::hash::hash_bytes(case.as_bytes());
            let delete = conformance::op(case, 1, OpAction::Delete, head, hash);
            assert_eq!(
                conformance::ok(index.apply_op_under(delete, &authority).await, "apply"),
                OpOutcome::Unauthorized(fault),
                "{case}"
            );
            assert_eq!(conformance::ok(index.read(&asset).await, "read"), held);
        }
    }

    /// Publications and ops racing in two albums of one owner number both sequences without a
    /// gap or a repeat, and none waits on another that waits on it: whatever order they commit
    /// in, the owner's numbers are 1..=n and each album's are 1..=its own.
    #[tokio::test]
    async fn racing_writes_number_both_sequences_without_a_gap() {
        use crate::index::{AssetIndex, BlobOutcome, OpAction, OpOutcome, PendingAsset};
        use crate::store::{AlbumId, AssetId, BlobRole, OwnerId};

        let Some(database) = testing::start("the Postgres two-sequence race").await else {
            return;
        };
        let index = PostgresAssetIndex::new(database.connection().clone());
        let owner = OwnerId::new("seq-race-owner");
        let write = async |n: u32| {
            let case = format!("seq-race-{n}");
            let row = PendingAsset {
                owner_id: owner.clone(),
                album_id: AlbumId::new(if n.is_multiple_of(2) { "even" } else { "odd" }),
                ..conformance::pending(&case, n)
            };
            let (asset, album): (AssetId, AlbumId) = (row.asset_id.clone(), row.album_id.clone());
            conformance::ok(index.reserve(row).await, "reserve");
            let manifest = conformance::blob(BlobRole::Provenance, &format!("{case}p"));
            let metadata = conformance::blob(BlobRole::Metadata, &format!("{case}m"));
            conformance::ok(index.record_blob(&asset, manifest).await, "record");
            let published = conformance::ok(index.record_blob(&asset, metadata).await, "record");
            assert!(matches!(
                published,
                BlobOutcome::Recorded {
                    minted: Some(_),
                    ..
                }
            ));
            let mut delete = conformance::op(
                &case,
                n,
                OpAction::Delete,
                conformance::head_of(&index, &asset).await,
                capsule_core::crypto::hash::hash_bytes(case.as_bytes()),
            );
            delete.owner_id = owner.clone();
            delete.album_id = album;
            // The epoch the creates carry, so a delete does not retire a sibling's create.
            delete.amk_version = 0;
            let applied = conformance::ok(index.apply_op(delete).await, "apply");
            assert!(matches!(applied, OpOutcome::Applied { .. }));
        };
        tokio::join!(
            write(0),
            write(1),
            write(2),
            write(3),
            write(4),
            write(5),
            write(6),
            write(7)
        );
        // Eight assets, two positions each.
        assert_eq!(conformance::ok(index.head_seq(&owner).await, "head"), 16);
        for album in ["even", "odd"] {
            let album = AlbumId::new(album);
            let head = conformance::ok(index.album_head_seq(&owner, &album).await, "head");
            assert_eq!(head, 8, "{album}");
        }
        let page = conformance::ok(index.feed_page(&owner, 0, 100).await, "page");
        let mut seen: Vec<u64> = page.iter().map(|entry| entry.sync_seq).collect();
        seen.dedup();
        assert_eq!(seen.len(), 8, "no number was handed out twice");
    }

    /// A publish that arrives while an index transaction is deciding on the facts it would
    /// change waits for that transaction: an op is never applied after the directory, the roster
    /// or the album it was decided on was replaced.
    #[tokio::test]
    async fn a_change_of_authority_waits_for_a_write_in_flight() {
        use sea_orm::{ConnectionTrait, DbBackend, Statement, TransactionTrait, Value};

        use crate::directory::PublishOutcome;
        use crate::index::{AssetIndex, OpAction, OpOutcome};

        let Some(database) = testing::start("the Postgres write-authority order").await else {
            return;
        };
        let index = PostgresAssetIndex::new(database.connection().clone());
        let stores = Stores::over(&database);
        let case = "race-order";
        let authority = stores.stand().provision(case).await;
        let (asset, _) = conformance::publish(&index, case, 1).await;
        let head = conformance::head_of(&index, &asset).await;

        // The asset row is held, so the op stops after deciding its authority.
        let holder = database.connection().begin().await.expect("begin");
        holder
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT 1 FROM assets WHERE asset_id = $1 FOR UPDATE",
                [Value::from(asset.as_str().to_owned())],
            ))
            .await
            .expect("hold the asset row");
        let hash = capsule_core::crypto::hash::hash_bytes(b"race-order");
        let delete = conformance::op(case, 1, OpAction::Delete, head, hash);
        let revoked = conformance::stand_directory(&authority.uploader, 2, true, true);
        let (applied, published, ()) = tokio::join!(
            index.apply_op_under(delete, &authority),
            async {
                testing::until_waiting(&database, "%FROM assets WHERE asset_id%FOR UPDATE%").await;
                crate::directory::conformance::publish_next(&stores.directories, revoked).await
            },
            async {
                testing::until_waiting(&database, "%xact_lock(hashtext('device_directories%").await;
                holder.commit().await.expect("release the asset row");
            }
        );
        assert!(matches!(
            conformance::ok(applied, "apply"),
            OpOutcome::Applied { .. }
        ));
        assert_eq!(
            conformance::ok(published, "publish"),
            PublishOutcome::Published {
                directory_version: 2
            }
        );
    }

    #[tokio::test]
    async fn the_postgres_index_conforms() {
        let Some(database) = testing::start("the Postgres asset index").await else {
            return;
        };
        let index = PostgresAssetIndex::new(database.connection().clone());
        conformance::run_all(&index).await;
        // The receipts the index writes land in the table the durable log serves.
        let receipts = crate::attestation::PostgresReceipts::new(database.connection().clone());
        let stores = Stores::over(&database);
        let signer = conformance::suite_signer();
        conformance::run_custody(&index, &receipts, &signer, stores.stand()).await;
    }

    /// Two assets, one blob: purging one and collecting leaves the other's bytes (#672).
    ///
    /// The collector's half of the shared-reference contract, over this index and the
    /// Postgres mark store on one database — the pair a deployment runs.
    #[tokio::test]
    async fn a_shared_blob_survives_purging_one_holder() {
        let Some(database) = testing::start("the Postgres shared-blob collection").await else {
            return;
        };
        crate::gc::conformance::a_shared_blob_survives_purging_one_holder(
            std::sync::Arc::new(PostgresAssetIndex::new(database.connection().clone())),
            std::sync::Arc::new(crate::gc::PostgresCollection::new(
                database.connection().clone(),
            )),
        )
        .await;
    }

    /// #1372: a link neither serves nor keeps what a purge dropped, in every order.
    #[tokio::test]
    async fn a_link_neither_serves_nor_keeps_purged_bytes() {
        let Some(database) = testing::start("the Postgres links over purged assets").await else {
            return;
        };
        let connection = database.connection();
        crate::gc::conformance::a_link_neither_serves_nor_keeps_purged_bytes(
            std::sync::Arc::new(PostgresAssetIndex::new(connection.clone())),
            std::sync::Arc::new(crate::share::PostgresShares::new(connection.clone())),
            std::sync::Arc::new(crate::gc::PostgresCollection::new(connection.clone())),
        )
        .await;
    }

    /// A receipt that cannot be written takes the index rows down with it (#693).
    ///
    /// The failure is planted below the port, where only the database can put it: a chain
    /// head at the last position a column holds, so the receipt append inside the finalization transaction
    /// fails after the rows were written in it. Both must be gone — the blob unrecorded, no
    /// sequence number minted, and no receipt for the upload.
    #[tokio::test]
    async fn a_receipt_that_fails_rolls_the_index_rows_back() {
        use sea_orm::{ConnectionTrait, DbBackend, Statement, Value};

        use crate::attestation::{PostgresReceipts, ReceiptLog};
        use crate::index::{AssetIndex, Custody};
        use crate::store::{BlobRole, OwnerId};

        let Some(database) = testing::start("the Postgres custody rollback").await else {
            return;
        };
        let index = PostgresAssetIndex::new(database.connection().clone());
        let receipts = PostgresReceipts::new(database.connection().clone());
        let signer = conformance::suite_signer();
        let case = "custody-rollback";
        let authority = Stores::over(&database).stand().provision(case).await;

        // The index tier minus its metadata blob, so the custody write below is the one that
        // would publish the asset and mint a number.
        let row = conformance::pending(case, 1);
        let asset = row.asset_id.clone();
        conformance::ok(index.reserve(row).await, "reserve");
        conformance::ok(
            index
                .record_blob(
                    &asset,
                    conformance::blob(BlobRole::Provenance, "rollback-p"),
                )
                .await,
            "record the manifest",
        );
        let owner = OwnerId::new(format!("{case}-owner"));
        let before = conformance::ok(index.head_seq(&owner).await, "read the head");

        database
            .connection()
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "INSERT INTO custody_receipt_heads (owner_id, receipt_seq, receipt_hash) \
                     VALUES ($1, 9223372036854775807, $2)",
                [
                    Value::from(owner.as_str().to_owned()),
                    Value::from(vec![0_u8; 32]),
                ],
            ))
            .await
            .expect("plant a chain head with no next position");

        let metadata = conformance::blob(BlobRole::Metadata, "rollback-m");
        let draft = conformance::draft(case, 1, "u1", &metadata);
        let failed = index
            .record_blob_with_receipt(
                &asset,
                metadata,
                Custody {
                    draft: &draft,
                    signer: &signer,
                    authority: &authority,
                },
            )
            .await;
        assert!(
            failed.is_err(),
            "a receipt append past the last position must fail, and answered {failed:?}"
        );

        let row =
            conformance::ok(index.read(&asset).await, "read").expect("the reserved row survives");
        assert_eq!(
            row.address_for(BlobRole::Metadata),
            None,
            "the blob row committed without its receipt"
        );
        assert_eq!(
            row.sync_seq, None,
            "the publication committed without its receipt"
        );
        assert_eq!(
            conformance::ok(index.head_seq(&owner).await, "read the head"),
            before,
            "the number minted for it is rolled back with it"
        );
        assert_eq!(
            conformance::ok(
                receipts.filed_for_upload(&draft.upload_id).await,
                "read the log"
            ),
            None,
        );
    }

    /// A manifest hash recorded concurrently through a *sibling* asset is a replay, not a
    /// `23505` (#523).
    ///
    /// The asset-row lock serializes ops on one asset only, so this is the interleaving
    /// it leaves open: the hash is inserted by a transaction that has not committed, the op
    /// passes both idempotency look-ups, and its own insert waits on that row. The case
    /// forces exactly that ordering — it commits the planted row only once Postgres reports
    /// the op's insert waiting on a lock — rather than hoping a `join!` lands on it.
    #[tokio::test]
    async fn a_manifest_applied_concurrently_on_a_sibling_asset_is_a_replay() {
        use capsule_core::crypto::hash::Hash32;
        use sea_orm::{ConnectionTrait, DbBackend, Statement, TransactionTrait, Value};

        use crate::index::{AssetIndex, OpAction, OpOutcome};
        use crate::store::OwnerId;

        let Some(database) = testing::start("the Postgres sibling-manifest race").await else {
            return;
        };
        let index = PostgresAssetIndex::new(database.connection().clone());
        let case = "op-sibling";
        let (asset, _) = conformance::publish(&index, case, 2).await;
        let created = conformance::head_of(&index, &asset).await;
        let owner = OwnerId::new(format!("{case}-owner"));
        let before = conformance::ok(index.head_seq(&owner).await, "read the head");
        let hash = Hash32([0x23; 32]);

        // The winner: the same hash, recorded and not yet committed.
        let winner = database
            .connection()
            .begin()
            .await
            .expect("open the winner's transaction");
        winner
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "INSERT INTO applied_manifests (manifest_hash, sync_seq, album_seq, \
                   answered_until) VALUES ($1, 999, 998, 0)",
                [Value::from(hash.as_bytes().to_vec())],
            ))
            .await
            .expect("plant the winner's row");

        let release = async {
            // Bounded: a few seconds at most, and a failure names what never happened.
            for _ in 0..500 {
                let waiting = database
                    .connection()
                    .query_one_raw(Statement::from_string(
                        DbBackend::Postgres,
                        "SELECT count(*) AS waiting FROM pg_stat_activity \
                             WHERE wait_event_type = 'Lock' \
                             AND query LIKE 'INSERT INTO applied_manifests%'",
                    ))
                    .await
                    .expect("read the lock waits")
                    .and_then(|row| row.try_get::<i64>("", "waiting").ok())
                    .unwrap_or(0);
                if waiting > 0 {
                    winner.commit().await.expect("commit the winner");
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("the op's insert never waited on the winner's row");
        };
        let (outcome, ()) = tokio::join!(
            index.apply_op(conformance::op(
                case,
                2,
                OpAction::MetadataUpdate,
                created,
                hash
            )),
            release,
        );

        assert_eq!(
            conformance::ok(outcome, "apply the losing op"),
            OpOutcome::Replayed {
                sync_seq: 999,
                album_seq: 998,
            },
            "a hash another transaction recorded first is a replay with that transaction's \
                 number, never a unique violation answered as a 503",
        );
        assert_eq!(
            conformance::ok(index.head_seq(&owner).await, "read the head"),
            before,
            "the number the losing op minted is rolled back with it",
        );
    }

    /// The serving path's holder lookup probes the two address indexes and never scans
    /// `assets` (#1190).
    ///
    /// Every `GET /v1/blob` runs it for any authenticated caller, so a plan that reads the
    /// whole table grows the cost of each fetch with the deployment. The tables are seeded past
    /// the size at which a scan is the cheaper plan for a small table, analysed, and the
    /// statement the adapter runs is explained with a real address bound.
    #[tokio::test]
    async fn find_references_probes_the_address_indexes() {
        use sea_orm::{ConnectionTrait, DbBackend, Statement, Value};

        use crate::index::AssetIndex;
        use crate::store::BlobRole;

        let Some(database) = testing::start("the Postgres holder-lookup plan").await else {
            return;
        };
        let index = PostgresAssetIndex::new(database.connection().clone());
        let case = "plan";
        let (_, _) = conformance::publish(&index, case, 1).await;
        let address = conformance::blob(BlobRole::Provenance, &format!("{case}p1")).address;

        // Twenty thousand more holders, each cloned from the published row with its own id and
        // addresses, and a superseded record each, so neither address table is trivially small.
        for seed in [
            "INSERT INTO assets SELECT (jsonb_populate_record(a, \
                 jsonb_build_object('asset_id', 'seed-' || g))).* \
             FROM assets a, generate_series(1, 20000) g",
            "INSERT INTO asset_blobs SELECT (jsonb_populate_record(b, jsonb_build_object( \
                 'asset_id', 'seed-' || g, 'address', sha256(convert_to(g || '-', 'UTF8') || b.address)))).* \
             FROM asset_blobs b, generate_series(1, 20000) g",
            "INSERT INTO asset_superseded (asset_id, position, address) \
             SELECT 'seed-' || g, 0, sha256(convert_to(g || '-superseded', 'UTF8')) FROM generate_series(1, 20000) g",
            "ANALYZE assets, asset_blobs, asset_superseded",
        ] {
            database
                .connection()
                .execute_unprepared(seed)
                .await
                .unwrap_or_else(|error| panic!("seed the plan case: {error}\n{seed}"));
        }

        let plan: Vec<String> = database
            .connection()
            .query_all_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                format!("EXPLAIN {}", super::super::FIND_REFERENCES_SQL),
                [Value::from(&address)],
            ))
            .await
            .expect("explain the holder lookup")
            .iter()
            .map(|row| row.try_get::<String>("", "QUERY PLAN"))
            .collect::<Result<_, _>>()
            .expect("read the plan");
        let plan = plan.join("\n");
        assert!(!plan.contains("Seq Scan on assets"), "{plan}");
        assert!(plan.contains("idx_asset_blobs_address"), "{plan}");
        assert!(plan.contains("idx_asset_superseded_address"), "{plan}");

        // And the statement still finds the one holder among them.
        let found = conformance::ok(index.find_references(&address).await, "find the holder");
        assert_eq!(found.len(), 1, "{found:?}");
    }

    /// Once the row that answered a replay is swept, the chain answers it: the head, or a manifest
    /// it moved past, is where the asset stands now and never a stale chain (#1598).
    #[tokio::test]
    async fn a_replay_older_than_its_row_is_answered_from_the_chain() {
        use std::sync::Arc;

        use capsule_core::crypto::hash::Hash32;

        use crate::blob::ContentAddress;
        use crate::index::{AssetIndex as _, OpAction, OpBlob, OpOutcome};

        let Some(database) = testing::start("old replays").await else {
            return;
        };
        let index = PostgresAssetIndex::new(database.connection().clone());
        let case = "op-old";
        let (asset, _) = conformance::publish(&index, case, 3).await;
        let created = conformance::head_of(&index, &asset).await;
        let op = |prior, hash: Hash32| crate::index::LifecycleOp {
            provenance: OpBlob {
                address: ContentAddress::parse(&hash.to_hex()).expect("an address"),
                size: 8,
            },
            ..conformance::op(case, 3, OpAction::MetadataUpdate, prior, hash)
        };
        let (first, second) = (Hash32([0x31; 32]), Hash32([0x32; 32]));
        let ops = [op(created, first), op(Some(first), second)];
        let mut last = 0;
        for op in &ops {
            match conformance::ok(index.apply_op(op.clone()).await, "apply") {
                OpOutcome::Applied { sync_seq, .. } => last = sync_seq,
                other => panic!("{other:?}"),
            }
        }
        let clock = Arc::new(crate::store::memory::ManualClock::new(
            ops[1].at + super::super::REPLAY_ROW - jiff::SignedDuration::from_secs(1),
        ));
        let sweeper =
            crate::store::sweep::ExpirySweeper::new(database.connection().clone(), clock.clone());
        let swept = async || {
            sweeper
                .sweep()
                .await
                .expect("a sweep")
                .removed
                .get("applied_manifests")
                .copied()
                .unwrap_or(0)
        };
        assert_eq!(swept().await, 0, "a row answers for 30 days");
        clock.advance(jiff::SignedDuration::from_secs(1));
        assert_eq!(swept().await, 2);
        for op in ops {
            assert!(matches!(
                conformance::ok(index.apply_op(op).await, "replay"),
                OpOutcome::Replayed { sync_seq, .. } if sync_seq == last
            ));
        }
    }
}
