/// The suite, against a real Postgres — plus the one property only the schema can show.
mod postgres_conformance {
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
}
