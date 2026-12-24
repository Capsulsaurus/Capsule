/// The suite, against a real Postgres.
mod postgres_conformance {
    use super::super::PostgresCollection;
    use crate::gc::CollectionStore;
    use crate::gc::conformance::{self, Harness};
    use crate::postgres::testing;

    /// A store over one container.
    #[derive(Debug)]
    struct PostgresHarness {
        marks: PostgresCollection,
    }

    impl Harness for PostgresHarness {
        fn marks(&self) -> &dyn CollectionStore {
            &self.marks
        }
    }

    #[tokio::test]
    async fn the_postgres_collection_store_conforms() {
        let Some(database) = testing::start("the Postgres collection store").await else {
            return;
        };
        let harness = PostgresHarness {
            marks: PostgresCollection::new(database.connection().clone()),
        };
        conformance::run_all(&harness).await;
        conformance::run_collector(std::sync::Arc::new(harness.marks)).await;
    }

    /// What each column that could hold a content address is to the collector: `None` when
    /// [`crate::gc::References`] reads it, or why a blob only it names may go.
    const ADDRESS_COLUMNS: &[(&str, &str, Option<&str>)] = &[
        (
            "album_key_escrows",
            "blob",
            Some("sealed bytes, not an address"),
        ),
        (
            "applied_manifests",
            "manifest_hash",
            Some("a replay's key; the manifest itself is a provenance blob"),
        ),
        ("asset_blobs", "address", None),
        (
            "asset_let_go",
            "address",
            Some("what an asset let go of, which holds nothing"),
        ),
        ("asset_superseded", "address", None),
        (
            "assets",
            "named_metadata",
            Some("a blob still to arrive, which its upload session holds"),
        ),
        (
            "assets",
            "named_original",
            Some("a blob still to arrive, which its upload session holds"),
        ),
        ("auth_sessions", "cohort_hash", Some("not a blob")),
        ("auth_sessions", "ip_address", Some("not a blob")),
        ("collection_marks", "address", Some("the collector's own")),
        ("custody_receipt_heads", "receipt_hash", Some("not a blob")),
        ("custody_receipts", "receipt_hash", Some("not a blob")),
        ("device_cohorts", "cohort_hash", Some("not a blob")),
        ("drop_inbox", "address", None),
        ("escrows", "blob", Some("sealed bytes, not an address")),
        (
            "federated_reports",
            "asset_hash",
            Some("a report's subject, which holds nothing"),
        ),
        (
            "federation_accepted_entries",
            "metadata_blob",
            Some("a peer's feed; the bytes held here are claimed"),
        ),
        (
            "federation_accepted_entry_blobs",
            "address",
            Some("a peer's feed; the bytes stay at the peer"),
        ),
        (
            "federation_pulled_assets",
            "metadata_blob",
            Some("claimed in federation_pulled_metadata_blobs"),
        ),
        ("federation_pulled_metadata_blobs", "address", None),
        (
            "federation_rejected_hashes",
            "hash",
            Some("refused, so never stored"),
        ),
        (
            "lost_blobs",
            "address",
            Some("what is missing, not what is kept"),
        ),
        ("owner_ledger_heads", "ledger_hash", Some("not a blob")),
        (
            "quota_attributions",
            "address",
            Some("who pays; released by the sweep"),
        ),
        (
            "quota_pulled_holdings",
            "address",
            Some("who pays; follows the claims"),
        ),
        (
            "scrub_position",
            "after_address",
            Some("where a walk stopped"),
        ),
        (
            "sealed_identities",
            "blob",
            Some("sealed bytes, not an address"),
        ),
        (
            "share_serves",
            "address",
            Some("an asset's blobs, which the asset holds, and the record in shares.metadata"),
        ),
        ("shares", "metadata", None),
        (
            "upload_hand_offs",
            "address",
            Some(
                "the digest of a bundle, which is never stored; its members are held by their asset",
            ),
        ),
        ("upload_sessions", "blob_role", Some("not an address")),
        ("upload_sessions", "expected_hash", None),
    ];

    /// #1366, #1367: a table that comes to name blobs must be asked before one is removed. A new
    /// column whose name says it holds a digest fails this until it is read or exempted.
    #[tokio::test]
    async fn every_address_column_is_a_reference_or_says_why_not() {
        use sea_orm::{ConnectionTrait as _, DbBackend, Statement};

        let Some(database) = testing::start("the address columns").await else {
            return;
        };
        let found: Vec<(String, String)> = database
            .connection()
            .query_all_raw(Statement::from_string(
                DbBackend::Postgres,
                "SELECT table_name::TEXT AS t, column_name::TEXT AS c \
                 FROM information_schema.columns WHERE table_schema = 'public' \
                 AND column_name ~ 'address|hash|sha256|digest|blob|serves|metadata|provenance|named' \
                 AND data_type IN ('text', 'bytea', 'ARRAY', 'jsonb') \
                 ORDER BY table_name COLLATE \"C\", column_name COLLATE \"C\"",
            ))
            .await
            .expect("the schema lists")
            .iter()
            .map(|row| {
                (
                    row.try_get("", "t").expect("a table"),
                    row.try_get("", "c").expect("a column"),
                )
            })
            .collect();
        let known: Vec<(String, String)> = ADDRESS_COLUMNS
            .iter()
            .map(|(table, column, _)| ((*table).to_owned(), (*column).to_owned()))
            .collect();
        assert_eq!(
            found, known,
            "a column that may name a blob is new or gone: read it in `gc::References`, or say \
             here why the collector need not"
        );
    }
}
