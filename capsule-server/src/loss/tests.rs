use std::sync::Arc;

use capsule_core::crypto::hash::hash_bytes;
use jiff::Timestamp;

use super::{ReadFailures, missing, recheck, repaired};
use crate::blob::{BlobStore as _, ContentAddress, InMemoryBlobStore, Recheck};
use crate::index::memory::InMemoryAssetIndex;
use crate::index::{AssetIndex as _, BlobRecord, FeedEntry, Loss, PendingAsset};
use crate::store::memory::ManualClock;
use crate::store::{AlbumId, AssetId, BlobRole, OwnerId};

const NOW: Timestamp = Timestamp::UNIX_EPOCH;

struct Server {
    index: Arc<InMemoryAssetIndex>,
    blobs: Arc<InMemoryBlobStore>,
}

fn address(bytes: &[u8]) -> ContentAddress {
    ContentAddress::parse(&hash_bytes(bytes).to_hex()).expect("a digest is an address")
}

impl Server {
    /// A server holding one published asset, whose original is `original`.
    async fn holding(original: &[u8]) -> Self {
        let server = Self {
            index: Arc::new(InMemoryAssetIndex::new()),
            blobs: Arc::new(InMemoryBlobStore::new()),
        };
        let asset = AssetId::new("asset");
        server
            .index
            .reserve(PendingAsset {
                created_by: crate::store::UserId::new(OwnerId::new("owner").as_str()),
                asset_id: asset.clone(),
                owner_id: OwnerId::new("owner"),
                album_id: AlbumId::new("album"),
                protocol_version: "2026-01-01".to_owned(),
                crypto_suite_id: 1,
                created_at: NOW,
            })
            .await
            .expect("reserve");
        for (role, bytes) in [
            (BlobRole::Provenance, b"provenance".as_slice()),
            (BlobRole::Metadata, b"metadata"),
            (BlobRole::Original, original),
        ] {
            let address = address(bytes);
            server.blobs.put(&address, bytes).await.expect("put");
            server
                .index
                .record_blob(
                    &asset,
                    BlobRecord {
                        role,
                        address,
                        size: bytes.len() as u64,
                        manifest_sha256: None,
                        named: None,
                        amk_version: None,
                        finalized_at: NOW,
                    },
                )
                .await
                .expect("record");
        }
        server
    }

    /// The feed after `seq`.
    async fn feed(&self, seq: u64) -> Vec<FeedEntry> {
        self.index
            .feed_page(&OwnerId::new("owner"), seq, 10)
            .await
            .expect("the feed")
    }
}

#[tokio::test]
async fn damage_is_quarantined_recorded_and_published_and_a_repair_undoes_it() {
    let server = Server::holding(b"original").await;
    let original = address(b"original");
    let before = server.feed(0).await[0].clone();
    assert!(before.original_held);

    server.blobs.put(&original, b"rot").await.expect("damage");
    let found = recheck(server.index.as_ref(), server.blobs.as_ref(), &original, NOW)
        .await
        .expect("recheck");
    assert!(matches!(found, Recheck::Corrupt { size: 3, .. }));
    assert_eq!(server.blobs.stat(&original).await.expect("stat"), None);
    assert_eq!(server.blobs.quarantined().await.expect("held").len(), 1);
    let lost = server.feed(before.sync_seq).await;
    assert_eq!(lost.len(), 1, "the entry is published again");
    assert!(!lost[0].original_held);
    assert!(lost[0].blobs.is_empty());

    server
        .blobs
        .put(&original, b"original")
        .await
        .expect("repair");
    assert!(
        repaired(server.index.as_ref(), &original, NOW)
            .await
            .expect("repaired")
    );
    let back = server.feed(lost[0].sync_seq).await;
    assert_eq!(back.len(), 1);
    assert!(back[0].original_held);
    assert_eq!(back[0].blobs, before.blobs);
    assert!(
        !repaired(server.index.as_ref(), &original, NOW)
            .await
            .expect("nothing left to repair")
    );
}

#[tokio::test]
async fn an_upload_that_beat_the_record_leaves_nothing_lost() {
    let server = Server::holding(b"original").await;
    let original = address(b"original");
    // The bytes are back before the loss is written down, so no upload is left to clear it.
    assert!(
        missing(server.index.as_ref(), server.blobs.as_ref(), &original, NOW)
            .await
            .expect("missing")
    );
    assert_eq!(
        server.index.losses().await.expect("losses"),
        vec![Loss {
            address: original,
            found_at: NOW,
            repaired_at: Some(NOW)
        }]
    );
}

#[tokio::test]
async fn a_blob_no_asset_names_is_not_a_loss() {
    let server = Server::holding(b"original").await;
    let stray = address(b"stray");
    assert!(
        !missing(server.index.as_ref(), server.blobs.as_ref(), &stray, NOW)
            .await
            .expect("missing")
    );
    assert!(server.index.losses().await.expect("losses").is_empty());
}

#[tokio::test]
async fn a_reported_read_failure_is_rechecked_behind_the_reader() {
    let server = Server::holding(b"original").await;
    let original = address(b"original");
    server.blobs.put(&original, b"rot").await.expect("damage");
    let failures = ReadFailures::new(
        server.index.clone(),
        server.blobs.clone(),
        Arc::new(ManualClock::default()),
    );
    failures.report(&original);
    // One permit: having it back is the recheck being over.
    let _done = failures.busy.acquire().await.expect("the recheck finishes");
    assert_eq!(server.index.losses().await.expect("losses").len(), 1);
}
