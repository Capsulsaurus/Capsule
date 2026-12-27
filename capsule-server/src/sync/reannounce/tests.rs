//! Re-announce's contract: a held manifest restores its row and ledgers it so a rebuild keeps it;
//! a manifest whose blobs are missing names them and writes nothing; a manifest the caller's
//! devices did not sign, or for an album the caller cannot write, is refused and writes nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::keys::{AmkVersion, DeviceDirectory, HybridSigningKey};
use capsule_core::crypto::provenance::{
    ASSET_MANIFEST_VERSION, Action, KeyMode, ManifestCore, ProvenanceRecord,
};
use jiff::Timestamp;
use uuid::Uuid;

use super::*;
use crate::attestation::{InMemoryReceipts, LocalAttestationKey, PublishedKey, ReceiptSigner as _};
use crate::blob::{BlobStore as _, InMemoryBlobStore};
use crate::gc::Mode;
use crate::index::AssetIndex as _;
use crate::index::authority::{AuthorityFacts, AuthorityFault, WritePrecondition};
use crate::index::memory::InMemoryAssetIndex;
use crate::ledger::InMemoryLedger;
use crate::ledger::rebuild::{RebuildContext, rebuild};
use crate::ledger::replay::LedgerKeys;
use crate::quota::InMemoryQuota;
use crate::store::memory::{InMemoryUploadSessions, ManualClock};
use crate::upload::{
    AuthorityError, AuthorityFuture, DeviceInForce, UploadPolicy, WriteAuthority, WriteRole,
};

mod model;
mod order;

const ALBUM: &str = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e70";
const OTHER_ALBUM: &str = "018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e71";
const PIN: &str = "2026-01-01";

fn at() -> Timestamp {
    Timestamp::from_second(1_767_225_600).expect("a valid instant")
}

fn alice() -> Uuid {
    Uuid::from_u128(7)
}

fn bob() -> Uuid {
    Uuid::from_u128(9)
}

fn device() -> Uuid {
    Uuid::from_u128(8)
}

/// The album and directory facts the authority answers from.
#[derive(Debug, Default)]
struct Authority {
    /// `(caller, album)` pairs that may write, with the album's pin.
    writable: Mutex<BTreeMap<(String, String), String>>,
    /// `(user, device)` → when it was revoked.
    devices: Mutex<BTreeMap<(String, Uuid), Option<String>>>,
    /// The owner of an album that is not its writer's own.
    owners: Mutex<BTreeMap<String, Uuid>>,
    /// Whether every question fails, as an unreachable database would.
    down: std::sync::atomic::AtomicBool,
}

impl WriteAuthority for Authority {
    fn album_write_access<'a>(
        &'a self,
        caller: &'a UserId,
        album: &'a AlbumId,
    ) -> AuthorityFuture<'a, AlbumWriteAccess> {
        Box::pin(async move {
            if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(AuthorityError::unavailable("down"));
            }
            let writable = self
                .writable
                .lock()
                .map_err(|_| AuthorityError::unavailable("poisoned"))?;
            let owner = {
                let owners = self.owners.lock();
                let owners = owners.map_err(|_| AuthorityError::unavailable("poisoned"))?;
                owners.get(album.as_str()).map(ToString::to_string)
            };
            let owns = owner
                .as_deref()
                .is_none_or(|owner| owner == caller.as_str());
            Ok(
                match writable.get(&(caller.as_str().to_owned(), album.as_str().to_owned())) {
                    Some(pin) => AlbumWriteAccess::Writable {
                        retention_secs: capsule_core::sidecar::MIN_ALBUM_RETENTION_SECS,
                        owner_id: owner.map_or_else(|| OwnerId::new(caller.as_str()), OwnerId::new),
                        role: if owns {
                            WriteRole::Owner
                        } else {
                            WriteRole::Member
                        },
                        protocol_pin: pin.clone(),
                        quiescing_under: None,
                    },
                    None => AlbumWriteAccess::Denied,
                },
            )
        })
    }

    fn device_directory<'a>(
        &'a self,
        user: &'a UserId,
    ) -> AuthorityFuture<'a, Option<DeviceDirectory>> {
        Box::pin(async move { Ok(self.directory(user)) })
    }
}

impl Authority {
    /// `user`'s directory in force, as the devices recorded for them make it.
    fn directory(&self, user: &UserId) -> Option<DeviceDirectory> {
        let devices = self.devices.lock().expect("no case panics holding it");
        let listed: Vec<_> = devices
            .iter()
            .filter(|((holder, _), _)| holder == user.as_str())
            .map(|((_, device), revoked_at)| {
                crate::ledger::directory::tests::device(
                    *device,
                    &HybridSigningKey::from_seed64(&[1; 64]),
                    // Later than every manifest here, so nothing passes by reading it.
                    "2999-01-01T00:00:00Z",
                    revoked_at.as_deref(),
                )
            })
            .collect();
        if listed.is_empty() {
            return None;
        }
        let document = crate::ledger::directory::tests::document(
            &HybridSigningKey::from_seed64(&[3; 64]),
            Uuid::parse_str(user.as_str()).expect("a uuid"),
            1,
            listed,
        );
        Some(capsule_core::cbor::from_slice(&document).expect("a directory decodes"))
    }
}

/// The index decides a restore's authority on the same facts, under this double's own locks.
impl AuthorityFacts for Authority {
    fn while_held(
        &self,
        authority: &WritePrecondition,
        write: &mut dyn FnMut(Result<(), AuthorityFault>),
    ) -> Result<(), crate::store::StoreError> {
        let writable = self.writable.lock().expect("no case panics holding it");
        let device = DeviceInForce::judge(
            self.directory(&authority.uploader).as_ref(),
            authority.device,
        );
        let uploader = authority.uploader.as_str().to_owned();
        let album = (uploader.clone(), authority.album.as_str().to_owned());
        write(if device.is_err() {
            Err(AuthorityFault::DeviceNotAuthorized)
        } else if writable.get(&album) != Some(&authority.protocol_pin) {
            Err(AuthorityFault::AlbumNotWritable)
        } else {
            Ok(())
        });
        Ok(())
    }
}

/// One server's stores, with Alice's album writable and her device published.
struct Server {
    index: Arc<InMemoryAssetIndex>,
    blobs: Arc<InMemoryBlobStore>,
    ledger: Arc<InMemoryLedger>,
    quotas: Arc<InMemoryQuota>,
    authority: Arc<Authority>,
    signer: Arc<LocalAttestationKey>,
    clock: Arc<ManualClock>,
    moderation: Arc<crate::moderation::InMemoryModeration>,
    upload: UploadContext,
    attestation: AttestationContext,
    /// Whether Alice's directory is in her ledger yet.
    directory_ledgered: std::sync::atomic::AtomicBool,
}

impl Server {
    fn new() -> Self {
        let authority = Arc::new(Authority::default());
        let index = Arc::new(InMemoryAssetIndex::new().with_authority(authority.clone()));
        let blobs = Arc::new(InMemoryBlobStore::new());
        let ledger = Arc::new(InMemoryLedger::new());
        let quotas = Arc::new(InMemoryQuota::new());
        let clock = Arc::new(ManualClock::new(at()));
        let signer = Arc::new(LocalAttestationKey::new(
            "server.test",
            HybridSigningKey::from_seed64(&[9; 64]),
        ));
        let upload = UploadContext::new(
            Arc::new(InMemoryUploadSessions::new(
                clock.clone(),
                jiff::SignedDuration::from_hours(24),
            )),
            blobs.clone(),
            index.clone(),
            authority.clone(),
            crate::quota::QuotaContext::new(
                quotas.clone(),
                clock.clone(),
                crate::quota::QuotaLimits::unlimited(),
            ),
            Arc::new(crate::drop::InMemoryDrops::new()),
            clock.clone(),
            UploadPolicy::default(),
        );
        let attestation = AttestationContext::new(
            Arc::new(InMemoryReceipts::new()),
            signer.clone(),
            Timestamp::UNIX_EPOCH,
        )
        .with_ledger(ledger.clone());
        let server = Self {
            index,
            blobs,
            ledger,
            quotas,
            authority,
            signer,
            clock,
            moderation: Arc::new(crate::moderation::InMemoryModeration::new()),
            upload,
            attestation,
            directory_ledgered: std::sync::atomic::AtomicBool::new(false),
        };
        server.writable(alice(), ALBUM);
        server.publish_device(alice(), device());
        server
    }

    fn writable(&self, user: Uuid, album: &str) {
        self.authority
            .writable
            .lock()
            .expect("unpoisoned")
            .insert((user.to_string(), album.to_owned()), PIN.to_owned());
    }

    fn publish_device(&self, user: Uuid, device: Uuid) {
        self.authority
            .devices
            .lock()
            .expect("unpoisoned")
            .insert((user.to_string(), device), None);
    }

    /// Ledger Alice's published directory once, before anything of hers, as her publish did: a
    /// rebuild verifies each manifest against the directory version in force at its entry.
    async fn ledger_alices_directory(&self) {
        if self
            .directory_ledgered
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let ik = HybridSigningKey::from_seed64(&[3; 64]);
        let devices = vec![crate::ledger::directory::tests::device(
            device(),
            &HybridSigningKey::from_seed64(&[1; 64]),
            "2025-12-01T00:00:00Z",
            None,
        )];
        let document = crate::ledger::directory::tests::document(&ik, alice(), 1, devices);
        crate::ledger::directory::tests::publish(
            self.ledger.as_ref(),
            self.signer.as_ref(),
            &ik,
            alice(),
            1,
            document,
            at(),
        )
        .await;
    }

    /// What one request reads, with a cache of its own.
    fn context<'a>(&'a self, received: &'a FirstReceived) -> Reannounce<'a> {
        Reannounce {
            upload: &self.upload,
            attestation: &self.attestation,
            quotas: self.quotas.as_ref(),
            received,
            moderation: self.moderation.as_ref(),
        }
    }

    async fn reannounce(&self, caller: Uuid, bytes: &[u8]) -> Answer {
        self.ledger_alices_directory().await;
        reannounce(
            self.context(&FirstReceived::default()),
            &UserId::new(caller.to_string()),
            bytes,
        )
        .await
        .expect("decided")
    }

    async fn store(&self, bytes: &[u8]) -> ContentAddress {
        let address = ContentAddress::parse(&hash_bytes(bytes).to_hex()).expect("an address");
        self.blobs.put(&address, bytes).await.expect("stored");
        address
    }

    async fn entries(&self, owner: Uuid) -> Vec<LedgerEvent> {
        self.ledger
            .scan(&OwnerId::new(owner.to_string()))
            .await
            .expect("a scan")
            .entries
            .into_iter()
            .map(|entry| entry.core.event)
            // The fixture's own directory publish is not what these cases are about.
            .filter(|event| !matches!(event, LedgerEvent::Directory { .. }))
            .collect()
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

    /// Rebuild an empty index from this server's ledger and blobs.
    async fn rebuilt(&self) -> Arc<InMemoryAssetIndex> {
        for unsigned in self.ledger.unsigned() {
            self.ledger
                .checkpoint(
                    &unsigned.owner,
                    crate::store::Clock::now(self.clock.as_ref()),
                    self.signer.as_ref(),
                )
                .await
                .expect("a checkpoint lands");
        }
        let index = Arc::new(InMemoryAssetIndex::new());
        let context = RebuildContext::new(
            index.clone(),
            self.blobs.clone(),
            self.ledger.clone(),
            self.quotas.clone(),
            self.keys(),
            self.clock.clone(),
        );
        rebuild(&context, Mode::Apply).await.expect("a pass");
        index
    }
}

/// An asset's held bytes: its original and metadata blobs, and the manifests the client signed.
struct Asset {
    id: Uuid,
    original: Vec<u8>,
    metadata: Vec<u8>,
}

impl Asset {
    fn new(name: &str) -> Self {
        Self {
            id: Uuid::from_u128(u128::from_be_bytes(
                hash_bytes(name.as_bytes()).0[..16]
                    .try_into()
                    .expect("sixteen bytes"),
            )),
            original: format!("{name}-original").into_bytes(),
            metadata: format!("{name}-metadata").into_bytes(),
        }
    }

    fn asset_id(&self) -> AssetId {
        AssetId::new(self.id.to_string())
    }

    fn core(&self, action: Action, prior: Option<Hash32>) -> ManifestCore {
        let binds = action.binds_metadata_blob();
        ManifestCore {
            version: ASSET_MANIFEST_VERSION.to_owned(),
            crypto_suite_id: 1,
            protocol_version: PIN.to_owned(),
            file_id: self.id,
            album_id: Uuid::parse_str(ALBUM).expect("a uuid"),
            amk_version: AmkVersion(0),
            ciphertext_hash: hash_bytes(&self.original),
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
            metadata_blob_hash: binds.then(|| hash_bytes(&self.metadata)),
            metadata_key_commitment: binds
                .then(|| hash_bytes(&self.metadata))
                .map(|_| Hash32([0; 32])),
            created_by_user: alice(),
            created_by_device: device(),
            client_version: "capsule-cli/0.1.0".to_owned(),
            timestamp: "2026-01-01T00:00:00Z".to_owned(),
            action,
            prior_provenance_hash: prior,
            upgraded_from: None,
            checkpoint: None,
            unknown: Default::default(),
            retention_until: (action == Action::Delete).then(|| "2026-02-01T00:00:00Z".to_owned()),
        }
    }

    /// A really signed record over `core`.
    fn record(&self, core: ManifestCore) -> Vec<u8> {
        let prior = core.prior_provenance_hash;
        let signed = core
            .sign(
                &HybridSigningKey::from_seed64(&[1; 64]),
                &HybridSigningKey::from_seed64(&[2; 64]),
            )
            .expect("a manifest signs");
        capsule_core::cbor::to_canonical_vec(&ProvenanceRecord::new(self.id, signed, prior))
            .expect("a record encodes")
    }

    fn create(&self) -> Vec<u8> {
        self.record(self.core(Action::Create, None))
    }

    /// A manifest of `action` chaining onto `prior`'s record.
    fn after(&self, prior: &[u8], action: Action) -> Vec<u8> {
        self.record(self.core(action, Some(hash_bytes(prior))))
    }

    /// A `metadata-update` chaining onto `prior`'s record, committing to `metadata`.
    fn update(&self, prior: &[u8], metadata: &[u8]) -> Vec<u8> {
        let mut core = self.core(Action::MetadataUpdate, Some(hash_bytes(prior)));
        core.metadata_blob_hash = Some(hash_bytes(metadata));
        self.record(core)
    }

    /// Put the original and metadata blobs in the store, as a rebuild leaves them.
    async fn hold(&self, server: &Server) {
        server.store(&self.original).await;
        server.store(&self.metadata).await;
    }
}

fn address(bytes: &[u8]) -> ContentAddress {
    ContentAddress::parse(&hash_bytes(bytes).to_hex()).expect("an address")
}

fn roles(row: &AssetRow) -> BTreeSet<(BlobRole, String)> {
    row.blobs
        .iter()
        .map(|blob| (blob.role, blob.address.as_str().to_owned()))
        .collect()
}

#[tokio::test]
async fn a_held_create_restores_its_row_and_a_second_announce_writes_nothing() {
    let server = Server::new();
    let asset = Asset::new("one");
    asset.hold(&server).await;
    let create = asset.create();
    server.store(&create).await;

    let answer = server.reannounce(alice(), &create).await;
    let Answer::Restored {
        asset: restored,
        sync_seq,
    } = answer
    else {
        panic!("a held create answered {answer:?}");
    };
    assert_eq!(restored, asset.asset_id());
    assert_eq!(
        sync_seq,
        Some(1),
        "the restore is numbered by the owner's allocator"
    );

    let row = server
        .index
        .read(&asset.asset_id())
        .await
        .expect("read")
        .expect("a row");
    assert_eq!(row.owner_id, OwnerId::new(alice().to_string()));
    assert_eq!(row.album_id, AlbumId::new(ALBUM));
    assert_eq!(row.state, AssetState::Visible);
    assert_eq!(row.chain_head, Some(hash_bytes(&create)));
    assert_eq!(
        roles(&row),
        BTreeSet::from([
            (BlobRole::Provenance, address(&create).as_str().to_owned()),
            (
                BlobRole::Metadata,
                address(&asset.metadata).as_str().to_owned()
            ),
            (
                BlobRole::Original,
                address(&asset.original).as_str().to_owned()
            ),
        ])
    );
    assert!(row.superseded.is_empty());

    let entries = server.entries(alice()).await;
    let kinds: Vec<&str> = entries.iter().map(LedgerEvent::kind).collect();
    assert_eq!(kinds, ["custody", "custody", "custody", "indexed"]);
    assert!(matches!(
        &entries[3],
        LedgerEvent::Indexed {
            sync_seq: Some(1),
            ..
        }
    ));
    let usage =
        crate::quota::QuotaStore::usage(server.quotas.as_ref(), &UserId::new(alice().to_string()))
            .await
            .expect("usage");
    assert!(
        usage.used > 0,
        "the restored blobs are attributed to the caller"
    );

    let again = server.reannounce(alice(), &create).await;
    assert_eq!(
        again,
        Answer::AlreadyIndexed {
            asset: asset.asset_id()
        }
    );
    assert_eq!(
        server.entries(alice()).await.len(),
        4,
        "a second announce ledgers nothing"
    );
}

#[tokio::test]
async fn a_rebuild_after_a_restore_keeps_the_restored_row() {
    let server = Server::new();
    let asset = Asset::new("kept");
    asset.hold(&server).await;
    let create = asset.create();
    server.store(&create).await;
    server.reannounce(alice(), &create).await;

    let rebuilt = server.rebuilt().await;
    let original = server
        .index
        .read(&asset.asset_id())
        .await
        .expect("read")
        .expect("a row");
    let again = rebuilt
        .read(&asset.asset_id())
        .await
        .expect("read")
        .expect("a rebuilt row");
    assert_eq!(roles(&again), roles(&original));
    assert_eq!(
        again.sync_seq, original.sync_seq,
        "the indexed entry proves the number"
    );
    assert_eq!(again.chain_head, original.chain_head);
}

#[tokio::test]
async fn a_derivative_head_walks_back_to_the_manifest_naming_the_metadata() {
    let server = Server::new();
    let asset = Asset::new("walked");
    asset.hold(&server).await;
    let create = asset.create();
    let derivative = asset.after(&create, Action::DerivativeAdd);
    server.store(&create).await;
    server.store(&derivative).await;

    let answer = server.reannounce(alice(), &derivative).await;
    assert!(matches!(answer, Answer::Restored { .. }), "got {answer:?}");
    let row = server
        .index
        .read(&asset.asset_id())
        .await
        .expect("read")
        .expect("a row");
    assert_eq!(row.chain_head, Some(hash_bytes(&derivative)));
    assert_eq!(
        row.address_for(BlobRole::Provenance),
        Some(&address(&derivative))
    );
    assert_eq!(
        row.address_for(BlobRole::Metadata),
        Some(&address(&asset.metadata))
    );
    assert_eq!(row.superseded, vec![address(&create)]);

    let kinds: Vec<&str> = server
        .entries(alice())
        .await
        .iter()
        .map(LedgerEvent::kind)
        .collect();
    assert_eq!(
        kinds,
        [
            "custody",
            "custody",
            "custody",
            "lifecycle",
            "indexed",
            "lifecycle"
        ]
    );

    let rebuilt = server.rebuilt().await;
    let again = rebuilt
        .read(&asset.asset_id())
        .await
        .expect("read")
        .expect("a rebuilt row");
    assert_eq!(roles(&again), roles(&row));
    assert_eq!(again.chain_head, row.chain_head);
    assert_eq!(again.superseded, row.superseded);
}

/// The scrub's findings over `server`'s index and store, by class.
async fn scrub_classes(server: &Server) -> Vec<&'static str> {
    use crate::scrub::{Depth, ScrubContext, scrub};
    let context = ScrubContext::new(
        crate::gc::References::new(
            server.index.clone(),
            Arc::new(InMemoryUploadSessions::new(
                server.clock.clone(),
                jiff::SignedDuration::from_hours(24),
            )),
            Arc::new(crate::drop::InMemoryDrops::new()),
            Arc::new(crate::share::InMemoryShares::default()),
        ),
        server.blobs.clone(),
        server.clock.clone(),
        Arc::new(crate::scrub::position::InMemoryScrubPositions::default()),
    );
    scrub(&context, Depth::Structural)
        .await
        .expect("a scrub pass")
        .findings
        .iter()
        .map(crate::scrub::Finding::class)
        .collect()
}

/// Re-announce a head whose chain runs `create` → `metadata-update` → `extra`, and check the
/// restored row keeps the whole chain: the scrub walks it back to the `create`, the collector
/// counts every earlier manifest as referenced, and a rebuild reproduces it.
async fn reannounce_after_an_update(extra: Option<Action>) {
    let server = Server::new();
    let asset = Asset::new(&format!("updated-{extra:?}"));
    let edited = b"edited-metadata".to_vec();
    server.store(&asset.original).await;
    server.store(&edited).await;
    let create = asset.create();
    let update = asset.update(&create, &edited);
    server.store(&create).await;
    server.store(&update).await;
    let head = match extra {
        Some(action) => {
            let head = asset.after(&update, action);
            server.store(&head).await;
            head
        }
        None => update.clone(),
    };

    let answer = server.reannounce(alice(), &head).await;
    assert!(matches!(answer, Answer::Restored { .. }), "got {answer:?}");
    let row = server
        .index
        .read(&asset.asset_id())
        .await
        .expect("read")
        .expect("a row");
    let mut chain = vec![address(&create)];
    if extra.is_some() {
        chain.push(address(&update));
    }
    assert_eq!(
        row.superseded, chain,
        "every manifest before the head, oldest first"
    );
    assert_eq!(row.address_for(BlobRole::Provenance), Some(&address(&head)));
    assert_eq!(row.address_for(BlobRole::Metadata), Some(&address(&edited)));

    let classes = scrub_classes(&server).await;
    assert!(
        !classes.contains(&"chain_broken"),
        "the chain walks back to its create: {classes:?}"
    );
    assert!(
        !classes.contains(&"orphan"),
        "nothing restored is left for the collector: {classes:?}"
    );
    for manifest in [&create, &update, &head] {
        assert!(
            server
                .index
                .reference_count(&address(manifest))
                .await
                .expect("a count")
                > 0,
            "the collector counts every signed manifest of the chain as referenced"
        );
    }

    let rebuilt = server.rebuilt().await;
    let again = rebuilt
        .read(&asset.asset_id())
        .await
        .expect("read")
        .expect("a rebuilt row");
    assert_eq!(again.superseded, row.superseded);
    assert_eq!(roles(&again), roles(&row));
    assert_eq!(again.chain_head, row.chain_head);
}

#[tokio::test]
async fn a_metadata_update_head_restores_its_whole_chain() {
    reannounce_after_an_update(None).await;
}

#[tokio::test]
async fn a_derivative_after_an_update_restores_its_whole_chain() {
    reannounce_after_an_update(Some(Action::DerivativeAdd)).await;
}

#[tokio::test]
async fn a_manifest_before_the_metadata_that_the_store_lacks_is_named() {
    let server = Server::new();
    let asset = Asset::new("early-gap");
    let edited = b"early-gap-edited".to_vec();
    server.store(&asset.original).await;
    server.store(&edited).await;
    let create = asset.create();
    let update = asset.update(&create, &edited);
    server.store(&update).await;

    let answer = server.reannounce(alice(), &update).await;
    assert_eq!(
        answer,
        Answer::MissingBlobs {
            asset: asset.asset_id(),
            missing: vec![address(&create)],
        }
    );
    assert!(
        server.entries(alice()).await.is_empty(),
        "nothing is ledgered"
    );
}

#[tokio::test]
async fn missing_blobs_are_named_and_nothing_is_restored() {
    let server = Server::new();
    let asset = Asset::new("gone");
    let create = asset.create();
    server.store(&create).await;
    server.store(&asset.metadata).await;

    let answer = server.reannounce(alice(), &create).await;
    assert_eq!(
        answer,
        Answer::MissingBlobs {
            asset: asset.asset_id(),
            missing: vec![address(&asset.original)],
        }
    );
    assert!(
        server
            .index
            .read(&asset.asset_id())
            .await
            .expect("read")
            .is_none()
    );
    assert!(
        server.entries(alice()).await.is_empty(),
        "nothing is ledgered"
    );
}

/// A manifest may name an address its signer only read somewhere. Bytes that another owner's asset
/// holds are answered as bytes the store lacks, and nothing is restored (#1785).
#[tokio::test]
async fn a_blob_filed_under_another_owner_is_answered_as_missing() {
    // The row a restore builds, refiled under Bob in another server's index.
    let theirs = Asset::new("bobs");
    let elsewhere = Server::new();
    theirs.hold(&elsewhere).await;
    let theirs_create = theirs.create();
    elsewhere.store(&theirs_create).await;
    elsewhere.reannounce(alice(), &theirs_create).await;
    let mut row = elsewhere
        .index
        .read(&theirs.asset_id())
        .await
        .expect("read")
        .expect("restored");
    row.owner_id = OwnerId::new(bob().to_string());
    row.album_id = AlbumId::new(OTHER_ALBUM);

    let server = Server::new();
    theirs.hold(&server).await;
    server.index.restore(row).await.expect("Bob's row is filed");

    let mut mine = Asset::new("alices");
    server.store(&mine.metadata).await;
    mine.original = theirs.original.clone();
    let create = mine.create();
    server.store(&create).await;
    assert_eq!(
        server.reannounce(alice(), &create).await,
        Answer::MissingBlobs {
            asset: mine.asset_id(),
            missing: vec![address(&theirs.original)],
        }
    );
}

#[tokio::test]
async fn a_head_whose_predecessor_the_store_lacks_names_it() {
    let server = Server::new();
    let asset = Asset::new("broken-chain");
    asset.hold(&server).await;
    let create = asset.create();
    let derivative = asset.after(&create, Action::DerivativeAdd);
    server.store(&derivative).await;

    let answer = server.reannounce(alice(), &derivative).await;
    assert_eq!(
        answer,
        Answer::MissingBlobs {
            asset: asset.asset_id(),
            missing: vec![address(&create)],
        }
    );
    assert!(
        server
            .index
            .read(&asset.asset_id())
            .await
            .expect("read")
            .is_none()
    );
}

/// A record may chain onto any address its signer writes down. Whatever the store has there that is
/// not a manifest of this asset, or is filed under somebody else, is answered as an absent one is,
/// for an asset the index lacks and for one it holds behind the head (#1785).
#[tokio::test]
async fn what_the_store_holds_at_a_named_predecessor_is_not_told() {
    let theirs = Asset::new("bobs");
    let elsewhere = Server::new();
    theirs.hold(&elsewhere).await;
    let theirs_create = theirs.create();
    elsewhere.store(&theirs_create).await;
    elsewhere.reannounce(alice(), &theirs_create).await;
    let mut row = elsewhere
        .index
        .read(&theirs.asset_id())
        .await
        .expect("read")
        .expect("restored");
    row.owner_id = OwnerId::new(bob().to_string());
    row.album_id = AlbumId::new(OTHER_ALBUM);

    let mine = Asset::new("alices");
    // A manifest of the caller's own asset, which somebody else's row also names.
    let filed = mine.after(b"nothing here", Action::DerivativeAdd);
    // A manifest of another asset, which no row names.
    let unfiled = Asset::new("another").create();
    for indexed in [false, true] {
        let server = Server::new();
        server.store(&unfiled).await;
        theirs.hold(&server).await;
        server.store(&theirs_create).await;
        server.store(&filed).await;
        let mut theirs_row = row.clone();
        theirs_row.superseded.push(address(&filed));
        server.index.restore(theirs_row).await.expect("Bob's row");
        server.store(b"not a manifest").await;
        mine.hold(&server).await;
        if indexed {
            let create = mine.create();
            server.store(&create).await;
            server.reannounce(alice(), &create).await;
        }

        for prior in [
            &b"absent"[..],
            b"not a manifest",
            &theirs_create,
            &filed,
            &unfiled,
        ] {
            let head = mine.after(prior, Action::DerivativeAdd);
            assert_eq!(
                server.reannounce(alice(), &head).await,
                Answer::MissingBlobs {
                    asset: mine.asset_id(),
                    missing: vec![address(prior)],
                },
                "{indexed}"
            );
        }
    }
}

#[tokio::test]
async fn a_manifest_another_account_signed_is_refused() {
    let server = Server::new();
    server.writable(bob(), ALBUM);
    server.publish_device(bob(), device());
    let asset = Asset::new("alices");
    asset.hold(&server).await;
    let create = asset.create();
    server.store(&create).await;

    let answer = server.reannounce(bob(), &create).await;
    assert_eq!(
        answer,
        Answer::Refused {
            asset: Some(asset.asset_id()),
            refusal: Refusal::Denied
        }
    );
    assert!(
        server
            .index
            .read(&asset.asset_id())
            .await
            .expect("read")
            .is_none()
    );
    assert!(server.entries(bob()).await.is_empty());
    assert!(server.entries(alice()).await.is_empty());
}

#[tokio::test]
async fn write_authority_is_decided_as_an_upload_decides_it() {
    let asset = Asset::new("authority");
    let create = asset.create();

    // No write access to the album.
    let server = Server::new();
    server
        .authority
        .writable
        .lock()
        .expect("unpoisoned")
        .clear();
    assert!(matches!(
        server.reannounce(alice(), &create).await,
        Answer::Refused {
            refusal: Refusal::Denied,
            ..
        }
    ));

    // The album's pin is not the manifest's.
    let server = Server::new();
    server
        .authority
        .writable
        .lock()
        .expect("unpoisoned")
        .insert(
            (alice().to_string(), ALBUM.to_owned()),
            "2027-01-01".to_owned(),
        );
    assert!(matches!(
        server.reannounce(alice(), &create).await,
        Answer::Refused {
            refusal: Refusal::Denied,
            ..
        }
    ));

    // The device is not in the caller's directory.
    let server = Server::new();
    server.authority.devices.lock().expect("unpoisoned").clear();
    assert!(matches!(
        server.reannounce(alice(), &create).await,
        Answer::Refused {
            refusal: Refusal::Denied,
            ..
        }
    ));

    // The device is revoked in the directory in force now, whatever the manifest's own time says.
    let server = Server::new();
    server.authority.devices.lock().expect("unpoisoned").insert(
        (alice().to_string(), device()),
        Some("2999-01-01T00:00:00Z".to_owned()),
    );
    assert!(matches!(
        server.reannounce(alice(), &create).await,
        Answer::Refused {
            refusal: Refusal::Denied,
            ..
        }
    ));
}

#[tokio::test]
async fn an_asset_id_filed_under_another_album_is_refused() {
    let server = Server::new();
    server.writable(alice(), OTHER_ALBUM);
    let asset = Asset::new("elsewhere");
    asset.hold(&server).await;
    server
        .index
        .reserve(crate::index::PendingAsset {
            created_by: crate::store::UserId::new(OwnerId::new(alice().to_string()).as_str()),
            asset_id: asset.asset_id(),
            owner_id: OwnerId::new(alice().to_string()),
            album_id: AlbumId::new(OTHER_ALBUM),
            protocol_version: PIN.to_owned(),
            crypto_suite_id: 1,
            created_at: at(),
        })
        .await
        .expect("the index reserves");

    let answer = server.reannounce(alice(), &asset.create()).await;
    assert!(
        matches!(
            answer,
            Answer::Refused {
                refusal: Refusal::Denied,
                ..
            }
        ),
        "got {answer:?}"
    );
}

#[tokio::test]
async fn bytes_that_are_not_a_manifest_are_malformed() {
    let server = Server::new();
    let answer = server.reannounce(alice(), b"not a manifest").await;
    assert_eq!(
        answer,
        Answer::Refused {
            asset: None,
            refusal: Refusal::Malformed
        }
    );
}

/// A held delete restores its row as a tombstone under the floor it signed, whatever of its
/// bytes the store still holds, and a rebuild brings the same row back.
#[tokio::test]
async fn a_held_delete_restores_its_row_as_a_tombstone() {
    for bytes_held in [true, false] {
        let server = Server::new();
        let asset = Asset::new("deleted");
        if bytes_held {
            asset.hold(&server).await;
        }
        let create = asset.create();
        server.store(&create).await;
        // The store need not hold the delete itself: the client sends it.
        let delete = asset.after(&create, Action::Delete);

        let answer = server.reannounce(alice(), &delete).await;
        assert!(matches!(answer, Answer::Restored { .. }), "{answer:?}");
        let read = async |index: &InMemoryAssetIndex| {
            index
                .read(&asset.asset_id())
                .await
                .expect("read")
                .expect("a row")
        };
        let row = read(&server.index).await;
        assert_eq!(row.state, AssetState::Tombstoned);
        assert_eq!(
            row.retention_until,
            Some("2026-02-01T00:00:00Z".parse().expect("an instant"))
        );
        assert_eq!(row.chain_head, Some(hash_bytes(&delete)));
        assert_eq!(row.superseded, [address(&create)]);
        assert_eq!(roles(&row).len(), if bytes_held { 3 } else { 1 });

        let rebuilt = read(server.rebuilt().await.as_ref()).await;
        assert_eq!(rebuilt.state, AssetState::Tombstoned);
        assert_eq!(rebuilt.retention_until, row.retention_until);
        assert_eq!(rebuilt.position(), row.position());
        assert_eq!(roles(&rebuilt), roles(&row));

        assert!(matches!(
            server.reannounce(alice(), &delete).await,
            Answer::AlreadyIndexed { .. }
        ));
    }
}

/// A photo in the trash whose metadata was written since, as an edit of one that was moved is: the
/// row comes back in the trash, under a deadline, and so does the rebuilt one. A restore in the
/// middle of the chain takes it out again, and a delete there still counts after an update.
#[tokio::test]
async fn an_update_over_a_delete_restores_a_tombstone() {
    use Action::{Delete, MetadataUpdate, TrashRestore};
    for (actions, trashed) in [
        (vec![Delete, MetadataUpdate], true),
        (vec![Delete, MetadataUpdate, MetadataUpdate], true),
        (vec![Delete, TrashRestore, MetadataUpdate], false),
        (vec![Delete, MetadataUpdate, TrashRestore], false),
        (vec![Delete, TrashRestore, Delete, MetadataUpdate], true),
    ] {
        let server = Server::new();
        let asset = Asset::new("moved");
        asset.hold(&server).await;
        let mut head = asset.create();
        for action in &actions {
            server.store(&head).await;
            head = if *action == MetadataUpdate {
                server.store(b"a caption").await;
                asset.update(&head, b"a caption")
            } else {
                asset.after(&head, *action)
            };
        }
        server.store(&head).await;
        let answer = server.reannounce(alice(), &head).await;
        assert!(matches!(answer, Answer::Restored { .. }), "{answer:?}");
        let row = server.index.read(&asset.asset_id()).await.expect("read");
        let row = row.expect("a row");
        let state = if trashed {
            AssetState::Tombstoned
        } else {
            AssetState::Visible
        };
        assert_eq!(row.state, state, "{actions:?}");
        assert_eq!(row.retention_until.is_some(), trashed, "{actions:?}");
        assert_eq!(row.chain_head, Some(hash_bytes(&head)));
        assert_eq!(row.superseded.len(), actions.len());

        let rebuilt = server.rebuilt().await.read(&asset.asset_id()).await;
        let rebuilt = rebuilt.expect("read").expect("a row");
        assert_eq!(rebuilt.state, row.state, "{actions:?}");
        assert_eq!(rebuilt.retention_until, row.retention_until, "{actions:?}");
        assert_eq!(rebuilt.chain_head, row.chain_head, "{actions:?}");
        assert_eq!(rebuilt.superseded, row.superseded, "{actions:?}");
        assert_eq!(rebuilt.position(), row.position(), "{actions:?}");
        assert_eq!(roles(&rebuilt), roles(&row), "{actions:?}");
    }
}

fn carol() -> Uuid {
    Uuid::from_u128(11)
}

impl Asset {
    /// A record of `action` by `signer` over `prior`, whose delete asks for no time in the trash.
    fn by(&self, signer: Uuid, prior: Option<&[u8]>, action: Action) -> Vec<u8> {
        let mut core = self.core(action, prior.map(hash_bytes));
        core.created_by_user = signer;
        core.retention_until = (action == Action::Delete).then(|| core.timestamp.clone());
        self.record(core)
    }
}

/// `owner`'s album, in which Alice and Bob write.
fn shared_album(owner: Uuid) -> Server {
    let server = Server::new();
    server.writable(bob(), ALBUM);
    server.publish_device(bob(), device());
    let mut owners = server.authority.owners.lock().expect("unpoisoned");
    owners.insert(ALBUM.to_owned(), owner);
    drop(owners);
    server
}

/// The end of the album's own window, for a delete received now.
fn albums_window() -> Timestamp {
    let album = i64::try_from(capsule_core::sidecar::MIN_ALBUM_RETENTION_SECS).expect("fits");
    at() + jiff::SignedDuration::from_secs(album)
}

/// The store holds a manifest before the index has judged it, so a writer can leave one there that
/// names somebody else and asks for no time in the trash, and announce a record of its own on top.
/// The photo keeps the album's window all the same, whether its row is held or lost, and whoever
/// the forgery names.
#[tokio::test]
async fn a_forged_delete_under_another_writers_head_purges_nobodys_photo_early() {
    for owner in [alice(), carol()] {
        for named in [alice(), carol()] {
            for held in [true, false] {
                let server = shared_album(owner);
                let asset = Asset::new("not bobs");
                asset.hold(&server).await;
                let create = asset.create();
                server.store(&create).await;
                if held {
                    // As her upload leaves it, with Alice on record as the one who made it.
                    let elsewhere = shared_album(owner);
                    asset.hold(&elsewhere).await;
                    elsewhere.store(&create).await;
                    elsewhere.reannounce(alice(), &create).await;
                    let row = elsewhere.index.read(&asset.asset_id()).await.expect("read");
                    let mut row = row.expect("a row");
                    row.created_by = Some(UserId::new(alice().to_string()));
                    server.index.restore(row).await.expect("the row is filed");
                }
                let forged = asset.by(named, Some(&create), Action::Delete);
                server.store(&forged).await;
                let head = asset.by(bob(), Some(&forged), Action::Delete);
                let answer = server.reannounce(bob(), &head).await;
                assert!(matches!(answer, Answer::Restored { .. }), "{answer:?}");

                let row = server.index.read(&asset.asset_id()).await.expect("read");
                let row = row.expect("a row");
                assert_eq!(row.state, AssetState::Tombstoned);
                assert_eq!(
                    row.retention_until,
                    Some(albums_window()),
                    "owner {owner}, forged as {named}, held {held}"
                );
            }
        }
    }
}

/// A lost row's `create` is only what the store holds at an address, so nobody but the album's
/// owner is taken for the photo's creator on the word of one, and a rebuild takes nobody either.
#[tokio::test]
async fn a_writer_who_claims_a_lost_photo_does_not_become_its_creator() {
    let server = shared_album(alice());
    let asset = Asset::new("claimed");
    asset.hold(&server).await;
    let claimed = asset.by(bob(), None, Action::Create);
    server.store(&claimed).await;
    let head = asset.by(bob(), Some(&claimed), Action::Delete);
    let answer = server.reannounce(bob(), &head).await;
    assert!(matches!(answer, Answer::Restored { .. }), "{answer:?}");

    let row = server.index.read(&asset.asset_id()).await.expect("read");
    let row = row.expect("a row");
    assert_eq!(row.created_by, None);
    assert_eq!(row.retention_until, Some(albums_window()));

    for revived in server.entries(alice()).await {
        if let LedgerEvent::Custody { reannounced, .. } = revived {
            assert!(reannounced, "a rebuild has to know that nobody uploaded it");
        }
    }
}

/// Neither the manifest nor the ledger says that a photo was taken down, so a restored row takes
/// the hold its owner's record still shows, and none that was released.
#[tokio::test]
async fn a_photo_that_was_taken_down_comes_back_held() {
    use crate::index::ServingHold;
    use crate::moderation::{ModerationAction, ModerationEvent};
    for (acts, hold) in [
        (
            vec![ModerationAction::TakenDown],
            Some(ServingHold::Takedown),
        ),
        (
            vec![ModerationAction::LegalHold],
            Some(ServingHold::LegalHold),
        ),
        (
            vec![ModerationAction::TakenDown, ModerationAction::HoldLifted],
            None,
        ),
    ] {
        let server = Server::new();
        let asset = Asset::new("held");
        asset.hold(&server).await;
        for action in acts {
            let event = ModerationEvent {
                user_id: UserId::new(alice().to_string()),
                action,
                asset_id: Some(asset.asset_id()),
                at: at(),
                reason: None,
            };
            let recorded = server.moderation.apply(event, None, server.signer.as_ref());
            recorded.await.expect("recorded");
        }
        let create = asset.create();
        server.store(&create).await;
        server.reannounce(alice(), &create).await;
        let row = server.index.read(&asset.asset_id()).await.expect("read");
        assert_eq!(row.expect("a row").hold, hold);
    }
}

/// A row held behind the announced head is brought up to it, record by record, and the feed
/// carries the result: a rebuild that lost a delete does not keep the asset alive.
#[tokio::test]
async fn a_row_behind_the_announced_head_is_advanced_to_it() {
    let server = Server::new();
    let asset = Asset::new("behind");
    asset.hold(&server).await;
    let create = asset.create();
    server.store(&create).await;
    assert!(matches!(
        server.reannounce(alice(), &create).await,
        Answer::Restored { .. }
    ));
    let edited = b"edited metadata".to_vec();
    server.store(&edited).await;
    let update = asset.update(&create, &edited);
    server.store(&update).await;
    let delete = asset.after(&update, Action::Delete);

    let answer = server.reannounce(alice(), &delete).await;
    assert_eq!(
        answer,
        Answer::Restored {
            asset: asset.asset_id(),
            sync_seq: Some(3)
        }
    );
    let row = server
        .index
        .read(&asset.asset_id())
        .await
        .expect("read")
        .expect("a row");
    assert_eq!(row.state, AssetState::Tombstoned);
    assert_eq!(row.chain_head, Some(hash_bytes(&delete)));
    assert_eq!(row.superseded, [address(&create), address(&update)]);
    assert_eq!(row.address_for(BlobRole::Metadata), Some(&address(&edited)));
    let rebuilt = server.rebuilt().await;
    let rebuilt = rebuilt
        .read(&asset.asset_id())
        .await
        .expect("read")
        .expect("a row");
    assert_eq!(rebuilt.state, AssetState::Tombstoned);
    assert_eq!(rebuilt.position(), row.position());

    // What the row now holds is not rewound by announcing an earlier record.
    assert_eq!(
        server.reannounce(alice(), &update).await,
        Answer::AlreadyIndexed {
            asset: asset.asset_id()
        }
    );
    // Nor by another head over the same create.
    let fork = asset.update(&create, b"a fork");
    assert_eq!(
        server.reannounce(alice(), &fork).await,
        Answer::AlreadyIndexed {
            asset: asset.asset_id()
        }
    );
    assert_eq!(
        server.index.read(&asset.asset_id()).await.expect("read"),
        Some(row)
    );
}

/// An advance names the metadata it lacks and applies nothing, so it is whole or not at all.
#[tokio::test]
async fn an_advance_missing_a_blob_applies_nothing() {
    let server = Server::new();
    let asset = Asset::new("partial");
    asset.hold(&server).await;
    let create = asset.create();
    server.store(&create).await;
    server.reannounce(alice(), &create).await;
    let before = server.index.read(&asset.asset_id()).await.expect("read");
    let update = asset.update(&create, b"never uploaded");
    server.store(&update).await;
    let delete = asset.after(&update, Action::Delete);
    assert_eq!(
        server.reannounce(alice(), &delete).await,
        Answer::MissingBlobs {
            asset: asset.asset_id(),
            missing: vec![address(b"never uploaded")]
        }
    );
    assert_eq!(
        server.index.read(&asset.asset_id()).await.expect("read"),
        before
    );
}

/// A manifest the walk found in place is flushed before a row names it.
#[tokio::test]
async fn an_advance_over_a_manifest_that_cannot_be_flushed_applies_nothing() {
    let server = Server::new();
    let asset = Asset::new("unflushed");
    asset.hold(&server).await;
    let create = asset.create();
    server.store(&create).await;
    server.reannounce(alice(), &create).await;
    let before = server.index.read(&asset.asset_id()).await.expect("read");
    let edited = b"edited metadata".to_vec();
    server.store(&edited).await;
    let update = asset.update(&create, &edited);
    let found = server.store(&update).await;
    let delete = asset.after(&update, Action::Delete);
    server.blobs.fail_flush_of(&found);

    let answer = reannounce(
        server.context(&FirstReceived::default()),
        &UserId::new(alice().to_string()),
        &delete,
    )
    .await;
    assert!(answer.is_err(), "{answer:?}");
    assert_eq!(
        server.index.read(&asset.asset_id()).await.expect("read"),
        before
    );
}

/// An advance is refused in the index transaction like any other write.
#[tokio::test]
async fn an_advance_whose_authority_lapsed_is_refused() {
    let server = Server::new();
    let asset = Asset::new("lapsed");
    asset.hold(&server).await;
    let create = asset.create();
    server.store(&create).await;
    server.reannounce(alice(), &create).await;
    let before = server.index.read(&asset.asset_id()).await.expect("read");
    let delete = asset.after(&create, Action::Delete);
    server
        .authority
        .devices
        .lock()
        .expect("no case panics holding it")
        .clear();
    assert!(matches!(
        server.reannounce(alice(), &delete).await,
        Answer::Refused {
            refusal: Refusal::Denied,
            ..
        }
    ));
    assert_eq!(
        server.index.read(&asset.asset_id()).await.expect("read"),
        before
    );
}

#[tokio::test]
async fn an_unanswering_authority_is_unavailable_not_a_refusal() {
    let server = Server::new();
    let asset = Asset::new("outage");
    asset.hold(&server).await;
    let create = asset.create();
    server.store(&create).await;
    server
        .authority
        .down
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let outcome = reannounce(
        server.context(&FirstReceived::default()),
        &UserId::new(alice().to_string()),
        &create,
    )
    .await;
    assert!(outcome.is_err(), "got {outcome:?}");
}

#[test]
fn each_refusal_has_its_own_code() {
    let codes: BTreeSet<&str> = [Refusal::Malformed, Refusal::Denied]
        .into_iter()
        .map(Refusal::code)
        .collect();
    assert_eq!(codes.len(), 2);
}

/// Records of one asset: its create, `edits` updates, and the checkpoint over them.
fn checkpointed(asset: &Asset, edits: usize) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut chain = vec![asset.create()];
    for n in 0..edits {
        let prior = chain.last().expect("a create");
        let mut core = asset.core(Action::MetadataUpdate, Some(hash_bytes(prior)));
        core.timestamp = format!("2026-01-01T00:00:{n:02}Z");
        chain.push(asset.record(core));
    }
    let checkpoint = asset.record(checkpoint_core(asset, &chain));
    (chain, checkpoint)
}

/// The core of a checkpoint over all of `chain` past its first record.
fn checkpoint_core(asset: &Asset, chain: &[Vec<u8>]) -> ManifestCore {
    let hashes: Vec<Hash32> = chain.iter().map(|record| hash_bytes(record)).collect();
    let mut core = asset.core(Action::MetadataUpdate, hashes.last().copied());
    core.checkpoint = Some(capsule_core::crypto::provenance::Checkpoint {
        after: hashes[0],
        replaced: hashes[1..].to_vec(),
    });
    core
}

async fn row_of(index: &InMemoryAssetIndex, asset: &Asset) -> AssetRow {
    let row = index.read(&asset.asset_id()).await.expect("read");
    row.expect("a row")
}

/// A row held at a replaced record is brought to the checkpoint, which releases what the row holds
/// of its run. The scrub walks the chain that is left, and a rebuild makes the same row with the
/// replaced records gone from the store.
#[tokio::test]
async fn a_row_at_a_replaced_record_is_advanced_to_the_checkpoint() {
    let server = Server::new();
    let asset = Asset::new("checkpointed");
    asset.hold(&server).await;
    let (chain, checkpoint) = checkpointed(&asset, 4);
    for record in &chain[..3] {
        server.store(record).await;
        assert!(matches!(
            server.reannounce(alice(), record).await,
            Answer::Restored { .. }
        ));
    }
    // The records in between never reached this server, and no client has to send them.
    let answer = server.reannounce(alice(), &checkpoint).await;
    assert!(matches!(answer, Answer::Restored { .. }), "{answer:?}");
    let row = row_of(&server.index, &asset).await;
    assert_eq!(row.superseded, [address(&chain[0])]);
    assert_eq!(row.chain_head, Some(hash_bytes(&checkpoint)));
    assert!(!scrub_classes(&server).await.contains(&"chain_broken"));

    let next = asset.after(&checkpoint, Action::Delete);
    assert!(matches!(
        server.reannounce(alice(), &next).await,
        Answer::Restored { .. }
    ));
    let row = row_of(&server.index, &asset).await;
    assert_eq!(row.superseded, [address(&chain[0]), address(&checkpoint)]);

    for gone in &chain[1..3] {
        server
            .blobs
            .remove(&address(gone))
            .await
            .expect("collected");
    }
    let rebuilt = row_of(&*server.rebuilt().await, &asset).await;
    assert_eq!(rebuilt.superseded, row.superseded);
    assert_eq!(rebuilt.chain_head, row.chain_head);
    assert_eq!(rebuilt.state, AssetState::Tombstoned);
    assert_eq!(rebuilt.position(), row.position());
}

/// A rebuild that finds the delete of a run and not the restore after it does not leave the asset
/// in the trash.
#[tokio::test]
async fn a_rebuild_past_a_replaced_restore_keeps_the_asset_live() {
    let server = Server::new();
    let asset = Asset::new("checkpointed-restore");
    asset.hold(&server).await;
    let mut chain = vec![asset.create()];
    for action in [Action::Delete, Action::TrashRestore] {
        chain.push(asset.after(chain.last().expect("a create"), action));
    }
    let checkpoint = asset.record(checkpoint_core(&asset, &chain));
    for record in chain.iter().chain([&checkpoint]) {
        server.store(record).await;
        let answer = server.reannounce(alice(), record).await;
        assert!(matches!(answer, Answer::Restored { .. }), "{answer:?}");
    }
    server
        .blobs
        .remove(&address(&chain[2]))
        .await
        .expect("collected");
    let rebuilt = row_of(&*server.rebuilt().await, &asset).await;
    assert_eq!(rebuilt.state, AssetState::Visible);
    assert_eq!(rebuilt.retention_until, None);
    // The delete was not collected yet, and a rebuild releases nothing.
    assert_eq!(rebuilt.superseded, [address(&chain[0]), address(&chain[1])]);
}

/// An asset the index lost is restored from the checkpoint with the records it kept, and only when
/// the asset's owner signed that.
#[tokio::test]
async fn a_lost_row_is_restored_through_a_checkpoint_its_owner_signed() {
    let server = Server::new();
    let asset = Asset::new("checkpoint-lost");
    asset.hold(&server).await;
    let (chain, checkpoint) = checkpointed(&asset, 3);
    server.store(&chain[0]).await;
    server.store(&checkpoint).await;

    let core = checkpoint_core(&asset, &chain);
    let forged = core
        .clone()
        .sign(
            &HybridSigningKey::from_seed64(&[7; 64]),
            &HybridSigningKey::from_seed64(&[2; 64]),
        )
        .expect("a manifest signs");
    let forged = ProvenanceRecord::new(asset.id, forged, core.prior_provenance_hash);
    let forged = capsule_core::cbor::to_canonical_vec(&forged).expect("a record encodes");
    let mut foreign = core;
    foreign.created_by_user = bob();
    let foreign = asset.record(foreign);
    for bad in [forged, foreign] {
        server.store(&bad).await;
        let head = asset.after(&bad, Action::DerivativeAdd);
        server.store(&head).await;
        assert_eq!(
            server.reannounce(alice(), &head).await,
            Answer::Refused {
                asset: Some(asset.asset_id()),
                refusal: Refusal::Malformed,
            }
        );
    }

    assert!(matches!(
        server.reannounce(alice(), &checkpoint).await,
        Answer::Restored { .. }
    ));
    let row = row_of(&server.index, &asset).await;
    assert_eq!(row.superseded, [address(&chain[0])]);
}

/// Every condition of the check, against a row that holds the whole chain.
#[tokio::test]
async fn a_checkpoint_is_judged_against_the_records_held() {
    use crate::upload::checkpoint::{Verdict, judge};

    let server = Server::new();
    let asset = Asset::new("checkpoint-judged");
    asset.hold(&server).await;
    let mut chain = vec![asset.create()];
    for action in [
        Action::MetadataUpdate,
        Action::DerivativeAdd,
        Action::MetadataUpdate,
        Action::Delete,
    ] {
        chain.push(asset.after(chain.last().expect("a create"), action));
    }
    for record in &chain {
        server.store(record).await;
    }
    server.reannounce(alice(), &chain[4]).await;
    let whole = row_of(&server.index, &asset).await;
    let row = |held: usize| {
        let mut row = whole.clone();
        row.superseded.truncate(held - 1);
        row.chain_head = Some(hash_bytes(&chain[held - 1]));
        if held < 5 {
            row.state = AssetState::Visible;
        }
        for blob in &mut row.blobs {
            if blob.role == BlobRole::Provenance {
                blob.address = address(&chain[held - 1]);
            }
        }
        row
    };
    let core = |after: usize, last: usize| {
        let mut core = checkpoint_core(&asset, &chain[after..=last]);
        core.prior_provenance_hash = Some(hash_bytes(&chain[last]));
        core
    };
    let verdict = async |row: AssetRow, core: ManifestCore| {
        let key = HybridSigningKey::from_seed64(&[1; 64]);
        let manifest = core.sign(&key, &key).expect("a manifest signs");
        let checkpoint = manifest.core.checkpoint.clone().expect("a checkpoint");
        judge(&server.upload, &row, &manifest, &checkpoint)
            .await
            .expect("decided")
    };

    let Verdict::Releases(released) = verdict(row(4), core(2, 3)).await else {
        panic!("an edit after a derivative record is released");
    };
    assert_eq!(released.onto, hash_bytes(&chain[3]));
    assert_eq!(released.records, [address(&chain[3])]);
    // The server is behind: it holds none of the run yet.
    let Verdict::Releases(released) = verdict(row(3), core(2, 3)).await else {
        panic!("a run not held at all is released");
    };
    assert!(released.records.is_empty());

    let refused = |verdict| matches!(verdict, Verdict::Refused(_));
    assert!(refused(verdict(row(4), core(0, 3)).await), "a kept record");
    assert!(refused(verdict(row(4), core(1, 3)).await), "after an edit");
    assert!(refused(verdict(row(5), core(2, 4)).await), "in the trash");
    let mut members = core(2, 3);
    members.created_by_user = bob();
    assert!(refused(verdict(row(4), members).await), "another's");
    assert_eq!(
        verdict(row(5), core(2, 3)).await,
        Verdict::Stale,
        "it leaves a held record out"
    );
    let mut nowhere = core(2, 3);
    nowhere.checkpoint.as_mut().expect("a checkpoint").after = hash_bytes(b"nowhere");
    assert_eq!(verdict(row(4), nowhere).await, Verdict::Stale);
}

/// What a delete of Alice's own is judged with.
fn alices_terms() -> DeleteTerms {
    DeleteTerms {
        min_retention_secs: UploadPolicy::default().min_delete_retention_secs(),
        ..DeleteTerms::by_owner(&OwnerId::new(alice().to_string()))
    }
}

/// Upload the photo of `asset` anew, as the sessions of an ordinary push do for a row the index has
/// not got: each blob in the order of `roles` with its own custody entry and its own answer. The
/// last answer may be lost.
async fn upload_anew(server: &Server, asset: &Asset, roles: &[BlobRole], is_answered: bool) {
    reserve_anew(server, asset).await;
    for (nth, role) in roles.iter().enumerate() {
        let upload = take_custody(server, asset, *role).await;
        let position = index_blob(server, asset, *role).await;
        if is_answered || nth + 1 < roles.len() {
            answer_upload(server, asset, upload, position).await;
        }
    }
}

/// Start the row that an upload of `asset` fills, unless the index has it.
async fn reserve_anew(server: &Server, asset: &Asset) {
    let reserved = server.index.reserve(crate::index::PendingAsset {
        asset_id: asset.asset_id(),
        owner_id: OwnerId::new(alice().to_string()),
        album_id: AlbumId::new(ALBUM),
        protocol_version: PIN.to_owned(),
        crypto_suite_id: 1,
        created_by: UserId::new(alice().to_string()),
        created_at: crate::store::Clock::now(server.clock.as_ref()),
    });
    reserved.await.expect("reserved");
}

async fn ledger_event(server: &Server, event: LedgerEvent) {
    let owner = OwnerId::new(alice().to_string());
    let now = crate::store::Clock::now(server.clock.as_ref());
    let ledger = &server.ledger;
    let entry = ledger.append(&owner, event, now, server.signer.as_ref());
    entry.await.expect("ledgered");
}

/// The bytes an upload of `asset` sends as `role`.
fn bytes_of(asset: &Asset, role: BlobRole) -> Vec<u8> {
    match role {
        BlobRole::Provenance => asset.create(),
        BlobRole::Metadata => asset.metadata.clone(),
        _ => asset.original.clone(),
    }
}

/// Store the blob `role` of `asset` and ledger its custody, as a session does before it asks the
/// index. Returns the upload it is of.
async fn take_custody(server: &Server, asset: &Asset, role: BlobRole) -> String {
    let bytes = bytes_of(asset, role);
    server.store(&bytes).await;
    let upload_id = Uuid::now_v7().to_string();
    let event = LedgerEvent::Custody {
        upload_id: upload_id.clone(),
        asset_id: asset.asset_id().as_str().to_owned(),
        blob_role: role.as_str().to_owned(),
        content_hash: hash_bytes(&bytes),
        size: bytes.len() as u64,
        manifest_sha256: (role == BlobRole::Provenance).then(|| hash_bytes(&bytes)),
        upload_user_id: alice().to_string(),
        uploader_device: None,
        received_at: crate::store::Clock::now(server.clock.as_ref()).to_string(),
        reannounced: false,
    };
    ledger_event(server, event).await;
    upload_id
}

/// The index records the blob `role` of `asset`. Returns the number it gave the row for it.
async fn index_blob(server: &Server, asset: &Asset, role: BlobRole) -> Option<FeedPosition> {
    use crate::index::{BlobOutcome, BlobRecord};

    let bytes = bytes_of(asset, role);
    let is_record = role == BlobRole::Provenance;
    let blob = BlobRecord {
        role,
        address: address(&bytes),
        size: bytes.len() as u64,
        manifest_sha256: is_record.then(|| hash_bytes(&bytes)),
        amk_version: is_record.then_some(0),
        named: is_record.then(|| NamedBlobs {
            original: Some(address(&asset.original)),
            metadata: Some(address(&asset.metadata)),
        }),
        finalized_at: crate::store::Clock::now(server.clock.as_ref()),
    };
    let outcome = server.index.record_blob(&asset.asset_id(), blob).await;
    let BlobOutcome::Recorded { row, minted } = outcome.expect("decided") else {
        panic!("the row is new");
    };
    minted.and(row.position())
}

/// Ledger the index's answer to `upload_id`.
async fn answer_upload(
    server: &Server,
    asset: &Asset,
    upload_id: String,
    position: Option<FeedPosition>,
) {
    let event = LedgerEvent::Indexed {
        upload_id,
        asset_id: asset.asset_id().as_str().to_owned(),
        sync_seq: position.map(|position| position.owner),
        album_seq: position.map(|position| position.album),
        receipt: None,
    };
    ledger_event(server, event).await;
}

/// Ledger `record` as the ops route does before it asks the index, which then refused it or never
/// answered: an op with no recorded position.
async fn ledger_unanswered(server: &Server, asset: &Asset, record: &[u8]) {
    server.store(record).await;
    let signed = manifest::parse_valid(record).expect("a record").core.action;
    let action = op_token(signed).unwrap_or(OpAction::MetadataUpdate.as_str());
    server
        .ledger
        .append(
            &OwnerId::new(alice().to_string()),
            LedgerEvent::Lifecycle {
                asset_id: asset.asset_id().as_str().to_owned(),
                action: action.to_owned(),
                manifest_hash: Some(hash_bytes(record)),
                sync_seq: None,
                album_seq: None,
                terms: (signed == Action::Delete).then(alices_terms),
            },
            at(),
            server.signer.as_ref(),
        )
        .await
        .expect("ledgered");
}

/// Re-announce every record of `chain` in turn.
async fn announce_all(server: &Server, chain: &[Vec<u8>]) {
    for record in chain {
        server.store(record).await;
        let answer = server.reannounce(alice(), record).await;
        assert!(matches!(answer, Answer::Restored { .. }), "{answer:?}");
    }
}

/// The op that applies `record`, a checkpoint judged against `row`.
async fn checkpoint_op(server: &Server, row: &AssetRow, record: &[u8]) -> LifecycleOp {
    use crate::upload::checkpoint::judge;

    let manifest = manifest::parse_valid(record).expect("a record");
    let checkpoint = manifest.core.checkpoint.as_ref().expect("a checkpoint");
    let verdict = judge(&server.upload, row, &manifest, checkpoint)
        .await
        .expect("decided");
    let Verdict::Releases(releases) = verdict else {
        panic!("it is accepted: {verdict:?}");
    };
    LifecycleOp {
        asset_id: row.asset_id.clone(),
        owner_id: row.owner_id.clone(),
        album_id: row.album_id.clone(),
        action: OpAction::MetadataUpdate,
        manifest_hash: hash_bytes(record),
        prior_provenance_hash: manifest.core.prior_provenance_hash,
        amk_version: 0,
        provenance: OpBlob {
            address: address(record),
            size: record.len() as u64,
        },
        metadata: None,
        original: None,
        releases: Some(releases),
        retention_until: None,
        terms: alices_terms(),
        at: at(),
    }
}

/// The ops route ledgers a checkpoint before the index can refuse it. One the index refused has
/// released nothing, so a rebuild keeps every record it names, and the owner's next checkpoint is
/// still taken on the rebuilt row. The refused one is in no chain, so nothing refers to it.
#[tokio::test]
async fn a_rebuild_keeps_the_records_of_a_checkpoint_the_index_never_took() {
    let server = Server::new();
    let asset = Asset::new("checkpoint-refused");
    asset.hold(&server).await;
    let (mut chain, refused) = checkpointed(&asset, 3);
    announce_all(&server, &chain).await;
    ledger_unanswered(&server, &asset, &refused).await;
    let mut next = asset.core(Action::MetadataUpdate, chain.last().map(|r| hash_bytes(r)));
    next.timestamp = "2026-01-01T00:01:00Z".to_owned();
    chain.push(asset.record(next));
    announce_all(&server, &chain[4..]).await;

    let index = server.rebuilt().await;
    let rebuilt = row_of(&index, &asset).await;
    assert_eq!(rebuilt.chain_head, Some(hash_bytes(&chain[4])));
    for record in &chain {
        let references = index.reference_count(&address(record)).await;
        assert_eq!(references.expect("counted"), 1, "a record is collectable");
    }

    let mut later = checkpoint_core(&asset, &chain);
    later.timestamp = "2026-01-01T00:02:00Z".to_owned();
    let later = asset.record(later);
    let op = checkpoint_op(&server, &rebuilt, &later).await;
    let outcome = index.apply_op(op).await.expect("decided");
    assert!(matches!(outcome, OpOutcome::Applied { .. }), "{outcome:?}");
    let row = row_of(&index, &asset).await;
    assert_eq!(row.superseded, [address(&chain[0])]);
}

/// A checkpoint nothing answered for is replayed when it stands for the head reached, and a rebuild
/// lets go of nothing for it: the store may hold what an index under a hold kept.
#[tokio::test]
async fn an_unrecorded_checkpoint_is_replayed_and_releases_nothing() {
    let server = Server::new();
    let asset = Asset::new("checkpoint-crashed");
    asset.hold(&server).await;
    let (chain, checkpoint) = checkpointed(&asset, 3);
    // The index was two records behind the run's end, so the checkpoint does not name its head as
    // the record before.
    announce_all(&server, &chain[..2]).await;
    ledger_unanswered(&server, &asset, &checkpoint).await;

    let rebuilt = row_of(&*server.rebuilt().await, &asset).await;
    assert_eq!(rebuilt.chain_head, Some(hash_bytes(&checkpoint)));
    assert_eq!(
        rebuilt.superseded,
        [address(&chain[0]), address(&chain[1])],
        "what it stands for is kept"
    );
}

/// A checkpoint nothing answered for says nothing about what the index took after it. Another device
/// brings the row through the rest of the run, so the rebuilt row holds that and not the checkpoint.
#[tokio::test]
async fn the_rest_of_a_run_outlives_an_unanswered_checkpoint() {
    let server = Server::new();
    let asset = Asset::new("checkpoint-then-its-run");
    asset.hold(&server).await;
    let (mut chain, checkpoint) = checkpointed(&asset, 3);
    announce_all(&server, &chain[..2]).await;
    ledger_unanswered(&server, &asset, &checkpoint).await;
    let mut next = asset.core(Action::MetadataUpdate, chain.last().map(|r| hash_bytes(r)));
    next.timestamp = "2026-01-01T00:01:00Z".to_owned();
    chain.push(asset.record(next));
    announce_all(&server, &chain[2..]).await;

    let live = row_of(&server.index, &asset).await;
    let rebuilt = row_of(&*server.rebuilt().await, &asset).await;
    assert_eq!(rebuilt.chain_head, Some(hash_bytes(&chain[4])));
    assert_eq!(rebuilt.superseded, live.superseded);
}

/// The same with a delete as the late record: the asset is in the trash, as it is live.
#[tokio::test]
async fn a_late_delete_outlives_an_unanswered_checkpoint() {
    let server = Server::new();
    let asset = Asset::new("checkpoint-then-its-delete");
    asset.hold(&server).await;
    let (chain, checkpoint) = moved(
        &asset,
        &[Action::MetadataUpdate, Action::Delete, Action::TrashRestore],
    );
    announce_all(&server, &chain[..2]).await;
    ledger_unanswered(&server, &asset, &checkpoint).await;
    announce_all(&server, &chain[2..3]).await;

    let live = row_of(&server.index, &asset).await;
    assert_eq!(live.state, AssetState::Tombstoned);
    let rebuilt = row_of(&*server.rebuilt().await, &asset).await;
    assert_eq!(rebuilt.chain_head, live.chain_head);
    assert_eq!(rebuilt.state, AssetState::Tombstoned);
    assert_eq!(rebuilt.retention_until, live.retention_until);
    assert_eq!(rebuilt.superseded, live.superseded);
}

/// A checkpoint that leaves out a record its run links to was judged stale. A replay that finds it
/// in a ledger neither follows it nor takes the asset out of the trash for it.
#[tokio::test]
async fn a_replay_never_follows_a_checkpoint_that_leaves_a_record_out() {
    let server = Server::new();
    let asset = Asset::new("checkpoint-gap");
    asset.hold(&server).await;
    let (chain, _) = moved(&asset, &[Action::MetadataUpdate, Action::Delete]);
    announce_all(&server, &chain).await;
    let mut gap = checkpoint_core(&asset, &chain);
    let replaced = &mut gap.checkpoint.as_mut().expect("a checkpoint").replaced;
    replaced.remove(0);
    ledger_unanswered(&server, &asset, &asset.record(gap)).await;

    let live = row_of(&server.index, &asset).await;
    let rebuilt = row_of(&*server.rebuilt().await, &asset).await;
    assert_eq!(rebuilt.chain_head, live.chain_head);
    assert_eq!(rebuilt.state, AssetState::Tombstoned);
}

/// A held row that is behind keeps the later records of the run too, which only the store had, and
/// so does a rebuild.
#[tokio::test]
async fn a_hold_keeps_the_records_the_row_had_not_reached() {
    let server = Server::new();
    let asset = Asset::new("checkpoint-held-behind");
    asset.hold(&server).await;
    let (chain, checkpoint) = checkpointed(&asset, 3);
    announce_all(&server, &chain[..2]).await;
    for record in &chain[2..] {
        server.store(record).await;
    }
    let hold = Some(crate::index::ServingHold::LegalHold);
    let held = server.index.set_hold(&asset.asset_id(), hold).await;
    held.expect("held");
    announce_all(&server, &[checkpoint]).await;

    let live = row_of(&server.index, &asset).await;
    let whole: Vec<ContentAddress> = chain.iter().map(|record| address(record)).collect();
    assert_eq!(live.superseded, whole);
    let rebuilt = row_of(&*server.rebuilt().await, &asset).await;
    assert_eq!(rebuilt.superseded, whole);
}

/// The index came back from a backup without a restore that the server had received in time. The
/// owner ledger still says when, so the re-announced restore wins over the delete it undoes. One
/// first received after the window is refused, whatever its device signed as its time.
#[tokio::test]
async fn a_restore_received_in_time_is_taken_after_the_window() {
    for in_time in [true, false] {
        let server = Server::new();
        let asset = Asset::new("restored-in-time");
        asset.hold(&server).await;
        let (chain, _) = moved(&asset, &[Action::Delete, Action::TrashRestore]);
        announce_all(&server, &chain[..2]).await;
        if in_time {
            ledger_unanswered(&server, &asset, &chain[2]).await;
        }
        server
            .clock
            .advance(jiff::SignedDuration::from_hours(24 * 90));
        server.store(&chain[2]).await;

        // The refused attempt is ledgered too, so the second is judged by when that one came.
        for _ in 0..2 {
            let answer = server.reannounce(alice(), &chain[2]).await;
            assert_eq!(
                matches!(answer, Answer::Refused { .. }),
                !in_time,
                "{answer:?}"
            );
        }
        let row = row_of(&server.index, &asset).await;
        let state = if in_time {
            AssetState::Visible
        } else {
            AssetState::Tombstoned
        };
        assert_eq!(row.state, state);
    }
}

/// A request reads an owner's ledger once, whatever it asks of it: a later entry is not seen.
#[tokio::test]
async fn one_request_reads_an_owners_ledger_once() {
    let server = Server::new();
    let asset = Asset::new("read-once");
    let (chain, _) = moved(&asset, &[Action::Delete, Action::TrashRestore]);
    ledger_unanswered(&server, &asset, &chain[2]).await;
    let owner = OwnerId::new(alice().to_string());
    let received = FirstReceived::default();
    let first = async |received: &FirstReceived, record: &[u8]| {
        received
            .of(
                server.ledger.as_ref(),
                &owner,
                &asset.asset_id(),
                hash_bytes(record),
            )
            .await
            .expect("read")
    };
    assert_eq!(first(&received, &chain[2]).await, Some(at()));
    let another = asset.after(&chain[0], Action::TrashRestore);
    ledger_unanswered(&server, &asset, &another).await;
    assert_eq!(first(&received, &another).await, None);
    assert_eq!(first(&FirstReceived::default(), &another).await, Some(at()));
}

/// The ledger holds no holds, so a rebuild cannot tell that one kept a released record. It keeps
/// every one the store still has.
#[tokio::test]
async fn a_rebuild_keeps_what_a_hold_kept() {
    let server = Server::new();
    let asset = Asset::new("checkpoint-held");
    asset.hold(&server).await;
    let (chain, checkpoint) = checkpointed(&asset, 3);
    announce_all(&server, &chain).await;
    server
        .index
        .set_hold(
            &asset.asset_id(),
            Some(crate::index::ServingHold::LegalHold),
        )
        .await
        .expect("held");
    announce_all(&server, &[checkpoint]).await;
    let live = row_of(&server.index, &asset).await;
    assert_eq!(live.superseded.len(), 4, "the hold keeps them all");

    let rebuilt = row_of(&*server.rebuilt().await, &asset).await;
    assert_eq!(rebuilt.superseded, live.superseded);
}

/// A checkpoint over a create and `moves`, each `after` the one before.
fn moved(asset: &Asset, moves: &[Action]) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut chain = vec![asset.create()];
    for action in moves {
        chain.push(asset.after(chain.last().expect("a create"), *action));
    }
    let checkpoint = asset.record(checkpoint_core(asset, &chain));
    (chain, checkpoint)
}

/// An index that is behind at a delete, whose restore the checkpoint also stands for, brings the
/// live photo back, whether or not the restore is still in the store and however late it is.
#[tokio::test]
async fn an_index_behind_at_a_replaced_delete_brings_the_asset_back() {
    for (name, restore_held) in [("held", true), ("gone", false)] {
        let server = Server::new();
        let asset = Asset::new(name);
        asset.hold(&server).await;
        let (chain, checkpoint) = moved(
            &asset,
            &[Action::Delete, Action::TrashRestore, Action::MetadataUpdate],
        );
        announce_all(&server, &chain[..2]).await;
        let row = row_of(&server.index, &asset).await;
        assert_eq!(row.state, AssetState::Tombstoned);
        if restore_held {
            server.store(&chain[2]).await;
            server.store(&chain[3]).await;
        }
        // The window of the delete closed long ago; the purge has not run yet.
        server
            .clock
            .advance(jiff::SignedDuration::from_hours(24 * 90));

        let answer = server.reannounce(alice(), &checkpoint).await;
        assert!(matches!(answer, Answer::Restored { .. }), "{answer:?}");
        let row = row_of(&server.index, &asset).await;
        assert_eq!(row.state, AssetState::Visible);
        assert_eq!(row.retention_until, None, "nothing is left to purge by");
        assert_eq!(row.superseded, [address(&chain[0])]);
        let rebuilt = row_of(&*server.rebuilt().await, &asset).await;
        assert_eq!(rebuilt.state, AssetState::Visible);
        assert_eq!(rebuilt.retention_until, None);
    }
}

/// A run that ends in the trash is refused wherever the row stands in it, and leaves the row alone.
#[tokio::test]
async fn a_checkpoint_never_brings_a_trashed_asset_back() {
    for (name, moves, held) in [
        ("whole", &[Action::Delete][..], 2),
        ("whole-later", &[Action::Delete, Action::MetadataUpdate], 3),
        (
            "behind",
            &[Action::Delete, Action::TrashRestore, Action::Delete],
            3,
        ),
        (
            "behind-at-the-first-delete",
            &[Action::Delete, Action::TrashRestore, Action::Delete],
            2,
        ),
    ] {
        let server = Server::new();
        let asset = Asset::new(name);
        asset.hold(&server).await;
        let (chain, checkpoint) = moved(&asset, moves);
        for record in &chain {
            server.store(record).await;
        }
        announce_all(&server, &chain[..held]).await;
        let before = row_of(&server.index, &asset).await;
        assert_eq!(
            server.reannounce(alice(), &checkpoint).await,
            Answer::Refused {
                asset: Some(asset.asset_id()),
                refusal: Refusal::Malformed,
            },
            "{name}"
        );
        assert_eq!(row_of(&server.index, &asset).await, before, "{name}");
    }
}

/// The delete is the row's head and the store has lost its bytes: the row's own state still says
/// that the asset is in the trash.
#[tokio::test]
async fn an_unreadable_delete_at_the_head_still_keeps_the_asset_in_the_trash() {
    use crate::upload::checkpoint::judge;

    let server = Server::new();
    let asset = Asset::new("delete-gone");
    asset.hold(&server).await;
    let (chain, checkpoint) = moved(&asset, &[Action::Delete]);
    announce_all(&server, &chain).await;
    server
        .blobs
        .remove(&address(&chain[1]))
        .await
        .expect("lost");
    let row = row_of(&server.index, &asset).await;
    let manifest = manifest::parse_valid(&checkpoint).expect("a record");
    let run = manifest.core.checkpoint.as_ref().expect("a checkpoint");
    assert!(matches!(
        judge(&server.upload, &row, &manifest, run)
            .await
            .expect("decided"),
        Verdict::Refused(_)
    ));
}

/// A record the store has lost, or that a rebuild left out of the row, does not refuse the owner's
/// checkpoint: it is taken, and what cannot be judged stays referenced. With the create or the kept
/// record before the run gone, that is every record.
#[tokio::test]
async fn a_lost_record_never_refuses_the_owners_checkpoint() {
    for (lost, dropped, released) in [
        (2, false, &[1, 3][..]),
        (3, false, &[1, 2]),
        (2, true, &[1, 3]),
        (0, false, &[]),
        (0, true, &[]),
    ] {
        let server = Server::new();
        let asset = Asset::new("lost-record");
        asset.hold(&server).await;
        let (chain, checkpoint) = checkpointed(&asset, 3);
        announce_all(&server, &chain).await;
        let mut row = row_of(&server.index, &asset).await;
        server
            .blobs
            .remove(&address(&chain[lost]))
            .await
            .expect("lost");
        if dropped {
            row.superseded.retain(|held| *held != address(&chain[lost]));
        }
        let op = checkpoint_op(&server, &row, &checkpoint).await;
        let expected: Vec<ContentAddress> =
            released.iter().map(|at| address(&chain[*at])).collect();
        assert_eq!(op.releases.expect("it is judged").records, expected);
    }
}

/// A lost row says neither that the index had let go of the replaced records nor that no hold kept
/// them. The restored row names those the store still has, and a rebuild makes the same row.
#[tokio::test]
async fn a_lost_row_comes_back_with_the_replaced_records_still_stored() {
    let server = Server::new();
    let asset = Asset::new("checkpoint-lost-row");
    asset.hold(&server).await;
    let (chain, checkpoint) = checkpointed(&asset, 3);
    for at in [0, 1, 3] {
        server.store(&chain[at]).await;
    }
    let head = asset.after(&checkpoint, Action::DerivativeAdd);
    server.store(&checkpoint).await;
    server.store(&head).await;
    let answer = server.reannounce(alice(), &head).await;
    assert!(matches!(answer, Answer::Restored { .. }), "{answer:?}");
    let row = row_of(&server.index, &asset).await;
    let kept = [&chain[0], &chain[1], &chain[3], &checkpoint].map(|record| address(record));
    assert_eq!(row.superseded, kept);
    assert!(!scrub_classes(&server).await.contains(&"chain_broken"));
    let rebuilt = row_of(&*server.rebuilt().await, &asset).await;
    assert_eq!(rebuilt.superseded, row.superseded);
    assert_eq!(rebuilt.chain_head, row.chain_head);

    let trashed = Asset::new("checkpoint-lost-trash");
    trashed.hold(&server).await;
    let (chain, checkpoint) = moved(&trashed, &[Action::Delete]);
    for record in chain.iter().chain([&checkpoint]) {
        server.store(record).await;
    }
    assert_eq!(
        server.reannounce(alice(), &checkpoint).await,
        Answer::Refused {
            asset: Some(trashed.asset_id()),
            refusal: Refusal::Malformed,
        }
    );
}
