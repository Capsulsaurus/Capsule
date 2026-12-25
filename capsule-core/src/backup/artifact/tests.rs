use proptest::prelude::*;

use super::*;
use crate::cbor::arbitrary::{from_newer_writer, unknown_keys};
use crate::crypto::keys::{Amk, AmkVersion, HybridSigningKey};
use crate::crypto::primitives::PROTOCOL_VERSION;
use crate::crypto::provenance::{ASSET_MANIFEST_VERSION, Action, KeyMode, ManifestCore as MCore};

const ALBUM: u128 = 0xA1;

/// The wrap-key cost these tests export under. The artifact records it, so opening is just
/// as cheap; the wrap key's *strength* is orthogonal to the format, HMAC, signature and
/// reconciliation behaviour under test, and [`WRAP_PARAMS`] is exercised by the callers that
/// ship to users.
const FAST: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

fn tar_read(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, BackupError> {
    let mut archive = tar::Archive::new(bytes);
    let mut out = Vec::new();
    for entry in archive
        .entries()
        .map_err(|e| BackupError::Format(e.to_string()))?
    {
        let mut e = entry.map_err(|e| BackupError::Format(e.to_string()))?;
        let path = e
            .path()
            .map_err(|e| BackupError::Format(e.to_string()))?
            .to_string_lossy()
            .into_owned();
        let mut buf = Vec::new();
        e.read_to_end(&mut buf)
            .map_err(|e| BackupError::Format(e.to_string()))?;
        out.push((path, buf));
    }
    Ok(out)
}

/// The original of `asset_id`, streamed out of the artifact.
fn plaintext_of<S: Read + Seek>(art: &mut BackupArtifact<S>, asset_id: &Uuid) -> Vec<u8> {
    let mut out = Vec::new();
    art.write_plaintext(asset_id, &mut out).unwrap();
    out
}

struct Fix {
    device: HybridSigningKey,
    write: HybridSigningKey,
    amk: [u8; 32],
}

impl Fix {
    fn new() -> Self {
        Self {
            device: HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]),
            write: HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32]),
            amk: [0x55; 32],
        }
    }

    /// Build a backup asset with a real STREAM ciphertext + create manifest.
    fn asset(&self, asset_id: u128, plaintext: &[u8]) -> BackupAsset {
        let amk = Amk::from_bytes(self.amk);
        let file_id = Uuid::from_u128(asset_id);
        // First write: draw the nonce and derive the folded file key together.
        let (enc, ct, _file_key) = crate::crypto::encryption::encrypt_asset_rekey(
            &amk,
            &file_id,
            plaintext,
            &mut crate::crypto::encryption::Spent::new(AmkVersion(1)),
        )
        .unwrap();

        let core = MCore {
            version: ASSET_MANIFEST_VERSION.into(),
            crypto_suite_id: CRYPTO_SUITE_ID,
            protocol_version: PROTOCOL_VERSION.into(),
            file_id,
            album_id: Uuid::from_u128(ALBUM),
            amk_version: AmkVersion(1),
            ciphertext_hash: enc.ciphertext_hash,
            plaintext_size: enc.plaintext_size,
            chunk_size: enc.chunk_size,
            nonce_prefix: enc.nonce_prefix,
            key_commitment: enc.key_commitment,
            chunk_root: enc.chunk_root,
            key_mode: KeyMode::Derived,
            wrapped_file_key: None,
            key_epoch: None,
            sealed_epoch: None,
            departed: None,
            metadata_blob_hash: None,
            metadata_key_commitment: None,
            created_by_user: Uuid::from_u128(0x05E2),
            created_by_device: Uuid::from_u128(0xD1),
            client_version: "t".into(),
            timestamp: "2026-05-31T00:00:00Z".into(),
            action: Action::Create,
            prior_provenance_hash: None,
            upgraded_from: None,
            checkpoint: None,
            unknown: Default::default(),
            retention_until: None,
        };
        let manifest = core.sign(&self.device, &self.write).unwrap();
        let record = ProvenanceRecord::new(file_id, manifest, None);
        BackupAsset {
            album_id: Uuid::from_u128(ALBUM),
            asset_id: file_id,
            ciphertext: Arc::new(ct),
            metadata_blob: crate::crypto::encryption::seal_metadata_blob(
                &amk,
                &file_id,
                b"{sidecar}",
                &mut crate::crypto::encryption::Spent::new(AmkVersion(1)),
            )
            .unwrap()
            .0,
            create_metadata_blob: Vec::new(),
            provenance: vec![record],
            receipts: Vec::new(),
            attestations: Vec::new(),
        }
    }

    /// Build a backup asset shaped like an adopted web-upload drop: STREAM-encrypted under
    /// a key a guest chose (`guest_key`), carried AMK-wrapped under `key_mode = wrapped`.
    fn wrapped_asset(&self, asset_id: u128, guest_key: [u8; 32], plaintext: &[u8]) -> BackupAsset {
        let amk = Amk::from_bytes(self.amk);
        let mut asset = self.asset(asset_id, plaintext);
        let mut core = asset.provenance[0].manifest.core.clone();
        let (enc, ct) = crate::crypto::encryption::encrypt_asset_vec_with_prefix(
            &guest_key,
            StreamId::without_epoch(core.nonce_prefix),
            plaintext,
        );
        core.ciphertext_hash = enc.ciphertext_hash;
        core.key_commitment = enc.key_commitment;
        core.chunk_root = enc.chunk_root;
        core.key_mode = KeyMode::Wrapped;
        core.wrapped_file_key = Some(crate::crypto::provenance::WrappedFileKey(
            crate::crypto::encryption::seal_file_key(&amk, &core.file_id, &guest_key),
        ));
        asset.ciphertext = Arc::new(ct);
        asset.provenance[0].manifest = core.sign(&self.device, &self.write).unwrap();
        asset
    }

    /// Build a backup asset whose create binds a sealed metadata blob that a later edit has
    /// replaced: the create signs `metadata_blob_hash` over the returned blob, which rides as
    /// `create_metadata_blob`, while `metadata_blob` stays the (different) current blob.
    fn edited_asset(&self, asset_id: u128, plaintext: &[u8]) -> (BackupAsset, Vec<u8>) {
        let amk = Amk::from_bytes(self.amk);
        let mut asset = self.asset(asset_id, plaintext);
        let file_id = Uuid::from_u128(asset_id);
        let create_blob = crate::crypto::encryption::seal_metadata_blob(
            &amk,
            &file_id,
            b"{create}",
            &mut crate::crypto::encryption::Spent::new(AmkVersion(1)),
        )
        .unwrap()
        .0;
        let mut core = asset.provenance[0].manifest.core.clone();
        core.metadata_blob_hash = Some(blob_ciphertext_hash(&create_blob));
        asset.provenance[0] =
            ProvenanceRecord::new(file_id, core.sign(&self.device, &self.write).unwrap(), None);
        asset.create_metadata_blob.clone_from(&create_blob);
        (asset, create_blob)
    }

    /// The album's admin-signed epoch ledger attesting `self.write` for epoch 1.
    fn ledger(&self) -> SignedEpochLedger {
        let admin = HybridSigningKey::from_seed_bytes(&[5; 32], &[6; 32]);
        ReferenceAuthority::new(Uuid::from_u128(ALBUM), admin.verifying_key())
            .with_epoch(&admin, AmkVersion(1), &self.write.verifying_key(), true)
            .to_ledger()
    }

    fn input(&self, assets: Vec<BackupAsset>) -> BackupInput {
        let mut amks = BTreeMap::new();
        amks.insert((Uuid::from_u128(ALBUM), 1u32), self.amk);
        let mut authorities = BTreeMap::new();
        authorities.insert(Uuid::from_u128(ALBUM), self.ledger());
        BackupInput {
            assets,
            amks,
            authorities,
            docs: Vec::new(),
            attestation_key_pins: Vec::new(),
            exporter_device: Uuid::from_u128(0xD1),
            source_library_version: "1".into(),
            export_timestamp: "2026-05-31T00:00:00Z".into(),
        }
    }
}

#[test]
fn exports_of_the_same_input_are_equal_once_opened() {
    let f = Fix::new();
    let input = f.input(vec![f.asset(1, b"alpha"), f.asset(2, b"beta")]);
    let salt = [0x11; 32];
    let a = export_with_salt_and_params(&input, b"pw", salt, FAST, &f.device).unwrap();
    let b = export_with_salt_and_params(&input, b"pw", salt, FAST, &f.device).unwrap();
    assert_equal_once_opened(&f, &a, &b);
}

/// Two artifacts of one input and salt: the same entries in the same order, byte for byte except
/// the sealed ledger (its nonce is fresh) and the MANIFEST that hashes it, and the same ledger,
/// MANIFEST and contents once opened.
fn assert_equal_once_opened(f: &Fix, a: &[u8], b: &[u8]) {
    const SEALED: &str = "keys/amk-ledger.cbor";
    const MANIFEST: &str = "MANIFEST.cbor";
    let (fa, fb) = (tar_read(a).unwrap(), tar_read(b).unwrap());
    assert_eq!(fa.len(), fb.len());
    for ((pa, da), (pb, db)) in fa.iter().zip(&fb) {
        assert_eq!(pa, pb, "the entries come in one order");
        if pa == SEALED {
            assert_ne!(da, db, "every ledger seal draws its own nonce");
        } else if pa != MANIFEST {
            assert_eq!(da, db, "{pa}");
        }
    }
    let exporter = f.device.verifying_key();
    let a = BackupArtifact::open(a, b"pw", &exporter).unwrap();
    let b = BackupArtifact::open(b, b"pw", &exporter).unwrap();
    assert_eq!(a.ledger, b.ledger);
    let core = |artifact: &BackupArtifact<io::Cursor<&[u8]>>| {
        let mut core = artifact.core.clone();
        core.entries.retain(|entry| entry.path != SEALED);
        cbor::to_canonical_vec(&core).unwrap()
    };
    assert_eq!(core(&a), core(&b));
}

#[test]
fn open_verifies_and_restore_to_fresh_library_recovers_plaintext() {
    let f = Fix::new();
    let input = f.input(vec![
        f.asset(1, b"hello world"),
        f.asset(2, b"second asset"),
    ]);
    let bytes = export_with_params(&input, b"pw", FAST, &f.device).unwrap();

    let mut art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();
    // Fresh library (no local heads) → everything applies.
    let report = art.restore(RestoreMode::Commit, &BTreeMap::new()).unwrap();
    assert_eq!(report.verified, 2);
    assert_eq!(report.would_add.len(), 2);
    assert_eq!(report.applied.len(), 2);

    let mut plaintexts: Vec<Vec<u8>> = report
        .applied
        .iter()
        .map(|a| plaintext_of(&mut art, &a.asset_id))
        .collect();
    plaintexts.sort();
    assert_eq!(
        plaintexts,
        vec![b"hello world".to_vec(), b"second asset".to_vec()]
    );
}

/// #667: a sealed label record rides the artifact under the manifest's authentication and is
/// handed back with the escrowed AMK that opens it.
#[test]
fn label_records_ride_the_artifact_and_open_under_the_escrowed_amk() {
    let f = Fix::new();
    let album = Uuid::from_u128(ALBUM);
    let mut input = f.input(vec![f.asset(1, b"hello")]);
    let sealed = crate::crypto::encryption::seal_metadata_blob(
        &Amk::from_bytes(f.amk),
        &album,
        b"{album doc}",
        &mut crate::crypto::encryption::Spent::new(AmkVersion(1)),
    )
    .unwrap()
    .0;
    input.docs.push(BackupDoc {
        kind: BackupDocKind::Album,
        doc_id: album,
        album_id: album,
        amk_version: 1,
        sealed: sealed.clone(),
    });
    let bytes = export_with_params(&input, b"pw", FAST, &f.device).unwrap();

    let art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();
    assert_eq!(art.docs(), input.docs.as_slice());
    let amk = art.amk(&album, 1).expect("the doc's AMK is escrowed");
    let nonce = crate::crypto::encryption::blob_nonce(&sealed).unwrap();
    let key = Amk::from_bytes(amk).derive_blob_key(&album, &nonce);
    assert_eq!(
        crate::crypto::encryption::open_blob(&key, &sealed).unwrap(),
        b"{album doc}"
    );
}

/// A label record sealed under an epoch no asset uses still gets that epoch's AMK escrowed,
/// and an artifact without records opens with none.
#[test]
fn a_label_record_pulls_its_own_epoch_into_the_ledger() {
    let f = Fix::new();
    let album = Uuid::from_u128(ALBUM);
    let mut input = f.input(vec![f.asset(1, b"hello")]);
    let plain = export_with_params(&input, b"pw", FAST, &f.device).unwrap();
    let art = BackupArtifact::open(&plain, b"pw", &f.device.verifying_key()).unwrap();
    assert!(art.docs().is_empty());
    assert!(art.amk(&album, 2).is_none());

    input.amks.insert((album, 2), [0x66; 32]);
    input.docs.push(BackupDoc {
        kind: BackupDocKind::Stack,
        doc_id: Uuid::from_u128(0x51),
        album_id: album,
        amk_version: 2,
        sealed: vec![0; 40],
    });
    let bytes = export_with_params(&input, b"pw", FAST, &f.device).unwrap();
    let art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();
    assert_eq!(art.amk(&album, 2), Some([0x66; 32]));
    assert_eq!(art.docs()[0].kind, BackupDocKind::Stack);

    // A record whose epoch the exporter cannot supply refuses the export.
    input.amks.remove(&(album, 2));
    assert!(matches!(
        export_with_params(&input, b"pw", FAST, &f.device),
        Err(BackupError::AmkIncomplete(_))
    ));
}

/// A manifest core listing exactly `paths`, and the files those paths hold, each a doc entry
/// sealed (nominally) under `ALBUM`'s epoch `amk_version`.
fn doc_listing(paths: &[&str], amk_version: u32) -> (ManifestCore, BTreeMap<String, Vec<u8>>) {
    let data = cbor::to_canonical_vec(&DocEntry {
        album_id: Uuid::from_u128(ALBUM),
        amk_version,
        sealed: vec![0; 40],
    })
    .unwrap();
    let mut files = BTreeMap::new();
    let entries = paths
        .iter()
        .map(|path| {
            files.insert((*path).to_string(), data.clone());
            EntryRef {
                path: (*path).to_string(),
                hash: hash::hash_bytes(&data),
                size: data.len() as u64,
                unknown: Default::default(),
            }
        })
        .collect();
    let core = ManifestCore {
        artifact_version: ARTIFACT_FORMAT_VERSION,
        crypto_suite_id: CRYPTO_SUITE_ID,
        min_protocol_version: PROTOCOL_VERSION.into(),
        exporter_device: Uuid::from_u128(0xD1),
        export_timestamp: "2026-05-31T00:00:00Z".into(),
        source_library_version: "1".into(),
        entries,
        provenance_heads: Vec::new(),
        unknown: Default::default(),
    };
    (core, files)
}

/// `load_docs` refuses a listed `docs/` entry whose path does not name a doc id, and one
/// sealed under an epoch the ledger does not escrow; a well-formed entry
/// under an escrowed epoch loads.
#[test]
fn load_docs_refuses_malformed_paths_and_unescrowed_amks() {
    let ledger = BTreeMap::from([((Uuid::from_u128(ALBUM), 1u32), [0x55; 32])]);
    let good = format!("docs/album/{}", Uuid::from_u128(ALBUM));

    let (core, files) = doc_listing(&[&good], 1);
    let docs = load_docs(&core, &files, &ledger).unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].kind, BackupDocKind::Album);

    let no_id = "docs/album".to_string();
    let bad_id = "docs/stack/not-a-uuid".to_string();
    for path in [no_id, bad_id] {
        let (core, files) = doc_listing(&[&path], 1);
        assert!(
            matches!(
                load_docs(&core, &files, &ledger),
                Err(BackupError::Format(ref m)) if m.contains(&path)
            ),
            "{path} must be refused"
        );
    }

    let (core, files) = doc_listing(&[&good], 2);
    assert!(matches!(
        load_docs(&core, &files, &ledger),
        Err(BackupError::AmkIncomplete(_))
    ));
}

/// #551: an adopted drop (`key_mode = wrapped`) restores. Its key is not
/// `HKDF(AMK, file_id ‖ nonce_prefix)`, so restore must unwrap `wrapped_file_key` under
/// the ledger AMK rather than re-derive; a derived asset alongside it still restores.
#[test]
fn a_wrapped_key_asset_round_trips_through_export_and_restore() {
    let f = Fix::new();
    let input = f.input(vec![
        f.asset(1, b"imported photo"),
        f.wrapped_asset(2, [0x77; 32], b"adopted guest photo"),
    ]);
    let bytes = export_with_params(&input, b"pw", FAST, &f.device).unwrap();
    let mut art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();
    let report = art.restore(RestoreMode::Commit, &BTreeMap::new()).unwrap();
    assert_eq!(report.applied.len(), 2);
    let adopted = report
        .applied
        .iter()
        .find(|a| a.asset_id == Uuid::from_u128(2))
        .unwrap();
    assert_eq!(
        plaintext_of(&mut art, &adopted.asset_id),
        b"adopted guest photo"
    );
    assert_eq!(
        adopted.provenance[0].manifest.core.key_mode,
        KeyMode::Wrapped
    );
}

/// A `wrapped` head whose key does not open under the ledger AMK fails restore closed.
#[test]
fn a_wrapped_key_sealed_under_another_amk_fails_restore() {
    let f = Fix::new();
    let mut asset = f.wrapped_asset(2, [0x77; 32], b"adopted guest photo");
    let mut core = asset.provenance[0].manifest.core.clone();
    core.wrapped_file_key = Some(crate::crypto::provenance::WrappedFileKey(
        crate::crypto::encryption::seal_file_key(
            &Amk::from_bytes([0x99; 32]),
            &core.file_id,
            &[0x77; 32],
        ),
    ));
    asset.provenance[0].manifest = core.sign(&f.device, &f.write).unwrap();
    let bytes = export_with_params(&f.input(vec![asset]), b"pw", FAST, &f.device).unwrap();
    let mut art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();
    assert!(matches!(
        art.restore(RestoreMode::DryRun, &BTreeMap::new()),
        Err(BackupError::Auth("asset file key recovery failed"))
    ));
}

#[test]
fn custody_receipts_ride_the_artifact_and_restore_verbatim() {
    // The custody-receipt log is evidence, so it is included in the backup artifact
    // verbatim and comes back byte-identical on restore.
    let f = Fix::new();
    let mut with_receipts = f.asset(1, b"has receipts");
    with_receipts.receipts = b"receipt-log-cbor-bytes".to_vec();
    let plain = f.asset(2, b"no receipts"); // absent = no entry emitted
    let input = f.input(vec![with_receipts, plain]);
    let bytes = export_with_params(&input, b"pw", FAST, &f.device).unwrap();

    let mut art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();
    let report = art.restore(RestoreMode::Commit, &BTreeMap::new()).unwrap();
    let a1 = report
        .applied
        .iter()
        .find(|a| a.asset_id == Uuid::from_u128(1))
        .unwrap();
    assert_eq!(a1.receipts, b"receipt-log-cbor-bytes");
    let a2 = report
        .applied
        .iter()
        .find(|a| a.asset_id == Uuid::from_u128(2))
        .unwrap();
    assert!(a2.receipts.is_empty(), "no receipt log → no entry");
}

#[test]
fn storage_attestations_ride_the_artifact_and_restore_verbatim() {
    // The attestation log is evidence like the receipt log: carried as its own manifest
    // entry, hash-checked on open, and returned byte for byte on restore.
    let f = Fix::new();
    let mut with_log = f.asset(1, b"has attestations");
    with_log.attestations = b"attestation-log-cbor-bytes".to_vec();
    let plain = f.asset(2, b"no attestations");
    let bytes =
        export_with_params(&f.input(vec![with_log, plain]), b"pw", FAST, &f.device).unwrap();

    let mut art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();
    let paths: Vec<&str> = art.core.entries.iter().map(|e| e.path.as_str()).collect();
    assert!(paths.contains(&format!("attestations/{}", Uuid::from_u128(1)).as_str()));
    assert!(
        !paths.contains(&format!("attestations/{}", Uuid::from_u128(2)).as_str()),
        "no attestation log → no entry"
    );

    let report = art.restore(RestoreMode::Commit, &BTreeMap::new()).unwrap();
    let restored = |id: u128| {
        report
            .applied
            .iter()
            .find(|a| a.asset_id == Uuid::from_u128(id))
            .unwrap()
    };
    assert_eq!(restored(1).attestations, b"attestation-log-cbor-bytes");
    assert!(restored(2).attestations.is_empty());
}

#[test]
fn the_creates_superseded_metadata_blob_rides_the_artifact_and_restores_verbatim() {
    // An asset edited before its first upload needs the blob its create binds to upload that
    // create, so the blob rides its own entry beside the head's and comes back byte for byte.
    let f = Fix::new();
    let (edited, create_blob) = f.edited_asset(1, b"edited");
    let plain = f.asset(2, b"never edited"); // empty = no entry emitted
    let bytes = export_with_params(&f.input(vec![edited, plain]), b"pw", FAST, &f.device).unwrap();

    let mut art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();
    let paths: Vec<&str> = art.core.entries.iter().map(|e| e.path.as_str()).collect();
    assert!(paths.contains(&format!("create-meta/{}", Uuid::from_u128(1)).as_str()));
    assert!(
        !paths.contains(&format!("create-meta/{}", Uuid::from_u128(2)).as_str()),
        "no superseded create blob → no entry"
    );

    let report = art.restore(RestoreMode::Commit, &BTreeMap::new()).unwrap();
    let restored = |id: u128| {
        report
            .applied
            .iter()
            .find(|a| a.asset_id == Uuid::from_u128(id))
            .unwrap()
    };
    assert_eq!(restored(1).create_metadata_blob, create_blob);
    assert_ne!(
        restored(1).metadata_blob,
        create_blob,
        "the head's blob rides apart"
    );
    assert!(restored(2).create_metadata_blob.is_empty());
}

#[test]
fn an_artifact_carrying_the_creates_blob_stays_deterministic() {
    let f = Fix::new();
    let input = f.input(vec![f.edited_asset(1, b"edited").0, f.asset(2, b"beta")]);
    let salt = [0x22; 32];
    let a = export_with_salt_and_params(&input, b"pw", salt, FAST, &f.device).unwrap();
    let b = export_with_salt_and_params(&input, b"pw", salt, FAST, &f.device).unwrap();
    assert_equal_once_opened(&f, &a, &b);
}

#[test]
fn a_carried_create_blob_that_does_not_answer_the_create_is_dropped_not_refused() {
    // Authentic in the manifest but not the bytes the signed create names: the asset still
    // restores, without a create blob a server would refuse under that address.
    let f = Fix::new();
    let (mut edited, _) = f.edited_asset(1, b"edited");
    edited.create_metadata_blob = b"not the create's blob".to_vec();
    // And a create that binds no blob at all carries nothing either.
    let mut unbound = f.asset(2, b"binds none");
    unbound.create_metadata_blob = b"stray".to_vec();
    let bytes =
        export_with_params(&f.input(vec![edited, unbound]), b"pw", FAST, &f.device).unwrap();

    let mut art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();
    let report = art.restore(RestoreMode::Commit, &BTreeMap::new()).unwrap();
    assert_eq!(
        report.applied.len(),
        2,
        "the restore is never refused for it"
    );
    for restored in &report.applied {
        assert!(restored.create_metadata_blob.is_empty());
        assert!(restored.plaintext_size > 0);
    }
}

#[test]
fn a_tampered_create_blob_fails_the_open() {
    // Like every entry, its bytes are committed to by the authenticated MANIFEST.
    let f = Fix::new();
    let (edited, _) = f.edited_asset(1, b"edited");
    let bytes = export_with_params(&f.input(vec![edited]), b"pw", FAST, &f.device).unwrap();
    let path = format!("create-meta/{}", Uuid::from_u128(1));
    let mut builder = tar::Builder::new(Vec::new());
    for (entry, mut data) in tar_read(&bytes).unwrap() {
        if entry == path {
            data[0] ^= 1;
        }
        tar_append(&mut builder, &entry, &data).unwrap();
    }
    let tampered = builder.into_inner().unwrap();

    assert!(matches!(
        BackupArtifact::open(&tampered, b"pw", &f.device.verifying_key()),
        Err(BackupError::Corrupt(p)) if p == path
    ));
}

#[test]
fn a_tampered_attestation_log_fails_the_open() {
    // The log is a manifest entry, so a byte changed in transit is caught by its hash
    // before anything is restored.
    let f = Fix::new();
    let mut asset = f.asset(1, b"evidence");
    asset.attestations = b"attestation-log".to_vec();
    let bytes = export_with_params(&f.input(vec![asset]), b"pw", FAST, &f.device).unwrap();
    let path = format!("attestations/{}", Uuid::from_u128(1));
    let mut builder = tar::Builder::new(Vec::new());
    for (entry, data) in tar_read(&bytes).unwrap() {
        let data = if entry == path {
            b"attestation-loG".to_vec()
        } else {
            data
        };
        tar_append(&mut builder, &entry, &data).unwrap();
    }
    let tampered = builder.into_inner().unwrap();

    assert!(matches!(
        BackupArtifact::open(&tampered, b"pw", &f.device.verifying_key()),
        Err(BackupError::Corrupt(p)) if p == path
    ));
}

#[test]
fn the_attestation_key_pin_rides_the_artifact_verbatim() {
    let f = Fix::new();
    let mut input = f.input(vec![f.asset(1, b"pinned")]);
    input.attestation_key_pins = b"attestation-key-pin-cbor".to_vec();
    let bytes = export_with_params(&input, b"pw", FAST, &f.device).unwrap();

    let mut art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();

    assert!(
        art.core
            .entries
            .iter()
            .any(|e| e.path == ATTESTATION_KEY_PINS_ENTRY),
        "the pin is a manifest entry"
    );
    assert_eq!(
        art.attestation_key_pins(),
        Some(&b"attestation-key-pin-cbor"[..])
    );
    // The assets restore exactly as they would without it.
    let report = art.restore(RestoreMode::Commit, &BTreeMap::new()).unwrap();
    assert_eq!(report.applied.len(), 1);
}

#[test]
fn an_artifact_without_a_pin_carries_none() {
    let f = Fix::new();
    let bytes = export_with_params(
        &f.input(vec![f.asset(1, b"unpinned")]),
        b"pw",
        FAST,
        &f.device,
    )
    .unwrap();

    let mut art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();

    assert!(
        !art.core
            .entries
            .iter()
            .any(|e| e.path == ATTESTATION_KEY_PINS_ENTRY),
        "no pin → no entry"
    );
    assert_eq!(art.attestation_key_pins(), None);
    let report = art.restore(RestoreMode::Commit, &BTreeMap::new()).unwrap();
    assert_eq!(report.applied.len(), 1);
}

#[test]
fn a_pin_the_manifest_does_not_list_is_ignored() {
    // Only the authenticated manifest names what the artifact carries: a pin file slipped
    // into the tar after export is never handed to a restore.
    let f = Fix::new();
    let bytes = export_with_params(
        &f.input(vec![f.asset(1, b"unpinned")]),
        b"pw",
        FAST,
        &f.device,
    )
    .unwrap();
    let mut builder = tar::Builder::new(Vec::new());
    for (entry, data) in tar_read(&bytes).unwrap() {
        tar_append(&mut builder, &entry, &data).unwrap();
    }
    tar_append(&mut builder, ATTESTATION_KEY_PINS_ENTRY, b"planted").unwrap();
    let planted = builder.into_inner().unwrap();

    let art = BackupArtifact::open(&planted, b"pw", &f.device.verifying_key()).unwrap();

    assert_eq!(art.attestation_key_pins(), None);
}

/// Whoever can alter the file without knowing the secret can add entries to the tar. None may
/// reach the restored library, evidence logs included: nothing authenticates them.
#[test]
fn evidence_logs_the_manifest_does_not_list_are_never_restored() {
    let f = Fix::new();
    let bytes =
        export_with_params(&f.input(vec![f.asset(1, b"plain")]), b"pw", FAST, &f.device).unwrap();
    let mut builder = tar::Builder::new(Vec::new());
    for (entry, data) in tar_read(&bytes).unwrap() {
        tar_append(&mut builder, &entry, &data).unwrap();
    }
    let id = Uuid::from_u128(1);
    for kind in ["receipts", "attestations", "create-meta"] {
        tar_append(&mut builder, &format!("{kind}/{id}"), b"planted").unwrap();
    }
    let planted = builder.into_inner().unwrap();

    let mut art = BackupArtifact::open(&planted, b"pw", &f.device.verifying_key()).unwrap();
    let report = art.restore(RestoreMode::Commit, &BTreeMap::new()).unwrap();

    assert_eq!(report.applied.len(), 1);
    assert!(report.applied[0].receipts.is_empty());
    assert!(report.applied[0].attestations.is_empty());
    assert!(report.applied[0].create_metadata_blob.is_empty());
}

#[test]
fn a_tampered_pin_fails_the_open() {
    let f = Fix::new();
    let mut input = f.input(vec![f.asset(1, b"pinned")]);
    input.attestation_key_pins = b"attestation-key-pin".to_vec();
    let bytes = export_with_params(&input, b"pw", FAST, &f.device).unwrap();
    let mut builder = tar::Builder::new(Vec::new());
    for (entry, data) in tar_read(&bytes).unwrap() {
        let data = if entry == ATTESTATION_KEY_PINS_ENTRY {
            b"attestation-key-piN".to_vec()
        } else {
            data
        };
        tar_append(&mut builder, &entry, &data).unwrap();
    }
    let tampered = builder.into_inner().unwrap();

    assert!(matches!(
        BackupArtifact::open(&tampered, b"pw", &f.device.verifying_key()),
        Err(BackupError::Corrupt(p)) if p == ATTESTATION_KEY_PINS_ENTRY
    ));
}

#[test]
fn wrong_passphrase_fails_to_open() {
    let f = Fix::new();
    let bytes =
        export_with_params(&f.input(vec![f.asset(1, b"x")]), b"right", FAST, &f.device).unwrap();
    assert!(BackupArtifact::open(&bytes, b"wrong", &f.device.verifying_key()).is_err());
}

#[test]
fn tampering_an_entry_is_detected() {
    let f = Fix::new();
    let bytes =
        export_with_params(&f.input(vec![f.asset(1, b"x")]), b"pw", FAST, &f.device).unwrap();
    // Flip a byte somewhere in the archive body (a blob) → entry-hash or HMAC mismatch.
    let mut t = bytes.clone();
    let mid = t.len() / 2;
    t[mid] ^= 0x01;
    assert!(BackupArtifact::open(&t, b"pw", &f.device.verifying_key()).is_err());
}

#[test]
fn wrong_exporter_key_is_rejected() {
    let f = Fix::new();
    let bytes =
        export_with_params(&f.input(vec![f.asset(1, b"x")]), b"pw", FAST, &f.device).unwrap();
    let imposter = HybridSigningKey::from_seed_bytes(&[9; 32], &[9; 32]).verifying_key();
    assert!(BackupArtifact::open(&bytes, b"pw", &imposter).is_err());
}

#[test]
fn amk_incomplete_is_detected_at_export() {
    let f = Fix::new();
    // Build input whose ledger omits the needed AMK.
    let mut input = f.input(vec![f.asset(1, b"x")]);
    input.amks.clear();
    assert!(matches!(
        export_with_params(&input, b"pw", FAST, &f.device),
        Err(BackupError::AmkIncomplete(_))
    ));
}

#[test]
fn restore_reconciliation_matrix() {
    let f = Fix::new();
    let asset = f.asset(1, b"content");
    let head = asset.provenance.last().unwrap().record_hash();
    let asset_id = asset.asset_id;
    let bytes = export_with_params(&f.input(vec![asset]), b"pw", FAST, &f.device).unwrap();
    let mut art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();

    // Identical local head → no-op.
    let mut heads = BTreeMap::new();
    heads.insert(asset_id, head);
    let r = art.restore(RestoreMode::DryRun, &heads).unwrap();
    assert_eq!(r.identical, vec![asset_id]);
    assert!(r.applied.is_empty());

    // Divergent local head → conflict, not applied.
    let mut heads = BTreeMap::new();
    heads.insert(asset_id, Hash32([0xEE; 32]));
    let r = art.restore(RestoreMode::Commit, &heads).unwrap();
    assert_eq!(r.conflicts, vec![asset_id]);
    assert!(
        r.applied.is_empty(),
        "never silently overwrite divergent local state"
    );

    // Absent locally → applied.
    let r = art.restore(RestoreMode::Commit, &BTreeMap::new()).unwrap();
    assert_eq!(r.would_add, vec![asset_id]);
    assert_eq!(r.applied.len(), 1);
}

/// #468: each included album's public authority rides the artifact and comes back out of
/// `open` re-verified, so a restored asset has a ledger to verify its write signature under.
#[test]
fn the_album_authority_rides_the_artifact_and_reverifies_on_open() {
    let f = Fix::new();
    let bytes =
        export_with_params(&f.input(vec![f.asset(1, b"x")]), b"pw", FAST, &f.device).unwrap();
    let art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();

    let ledgers = art.authority_ledgers();
    assert_eq!(ledgers.len(), 1);
    let ledger = &ledgers[&Uuid::from_u128(ALBUM)];
    assert_eq!(ledger.admin_pub, f.ledger().admin_pub);
    let authority = ReferenceAuthority::from_ledger(ledger, &BTreeSet::from([1])).unwrap();
    assert_eq!(
        crate::crypto::authority::AlbumAuthority::write_tier_pubkey(&authority, AmkVersion(1)),
        Some(f.write.verifying_key()),
        "the attested write-tier key is the one the manifest was signed under"
    );
}

/// An album with no authority to hand (a format-1 recovery re-exported) still exports; it
/// simply carries no `authority/` entry.
#[test]
fn an_album_without_an_authority_exports_without_one() {
    let f = Fix::new();
    let mut input = f.input(vec![f.asset(1, b"x")]);
    input.authorities.clear();
    let bytes = export_with_params(&input, b"pw", FAST, &f.device).unwrap();
    let mut art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();
    assert!(art.authority_ledgers().is_empty());
    assert_eq!(
        art.restore(RestoreMode::DryRun, &BTreeMap::new())
            .unwrap()
            .verified,
        1
    );
}

/// A ledger whose admin chain does not verify is refused at `open` even when the exporter
/// signed the manifest over it: the exporter vouches for the bytes, not for the album admin.
#[test]
fn a_forged_authority_ledger_is_refused_on_open() {
    let f = Fix::new();
    let mut input = f.input(vec![f.asset(1, b"x")]);
    let ledger = input.authorities.get_mut(&Uuid::from_u128(ALBUM)).unwrap();
    ledger.entries[0].write_tier_pub =
        HybridSigningKey::from_seed_bytes(&[9; 32], &[9; 32]).verifying_key();
    let bytes = export_with_params(&input, b"pw", FAST, &f.device).unwrap();
    assert!(matches!(
        BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()),
        Err(BackupError::Auth(_))
    ));
}

/// Re-export `bytes` with its manifest core and file paths edited by `edit`, then
/// re-authenticated (HMAC and exporter signature) exactly as an exporter would — so `open`
/// gets past authentication and the check under test is the one that refuses.
fn reauthenticated(
    f: &Fix,
    bytes: &[u8],
    edit: impl FnOnce(&mut ManifestCore, &mut Vec<(String, Vec<u8>)>),
) -> Vec<u8> {
    let mut files = tar_read(bytes).unwrap();
    let (salt, params) = parse_version(&files[0].1).unwrap();
    let keys = ArtifactKeys::derive(b"pw", &salt, params).unwrap();

    let mut manifest: Manifest = cbor::from_slice(&files[1].1).unwrap();
    edit(&mut manifest.core, &mut files);
    let core_bytes = cbor::to_canonical_vec(&manifest.core).unwrap();
    manifest.hmac = keys
        .manifest_mac(&core_bytes)
        .finalize()
        .into_bytes()
        .to_vec();
    manifest.exporter_sig = f.device.sign(SignedKind::BackupManifest, &core_bytes);

    let mut builder = tar::Builder::new(Vec::new());
    for (path, data) in &files {
        if path == "MANIFEST.cbor" {
            tar_append(
                &mut builder,
                path,
                &cbor::to_canonical_vec(&manifest).unwrap(),
            )
            .unwrap();
        } else {
            tar_append(&mut builder, path, data).unwrap();
        }
    }
    builder.into_inner().unwrap()
}

/// Rename the `authority/{ALBUM}` entry to `authority/{to}` in both the manifest and the
/// archive, leaving the ledger bytes (and so their hash) untouched.
fn refile_authority(core: &mut ManifestCore, files: &mut [(String, Vec<u8>)], to: &str) {
    let from = format!("authority/{}", Uuid::from_u128(ALBUM));
    let to = format!("authority/{to}");
    let entry = core.entries.iter_mut().find(|e| e.path == from).unwrap();
    entry.path.clone_from(&to);
    let file = files.iter_mut().find(|(p, _)| *p == from).unwrap();
    file.0 = to;
}

/// An artifact that names another format is refused by name, before any key is derived.
#[test]
fn another_artifact_format_is_refused_by_name() {
    for (named, side) in [("2", "older"), ("4", "newer"), ("x", "older")] {
        let version = String::from_utf8(version_blob(&[7; 32], FAST)).unwrap();
        let other = version.replace(
            &format!("artifact_format={ARTIFACT_FORMAT_VERSION}\n"),
            &format!("artifact_format={named}\n"),
        );
        assert!(matches!(
            parse_version(other.as_bytes()),
            Err(BackupError::Format(message)) if message.contains(side)
        ));
    }
}

/// An artifact under another suite is refused by name: from the header before any key is
/// derived, and from the authenticated manifest whatever the header claims.
#[test]
fn an_unknown_crypto_suite_is_refused_by_name() {
    let refused = |result: Result<(), BackupError>| {
        assert!(
            matches!(&result, Err(BackupError::Format(message)) if message.contains("crypto suite")),
            "{result:?}"
        );
    };
    let version = String::from_utf8(version_blob(&[7; 32], FAST)).unwrap();
    let ours = format!("crypto_suite_id={CRYPTO_SUITE_ID}\n");
    for other in ["crypto_suite_id=9999\n", "crypto_suite_id=x\n", ""] {
        refused(parse_version(version.replace(&ours, other).as_bytes()).map(|_| ()));
    }

    let f = Fix::new();
    let bytes =
        export_with_params(&f.input(vec![f.asset(1, b"x")]), b"pw", FAST, &f.device).unwrap();
    let other = reauthenticated(&f, &bytes, |core, _| core.crypto_suite_id = 9999);
    refused(BackupArtifact::open(&other, b"pw", &f.device.verifying_key()).map(|_| ()));
}

/// An authentic manifest declaring a newer format than this build is refused, not half-read.
#[test]
fn a_newer_artifact_format_is_refused() {
    let f = Fix::new();
    let bytes =
        export_with_params(&f.input(vec![f.asset(1, b"x")]), b"pw", FAST, &f.device).unwrap();
    let newer = reauthenticated(&f, &bytes, |core, _| {
        core.artifact_version = ARTIFACT_FORMAT_VERSION + 1;
    });
    assert!(matches!(
        BackupArtifact::open(&newer, b"pw", &f.device.verifying_key()),
        Err(BackupError::Format(msg)) if msg.contains("newer")
    ));
}

/// An authenticated `authority/{album}` entry whose ledger speaks for another album is refused
/// at `open`: the exporter's signature covers the bytes, not the filing.
#[test]
fn an_authenticated_ledger_filed_under_another_album_is_refused_on_open() {
    let f = Fix::new();
    let bytes =
        export_with_params(&f.input(vec![f.asset(1, b"x")]), b"pw", FAST, &f.device).unwrap();
    let misfiled = reauthenticated(&f, &bytes, |core, files| {
        refile_authority(core, files, &Uuid::from_u128(0xBAD).to_string());
    });
    assert!(matches!(
        BackupArtifact::open(&misfiled, b"pw", &f.device.verifying_key()),
        Err(BackupError::Auth(msg)) if msg.contains("another album")
    ));
}

/// An authenticated authority entry whose name is not an album UUID is refused at `open`.
#[test]
fn an_authority_entry_not_named_by_a_uuid_is_refused_on_open() {
    let f = Fix::new();
    let bytes =
        export_with_params(&f.input(vec![f.asset(1, b"x")]), b"pw", FAST, &f.device).unwrap();
    let unnamed = reauthenticated(&f, &bytes, |core, files| {
        refile_authority(core, files, "not-a-uuid");
    });
    assert!(matches!(
        BackupArtifact::open(&unnamed, b"pw", &f.device.verifying_key()),
        Err(BackupError::Format(msg)) if msg.contains("bad authority entry")
    ));
}

/// A ledger handed in under the wrong album id is refused at export.
#[test]
fn a_ledger_filed_under_another_album_is_refused_at_export() {
    let f = Fix::new();
    let mut input = f.input(vec![f.asset(1, b"x")]);
    let ledger = input.authorities.get_mut(&Uuid::from_u128(ALBUM)).unwrap();
    ledger.album_id = Uuid::from_u128(0xBAD);
    assert!(matches!(
        export_with_params(&input, b"pw", FAST, &f.device),
        Err(BackupError::Format(_))
    ));
}

#[test]
fn dry_run_writes_nothing() {
    let f = Fix::new();
    let bytes =
        export_with_params(&f.input(vec![f.asset(1, b"x")]), b"pw", FAST, &f.device).unwrap();
    let mut art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();
    let r = art.restore(RestoreMode::DryRun, &BTreeMap::new()).unwrap();
    // DryRun verifies (decrypts) but returns nothing to write.
    assert_eq!(r.verified, 1);
    assert!(r.applied.is_empty());
}

/// A source that pushes its bytes in small pieces and may declare a size it does not hold —
/// the shape of a streamed original, with the faults a source can have.
#[derive(Debug)]
struct Trickle {
    bytes: Vec<u8>,
    declared: u64,
}

impl Trickle {
    fn honest(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.to_vec(),
            declared: bytes.len() as u64,
        }
    }
}

impl CiphertextSource for Trickle {
    fn size(&self) -> u64 {
        self.declared
    }

    fn write_to(&self, writer: &mut dyn Write) -> io::Result<Hash32> {
        for piece in self.bytes.chunks(7) {
            writer.write_all(piece)?;
        }
        Ok(hash::hash_bytes(&self.bytes))
    }
}

/// The artifact's bytes do not depend on whether an entry body was held or streamed: a
/// streamed entry is the buffered entry, header, body and padding, at every padding
/// boundary.
#[test]
fn a_streamed_entry_is_byte_identical_to_a_buffered_one() {
    for len in [0, 1, 511, 512, 513, 1024, 70_000] {
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let path = format!("blobs/{}", hash::hash_bytes(&data).to_hex());

        let mut buffered = tar::Builder::new(Vec::new());
        tar_append(&mut buffered, &path, &data).unwrap();
        tar_append(&mut buffered, "meta/next", b"after").unwrap();

        let mut streamed = tar::Builder::new(Vec::new());
        tar_append_stream(
            &mut streamed,
            &path,
            &Trickle::honest(&data),
            hash::hash_bytes(&data),
        )
        .unwrap();
        tar_append(&mut streamed, "meta/next", b"after").unwrap();

        assert_eq!(
            streamed.into_inner().unwrap(),
            buffered.into_inner().unwrap(),
            "entry of {len} bytes"
        );
    }
}

/// Exporting from a streamed source writes the same artifact as exporting the same bytes
/// from memory, and it opens and restores.
#[test]
fn an_artifact_streamed_from_its_sources_matches_one_exported_from_memory() {
    let f = Fix::new();
    let held = vec![f.asset(1, b"alpha"), f.asset(2, &[0x5A; 200_000])];
    let streamed: Vec<BackupAsset> = held
        .iter()
        .map(|a| {
            let mut bytes = Vec::new();
            a.ciphertext.write_to(&mut bytes).unwrap();
            BackupAsset {
                ciphertext: Arc::new(Trickle::honest(&bytes)),
                ..a.clone()
            }
        })
        .collect();
    let salt = [9; 32];
    let from_memory =
        export_with_salt_and_params(&f.input(held), b"pw", salt, FAST, &f.device).unwrap();
    let mut from_sources = Vec::new();
    let written = export_inner(
        &f.input(streamed),
        b"pw",
        salt,
        FAST,
        &f.device,
        &mut from_sources,
    )
    .unwrap();

    assert_eq!(written, from_sources.len() as u64);
    assert_equal_once_opened(&f, &from_sources, &from_memory);
    let mut art = BackupArtifact::open(&from_sources, b"pw", &f.device.verifying_key()).unwrap();
    let r = art.restore(RestoreMode::Commit, &BTreeMap::new()).unwrap();
    assert_eq!(r.applied.len(), 2);
}

/// A source whose bytes are not the ones its manifest commits to fails the export, rather
/// than writing an artifact whose MANIFEST names an address its blob does not have.
#[test]
fn a_source_that_disagrees_with_its_manifest_fails_the_export() {
    let f = Fix::new();
    let good = f.asset(1, b"alpha");
    let mut bytes = Vec::new();
    good.ciphertext.write_to(&mut bytes).unwrap();

    let mut flipped = bytes.clone();
    flipped[0] ^= 1;
    let short = Trickle {
        bytes: bytes[..bytes.len() - 1].to_vec(),
        declared: bytes.len() as u64,
    };
    for source in [
        Arc::new(Trickle::honest(&flipped)) as Arc<dyn CiphertextSource>,
        Arc::new(short),
    ] {
        let asset = BackupAsset {
            ciphertext: source,
            ..good.clone()
        };
        assert!(matches!(
            export_with_params(&f.input(vec![asset]), b"pw", FAST, &f.device),
            Err(BackupError::Corrupt(_))
        ));
    }
}

/// Two ledgers sealed under one wrap key carry their own nonces.
#[test]
fn every_ledger_seal_draws_its_own_nonce() {
    let keys = ArtifactKeys::derive(b"pw", &[9; 32], FAST).unwrap();
    let ledger = AmkLedger {
        entries: vec![(Uuid::from_u128(ALBUM), 1, [0x11; 32])],
    };
    let (a, b) = (keys.seal_ledger(&ledger), keys.seal_ledger(&ledger));
    assert_ne!(a[..LEDGER_NONCE_LEN], b[..LEDGER_NONCE_LEN]);
    for sealed in [a, b] {
        assert_eq!(keys.open_ledger(&sealed).unwrap().entries, ledger.entries);
    }
}

/// The key that encrypts the ledger, the key that authenticates the MANIFEST and the wrap key
/// they come from are three keys.
#[test]
fn the_ledger_and_the_manifest_are_keyed_apart() {
    let f = Fix::new();
    let salt = [9; 32];
    let input = f.input(vec![f.asset(1, b"x")]);
    let bytes = export_with_salt_and_params(&input, b"pw", salt, FAST, &f.device).unwrap();
    let files = tar_read(&bytes).unwrap();
    let manifest: Manifest = cbor::from_slice(&files[1].1).unwrap();
    let core = cbor::to_canonical_vec(&manifest.core).unwrap();

    let wrap_key = pwkdf::derive_wrap_key(b"pw", &salt, FAST).unwrap();
    let keys = ArtifactKeys::derive(b"pw", &salt, FAST).unwrap();
    let opens = |seal: [u8; 32], mac: [u8; 32]| {
        let keys = ArtifactKeys { seal, mac };
        (
            keys.open_ledger(&files[2].1).is_ok(),
            keys.manifest_mac(&core)
                .verify_slice(&manifest.hmac)
                .is_ok(),
        )
    };
    assert_eq!(opens(keys.seal, keys.mac), (true, true));
    assert_eq!(opens(keys.mac, keys.seal), (false, false));
    assert_eq!(opens(*wrap_key, *wrap_key), (false, false));
}

/// A ledger shorter than its nonce is refused, not read past.
#[test]
fn a_truncated_ledger_is_refused() {
    let keys = ArtifactKeys::derive(b"pw", &[9; 32], FAST).unwrap();
    assert!(keys.open_ledger(&[0; LEDGER_NONCE_LEN - 1]).is_err());
    assert!(keys.open_ledger(&[0; LEDGER_NONCE_LEN]).is_err());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// A MANIFEST from a newer writer authenticates over the keys it added, its entries' included,
    /// and not without them.
    #[test]
    fn a_backup_manifest_keeps_unknown_keys_under_both_authenticators(unknown in unknown_keys()) {
        let f = Fix::new();
        let path = format!("docs/album/{}", Uuid::from_u128(ALBUM));
        let (core, _) = doc_listing(&[&path], 1);
        let bytes = from_newer_writer(&core, &unknown, &["entries"]);
        let keys = ArtifactKeys { seal: [1; 32], mac: [2; 32] };
        let tag = keys.manifest_mac(&bytes).finalize().into_bytes();
        let signature = f.device.sign(SignedKind::BackupManifest, &bytes);
        let authentic = |core: &ManifestCore| {
            let bytes = cbor::to_canonical_vec(core).unwrap();
            (
                keys.manifest_mac(&bytes).verify_slice(&tag).is_ok(),
                f.device.verifying_key().verify(SignedKind::BackupManifest, &bytes, &signature),
            )
        };
        let received: ManifestCore = cbor::from_slice(&bytes).unwrap();
        prop_assert_eq!(authentic(&received), (true, true));
        let mut stripped = received.clone();
        stripped.unknown.clear();
        prop_assert_eq!(authentic(&stripped), (false, false));
        let mut stripped = received;
        stripped.entries[0].unknown.clear();
        prop_assert_eq!(authentic(&stripped), (false, false));
    }
}

/// An artifact somewhere else, as a file is: what it holds can change while it is open. Records
/// the largest read asked of it and how many bytes were read in all.
#[derive(Clone, Default)]
struct Shared {
    bytes: std::rc::Rc<std::cell::RefCell<Vec<u8>>>,
    at: u64,
    largest: std::rc::Rc<std::cell::Cell<usize>>,
    total: std::rc::Rc<std::cell::Cell<u64>>,
}

impl Shared {
    fn holding(bytes: Vec<u8>) -> Self {
        Self {
            bytes: std::rc::Rc::new(std::cell::RefCell::new(bytes)),
            ..Self::default()
        }
    }

    /// Flip one bit of the body of the entry `path`, `at` bytes in.
    fn flip(&self, path: &str, at: u64) {
        let position = {
            let bytes = self.bytes.borrow();
            let mut archive = tar::Archive::new(bytes.as_slice());
            archive
                .entries()
                .unwrap()
                .map(Result::unwrap)
                .find(|entry| entry.path().unwrap().to_str() == Some(path))
                .map(|entry| entry.raw_file_position() + at)
                .unwrap()
        };
        self.bytes.borrow_mut()[position as usize] ^= 1;
    }
}

impl Read for Shared {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let bytes = self.bytes.borrow();
        let rest = bytes.get(self.at as usize..).unwrap_or_default();
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        self.at += n as u64;
        self.largest.set(self.largest.get().max(buf.len()));
        self.total.set(self.total.get() + n as u64);
        Ok(n)
    }
}

impl Seek for Shared {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        self.at = match to {
            io::SeekFrom::Start(at) => at,
            io::SeekFrom::Current(by) => self.at.checked_add_signed(by).unwrap(),
            io::SeekFrom::End(by) => (self.bytes.borrow().len() as u64)
                .checked_add_signed(by)
                .unwrap(),
        };
        Ok(self.at)
    }
}

/// An artifact of one asset with a several-chunk original, and that asset's ciphertext path.
fn one_large_original(f: &Fix, plaintext: &[u8]) -> (Shared, Uuid, String) {
    let asset = f.asset(1, plaintext);
    let id = asset.asset_id;
    let hash = asset.provenance[0].manifest.core.ciphertext_hash;
    let bytes = export_with_params(&f.input(vec![asset]), b"pw", FAST, &f.device).unwrap();
    (
        Shared::holding(bytes),
        id,
        format!("blobs/{}", hash.to_hex()),
    )
}

/// C4: the verifying pass reads an original once, a small buffer at a time, and the committing
/// pass once more.
#[test]
fn an_original_is_streamed_once_to_verify_and_once_to_commit() {
    let f = Fix::new();
    let plaintext: Vec<u8> = (0..1_500_000u32).map(|i| (i % 251) as u8).collect();
    let (source, id, _) = one_large_original(&f, &plaintext);
    let len = source.bytes.borrow().len() as u64;

    let mut art =
        BackupArtifact::open_from(source.clone(), b"pw", &f.device.verifying_key()).unwrap();
    let verified = source.total.get();
    assert!(
        verified < len + len / 10,
        "verifying read {verified} bytes of a {len}-byte artifact"
    );
    let restored = art.restored(&id).unwrap();
    assert_eq!(restored.plaintext_hash, hash::hash_bytes(&plaintext));
    assert_eq!(restored.plaintext_size, plaintext.len() as u64);
    assert_eq!(plaintext_of(&mut art, &id), plaintext);
    assert!(source.total.get() - verified < len + len / 10);
    assert!(
        source.largest.get() <= 64 * 1024,
        "asked for {} bytes at once",
        source.largest.get()
    );
}

/// What the verifying pass accepted is checked again as it is committed: an original or a record
/// that changed in between is refused by name, whichever chunk it changed in.
#[test]
fn an_artifact_that_changes_between_the_passes_is_caught() {
    let f = Fix::new();
    let plaintext = vec![0x5A; 200_000];
    for at in [0, 100_000, 200_000] {
        let (source, id, blob) = one_large_original(&f, &plaintext);
        let mut art =
            BackupArtifact::open_from(source.clone(), b"pw", &f.device.verifying_key()).unwrap();
        source.flip(&blob, at);
        let mut out = Vec::new();
        assert_eq!(
            art.write_plaintext(&id, &mut out),
            Err(BackupError::Changed(blob))
        );
        assert!(out.len() < plaintext.len(), "no whole original came out");
    }

    let (source, id, _) = one_large_original(&f, &plaintext);
    let mut art =
        BackupArtifact::open_from(source.clone(), b"pw", &f.device.verifying_key()).unwrap();
    let meta = format!("meta/{id}");
    source.flip(&meta, 3);
    assert_eq!(art.restored(&id).unwrap_err(), BackupError::Changed(meta));

    // Cut short rather than altered.
    let (source, id, blob) = one_large_original(&f, &plaintext);
    let mut art =
        BackupArtifact::open_from(source.clone(), b"pw", &f.device.verifying_key()).unwrap();
    source.bytes.borrow_mut().truncate(100_000);
    assert_eq!(
        art.write_plaintext(&id, &mut io::sink()),
        Err(BackupError::Changed(blob))
    );
}

/// An artifact cut anywhere does not open, wherever the cut falls short of its last entry's end.
#[test]
fn a_truncated_artifact_does_not_open() {
    let f = Fix::new();
    let (source, _, _) = one_large_original(&f, &vec![0x5A; 200_000]);
    let whole = source.bytes.borrow().clone();
    let end = tar_end(&whole);
    for cut in [100, 2_000, whole.len() / 2, end - 1] {
        assert!(
            BackupArtifact::open(&whole[..cut], b"pw", &f.device.verifying_key()).is_err(),
            "cut at {cut} of {}",
            whole.len()
        );
    }
}

/// Where the last entry's body ends.
fn tar_end(bytes: &[u8]) -> usize {
    let mut archive = tar::Archive::new(bytes);
    archive
        .entries()
        .unwrap()
        .map(Result::unwrap)
        .map(|entry| (entry.raw_file_position() + entry.size()) as usize)
        .max()
        .unwrap()
}

/// An original that hashes but does not open, or opens to another length than its head signs, is
/// its own asset's failure, found by the verifying pass; the rest restore.
#[test]
fn an_original_that_does_not_open_is_one_assets_failure() {
    let f = Fix::new();
    let resigned = |id: u128, edit: fn(&mut MCore)| {
        let mut asset = f.asset(id, b"sealed under something else");
        let mut core = asset.provenance[0].manifest.core.clone();
        edit(&mut core);
        asset.provenance[0].manifest = core.sign(&f.device, &f.write).unwrap();
        asset
    };
    let wrong_key = resigned(1, |core| core.nonce_prefix[0] ^= 1);
    let wrong_length = resigned(2, |core| core.plaintext_size += 1);
    let input = f.input(vec![wrong_key, wrong_length, f.asset(3, b"sound")]);
    let bytes = export_with_params(&input, b"pw", FAST, &f.device).unwrap();

    let mut art = BackupArtifact::open(&bytes, b"pw", &f.device.verifying_key()).unwrap();
    for id in [1, 2] {
        let id = Uuid::from_u128(id);
        assert!(matches!(art.restored(&id), Err(BackupError::Auth(_))));
        assert!(matches!(
            art.write_plaintext(&id, &mut io::sink()),
            Err(BackupError::Auth(_))
        ));
    }
    assert_eq!(plaintext_of(&mut art, &Uuid::from_u128(3)), b"sound");
}

/// A sealed payload that is held whole is refused by the size its entry has, before it is read.
#[test]
fn an_entry_over_the_whole_payload_bound_is_refused_by_its_size() {
    use crate::crypto::encryption::MAX_BLOB_LEN;

    let mut tar = tar::Builder::new(Vec::new());
    for (path, len) in [("meta/at", MAX_BLOB_LEN), ("meta/over", MAX_BLOB_LEN + 1)] {
        let mut header = tar::Header::new_gnu();
        header.set_size(len as u64);
        header.set_cksum();
        tar.append_data(&mut header, path, std::io::repeat(0).take(len as u64))
            .unwrap();
    }
    let entries = Entries::index(std::io::Cursor::new(tar.into_inner().unwrap())).unwrap();
    entries.hold_whole("meta/at").unwrap();
    assert!(matches!(
        entries.hold_whole("meta/over"),
        Err(BackupError::Corrupt(_))
    ));
}
