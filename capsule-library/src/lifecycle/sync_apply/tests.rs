use capsule_core::cbor;
use capsule_core::crypto::encryption::blob_commitment;
use capsule_core::crypto::keys::AmkVersion;
use capsule_core::crypto::signed_kind::SignedKind;
use capsule_core::search::compile::NameKind;
use tempfile::TempDir;

use super::*;
use crate::lifecycle::fast_workspace;
use crate::lifecycle::search::SearchScope;

/// The three byte strings a feed entry carries for one asset, exactly as `upload_bundle`
/// puts them on the wire.
pub(in crate::lifecycle) struct Wire {
    /// The **provenance blob**: the canonical CBOR of the chain head record, taken
    /// straight off `UploadBundle::provenance_blob` so these fixtures cannot drift from
    /// what the push ladder actually uploads.
    pub(in crate::lifecycle) manifest_cbor: Vec<u8>,
    pub(in crate::lifecycle) metadata_blob: Vec<u8>,
    pub(in crate::lifecycle) ciphertext: Vec<u8>,
}

/// A workspace holding one imported asset, plus that asset's wire bytes.
fn seeded(lib: &TempDir, src: &TempDir) -> (Workspace, Uuid, Uuid, Wire) {
    let img = src.path().join("photo.jpg");
    std::fs::write(&img, b"\xFF\xD8\xFF sync-apply bytes").unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let asset = ws.import_asset(album, &img).unwrap();

    let bundle = ws.upload_bundle(&asset).unwrap();
    let wire = Wire {
        manifest_cbor: bundle.provenance_blob.clone(),
        metadata_blob: bundle.metadata_blob.clone(),
        ciphertext: bundle.original.to_vec().unwrap(),
    };
    (ws, album, asset, wire)
}

pub(in crate::lifecycle) fn entry(
    album: Uuid,
    wire: &Wire,
    head: Option<Hash32>,
) -> RemoteEntry<'_> {
    RemoteEntry {
        album_id: album,
        manifest_cbor: &wire.manifest_cbor,
        metadata_blob: &wire.metadata_blob,
        original_ciphertext: &wire.ciphertext,
        local_chain_head: head,
    }
}

/// The happy path: a signed create entry arriving at a catalog that has never seen the
/// asset verifies through the chokepoint and yields facts the caller can upsert — the
/// decrypted sidecar included, and a chain head to feed back next time.
#[test]
fn unseen_entry_verifies_and_yields_facts() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, asset, wire) = seeded(&lib, &src);

    let outcome = ws.apply_remote_entry(entry(album, &wire, None)).unwrap();
    let facts = outcome
        .facts()
        .expect("a create into an unseen catalog applies");
    assert_eq!(facts.asset_id, asset);
    assert_eq!(facts.album_id, album);
    assert_eq!(facts.amk_version, 1);
    assert_eq!(facts.action, Action::Create);
    assert_eq!(facts.created_by_device, ws.device_id());
    // The metadata blob really was opened: the sidecar's own identity fields survived.
    let sidecar = facts.sidecar.as_ref().expect("a create carries metadata");
    assert_eq!(sidecar.uuid, asset);
    assert_eq!(sidecar.content_type, "image/jpeg");
    assert!(sidecar.signature.is_some());
}

/// A **tombstone** — a `delete`, which mints no metadata blob — is a fully-verified entry
/// that applies with no sidecar. Treating its absent blob as a binding failure would
/// quarantine every deletion the feed delivers, so this pins the branch.
#[test]
fn a_delete_tombstone_applies_without_a_sidecar() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album, asset, _create) = seeded(&lib, &src);

    // Author the deletion locally, then replay its head manifest as a feed entry.
    ws.soft_delete(&asset, 30).unwrap();
    let records = ws.asset(&asset).unwrap().chain.records();
    let create_head = records[0].record_hash();
    // The feed serves the head record's canonical CBOR; an upload bundle carries the create.
    let head_cbor = cbor::to_canonical_vec(records.last().unwrap()).unwrap();
    let bundle = ws.upload_bundle(&asset).unwrap();
    let wire = Wire {
        manifest_cbor: head_cbor,
        // A tombstone carries no metadata blob on the wire.
        metadata_blob: Vec::new(),
        ciphertext: bundle.original.to_vec().unwrap(),
    };

    let outcome = ws
        .apply_remote_entry(entry(album, &wire, Some(create_head)))
        .unwrap();
    let facts = outcome.facts().expect("a tombstone applies");
    assert_eq!(facts.action, Action::Delete);
    assert!(
        facts.sidecar.is_none(),
        "an action that mints no metadata blob yields no sidecar"
    );
    // It still chains: the head it establishes is what the catalog persists next.
    assert_ne!(facts.provenance_head, create_head);
}

/// The same entry replayed against a catalog that already holds the asset is refused as a
/// replay — the chain-head parameter is load-bearing, not decorative.
#[test]
fn replayed_create_is_quarantined() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, _asset, wire) = seeded(&lib, &src);

    let head = ws
        .apply_remote_entry(entry(album, &wire, None))
        .unwrap()
        .facts()
        .expect("first application succeeds")
        .provenance_head;

    assert_eq!(
        ws.apply_remote_entry(entry(album, &wire, Some(head)))
            .unwrap(),
        SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(RejectReason::Replayed))
    );
}

/// Tampering with any of the byte strings quarantines with a *named* reason, and never with
/// an `Err` — one hostile row must not abort a sync.
#[test]
fn tampered_entries_quarantine_with_named_reasons() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, _asset, wire) = seeded(&lib, &src);

    // Garbage manifest bytes.
    let garbage = Wire {
        manifest_cbor: b"not cbor at all".to_vec(),
        metadata_blob: wire.metadata_blob.clone(),
        ciphertext: wire.ciphertext.clone(),
    };
    assert!(matches!(
        ws.apply_remote_entry(entry(album, &garbage, None)).unwrap(),
        SyncApplyOutcome::Quarantined(QuarantineReason::MalformedManifest(_))
    ));

    // Flipped ciphertext: the chokepoint's content-integrity step refuses it.
    let mut flipped = wire.ciphertext.clone();
    flipped[0] ^= 0xFF;
    let tampered = Wire {
        manifest_cbor: wire.manifest_cbor.clone(),
        metadata_blob: wire.metadata_blob.clone(),
        ciphertext: flipped,
    };
    assert_eq!(
        ws.apply_remote_entry(entry(album, &tampered, None))
            .unwrap(),
        SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(
            RejectReason::CiphertextHashMismatch
        ))
    );

    // Flipped metadata blob: the binding's content-address half refuses it.
    let mut blob = wire.metadata_blob.clone();
    let last = blob.len() - 1;
    blob[last] ^= 0xFF;
    let unbound = Wire {
        manifest_cbor: wire.manifest_cbor.clone(),
        metadata_blob: blob,
        ciphertext: wire.ciphertext.clone(),
    };
    assert_eq!(
        ws.apply_remote_entry(entry(album, &unbound, None)).unwrap(),
        SyncApplyOutcome::Quarantined(QuarantineReason::Binding(BindingReject::BlobHashMismatch))
    );

    // An album this workspace holds no keys for is "cannot adjudicate", not "rejected".
    let foreign = Uuid::now_v7();
    assert_eq!(
        ws.apply_remote_entry(entry(foreign, &wire, None)).unwrap(),
        SyncApplyOutcome::Quarantined(QuarantineReason::UnknownAlbum(foreign))
    );
}

/// What an entry waits for is read from its record alone: an album this library does not have, or
/// the key of an epoch it was never given. A record that is refused for good waits for nothing.
#[test]
fn an_entry_waits_for_its_album_or_its_key_and_a_bad_one_for_nothing() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, album, _asset, wire) = seeded(&lib, &src);
    let record = &wire.manifest_cbor;
    assert_eq!(ws.waiting_for(album, record).unwrap(), None);
    let foreign = Uuid::now_v7();
    assert_eq!(
        ws.waiting_for(foreign, record).unwrap(),
        Some(SyncApplyOutcome::Quarantined(
            QuarantineReason::UnknownAlbum(foreign)
        ))
    );
    assert_eq!(ws.waiting_for(album, b"no record").unwrap(), None);
    let mut forged = ProvenanceRecord::decode(record).unwrap();
    forged.manifest.core.plaintext_size += 1;
    let forged = cbor::to_canonical_vec(&forged).unwrap();
    assert_eq!(ws.waiting_for(album, &forged).unwrap(), None);

    // A member who joined later has the album from epoch 2 on.
    ws.rotate_epoch(album, &crate::lifecycle::FeedRecords::default())
        .unwrap();
    crate::lifecycle::backup::tests::hold_only(&mut ws, album, &[2]);
    let no_key = SyncApplyOutcome::Pending(PendingReason::AmkNotYetLocal);
    assert_eq!(ws.waiting_for(album, record).unwrap(), Some(no_key));
}

/// **The encoding the whole chain rests on.** The bytes the push ladder uploads as the
/// `provenance` blob — and therefore the bytes the feed serves back as `manifest_cbor` —
/// are the canonical CBOR of the head record, whose digest is by definition
/// `record_hash()`.
///
/// That equality is the entire reason the encoding is not a free choice: the server's chain
/// head is the SHA-256 of the blob's bytes, and a client's next `prior_provenance_hash` is
/// `record_hash()`. Encode the bare manifest instead and the two are different numbers, so
/// no lifecycle op can ever chain onto a synced asset.
#[test]
fn the_provenance_blob_is_the_canonical_record_and_hashes_to_the_chain_head() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, _album, asset, wire) = seeded(&lib, &src);

    let head = ws
        .asset(&asset)
        .unwrap()
        .chain
        .records()
        .last()
        .unwrap()
        .clone();
    assert_eq!(
        capsule_core::crypto::hash::hash_bytes(&wire.manifest_cbor),
        head.record_hash(),
        "the blob's digest is the value a later op's prior_provenance_hash must equal"
    );

    let decoded: ProvenanceRecord = cbor::from_slice(&wire.manifest_cbor).unwrap();
    assert_eq!(
        decoded, head,
        "the wire bytes round-trip to the head record"
    );
    // "The signed bytes are the served bytes" survives the wrapper: canonical CBOR is
    // deterministic, so the manifest that comes back out of the record encodes to exactly
    // the bytes the manifest encodes to on its own — the wrapper carries it, it does not
    // re-author it. That the signatures over those bytes still verify is
    // `unseen_entry_verifies_and_yields_facts`, through `verify_asset`.
    assert_eq!(
        cbor::to_canonical_vec(&decoded.manifest).unwrap(),
        cbor::to_canonical_vec(&head.manifest).unwrap(),
    );
}

/// The record's `prior_provenance_hash` and its manifest's must agree — provenance.md calls
/// them "a checked invariant, not trusted redundancy". Only the manifest's copy is signed,
/// so a divergence is refused rather than resolved in either direction.
#[test]
fn a_record_whose_mirror_diverges_is_quarantined() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, _asset, wire) = seeded(&lib, &src);

    let mut record: ProvenanceRecord = cbor::from_slice(&wire.manifest_cbor).unwrap();
    assert_eq!(record.prior_provenance_hash, None, "a create has no prior");
    // A prior the signed manifest does not carry: the unsigned copy claims a chain
    // position the signed one denies.
    record.prior_provenance_hash = Some(Hash32::from_bytes([0x11; 32]));

    let forged = Wire {
        manifest_cbor: cbor::to_canonical_vec(&record).unwrap(),
        metadata_blob: wire.metadata_blob.clone(),
        ciphertext: wire.ciphertext.clone(),
    };
    assert!(
        matches!(
            ws.apply_remote_entry(entry(album, &forged, None)).unwrap(),
            SyncApplyOutcome::Quarantined(QuarantineReason::MalformedManifest(_))
        ),
        "a divergent mirror is malformed, not applied"
    );
}

/// Publish a second device of the same account and make it this workspace's signer — the
/// laptop to the creator's phone.
fn become_second_device(ws: &mut Workspace) -> Uuid {
    use capsule_core::crypto::keys::{DeviceEntry, HybridSigningKey};

    let second = Uuid::from_u128(0xD2);
    let dsk = HybridSigningKey::from_seed_bytes(&[31; 32], &[32; 32]);
    let mut core = ws.directory.core.clone();
    core.directory_version += 1;
    core.devices.push(DeviceEntry {
        device_id: second,
        dsk_public: dsk.verifying_key(),
        dek_public: None,
        added_at: "2020-01-01T00:00:00Z".into(),
        revoked_at: None,
        unknown: Default::default(),
    });
    ws.directory = core.sign(&ws.account.user_ik);
    ws.account.device.device_id = second;
    ws.device_signer = std::sync::Arc::new(dsk);
    second
}

/// Sign `core` with this workspace's current device and the album's write-tier key, and
/// wrap it as the record the feed would serve.
fn signed_record(
    ws: &Workspace,
    album: Uuid,
    core: capsule_core::crypto::provenance::ManifestCore,
) -> ProvenanceRecord {
    let keys = ws.album(&album).unwrap();
    let manifest = core
        .sign(ws.device_signer.as_ref(), keys.write_tier_signer().unwrap())
        .unwrap();
    let (asset_id, prior) = (manifest.core.file_id, manifest.core.prior_provenance_hash);
    ProvenanceRecord::new(asset_id, manifest, prior)
}

/// The sealed sidecar is signed by the device its record names (`keys` I5). One signed by the
/// identity key, by a device that did not write the record, or naming no author is quarantined,
/// although the record that binds it verifies. So is one that names another prior record (P3).
#[test]
fn a_sidecar_not_written_with_its_record_is_quarantined() {
    use capsule_core::crypto::encryption::seal_metadata_blob;
    use capsule_core::crypto::keys::HybridSigningKey;

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album, asset, wire) = seeded(&lib, &src);
    let first = ws.author();
    let first_dsk = ws.account.device.dsk.clone();
    become_second_device(&mut ws);
    let core = cbor::from_slice::<ProvenanceRecord>(&wire.manifest_cbor)
        .unwrap()
        .manifest
        .core;
    let signed = ws.asset(&asset).unwrap().sidecar.clone();
    let amk = Amk::from_bytes(ws.album(&album).unwrap().amks[&1]);
    let verdict = |sidecar: &SidecarV1| {
        let (blob, _) = seal_metadata_blob(
            &amk,
            &asset,
            &sidecar.to_canonical_vec(),
            &mut capsule_core::crypto::encryption::Spent::new(AmkVersion(1)),
        )
        .unwrap();
        // The second device writes the record, whoever signed the sidecar.
        let mut core = core.clone();
        core.created_by_device = ws.device_id();
        core.metadata_blob_hash = Some(blob_ciphertext_hash(&blob));
        core.metadata_key_commitment = blob_commitment(&blob);
        let wire = Wire {
            manifest_cbor: cbor::to_canonical_vec(&signed_record(&ws, album, core)).unwrap(),
            metadata_blob: blob,
            ciphertext: wire.ciphertext.clone(),
        };
        ws.apply_remote_entry(entry(album, &wire, None)).unwrap()
    };
    let resigned = |by: Author, key: &dyn capsule_core::crypto::keys::Signer| {
        let mut sidecar = signed.clone();
        sidecar.sign(by, key).unwrap();
        sidecar
    };

    assert!(
        verdict(&resigned(ws.author(), ws.device_signer()))
            .facts()
            .is_some(),
        "the control: the record's own device signed it"
    );
    let mut newer = signed.clone();
    newer.sidecar_schema = SIDECAR_SCHEMA_V1 + 1;
    newer.sign(ws.author(), ws.device_signer()).unwrap();
    assert_eq!(
        verdict(&newer),
        SyncApplyOutcome::Quarantined(QuarantineReason::NewerVersion(NewerVersion::Sidecar(2))),
        "a sidecar of a later schema is held, not called malformed"
    );
    let mut anonymous = resigned(ws.author(), ws.device_signer());
    anonymous.signed_by_device = None;
    for refused in [
        resigned(first, &first_dsk),
        resigned(ws.author(), &ws.account.user_ik),
        resigned(ws.author(), &HybridSigningKey::generate()),
        anonymous,
    ] {
        assert_eq!(
            verdict(&refused),
            SyncApplyOutcome::Quarantined(QuarantineReason::SidecarSignature)
        );
    }

    // Signed by the right device, but written after another record than this create.
    let mut stray = signed.clone();
    stray.provenance_chain_hash = Some(Hash32([7; 32]));
    stray.sign(ws.author(), ws.device_signer()).unwrap();
    assert_eq!(
        verdict(&stray),
        SyncApplyOutcome::Quarantined(QuarantineReason::Binding(BindingReject::ChainLinkMismatch))
    );
}

/// **A chain an old client already wrote** (issue #475): the creator's device imports, a
/// second device of the same account deletes, and the pre-fix `sign_lifecycle` attributed
/// that delete to the creator while signing with the second device.
///
/// The decision this pins (provenance.md § Legacy Inherited-Device Records): the record is
/// quarantined in place — never accepted, never re-signed — under a signal distinct from a
/// forgery, and the rest of the chain stalls behind it as `ForgedChain` whose
/// `prior_provenance_hash` names the stalled record.
#[test]
fn a_legacy_inherited_device_chain_stalls_with_a_distinct_signal() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album, asset, create) = seeded(&lib, &src);
    let creator = ws.device_id();

    // The receiving catalog holds the create.
    let create_head = ws
        .apply_remote_entry(entry(album, &create, None))
        .unwrap()
        .facts()
        .expect("the create applies")
        .provenance_head;

    // The second device deletes; a fixed client names itself. Rewrite that record as the
    // old client wrote it: the creator inherited as author, the second device still signing.
    let second = become_second_device(&mut ws);
    ws.soft_delete(&asset, 30).unwrap();
    let mut legacy_core = ws
        .asset(&asset)
        .unwrap()
        .chain
        .records()
        .last()
        .unwrap()
        .manifest
        .core
        .clone();
    assert_eq!(legacy_core.prior_provenance_hash, Some(create_head));
    legacy_core.created_by_device = creator;
    let legacy = signed_record(&ws, album, legacy_core.clone());
    let legacy_hash = legacy.record_hash();
    let legacy_wire = Wire {
        manifest_cbor: cbor::to_canonical_vec(&legacy).unwrap(),
        metadata_blob: Vec::new(),
        ciphertext: create.ciphertext.clone(),
    };

    assert_eq!(
        ws.apply_remote_entry(entry(album, &legacy_wire, Some(create_head)))
            .unwrap(),
        SyncApplyOutcome::Quarantined(QuarantineReason::LegacyInheritedDevice {
            named_device: creator,
            signing_device: second,
            record_hash: legacy_hash,
        }),
        "the legacy record is refused, and named as the legacy defect rather than a forgery"
    );

    // The tail: a correctly attributed restore chained onto the legacy record. The catalog's
    // head never advanced past the create, so it stalls — and it points at the stall.
    let mut tail_core = legacy_core;
    tail_core.action = Action::TrashRestore;
    tail_core.retention_until = None;
    tail_core.prior_provenance_hash = Some(legacy_hash);
    tail_core.created_by_device = second;
    let tail = signed_record(&ws, album, tail_core);
    let tail_wire = Wire {
        manifest_cbor: cbor::to_canonical_vec(&tail).unwrap(),
        metadata_blob: Vec::new(),
        ciphertext: create.ciphertext.clone(),
    };
    assert_eq!(
        ws.apply_remote_entry(entry(album, &tail_wire, Some(create_head)))
            .unwrap(),
        SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(RejectReason::ForgedChain)),
        "nothing behind the stalled record applies"
    );
    assert_eq!(tail.prior_provenance_hash, Some(legacy_hash));

    // A device signature under no published key is still the plain forgery verdict.
    let mut forged = legacy.clone();
    forged.manifest.device_sig =
        capsule_core::crypto::keys::HybridSigningKey::from_seed_bytes(&[66; 32], &[67; 32])
            .sign(SignedKind::AssetManifest, &forged.manifest.signing_bytes());
    let forged_wire = Wire {
        manifest_cbor: cbor::to_canonical_vec(&forged).unwrap(),
        metadata_blob: Vec::new(),
        ciphertext: create.ciphertext.clone(),
    };
    assert_eq!(
        ws.apply_remote_entry(entry(album, &forged_wire, Some(create_head)))
            .unwrap(),
        SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(RejectReason::BadDeviceSig)),
    );
}

/// A record whose `asset_id` is not its manifest's `file_id` is a splice of two assets'
/// history. The manifest still verifies — it is genuinely signed — so nothing downstream
/// would catch it.
#[test]
fn a_record_naming_another_asset_is_quarantined() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, _asset, wire) = seeded(&lib, &src);

    let mut record: ProvenanceRecord = cbor::from_slice(&wire.manifest_cbor).unwrap();
    record.asset_id = Uuid::now_v7();

    let spliced = Wire {
        manifest_cbor: cbor::to_canonical_vec(&record).unwrap(),
        metadata_blob: wire.metadata_blob.clone(),
        ciphertext: wire.ciphertext.clone(),
    };
    assert!(
        matches!(
            ws.apply_remote_entry(entry(album, &spliced, None)).unwrap(),
            SyncApplyOutcome::Quarantined(QuarantineReason::MalformedManifest(_))
        ),
        "a record must name the asset its manifest names"
    );
}

/// The restore read path: a verified entry opens to exactly the bytes that were imported.
#[test]
fn an_applied_entry_opens_to_the_imported_bytes() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, asset, wire) = seeded(&lib, &src);

    match ws.open_remote_original(entry(album, &wire, None)).unwrap() {
        RemoteOriginal::Opened { facts, plaintext } => {
            assert_eq!(facts.asset_id, asset);
            assert_eq!(plaintext, ws.read_plaintext(&asset).unwrap());
        }
        other => panic!("expected the original to open, got {other:?}"),
    }
}

/// An entry that does not apply is handed back as its verdict, and nothing is decrypted:
/// bytes that are not the signed ciphertext, and an album this workspace holds no keys for.
#[test]
fn an_entry_that_does_not_apply_is_refused_without_decrypting() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, _asset, wire) = seeded(&lib, &src);

    let mut flipped = wire.ciphertext.clone();
    flipped[0] ^= 0x01;
    let tampered = Wire {
        manifest_cbor: wire.manifest_cbor.clone(),
        metadata_blob: wire.metadata_blob.clone(),
        ciphertext: flipped,
    };
    assert_eq!(
        ws.open_remote_original(entry(album, &tampered, None))
            .unwrap(),
        RemoteOriginal::Refused(SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(
            RejectReason::CiphertextHashMismatch
        ))),
    );

    let other_lib = TempDir::new().unwrap();
    let keyless = fast_workspace(other_lib.path());
    assert_eq!(
        keyless
            .open_remote_original(entry(album, &wire, None))
            .unwrap(),
        RemoteOriginal::Refused(SyncApplyOutcome::Quarantined(
            QuarantineReason::UnknownAlbum(album)
        )),
    );
}

/// A workspace holding one imported asset of `len` bytes — several STREAM chunks — plus its
/// wire bytes.
fn seeded_large(lib: &TempDir, src: &TempDir, len: usize) -> (Workspace, Uuid, Uuid, Wire) {
    let img = src.path().join("large.jpg");
    let mut bytes = b"\xFF\xD8\xFF".to_vec();
    bytes.extend((0..len).map(|i| (i as u8).wrapping_mul(13)));
    std::fs::write(&img, bytes).unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let asset = ws.import_asset(album, &img).unwrap();
    let bundle = ws.upload_bundle(&asset).unwrap();
    let wire = Wire {
        manifest_cbor: bundle.provenance_blob.clone(),
        metadata_blob: bundle.metadata_blob.clone(),
        ciphertext: bundle.original.to_vec().unwrap(),
    };
    (ws, album, asset, wire)
}

/// A reader that records the largest read it was asked for.
struct WidestRead<R> {
    inner: R,
    widest: usize,
}

impl<R: Read> Read for WidestRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.widest = self.widest.max(buf.len());
        self.inner.read(buf)
    }
}

/// A writer that records the largest write it was handed.
#[derive(Debug, Default, PartialEq)]
struct WidestWrite {
    bytes: Vec<u8>,
    widest: usize,
}

impl Write for WidestWrite {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.widest = self.widest.max(buf.len());
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The streamed open: an original spanning several STREAM chunks is read and written one
/// chunk at a time, and the writer comes back holding exactly the imported bytes.
#[test]
fn a_streamed_original_opens_one_chunk_at_a_time() {
    use capsule_core::crypto::encryption::PLAINTEXT_CHUNK;

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, asset, wire) = seeded_large(&lib, &src, 4 * PLAINTEXT_CHUNK + 17);
    let mut reader = WidestRead {
        inner: wire.ciphertext.as_slice(),
        widest: 0,
    };

    let opened = ws
        .open_remote_original_from(
            entry(album, &wire, None).head(),
            &mut reader,
            WidestWrite::default(),
        )
        .unwrap();
    let RemoteOriginal::Opened { facts, plaintext } = opened else {
        panic!("expected the original to open, got {opened:?}");
    };
    assert_eq!(facts.asset_id, asset);
    assert_eq!(plaintext.bytes, ws.read_plaintext(&asset).unwrap());
    assert!(
        reader.widest <= CIPHERTEXT_CHUNK,
        "read {} bytes at once",
        reader.widest
    );
    assert!(
        plaintext.widest <= PLAINTEXT_CHUNK,
        "wrote {} bytes at once",
        plaintext.widest
    );
}

/// The head's digest is a claim the stream must honour: bytes other than the committed
/// ciphertext are refused with the chokepoint's own verdict, whether a chunk fails
/// authentication first (a flipped byte) or the stream simply ends early (truncation).
#[test]
fn a_stream_that_is_not_the_named_ciphertext_is_refused() {
    use capsule_core::crypto::encryption::PLAINTEXT_CHUNK;

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, _asset, wire) = seeded_large(&lib, &src, 3 * PLAINTEXT_CHUNK);
    let head = entry(album, &wire, None).head();
    let mismatch = RemoteOriginal::Refused(SyncApplyOutcome::Quarantined(
        QuarantineReason::Rejected(RejectReason::CiphertextHashMismatch),
    ));

    let mut flipped = wire.ciphertext.clone();
    flipped[CIPHERTEXT_CHUNK + 5] ^= 0x01;
    let truncated = &wire.ciphertext[..wire.ciphertext.len() - CIPHERTEXT_CHUNK];
    for (what, stream) in [("flipped", flipped.as_slice()), ("truncated", truncated)] {
        assert_eq!(
            ws.open_remote_original_from(head, stream, Vec::new())
                .unwrap(),
            mismatch,
            "{what}"
        );
    }
}

/// Every album member holds the file key, so one can seal another whole file under it whose every
/// tag verifies. Only the signed address tells it apart, and it is refused after its last chunk.
#[test]
fn a_whole_file_sealed_by_another_member_is_refused_though_every_tag_verifies() {
    use capsule_core::crypto::encryption::{decrypt_asset_vec, encrypt_asset_vec_with_prefix};

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, asset, wire) = seeded_large(&lib, &src, 100_000);
    let core = &ws.assets[&asset].chain.records()[0].manifest.core;
    let epoch = core.amk_version.0;
    let file_key = ws.file_key(&ws.albums[&album], epoch, &core.file_id, &core.nonce_prefix);
    let other = vec![7; ws.read_plaintext(&asset).unwrap().len()];
    let (_, swapped) = encrypt_asset_vec_with_prefix(&file_key, core.stream_id(), &other);
    assert_eq!(swapped.len(), wire.ciphertext.len());
    assert_eq!(
        decrypt_asset_vec(&file_key, &core.stream_id(), &swapped).unwrap(),
        other
    );

    assert_eq!(
        ws.open_remote_original_from(entry(album, &wire, None).head(), &swapped[..], Vec::new())
            .unwrap(),
        RemoteOriginal::Refused(SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(
            RejectReason::CiphertextHashMismatch
        )))
    );
}

/// A head whose digest is not the manifest's is refused at the chokepoint, before a byte of
/// the stream is read.
#[test]
fn a_head_naming_other_bytes_is_refused_before_reading() {
    struct Unread;
    impl Read for Unread {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("a refused head reads nothing");
        }
    }

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, _asset, wire) = seeded(&lib, &src);
    let mut head = entry(album, &wire, None).head();
    head.original_ciphertext_hash = hash_bytes(b"some other blob");

    assert_eq!(
        ws.open_remote_original_from(head, Unread, Vec::new())
            .unwrap(),
        RemoteOriginal::Refused(SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(
            RejectReason::CiphertextHashMismatch
        ))),
    );
}

/// A record from a newer writer is quarantined under its own signal — never applied, never
/// reported as malformed, never an `Err` (versioning invariants 3 and 5).
#[test]
fn a_record_of_an_unknown_version_is_quarantined_not_applied() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, _asset, wire) = seeded(&lib, &src);

    let value: ciborium::Value = cbor::from_slice(&wire.manifest_cbor).unwrap();
    let entries = value
        .into_map()
        .unwrap()
        .into_iter()
        .map(|(k, v)| {
            if k.as_text() == Some("version") {
                (k, ciborium::Value::from(2u16))
            } else {
                (k, v)
            }
        })
        .collect();
    let future = Wire {
        manifest_cbor: cbor::value_to_canonical_vec(&ciborium::Value::Map(entries)),
        metadata_blob: wire.metadata_blob.clone(),
        ciphertext: wire.ciphertext.clone(),
    };
    assert_eq!(
        ws.apply_remote_entry(entry(album, &future, None)).unwrap(),
        SyncApplyOutcome::Quarantined(QuarantineReason::NewerVersion(NewerVersion::Record(2)))
    );
}

/// A manifest of a later schema is held as needing an update: never applied, never reported as
/// refused, and the workspace it was offered to is unchanged.
#[test]
fn a_manifest_of_a_newer_schema_is_held_not_applied() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, _asset, wire) = seeded(&lib, &src);

    let record = ProvenanceRecord::decode(&wire.manifest_cbor).unwrap();
    let mut core = record.manifest.core;
    core.version = "asset-manifest/v2".into();
    let future = Wire {
        manifest_cbor: cbor::to_canonical_vec(&signed_record(&ws, album, core)).unwrap(),
        metadata_blob: wire.metadata_blob.clone(),
        ciphertext: wire.ciphertext.clone(),
    };
    assert_eq!(
        ws.apply_remote_entry(entry(album, &future, None)).unwrap(),
        SyncApplyOutcome::Quarantined(QuarantineReason::NewerVersion(NewerVersion::Manifest(2)))
    );
}

/// A manifest whose signed protocol date is past this build's is held the same way, though every
/// field in it reads and every signature verifies.
#[test]
fn a_manifest_of_a_later_protocol_is_held_not_applied() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, _asset, wire) = seeded(&lib, &src);

    let mut core = ProvenanceRecord::decode(&wire.manifest_cbor)
        .unwrap()
        .manifest
        .core;
    core.protocol_version = "2999-01-01".into();
    let future = Wire {
        manifest_cbor: cbor::to_canonical_vec(&signed_record(&ws, album, core)).unwrap(),
        ..wire
    };
    assert_eq!(
        ws.apply_remote_entry(entry(album, &future, None)).unwrap(),
        SyncApplyOutcome::Quarantined(QuarantineReason::NewerVersion(NewerVersion::Protocol(
            jiff::civil::date(2999, 1, 1)
        )))
    );
}

/// A newer writer's manifest that only adds a field applies here: the field is kept, signed
/// over, and the record's hash covers it, so the head a later op chains onto is the served
/// blob's digest.
#[test]
fn a_manifest_with_an_unknown_field_applies_and_keeps_it() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, _asset, wire) = seeded(&lib, &src);

    let record = ProvenanceRecord::decode(&wire.manifest_cbor).unwrap();
    let mut core = record.manifest.core;
    core.unknown.insert(
        "future_field".into(),
        ciborium::Value::from("from a newer writer"),
    );
    let future = signed_record(&ws, album, core);
    let future_wire = Wire {
        manifest_cbor: cbor::to_canonical_vec(&future).unwrap(),
        metadata_blob: wire.metadata_blob.clone(),
        ciphertext: wire.ciphertext.clone(),
    };
    let facts = ws
        .apply_remote_entry(entry(album, &future_wire, None))
        .unwrap();
    let facts = facts
        .facts()
        .expect("an added field does not refuse the entry");
    assert_eq!(
        facts.provenance_head,
        capsule_core::crypto::hash::hash_bytes(&future_wire.manifest_cbor),
        "the head covers the preserved field"
    );
}

/// A head hashed from a stream is the head of the bytes: one spanning several read windows
/// hashes to what the bytes do and applies as the entry does, and a flipped byte refuses it
/// at the chokepoint's content-integrity step.
#[test]
fn a_head_hashed_from_a_stream_applies_as_the_entry_does() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, _asset, wire) = seeded(&lib, &src);

    let long: Vec<u8> = (0..3 * CIPHERTEXT_CHUNK + 7)
        .map(|i| (i % 251) as u8)
        .collect();
    assert_eq!(
        hash_ciphertext_from(long.as_slice()).unwrap(),
        (hash_bytes(&long), long.len() as u64)
    );

    let (digest, len) = hash_ciphertext_from(wire.ciphertext.as_slice()).unwrap();
    assert_eq!(len, wire.ciphertext.len() as u64);
    let streamed = RemoteHead {
        original_ciphertext_hash: digest,
        ..entry(album, &wire, None).head()
    };
    assert_eq!(
        ws.apply_remote_head(streamed).unwrap(),
        ws.apply_remote_entry(entry(album, &wire, None)).unwrap()
    );

    let mut tampered = wire.ciphertext.clone();
    tampered[0] ^= 0xFF;
    let (digest, _) = hash_ciphertext_from(tampered.as_slice()).unwrap();
    assert_eq!(
        ws.apply_remote_head(RemoteHead {
            original_ciphertext_hash: digest,
            ..entry(album, &wire, None).head()
        })
        .unwrap(),
        SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(
            RejectReason::CiphertextHashMismatch
        ))
    );
}

/// A purge's tombstone refuses every later feed entry for the asset — its original `create`
/// and the purge's own `delete` alike — before and after a reopen, while an entry for an asset
/// that was not purged still applies. The tombstone itself is left as it was, so the `delete`
/// the purge signed can still be resent.
#[test]
fn a_purged_asset_refuses_every_feed_entry_across_a_reopen() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, album, gone, gone_create) = seeded(&lib, &src);
    let other = src.path().join("other.jpg");
    std::fs::write(&other, b"\xFF\xD8\xFF another asset").unwrap();
    let kept = ws.import_asset(album, &other).unwrap();
    let bundle = ws.upload_bundle(&kept).unwrap();
    let kept_create = Wire {
        manifest_cbor: bundle.provenance_blob.clone(),
        metadata_blob: bundle.metadata_blob.clone(),
        ciphertext: bundle.original.to_vec().unwrap(),
    };

    ws.soft_delete(&gone, 30).unwrap();
    let reissue = ws
        .purge(&gone)
        .unwrap()
        .reissue
        .expect("an early purge re-signs its delete");
    let gone_delete = Wire {
        manifest_cbor: cbor::to_canonical_vec(&reissue).unwrap(),
        metadata_blob: Vec::new(),
        ciphertext: gone_create.ciphertext.clone(),
    };

    let check = |ws: &Workspace| {
        for (wire, head) in [
            (&gone_create, None),
            (&gone_delete, reissue.prior_provenance_hash),
        ] {
            assert_eq!(
                ws.apply_remote_entry(entry(album, wire, head)).unwrap(),
                SyncApplyOutcome::Quarantined(QuarantineReason::Purged(gone)),
                "a purged asset's tombstone refuses the entry"
            );
        }
        let outcome = ws
            .apply_remote_entry(entry(album, &kept_create, None))
            .unwrap();
        assert_eq!(
            outcome.facts().map(|facts| facts.asset_id),
            Some(kept),
            "an asset that was not purged still applies"
        );
        assert_eq!(ws.tombstones(), std::collections::BTreeSet::from([gone]));
        assert_eq!(ws.purge_record(&gone), Some(&reissue));
    };
    check(&ws);
    drop(ws);

    let ws = Workspace::open(lib.path(), b"passphrase", crate::lifecycle::FAST_PARAMS).unwrap();
    check(&ws);
}

// ── Adoption ──────────────────────────────────────────────────────────────────────────────

/// Two devices of one account: `a` imported `asset` into `album`, its create carrying the user
/// tag `harbour`, and `b` holds the album's keys and a device directory listing both devices,
/// as an enrolled second device does. `b` has never seen the asset.
pub(in crate::lifecycle) struct Pair {
    pub(in crate::lifecycle) a: Workspace,
    pub(in crate::lifecycle) b: Workspace,
    pub(in crate::lifecycle) album: Uuid,
    pub(in crate::lifecycle) asset: Uuid,
    pub(in crate::lifecycle) original: Vec<u8>,
    /// Where `b`'s opened plaintexts are staged, outside either library.
    pub(in crate::lifecycle) staging: TempDir,
    pub(in crate::lifecycle) _libs: (TempDir, TempDir),
}

pub(in crate::lifecycle) fn pair() -> Pair {
    use capsule_core::crypto::keys::MasterKey;

    use crate::lifecycle::{FAST_PARAMS, SidecarEnrichment, SignedImportOptions};

    let (lib_a, lib_b, staging) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let mut a = fast_workspace(lib_a.path());
    let album = a.create_album("Trip").unwrap();
    let original = b"\xFF\xD8\xFF an original another device imported".to_vec();
    let img = staging.path().join("photo.jpg");
    std::fs::write(&img, &original).unwrap();
    let options = SignedImportOptions {
        enrichment: Some(SidecarEnrichment {
            tags: vec!["harbour".into()],
            ..SidecarEnrichment::default()
        }),
        ..SignedImportOptions::default()
    };
    let asset = a.import_asset_with(album, &img, &options).unwrap().asset_id;
    std::fs::remove_file(&img).unwrap();

    let mut b = Workspace::create_from_master(
        lib_b.path(),
        b"device b",
        FAST_PARAMS,
        MasterKey::from_bytes(*a.account.master.as_bytes()),
        a.user_id(),
        &a.sealed_identity(),
    )
    .unwrap();
    b.apply_album_store(&a.album_store_snapshot().unwrap());
    b.persist_albums().unwrap();
    let both = b
        .extend_account_directory(a.device_directory())
        .unwrap()
        .expect("b joins the account's directory");
    assert!(a.extend_account_directory(&both).unwrap().is_none());
    Pair {
        a,
        b,
        album,
        asset,
        original,
        staging,
        _libs: (lib_a, lib_b),
    }
}

/// The feed entry for `asset`'s latest record on `ws`: the record's canonical CBOR, the sealed
/// metadata blob it binds (none for an action that binds none), and the original ciphertext.
pub(in crate::lifecycle) fn head_wire(ws: &Workspace, asset: Uuid) -> Wire {
    let state = ws.asset(&asset).unwrap();
    let head = state.chain.records().last().unwrap();
    let metadata_blob = if head.manifest.core.action.binds_metadata_blob() {
        ws.sealed_metadata(&asset).unwrap()
    } else {
        Vec::new()
    };
    Wire {
        manifest_cbor: cbor::to_canonical_vec(head).unwrap(),
        metadata_blob,
        ciphertext: ws.upload_bundle(&asset).unwrap().original.to_vec().unwrap(),
    }
}

impl Pair {
    /// Open `wire` on `b` to a fresh staged plaintext, as a sync driver does before adopting.
    fn open_on_b(&self, wire: &Wire, head: Option<Hash32>) -> std::path::PathBuf {
        let path = self.staging.path().join(Uuid::now_v7().to_string());
        let sink = std::fs::File::create(&path).unwrap();
        let opened = self
            .b
            .open_remote_original_from(
                entry(self.album, wire, head).head(),
                wire.ciphertext.as_slice(),
                sink,
            )
            .unwrap();
        assert!(
            matches!(opened, RemoteOriginal::Opened { .. }),
            "{opened:?}"
        );
        path
    }

    /// Adopt `a`'s create of the asset on `b`, from its opened original.
    pub(in crate::lifecycle) fn adopt_create(&mut self) -> Wire {
        let wire = head_wire(&self.a, self.asset);
        let plaintext = self.open_on_b(&wire, None);
        let (outcome, adoption) = self
            .b
            .adopt_remote_original(entry(self.album, &wire, None).head(), &plaintext)
            .unwrap();
        assert!(outcome.facts().is_some(), "{outcome:?}");
        assert_eq!(adoption, Some(Adoption::Adopted));
        wire
    }
}

/// A [`pair`] whose `b` has adopted `a`'s create.
pub(in crate::lifecycle) fn adopted_pair() -> (Pair, Wire) {
    let mut pair = pair();
    let create = pair.adopt_create();
    (pair, create)
}

/// The issue's path: a create from another device is adopted with its chain, sidecar, sealed
/// blob, original and user tags; the trash verbs then work on it, each record this device signs
/// chains onto the head the other device wrote (and verifies there), and the asset survives a
/// reopen.
#[test]
fn an_adopted_remote_create_takes_the_trash_verbs_and_its_records_chain_onto_the_remote_head() {
    let (mut pair, create) = adopted_pair();
    let (asset, album) = (pair.asset, pair.album);
    let remote_head = pair.a.asset(&asset).unwrap().chain.head();

    let held = pair.b.asset(&asset).expect("the asset is held");
    assert_eq!(held.chain.head(), remote_head);
    assert_eq!(
        cbor::to_canonical_vec(&held.chain.records()[0]).unwrap(),
        create.manifest_cbor,
        "the held record is the one the chokepoint accepted, byte for byte"
    );
    assert_eq!(
        pair.b.sealed_metadata(&asset).unwrap(),
        create.metadata_blob
    );
    assert_eq!(pair.b.read_plaintext(&asset).unwrap(), pair.original);
    assert_eq!(
        pair.b.db().tags_for(&asset.to_string()).unwrap(),
        vec!["harbour".to_string()]
    );
    assert!(
        pair.b
            .original_path(&asset)
            .unwrap()
            .extension()
            .is_some_and(|ext| ext == "jpeg")
    );

    // A delete this device signs names the remote head as its prior, and the device that wrote
    // the create verifies it as the next record of its chain.
    pair.b.soft_delete(&asset, 30).unwrap();
    let delete = head_wire(&pair.b, asset);
    let b_delete = pair.b.asset(&asset).unwrap().chain.records()[1].clone();
    assert_eq!(b_delete.prior_provenance_hash, remote_head);
    let applied = pair
        .a
        .apply_remote_entry(entry(album, &delete, remote_head))
        .unwrap();
    assert_eq!(
        applied.facts().map(|facts| facts.action),
        Some(Action::Delete)
    );
    let row = pair.b.db().find_by_uuid(&asset.to_string()).unwrap();
    assert!(row.unwrap().is_deleted);

    pair.b.restore(&asset).unwrap();
    assert!(!pair.b.is_trashed(&asset));

    // Held across a reopen, from its files alone.
    let Pair {
        b, original, _libs, ..
    } = pair;
    let root = b.root().to_path_buf();
    drop(b);
    let mut b = Workspace::open(&root, b"device b", crate::lifecycle::FAST_PARAMS).unwrap();
    assert_eq!(b.asset(&asset).unwrap().chain.records().len(), 3);
    assert_eq!(b.read_plaintext(&asset).unwrap(), original);
    assert_eq!(
        b.db().tags_for(&asset.to_string()).unwrap(),
        vec!["harbour".to_string()]
    );

    b.soft_delete(&asset, 30).unwrap();
    assert_eq!(b.purge(&asset).unwrap().asset_id, asset);
    assert!(b.asset(&asset).is_none());
    assert!(b.tombstones().contains(&asset));
    assert!(b.db().find_by_uuid(&asset.to_string()).unwrap().is_none());
}

/// A create can be hidden from the start: the copy of a hidden photo in another album is. The index has it
/// so at once, although its rows are written before the asset is held.
#[test]
fn a_hidden_create_is_hidden_when_it_is_adopted() {
    let mut pair = pair();
    pair.a.set_hidden(&pair.asset, true).unwrap();
    let album = pair.a.create_album("Second").unwrap();
    let copy = pair.a.add_to_album(&pair.asset, album).unwrap().asset_id;
    let albums = pair.a.album_store_snapshot().unwrap();
    pair.b.apply_album_store(&albums);
    pair.b.persist_albums().unwrap();
    (pair.asset, pair.album) = (copy, album);
    pair.adopt_create();

    assert!(pair.b.is_hidden(&copy));
    let row = pair.b.db().find_by_uuid(&copy.to_string()).unwrap();
    assert!(row.unwrap().is_hidden);
    // Names are counted from the index alone.
    let scope = SearchScope::Library;
    let shown = pair.b.suggest("harbour", &[NameKind::Label], scope, 9);
    assert!(shown.unwrap().names.is_empty());
}

/// A record another device appends to an adopted asset advances the held chain: the tags and
/// sealed metadata follow it, the create's own blob is kept for upload, a remote delete moves the
/// asset into the trash, and none of it needs the original, which these records do not change.
#[test]
fn a_remote_record_onto_the_held_head_advances_the_adopted_asset() {
    let (mut pair, create) = adopted_pair();
    let (asset, album) = (pair.asset, pair.album);

    pair.a.tag_add(&asset, "dusk").unwrap();
    let edit = head_wire(&pair.a, asset);
    let create_head = pair.b.asset(&asset).unwrap().chain.head();
    let (outcome, adoption) = pair
        .b
        .adopt_remote_head(entry(album, &edit, create_head).head())
        .unwrap();
    assert_eq!(
        outcome.facts().map(|f| f.action),
        Some(Action::MetadataUpdate)
    );
    assert_eq!(adoption, Some(Adoption::Advanced));
    assert_eq!(
        pair.b.asset(&asset).unwrap().chain.head(),
        pair.a.asset(&asset).unwrap().chain.head()
    );
    assert_eq!(
        pair.b.db().tags_for(&asset.to_string()).unwrap(),
        vec!["dusk".to_string(), "harbour".to_string()]
    );
    assert_eq!(pair.b.sealed_metadata(&asset).unwrap(), edit.metadata_blob);
    let kept = pair.b.create_metadata_blob_path(&asset).unwrap();
    assert_eq!(std::fs::read(kept).unwrap(), create.metadata_blob);
    pair.b
        .upload_bundle(&asset)
        .expect("the create still uploads");

    // A delete another device signed: the asset this device holds moves into the trash, and a
    // purge here then removes it, as Recently Deleted asks of a row another device trashed.
    pair.a.soft_delete(&asset, 30).unwrap();
    let delete = head_wire(&pair.a, asset);
    let edit_head = pair.b.asset(&asset).unwrap().chain.head();
    let (_, adoption) = pair
        .b
        .adopt_remote_head(entry(album, &delete, edit_head).head())
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Advanced));
    assert!(pair.b.is_trashed(&asset));
    assert!(
        pair.b
            .db()
            .find_by_uuid(&asset.to_string())
            .unwrap()
            .unwrap()
            .is_deleted
    );
    pair.b.purge(&asset).unwrap();
    assert!(pair.b.tombstones().contains(&asset));
}

/// What another device wrote on a photo whose sealed metadata is not the one this library knows is
/// refused with nothing written, whether it follows the held chain or not, and is taken once the
/// file is back.
#[test]
fn a_remote_record_for_a_photo_with_changed_sealed_metadata_waits() {
    for what in ["an edit", "a delete", "a fork"] {
        for removed in [false, true] {
            let (mut pair, _) = adopted_pair();
            let (album, asset) = (pair.album, pair.asset);
            if what == "a fork" {
                pair.b.tag_add(&asset, "here").unwrap();
            }
            let head = pair.a.asset(&asset).unwrap().chain.head();
            if what == "a delete" {
                pair.a.soft_delete(&asset, 30).unwrap();
            } else {
                pair.a.tag_add(&asset, "there").unwrap();
            }
            let wire = head_wire(&pair.a, asset);
            let blob = pair.b.metadata_blob_path(&pair.b.assets[&asset]);
            let sound = std::fs::read(&blob).unwrap();
            if removed {
                std::fs::remove_file(&blob).unwrap();
            } else {
                std::fs::write(&blob, b"another").unwrap();
            }
            let chain = pair.b.provenance_path(&pair.b.assets[&asset]);
            let before = (std::fs::read(&chain).unwrap(), std::fs::read(&blob).ok());
            let held = pair.b.asset(&asset).unwrap().chain.head();

            let refused = pair
                .b
                .adopt_remote_head(entry(album, &wire, head).head())
                .unwrap_err();
            assert!(
                matches!(refused, LifecycleError::MetadataChanged { .. }),
                "{what}: {refused}"
            );
            let after = (std::fs::read(&chain).unwrap(), std::fs::read(&blob).ok());
            assert_eq!(after, before, "{what}");
            assert_eq!(pair.b.asset(&asset).unwrap().chain.head(), held, "{what}");

            std::fs::write(&blob, sound).unwrap();
            let (_, adoption) = pair
                .b
                .adopt_remote_head(entry(album, &wire, head).head())
                .unwrap();
            let expected = if what == "a fork" {
                Adoption::Rebased
            } else {
                Adoption::Advanced
            };
            assert_eq!(adoption, Some(expected), "{what}");
            assert_eq!(pair.b.check(true).findings, [], "{what}");
        }
    }
}

/// What another device wrote on a photo whose folder was renamed here is refused with nothing written,
/// whether it follows the held chain or not, and is taken once the folder is back.
#[test]
fn a_remote_record_for_a_photo_that_is_not_in_its_folder_waits() {
    use crate::lifecycle::FAST_PARAMS;

    for what in ["an edit", "a delete", "a fork"] {
        let (pair, _) = adopted_pair();
        let Pair {
            mut a,
            b,
            album,
            asset,
            _libs: (_lib_a, lib_b),
            ..
        } = pair;
        let mut b = b;
        if what == "a fork" {
            b.tag_add(&asset, "here").unwrap();
        }
        let head = a.asset(&asset).unwrap().chain.head();
        if what == "a delete" {
            a.soft_delete(&asset, 30).unwrap();
        } else {
            a.tag_add(&asset, "there").unwrap();
        }
        let wire = head_wire(&a, asset);
        let month = b.original_path(&asset).unwrap();
        let month = month.parent().unwrap().to_path_buf();
        let moved = month.with_file_name("holiday");
        drop(b);
        std::fs::rename(&month, &moved).unwrap();
        let files = || -> std::collections::BTreeMap<_, _> {
            walkdir::WalkDir::new(lib_b.path().join("media"))
                .into_iter()
                .map(std::result::Result::unwrap)
                .filter(|entry| entry.file_type().is_file())
                .map(|entry| {
                    (
                        entry.path().to_path_buf(),
                        std::fs::read(entry.path()).unwrap(),
                    )
                })
                .collect()
        };
        let before = files();

        let mut b = Workspace::open(lib_b.path(), b"device b", FAST_PARAMS).unwrap();
        let held = b.asset(&asset).unwrap().chain.head();
        let refused = b
            .adopt_remote_head(entry(album, &wire, head).head())
            .unwrap_err();
        assert!(
            matches!(refused, LifecycleError::FilesElsewhere { .. }),
            "{what}: {refused}"
        );
        assert_eq!(b.asset(&asset).unwrap().chain.head(), held, "{what}");
        assert_eq!(files(), before, "{what}");
        drop(b);

        std::fs::rename(&moved, &month).unwrap();
        let mut b = Workspace::open(lib_b.path(), b"device b", FAST_PARAMS).unwrap();
        let (_, adoption) = b
            .adopt_remote_head(entry(album, &wire, head).head())
            .unwrap();
        let expected = if what == "a fork" {
            Adoption::Rebased
        } else {
            Adoption::Advanced
        };
        assert_eq!(adoption, Some(expected), "{what}");
        assert_eq!(b.check(true).findings, [], "{what}");
    }
}

/// `b`'s signed `replace` of the asset with `original`, as the feed would serve it.
pub(in crate::lifecycle) fn replacement(pair: &mut Pair, original: &[u8]) -> Wire {
    use capsule_core::crypto::encryption::encrypt_asset_vec_with_prefix;

    let (asset, album) = (pair.asset, pair.album);
    let digest = capsule_core::crypto::hash::hash_bytes(original);
    let next = pair
        .b
        .next_state(&asset, Action::Replace, None, |sidecar, _| {
            sidecar.hash = digest;
        })
        .unwrap();
    let mut core = next.chain.records().last().unwrap().manifest.core.clone();
    let key = pair
        .b
        .original_file_key(pair.b.album(&album).unwrap(), &core)
        .unwrap();
    let (sealed, ciphertext) = encrypt_asset_vec_with_prefix(&key, core.stream_id(), original);
    core.ciphertext_hash = sealed.ciphertext_hash;
    core.plaintext_size = sealed.plaintext_size;
    core.chunk_root = sealed.chunk_root;
    Wire {
        manifest_cbor: cbor::to_canonical_vec(&signed_record(&pair.b, album, core)).unwrap(),
        metadata_blob: next.metadata_blob.unwritten().unwrap().to_vec(),
        ciphertext,
    }
}

/// A replacement another device signed takes the original's name here, and the original this
/// device imported, which nothing says the server holds, is kept beside the library until the
/// release gate passes. When its record does not land, the original is back under its name.
#[test]
fn a_remote_replacement_holds_the_original_it_displaces() {
    use crate::lifecycle::import::{WriteFault, with_write_fault};

    let (mut pair, _) = adopted_pair();
    let (asset, album) = (pair.asset, pair.album);
    let edited = b"\xFF\xD8\xFF the original as edited elsewhere".to_vec();
    let wire = replacement(&mut pair, &edited);
    let head = pair.a.asset(&asset).unwrap().chain.head();
    let plaintext = pair.staging.path().join("edited");
    std::fs::write(&plaintext, &edited).unwrap();

    with_write_fault(WriteFault::ChainRename, 0, || {
        pair.a
            .adopt_remote_original(entry(album, &wire, head).head(), &plaintext)
    })
    .expect_err("the record does not land");
    assert_eq!(pair.a.read_plaintext(&asset).unwrap(), pair.original);
    assert!(pair.a.superseded_originals().is_empty());

    std::fs::write(&plaintext, &edited).unwrap();
    let (_, adoption) = pair
        .a
        .adopt_remote_original(entry(album, &wire, head).head(), &plaintext)
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Advanced));
    assert_eq!(pair.a.read_plaintext(&asset).unwrap(), edited);
    let held = pair.a.superseded_originals();
    assert_eq!(held.len(), 1);
    assert_eq!(std::fs::read(&held[0].path).unwrap(), pair.original);
    // The asset is still one this device made, so the sweep may not take its new original.
    let swept = crate::library::cache_sweep(pair.a.db(), pair.a.root(), 0).unwrap();
    assert!(swept.evicted.is_empty(), "{swept:?}");
}

/// A device that lost the records of an asset it made adopts the asset again from the feed, and
/// its original is still its own: the sweep may not take it.
#[test]
fn an_asset_this_device_made_is_its_own_when_adopted_again() {
    let mut pair = pair();
    let (asset, album) = (pair.asset, pair.album);
    let create = head_wire(&pair.a, asset);
    let state = pair.a.assets.remove(&asset).unwrap();
    std::fs::remove_file(pair.a.sidecar_path(&state)).unwrap();
    std::fs::remove_file(pair.a.provenance_path(&state)).unwrap();
    let plaintext = pair.staging.path().join("again");
    std::fs::write(&plaintext, &pair.original).unwrap();
    let (_, adoption) = pair
        .a
        .adopt_remote_original(entry(album, &create, None).head(), &plaintext)
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Adopted));
    let swept = crate::library::cache_sweep(pair.a.db(), pair.a.root(), 0).unwrap();
    assert!(swept.evicted.is_empty(), "{swept:?}");
    assert_eq!(pair.a.read_plaintext(&asset).unwrap(), pair.original);
}

/// A backup that carries a newer original than the one held here replaces it the same way: the
/// displaced one is put back when the write fails and kept when it lands.
#[test]
fn a_restored_replacement_holds_the_original_it_displaces() {
    use std::collections::BTreeMap;

    use capsule_core::backup::{BackupArtifact, RestoreMode};

    use crate::lifecycle::FAST_PARAMS;
    use crate::lifecycle::import::{WriteFault, with_write_fault};

    let (mut pair, _) = adopted_pair();
    let (asset, album) = (pair.asset, pair.album);
    let edited = b"\xFF\xD8\xFF the original as edited elsewhere".to_vec();
    let wire = replacement(&mut pair, &edited);
    let head = pair.b.asset(&asset).unwrap().chain.head();
    let plaintext = pair.staging.path().join("edited");
    std::fs::write(&plaintext, &edited).unwrap();
    pair.b
        .adopt_remote_original(entry(album, &wire, head).head(), &plaintext)
        .unwrap();
    let archive = pair.staging.path().join("b.tar");
    pair.b
        .export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();
    let mut artifact = BackupArtifact::open_from(
        std::fs::File::open(&archive).unwrap(),
        b"pw",
        &pair.b.exporter_verifying_key(),
    )
    .unwrap();
    let restored = artifact
        .restore(RestoreMode::Commit, &BTreeMap::new())
        .unwrap()
        .applied
        .remove(0);

    with_write_fault(WriteFault::ChainRename, 0, || {
        pair.a
            .apply_peer_restored(&restored, &mut artifact, &pair.b.directory)
    })
    .expect_err("the record does not land");
    assert_eq!(pair.a.read_plaintext(&asset).unwrap(), pair.original);
    assert!(pair.a.superseded_originals().is_empty());

    pair.a
        .apply_peer_restored(&restored, &mut artifact, &pair.b.directory)
        .unwrap();
    assert_eq!(pair.a.read_plaintext(&asset).unwrap(), edited);
    let held = pair.a.superseded_originals();
    assert_eq!(held.len(), 1);
    assert_eq!(std::fs::read(&held[0].path).unwrap(), pair.original);
}

/// An entry whose record the held chain already contains is held already, and writes nothing.
#[test]
fn a_record_already_held_is_not_adopted_twice() {
    let (mut pair, create) = adopted_pair();
    let before = pair.b.asset(&pair.asset).unwrap().chain.records().len();
    let (outcome, adoption) = pair
        .b
        .adopt_remote_head(entry(pair.album, &create, None).head())
        .unwrap();
    assert!(outcome.facts().is_some());
    assert_eq!(adoption, Some(Adoption::AlreadyHeld));
    assert_eq!(
        pair.b.asset(&pair.asset).unwrap().chain.records().len(),
        before
    );
}

/// What adoption refuses, each leaving the workspace as it was: a create handed over without its
/// original, an original that is not the signed one, an asset first seen past its create, an
/// entry that did not apply, and a record that does not chain onto the held head.
#[test]
fn adoption_refuses_what_would_break_the_held_chain() {
    let mut pair = pair();
    let (asset, album) = (pair.asset, pair.album);
    let create = head_wire(&pair.a, asset);

    let (_, adoption) = pair
        .b
        .adopt_remote_head(entry(album, &create, None).head())
        .unwrap();
    assert_eq!(adoption, Some(Adoption::NeedsOriginal));
    assert!(pair.b.asset(&asset).is_none());

    let forged = pair.staging.path().join("forged");
    std::fs::write(&forged, b"\xFF\xD8\xFF not the signed original").unwrap();
    assert!(matches!(
        pair.b
            .adopt_remote_original(entry(album, &create, None).head(), &forged),
        Err(LifecycleError::OriginalMismatch(id)) if id == asset
    ));
    assert!(pair.b.asset(&asset).is_none());
    assert!(
        pair.b
            .db()
            .find_by_uuid(&asset.to_string())
            .unwrap()
            .is_none()
    );

    // Seen past its create by a caller whose catalog kept the create's head (an app catalog
    // written before the workspace adopted): verified, but not held, since its chain would not
    // start at its create.
    let create_head = pair.a.asset(&asset).unwrap().chain.head();
    pair.a.tag_add(&asset, "dusk").unwrap();
    let edit = head_wire(&pair.a, asset);
    let plaintext = pair.open_on_b(&edit, create_head);
    let (outcome, adoption) = pair
        .b
        .adopt_remote_original(entry(album, &edit, create_head).head(), &plaintext)
        .unwrap();
    assert!(outcome.facts().is_some());
    assert_eq!(adoption, Some(Adoption::MissingHistory));
    assert!(pair.b.asset(&asset).is_none());

    // Not applied: nothing to adopt.
    let (outcome, adoption) = pair
        .b
        .adopt_remote_head(entry(Uuid::from_u128(7), &edit, None).head())
        .unwrap();
    assert!(outcome.facts().is_none());
    assert_eq!(adoption, None);

    // A fork over a record another device made: this device's own superseded record comes back
    // from the feed after it was made again on the other's.
    let (mut pair, _) = adopted_pair();
    let (asset, album) = (pair.asset, pair.album);
    let create_head = pair.b.asset(&asset).unwrap().chain.head();
    pair.b.tag_add(&asset, "mine").unwrap();
    let stale = head_wire(&pair.b, asset);
    pair.a.tag_add(&asset, "theirs").unwrap();
    let theirs = head_wire(&pair.a, asset);
    let (_, adoption) = pair
        .b
        .adopt_remote_head(entry(album, &theirs, create_head).head())
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Rebased));
    let held_head = pair.b.asset(&asset).unwrap().chain.head();
    let (outcome, adoption) = pair
        .b
        .adopt_remote_head(entry(album, &stale, create_head).head())
        .unwrap();
    assert!(outcome.facts().is_some());
    assert_eq!(adoption, Some(Adoption::Diverged));
    assert_eq!(pair.b.asset(&asset).unwrap().chain.head(), held_head);
}

/// An original an app placed under the asset's name before the workspace adopted synced assets
/// is kept when it is the signed original, under its own extension, and set aside when it is not.
/// The handed-over plaintext is left in place either way, for its owner to remove.
#[test]
fn an_original_already_under_the_assets_name_is_kept_only_when_it_is_the_signed_one() {
    for signed in [true, false] {
        let mut pair = pair();
        let (asset, album) = (pair.asset, pair.album);
        let wire = head_wire(&pair.a, asset);
        let plaintext = pair.open_on_b(&wire, None);
        let capture = pair.a.asset(&asset).unwrap().capture_utc;
        let stray = crate::lifecycle::media_file_path(pair.b.root(), capture, asset, "jpg");
        std::fs::create_dir_all(stray.parent().unwrap()).unwrap();
        let bytes: &[u8] = if signed {
            &pair.original
        } else {
            b"stale bytes"
        };
        std::fs::write(&stray, bytes).unwrap();

        let (_, adoption) = pair
            .b
            .adopt_remote_original(entry(album, &wire, None).head(), &plaintext)
            .unwrap();
        assert_eq!(adoption, Some(Adoption::Adopted));
        let placed = pair.b.original_path(&asset).unwrap();
        assert_eq!(placed == stray, signed, "{}", placed.display());
        assert_eq!(stray.exists(), signed);
        let aside: Vec<_> = pair.b.quarantined().into_iter().collect();
        let aside: Vec<_> = aside
            .iter()
            .map(|held| std::fs::read(&held.file).unwrap())
            .collect();
        assert_eq!(aside, if signed { vec![] } else { vec![bytes.to_vec()] });
        assert_eq!(pair.b.read_plaintext(&asset).unwrap(), pair.original);
        assert!(plaintext.exists());
    }
}

/// Only a verdict after which the workspace holds the asset at the entry's record says it holds
/// it; a catalog writer skips its row for exactly those.
#[test]
fn only_a_held_adoption_holds_the_asset() {
    for (adoption, holds) in [
        (Adoption::Adopted, true),
        (Adoption::Advanced, true),
        (Adoption::AlreadyHeld, true),
        (Adoption::MissingHistory, false),
        (Adoption::NeedsOriginal, false),
        (Adoption::Diverged, false),
    ] {
        assert_eq!(adoption.holds(), holds, "{adoption:?}");
    }
}

/// The library original is the workspace's own copy, not a second name for the handed-over
/// plaintext: an in-place write to the kept file afterwards leaves the library original as the
/// signed bytes.
#[test]
fn an_adopted_original_does_not_share_the_handed_over_file() {
    use std::io::Write as _;

    let mut pair = pair();
    let (asset, album) = (pair.asset, pair.album);
    let wire = head_wire(&pair.a, asset);
    let plaintext = pair.open_on_b(&wire, None);
    let (_, adoption) = pair
        .b
        .adopt_remote_original(entry(album, &wire, None).head(), &plaintext)
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Adopted));

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let placed = std::fs::metadata(pair.b.original_path(&asset).unwrap()).unwrap();
        let kept = std::fs::metadata(&plaintext).unwrap();
        assert_ne!(
            (placed.dev(), placed.ino()),
            (kept.dev(), kept.ino()),
            "the library original is its own inode"
        );
    }

    let mut kept = std::fs::OpenOptions::new()
        .write(true)
        .open(&plaintext)
        .unwrap();
    kept.write_all(b"overwritten in place").unwrap();
    kept.sync_all().unwrap();
    drop(kept);
    assert_eq!(pair.b.read_plaintext(&asset).unwrap(), pair.original);
}

/// The media types the import path writes take the extension the Apple lane names them by.
#[test]
fn an_adopted_original_is_named_for_its_media_type() {
    assert_eq!(extension_for("image/jpeg"), "jpeg");
    assert_eq!(extension_for("video/quicktime"), "mov");
    assert_eq!(extension_for("image/heic"), "heic");
    assert_eq!(extension_for("image/x-portable-anymap"), "pnm");
    assert_eq!(extension_for("application/octet-stream"), "bin");
}

// ── Adopting from a fetched history ─────────────────────────────────────────────────────

/// Every record of `asset`'s chain on `ws` before its head, oldest first, as the server serves
/// each superseded one: its canonical CBOR.
pub(in crate::lifecycle) fn history_of(ws: &Workspace, asset: Uuid) -> Vec<Vec<u8>> {
    let records = ws.asset(&asset).unwrap().chain.records();
    records[..records.len() - 1]
        .iter()
        .map(|record| cbor::to_canonical_vec(record).unwrap())
        .collect()
}

/// The feed entry for `asset`'s head on `ws`, carrying the asset's **live** metadata blob
/// whatever the head binds, as the server's metadata role names it.
pub(in crate::lifecycle) fn live_wire(ws: &Workspace, asset: Uuid) -> Wire {
    let state = ws.asset(&asset).unwrap();
    Wire {
        manifest_cbor: cbor::to_canonical_vec(state.chain.records().last().unwrap()).unwrap(),
        metadata_blob: ws.sealed_metadata(&asset).unwrap(),
        ciphertext: ws.upload_bundle(&asset).unwrap().original.to_vec().unwrap(),
    }
}

/// The record hash of the last record of `history`.
fn last_hash(history: &[Vec<u8>]) -> Option<Hash32> {
    history
        .last()
        .map(|bytes| ProvenanceRecord::decode(bytes).unwrap().record_hash())
}

/// The issue's test: a device first seeing an asset at a `delete`, after an edit, fetches the
/// records before it, verifies them in order, holds the asset from its create with the live
/// sidecar and the original, and can restore it — the restore chaining onto the delete the
/// other device signed, which that device verifies. The held asset survives a reopen.
#[test]
fn an_asset_first_seen_at_a_delete_is_adopted_from_its_history_and_restored() {
    let mut pair = pair();
    let (asset, album) = (pair.asset, pair.album);
    pair.a.tag_add(&asset, "dusk").unwrap();
    pair.a.soft_delete(&asset, 30).unwrap();
    let remote_head = pair.a.asset(&asset).unwrap().chain.head();

    let wire = live_wire(&pair.a, asset);
    let history = history_of(&pair.a, asset);
    assert_eq!(history.len(), 2, "the create and the edit");

    // The head alone is what the feed carries, and it is not enough.
    let (_, adoption) = pair
        .b
        .adopt_remote_head(entry(album, &wire, last_hash(&history)).head())
        .unwrap();
    assert_eq!(adoption, Some(Adoption::MissingHistory));

    let plaintext = pair.open_on_b(&wire, last_hash(&history));
    let (outcome, adoption) = pair
        .b
        .adopt_remote_history(entry(album, &wire, None).head(), &history, &plaintext)
        .unwrap();
    assert_eq!(outcome.facts().map(|f| f.action), Some(Action::Delete));
    assert_eq!(adoption, Some(Adoption::Adopted));

    let held = pair.b.asset(&asset).expect("the asset is held");
    assert_eq!(held.chain.records().len(), 3);
    assert_eq!(held.chain.head(), remote_head);
    for (held, fetched) in held.chain.records().iter().zip(&history) {
        assert_eq!(
            &cbor::to_canonical_vec(held).unwrap(),
            fetched,
            "byte for byte"
        );
    }
    assert_eq!(pair.b.sealed_metadata(&asset).unwrap(), wire.metadata_blob);
    assert_eq!(pair.b.read_plaintext(&asset).unwrap(), pair.original);
    assert!(pair.b.is_trashed(&asset));
    assert_eq!(
        pair.b.db().tags_for(&asset.to_string()).unwrap(),
        vec!["dusk".to_string(), "harbour".to_string()]
    );

    // Restored here, chaining onto the delete the other device signed, which it verifies.
    pair.b.restore(&asset).unwrap();
    assert!(!pair.b.is_trashed(&asset));
    // The original's ciphertext is the server's (`b` never held the create's sealed blob, so
    // it cannot build the create's upload, and needs not: the asset is on the server).
    let restore = Wire {
        manifest_cbor: cbor::to_canonical_vec(
            pair.b
                .asset(&asset)
                .unwrap()
                .chain
                .records()
                .last()
                .unwrap(),
        )
        .unwrap(),
        metadata_blob: Vec::new(),
        ciphertext: wire.ciphertext.clone(),
    };
    let applied = pair
        .a
        .apply_remote_entry(entry(album, &restore, remote_head))
        .unwrap();
    assert_eq!(
        applied.facts().map(|facts| facts.action),
        Some(Action::TrashRestore)
    );

    // Held across a reopen, from its files alone.
    let Pair {
        b, original, _libs, ..
    } = pair;
    let root = b.root().to_path_buf();
    drop(b);
    let b = Workspace::open(&root, b"device b", crate::lifecycle::FAST_PARAMS).unwrap();
    assert_eq!(b.asset(&asset).unwrap().chain.records().len(), 4);
    assert_eq!(b.read_plaintext(&asset).unwrap(), original);
}

/// A head that binds its own metadata takes its sidecar from it, and a history with no record
/// before the head adopts the head as a create.
#[test]
fn a_history_adoption_of_an_edit_takes_the_edits_sidecar() {
    let mut pair = pair();
    let (asset, album) = (pair.asset, pair.album);
    pair.a.tag_add(&asset, "dusk").unwrap();
    let wire = live_wire(&pair.a, asset);
    let history = history_of(&pair.a, asset);
    let plaintext = pair.open_on_b(&wire, last_hash(&history));
    let (_, adoption) = pair
        .b
        .adopt_remote_history(entry(album, &wire, None).head(), &history, &plaintext)
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Adopted));
    assert_eq!(
        pair.b.asset(&asset).unwrap().chain.head(),
        pair.a.asset(&asset).unwrap().chain.head()
    );
    assert!(
        pair.b
            .asset(&asset)
            .unwrap()
            .sidecar
            .tags_user
            .value()
            .contains("dusk")
    );

    // An empty history is the plain create path.
    let mut pair = self::pair();
    let create = head_wire(&pair.a, pair.asset);
    let plaintext = pair.open_on_b(&create, None);
    let (_, adoption) = pair
        .b
        .adopt_remote_history(entry(pair.album, &create, None).head(), &[], &plaintext)
        .unwrap();
    assert_eq!(adoption, Some(Adoption::Adopted));
}

/// What a history adoption refuses, each writing nothing: a history with a record missing (the
/// chain does not link), one that does not start at the create, a record that is not a record,
/// and a live metadata blob that is not the one the newest binding record commits to.
#[test]
fn a_history_that_does_not_verify_from_its_create_adopts_nothing() {
    let mut pair = pair();
    let (asset, album) = (pair.asset, pair.album);
    pair.a.tag_add(&asset, "dusk").unwrap();
    pair.a.tag_add(&asset, "night").unwrap();
    pair.a.soft_delete(&asset, 30).unwrap();
    let wire = live_wire(&pair.a, asset);
    let history = history_of(&pair.a, asset);
    assert_eq!(history.len(), 3);
    let plaintext = pair.open_on_b(&wire, last_hash(&history));

    let refusals: [(Vec<Vec<u8>>, QuarantineReason); 3] = [
        (
            vec![history[0].clone(), history[2].clone()],
            QuarantineReason::Rejected(RejectReason::ForgedChain),
        ),
        (
            history[1..].to_vec(),
            QuarantineReason::Rejected(RejectReason::ForgedChain),
        ),
        (
            vec![
                history[0].clone(),
                b"not a record".to_vec(),
                history[2].clone(),
            ],
            QuarantineReason::MalformedManifest(String::new()),
        ),
    ];
    for (fetched, expected) in refusals {
        let (outcome, adoption) = pair
            .b
            .adopt_remote_history(entry(album, &wire, None).head(), &fetched, &plaintext)
            .unwrap();
        assert_eq!(adoption, None);
        match (&outcome, &expected) {
            (
                SyncApplyOutcome::Quarantined(QuarantineReason::MalformedManifest(_)),
                QuarantineReason::MalformedManifest(_),
            ) => {}
            (SyncApplyOutcome::Quarantined(found), expected) => assert_eq!(found, expected),
            (other, _) => panic!("{other:?}"),
        }
        assert!(pair.b.asset(&asset).is_none());
    }

    // The live metadata blob of another asset does not bind to this asset's newest edit.
    let other = pair.staging.path().join("other.jpg");
    std::fs::write(&other, b"\xFF\xD8\xFF another photo").unwrap();
    let stranger = pair.a.import_asset(album, &other).unwrap();
    let wrong = Wire {
        metadata_blob: pair.a.sealed_metadata(&stranger).unwrap(),
        ..live_wire(&pair.a, asset)
    };
    let (outcome, adoption) = pair
        .b
        .adopt_remote_history(entry(album, &wrong, None).head(), &history, &plaintext)
        .unwrap();
    assert_eq!(adoption, None);
    assert_eq!(
        outcome,
        SyncApplyOutcome::Quarantined(QuarantineReason::Binding(BindingReject::BlobHashMismatch))
    );
    assert!(pair.b.asset(&asset).is_none());
    assert!(
        pair.b
            .db()
            .find_by_uuid(&asset.to_string())
            .unwrap()
            .is_none()
    );
}

/// A write deeper than its record is refused when the asset is adopted from its history, whether
/// the entry's own record seals the sidecar or an earlier one does. The same write at its record's
/// depth is adopted.
#[test]
fn a_history_holding_a_write_deeper_than_its_record_adopts_nothing() {
    use capsule_core::metadata::crdt::Stamp;

    for (depth, deleted) in [(3, false), (3, true), (2, false), (2, true)] {
        let mut pair = pair();
        let (asset, album) = (pair.asset, pair.album);
        let device = pair.a.account.device.device_id;
        pair.a
            .append_lifecycle(&asset, Action::MetadataUpdate, None, |s, _| {
                s.caption.set(
                    "forever".into(),
                    Stamp::new(depth, "2026-01-01T00:00:00Z", device),
                );
            })
            .unwrap();
        if deleted {
            pair.a.soft_delete(&asset, 30).unwrap();
        }
        let wire = live_wire(&pair.a, asset);
        let history = history_of(&pair.a, asset);
        let plaintext = pair.open_on_b(&wire, last_hash(&history));
        let (outcome, adoption) = pair
            .b
            .adopt_remote_history(entry(album, &wire, None).head(), &history, &plaintext)
            .unwrap();
        if depth == 2 {
            assert_eq!(adoption, Some(Adoption::Adopted), "deleted: {deleted}");
            continue;
        }
        assert!(
            matches!(
                &outcome,
                SyncApplyOutcome::Quarantined(QuarantineReason::MalformedSidecar(_))
            ),
            "deleted: {deleted}, {outcome:?}"
        );
        assert_eq!(adoption, None);
        assert!(pair.b.asset(&asset).is_none());
    }
}

/// Another asset's history handed over in front of this asset's head is refused, though its
/// record verifies on its own: the head does not chain onto it.
#[test]
fn a_history_of_another_asset_is_refused() {
    let mut pair = pair();
    let (asset, album) = (pair.asset, pair.album);
    let other = pair.staging.path().join("other.jpg");
    std::fs::write(&other, b"\xFF\xD8\xFF another photo").unwrap();
    let stranger = pair.a.import_asset(album, &other).unwrap();
    pair.a.tag_add(&asset, "dusk").unwrap();
    let wire = live_wire(&pair.a, asset);
    let plaintext = pair.open_on_b(&wire, last_hash(&history_of(&pair.a, asset)));
    let spliced =
        vec![cbor::to_canonical_vec(&pair.a.asset(&stranger).unwrap().chain.records()[0]).unwrap()];
    let (outcome, adoption) = pair
        .b
        .adopt_remote_history(entry(album, &wire, None).head(), &spliced, &plaintext)
        .unwrap();
    assert_eq!(adoption, None);
    assert_eq!(
        outcome,
        SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(RejectReason::ForgedChain))
    );
    assert!(pair.b.asset(&asset).is_none());
}

/// An asset held already adopts its entry as `adopt_remote_original` would, with the handed-over
/// history unread: a history that would not verify does not refuse an advance, an entry already
/// held is held, and a fork from a held record is made again on the entry.
#[test]
fn a_held_asset_adopts_with_the_history_unread() {
    let (mut pair, _) = adopted_pair();
    let (asset, album) = (pair.asset, pair.album);
    let create_head = pair.b.asset(&asset).unwrap().chain.head();

    pair.a.tag_add(&asset, "dusk").unwrap();
    let edit = live_wire(&pair.a, asset);
    let plaintext = pair.open_on_b(&edit, create_head);
    let unreadable = vec![b"not a record".to_vec()];
    let (outcome, adoption) = pair
        .b
        .adopt_remote_history(
            entry(album, &edit, create_head).head(),
            &unreadable,
            &plaintext,
        )
        .unwrap();
    assert_eq!(
        outcome.facts().map(|f| f.action),
        Some(Action::MetadataUpdate)
    );
    assert_eq!(adoption, Some(Adoption::Advanced));
    let edit_head = pair.a.asset(&asset).unwrap().chain.head();
    assert_eq!(pair.b.asset(&asset).unwrap().chain.head(), edit_head);

    let (_, adoption) = pair
        .b
        .adopt_remote_history(
            entry(album, &edit, create_head).head(),
            &unreadable,
            &plaintext,
        )
        .unwrap();
    assert_eq!(adoption, Some(Adoption::AlreadyHeld));

    // A fork: both devices edit onto the edit.
    pair.b.tag_add(&asset, "mine").unwrap();
    pair.a.tag_add(&asset, "theirs").unwrap();
    let theirs = live_wire(&pair.a, asset);
    let plaintext = pair.open_on_b(&theirs, edit_head);
    let (outcome, adoption) = pair
        .b
        .adopt_remote_history(
            entry(album, &theirs, edit_head).head(),
            &unreadable,
            &plaintext,
        )
        .unwrap();
    assert!(outcome.facts().is_some(), "{outcome:?}");
    assert_eq!(adoption, Some(Adoption::Rebased));
    let held = pair.b.asset(&asset).unwrap();
    assert_eq!(held.chain.records().len(), 4);
    assert_eq!(
        held.chain.records()[2].record_hash(),
        pair.a.asset(&asset).unwrap().chain.head().unwrap()
    );
}

/// Bytes that are not the ones a receipt names are told apart from a damaged copy, whether the
/// disagreement shows in the head's digest or in the stream. Without a receipt they are refused.
#[test]
fn bytes_that_disagree_with_a_receipt_are_an_address_disagreement() {
    use capsule_core::crypto::keys::HybridSigningKey;
    use capsule_core::crypto::receipts::{CustodyReceipt, CustodyReceiptCore};
    use capsule_core::crypto::signed_kind::SignedKind;

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (ws, album, asset, wire) = seeded(&lib, &src);
    let expected = hash_bytes(&wire.ciphertext);
    let mut other = wire.ciphertext.clone();
    *other.last_mut().unwrap() ^= 1;
    let mut lying = entry(album, &wire, None).head();
    lying.original_ciphertext_hash = hash_bytes(&other);
    let open = |head, bytes: &[u8]| {
        ws.open_remote_original_from(head, bytes, Vec::new())
            .unwrap()
    };
    let honest = entry(album, &wire, None).head();
    assert!(matches!(open(lying, &other), RemoteOriginal::Refused(_)));
    assert!(matches!(open(honest, &other), RemoteOriginal::Refused(_)));

    let core = CustodyReceiptCore {
        version: "custody-receipt/v1".into(),
        owner_id: None,
        crypto_suite_id: capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
        protocol_version: "2026-05-31".into(),
        server_id: "capsule.example".into(),
        server_key_id: Hash32([0x11; 32]),
        receipt_seq: 1,
        prior_receipt_hash: None,
        upload_id: "sess-1".into(),
        asset_id: asset.to_string(),
        blob_role: "original".into(),
        ciphertext_hash: expected,
        size: wire.ciphertext.len() as u64,
        envelope_hash: None,
        uploaded_by_user: Uuid::nil().to_string(),
        uploaded_by_device: None,
        received_at: "2026-01-01T00:00:00Z".into(),
        unknown: Default::default(),
    };
    let server_sig = HybridSigningKey::from_seed64(&[0x42; 64])
        .sign(SignedKind::CustodyReceipt, &core.signing_bytes());
    let capture = ws.asset(&asset).map(|asset| asset.capture_utc);
    crate::library::append_receipt(ws.root(), capture, &CustodyReceipt { core, server_sig })
        .unwrap();
    let disagreement = RemoteOriginal::AddressDisagreement {
        asset_id: asset,
        expected,
    };
    assert_eq!(open(lying, &other), disagreement);
    assert_eq!(open(honest, &other), disagreement);
    assert!(matches!(
        open(honest, &wire.ciphertext),
        RemoteOriginal::Opened { .. }
    ));
}

/// The sweep takes an original fetched from the server and never one this device is the source
/// of. The swept asset stays held, across a reopen too.
#[test]
fn the_cache_sweep_takes_a_fetched_original_and_never_an_owned_one() {
    let (pair, _) = adopted_pair();
    let asset = pair.asset;

    let owned = crate::library::cache_sweep(pair.a.db(), pair.a.root(), 0).unwrap();
    assert!(owned.evicted.is_empty(), "{owned:?}");
    assert!(pair.a.has_original(&asset));

    let kept = crate::library::cache_sweep(pair.b.db(), pair.b.root(), i64::MAX).unwrap();
    assert!(kept.evicted.is_empty(), "within the budget nothing goes");
    let fetched = crate::library::cache_sweep(pair.b.db(), pair.b.root(), 0).unwrap();
    assert_eq!(fetched.evicted.len(), 1);
    assert_eq!(fetched.bytes_reclaimed, pair.original.len() as i64);
    assert!(!pair.b.has_original(&asset));

    let Pair { b, _libs, .. } = pair;
    let root = b.root().to_path_buf();
    drop(b);
    let b = Workspace::open(&root, b"device b", crate::lifecycle::FAST_PARAMS).unwrap();
    assert!(b.asset(&asset).is_some(), "the asset is still held");
    assert_eq!(b.assets_without_original(), vec![asset]);

    // Fetched back it is a fetched original again, and the sweep may take it again.
    let back = pair.staging.path().join("fetched back");
    std::fs::write(&back, &pair.original).unwrap();
    assert!(b.put_back_original(&asset, &back).unwrap());
    assert!(b.assets_without_original().is_empty());
    let again = crate::library::cache_sweep(b.db(), b.root(), 0).unwrap();
    assert_eq!(again.evicted.len(), 1);
}

/// A chain verifies whole from its create, or from a head verified before, and changes nothing. One
/// with a record missing, or a head that names another original, does not.
#[test]
fn a_remote_chain_verifies_from_its_create_or_from_a_held_head() {
    let mut pair = pair();
    let (asset, album) = (pair.asset, pair.album);
    pair.a.tag_add(&asset, "dusk").unwrap();
    pair.a.soft_delete(&asset, 30).unwrap();
    let history = history_of(&pair.a, asset);
    let head = live_wire(&pair.a, asset).manifest_cbor;
    let whole = [history.clone(), vec![head.clone()]].concat();
    let verify = |records: &[Vec<u8>], original, held| {
        pair.b
            .verify_remote_chain(album, records, original, held)
            .unwrap()
    };

    assert_eq!(verify(&whole, None, None), Ok(()));
    let tail = std::slice::from_ref(&head);
    let held = VerifiedHead::of(&ProvenanceRecord::decode(history.last().unwrap()).unwrap());
    assert_eq!(verify(tail, None, Some(held)), Ok(()));
    assert!(pair.b.asset(&asset).is_none(), "nothing is applied");

    let forged_chain = SyncApplyOutcome::Quarantined(QuarantineReason::Rejected(
        capsule_core::crypto::verify_asset::RejectReason::ForgedChain,
    ));
    assert_eq!(verify(tail, None, None), Err(forged_chain.clone()));
    let gap = [history[0].clone(), head];
    assert_eq!(verify(&gap, None, None), Err(forged_chain));
    assert!(verify(&whole, Some(Hash32([9; 32])), None).is_err());
}

/// M6: a record that keeps the bytes keeps their key. One that gains a wrapped key, loses it or
/// swaps it is refused, though a device and a writer of the album signed it, whether it follows
/// another fetched record or the head held from before. A replace may leave the wrapped key.
#[test]
fn a_remote_chain_that_changes_its_file_key_is_refused() {
    use capsule_core::crypto::provenance::{KeyMode, ManifestCore, WrappedFileKey};

    let mut pair = pair();
    let (asset, album) = (pair.asset, pair.album);
    pair.a.tag_add(&asset, "dusk").unwrap();
    let edit = pair.a.asset(&asset).unwrap().chain.records()[1]
        .manifest
        .core
        .clone();
    let wrapped = |core: &ManifestCore, key: u8| {
        let mut core = core.clone();
        core.key_mode = KeyMode::Wrapped;
        core.wrapped_file_key = Some(WrappedFileKey(vec![key; 60]));
        core
    };
    let derived_create = pair.a.asset(&asset).unwrap().chain.records()[0].clone();
    let adopted_create = signed_record(&pair.a, album, wrapped(&derived_create.manifest.core, 1));
    let after = |create: &ProvenanceRecord, mut core: ManifestCore| {
        core.prior_provenance_hash = Some(create.record_hash());
        signed_record(&pair.a, album, core)
    };
    let verdicts = |create: &ProvenanceRecord, next: ProvenanceRecord| {
        let bytes = [create, &next].map(|record| cbor::to_canonical_vec(record).unwrap());
        let verify = |records: &[Vec<u8>], held| {
            pair.b
                .verify_remote_chain(album, records, None, held)
                .unwrap()
        };
        let whole = verify(&bytes, None);
        let from_held = verify(&bytes[1..], Some(VerifiedHead::of(create)));
        assert_eq!(whole, from_held);
        whole
    };

    let kept = after(&adopted_create, wrapped(&edit, 1));
    assert_eq!(verdicts(&adopted_create, kept), Ok(()));
    let mut replace = edit.clone();
    replace.action = Action::Replace;
    replace.ciphertext_hash = Hash32([7; 32]);
    let replaced = after(&adopted_create, replace);
    assert_eq!(verdicts(&adopted_create, replaced), Ok(()));

    for (create, core) in [
        (&derived_create, wrapped(&edit, 1)),
        (&adopted_create, edit.clone()),
        (&adopted_create, wrapped(&edit, 2)),
    ] {
        let verdict = verdicts(create, after(create, core));
        assert!(
            matches!(
                verdict,
                Err(SyncApplyOutcome::Quarantined(
                    QuarantineReason::MalformedManifest(_)
                ))
            ),
            "{verdict:?}"
        );
    }
}
