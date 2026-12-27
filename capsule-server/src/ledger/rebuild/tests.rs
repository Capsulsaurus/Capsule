//! The rebuild's contract: drop the index, rebuild, and the rows come back; a ledger that cannot
//! prove its sequence moves the owner's epoch; damage stops only its own owner; a dry run writes
//! nothing; a row the index holds is compared, never overwritten.

use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::keys::{AmkVersion, DeviceEntry, HybridSigningKey};
use capsule_core::crypto::provenance::{
    ASSET_MANIFEST_VERSION, Action, Checkpoint, KeyMode, ManifestCore,
};
use capsule_core::crypto::signed_kind::SignedKind;

use super::*;
use crate::attestation::{LocalAttestationKey, PublishedKey, ReceiptSigner as _};
use crate::blob::InMemoryBlobStore;
use crate::index::memory::InMemoryAssetIndex;
use crate::index::{BlobOutcome, BlobRecord, NamedBlobs, PendingAsset};
use crate::ledger::directory::tests as directory_fixture;
use crate::ledger::{InMemoryLedger, LedgerEvent};
use crate::quota::InMemoryQuota;
use crate::store::memory::ManualClock;

/// The album every fixture files under.
const ALBUM: &str = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e70";

/// The account whose device signs every fixture manifest. It sorts after every named owner, so
/// its ledger (which holds only its directory) is never `report.owners[0]`.
const SIGNER: uuid::Uuid = uuid::Uuid::from_u128(0xffff_0000_0000_7000_8000_0000_0000_0007);

/// The signing device, and its key.
const DEVICE: uuid::Uuid = uuid::Uuid::from_u128(8);

fn device_key() -> HybridSigningKey {
    HybridSigningKey::from_seed64(&[1; 64])
}

/// The signer's ledger.
fn signer_owner() -> OwnerId {
    OwnerId::new(SIGNER.to_string())
}

/// The instant every fixture write happens at, so a rebuilt row's times equal the original's.
fn at() -> Timestamp {
    Timestamp::from_second(1_767_225_600).expect("a valid instant")
}

/// A stable UUID asset id for a fixture name: a manifest's `file_id` is a UUID.
fn asset(name: &str) -> AssetId {
    let id = uuid::Uuid::from_u128(u128::from_be_bytes(
        hash_bytes(name.as_bytes()).0[..16]
            .try_into()
            .expect("sixteen bytes"),
    ));
    AssetId::new(id.to_string())
}

/// What a manifest's core names, as finalization carries it to the index.
fn names(core: &ManifestCore) -> NamedBlobs {
    let address =
        |hash: Hash32| ContentAddress::parse(&hash.to_hex()).expect("a digest is an address");
    NamedBlobs {
        original: Some(address(core.ciphertext_hash)),
        metadata: core.metadata_blob_hash.map(address),
    }
}

/// A really signed `create` manifest for `asset`, committing to `metadata`, in the provenance
/// record a client stores it in.
fn manifest(asset: &AssetId, metadata: &ContentAddress) -> Vec<u8> {
    let core = ManifestCore {
        version: ASSET_MANIFEST_VERSION.to_owned(),
        crypto_suite_id: 1,
        protocol_version: "2026-01-01".to_owned(),
        file_id: uuid::Uuid::parse_str(asset.as_str()).expect("a uuid"),
        album_id: uuid::Uuid::parse_str(ALBUM).expect("a uuid"),
        amk_version: AmkVersion(0),
        ciphertext_hash: hash_bytes(b"original"),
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
        metadata_blob_hash: Some(Hash32::from_hex(metadata.as_str()).expect("a digest")),
        metadata_key_commitment: Some(Hash32([0; 32])),
        created_by_user: SIGNER,
        created_by_device: DEVICE,
        client_version: "capsule-cli/0.1.0".to_owned(),
        timestamp: "2026-01-01T00:00:00Z".to_owned(),
        action: Action::Create,
        prior_provenance_hash: None,
        upgraded_from: None,
        checkpoint: None,
        unknown: Default::default(),
        retention_until: None,
    };
    let device = device_key();
    let write_tier = HybridSigningKey::from_seed64(&[2; 64]);
    let signed = core.sign(&device, &write_tier).expect("a manifest signs");
    // What a client stores as the provenance blob: the chain head's record, not the bare
    // manifest (`UploadBundle::provenance_blob`).
    let record = capsule_core::crypto::provenance::ProvenanceRecord::new(
        uuid::Uuid::parse_str(asset.as_str()).expect("a uuid"),
        signed,
        None,
    );
    capsule_core::cbor::to_canonical_vec(&record).expect("a record encodes")
}

/// The stores a server writes to, and a rebuild reads from.
struct Server {
    index: Arc<InMemoryAssetIndex>,
    blobs: Arc<InMemoryBlobStore>,
    ledger: Arc<InMemoryLedger>,
    quotas: Arc<InMemoryQuota>,
    signer: LocalAttestationKey,
    clock: Arc<ManualClock>,
    /// The signer's identity key.
    identity: HybridSigningKey,
    /// Whether the signer's directory is still to be published before the first manifest.
    directory_pending: std::sync::atomic::AtomicBool,
}

impl Server {
    fn new() -> Self {
        Self {
            identity: HybridSigningKey::from_seed64(&[3; 64]),
            directory_pending: std::sync::atomic::AtomicBool::new(true),
            index: Arc::new(InMemoryAssetIndex::new()),
            blobs: Arc::new(InMemoryBlobStore::new()),
            ledger: Arc::new(InMemoryLedger::new()),
            quotas: Arc::new(InMemoryQuota::new()),
            signer: LocalAttestationKey::new(
                "server.test",
                HybridSigningKey::from_seed64(&[9; 64]),
            ),
            clock: Arc::new(ManualClock::new(at())),
        }
    }

    fn keys(&self) -> LedgerKeys {
        LedgerKeys::new(vec![PublishedKey {
            key_id: self.signer.key_id(),
            public: self.signer.verifying_key(),
            active_from: Timestamp::UNIX_EPOCH,
            active_to: None,
            succession: None,
        }])
    }

    /// A rebuild over these stores, into `index`.
    fn rebuild_into(&self, index: Arc<InMemoryAssetIndex>) -> RebuildContext {
        RebuildContext::new(
            index,
            self.blobs.clone(),
            self.ledger.clone(),
            self.quotas.clone(),
            self.keys(),
            self.clock.clone(),
        )
    }

    /// Append as a deployment does: through the anchor, so the index records each head. Returns
    /// the entry's ledger position.
    async fn append(&self, owner: &OwnerId, event: LedgerEvent) -> u64 {
        crate::ledger::AnchoredLedger::new(self.ledger.clone(), self.index.clone())
            .append(owner, event, at(), &self.signer)
            .await
            .expect("an append lands")
            .core
            .seq
    }

    /// Cover `owner`'s entries with a signature, as a running server does within seconds.
    async fn sign(&self, owner: &OwnerId) {
        crate::ledger::AnchoredLedger::new(self.ledger.clone(), self.index.clone())
            .checkpoint(owner, at(), &self.signer)
            .await
            .expect("a checkpoint lands");
    }

    /// Publish the signer's directory at `version` with the fixture device, `revoked` or not, as
    /// the publish route does: the copy, then the entry. A test that calls this decides the
    /// signer's directory history itself.
    async fn publish_directory(&self, version: u64, devices: Vec<DeviceEntry>) {
        self.directory_pending
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let document = directory_fixture::document(&self.identity, SIGNER, version, devices);
        let anchored = crate::ledger::AnchoredLedger::new(self.ledger.clone(), self.index.clone());
        directory_fixture::publish(
            &anchored,
            &self.signer,
            &self.identity,
            SIGNER,
            version,
            document,
            at(),
        )
        .await;
    }

    /// The fixture device's directory entry.
    fn device(revoked_at: Option<&str>) -> DeviceEntry {
        directory_fixture::device(DEVICE, &device_key(), "2025-12-01T00:00:00Z", revoked_at)
    }

    /// Publish the signer's directory once, before the first manifest, unless a test took over.
    async fn ensure_directory(&self) {
        if self
            .directory_pending
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.publish_directory(1, vec![Self::device(None)]).await;
        }
    }

    async fn store(&self, bytes: &[u8]) -> ContentAddress {
        let address = ContentAddress::parse(&hash_bytes(bytes).to_hex()).expect("an address");
        self.blobs.put(&address, bytes).await.expect("stored");
        address
    }

    /// Finalize one blob the way `upload::finalize` orders it: custody, the index write, then
    /// the indexed entry — or, with `crash`, stop after the index write.
    async fn finalize(
        &self,
        owner: &OwnerId,
        asset: &AssetId,
        role: BlobRole,
        bytes: &[u8],
        crash: bool,
    ) -> ContentAddress {
        if role == BlobRole::Provenance {
            self.ensure_directory().await;
        }
        let address = self.store(bytes).await;
        let manifest_sha256 = (role == BlobRole::Provenance).then(|| hash_bytes(bytes));
        let upload = format!("{asset}-{}", role.as_str());
        self.append(
            owner,
            LedgerEvent::Custody {
                upload_id: upload.clone(),
                asset_id: asset.as_str().to_owned(),
                blob_role: role.as_str().to_owned(),
                content_hash: hash_bytes(bytes),
                size: bytes.len() as u64,
                manifest_sha256,
                upload_user_id: SIGNER.to_string(),
                uploader_device: None,
                received_at: at().to_string(),
                reannounced: false,
            },
        )
        .await;
        let outcome = self
            .index
            .record_blob(
                asset,
                BlobRecord {
                    role,
                    address: address.clone(),
                    size: bytes.len() as u64,
                    manifest_sha256,
                    named: (role == BlobRole::Provenance)
                        .then(|| crate::ledger::manifest::parse_valid(bytes).ok())
                        .flatten()
                        .map(|manifest| names(&manifest.core)),
                    amk_version: (role == BlobRole::Provenance).then_some(0),
                    finalized_at: at(),
                },
            )
            .await
            .expect("the index records");
        let BlobOutcome::Recorded { minted, row } = outcome else {
            panic!("recording answered {outcome:?}");
        };
        if !crash {
            self.append(
                owner,
                LedgerEvent::Indexed {
                    upload_id: upload,
                    asset_id: asset.as_str().to_owned(),
                    sync_seq: minted,
                    album_seq: minted.and(row.album_seq),
                    receipt: None,
                },
            )
            .await;
        }
        address
    }

    /// Reserve and publish `name` under `owner`; with `crash`, the last indexed entry is lost.
    async fn publish(&self, owner: &OwnerId, name: &str, crash: bool) -> AssetId {
        let id = asset(name);
        self.index
            .reserve(PendingAsset {
                created_by: UserId::new(SIGNER.to_string()),
                asset_id: id.clone(),
                owner_id: owner.clone(),
                album_id: AlbumId::new(ALBUM),
                protocol_version: "2026-01-01".to_owned(),
                crypto_suite_id: 1,
                created_at: at(),
            })
            .await
            .expect("the index reserves");
        let metadata_bytes = format!("{name}-metadata").into_bytes();
        let metadata =
            ContentAddress::parse(&hash_bytes(&metadata_bytes).to_hex()).expect("an address");
        self.finalize(
            owner,
            &id,
            BlobRole::Provenance,
            &manifest(&id, &metadata),
            false,
        )
        .await;
        self.finalize(owner, &id, BlobRole::Metadata, &metadata_bytes, crash)
            .await;
        id
    }

    /// Delete `asset` the way `POST /albums/{id}/ops` orders it (#753): a lifecycle entry, the
    /// index's apply, then the entry carrying the sequence number — or, with `crash`, no second
    /// entry. `prior` overrides the predecessor the manifest names, to write one that does not
    /// chain; the index is then not asked at all, as it would refuse.
    async fn delete(&self, owner: &OwnerId, asset: &AssetId, crash: bool, prior: Option<Hash32>) {
        self.op(owner, asset, OpAction::Delete, crash, prior).await;
    }

    /// Ledger and apply a lifecycle `action` on `asset`, as the ops route does: the entry
    /// before the index call, and the position after it unless `crash`. A `prior` that is not
    /// the head is refused by the index and never applied.
    async fn op(
        &self,
        owner: &OwnerId,
        asset: &AssetId,
        action: OpAction,
        crash: bool,
        prior: Option<Hash32>,
    ) {
        let terms = crate::index::DeleteTerms::by_owner(owner);
        self.op_under(owner, asset, action, crash, prior, terms)
            .await;
    }

    /// [`op`](Self::op), under the delete terms the route decided.
    async fn op_under(
        &self,
        owner: &OwnerId,
        asset: &AssetId,
        action: OpAction,
        crash: bool,
        prior: Option<Hash32>,
        terms: crate::index::DeleteTerms,
    ) {
        let row = self.index.read(asset).await.expect("read").expect("a row");
        let chains = prior.is_none();
        let prior = prior.or(row.chain_head);
        let signed = match action {
            OpAction::Delete => Action::Delete,
            OpAction::TrashRestore => Action::TrashRestore,
            other => panic!("the fixture signs no {other:?}"),
        };
        let bytes = op_record(asset, prior.expect("a published row has a head"), signed);
        let address = self.store(&bytes).await;
        let manifest_hash = hash_bytes(&bytes);
        let event = |sync_seq| LedgerEvent::Lifecycle {
            terms: (action == OpAction::Delete).then(|| terms.clone()),
            asset_id: asset.as_str().to_owned(),
            action: action.as_str().to_owned(),
            manifest_hash: Some(manifest_hash),
            sync_seq,
            album_seq: sync_seq,
        };
        self.append(owner, event(None)).await;
        if !chains {
            return;
        }
        let outcome = self
            .index
            .apply_op(crate::index::LifecycleOp {
                terms: terms.clone(),
                asset_id: asset.clone(),
                owner_id: owner.clone(),
                album_id: row.album_id.clone(),
                action,
                manifest_hash,
                prior_provenance_hash: prior,
                amk_version: 0,
                provenance: crate::index::OpBlob {
                    address,
                    size: bytes.len() as u64,
                },
                metadata: None,
                original: None,
                releases: None,
                retention_until: (action == OpAction::Delete).then(retention),
                at: at(),
            })
            .await
            .expect("the index applies");
        let crate::index::OpOutcome::Applied { sync_seq, .. } = outcome else {
            panic!("the {action:?} answered {outcome:?}");
        };
        if !crash {
            self.append(owner, event(Some(sync_seq))).await;
        }
    }
}

/// The retention floor every fixture delete signs.
fn retention() -> Timestamp {
    Timestamp::from_second(1_769_904_000).expect("a valid instant")
}

/// A signed lifecycle `action` (a `delete` or a `trash-restore`) for `asset`, chaining onto
/// `prior`, in its provenance record. A delete signs the fixture's retention floor.
fn op_record(asset: &AssetId, prior: Hash32, action: Action) -> Vec<u8> {
    let metadata = ContentAddress::parse(&hash_bytes(b"unused").to_hex()).expect("an address");
    let created = manifest(asset, &metadata);
    let record: capsule_core::crypto::provenance::ProvenanceRecord =
        capsule_core::cbor::from_slice(&created).expect("the create record decodes");
    let mut core = record.manifest.core;
    core.action = action;
    core.metadata_blob_hash = None;
    core.metadata_key_commitment = None;
    core.prior_provenance_hash = Some(prior);
    core.retention_until = (action == Action::Delete).then(|| retention().to_string());
    let device = device_key();
    let write_tier = HybridSigningKey::from_seed64(&[2; 64]);
    let signed = core.sign(&device, &write_tier).expect("a manifest signs");
    let record = capsule_core::crypto::provenance::ProvenanceRecord::new(
        uuid::Uuid::parse_str(asset.as_str()).expect("a uuid"),
        signed,
        Some(prior),
    );
    capsule_core::cbor::to_canonical_vec(&record).expect("a record encodes")
}

/// A signed metadata edit of `asset` on `prior` that names `metadata`, in its provenance record.
fn edit_record(asset: &AssetId, prior: Hash32, metadata: &ContentAddress) -> Vec<u8> {
    later_record(asset, prior, metadata, &device_key(), |core| {
        core.action = Action::MetadataUpdate;
    })
}

/// The record of a later write of `asset` on `prior` that names `metadata`, signed by `device` once
/// `change` was made to it.
fn later_record(
    asset: &AssetId,
    prior: Hash32,
    metadata: &ContentAddress,
    device: &HybridSigningKey,
    change: impl FnOnce(&mut ManifestCore),
) -> Vec<u8> {
    let create: capsule_core::crypto::provenance::ProvenanceRecord =
        capsule_core::cbor::from_slice(&manifest(asset, metadata)).expect("decodes");
    let mut core = create.manifest.core;
    core.prior_provenance_hash = Some(prior);
    change(&mut core);
    let write_tier = HybridSigningKey::from_seed64(&[2; 64]);
    let signed = core.sign(device, &write_tier).expect("signs");
    let id = uuid::Uuid::parse_str(asset.as_str()).expect("a uuid");
    let record = capsule_core::crypto::provenance::ProvenanceRecord::new(id, signed, Some(prior));
    capsule_core::cbor::to_canonical_vec(&record).expect("encodes")
}

/// Custody of `blob` for `asset` that the upload `upload` brought.
fn custody_entry(
    asset: &AssetId,
    upload: &str,
    role: BlobRole,
    (blob, size): (Hash32, u64),
) -> LedgerEvent {
    LedgerEvent::Custody {
        upload_id: upload.to_owned(),
        asset_id: asset.as_str().to_owned(),
        blob_role: role.as_str().to_owned(),
        content_hash: blob,
        size,
        manifest_sha256: (role == BlobRole::Provenance).then_some(blob),
        upload_user_id: SIGNER.to_string(),
        uploader_device: None,
        received_at: at().to_string(),
        reannounced: false,
    }
}

/// The index's answer to the upload `upload`.
fn indexed_entry(asset: &AssetId, upload: &str, sync_seq: u64) -> LedgerEvent {
    LedgerEvent::Indexed {
        upload_id: upload.to_owned(),
        asset_id: asset.as_str().to_owned(),
        sync_seq: Some(sync_seq),
        album_seq: Some(sync_seq),
        receipt: None,
    }
}

/// The entry of a metadata edit, or of the index's answer to it.
fn edit_entry(asset: &AssetId, record: &[u8], sync_seq: Option<u64>) -> LedgerEvent {
    LedgerEvent::Lifecycle {
        terms: None,
        asset_id: asset.as_str().to_owned(),
        action: OpAction::MetadataUpdate.as_str().to_owned(),
        manifest_hash: Some(hash_bytes(record)),
        sync_seq,
        album_seq: sync_seq,
    }
}

async fn rows(index: &InMemoryAssetIndex) -> Vec<AssetRow> {
    index.rows(None, 1000).await.expect("rows")
}

fn owner(name: &str) -> OwnerId {
    OwnerId::new(name)
}

#[tokio::test]
async fn dropping_the_index_and_rebuilding_matches_the_original_and_a_rerun_changes_nothing() {
    let server = Server::new();
    let alice = owner("alice");
    server.publish(&alice, "one", false).await;
    server.publish(&alice, "two", false).await;
    let original = rows(&server.index).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    let context = server.rebuild_into(empty.clone());
    let report = rebuild(&context, Mode::Apply).await.expect("a pass");

    assert_eq!(
        rows(&empty).await,
        original,
        "the rebuilt index is not the original"
    );
    assert_eq!(
        empty.head_seq(&alice).await.expect("head"),
        server.index.head_seq(&alice).await.expect("head")
    );
    let alice_report = &report.owners[0];
    assert_eq!(alice_report.restored.len(), 2);
    assert!(
        !alice_report.epoch_bump_needed,
        "a complete ledger proves its sequence"
    );
    assert_eq!(empty.sync_epoch(&alice).await.expect("epoch"), 0);
    assert!(!report.has_faults());
    assert!(report.orphans.is_empty());
    // Quota is recomputed for the restored blobs.
    assert!(
        server
            .quotas
            .usage(&UserId::new(SIGNER.to_string()))
            .await
            .expect("usage")
            .used
            > 0
    );

    let again = rebuild(&context, Mode::Apply).await.expect("a second pass");
    assert!(
        again.owners[0].restored.is_empty(),
        "a rerun restored something"
    );
    assert_eq!(again.owners[0].agreed.len(), 2);
    assert_eq!(rows(&empty).await, original);
}

#[tokio::test]
async fn a_dry_run_reports_and_writes_nothing() {
    let server = Server::new();
    server.publish(&owner("alice"), "dry", false).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::DryRun)
        .await
        .expect("a pass");
    assert!(!report.applied);
    assert_eq!(report.owners[0].restored.len(), 1);
    assert!(rows(&empty).await.is_empty(), "a dry run wrote a row");
    assert_eq!(
        server
            .quotas
            .usage(&UserId::new(SIGNER.to_string()))
            .await
            .expect("usage")
            .used,
        0,
        "a dry run charged quota"
    );
}

#[tokio::test]
async fn a_lost_ledger_tail_bumps_the_epoch_and_numbers_the_row_above_the_head() {
    let server = Server::new();
    let alice = owner("alice");
    server.publish(&alice, "proven", false).await;
    // The process stopped after the index write and before the indexed entry.
    let lost = server.publish(&alice, "unproven", true).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");

    let alice_report = &report.owners[0];
    assert_eq!(alice_report.unprovable, vec![lost.clone()]);
    assert!(alice_report.epoch_bump_needed);
    assert_eq!(alice_report.epoch, Some(1));
    assert_eq!(empty.sync_epoch(&alice).await.expect("epoch"), 1);
    let restored = empty.read(&lost).await.expect("read").expect("restored");
    assert_eq!(
        restored.sync_seq,
        Some(2),
        "an unprovable row is numbered above every number the owner has used"
    );
}

/// Cut `owner`'s ledger after its first `keep` entries, exactly at an entry boundary: what is
/// left is a valid, shorter chain.
fn cut_at_boundary(server: &Server, owner: &OwnerId, keep: usize) -> crate::ledger::LedgerHead {
    let mut bytes = server.ledger.raw(owner);
    let entries = crate::ledger::decode_frames(&bytes).entries;
    let kept: usize = entries[..keep]
        .iter()
        .map(|entry| crate::ledger::encode_frame(entry).len())
        .sum();
    bytes.truncate(kept);
    server.ledger.replace_raw(owner, bytes);
    let last = &entries[keep - 1];
    crate::ledger::LedgerHead {
        seq: last.core.seq,
        hash: last.chain_hash(),
    }
}

/// The acceptance case of #757: on a deployment whose index survived, a ledger cut at an entry
/// boundary is reported as `BehindAnchor`, moves the owner's epoch, and is re-anchored so the
/// loss is reported once.
#[tokio::test]
async fn a_boundary_cut_is_behind_the_anchor_and_is_reanchored_under_apply() {
    let server = Server::new();
    let alice = owner("alice");
    server.publish(&alice, "kept", false).await;
    server.publish(&alice, "cut", false).await;
    let anchored = server
        .index
        .ledger_head(&alice)
        .await
        .expect("read")
        .expect("the appends anchored the head");
    assert_eq!(anchored.seq, 8, "two publishes are eight entries");
    let left = cut_at_boundary(&server, &alice, 4);

    // A dry run reports the cut and moves nothing.
    let context = server.rebuild_into(server.index.clone());
    let dry = rebuild(&context, Mode::DryRun).await.expect("a pass");
    let expected = Some(ChainFault::BehindAnchor {
        found: 4,
        anchored: 8,
    });
    assert_eq!(dry.owners[0].chain_fault, expected);
    assert!(dry.has_faults());
    assert_eq!(
        server.index.ledger_head(&alice).await.expect("read"),
        Some(anchored),
        "a dry run moved the anchor"
    );

    let applied = rebuild(&context, Mode::Apply).await.expect("a pass");
    let report = &applied.owners[0];
    assert_eq!(report.chain_fault, expected);
    assert_eq!(report.verified, 4);
    assert!(report.epoch_bump_needed);
    assert_eq!(report.epoch, Some(1));
    assert_eq!(
        server.index.ledger_head(&alice).await.expect("read"),
        Some(left),
        "the acknowledged cut re-anchors at the head that is left"
    );

    // Reported once: the next pass verifies, and the next append extends the new anchor.
    let again = rebuild(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(again.owners[0].chain_fault, None);
    server.publish(&alice, "after", false).await;
    assert_eq!(
        server
            .index
            .ledger_head(&alice)
            .await
            .expect("read")
            .map(|head| head.seq),
        Some(8)
    );
    let after = rebuild(&context, Mode::DryRun).await.expect("a pass");
    assert_eq!(after.owners[0].chain_fault, None);
}

/// Without the surviving index's anchor the same cut reads as a shorter ledger; a rebuild into an
/// empty schema anchors the chain it verified.
#[tokio::test]
async fn a_rebuild_into_an_empty_index_anchors_the_chain_it_verified() {
    let server = Server::new();
    let alice = owner("alice");
    server.publish(&alice, "kept", false).await;
    server.publish(&alice, "cut", false).await;
    let left = cut_at_boundary(&server, &alice, 4);

    let empty = Arc::new(InMemoryAssetIndex::new());
    let context = server.rebuild_into(empty.clone());
    let dry = rebuild(&context, Mode::DryRun).await.expect("a pass");
    assert_eq!(
        dry.owners[0].chain_fault, None,
        "no anchor: a boundary cut is a shorter ledger"
    );
    assert_eq!(empty.ledger_head(&alice).await.expect("read"), None);

    rebuild(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(empty.ledger_head(&alice).await.expect("read"), Some(left));
}

/// A ledger that lost every entry is not listed by the ledger at all; its anchor is what says it
/// existed, so the rebuild still reports the cut at 0, clears the anchor under `--apply`, and the
/// server writes to the owner again.
#[tokio::test]
async fn a_ledger_that_lost_every_entry_is_reported_from_its_anchor_and_reanchored() {
    let server = Server::new();
    let alice = owner("alice");
    server.publish(&alice, "gone", false).await;
    server.ledger.replace_raw(&alice, Vec::new());
    assert_eq!(
        server.ledger.owners().await.expect("owners"),
        vec![signer_owner()],
        "the ledger lists an owner with no entries"
    );

    // Until a rebuild re-anchors, the server refuses to write over the loss.
    let refused = crate::ledger::AnchoredLedger::new(server.ledger.clone(), server.index.clone())
        .append(
            &alice,
            LedgerEvent::Directory {
                user_id: "alice".to_owned(),
                directory_version: 1,
                document_hash: hash_bytes(b"directory"),
            },
            at(),
            &server.signer,
        )
        .await;
    assert!(
        matches!(
            refused,
            Err(LedgerError::Damaged {
                fault: ChainFault::BehindAnchor {
                    found: 0,
                    anchored: 4
                },
                ..
            })
        ),
        "{refused:?}"
    );

    let context = server.rebuild_into(server.index.clone());
    let dry = rebuild(&context, Mode::DryRun).await.expect("a pass");
    assert_eq!(
        dry.owners
            .iter()
            .filter(|report| report.owner != signer_owner())
            .count(),
        1,
        "the anchored owner was not walked"
    );
    assert_eq!(dry.owners[0].owner, alice);
    assert_eq!(
        dry.owners[0].chain_fault,
        Some(ChainFault::BehindAnchor {
            found: 0,
            anchored: 4
        })
    );
    assert_eq!(dry.owners[0].reanchored, None, "a dry run re-anchored");

    let applied = rebuild(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(applied.owners[0].reanchored, Some(0));
    assert_eq!(applied.owners[0].epoch, Some(1));
    assert_eq!(server.index.ledger_head(&alice).await.expect("read"), None);

    // The way out works: the owner's next write lands, from position 1.
    server.publish(&alice, "after", false).await;
    let again = rebuild(&context, Mode::DryRun).await.expect("a pass");
    assert_eq!(again.owners[0].chain_fault, None);
}

/// A rewrite the anchor caught keeps its evidence: `--apply` does not move the anchor down to
/// the entry before it.
#[tokio::test]
async fn an_anchor_mismatch_is_not_reanchored() {
    let server = Server::new();
    let alice = owner("alice");
    server.publish(&alice, "one", false).await;
    let anchored = server
        .index
        .ledger_head(&alice)
        .await
        .expect("read")
        .expect("anchored");
    let rival = crate::ledger::LedgerHead {
        seq: anchored.seq,
        hash: hash_bytes(b"another entry"),
    };
    server
        .index
        .reset_ledger_head(&alice, Some(rival))
        .await
        .expect("reset");

    let context = server.rebuild_into(server.index.clone());
    let report = rebuild(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(
        report.owners[0].chain_fault,
        Some(ChainFault::AnchorMismatch { seq: anchored.seq })
    );
    assert_eq!(
        server.index.ledger_head(&alice).await.expect("read"),
        Some(rival),
        "a caught rewrite was re-anchored away"
    );
    assert_eq!(report.owners[0].reanchored, None);

    // The operator's way out: having read the report, accept the ledger as it stands. The pass
    // still reports the mismatch; the anchor moves to the last entry before it, and the next pass
    // verifies the ledger as it now is.
    let accepting = server
        .rebuild_into(server.index.clone())
        .accepting_rewrites();
    let dry = rebuild(&accepting, Mode::DryRun).await.expect("a pass");
    assert_eq!(dry.owners[0].reanchored, None, "a dry run re-anchored");
    let accepted = rebuild(&accepting, Mode::Apply).await.expect("a pass");
    assert_eq!(
        accepted.owners[0].chain_fault,
        Some(ChainFault::AnchorMismatch { seq: anchored.seq })
    );
    assert_eq!(accepted.owners[0].reanchored, Some(anchored.seq - 1));
    assert_eq!(
        server
            .index
            .ledger_head(&alice)
            .await
            .expect("read")
            .map(|head| head.seq),
        Some(anchored.seq - 1)
    );
    let after = rebuild(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(after.owners[0].chain_fault, None);
    assert_eq!(
        server.index.ledger_head(&alice).await.expect("read"),
        Some(anchored),
        "the next pass raises the anchor to the ledger as it stands"
    );
}

#[tokio::test]
async fn a_tampered_ledger_stops_only_its_own_owner() {
    let server = Server::new();
    let alice = owner("alice");
    let bob = owner("bob");
    server.publish(&alice, "alice-one", false).await;
    let bobs_first = server.publish(&bob, "bob-one", false).await;
    let bobs_second = server.publish(&bob, "bob-two", false).await;

    // Re-sign bob's ledger from its fifth entry on under a key this server never published.
    let forger = LocalAttestationKey::new("server.test", HybridSigningKey::from_seed64(&[3; 64]));
    let scan = server.ledger.scan(&bob).await.expect("a scan");
    let mut forged = Vec::new();
    let mut head = None;
    for (at_entry, mut entry) in scan.entries.into_iter().enumerate() {
        if at_entry >= 4 {
            entry.core.server_key_id = crate::attestation::ReceiptSigner::key_id(&forger);
            entry.core.prior_entry_hash = head;
            entry.server_sig = Some(crate::attestation::ReceiptSigner::sign(
                &forger,
                SignedKind::LedgerEntry,
                &entry.core.signing_bytes(),
            ));
        }
        head = Some(entry.chain_hash());
        forged.extend_from_slice(&crate::ledger::encode_frame(&entry));
    }
    server.ledger.replace_raw(&bob, forged);

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");

    let alice_report = report
        .owners
        .iter()
        .find(|owner| owner.owner == alice)
        .expect("alice is reported");
    assert!(alice_report.chain_fault.is_none());
    assert_eq!(alice_report.restored.len(), 1);

    let bob_report = report
        .owners
        .iter()
        .find(|owner| owner.owner == bob)
        .expect("bob is reported");
    assert_eq!(bob_report.verified, 4);
    assert_eq!(
        bob_report.chain_fault,
        Some(ChainFault::UnknownKey { seq: 5 })
    );
    assert_eq!(bob_report.restored, vec![bobs_first]);
    assert!(
        empty.read(&bobs_second).await.expect("read").is_none(),
        "a row past the break was replayed"
    );
    assert_eq!(bob_report.epoch, Some(1), "a break moves the owner's epoch");
    assert_eq!(empty.sync_epoch(&alice).await.expect("epoch"), 0);
}

#[tokio::test]
async fn a_row_the_index_holds_is_compared_and_never_overwritten() {
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "held", false).await;

    // A restored backup whose row for the asset names another album.
    let backup = Arc::new(InMemoryAssetIndex::new());
    let mut rival = server.index.read(&id).await.expect("read").expect("a row");
    rival.album_id = AlbumId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5eff");
    backup.restore(rival.clone()).await.expect("seeded");

    let report = rebuild(&server.rebuild_into(backup.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert_eq!(
        report.owners[0].differs,
        vec![RowDifference {
            asset: id.clone(),
            facts: vec!["album_id"],
        }]
    );
    assert!(report.has_faults());
    assert_eq!(backup.read(&id).await.expect("read"), Some(rival));
}

#[tokio::test]
async fn a_malformed_manifest_is_quarantined_with_its_reason_and_its_entry_is_not_replayed() {
    let server = Server::new();
    let alice = owner("alice");
    let id = asset("garbled");
    server
        .index
        .reserve(PendingAsset {
            created_by: crate::store::UserId::new(alice.as_str()),
            asset_id: id.clone(),
            owner_id: alice.clone(),
            album_id: AlbumId::new(ALBUM),
            protocol_version: "2026-01-01".to_owned(),
            crypto_suite_id: 1,
            created_at: at(),
        })
        .await
        .expect("the index reserves");
    let garbage = server
        .finalize(&alice, &id, BlobRole::Provenance, b"not a manifest", false)
        .await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert_eq!(
        report.owners[0].unusable_manifests,
        vec![(id.clone(), garbage.clone(), ManifestFault::Undecodable)]
    );
    assert_eq!(report.owners[0].incomplete, vec![id]);
    let held = server.blobs.quarantined().await.expect("the hold lists");
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].address, garbage);
    assert_eq!(held[0].reason.code, error_codes::UPLOAD_ENVELOPE_REJECTED);
}

/// Reserve `name` under `owner` and finalize `provenance` as its provenance blob.
async fn reserve_with_provenance(
    server: &Server,
    owner: &OwnerId,
    name: &str,
    provenance: &[u8],
) -> (AssetId, ContentAddress) {
    let id = asset(name);
    server
        .index
        .reserve(PendingAsset {
            created_by: UserId::new(SIGNER.to_string()),
            asset_id: id.clone(),
            owner_id: owner.clone(),
            album_id: AlbumId::new(ALBUM),
            protocol_version: "2026-01-01".to_owned(),
            crypto_suite_id: 1,
            created_at: at(),
        })
        .await
        .expect("the index reserves");
    let address = server
        .finalize(owner, &id, BlobRole::Provenance, provenance, false)
        .await;
    (id, address)
}

#[tokio::test]
async fn a_record_from_a_newer_client_is_reported_and_never_quarantined() {
    let server = Server::new();
    let alice = owner("alice");
    let id = asset("from-the-future");
    let metadata = ContentAddress::parse(&hash_bytes(b"m").to_hex()).expect("an address");
    let mut record: capsule_core::crypto::provenance::ProvenanceRecord =
        capsule_core::cbor::from_slice(&manifest(&id, &metadata)).expect("a record decodes");
    record.version = capsule_core::crypto::provenance::PROVENANCE_RECORD_VERSION + 1;
    let newer = capsule_core::cbor::to_canonical_vec(&record).expect("a record encodes");
    let (_, address) = reserve_with_provenance(&server, &alice, "from-the-future", &newer).await;

    let report = rebuild(
        &server.rebuild_into(Arc::new(InMemoryAssetIndex::new())),
        Mode::Apply,
    )
    .await
    .expect("a pass");
    assert!(matches!(
        report.owners[0].unusable_manifests.as_slice(),
        [(_, held, ManifestFault::NewerVersion(_))] if *held == address
    ));
    assert!(
        server
            .blobs
            .quarantined()
            .await
            .expect("the hold lists")
            .is_empty(),
        "a newer client's record was moved to quarantine"
    );
    assert!(
        server.blobs.stat(&address).await.expect("stat").is_some(),
        "a newer client's record left the store"
    );
}

#[tokio::test]
async fn a_malformed_manifest_a_row_still_references_is_left_in_place() {
    let server = Server::new();
    let alice = owner("alice");
    let (id, garbage) =
        reserve_with_provenance(&server, &alice, "still-referenced", b"not a manifest").await;

    // A restored backup whose row still points at the bytes.
    let backup = Arc::new(InMemoryAssetIndex::new());
    let mut row = server.index.read(&id).await.expect("read").expect("a row");
    row.state = AssetState::Visible;
    row.sync_seq = Some(1);
    row.first_seq = Some(1);
    backup.restore(row).await.expect("seeded");
    assert_eq!(backup.reference_count(&garbage).await.expect("count"), 1);

    let report = rebuild(&server.rebuild_into(backup), Mode::Apply)
        .await
        .expect("a pass");
    assert_eq!(
        report.owners[0].unusable_manifests,
        vec![(id, garbage.clone(), ManifestFault::Undecodable)]
    );
    assert!(
        server
            .blobs
            .quarantined()
            .await
            .expect("the hold lists")
            .is_empty(),
        "a referenced blob was moved to quarantine"
    );
    assert!(server.blobs.stat(&garbage).await.expect("stat").is_some());
}

#[tokio::test]
async fn an_unnumbered_row_is_numbered_above_every_proven_one_whatever_its_ledger_position() {
    // The unprovable asset comes first in the ledger and the proven one after it: the restore
    // still numbers the unprovable row above the proven number, through the allocator.
    let server = Server::new();
    let alice = owner("alice");
    let first = server.publish(&alice, "first-but-unproven", true).await;
    let second = server.publish(&alice, "second-and-proven", false).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    let proven = empty.read(&second).await.expect("read").expect("a row");
    let unproven = empty.read(&first).await.expect("read").expect("a row");
    assert_eq!(proven.sync_seq, Some(2));
    assert_eq!(unproven.sync_seq, Some(3));
    assert_eq!(empty.head_seq(&alice).await.expect("head"), 3);
}

#[tokio::test]
async fn an_entry_naming_a_missing_blob_is_dangling_and_an_unnamed_blob_is_an_orphan() {
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "gone", false).await;
    let metadata = server
        .index
        .read(&id)
        .await
        .expect("read")
        .expect("a row")
        .address_for(BlobRole::Metadata)
        .cloned()
        .expect("a metadata blob");
    server.blobs.remove(&metadata).await.expect("removed");
    let stray = server.store(b"nobody names me").await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty), Mode::DryRun)
        .await
        .expect("a pass");
    assert_eq!(report.owners[0].dangling, vec![(id.clone(), metadata)]);
    assert_eq!(report.owners[0].incomplete, vec![id]);
    assert_eq!(report.orphans, vec![stray]);
}

#[tokio::test]
async fn without_keys_a_rebuild_verifies_links_and_says_so() {
    let server = Server::new();
    server.publish(&owner("alice"), "linked", false).await;
    let context = RebuildContext::new(
        Arc::new(InMemoryAssetIndex::new()),
        server.blobs.clone(),
        server.ledger.clone(),
        server.quotas.clone(),
        LedgerKeys::default(),
        server.clock.clone(),
    );
    let report = rebuild(&context, Mode::DryRun).await.expect("a pass");
    assert!(report.links_only);
    assert_eq!(report.owners[0].restored.len(), 1);
}

/// The server's minimum is in the ledger with the delete it applied to, so a rebuild reaches the
/// deadline of the live row whatever the setting is by then.
#[tokio::test]
async fn a_rebuild_counts_the_servers_minimum_as_the_index_did() {
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "purged-at-once", false).await;
    let least = 365 * 24;
    let terms = crate::index::DeleteTerms {
        min_retention_secs: least * 60 * 60,
        ..crate::index::DeleteTerms::by_owner(&alice)
    };
    server
        .op_under(&alice, &id, OpAction::Delete, false, None, terms)
        .await;
    let original = rows(&server.index).await;
    let due = at() + jiff::SignedDuration::from_hours(365 * 24);
    assert!(retention() < due, "the record asks for less");
    assert_eq!(original[0].retention_until, Some(due));
    server.sign(&alice).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert_eq!(rows(&empty).await, original);

    // The same delete uploaded again is judged by what it signs, which knows no minimum. That does not
    // bring the purge forward: the latest end that any of its entries gives counts.
    let delete = original[0].chain_head.expect("a head");
    let custody = custody_entry(&id, "again", BlobRole::Provenance, (delete, 1));
    server.append(&alice, custody).await;
    server.append(&alice, indexed_entry(&id, "again", 9)).await;
    let empty = Arc::new(InMemoryAssetIndex::new());
    rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    let rebuilt = rows(&empty).await;
    assert_eq!(rebuilt[0].state, AssetState::Tombstoned);
    assert_eq!(rebuilt[0].retention_until, Some(due));
}

/// The window of a delete by somebody who neither made the asset nor owns the album is the
/// album's, on the live row and on the one a rebuild makes from the ledger, although the record
/// signs a shorter one.
#[tokio::test]
async fn a_rebuild_counts_a_members_window_as_the_index_did() {
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "deleted-by-bob", false).await;
    let terms = crate::index::DeleteTerms {
        by: Some(UserId::new("bob")),
        album_retention_secs: 90 * 24 * 60 * 60,
        min_retention_secs: 0,
    };
    server
        .op_under(&alice, &id, OpAction::Delete, false, None, terms)
        .await;
    let original = rows(&server.index).await;
    let albums = at() + jiff::SignedDuration::from_hours(90 * 24);
    assert!(retention() < albums, "the record asks for less");
    assert_eq!(original[0].retention_until, Some(albums));
    server.sign(&alice).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert_eq!(rows(&empty).await, original);
}

/// A delete whose index write failed is sent again as it was, and the live row counts the window
/// from the try that was applied. The rebuilt one counts from the last try, answered or not: a replay
/// reads the same as a delete that an older index took again, and the photo must not go too early.
#[tokio::test]
async fn a_retried_delete_is_never_due_earlier_than_the_index_has_it() {
    let hour = jiff::SignedDuration::from_hours(1);
    for (seqs, applied) in [
        (vec![None, None, Some(3)], 1),
        // The live row counts from the first one.
        (vec![None, Some(3), None, Some(3)], 1),
        // Nothing says which try was applied, so the last one it can be.
        (vec![None, None], 1),
    ] {
        let server = Server::new();
        let alice = owner("alice");
        let id = server.publish(&alice, "retried", false).await;
        let head = server.index.read(&id).await.expect("read");
        let head = head.and_then(|row| row.chain_head).expect("a head");
        let bytes = op_record(&id, head, Action::Delete);
        server.store(&bytes).await;
        let mut tries = 0;
        for seq in seqs {
            let event = LedgerEvent::Lifecycle {
                terms: Some(crate::index::DeleteTerms::by_owner(&alice)),
                asset_id: id.as_str().to_owned(),
                action: OpAction::Delete.as_str().to_owned(),
                manifest_hash: Some(hash_bytes(&bytes)),
                sync_seq: seq,
                album_seq: seq,
            };
            let received = at() + hour * tries;
            tries += i32::from(seq.is_none());
            crate::ledger::AnchoredLedger::new(server.ledger.clone(), server.index.clone())
                .append(&alice, event, received, &server.signer)
                .await
                .expect("an append lands");
        }
        server.sign(&alice).await;

        let index = Arc::new(InMemoryAssetIndex::new());
        let report = rebuild(&server.rebuild_into(index.clone()), Mode::Apply).await;
        report.expect("a pass");
        let row = index.read(&id).await.expect("read").expect("a row");
        assert_eq!(row.state, AssetState::Tombstoned);
        assert_eq!(row.retention_until, Some(retention() + hour * applied));
    }
}

/// A purge is of what is in the trash, so an unrecorded restore before a confirmed one was refused.
#[tokio::test]
async fn a_confirmed_purge_undoes_a_restore_that_was_refused() {
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "kept out", false).await;
    server.delete(&alice, &id, false, None).await;
    let late = retention() + jiff::SignedDuration::from_hours(1);
    refused_restore(&server, &alice, &id, late).await;
    let purge_seq = server.append(&alice, purge_entry(&id)).await;
    let purged = server.index.purge(&id, retention()).await;
    purged.expect("the index purges");
    server.append(&alice, purged_entry(&id, purge_seq)).await;

    let index = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(index.clone()), Mode::Apply).await;
    report.expect("a pass");
    assert_eq!(rows(&index).await, rows(&server.index).await);
}

/// A metadata update nothing recorded, and then a recorded delete onto the head before it: the row
/// names the metadata it had, and the delete's window is its own.
#[tokio::test]
async fn a_refused_metadata_update_leaves_the_metadata_that_was_there() {
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "edited", false).await;
    let row = server.index.read(&id).await.expect("read").expect("a row");
    let head = row.chain_head.expect("a head");

    let metadata = server.store(b"metadata of a refused update").await;
    let bytes = edit_record(&id, head, &metadata);
    server.store(&bytes).await;
    server.append(&alice, edit_entry(&id, &bytes, None)).await;
    server.delete(&alice, &id, false, None).await;
    server.sign(&alice).await;

    let index = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(index.clone()), Mode::Apply).await;
    report.expect("a pass");
    assert_eq!(rows(&index).await, rows(&server.index).await);
}

/// Ops of one asset in the order they were ledgered, some of which the index never applied. The
/// next recorded one says which: it is judged over the state it chains onto, so the row is the live
/// one. Where nothing says, the window ends no earlier than either would have it.
#[tokio::test]
async fn an_op_that_was_never_applied_moves_no_deadline() {
    use Action::{Delete, TrashRestore};
    let hour = jiff::SignedDuration::from_hours(1);
    let ends = |hours: i32| Some(retention() + hour * hours);
    let tombstoned = AssetState::Tombstoned;
    // Each op: its action, the op it chains onto (0 is the create), and whether it was recorded. An
    // op is received an hour after the one before it.
    type Op = (Action, usize, bool);
    let cases: [(&str, Vec<Op>, usize, Option<Timestamp>); 7] = [
        (
            "a refused delete, then one that was applied",
            vec![(Delete, 0, false), (Delete, 0, true)],
            2,
            ends(1),
        ),
        (
            "an unrecorded delete that the next record follows was applied",
            vec![(Delete, 0, false), (Delete, 1, true)],
            2,
            ends(0),
        ),
        (
            "a refused restore moves no window that runs",
            vec![
                (Delete, 0, true),
                (TrashRestore, 1, false),
                (Delete, 1, true),
            ],
            3,
            ends(0),
        ),
        (
            "two refused ones in a row",
            vec![
                (Delete, 0, false),
                (TrashRestore, 1, false),
                (Delete, 0, true),
            ],
            3,
            ends(2),
        ),
        (
            "the first of two unrecorded ones was applied",
            vec![
                (Delete, 0, false),
                (TrashRestore, 1, false),
                (Delete, 1, true),
            ],
            3,
            ends(0),
        ),
        (
            "nothing says which delete was applied",
            vec![(Delete, 0, false), (Delete, 0, false)],
            1,
            ends(1),
        ),
        (
            "nothing says whether the delete or the restore was, and a restored photo has no end",
            vec![
                (Delete, 0, true),
                (Delete, 1, false),
                (TrashRestore, 1, false),
            ],
            2,
            None,
        ),
    ];
    for (what, ops, head, until) in cases {
        let server = Server::new();
        let alice = owner("alice");
        let id = server.publish(&alice, "raced", false).await;
        let created = server.index.read(&id).await.expect("read");
        let mut hashes = vec![created.and_then(|row| row.chain_head).expect("a head")];
        for (at_hour, (action, prior, recorded)) in ops.into_iter().enumerate() {
            let received = at() + hour * i32::try_from(at_hour).expect("a few");
            let bytes = raced_record(&id, hashes[prior], action, at_hour);
            server.store(&bytes).await;
            hashes.push(hash_bytes(&bytes));
            let op = match action {
                Delete => OpAction::Delete,
                _ => OpAction::TrashRestore,
            };
            for seq in [None, Some(3 + at_hour as u64)] {
                if seq.is_some() && !recorded {
                    continue;
                }
                let event = LedgerEvent::Lifecycle {
                    terms: (action == Delete).then(|| crate::index::DeleteTerms::by_owner(&alice)),
                    asset_id: id.as_str().to_owned(),
                    action: op.as_str().to_owned(),
                    manifest_hash: Some(hash_bytes(&bytes)),
                    sync_seq: seq,
                    album_seq: seq,
                };
                crate::ledger::AnchoredLedger::new(server.ledger.clone(), server.index.clone())
                    .append(&alice, event, received, &server.signer)
                    .await
                    .expect("an append lands");
            }
        }
        server.sign(&alice).await;

        let index = Arc::new(InMemoryAssetIndex::new());
        let report = rebuild(&server.rebuild_into(index.clone()), Mode::Apply).await;
        report.expect("a pass");
        let row = index.read(&id).await.expect("read").expect("a row");
        assert_eq!(row.state, tombstoned, "{what}");
        assert_eq!(row.retention_until, until, "{what}");
        assert_eq!(row.chain_head, Some(hashes[head]), "{what}");
        assert!(
            row.superseded.len() < hashes.len(),
            "{what}: what was refused is not of the chain"
        );
    }
}

/// [`op_record`], told apart from another by its client version.
fn raced_record(asset: &AssetId, prior: Hash32, action: Action, nth: usize) -> Vec<u8> {
    let record: capsule_core::crypto::provenance::ProvenanceRecord =
        capsule_core::cbor::from_slice(&op_record(asset, prior, action)).expect("decodes");
    let mut core = record.manifest.core;
    core.client_version = format!("raced-{nth}");
    let write_tier = HybridSigningKey::from_seed64(&[2; 64]);
    let signed = core.sign(&device_key(), &write_tier).expect("signs");
    let id = uuid::Uuid::parse_str(asset.as_str()).expect("a uuid");
    let record = capsule_core::crypto::provenance::ProvenanceRecord::new(id, signed, Some(prior));
    capsule_core::cbor::to_canonical_vec(&record).expect("a record encodes")
}

/// A rebuilt row is under the hold its owner's moderation record still shows, and the report names
/// it. One that an earlier restore already serves again is a fault the operator is told of.
#[tokio::test]
async fn a_photo_that_was_taken_down_is_rebuilt_held() {
    use crate::index::ServingHold;
    use crate::moderation::{
        InMemoryModeration, ModerationAction, ModerationEvent, ModerationStore as _,
    };
    let server = Server::new();
    let alice = owner("alice");
    let held = server.publish(&alice, "held", false).await;
    let free = server.publish(&alice, "free", false).await;
    server.sign(&alice).await;
    let moderation = Arc::new(InMemoryModeration::new());
    let event = ModerationEvent {
        user_id: UserId::new(alice.as_str()),
        action: ModerationAction::TakenDown,
        asset_id: Some(held.clone()),
        at: at(),
        reason: None,
    };
    let recorded = moderation.apply(event, None, &server.signer);
    recorded.await.expect("recorded");

    let index = Arc::new(InMemoryAssetIndex::new());
    let context = server
        .rebuild_into(index.clone())
        .with_moderation(moderation);
    for mode in [Mode::DryRun, Mode::Apply] {
        let report = rebuild(&context, mode).await.expect("a pass");
        assert_eq!(
            report.owners[0].held,
            std::slice::from_ref(&held),
            "{mode:?}"
        );
        assert!(!report.has_faults());
    }
    let hold = async |id| index.read(id).await.expect("read").expect("a row").hold;
    assert_eq!(hold(&held).await, Some(ServingHold::Takedown));
    assert_eq!(hold(&free).await, None);

    index.set_hold(&held, None).await.expect("lost");
    let report = rebuild(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.owners[0].hold_lost, std::slice::from_ref(&held));
    assert!(report.has_faults());
    assert_eq!(
        hold(&held).await,
        None,
        "a row that is there is not written"
    );
}

#[tokio::test]
async fn a_ledgered_delete_is_replayed_into_the_rebuilt_row() {
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "deleted", false).await;
    server.delete(&alice, &id, false, None).await;
    let original = rows(&server.index).await;
    assert_eq!(original[0].state, AssetState::Tombstoned);
    server.sign(&alice).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert!(!report.owners[0].epoch_bump_needed, "{report:?}");
    assert_eq!(
        rows(&empty).await,
        original,
        "the tombstone, its retention floor, the re-pointed head and the superseded create \
         all come back"
    );
    // #1128: the re-pointed head comes back at the size its bytes have, not at 0.
    let head = &rows(&empty).await[0];
    let head = head
        .blobs
        .iter()
        .find(|blob| blob.role == BlobRole::Provenance)
        .expect("the tombstone keeps its delete record");
    let held = server
        .blobs
        .stat(&head.address)
        .await
        .expect("stat")
        .expect("the delete record is stored");
    assert!(head.size > 0);
    assert_eq!(head.size, held.size);
}

#[tokio::test]
async fn a_ledgered_purge_drops_the_tombstones_references_and_keeps_the_row() {
    // The entries #767 and #811 specify: a `purge` lifecycle entry with no manifest before the
    // index's purge commits, and a `purged` one confirming it after. The purged blobs are then
    // collected, so without the entries a rebuild would report every one of them as dangling.
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "purged", false).await;
    server.delete(&alice, &id, false, None).await;
    let held = server.index.read(&id).await.expect("read").expect("a row");
    let purge_seq = server.append(&alice, purge_entry(&id)).await;
    assert!(matches!(
        server
            .index
            .purge(&id, retention())
            .await
            .expect("the index purges"),
        crate::index::PurgeOutcome::Purged(_)
    ));
    server.append(&alice, purged_entry(&id, purge_seq)).await;
    let original = rows(&server.index).await;

    // Before the collector runs, the manifests are still there: the purged tombstone comes back
    // exactly.
    let before_gc = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(before_gc.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert!(report.owners[0].dangling.is_empty(), "{report:?}");
    assert_eq!(rows(&before_gc).await, original);

    // The collector sweeps what the purge released. Nothing names the album any more, so the
    // row is the backup's alone — reported as purged, and not as damage.
    for address in held
        .blobs
        .iter()
        .map(|blob| &blob.address)
        .chain(&held.superseded)
    {
        server.blobs.remove(address).await.expect("removed");
    }
    let after_gc = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(after_gc.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert_eq!(report.owners[0].purged, vec![id]);
    assert!(report.owners[0].dangling.is_empty(), "{report:?}");
    assert!(!report.has_faults(), "{report:?}");
}

/// Ledger a `trash-restore` of `asset` accepted at `late` and hand it to the index, as the ops
/// route does: the entry first, at the instant the index is given as the op's `at`. The index
/// refuses it, so no entry carrying a position follows.
async fn refused_restore(server: &Server, owner: &OwnerId, asset: &AssetId, late: Timestamp) {
    let row = server
        .index
        .read(asset)
        .await
        .expect("read")
        .expect("a row");
    let prior = row.chain_head.expect("a published row has a head");
    let bytes = op_record(asset, prior, Action::TrashRestore);
    let address = server.store(&bytes).await;
    let manifest_hash = hash_bytes(&bytes);
    crate::ledger::AnchoredLedger::new(server.ledger.clone(), server.index.clone())
        .append(
            owner,
            LedgerEvent::Lifecycle {
                terms: None,
                asset_id: asset.as_str().to_owned(),
                action: OpAction::TrashRestore.as_str().to_owned(),
                manifest_hash: Some(manifest_hash),
                sync_seq: None,
                album_seq: None,
            },
            late,
            &server.signer,
        )
        .await
        .expect("an append lands");
    let outcome = server
        .index
        .apply_op(crate::index::LifecycleOp {
            terms: crate::index::DeleteTerms::by_owner(owner),
            asset_id: asset.clone(),
            owner_id: owner.clone(),
            album_id: row.album_id.clone(),
            action: OpAction::TrashRestore,
            manifest_hash,
            prior_provenance_hash: Some(prior),
            amk_version: 0,
            provenance: crate::index::OpBlob {
                address,
                size: bytes.len() as u64,
            },
            metadata: None,
            original: None,
            releases: None,
            retention_until: None,
            at: late,
        })
        .await
        .expect("the index answers");
    assert!(
        matches!(outcome, crate::index::OpOutcome::RetentionElapsed { .. }),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn a_restore_after_a_confirmed_purge_is_not_replayed() {
    // #871: the ledger holds the restore's entry and no position for it. It chains onto the
    // delete, so a replay that re-ran invariant 17 alone would revive a tombstone whose
    // references the purge removed. The restore here was stamped inside the window and reached
    // the index after the purge — the race only the purged row refuses — so the rebuild must
    // not judge it by its timestamp either.
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "late", false).await;
    server.delete(&alice, &id, false, None).await;
    let purge_seq = server.append(&alice, purge_entry(&id)).await;
    assert!(matches!(
        server
            .index
            .purge(&id, retention())
            .await
            .expect("the index purges"),
        crate::index::PurgeOutcome::Purged(_)
    ));
    server.append(&alice, purged_entry(&id, purge_seq)).await;
    refused_restore(&server, &alice, &id, at()).await;
    let original = rows(&server.index).await;
    assert_eq!(original[0].state, AssetState::Tombstoned);
    assert!(original[0].blobs.is_empty());

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert_eq!(
        rows(&empty).await,
        original,
        "the rebuilt row is the purged tombstone the index kept"
    );
    assert!(
        report.owners[0].unprovable.is_empty(),
        "a refused op is not an unprovable write: {report:?}"
    );
    assert!(!report.has_faults(), "{report:?}");
}

#[tokio::test]
async fn a_restore_refused_before_any_purge_is_replayed_as_unprovable() {
    // The clock half of the window is not re-run: a re-announced chain ledgers its ops at the
    // re-announce time, so `recorded_at` does not prove when the server accepted a restore.
    // A refused restore with no purge behind it is replayed the way invariant 18's refusals
    // are — the bytes are still held, nothing is lost, and the owner's epoch moves for it.
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "late", false).await;
    server.delete(&alice, &id, false, None).await;
    refused_restore(
        &server,
        &alice,
        &id,
        retention() + jiff::SignedDuration::from_hours(1),
    )
    .await;
    assert_eq!(rows(&server.index).await[0].state, AssetState::Tombstoned);
    server.sign(&alice).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    let rebuilt = rows(&empty).await;
    assert_eq!(rebuilt[0].state, AssetState::Visible);
    assert!(
        rebuilt[0]
            .blobs
            .iter()
            .any(|blob| blob.role == BlobRole::Metadata),
        "the replayed restore holds the asset's references"
    );
    assert_eq!(report.owners[0].unprovable, vec![id], "{report:?}");
    assert!(report.owners[0].epoch_bump_needed);
}

/// A retention purge entry for `asset`, as the purge worker writes it before the index call.
fn purge_entry(asset: &AssetId) -> LedgerEvent {
    LedgerEvent::Lifecycle {
        terms: None,
        asset_id: asset.as_str().to_owned(),
        action: PURGE.to_owned(),
        manifest_hash: None,
        sync_seq: None,
        album_seq: None,
    }
}

/// The confirmation the purge worker writes once the index applied the purge ledgered at
/// `purge_seq`.
fn purged_entry(asset: &AssetId, purge_seq: u64) -> LedgerEvent {
    LedgerEvent::Lifecycle {
        terms: None,
        asset_id: asset.as_str().to_owned(),
        action: PURGED.to_owned(),
        manifest_hash: None,
        sync_seq: Some(purge_seq),
        album_seq: None,
    }
}

#[tokio::test]
async fn a_purge_the_index_refused_for_a_later_ledgered_restore_keeps_every_reference() {
    // #811: the purge worker ledgers its purge at N; a restore ledgers at N+1 and commits in
    // the index first, so the index refuses the purge (`NotTombstoned`) and nothing confirms
    // it. At N the replay still has a tombstone, so a rebuild that applied every purge entry
    // would drop the original the live row keeps.
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "restored", false).await;
    server.delete(&alice, &id, false, None).await;
    server.append(&alice, purge_entry(&id)).await;
    server
        .op(&alice, &id, OpAction::TrashRestore, false, None)
        .await;
    assert_eq!(
        server
            .index
            .purge(&id, retention())
            .await
            .expect("the index answers"),
        crate::index::PurgeOutcome::NotTombstoned
    );
    let original = rows(&server.index).await;
    assert_eq!(original[0].state, AssetState::Visible);
    assert!(
        original[0]
            .blobs
            .iter()
            .any(|blob| blob.role == BlobRole::Metadata)
            && !original[0].superseded.is_empty(),
        "the live row keeps more than the restore's provenance blob: {original:?}"
    );

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert!(report.owners[0].purged.is_empty(), "{report:?}");
    assert!(!report.has_faults(), "{report:?}");
    assert_eq!(
        rows(&empty).await,
        original,
        "the rebuilt row holds every reference the live row holds"
    );
}

#[tokio::test]
async fn a_purge_whose_confirmation_was_lost_keeps_the_tombstones_references() {
    // The index purged, and the `purged` append after it was lost. The rebuild cannot tell
    // that from a refusal, so it keeps the references: a reference to a blob GC has since
    // swept is reported as dangling, never a reference the live index holds dropped.
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "unconfirmed", false).await;
    server.delete(&alice, &id, false, None).await;
    let tombstone = rows(&server.index).await;
    server.append(&alice, purge_entry(&id)).await;
    assert!(matches!(
        server
            .index
            .purge(&id, retention())
            .await
            .expect("the index purges"),
        crate::index::PurgeOutcome::Purged(_)
    ));

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert!(report.owners[0].purged.is_empty(), "{report:?}");
    assert_eq!(
        rows(&empty).await,
        tombstone,
        "the tombstone comes back with the references it held before the purge"
    );
}

/// Every blob and superseded manifest `live` references, `rebuilt` references too.
///
/// Not equality: after a purge, an op's replay supersedes the head the purge left, which the
/// live index no longer referenced, so the rebuilt row can hold one manifest more.
fn keeps_every_live_reference(rebuilt: &AssetRow, live: &AssetRow) {
    for blob in &live.blobs {
        assert!(
            rebuilt
                .blobs
                .iter()
                .any(|held| held.role == blob.role && held.address == blob.address),
            "{blob:?} is dropped: {rebuilt:?}"
        );
    }
    for address in &live.superseded {
        assert!(
            rebuilt.superseded.contains(address),
            "{address} is dropped: {rebuilt:?}"
        );
    }
    assert_eq!(
        (rebuilt.state, rebuilt.chain_head, rebuilt.retention_until),
        (live.state, live.chain_head, live.retention_until)
    );
}

/// The provenance blob `row` points at.
fn provenance(row: &AssetRow) -> ContentAddress {
    row.blobs
        .iter()
        .find(|blob| blob.role == BlobRole::Provenance)
        .map(|blob| blob.address.clone())
        .expect("a row with a provenance blob")
}

#[tokio::test]
async fn a_confirmed_purge_applies_at_its_own_position_not_its_confirmations() {
    // #811 decision 3: an op ledgered between a purge and its confirmation, and committed in
    // the index after the purge, re-adds what it adds. Applying the purge at the confirmation
    // would clear the re-delete's manifest, which the live row references.
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "between", false).await;
    server.delete(&alice, &id, false, None).await;
    let purge_seq = server.append(&alice, purge_entry(&id)).await;
    assert!(matches!(
        server
            .index
            .purge(&id, retention())
            .await
            .expect("the index purges"),
        crate::index::PurgeOutcome::Purged(_)
    ));
    server.delete(&alice, &id, false, None).await;
    server.append(&alice, purged_entry(&id, purge_seq)).await;
    let original = rows(&server.index).await;
    let redelete = provenance(&original[0]);

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert!(!report.has_faults(), "{report:?}");
    let rebuilt = rows(&empty).await;
    assert_eq!(
        provenance(&rebuilt[0]),
        redelete,
        "the re-delete's manifest is still referenced"
    );
    keeps_every_live_reference(&rebuilt[0], &original[0]);
}

#[tokio::test]
async fn a_confirmation_never_confirms_a_concurrent_pass_s_refused_purge() {
    // Two purge passes over one asset: B ledgers its purge and the index applies it; a re-delete
    // under a floor A's clock has not reached lands; A ledgers its purge and the index refuses
    // it; then B confirms. Matching B's confirmation to the latest unconfirmed purge would
    // confirm A, whose position is after the re-delete, and drop the re-delete's manifest.
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "concurrent", false).await;
    server.delete(&alice, &id, false, None).await;
    let pass_b = server.append(&alice, purge_entry(&id)).await;
    assert!(matches!(
        server
            .index
            .purge(&id, retention())
            .await
            .expect("the index purges"),
        crate::index::PurgeOutcome::Purged(_)
    ));
    server.delete(&alice, &id, false, None).await;
    server.append(&alice, purge_entry(&id)).await;
    let before_floor = retention()
        .checked_sub(jiff::SignedDuration::from_secs(1))
        .expect("an instant");
    assert_eq!(
        server
            .index
            .purge(&id, before_floor)
            .await
            .expect("the index answers"),
        crate::index::PurgeOutcome::Retained
    );
    server.append(&alice, purged_entry(&id, pass_b)).await;
    let original = rows(&server.index).await;
    let redelete = provenance(&original[0]);

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert!(!report.has_faults(), "{report:?}");
    let rebuilt = rows(&empty).await;
    assert_eq!(
        provenance(&rebuilt[0]),
        redelete,
        "the re-delete's manifest is still referenced"
    );
    keeps_every_live_reference(&rebuilt[0], &original[0]);
}

#[tokio::test]
async fn an_unrecorded_delete_that_chains_is_replayed_and_moves_the_epoch() {
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "crashed-delete", false).await;
    server.delete(&alice, &id, true, None).await;
    server.sign(&alice).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert_eq!(report.owners[0].unprovable, vec![id.clone()]);
    assert_eq!(report.owners[0].epoch, Some(1));
    let row = empty.read(&id).await.expect("read").expect("a row");
    assert_eq!(row.state, AssetState::Tombstoned);
}

#[tokio::test]
async fn an_unrecorded_op_that_does_not_chain_was_refused_and_is_not_replayed() {
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "refused-delete", false).await;
    server
        .delete(&alice, &id, true, Some(hash_bytes(b"not the head")))
        .await;
    let original = rows(&server.index).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert!(report.owners[0].unprovable.is_empty(), "{report:?}");
    assert_eq!(rows(&empty).await, original);
}

#[test]
fn only_facts_a_rebuild_can_reconstruct_are_compared() {
    let row = AssetRow {
        created_by: Some(crate::store::UserId::new(OwnerId::new("o").as_str())),
        asset_id: AssetId::new("a"),
        owner_id: OwnerId::new("o"),
        album_id: AlbumId::new("al"),
        protocol_version: "2026-01-01".to_owned(),
        crypto_suite_id: 1,
        state: AssetState::Visible,
        blobs: Vec::new(),
        first_seq: Some(1),
        sync_seq: Some(1),
        chain_head: None,
        named: None,
        album_first_seq: None,
        album_seq: None,
        amk_version: 0,
        superseded: Vec::new(),
        hold: None,
        retention_until: None,
        created_at: Timestamp::UNIX_EPOCH,
        updated_at: Timestamp::UNIX_EPOCH,
    };
    // A hold, a later number from an unledgered lifecycle write, and a retention floor are the
    // backup's alone.
    let mut held = row.clone();
    held.hold = Some(crate::index::ServingHold::Takedown);
    held.sync_seq = Some(9);
    held.retention_until = Some(Timestamp::UNIX_EPOCH);
    assert!(differences(&held, &row).is_empty());

    let mut other = row.clone();
    other.owner_id = OwnerId::new("p");
    other.crypto_suite_id = 2;
    assert_eq!(
        differences(&other, &row),
        vec!["owner_id", "crypto_suite_id"]
    );
}

/// #782: the signer's own ledger orders its directory versions and its manifests exactly, so a
/// manifest is judged by the version in force at its entry.
#[tokio::test]
async fn a_manifest_signed_by_a_device_added_after_it_in_the_ledger_is_refused() {
    let server = Server::new();
    let signer = signer_owner();
    let other = directory_fixture::device(
        uuid::Uuid::from_u128(0xA),
        &HybridSigningKey::from_seed64(&[4; 64]),
        "2025-12-01T00:00:00Z",
        None,
    );
    server.publish_directory(1, vec![other.clone()]).await;
    let id = server.publish(&signer, "early", false).await;
    server
        .publish_directory(2, vec![other, Server::device(None)])
        .await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    let owner = &report.owners[0];
    assert_eq!(owner.owner, signer);
    assert_eq!(owner.unverified_manifests.len(), 1, "{report:?}");
    assert_eq!(owner.unverified_manifests[0].0, id);
    assert_eq!(
        owner.unverified_manifests[0].2,
        Refusal::Device(capsule_core::crypto::verify_asset::RejectReason::UnknownDevice)
    );
    assert!(owner.restored.is_empty(), "{report:?}");
    assert!(
        rows(&empty).await.is_empty(),
        "an unverified row was restored"
    );
    assert!(report.has_faults());
    // The clients holding the manifest re-announce it after the epoch moves.
    assert_eq!(owner.epoch, Some(1));
}

#[tokio::test]
async fn a_manifest_signed_by_a_device_the_directory_later_revoked_still_replays() {
    let server = Server::new();
    let signer = signer_owner();
    server
        .publish_directory(1, vec![Server::device(None)])
        .await;
    server.publish(&signer, "before-revocation", false).await;
    server
        .publish_directory(2, vec![Server::device(Some("2026-06-01T00:00:00Z"))])
        .await;
    let original = rows(&server.index).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert!(!report.has_faults(), "{report:?}");
    assert_eq!(report.owners[0].restored.len(), 1);
    assert_eq!(rows(&empty).await, original);
}

#[tokio::test]
async fn a_manifest_with_no_directory_in_the_ledger_is_reported_and_a_held_row_is_left_alone() {
    let server = Server::new();
    let alice = owner("alice");
    // The signer never published: nothing vouches for its device.
    server
        .directory_pending
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let id = server.publish(&alice, "unvouched", false).await;
    let original = rows(&server.index).await;

    let report = rebuild(&server.rebuild_into(server.index.clone()), Mode::Apply)
        .await
        .expect("a pass");
    let alice_report = &report.owners[0];
    assert_eq!(alice_report.unverified_manifests.len(), 1, "{report:?}");
    assert_eq!(alice_report.unverified_manifests[0].0, id);
    assert_eq!(alice_report.unverified_manifests[0].2, Refusal::NoDirectory);
    assert!(alice_report.agreed.is_empty() && alice_report.differs.is_empty());
    assert!(
        !alice_report.epoch_bump_needed,
        "the index holds the row, so no client needs to re-announce it"
    );
    assert_eq!(
        rows(&server.index).await,
        original,
        "a held row was touched"
    );
}

#[tokio::test]
async fn a_directory_version_with_no_copy_is_reported_on_its_ledger() {
    let server = Server::new();
    let signer = signer_owner();
    server.publish(&signer, "one", false).await;
    // Version 2's copy is lost: its entry is all that is left.
    server
        .append(
            &signer,
            LedgerEvent::Directory {
                user_id: SIGNER.to_string(),
                directory_version: 2,
                document_hash: Hash32::from_bytes([7; 32]),
            },
        )
        .await;
    let later = server.publish(&signer, "two", false).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty), Mode::DryRun)
        .await
        .expect("a pass");
    let owner = &report.owners[0];
    assert_eq!(owner.unusable_directories.len(), 1, "{report:?}");
    assert_eq!(
        owner.unusable_directories[0].1,
        crate::ledger::directory::DirectoryFault::Missing
    );
    assert_eq!(
        owner.restored.len(),
        1,
        "the earlier asset verifies: {report:?}"
    );
    assert_eq!(owner.unverified_manifests.len(), 1);
    assert_eq!(owner.unverified_manifests[0].0, later);
    assert!(matches!(
        owner.unverified_manifests[0].2,
        Refusal::DirectoryUnavailable { .. }
    ));
}

/// The original a rebuilt row holds is the one its manifest names: custody of another one, which
/// no manifest landed for or whose refusal the ledger lost, neither displaces nor joins it.
#[tokio::test]
async fn a_rebuilt_row_holds_the_original_its_manifest_names() {
    let server = Server::new();
    let owner = OwnerId::new("alice");
    let id = server.publish(&owner, "named", false).await;
    server
        .finalize(&owner, &id, BlobRole::Original, b"original", false)
        .await;
    // Custody of other bytes for the same asset and role, left unresolved.
    let other = server.store(b"another original").await;
    server
        .append(
            &owner,
            LedgerEvent::Custody {
                upload_id: "named-other".to_owned(),
                asset_id: id.as_str().to_owned(),
                blob_role: BlobRole::Original.as_str().to_owned(),
                content_hash: hash_bytes(b"another original"),
                size: 16,
                manifest_sha256: None,
                upload_user_id: owner.as_str().to_owned(),
                uploader_device: None,
                received_at: at().to_string(),
                reannounced: false,
            },
        )
        .await;
    let live = server.index.read(&id).await.expect("read").expect("a row");

    let empty = Arc::new(InMemoryAssetIndex::new());
    rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    let rebuilt = empty.read(&id).await.expect("read").expect("a row");
    assert_eq!(rebuilt.named, live.named);
    assert_eq!(rebuilt.blobs, live.blobs);
    assert!(rebuilt.blobs.iter().all(|blob| blob.address != other));
}

/// A rebuilt row comes back at its own number in both sequences, and the next publication in its
/// album takes the album's next: what the owner published elsewhere moves only the owner's.
#[tokio::test]
async fn a_rebuilt_row_keeps_its_number_in_both_sequences() {
    let server = Server::new();
    let alice = owner("alice");
    let first = server.publish(&alice, "first", false).await;
    // Something in another album, which this ledger says nothing about.
    let elsewhere = AssetId::new("elsewhere");
    server
        .index
        .reserve(PendingAsset {
            created_by: crate::store::UserId::new(alice.as_str()),
            asset_id: elsewhere.clone(),
            owner_id: alice.clone(),
            album_id: AlbumId::new("another-album"),
            protocol_version: "2026-01-01".to_owned(),
            crypto_suite_id: 1,
            created_at: at(),
        })
        .await
        .expect("reserve");
    for role in [BlobRole::Provenance, BlobRole::Metadata] {
        let blob = crate::index::conformance::blob(role, role.as_str());
        server
            .index
            .record_blob(&elsewhere, blob)
            .await
            .expect("record");
    }
    let second = server.publish(&alice, "second", false).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    let position = async |id: &AssetId| {
        empty
            .read(id)
            .await
            .expect("read")
            .and_then(|row| row.position())
            .map(|at| (at.owner, at.album))
    };
    assert_eq!(position(&first).await, Some((1, 1)));
    assert_eq!(position(&second).await, Some((3, 2)));
    assert_eq!(empty.head_seq(&alice).await.expect("head"), 3);
    let album = AlbumId::new(ALBUM);
    assert_eq!(empty.album_head_seq(&alice, &album).await.expect("head"), 2);
}

/// #1695: a delete that no signature covers is reported and not replayed, and the owner moves epoch
/// so that the client which holds it announces it again. The same delete counts once it is covered.
#[tokio::test]
async fn an_unsigned_delete_is_reported_and_its_asset_comes_back() {
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "unsigned-delete", false).await;
    server.delete(&alice, &id, false, None).await;
    let state = async |index: &InMemoryAssetIndex| {
        index.read(&id).await.expect("read").expect("a row").state
    };

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert_eq!(state(&empty).await, AssetState::Visible);
    assert_eq!(report.owners[0].epoch, Some(1));
    let ignored: Vec<&str> = report.owners[0]
        .unvouched
        .iter()
        .filter(|entry| !entry.applied)
        .map(|entry| entry.what.as_str())
        .collect();
    assert_eq!(ignored, ["delete", "delete"]);

    server.sign(&alice).await;
    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert_eq!(state(&empty).await, AssetState::Tombstoned);
    assert!(report.owners[0].unvouched.is_empty());
}

/// #1846: a photo was restored, and entries that no signature covers name records the owner did sign:
/// an edit made in the trash, where the restore lost its confirmation, or the delete itself uploaded
/// again. Neither puts
/// the photo back in the trash. Once a signature covers them they are the index's own answers.
#[tokio::test]
async fn an_entry_no_signature_covers_never_undoes_a_restore() {
    for is_edit in [true, false] {
        let server = Server::new();
        let alice = owner("alice");
        let id = server.publish(&alice, "restored", false).await;
        server.delete(&alice, &id, false, None).await;
        let row = server.index.read(&id).await.expect("read").expect("a row");
        let delete = row.chain_head.expect("a head");
        server
            .op(&alice, &id, OpAction::TrashRestore, is_edit, None)
            .await;
        server.sign(&alice).await;
        let live = server.index.read(&id).await.expect("read").expect("a row");

        let forged = if is_edit {
            let bytes = edit_record(&id, delete, &server.store(b"trash metadata").await);
            server.store(&bytes).await;
            server.append(&alice, edit_entry(&id, &bytes, None)).await;
            server
                .append(&alice, edit_entry(&id, &bytes, Some(9)))
                .await;
            hash_bytes(&bytes)
        } else {
            let custody = custody_entry(&id, "again", BlobRole::Provenance, (delete, 1));
            let indexed = indexed_entry(&id, "again", 9);
            server.append(&alice, custody).await;
            server.append(&alice, indexed).await;
            delete
        };

        let index = Arc::new(InMemoryAssetIndex::new());
        let context = server.rebuild_into(index.clone());
        let report = rebuild(&context, Mode::Apply).await.expect("a pass");
        let rebuilt = index.read(&id).await.expect("read").expect("a row");
        assert_eq!(rebuilt.state, AssetState::Visible, "edit: {is_edit}");
        assert_eq!(rebuilt.retention_until, None);
        assert_eq!(rebuilt.chain_head, live.chain_head);
        assert_eq!(rebuilt.blobs, live.blobs);
        // Nothing is released for it, and the client that holds the record announces it again.
        let forged = address_of(forged).expect("an address");
        assert!(rebuilt.chain().any(|held| *held == forged), "{rebuilt:#?}");
        let report = &report.owners[0];
        assert_eq!(report.epoch, Some(1));
        let unvouched = &report.unvouched;
        assert_eq!(unvouched.len(), 2);
        assert!(unvouched.iter().all(|entry| !entry.applied), "{report:?}");

        server.sign(&alice).await;
        let index = Arc::new(InMemoryAssetIndex::new());
        let context = server.rebuild_into(index.clone());
        rebuild(&context, Mode::Apply).await.expect("a pass");
        let rebuilt = index.read(&id).await.expect("read").expect("a row");
        assert_eq!(rebuilt.state, AssetState::Tombstoned, "edit: {is_edit}");
    }
}

/// What the entries of [`an_entry_no_signature_covers_never_takes_a_photo_away`] name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forged {
    /// An upload of many blobs, with a record that the store lacks.
    LostRecord,
    /// An edit that no listed device signed.
    Unverified,
    /// A record whose metadata never landed.
    WithoutMetadata,
    /// A record whose original never landed.
    WithoutOriginal,
    /// An edit whose metadata the store lacks.
    EditWithoutMetadata,
}

/// #1849: entries that no signature covers decide no row, or one that is not restored, or one without
/// its original or metadata. The covered entries then decide the row, nothing of the photo is left to collect, and
/// the owner moves epoch.
#[tokio::test]
async fn an_entry_no_signature_covers_never_takes_a_photo_away() {
    // In the trash, a lost record leaves the row as it is.
    for (forged, is_trashed) in [
        (Forged::LostRecord, false),
        (Forged::Unverified, false),
        (Forged::Unverified, true),
        (Forged::WithoutMetadata, false),
        (Forged::WithoutMetadata, true),
        (Forged::WithoutOriginal, false),
        (Forged::WithoutOriginal, true),
        (Forged::EditWithoutMetadata, false),
        (Forged::EditWithoutMetadata, true),
    ] {
        let server = Server::new();
        let alice = owner("alice");
        let id = server.publish(&alice, "kept", false).await;
        server
            .finalize(&alice, &id, BlobRole::Original, b"original", false)
            .await;
        if is_trashed {
            server.delete(&alice, &id, false, None).await;
        }
        server.sign(&alice).await;
        let live = server.index.read(&id).await.expect("read").expect("a row");
        let head = live.chain_head.expect("a head");

        // An edit the server took just before, which no signature covers either.
        let metadata = server.store(b"edited metadata").await;
        let edit = edit_record(&id, head, &metadata);
        let edited = server.store(&edit).await;
        server.append(&alice, edit_entry(&id, &edit, Some(8))).await;

        let gone = hash_bytes(b"gone");
        let on = hash_bytes(&edit);
        let replace = |change: fn(&mut ManifestCore, Hash32)| {
            later_record(&id, on, &metadata, &device_key(), |core| {
                core.action = Action::Replace;
                change(core, gone);
            })
        };
        let record = match forged {
            Forged::LostRecord => None,
            Forged::Unverified => {
                let stranger = HybridSigningKey::from_seed64(&[4; 64]);
                Some(later_record(&id, on, &metadata, &stranger, |core| {
                    core.action = Action::MetadataUpdate;
                }))
            }
            Forged::WithoutMetadata => {
                Some(replace(|core, gone| core.metadata_blob_hash = Some(gone)))
            }
            Forged::WithoutOriginal => Some(replace(|core, gone| core.ciphertext_hash = gone)),
            Forged::EditWithoutMetadata => {
                Some(edit_record(&id, on, &address_of(gone).expect("an address")))
            }
        };
        if let Some(record) = &record {
            server.store(record).await;
        }
        let key = record.as_deref().map_or(gone, hash_bytes);
        if matches!(forged, Forged::Unverified | Forged::EditWithoutMetadata) {
            let bytes = record.as_deref().expect("a record");
            server.append(&alice, edit_entry(&id, bytes, Some(9))).await;
        } else {
            for (role, blob) in [
                (BlobRole::Original, (hash_bytes(b"original"), 8)),
                (BlobRole::Provenance, (key, 1)),
            ] {
                if role == BlobRole::Provenance || forged == Forged::LostRecord {
                    let custody = custody_entry(&id, "forged", role, blob);
                    server.append(&alice, custody).await;
                    let indexed = indexed_entry(&id, "forged", 9);
                    server.append(&alice, indexed).await;
                }
            }
        }

        let index = Arc::new(InMemoryAssetIndex::new());
        let context = server.rebuild_into(index.clone());
        let report = rebuild(&context, Mode::Apply).await.expect("a pass");
        let rebuilt = index.read(&id).await.expect("read").expect("a row");
        let case = format!("{forged:?}, in the trash: {is_trashed}");
        assert_eq!(rebuilt.state, live.state, "{case}");
        assert_eq!(rebuilt.chain_head, live.chain_head, "{case}");
        assert_eq!(rebuilt.blobs, live.blobs, "{case}");
        assert!(rebuilt.original_held());
        let holds = |address: &ContentAddress| rebuilt.chain().any(|held| held == address);
        assert!(holds(&edited), "{case}: the edit stays referenced");

        // The record itself stays too, but for one that is lost or that nobody listed signed.
        let forged_at = address_of(key).expect("an address");
        let is_unusable = matches!(forged, Forged::LostRecord | Forged::Unverified);
        assert_eq!(holds(&forged_at), !is_unusable, "{case}");
        let report = &report.owners[0];
        assert_eq!(report.restored, std::slice::from_ref(&id), "{case}");
        assert_eq!(report.epoch, Some(1), "{case}");
        assert!(report.unvouched.iter().all(|entry| !entry.applied));
        let unverified = report.unverified_manifests.iter();
        let unverified: Vec<_> = unverified.map(|(_, address, _)| address).collect();
        let is_unverified = forged == Forged::Unverified;
        assert_eq!(
            unverified,
            Vec::from_iter(is_unverified.then_some(&forged_at))
        );
    }
}

/// R16: an edit that no directory vouches for has no answer, and an accepted edit follows it. The head
/// is another edit, which an older index took later, so neither is on its chain. Both stay referenced.
///
/// Where no signature covers them and the last edit would take the metadata away, U5 leaves out the
/// one that nobody vouches for, and keeps what it follows. The same holds where the one that nobody
/// vouches for is itself the accepted one, and nothing follows it.
#[tokio::test]
async fn a_record_that_an_accepted_op_follows_stays_whoever_signed_it() {
    for (is_signed, is_followed) in [(true, true), (true, false), (false, true), (false, false)] {
        let case = format!("signed: {is_signed}, followed: {is_followed}");
        let server = Server::new();
        let alice = owner("alice");
        let id = server.publish(&alice, "followed", false).await;
        server.sign(&alice).await;
        let live = server.index.read(&id).await.expect("read").expect("a row");
        let create = live.chain_head.expect("a head");

        let metadata = server.store(b"edited metadata").await;
        let first = edit_record(&id, create, &metadata);
        let stranger = HybridSigningKey::from_seed64(&[4; 64]);
        let unvouched = later_record(&id, hash_bytes(&first), &metadata, &stranger, |core| {
            core.action = Action::MetadataUpdate;
        });
        let accepted = edit_record(&id, hash_bytes(&unvouched), &metadata);
        let last = if is_signed {
            server.store(b"last metadata").await
        } else {
            address_of(hash_bytes(b"gone")).expect("an address")
        };
        let last = edit_record(&id, create, &last);
        let mut stored = Vec::new();
        let followed = [(&unvouched, None), (&accepted, Some(9))];
        let edits = if is_followed {
            followed.to_vec()
        } else {
            vec![(&unvouched, Some(9))]
        };
        let edits = [(&first, None)].into_iter().chain(edits);
        for (record, sync_seq) in edits.chain([(&last, Some(8))]) {
            stored.push(server.store(record).await);
            let entry = edit_entry(&id, record, sync_seq);
            server.append(&alice, entry).await;
        }
        if is_signed {
            server.sign(&alice).await;
        }

        let index = Arc::new(InMemoryAssetIndex::new());
        let context = server.rebuild_into(index.clone());
        rebuild(&context, Mode::Apply).await.expect("a pass");
        let rebuilt = index.read(&id).await.expect("read").expect("a row");
        let head = if is_signed { hash_bytes(&last) } else { create };
        assert_eq!(rebuilt.chain_head, Some(head), "{case}");
        let is_held = |address: &ContentAddress| rebuilt.chain().any(|held| held == address);
        let left_out: Vec<&ContentAddress> =
            stored.iter().filter(|address| !is_held(address)).collect();
        let expected = Vec::from_iter((!is_signed).then_some(&stored[1]));
        assert_eq!(left_out, expected, "{case}");
    }
}

/// U5: after a confirmed purge, an unsigned checkpoint that no directory vouches for decides nothing
/// and is left out. What it stands for stays referenced, as it does for a photo that was not purged,
/// but for an edit that has its own unsigned entry and that nobody vouches for either.
#[tokio::test]
async fn an_unvouched_checkpoint_after_a_purge_is_left_out_and_not_its_run() {
    for (has_entry, is_vouched) in [(false, true), (true, true), (true, false)] {
        let case = format!("entry of its own: {has_entry}, vouched for: {is_vouched}");
        let server = Server::new();
        let alice = owner("alice");
        let id = server.publish(&alice, "purged", false).await;
        server.delete(&alice, &id, false, None).await;
        let purge_seq = server.append(&alice, purge_entry(&id)).await;
        let purged = server.index.purge(&id, retention()).await;
        purged.expect("the index purges");
        server.append(&alice, purged_entry(&id, purge_seq)).await;
        server.sign(&alice).await;
        let live = server.index.read(&id).await.expect("read").expect("a row");
        let delete = live.chain_head.expect("a head");

        let metadata = server.store(b"edited metadata").await;
        let stranger = HybridSigningKey::from_seed64(&[4; 64]);
        let signer = if is_vouched { &device_key() } else { &stranger };
        let edit = later_record(&id, delete, &metadata, signer, |core| {
            core.action = Action::MetadataUpdate;
        });
        let stands_for = server.store(&edit).await;
        if has_entry {
            server.append(&alice, edit_entry(&id, &edit, Some(9))).await;
        }
        let edit = hash_bytes(&edit);
        let checkpoint = later_record(&id, edit, &metadata, &stranger, |core| {
            core.action = Action::MetadataUpdate;
            core.checkpoint = Some(Checkpoint {
                after: delete,
                replaced: vec![edit],
            });
        });
        let left_out = server.store(&checkpoint).await;
        let entry = edit_entry(&id, &checkpoint, Some(10));
        server.append(&alice, entry).await;

        let index = Arc::new(InMemoryAssetIndex::new());
        let context = server.rebuild_into(index.clone());
        rebuild(&context, Mode::Apply).await.expect("a pass");
        let rebuilt = index.read(&id).await.expect("read").expect("a row");
        assert_eq!(rebuilt.state, AssetState::Tombstoned, "{case}");
        assert_eq!(rebuilt.chain_head, live.chain_head, "{case}");
        let holds = |address: &ContentAddress| rebuilt.chain().any(|held| held == address);
        assert_eq!(holds(&stands_for), is_vouched, "{case}: {rebuilt:#?}");
        assert!(!holds(&left_out), "{case}: {rebuilt:#?}");
    }
}

/// #1792: what the ledger says an asset dropped is remembered again, so a link that a database backup
/// brought back cannot serve it as its own record. That holds for a row the backup has, too.
#[tokio::test]
async fn a_rebuild_remembers_the_addresses_an_asset_dropped() {
    let server = Server::new();
    let alice = owner("alice");
    let edited = server.publish(&alice, "edited", false).await;
    let backup = Arc::new(InMemoryAssetIndex::new());
    let before = server.index.read(&edited).await.expect("read");
    let before = before.expect("a row");
    backup.restore(before.clone()).await.expect("seeded");

    // Two edits, the second of which the index refused or never answered.
    let head = before.chain_head.expect("a head");
    let second = server.store(b"second metadata").await;
    let refused = server.store(b"refused metadata").await;
    let edit = edit_record(&edited, head, &second);
    let other = edit_record(&edited, head, &refused);
    server.store(&edit).await;
    server.store(&other).await;
    server
        .append(&alice, edit_entry(&edited, &edit, Some(8)))
        .await;
    server
        .append(&alice, edit_entry(&edited, &other, None))
        .await;
    let first = before.blobs.iter().find(|it| it.role == BlobRole::Metadata);
    let first = first.expect("metadata").address.clone();

    let purged = server.publish(&alice, "purged", false).await;
    server.delete(&alice, &purged, false, None).await;
    let held = server.index.read(&purged).await.expect("read");
    let held = held.expect("a row");
    let entry = server.append(&alice, purge_entry(&purged)).await;
    server.append(&alice, purged_entry(&purged, entry)).await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    for (index, has_second) in [(empty, true), (backup, false)] {
        let context = server.rebuild_into(index.clone());
        let let_go = async |address: &ContentAddress| index.let_go(address).await.expect("read");
        rebuild(&context, Mode::DryRun).await.expect("a dry run");
        for address in held.references() {
            assert!(!let_go(address).await, "a dry run records nothing");
        }
        for _ in 0..2 {
            rebuild(&context, Mode::Apply).await.expect("a pass");
            for address in held.references() {
                assert!(let_go(address).await, "the purge dropped {address}");
            }
            // The row of the backup is not overwritten: it holds the first and lacks the second.
            assert_eq!(let_go(&first).await, has_second);
            assert_eq!(let_go(&second).await, !has_second);
            assert!(!let_go(&refused).await, "nothing says it was taken");
        }
    }
}

/// A rebuild may follow the crash that left a blob renamed and not flushed, so it flushes each blob
/// before the row that names it. A dry run flushes nothing.
#[tokio::test]
async fn a_blob_that_cannot_be_flushed_restores_no_row() {
    let server = Server::new();
    let alice = owner("alice");
    let id = server.publish(&alice, "unflushed", false).await;
    let row = server.index.read(&id).await.expect("read").expect("a row");
    server.blobs.fail_flush_of(&row.blobs[0].address);

    let empty = Arc::new(InMemoryAssetIndex::new());
    let context = server.rebuild_into(empty.clone());
    rebuild(&context, Mode::DryRun).await.expect("a dry run");
    let refused = rebuild(&context, Mode::Apply).await;
    assert!(
        matches!(
            refused,
            Err(RebuildError::Blobs(BlobError::FlushFailed { .. }))
        ),
        "{refused:?}"
    );
    assert_eq!(empty.read(&id).await.expect("read"), None);
}

/// A receipt no signature covers is filed only when this server signed it, and one that cannot be
/// filed is reported while the rest are: it never ends the pass or becomes the owner's chain head.
#[tokio::test]
async fn a_receipt_that_cannot_be_filed_is_reported_and_the_rest_are_filed() {
    use crate::attestation::{InMemoryReceipts, conformance, sign_receipt};

    let server = Server::new();
    let alice = conformance::draft("alice", "1", "a", b"one").owner_id;
    let draft = |case: &str, name: &str| conformance::draft(case, name, "a", name.as_bytes());
    let held = |receipt| LedgerEvent::Receipt {
        receipt: Box::new(receipt),
    };
    let resigned = |mut receipt: capsule_core::crypto::receipts::CustodyReceipt| {
        receipt.server_sig = server
            .signer
            .sign(SignedKind::CustodyReceipt, &receipt.core.signing_bytes());
        receipt
    };
    let first = sign_receipt(draft("alice", "1"), &server.signer, 1, None);
    let mut unknown = sign_receipt(draft("alice", "unknown"), &server.signer, 2, None);
    "custody-receipt/v9".clone_into(&mut unknown.core.version);
    // Forged: it names the server's key, another key signed it, and it would be the chain head.
    let mut forged = sign_receipt(draft("alice", "forged"), &server.signer, 90, None);
    forged.server_sig = device_key().sign(SignedKind::CustodyReceipt, &forged.core.signing_bytes());
    let events = [
        first.clone(),
        sign_receipt(draft("mallory", "theirs"), &server.signer, 2, None),
        resigned(unknown),
        forged,
    ];
    let mut at_entry = Vec::new();
    for receipt in events {
        at_entry.push(server.append(&alice, held(receipt)).await);
    }

    let receipts = Arc::new(InMemoryReceipts::new());
    let context = server
        .rebuild_into(Arc::new(InMemoryAssetIndex::new()))
        .with_receipts(receipts.clone());
    for mode in [Mode::DryRun, Mode::Apply] {
        let report = rebuild(&context, mode).await.expect("the pass goes on");
        let owner = &report.owners[0];
        let refused: Vec<u64> = owner
            .receipts_refused
            .iter()
            .map(|refused| refused.ledger_seq)
            .collect();
        assert_eq!(refused, at_entry[1..], "{mode:?}: {owner:?}");
        assert!(report.has_faults());
        assert_eq!(owner.receipts_filed, usize::from(mode == Mode::Apply));
    }
    let next = receipts
        .issue(draft("alice", "2"), &server.signer)
        .await
        .expect("the chain goes on");
    assert_eq!(next.core.receipt_seq, 2);
    assert_eq!(
        next.core.prior_receipt_hash,
        Some(crate::attestation::chain_hash(&first))
    );
}

/// A host that holds no key cannot check a receipt, and files what the links reach.
#[tokio::test]
async fn a_host_without_a_key_files_receipts_unchecked() {
    use crate::attestation::{InMemoryReceipts, conformance, sign_receipt};

    let server = Server::new();
    let draft = conformance::draft("alice", "1", "a", b"one");
    let alice = draft.owner_id.clone();
    let receipt = sign_receipt(draft, &server.signer, 1, None);
    server
        .append(
            &alice,
            LedgerEvent::Receipt {
                receipt: Box::new(receipt),
            },
        )
        .await;
    let mut context = server
        .rebuild_into(Arc::new(InMemoryAssetIndex::new()))
        .with_receipts(Arc::new(InMemoryReceipts::new()));
    context.keys = LedgerKeys::default();
    let report = rebuild(&context, Mode::Apply).await.expect("a pass");
    assert_eq!(report.owners[0].receipts_filed, 1);
    assert!(report.owners[0].receipts_refused.is_empty());
}

// ── Collection after a rebuild ──────────────────────────────────────────────────────────────

impl Server {
    /// `owner`'s ledger as a build that signed other bytes left it: whole, and with no signature
    /// this build verifies.
    async fn sign_as_an_earlier_build(&self, owner: &OwnerId) {
        let scan = self.ledger.scan(owner).await.expect("a scan");
        let mut bytes = Vec::new();
        let mut head = None;
        for mut entry in scan.entries {
            entry.core.prior_entry_hash = head;
            if entry.server_sig.is_some() {
                entry.server_sig = Some(
                    self.signer
                        .sign(SignedKind::CustodyReceipt, &entry.core.signing_bytes()),
                );
            }
            head = Some(entry.chain_hash());
            bytes.extend_from_slice(&crate::ledger::encode_frame(&entry));
        }
        self.ledger.replace_raw(owner, bytes);
    }

    /// The collector over `index`, verifying the ledgers under `keys`.
    fn collector(
        &self,
        index: Arc<InMemoryAssetIndex>,
        keys: LedgerKeys,
    ) -> crate::gc::CollectionContext {
        crate::gc::CollectionContext::new(
            crate::gc::References::new(
                index,
                Arc::new(
                    crate::store::memory::InMemoryUploadSessions::with_default_ttl(
                        self.clock.clone(),
                    ),
                ),
                Arc::new(crate::drop::InMemoryDrops::new()),
                Arc::new(crate::share::InMemoryShares::new()),
            ),
            self.blobs.clone(),
            Arc::new(crate::gc::memory::InMemoryCollection::new()),
            self.quotas.clone(),
            self.clock.clone(),
            crate::gc::DEFAULT_GRACE_WINDOW,
        )
        .with_ledger(self.ledger.clone(), keys)
    }

    /// Two applied passes with more than the grace window between them.
    async fn collect_twice(
        &self,
        collector: &crate::gc::CollectionContext,
    ) -> [crate::gc::CollectionReport; 2] {
        let first = crate::gc::collect(collector, Mode::Apply)
            .await
            .expect("a pass");
        self.clock
            .advance(crate::gc::DEFAULT_GRACE_WINDOW + jiff::SignedDuration::from_hours(1));
        let second = crate::gc::collect(collector, Mode::Apply)
            .await
            .expect("a pass");
        [first, second]
    }

    async fn blob_count(&self) -> usize {
        let page = self.blobs.enumerate(None, 256).await.expect("a page");
        page.entries.len()
    }
}

/// A rebuild restores nothing past a signature this build refuses. The rows it leaves out were
/// lost with the database, so their healthy blobs have no reference, and are kept all the same.
#[tokio::test]
async fn blobs_a_rebuild_could_not_name_are_never_collected() {
    let server = Server::new();
    let (alice, bob) = (owner("alice"), owner("bob"));
    server.publish(&alice, "alice-one", false).await;
    server.publish(&bob, "bob-one", false).await;
    for owner in [&alice, &bob, &signer_owner()] {
        server.sign(owner).await;
    }
    // Past the first signature, which is where the replay stops.
    server.publish(&alice, "alice-two", false).await;
    server.sign_as_an_earlier_build(&alice).await;
    let held = server.blob_count().await;

    let empty = Arc::new(InMemoryAssetIndex::new());
    let report = rebuild(&server.rebuild_into(empty.clone()), Mode::Apply)
        .await
        .expect("a pass");
    assert!(
        !report.orphans.is_empty(),
        "alice's second row is not restored"
    );

    let collector = server.collector(empty, server.keys());
    for pass in server.collect_twice(&collector).await {
        let owners: Vec<_> = pass.withheld.iter().map(|held| &held.owner).collect();
        assert_eq!(owners, [&alice]);
        assert!(matches!(
            pass.withheld[0].reason,
            crate::gc::WithheldReason::Broken(ChainFault::BadSignature { .. })
        ));
        assert!(pass.marked.is_empty() && pass.swept.is_empty(), "{pass:?}");
    }
    assert_eq!(server.blob_count().await, held);
}

/// An operator who has no backup accepts one break of one ledger. A break anywhere else, in that
/// ledger or in another, still withholds the collection.
#[tokio::test]
async fn an_accepted_break_lets_only_that_break_through() {
    let server = Server::new();
    let (alice, bob) = (owner("alice"), owner("bob"));
    server.publish(&alice, "alice-one", false).await;
    server.publish(&bob, "bob-one", false).await;
    for owner in [&alice, &bob, &signer_owner()] {
        server.sign(owner).await;
    }
    let orphan = server.store(b"nothing names this").await;
    let whole = server.ledger.raw(&bob);
    server.sign_as_an_earlier_build(&alice).await;

    let collector = || server.collector(server.index.clone(), server.keys());
    let report = crate::gc::collect(&collector(), Mode::DryRun)
        .await
        .expect("a pass");
    let accept = report.withheld[0]
        .acceptance()
        .expect("a failed signature has no repair");
    assert_eq!(accept.owner, alice);

    let accepting = collector().accepting(vec![accept.clone()]);
    let [first, second] = server.collect_twice(&accepting).await;
    assert_eq!((&first.withheld[..], first.accepted.len()), (&[][..], 1));
    assert_eq!(first.marked, std::slice::from_ref(&orphan));
    assert_eq!(second.swept, [orphan]);

    // Another ledger breaks the same way.
    server.sign_as_an_earlier_build(&bob).await;
    let report = crate::gc::collect(&accepting, Mode::DryRun)
        .await
        .expect("a pass");
    assert_eq!(report.withheld.len(), 1);
    assert_eq!(report.withheld[0].owner, bob);
    server.ledger.replace_raw(&bob, whole);

    // The accepted ledger breaks earlier.
    let moved = collector().accepting(vec![crate::gc::AcceptedBreak {
        verified: accept.verified + 1,
        ..accept
    }]);
    let report = crate::gc::collect(&moved, Mode::DryRun)
        .await
        .expect("a pass");
    assert_eq!(report.withheld.len(), 1);

    // A ledger cut below its anchor has a repair, so there is nothing to accept.
    server.ledger.replace_raw(&alice, Vec::new());
    let report = crate::gc::collect(&collector(), Mode::DryRun)
        .await
        .expect("a pass");
    assert_eq!(report.withheld.len(), 1);
    assert_eq!(report.withheld[0].acceptance(), None);
}

/// A ledger to which a running server appends as soon as it has been scanned.
#[derive(Debug)]
struct AppendsAfterScan {
    inner: Arc<InMemoryLedger>,
    index: Arc<InMemoryAssetIndex>,
}

impl OwnerLedger for AppendsAfterScan {
    fn append<'a>(
        &'a self,
        owner: &'a OwnerId,
        event: LedgerEvent,
        recorded_at: Timestamp,
        signer: &'a dyn crate::attestation::ReceiptSigner,
    ) -> crate::ledger::LedgerFuture<'a, LedgerEntry> {
        self.inner.append(owner, event, recorded_at, signer)
    }

    fn checkpoint<'a>(
        &'a self,
        owner: &'a OwnerId,
        recorded_at: Timestamp,
        signer: &'a dyn crate::attestation::ReceiptSigner,
    ) -> crate::ledger::LedgerFuture<'a, Option<LedgerEntry>> {
        self.inner.checkpoint(owner, recorded_at, signer)
    }

    fn entry<'a>(
        &'a self,
        owner: &'a OwnerId,
        seq: u64,
    ) -> crate::ledger::LedgerFuture<'a, Option<LedgerEntry>> {
        self.inner.entry(owner, seq)
    }

    fn unsigned(&self) -> Vec<crate::ledger::Unsigned> {
        self.inner.unsigned()
    }

    fn scan<'a>(
        &'a self,
        owner: &'a OwnerId,
    ) -> crate::ledger::LedgerFuture<'a, crate::ledger::LedgerScan> {
        Box::pin(async move {
            let scan = self.inner.scan(owner).await?;
            let signer =
                LocalAttestationKey::new("server.test", HybridSigningKey::from_seed64(&[9; 64]));
            let event = LedgerEvent::Refused {
                upload_id: "a-later-upload".to_owned(),
                asset_id: "an-asset".to_owned(),
                reason: "a test".to_owned(),
            };
            crate::ledger::AnchoredLedger::new(self.inner.clone(), self.index.clone())
                .append(owner, event, at(), &signer)
                .await?;
            Ok(scan)
        })
    }

    fn owners(&self) -> crate::ledger::LedgerFuture<'_, Vec<OwnerId>> {
        self.inner.owners()
    }

    fn attach<'a>(
        &'a self,
        owner: &'a OwnerId,
        key: Hash32,
        bytes: Vec<u8>,
    ) -> crate::ledger::LedgerFuture<'a, ()> {
        self.inner.attach(owner, key, bytes)
    }

    fn attachment<'a>(
        &'a self,
        owner: &'a OwnerId,
        key: &'a Hash32,
    ) -> crate::ledger::LedgerFuture<'a, Option<Vec<u8>>> {
        self.inner.attachment(owner, key)
    }
}

/// The scrub and a dry run run beside a server that goes on appending. An entry that lands while a
/// ledger is read is not a ledger cut below its anchor.
#[tokio::test]
async fn an_append_beside_a_scrub_or_a_dry_run_is_not_a_cut_ledger() {
    let server = Server::new();
    server.publish(&owner("alice"), "alice-one", false).await;
    let busy = Arc::new(AppendsAfterScan {
        inner: server.ledger.clone(),
        index: server.index.clone(),
    });

    let mut context = server.rebuild_into(server.index.clone());
    context.ledger = busy.clone();
    let report = rebuild(&context, Mode::DryRun).await.expect("a pass");
    let faults: Vec<_> = report
        .owners
        .iter()
        .filter_map(|owner| owner.chain_fault.as_ref())
        .collect();
    assert!(faults.is_empty(), "{faults:?}");

    let scrub = crate::scrub::ScrubContext::new(
        crate::gc::References::new(
            server.index.clone(),
            Arc::new(
                crate::store::memory::InMemoryUploadSessions::with_default_ttl(
                    server.clock.clone(),
                ),
            ),
            Arc::new(crate::drop::InMemoryDrops::new()),
            Arc::new(crate::share::InMemoryShares::new()),
        ),
        server.blobs.clone(),
        server.clock.clone(),
        Arc::new(crate::scrub::position::InMemoryScrubPositions::default()),
    )
    .with_ledger(busy, server.keys());
    let report = crate::scrub::scrub(&scrub, crate::scrub::Depth::Structural)
        .await
        .expect("a scrub");
    let broken: Vec<_> = report
        .findings
        .iter()
        .filter(|finding| matches!(finding, crate::scrub::Finding::LedgerBroken { .. }))
        .collect();
    assert!(broken.is_empty(), "{broken:?}");
}

/// Without the key the signatures are seen and not checked, so the host cannot tell this case
/// from a healthy one. It collects nothing.
#[tokio::test]
async fn a_host_without_the_attestation_key_collects_no_blob_beside_a_signed_ledger() {
    let server = Server::new();
    let alice = owner("alice");
    server.publish(&alice, "alice-one", false).await;
    let orphan = server.store(b"nothing names this").await;
    server.sign(&alice).await;
    server.sign(&signer_owner()).await;

    let keyless = server.collector(server.index.clone(), LedgerKeys::default());
    for pass in server.collect_twice(&keyless).await {
        assert!(
            pass.withheld
                .iter()
                .all(|held| held.reason == crate::gc::WithheldReason::Unchecked)
        );
        assert_eq!(pass.withheld.len(), 2);
        assert!(pass.marked.is_empty() && pass.swept.is_empty(), "{pass:?}");
    }

    let [first, second] = server
        .collect_twice(&server.collector(server.index.clone(), server.keys()))
        .await;
    assert_eq!(first.marked, std::slice::from_ref(&orphan));
    assert_eq!(second.swept, [orphan]);
}

/// A crash in the middle of an append leaves a torn frame nobody was told of. It does not stop
/// collection for ever, unless the anchor says that an entry before it is missing too.
#[tokio::test]
async fn an_interrupted_append_withholds_collection_only_below_the_anchor() {
    let server = Server::new();
    let alice = owner("alice");
    server.publish(&alice, "alice-one", false).await;
    server.sign(&alice).await;
    let whole = server.ledger.raw(&alice);
    let collector = server.collector(server.index.clone(), server.keys());

    let torn = [&whole[..], &whole[..10]].concat();
    server.ledger.replace_raw(&alice, torn);
    let pass = crate::gc::collect(&collector, Mode::DryRun)
        .await
        .expect("a pass");
    assert_eq!(pass.withheld, []);

    server
        .ledger
        .replace_raw(&alice, whole[..whole.len() - 1].to_vec());
    let pass = crate::gc::collect(&collector, Mode::DryRun)
        .await
        .expect("a pass");
    assert_eq!(pass.withheld.len(), 1);
    assert_eq!(pass.withheld[0].owner, alice);
}

/// The first append of an owner has no anchor and nothing before it, so a crash in the middle of
/// it hides nothing. A tear after a whole entry that no anchor vouches for might.
#[tokio::test]
async fn an_interrupted_first_append_withholds_nothing() {
    let server = Server::new();
    server.publish(&owner("alice"), "alice-one", false).await;
    for owner in [owner("alice"), signer_owner()] {
        server.sign(&owner).await;
    }
    let whole = server.ledger.raw(&owner("alice"));
    let first = 4 + usize::try_from(u32::from_be_bytes(whole[..4].try_into().expect("a prefix")))
        .expect("a frame's length");
    let collector = server.collector(server.index.clone(), server.keys());

    for (torn, withheld) in [(10, 0), (first + 10, 1)] {
        server
            .ledger
            .replace_raw(&owner("newcomer"), whole[..torn].to_vec());
        let pass = crate::gc::collect(&collector, Mode::DryRun)
            .await
            .expect("a pass");
        assert_eq!(pass.withheld.len(), withheld, "{torn}: {:?}", pass.withheld);
    }
}
