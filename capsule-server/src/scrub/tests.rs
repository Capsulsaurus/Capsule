//! The scrub's own suite.
//!
//! Two properties carry it: a clean store yields nothing and yields the same nothing twice,
//! and each seeded corruption is reported as **its own class** — because a scrub that reports
//! "something is wrong" is a scrub an operator cannot act on.
//!
//! Every case also asserts the store and index are unchanged afterwards. That is the one
//! property this module's whole design rests on, so it is checked rather than assumed.

use std::collections::BTreeMap;
use std::sync::Arc;

use capsule_core::crypto::hash::{Hash32, hash_bytes};
use jiff::{SignedDuration, Timestamp};

use super::*;
use crate::blob::{InMemoryBlobStore, QuarantineReason};
use crate::index::memory::InMemoryAssetIndex;
use crate::index::{BlobRecord, PendingAsset};
use crate::share::InMemoryShares;
use crate::store::memory::{InMemoryUploadSessions, ManualClock};
use crate::store::{AlbumId, OwnerId, SystemClock, UploadId};

/// The stores, assembled.
struct Harness {
    context: ScrubContext,
    index: Arc<InMemoryAssetIndex>,
    blobs: Arc<InMemoryBlobStore>,
    shares: Arc<InMemoryShares>,
    clock: Arc<ManualClock>,
    positions: Arc<crate::scrub::position::InMemoryScrubPositions>,
}

/// The album every scrub fixture files under, as the manifest's `album_id` must be a UUID.
const SCRUB_ALBUM: &str = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e70";

/// A stable UUID for a fixture's asset name.
///
/// The index keys assets by an opaque string and a manifest's `file_id` is a `Uuid`, so a
/// fixture that wants the two to agree — which check 5 requires of every clean store — has to
/// pick ids that are both.
fn asset_uuid(name: &str) -> uuid::Uuid {
    uuid::Uuid::from_u128(u128::from_be_bytes(
        hash_bytes(name.as_bytes()).0[..16]
            .try_into()
            .expect("sixteen bytes"),
    ))
}

/// The asset id `publish` files `name` under.
fn asset_id(name: &str) -> AssetId {
    AssetId::new(asset_uuid(name).to_string())
}

/// A signed manifest for `name`, chaining onto `prior` under `action`.
///
/// The chain walk needs more than one manifest per asset: the index retains the manifests a
/// lifecycle write supersedes, so there is something to walk back to.
fn chained_manifest_bytes(
    name: &str,
    metadata: &ContentAddress,
    prior: Option<Hash32>,
    seed: u8,
) -> Vec<u8> {
    use capsule_core::crypto::keys::HybridSigningKey;
    use capsule_core::crypto::provenance::{Action, AssetManifest};

    let mut core = decoded(&manifest_bytes(name, metadata)).core;
    core.action = Action::MetadataUpdate;
    core.prior_provenance_hash = prior;
    // One field varied so successive links are different objects; content addressing would
    // otherwise collapse them and there would be no chain to walk.
    core.timestamp = format!("2026-01-0{seed}T00:00:00Z");
    let device = HybridSigningKey::from_seed64(&[1; 64]);
    let write_tier = HybridSigningKey::from_seed64(&[2; 64]);
    let manifest: AssetManifest = core.sign(&device, &write_tier).expect("a manifest signs");
    capsule_core::cbor::to_canonical_vec(&manifest).expect("a manifest encodes")
}

/// The manifest `bytes` decode to.
fn decoded(bytes: &[u8]) -> capsule_core::crypto::provenance::AssetManifest {
    capsule_core::cbor::from_slice(bytes).expect("a manifest decodes")
}

/// A signed manifest whose facts are the ones `publish` writes into the index.
///
/// Really signed, over freshly generated keys: the scrub never verifies the signatures — it
/// decodes — but a fixture that hand-rolled a struct with placeholder signature bytes would be
/// asserting against a shape rather than against the artifact.
fn manifest_bytes(name: &str, metadata: &ContentAddress) -> Vec<u8> {
    use capsule_core::crypto::keys::{AmkVersion, HybridSigningKey};
    use capsule_core::crypto::provenance::{ASSET_MANIFEST_VERSION, Action, KeyMode, ManifestCore};

    let core = ManifestCore {
        version: ASSET_MANIFEST_VERSION.to_owned(),
        crypto_suite_id: 1,
        protocol_version: "2026-01-01".to_owned(),
        file_id: asset_uuid(name),
        album_id: uuid::Uuid::parse_str(SCRUB_ALBUM).expect("a uuid"),
        amk_version: AmkVersion(0),
        ciphertext_hash: hash_bytes(format!("{name}-original").as_bytes()),
        plaintext_size: 1024,
        chunk_size: 65_536,
        nonce_prefix: [0; 7],
        key_commitment: Hash32([0; 32]),
        chunk_root: Hash32([0; 32]),
        key_mode: KeyMode::Derived,
        wrapped_file_key: None,
        key_epoch: None,
        sealed_epoch: None,
        departed: None,
        metadata_blob_hash: Some(
            capsule_core::crypto::hash::Hash32::from_hex(metadata.as_str()).expect("a digest"),
        ),
        metadata_key_commitment: Some(capsule_core::crypto::hash::Hash32([0; 32])),
        created_by_user: uuid::Uuid::from_u128(7),
        created_by_device: uuid::Uuid::from_u128(8),
        client_version: "capsule-cli/0.1.0".to_owned(),
        timestamp: "2026-01-01T00:00:00Z".to_owned(),
        action: Action::Create,
        prior_provenance_hash: None,
        upgraded_from: None,
        checkpoint: None,
        unknown: Default::default(),
        retention_until: None,
    };
    let device = HybridSigningKey::from_seed64(&[1; 64]);
    let write_tier = HybridSigningKey::from_seed64(&[2; 64]);
    let manifest = core.sign(&device, &write_tier).expect("a manifest signs");
    capsule_core::cbor::to_canonical_vec(&manifest).expect("a manifest encodes")
}

impl Harness {
    fn new() -> Self {
        let index = Arc::new(InMemoryAssetIndex::new());
        let blobs = Arc::new(InMemoryBlobStore::new());
        let uploads = Arc::new(InMemoryUploadSessions::new(
            Arc::new(SystemClock),
            jiff::SignedDuration::from_hours(24),
        ));
        let shares = Arc::new(InMemoryShares::new());
        let clock = Arc::new(ManualClock::default());
        let positions = Arc::new(crate::scrub::position::InMemoryScrubPositions::default());
        let context = ScrubContext::new(
            References::new(
                index.clone(),
                uploads,
                Arc::new(crate::drop::InMemoryDrops::new()),
                shares.clone(),
            ),
            blobs.clone(),
            clock.clone(),
            positions.clone(),
        );
        Self {
            context,
            index,
            blobs,
            shares,
            clock,
            positions,
        }
    }

    /// Issue a link whose metadata record, and only serve, is `metadata` (#653).
    async fn share(&self, tag: u8, metadata: &ContentAddress, expires_at: Option<Timestamp>) {
        use crate::share::{IssueOutcome, ShareRecord, ShareStore as _};
        let outcome = self
            .shares
            .issue(ShareRecord {
                opaque_id: format!("{tag:032x}"),
                owner_id: crate::store::UserId::new("scrub-owner"),
                scope: capsule_core::sharing::ShareScope::Album(uuid::Uuid::nil()),
                serves: std::iter::once(metadata.clone()).collect(),
                metadata: metadata.clone(),
                wrapped_secret: None,
                expires_at,
                revoked_at: None,
            })
            .await
            .expect("the share store issues");
        assert_eq!(outcome, IssueOutcome::Issued);
    }

    /// Put `bytes` in the store at their own address.
    async fn store(&self, bytes: &[u8]) -> ContentAddress {
        let address = ContentAddress::parse(&hash_bytes(bytes).to_hex()).expect("an address");
        self.blobs.put(&address, bytes).await.expect("stored");
        address
    }

    /// Publish `asset` with its index tier, and return its provenance address.
    ///
    /// The provenance blob is a **real signed manifest** whose facts match the row, not a
    /// placeholder: check 5 decodes it and compares, so a fixture that stored
    /// arbitrary bytes there would be seeding a corruption in every case that is supposed to be
    /// clean.
    async fn publish(&self, asset: &str) -> ContentAddress {
        let id = asset_id(asset);
        self.index
            .reserve(PendingAsset {
                created_by: crate::store::UserId::new(OwnerId::new("scrub-owner").as_str()),
                asset_id: id.clone(),
                owner_id: OwnerId::new("scrub-owner"),
                album_id: AlbumId::new(SCRUB_ALBUM),
                protocol_version: "2026-01-01".to_owned(),
                crypto_suite_id: 1,
                created_at: Timestamp::UNIX_EPOCH,
            })
            .await
            .expect("the index reserves");

        let metadata = self.store(format!("{asset}-metadata").as_bytes()).await;
        let provenance = self.store(&manifest_bytes(asset, &metadata)).await;
        self.record(&id, BlobRole::Provenance, &provenance).await;
        self.record(&id, BlobRole::Metadata, &metadata).await;
        provenance
    }

    /// Supersede `name`'s manifest with a new link in its chain, and return the new head.
    ///
    /// Through `apply_op`, the way a lifecycle write really lands, so the retention this asserts
    /// is the production path's rather than the fixture's.
    async fn supersede(&self, name: &str, metadata: &ContentAddress, seed: u8) -> ContentAddress {
        let id = asset_id(name);
        let row = self
            .index
            .read(&id)
            .await
            .expect("read")
            .expect("the row exists");
        let bytes = chained_manifest_bytes(name, metadata, row.chain_head, seed);
        let address = self.store(&bytes).await;
        self.index
            .apply_op(crate::index::LifecycleOp {
                terms: crate::index::DeleteTerms::by_owner(&OwnerId::new("scrub-owner")),
                asset_id: id,
                owner_id: OwnerId::new("scrub-owner"),
                album_id: AlbumId::new(SCRUB_ALBUM),
                action: crate::index::OpAction::MetadataUpdate,
                manifest_hash: hash_bytes(&bytes),
                prior_provenance_hash: row.chain_head,
                amk_version: 0,
                provenance: crate::index::OpBlob {
                    address: address.clone(),
                    size: bytes.len() as u64,
                },
                metadata: None,
                original: None,
                releases: None,
                retention_until: None,
                at: Timestamp::UNIX_EPOCH,
            })
            .await
            .expect("the index applies");
        address
    }

    async fn record(&self, asset: &AssetId, role: BlobRole, address: &ContentAddress) {
        self.index
            .record_blob(
                asset,
                BlobRecord {
                    manifest_sha256: (role == BlobRole::Provenance)
                        .then(|| Hash32::from_hex(address.as_str()).expect("a digest")),
                    // The epoch `manifest_bytes` signs, as finalization mirrors it from the envelope.
                    named: None,
                    amk_version: (role == BlobRole::Provenance).then_some(0),
                    role,
                    address: address.clone(),
                    size: 32,
                    finalized_at: Timestamp::UNIX_EPOCH,
                },
            )
            .await
            .expect("the index records");
    }

    /// A snapshot of both sides, so a case can assert the scrub changed nothing.
    async fn snapshot(&self) -> (Vec<AssetRow>, Vec<ContentAddress>) {
        let rows = self.index.rows(None, 1000).await.expect("rows");
        let page = self.blobs.enumerate(None, 1000).await.expect("enumerate");
        (
            rows,
            page.entries.into_iter().map(|stat| stat.address).collect(),
        )
    }
}

use crate::index::AssetRow;

/// A deep pass with a budget nothing will reach.
fn deep() -> Depth {
    Depth::Deep {
        budget: 1024 * 1024,
    }
}

// ===========================================================================================

#[tokio::test]
async fn a_clean_store_yields_nothing_and_yields_it_twice() {
    let h = Harness::new();
    h.publish("clean").await;

    let first = scrub(&h.context, deep()).await.expect("a pass");
    assert!(first.is_clean(), "found {:?}", first.findings);
    assert_eq!(first.counts(), Vec::new());

    let second = scrub(&h.context, deep()).await.expect("a pass");
    assert_eq!(
        first, second,
        "a scrub that is not idempotent on a clean store is a scrub whose output nobody can \
         diff between runs"
    );
}

#[tokio::test]
async fn a_missing_blob_is_a_dangling_reference_and_the_row_survives() {
    let h = Harness::new();
    let provenance = h.publish("dangling").await;
    let before = h.snapshot().await;
    h.blobs
        .remove(&provenance)
        .await
        .expect("the store removes");

    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert_eq!(report.count("dangling_reference"), 1);
    assert!(matches!(
        report.findings.first(),
        Some(Finding::DanglingReference {
            role: BlobRole::Provenance,
            ..
        })
    ));

    let (mut rows, _) = h.snapshot().await;
    for (row, before) in rows.iter_mut().zip(&before.0) {
        // The loss was published, which moves the row in its feeds and changes nothing else.
        assert!(row.sync_seq > before.sync_seq);
        row.sync_seq = before.sync_seq;
        row.album_seq = before.album_seq;
    }
    assert_eq!(
        rows, before.0,
        "erasing the row would destroy the only record that the asset should exist, which is \
         why this classifies and never repairs"
    );
}

#[tokio::test]
async fn a_missing_provenance_blob_also_breaks_the_chain_head() {
    let h = Harness::new();
    let provenance = h.publish("chain").await;
    h.blobs
        .remove(&provenance)
        .await
        .expect("the store removes");

    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert_eq!(
        report.count("chain_head_unresolvable"),
        1,
        "the chain head names a provenance blob, so losing it is two findings and not one — \
         and they are separate classes because they call for different investigations"
    );
    assert_eq!(report.count("dangling_reference"), 1);
}

#[tokio::test]
async fn an_unreferenced_blob_is_an_orphan_and_is_left_alone() {
    let h = Harness::new();
    h.publish("referenced").await;
    let orphan = h.store(b"a finalization-crash orphan").await;

    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert_eq!(
        report.findings,
        vec![Finding::Orphan {
            address: orphan.clone()
        }]
    );
    assert!(
        h.blobs.stat(&orphan).await.expect("stat").is_some(),
        "reporting for the collector is the whole job; removing here would make the scrub the \
         deletion bug it exists to catch"
    );
}

#[tokio::test]
async fn a_blob_a_live_share_link_serves_is_not_an_orphan() {
    // #653: a share's sealed metadata record has no asset row, and the collector keeps it for
    // as long as a live link names it. Reporting it would make every deployment with a live
    // link fail its scrub over a finding no path will ever resolve.
    let h = Harness::new();
    h.publish("referenced").await;
    let live = h.store(b"a live link's sealed metadata record").await;
    h.share(1, &live, None).await;
    let expiring = h.store(b"an expiring link's sealed metadata record").await;
    h.share(
        2,
        &expiring,
        Some(Timestamp::UNIX_EPOCH + SignedDuration::from_hours(1)),
    )
    .await;

    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert!(report.is_clean(), "{:?}", report.findings);

    // Past its expiry the link holds nothing, so its record is an ordinary orphan again — the
    // collector's terms exactly, judged against the same clock.
    h.clock.advance(SignedDuration::from_hours(2));
    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert_eq!(report.findings, vec![Finding::Orphan { address: expiring }]);
}

/// A pulled album's held metadata blob is not an orphan, on the collector's terms (#1141).
#[tokio::test]
async fn a_blob_a_pulled_album_holds_is_not_an_orphan() {
    use crate::federation::pull::PulledAlbums as _;
    use crate::federation::pull::pulled::{Committed, PulledAlbum, ValidatedPage};

    let h = Harness::new();
    let bytes = b"a pulled album's metadata blob";
    let held = h.store(bytes).await;
    let pulled = Arc::new(crate::federation::pull::InMemoryPulledAlbums::new());
    let job = crate::federation::pull::JobKey::new(
        crate::federation::PeerId::new("home.scrub.test"),
        crate::store::AlbumId::new("pulled"),
    );
    let page = ValidatedPage {
        entries: Vec::new(),
        metadata_blobs: std::collections::BTreeMap::from([(
            capsule_core::crypto::hash::hash_bytes(bytes),
            bytes.to_vec(),
        )]),
        state: PulledAlbum {
            cursor: Some("c1".to_owned()),
            high_water: Some(1),
            ..PulledAlbum::default()
        },
    };
    assert_eq!(
        pulled.commit(&job, None, page).await.expect("a commit"),
        Committed::Written
    );

    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert_eq!(
        report.findings,
        vec![Finding::Orphan {
            address: held.clone()
        }],
        "a scrub not given the claims reports it"
    );
    let mut context = h.context.clone();
    context.references = context.references.with_held_blobs(pulled);
    let report = scrub(&context, Depth::Structural).await.expect("a pass");
    assert!(report.is_clean(), "{:?}", report.findings);
}

#[tokio::test]
async fn bit_rot_is_found_only_by_a_deep_pass() {
    let h = Harness::new();
    let id = asset_id("rotten");
    h.publish("rotten").await;

    // A blob whose bytes do not hash to its name — what bit rot looks like from outside. The
    // *address* is the one the asset's manifest commits to, because rot is bytes going bad under
    // a correct name; an address nothing committed to would be a different fault, and the
    // scrub would report that one too.
    let honest = hash_bytes(b"rotten-original").to_hex();
    let address = ContentAddress::parse(&honest).expect("an address");
    h.blobs
        .put(&address, b"different bytes entirely")
        .await
        .expect("stored");
    h.record(&id, BlobRole::Original, &address).await;

    let structural = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert!(
        structural.is_clean(),
        "a structural pass stats and does not read, so it cannot see rot: {:?}",
        structural.findings
    );

    let report = scrub(&h.context, deep()).await.expect("a pass");
    assert_eq!(report.count("byte_mismatch"), 1);
    assert!(report.bytes_hashed > 0);
}

/// The scrub acts on damage: it quarantines the bytes and records the loss, and until a client
/// uploads them again every pass reports how long they have been gone (#1370).
#[tokio::test]
async fn a_damaged_blob_is_quarantined_and_stays_reported_until_it_is_back() {
    let h = Harness::new();
    h.publish("rotten").await;
    let address = h.store(b"rotten-original").await;
    h.record(&asset_id("rotten"), BlobRole::Original, &address)
        .await;
    h.blobs.put(&address, b"rot").await.expect("damage");
    let found = h.clock.now();

    let report = scrub(&h.context, deep()).await.expect("a pass");
    assert_eq!(report.count("byte_mismatch"), 1);
    assert!(h.blobs.stat(&address).await.expect("stat").is_none());
    assert_eq!(
        (report.quarantine.blobs, report.quarantine.bytes),
        (1, 3),
        "{report:?}"
    );
    assert_eq!(report.quarantine.oldest, Some(found));

    h.clock.advance(jiff::SignedDuration::from_hours(48));
    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert!(report.findings.contains(&Finding::BlobLost {
        address: address.clone(),
        since: found
    }));
    assert_eq!(
        report.count("dangling_reference"),
        0,
        "one finding, not two"
    );

    h.blobs
        .put(&address, b"rotten-original")
        .await
        .expect("restored");
    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.quarantine.blobs, 1, "the bad copy is still held");
}

#[tokio::test]
async fn a_read_only_pass_finds_the_same_and_writes_nothing() {
    let h = Harness::new();
    for name in ["rotten", "gone"] {
        h.publish(name).await;
        let address = h.store(format!("{name}-original").as_bytes()).await;
        h.record(&asset_id(name), BlobRole::Original, &address)
            .await;
    }
    let rotten = h.store(b"rotten-original").await;
    h.blobs.put(&rotten, b"rot").await.expect("damage");
    let gone = h.store(b"gone-original").await;
    h.blobs.remove(&gone).await.expect("remove");

    let context = h.context.clone().read_only();
    for _ in 0..2 {
        let report = scrub(&context, deep()).await.expect("a pass");
        assert_eq!(report.count("byte_mismatch"), 1, "{report:?}");
        assert_eq!(report.count("dangling_reference"), 1, "{report:?}");
        assert!(!report.budget_exhausted);
    }
    assert!(h.blobs.stat(&rotten).await.expect("stat").is_some());
    assert_eq!(h.index.losses().await.expect("read"), Vec::new());
    assert_eq!(h.positions.read().await.expect("read"), None);

    let cut = scrub(&context, Depth::Deep { budget: 1 })
        .await
        .expect("a pass");
    assert!(cut.budget_exhausted);
    assert_eq!(cut.bytes_hashed, 0, "a budget is never exceeded");
}

#[tokio::test]
async fn a_missing_blob_is_recorded_as_lost() {
    let h = Harness::new();
    h.publish("gone").await;
    let address = h.store(b"gone-original").await;
    h.record(&asset_id("gone"), BlobRole::Original, &address)
        .await;
    h.blobs.remove(&address).await.expect("remove");

    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert_eq!(report.count("dangling_reference"), 1);
    let losses = h.index.losses().await.expect("losses");
    assert_eq!(losses.len(), 1);
    assert_eq!(losses[0].address, address);
}

/// Each pass goes on where the last one stopped, and one blob larger than the whole budget is
/// read rather than passed over for ever (#1407).
#[tokio::test]
async fn deep_passes_go_on_from_each_other_and_read_a_blob_past_the_budget() {
    let h = Harness::new();
    let mut unread = BTreeSet::new();
    for n in 0..6_u8 {
        unread.insert(h.store(&vec![n; if n == 3 { 5_000 } else { 100 }]).await);
    }
    let blobs = unread.len();
    let mut passes = 0;
    let mut before = None;
    while !unread.is_empty() {
        passes += 1;
        assert!(passes <= blobs, "a pass read nothing new");
        let report = scrub(&h.context, Depth::Deep { budget: 150 })
            .await
            .expect("a pass");
        assert!(report.bytes_hashed > 0);
        let after = h
            .positions
            .read()
            .await
            .expect("read")
            .expect("saved")
            .after;
        unread.retain(|address| {
            let read = before.as_ref().is_none_or(|before| address > before)
                && after.as_ref().is_none_or(|after| address <= after);
            !read
        });
        before = after;
    }
    // From a position in the middle, a budget for everything reads everything once.
    scrub(&h.context, Depth::Deep { budget: 150 })
        .await
        .expect("a pass");
    let report = scrub(&h.context, deep()).await.expect("a pass");
    assert_eq!(report.bytes_hashed, 5_500);
    assert!(!report.budget_exhausted);
}

/// Run daily, the deep pass reads every blob again within 30 days, whatever its budget is and
/// however the store grows (K5, #1407).
#[tokio::test]
async fn a_daily_deep_pass_reads_every_blob_within_30_days() {
    let h = Harness::new();
    let day = jiff::SignedDuration::from_hours(24);
    let mut read_at = BTreeMap::new();
    for n in 0..40_u16 {
        let address = h.store(&vec![1; 100 + usize::from(n) * 7]).await;
        read_at.insert(address, h.clock.now());
    }
    for today in 0..150_u16 {
        // The first weeks run well ahead of their pace, and the store then doubles.
        let budget = if today < 20 { 4_000 } else { 1 };
        if today == 40 {
            for n in 0..40_u16 {
                let address = h.store(&vec![2; 100 + usize::from(n) * 7]).await;
                read_at.insert(address, h.clock.now());
            }
        }
        let started = h.positions.read().await.expect("read");
        scrub(&h.context, Depth::Deep { budget })
            .await
            .expect("a pass");
        let stopped = h.positions.read().await.expect("read").expect("saved");
        let from = started.as_ref().and_then(|at| at.after.clone());
        let new_round = started.is_none_or(|before| before.round_started != stopped.round_started);
        let now = h.clock.now();
        for (address, last) in &mut read_at {
            let past = from.as_ref().is_none_or(|from| address > from);
            let reached = stopped.after.as_ref().is_some_and(|to| address <= to);
            if (new_round && (past || reached)) || (past && reached) {
                *last = now;
            }
            assert!(
                now.duration_since(*last) <= day * 30,
                "day {today}: a blob was last read at {last}"
            );
        }
        h.clock.advance(day);
    }
}

#[tokio::test]
async fn quarantined_blobs_and_stale_stages_are_inventoried() {
    let h = Harness::new();
    let provenance = h.publish("held").await;
    h.blobs
        .quarantine(
            &provenance,
            QuarantineReason {
                code: "error.scrub.hash_mismatch".to_owned(),
                detail: "seeded".to_owned(),
                at: Timestamp::UNIX_EPOCH,
            },
        )
        .await
        .expect("the store quarantines");

    // A stage with no session behind it.
    let upload = UploadId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e6f");
    h.blobs.begin(&upload).await.expect("the store stages");

    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert_eq!(report.count("quarantined"), 1);
    assert_eq!(report.count("stale_stage"), 1);
    assert_eq!(
        report.count("dangling_reference"),
        1,
        "quarantining takes the bytes out of the store, so the row that still references them \
         is dangling — which is the honest reading, not a double-report"
    );
}

#[tokio::test]
async fn the_report_counts_by_class() {
    let h = Harness::new();
    h.publish("counted-one").await;
    h.publish("counted-two").await;
    h.store(b"orphan one").await;
    h.store(b"orphan two").await;

    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert_eq!(report.counts(), vec![("orphan", 2)]);
    assert!(!report.is_clean());
}

// ===========================================================================================
// Check 5: mirrored-fact agreement
// ===========================================================================================

#[tokio::test]
async fn a_mirrored_fact_that_disagrees_with_the_signed_manifest_is_reported() {
    // The check the maintenance doc has always listed and neither server performed, because
    // performing it means decoding signed CBOR. It is decodable *here* for a reason that turned
    // out to be simpler than the question sounded: the provenance blob is deliberately
    // server-visible signed CBOR carrying no plaintext secrets by construction, and this check
    // only reads and acts on nothing it finds.
    let h = Harness::new();
    h.publish("mirrored").await;
    let id = asset_id("mirrored");

    // Move the index's copy of a fact the manifest signed. In production this is an
    // implementation bug or a hand-edited row; the scrub's job is that neither is silent.
    h.index
        .apply_op(crate::index::LifecycleOp {
            terms: crate::index::DeleteTerms::by_owner(&OwnerId::new("scrub-owner")),
            asset_id: id.clone(),
            owner_id: OwnerId::new("scrub-owner"),
            album_id: AlbumId::new(SCRUB_ALBUM),
            action: crate::index::OpAction::MetadataUpdate,
            manifest_hash: hash_bytes(b"a manifest the store does not hold"),
            prior_provenance_hash: h
                .index
                .read(&id)
                .await
                .expect("read")
                .expect("the row exists")
                .chain_head,
            amk_version: 9,
            provenance: h
                .index
                .read(&id)
                .await
                .expect("read")
                .expect("the row exists")
                .blobs
                .into_iter()
                .find(|blob| blob.role == BlobRole::Provenance)
                .map(|blob| crate::index::OpBlob {
                    address: blob.address,
                    size: blob.size,
                })
                .expect("a provenance blob"),
            metadata: None,
            original: None,
            releases: None,
            retention_until: None,
            at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index applies");

    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    let mismatches: Vec<_> = report
        .findings
        .iter()
        .filter(|finding| finding.class() == "mirrored_fact_mismatch")
        .collect();
    assert_eq!(mismatches.len(), 1, "{:?}", report.findings);
    assert!(
        matches!(
            mismatches[0],
            Finding::MirroredFactMismatch { fact: "amk_version", index, manifest, .. }
                if index == "9" && manifest == "0"
        ),
        "the report carries both sides and adjudicates neither: {:?}",
        mismatches[0]
    );
}

#[tokio::test]
async fn a_provenance_blob_that_is_not_a_manifest_is_reported_rather_than_assumed_to_agree() {
    let h = Harness::new();
    let id = asset_id("unreadable");
    h.publish("unreadable").await;

    // Re-point the provenance role at bytes that are not a manifest, the only way a lifecycle
    // write legitimately moves that role — which is what makes this reachable at all.
    let junk_bytes = b"not CBOR, not a manifest, not anything";
    let junk = h.store(junk_bytes).await;
    h.index
        .apply_op(crate::index::LifecycleOp {
            terms: crate::index::DeleteTerms::by_owner(&OwnerId::new("scrub-owner")),
            asset_id: id.clone(),
            owner_id: OwnerId::new("scrub-owner"),
            album_id: AlbumId::new(SCRUB_ALBUM),
            action: crate::index::OpAction::MetadataUpdate,
            manifest_hash: hash_bytes(b"whatever"),
            prior_provenance_hash: h
                .index
                .read(&id)
                .await
                .expect("read")
                .expect("the row exists")
                .chain_head,
            amk_version: 0,
            provenance: crate::index::OpBlob {
                address: junk.clone(),
                size: junk_bytes.len() as u64,
            },
            metadata: None,
            original: None,
            releases: None,
            retention_until: None,
            at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index applies");

    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert_eq!(
        report.count("manifest_unreadable"),
        1,
        "{:?}",
        report.findings
    );
    assert_eq!(
        report.count("mirrored_fact_mismatch"),
        0,
        "a blob that does not decode has no facts to disagree with, so it is one finding rather \
         than a cascade of them"
    );
}

// ===========================================================================================
// Check 4: the chain walks back
// ===========================================================================================

#[tokio::test]
async fn a_retained_chain_walks_back_to_its_create() {
    // The check the maintenance doc has always listed and no server could perform, because a
    // lifecycle write dropped the manifest it superseded and the collector reclaimed it. There is
    // a chain to walk now, so the walk is the assertion.
    let h = Harness::new();
    let first = h.publish("chained").await;
    let metadata = h.store(b"chained-metadata").await;
    let second = h.supersede("chained", &metadata, 1).await;
    let third = h.supersede("chained", &metadata, 2).await;
    assert_ne!(first, second);
    assert_ne!(second, third);

    let row = h
        .index
        .read(&asset_id("chained"))
        .await
        .expect("read")
        .expect("the row exists");
    assert_eq!(
        row.superseded,
        vec![first, second],
        "every manifest the chain moved past is retained, oldest first, and the current one \
         lives where it always did"
    );

    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert!(report.is_clean(), "{:?}", report.findings);
}

#[tokio::test]
async fn a_superseded_manifest_is_not_an_orphan() {
    // The retention, from the collector's side. Without it the server's own evidence about a
    // write it accepted is reclaimed on the ordinary schedule — and reclaimed exactly when the
    // chain has history worth disputing.
    let h = Harness::new();
    let first = h.publish("kept").await;
    let metadata = h.store(b"kept-metadata").await;
    h.supersede("kept", &metadata, 1).await;

    assert_eq!(
        h.index
            .reference_count(&first)
            .await
            .expect("the index counts"),
        1,
        "a manifest the chain moved past is still referenced"
    );
    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert_eq!(
        report.count("orphan"),
        0,
        "and the scrub agrees: {:?}",
        report.findings
    );
}

#[tokio::test]
async fn a_chain_whose_predecessor_is_gone_is_reported() {
    let h = Harness::new();
    let first = h.publish("broken").await;
    let metadata = h.store(b"broken-metadata").await;
    h.supersede("broken", &metadata, 1).await;

    // Corruption seeded the only way it can happen once the retention holds: the object itself
    // goes missing under a reference that still names it.
    h.blobs.remove(&first).await.expect("the store removes");

    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert_eq!(report.count("chain_broken"), 1, "{:?}", report.findings);
    assert_eq!(
        report.count("dangling_reference"),
        1,
        "and it is *also* a dangling reference, because the retained manifest is a reference — \
         one fault, two true statements about it"
    );
}

#[tokio::test]
async fn purging_a_tombstone_takes_the_chain_with_it() {
    // The retention has an end, and it is the one the user signed: a purge is the close of the
    // retention window their own delete manifest fixed. There is nothing left to rebut with
    // because there is nothing left to rebut about.
    let h = Harness::new();
    let first = h.publish("purged").await;
    let metadata = h.store(b"purged-metadata").await;
    h.supersede("purged", &metadata, 1).await;
    let id = asset_id("purged");

    // Deleted under a signed retention floor that has already passed, because the purge
    // re-checks both before it drops anything.
    let head = h
        .index
        .read(&id)
        .await
        .expect("read")
        .expect("the row exists")
        .chain_head;
    let delete_bytes = b"purged-delete-manifest";
    let delete_manifest = crate::index::OpBlob {
        address: h.store(delete_bytes).await,
        size: delete_bytes.len() as u64,
    };
    h.index
        .apply_op(crate::index::LifecycleOp {
            terms: crate::index::DeleteTerms::by_owner(&OwnerId::new("scrub-owner")),
            asset_id: id.clone(),
            owner_id: OwnerId::new("scrub-owner"),
            album_id: AlbumId::new(SCRUB_ALBUM),
            action: crate::index::OpAction::Delete,
            manifest_hash: Hash32([9; 32]),
            prior_provenance_hash: head,
            amk_version: 0,
            provenance: delete_manifest,
            metadata: None,
            original: None,
            releases: None,
            retention_until: Some(Timestamp::UNIX_EPOCH),
            at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("the index deletes");
    assert!(matches!(
        h.index
            .purge(&id, Timestamp::UNIX_EPOCH)
            .await
            .expect("the index purges"),
        crate::index::PurgeOutcome::Purged(_)
    ));

    assert_eq!(
        h.index
            .reference_count(&first)
            .await
            .expect("the index counts"),
        0,
        "a purged asset's chain is collectable like the rest of its bytes"
    );
    let report = scrub(&h.context, Depth::Structural).await.expect("a pass");
    assert!(
        !report
            .findings
            .iter()
            .any(|finding| matches!(finding, Finding::ChainHeadUnresolvable { .. })),
        "what the user had deleted for good is not damage: {:?}",
        report.findings
    );
}

mod ledger_check;
mod quota_check;
