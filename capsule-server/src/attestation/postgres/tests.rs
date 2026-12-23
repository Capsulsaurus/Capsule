/// The suite, against a real Postgres — plus the one property only the schema can show.
mod postgres_conformance {
    use capsule_core::crypto::signed_kind::SignedKind;
    use sea_orm::{ConnectionTrait as _, DbBackend, Statement};

    use super::super::PostgresReceipts;
    use crate::attestation::ReceiptLog;
    use crate::attestation::conformance::{self, Harness};
    use crate::postgres::testing;

    /// A log over one container.
    #[derive(Debug)]
    struct PostgresHarness {
        receipts: PostgresReceipts,
    }

    impl Harness for PostgresHarness {
        fn receipts(&self) -> &dyn ReceiptLog {
            &self.receipts
        }
    }

    #[tokio::test]
    async fn the_postgres_receipt_log_conforms() {
        let Some(database) = testing::start("the Postgres receipt log").await else {
            return;
        };
        let harness = PostgresHarness {
            receipts: PostgresReceipts::new(database.connection().clone()),
        };
        conformance::run_all(&harness).await;

        // Invariant 33's structural half: the table refuses a rewrite or a removal from
        // anything that reaches it without the port, which has no such method.
        let connection = database.connection();
        for statement in [
            "UPDATE custody_receipts SET asset_id = 'rewritten'",
            "UPDATE custody_receipts SET receipt = NULL WHERE receipt IS NOT NULL",
            "UPDATE custody_receipts SET ledger_seq = ledger_seq + 1 WHERE receipt IS NULL",
            "UPDATE custody_receipts SET receipt = NULL, ledger_seq = 1, receipt_seq = 77 \
             WHERE receipt IS NOT NULL",
            "DELETE FROM custody_receipts",
            "TRUNCATE custody_receipts",
        ] {
            let refused = connection
                .execute_raw(Statement::from_string(DbBackend::Postgres, statement))
                .await;
            assert!(
                refused.is_err(),
                "the receipt log must refuse `{statement}`, and it was accepted"
            );
        }
        assert!(
            !harness
                .receipts
                .filed_for_asset(&crate::store::AssetId::new("chain-asset"))
                .await
                .expect("the log answers")
                .is_empty(),
            "a refused rewrite changed nothing"
        );
    }

    /// #1242: a finalization of one owner that has not committed keeps no other owner waiting, and
    /// still keeps its own owner's next receipt behind it.
    #[tokio::test]
    async fn one_owners_open_transaction_does_not_hold_up_another() {
        use std::time::Duration;

        use sea_orm::TransactionTrait as _;

        use super::super::issue_in;
        use crate::attestation::LocalAttestationKey;

        let Some(database) = testing::start("the per-owner receipt lock").await else {
            return;
        };
        let signer = LocalAttestationKey::new(
            "capsule.test",
            capsule_core::crypto::keys::HybridSigningKey::from_seed64(&[7; 64]),
        );
        let log = PostgresReceipts::new(database.connection().clone());
        let open = database.connection().begin().await.expect("begin");
        issue_in(&open, conformance::draft("slow", "1", "a", b"one"), &signer)
            .await
            .expect("issued")
            .expect("a first receipt");

        let other = tokio::time::timeout(
            Duration::from_secs(5),
            log.issue(conformance::draft("fast", "1", "a", b"one"), &signer),
        )
        .await
        .expect("another owner's receipt does not wait")
        .expect("issued");
        assert_eq!(other.core.receipt_seq, 1);

        let same = tokio::time::timeout(
            Duration::from_millis(300),
            log.issue(conformance::draft("slow", "2", "a", b"two"), &signer),
        )
        .await;
        assert!(same.is_err(), "the owner's own chain is still serial");
        open.commit().await.expect("commit");
    }

    /// The measurement #1242 asks for: receipts per second with eight owners finalizing at once,
    /// under the table lock this replaced and under the owner's own. Prints; asserts nothing.
    #[tokio::test]
    #[ignore = "a measurement, not a check"]
    async fn measure_concurrent_finalization() {
        use std::time::{Duration, Instant};

        use sea_orm::TransactionTrait as _;

        use super::super::issue_in;
        use crate::attestation::LocalAttestationKey;

        const OWNERS: usize = 8;
        const EACH: usize = 40;

        let Some(database) = testing::start("the receipt lock measurement").await else {
            return;
        };
        let signer = std::sync::Arc::new(LocalAttestationKey::new(
            "capsule.test",
            capsule_core::crypto::keys::HybridSigningKey::from_seed64(&[7; 64]),
        ));
        for table_lock in [true, false] {
            let started = Instant::now();
            let mut owners = tokio::task::JoinSet::new();
            for owner in 0..OWNERS {
                let (connection, signer) = (database.connection().clone(), signer.clone());
                owners.spawn(async move {
                    let case = format!("load-{table_lock}-{owner}");
                    for n in 0..EACH {
                        let open = connection.begin().await.expect("begin");
                        if table_lock {
                            open.execute_unprepared(
                                "LOCK TABLE custody_receipts IN SHARE ROW EXCLUSIVE MODE",
                            )
                            .await
                            .expect("the old lock");
                        }
                        let draft = conformance::draft(&case, &n.to_string(), "a", b"one");
                        issue_in(&open, draft, signer.as_ref())
                            .await
                            .expect("issued");
                        // What the rest of a finalization's transaction still has to do.
                        tokio::time::sleep(Duration::from_millis(2)).await;
                        open.commit().await.expect("commit");
                    }
                });
            }
            while let Some(done) = owners.join_next().await {
                done.expect("an owner's uploads");
            }
            let took = started.elapsed();
            println!(
                "{} finalizations, {OWNERS} owners, {}: {took:?}",
                OWNERS * EACH,
                if table_lock {
                    "table lock"
                } else {
                    "owner lock"
                }
            );
        }
    }

    /// The upgrade drops the bytes of the receipts issued before it. They held the only instant the next
    /// boot could check its clock against, so it is kept first (CK3), and an acknowledged one stays
    /// acknowledged (CK4).
    #[tokio::test]
    async fn the_newest_instant_outlives_the_bytes_of_the_receipts_that_held_it() {
        use std::sync::Arc;

        use capsule_core::crypto::receipts::CustodyReceipt;
        use jiff::{SignedDuration, Timestamp};
        use sea_orm::{ConnectionTrait as _, DbBackend, Statement, Value};

        use super::super::PostgresReceipts;
        use crate::attestation::fill::{Reconciliation, reconcile};
        use crate::attestation::{
            AttestationContext, LocalAttestationKey, ReceiptLog as _, ReceiptPlace,
            ReceiptSigner as _, chain_hash, conformance, sign_receipt,
        };
        use crate::clock::{ClockError, check_recorded};
        use crate::index::postgres::PostgresAssetIndex;
        use crate::ledger::{InMemoryLedger, LedgerEvent, OwnerLedger as _};
        use crate::postgres::testing;
        use crate::store::memory::ManualClock;

        let signer = Arc::new(LocalAttestationKey::new(
            "capsule.test",
            capsule_core::crypto::keys::HybridSigningKey::from_seed64(&[7; 64]),
        ));
        let received: Timestamp = "2026-01-01T00:00:00Z".parse().expect("an instant");
        let old = |case: &str, seq: u64| -> CustodyReceipt {
            let draft = conformance::draft(case, "1", "a", b"one");
            let mut receipt = sign_receipt(draft, signer.as_ref(), seq, None);
            "custody-receipt/v1".clone_into(&mut receipt.core.version);
            receipt.core.owner_id = None;
            receipt.core.received_at =
                (received - SignedDuration::from_hours(24 * (2 - seq.cast_signed()))).to_string();
            receipt.server_sig =
                signer.sign(SignedKind::CustodyReceipt, &receipt.core.signing_bytes());
            receipt
        };

        for acknowledged in [false, true] {
            let Some(database) = testing::start("the newest recorded instant").await else {
                return;
            };
            let connection = database.connection();
            let index = PostgresAssetIndex::new(connection.clone());
            let log = Arc::new(PostgresReceipts::new(connection.clone()));
            let ledger = Arc::new(InMemoryLedger::new());
            // `early` sorts first, so its older receipt is the first to leave.
            let owners =
                ["early", "late"].map(|case| conformance::draft(case, "1", "a", b"").owner_id);
            for (seq, (case, owner)) in (1_u64..).zip(["early", "late"].iter().zip(&owners)) {
                let receipt = old(case, seq);
                ledger
                    .append(
                        owner,
                        LedgerEvent::Receipt {
                            receipt: Box::new(receipt.clone()),
                        },
                        received,
                        signer.as_ref(),
                    )
                    .await
                    .expect("ledgered before the upgrade");
                connection
                    .execute_raw(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        "INSERT INTO custody_receipts (receipt_seq, upload_id, asset_id, receipt, \
                     owner_id, receipt_version, receipt_hash) VALUES ($1, $2, $3, $4, $5, 1, $6)",
                        [
                            Value::from(seq.cast_signed()),
                            Value::from(receipt.core.upload_id.clone()),
                            Value::from(receipt.core.asset_id.clone()),
                            Value::from(receipt.to_canonical_cbor()),
                            Value::from(owner.as_str().to_owned()),
                            Value::from(chain_hash(&receipt).0.to_vec()),
                        ],
                    ))
                    .await
                    .expect("a receipt from before the upgrade");
            }

            let now = if acknowledged {
                received - SignedDuration::from_hours(1)
            } else {
                received
            };
            check_recorded(&index, now, acknowledged.then_some(received))
                .await
                .expect("the first boot after the upgrade");
            let attestation = AttestationContext::new(log.clone(), signer.clone(), received)
                .with_ledger(ledger.clone());
            let clock = ManualClock::new(now);
            let boot = async || {
                for owner in &owners {
                    let entries = ledger.scan(owner).await.expect("a scan").entries;
                    let context = Reconciliation {
                        receipts: log.as_ref(),
                        ledger: ledger.as_ref(),
                        attestation: Some(&attestation),
                        clock: &clock,
                        settled: now,
                    };
                    reconcile(&context, owner, &entries)
                        .await
                        .expect("reconciled");
                }
            };

            // Without a head to keep the instant in, the receipt stays where it is.
            boot().await;
            for owner in &owners {
                let filed = log.page(owner, None, 10).await.expect("the receipts");
                assert!(matches!(filed[0].place, ReceiptPlace::Held(_)));
                // What the previous release left: a head with no instant.
                connection
                    .execute_raw(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        "INSERT INTO owner_ledger_heads (owner_id, ledger_seq, ledger_hash) \
                     VALUES ($1, 1, $2)",
                        [
                            Value::from(owner.as_str().to_owned()),
                            Value::from(vec![0_u8; 32]),
                        ],
                    ))
                    .await
                    .expect("a head from before the upgrade");
            }
            boot().await;
            for owner in &owners {
                let filed = log.page(owner, None, 10).await.expect("the receipts");
                assert!(matches!(filed[0].place, ReceiptPlace::Ledger(1)));
            }

            check_recorded(&index, now, None)
                .await
                .expect("the same clock boots again");
            let behind = check_recorded(&index, now - SignedDuration::from_hours(1), None).await;
            assert!(
                matches!(behind, Err(ClockError::Behind { recorded, .. }) if recorded == now),
                "acknowledged: {acknowledged}: {behind:?}"
            );
        }
    }

    /// The upgrade empties old receipts while the server appends. An append that records a newer
    /// instant after the look for one, and before the write of the receipt's, keeps its own (CK3).
    #[tokio::test]
    async fn an_append_beside_the_upgrade_keeps_its_newer_instant() {
        use jiff::{SignedDuration, Timestamp};
        use sea_orm::{ConnectionTrait as _, DbBackend, Statement, TransactionTrait as _, Value};

        use super::super::PostgresReceipts;
        use crate::attestation::{
            LocalAttestationKey, ReceiptLog as _, ReceiptPlace, ReceiptSigner as _, chain_hash,
            conformance, sign_receipt,
        };
        use crate::index::AssetIndex as _;
        use crate::index::postgres::PostgresAssetIndex;
        use crate::postgres::testing;

        let Some(database) = testing::start("an append beside the upgrade").await else {
            return;
        };
        let connection = database.connection();
        let log = PostgresReceipts::new(connection.clone());
        let received: Timestamp = "2026-01-01T00:00:00Z".parse().expect("an instant");
        let appended = received + SignedDuration::from_hours(1);

        let signer = LocalAttestationKey::new(
            "capsule.test",
            capsule_core::crypto::keys::HybridSigningKey::from_seed64(&[7; 64]),
        );
        let draft = conformance::draft("beside", "1", "a", b"one");
        let owner = draft.owner_id.clone();
        let mut receipt = sign_receipt(draft, &signer, 1, None);
        "custody-receipt/v1".clone_into(&mut receipt.core.version);
        receipt.core.owner_id = None;
        receipt.core.received_at = received.to_string();
        receipt.server_sig = signer.sign(SignedKind::CustodyReceipt, &receipt.core.signing_bytes());
        let hash = chain_hash(&receipt);
        for (sql, values) in [
            (
                "INSERT INTO custody_receipts (receipt_seq, upload_id, asset_id, receipt, \
                   owner_id, receipt_version, receipt_hash) VALUES (1, $1, $2, $3, $4, 1, $5)",
                vec![
                    Value::from(receipt.core.upload_id.clone()),
                    Value::from(receipt.core.asset_id.clone()),
                    Value::from(receipt.to_canonical_cbor()),
                    Value::from(owner.as_str().to_owned()),
                    Value::from(hash.0.to_vec()),
                ],
            ),
            (
                "INSERT INTO owner_ledger_heads (owner_id, ledger_seq, ledger_hash) \
                 VALUES ($1, 1, $2)",
                vec![
                    Value::from(owner.as_str().to_owned()),
                    Value::from(vec![0_u8; 32]),
                ],
            ),
        ] {
            connection
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    sql,
                    values,
                ))
                .await
                .expect("what the previous release left");
        }

        // The append: its instant is written and not yet committed, so the look does not see it
        // and the update waits for it.
        let append = connection.begin().await.expect("the append's transaction");
        append
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE owner_ledger_heads SET ledger_seq = 2, recorded_at = $2 \
                 WHERE owner_id = $1",
                [
                    Value::from(owner.as_str().to_owned()),
                    Value::from(appended.as_microsecond()),
                ],
            ))
            .await
            .expect("the append records its instant");
        let (emptied, ()) = tokio::join!(log.ledgered(&hash, 1), async {
            testing::until_waiting(&database, "UPDATE owner_ledger_heads%").await;
            append.commit().await.expect("the append commits");
        });
        emptied.expect("the receipt's bytes are dropped");

        let newest = PostgresAssetIndex::new(connection.clone())
            .newest_recorded()
            .await
            .expect("the newest instant");
        assert_eq!(newest, Some(appended));
        let filed = log.page(&owner, None, 10).await.expect("the receipts");
        assert!(matches!(filed[0].place, ReceiptPlace::Ledger(1)));
    }
}
