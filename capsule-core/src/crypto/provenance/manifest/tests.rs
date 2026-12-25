use super::*;
use crate::crypto::keys::HybridSigningKey;
use crate::crypto::primitives::{CRYPTO_SUITE_ID, PROTOCOL_VERSION};

fn core(action: Action, prior: Option<Hash32>) -> ManifestCore {
    ManifestCore {
        version: ASSET_MANIFEST_VERSION.into(),
        crypto_suite_id: CRYPTO_SUITE_ID,
        protocol_version: PROTOCOL_VERSION.into(),
        file_id: Uuid::from_u128(0xF11E),
        album_id: Uuid::from_u128(0xA1),
        amk_version: AmkVersion(1),
        ciphertext_hash: Hash32([0xCC; 32]),
        plaintext_size: 1024,
        chunk_size: 65_520,
        nonce_prefix: [1, 2, 3, 4, 5, 6, 7],
        key_commitment: Hash32([0; 32]),
        chunk_root: Hash32([0; 32]),
        key_mode: KeyMode::Derived,
        wrapped_file_key: None,
        key_epoch: None,
        sealed_epoch: None,
        departed: None,
        metadata_blob_hash: None,
        metadata_key_commitment: None,
        created_by_user: Uuid::from_u128(0x05E2),
        created_by_device: Uuid::from_u128(0xD1),
        client_version: "capsule-cli/0.1.0".into(),
        timestamp: "2026-05-31T12:00:00Z".into(),
        action,
        prior_provenance_hash: prior,
        retention_until: None,
        upgraded_from: None,
        checkpoint: None,
        unknown: BTreeMap::new(),
    }
}

#[test]
fn sign_produces_two_verifiable_signatures() {
    let device = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let write = HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32]);
    let m = core(Action::Create, None).sign(&device, &write).unwrap();

    let bytes = m.signing_bytes();
    assert!(
        device
            .verifying_key()
            .verify(SignedKind::AssetManifest, &bytes, &m.device_sig)
    );
    assert!(
        write
            .verifying_key()
            .verify(SignedKind::AssetManifest, &bytes, &m.write_sig)
    );
}

#[test]
fn signing_bytes_are_canonical_and_stable() {
    let device = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let write = HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32]);
    let m = core(Action::Create, None).sign(&device, &write).unwrap();
    // The core round-trips through canonical CBOR unchanged, and the full manifest too.
    let back: AssetManifest = cbor::from_slice(&cbor::to_canonical_vec(&m).unwrap()).unwrap();
    assert_eq!(back, m);
    assert_eq!(back.signing_bytes(), m.signing_bytes());
}

/// A wrapped-file-key length (`structural_ok` is length-agnostic; the real length is
/// pinned by `crate::crypto::encryption::WRAPPED_FILE_KEY_LEN`).
const WRAPPED_LEN: usize = crate::crypto::encryption::WRAPPED_FILE_KEY_LEN;

/// A structurally-valid core for `action` (correct prior placement + `metadata_blob_hash`
/// present exactly on the metadata-bearing actions), so tests can perturb exactly one field.
fn valid_core(action: Action) -> ManifestCore {
    let prior = (!action.is_create()).then_some(Hash32([1; 32]));
    let mut c = core(action, prior);
    c.metadata_blob_hash = action.binds_metadata_blob().then_some(Hash32([0x4D; 32]));
    c.metadata_key_commitment = c.metadata_blob_hash;
    c
}

#[test]
fn structural_rules_prior_hash_and_retention() {
    // create + null prior: ok.
    assert!(
        valid_core(Action::Create)
            .sign(&dev(), &wt())
            .unwrap()
            .structural_ok()
    );
    // create + non-null prior: violation.
    let mut c = valid_core(Action::Create);
    c.prior_provenance_hash = Some(Hash32([1; 32]));
    assert!(!c.sign(&dev(), &wt()).unwrap().structural_ok());
    // non-create + null prior: violation.
    let mut c = valid_core(Action::Replace);
    c.prior_provenance_hash = None;
    assert!(!c.sign(&dev(), &wt()).unwrap().structural_ok());
    // non-create + non-null prior: ok.
    assert!(
        valid_core(Action::Replace)
            .sign(&dev(), &wt())
            .unwrap()
            .structural_ok()
    );

    // retention only on delete.
    let mut c = valid_core(Action::MetadataUpdate);
    c.retention_until = Some("2026-07-01T00:00:00Z".into());
    assert!(!c.sign(&dev(), &wt()).unwrap().structural_ok());
    let mut d = valid_core(Action::Delete);
    d.retention_until = Some("2026-07-01T00:00:00Z".into());
    assert!(d.sign(&dev(), &wt()).unwrap().structural_ok());
}

#[test]
fn structural_rule_wrapped_file_key_present_iff_wrapped() {
    // derived (default) + absent: ok.
    assert!(
        valid_core(Action::Create)
            .sign(&dev(), &wt())
            .unwrap()
            .structural_ok()
    );
    // wrapped + present: ok.
    let mut c = valid_core(Action::Create);
    c.key_mode = KeyMode::Wrapped;
    c.wrapped_file_key = Some(WrappedFileKey(vec![0xAB; WRAPPED_LEN]));
    assert!(c.sign(&dev(), &wt()).unwrap().structural_ok());
    // wrapped + absent: violation.
    let mut c = valid_core(Action::Create);
    c.key_mode = KeyMode::Wrapped;
    c.wrapped_file_key = None;
    assert!(!c.sign(&dev(), &wt()).unwrap().structural_ok());
    // derived + present: violation.
    let mut c = valid_core(Action::Create);
    c.key_mode = KeyMode::Derived;
    c.wrapped_file_key = Some(WrappedFileKey(vec![0xAB; WRAPPED_LEN]));
    assert!(!c.sign(&dev(), &wt()).unwrap().structural_ok());
}

/// The epoch of the file key is written only where it is not the epoch of the record, and by nothing
/// that brings its own file.
#[test]
fn structural_rule_key_epoch_is_an_earlier_one_of_a_kept_file() {
    let allowed = |action, key_epoch| {
        let mut core = valid_core(action);
        core.amk_version = AmkVersion(3);
        core.key_epoch = key_epoch;
        core.sign(&dev(), &wt()).unwrap().structural_ok()
    };
    for action in [Action::MetadataUpdate, Action::Delete, Action::TrashRestore] {
        assert!(allowed(action, None));
        assert!(allowed(action, Some(AmkVersion(1))));
        assert!(!allowed(action, Some(AmkVersion(3))));
        assert!(!allowed(action, Some(AmkVersion(4))));
    }
    for action in [Action::Create, Action::Replace] {
        assert!(allowed(action, None));
        assert!(!allowed(action, Some(AmkVersion(1))));
    }
}

/// A replacement is the client's own content, so its key is derived however consistent the two
/// wrapped-key fields are.
#[test]
fn a_replace_never_carries_a_wrapped_file_key() {
    for action in [
        Action::Create,
        Action::MetadataUpdate,
        Action::Delete,
        Action::TrashRestore,
        Action::Replace,
    ] {
        let mut c = valid_core(action);
        c.key_mode = KeyMode::Wrapped;
        c.wrapped_file_key = Some(WrappedFileKey(vec![0xAB; WRAPPED_LEN]));
        assert_eq!(
            c.sign(&dev(), &wt()).unwrap().structural_ok(),
            action != Action::Replace,
            "{action:?}"
        );
    }
}

/// The `metadata_blob_hash` presence-by-action rule: present exactly on
/// `create | replace | metadata-update`, absent on the other four.
#[test]
fn structural_rule_metadata_blob_hash_present_iff_action_binds() {
    for action in [
        Action::Create,
        Action::Replace,
        Action::Delete,
        Action::MetadataUpdate,
        Action::DerivativeAdd,
        Action::DerivativeReplace,
        Action::TrashRestore,
    ] {
        let binds = action.binds_metadata_blob();
        // The action's canonical presence is well-formed.
        assert!(
            valid_core(action)
                .sign(&dev(), &wt())
                .unwrap()
                .structural_ok(),
            "{action:?} canonical presence must be structurally ok"
        );
        // Flip the presence: a metadata-bearing action missing the hash, or a non-bearing
        // action carrying one, is a structural violation.
        let mut c = valid_core(action);
        c.metadata_blob_hash = if binds {
            None
        } else {
            Some(Hash32([0x4D; 32]))
        };
        c.metadata_key_commitment = c.metadata_blob_hash;
        assert!(
            !c.clone().sign(&dev(), &wt()).unwrap().structural_ok(),
            "{action:?} with flipped metadata_blob_hash presence must be rejected"
        );
        // The hash and the commitment come together or not at all.
        let mut c = valid_core(action);
        c.metadata_key_commitment = (!binds).then_some(Hash32([0x4D; 32]));
        assert!(
            !c.sign(&dev(), &wt()).unwrap().structural_ok(),
            "{action:?} with one of the two must be rejected"
        );
    }
}

fn derivative_core() -> DerivativeCore {
    DerivativeCore {
        version: DERIVATIVE_MANIFEST_VERSION.into(),
        crypto_suite_id: CRYPTO_SUITE_ID,
        protocol_version: Some(PROTOCOL_VERSION.into()),
        amk_version: Some(AmkVersion(1)),
        source_asset_id: Uuid::from_u128(0xF11E),
        role: DerivativeRole::Thumbnail,
        format: "image/avif".into(),
        ciphertext_hash: Hash32([0xAB; 32]),
        nonce_prefix: [9, 8, 7, 6, 5, 4, 3],
        plaintext_size: 1,
        key_commitment: Hash32([0; 32]),
        chunk_root: Hash32([0; 32]),
        generated_by_device: Uuid::from_u128(0xD1),
        generated_by_client: "capsule-cli/0.1.0".into(),
        model_id: None,
        model_version: None,
        generator: None,
        generated_at: "2026-05-31T12:00:00Z".into(),
        prior_provenance_hash: None,
        unknown: Default::default(),
    }
}

#[test]
fn derivative_chain_is_independent() {
    let device = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let write = HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32]);
    let dm = derivative_core().sign(&device, &write).unwrap();
    assert!(write.verifying_key().verify(
        SignedKind::DerivativeManifest,
        &dm.core.signing_bytes(),
        &dm.write_sig
    ));
}

fn dev() -> HybridSigningKey {
    HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32])
}
fn wt() -> HybridSigningKey {
    HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32])
}

/// The wire-presence contract for the fields added within `asset-manifest/v1`
/// (`key_mode`, `wrapped_file_key`, `metadata_blob_hash`): at their defaults they are
/// ABSENT map keys, so manifests signed before the fields existed re-verify
/// byte-identically. See the wire-presence rules in
/// <https://docs/design/cryptography/provenance/>.
#[test]
fn default_new_fields_are_wire_absent() {
    let bytes = core(Action::Create, None).signing_bytes();
    let value: ciborium::Value = cbor::from_slice(&bytes).unwrap();
    let map = value.as_map().expect("manifest core encodes as a CBOR map");
    let keys: Vec<&str> = map.iter().filter_map(|(k, _)| k.as_text()).collect();
    assert!(
        !keys.contains(&"key_mode"),
        "derived key_mode must be wire-absent"
    );
    assert!(!keys.contains(&"wrapped_file_key"));
    assert!(!keys.contains(&"metadata_blob_hash"));
    // The pre-existing options keep their legacy present-null encoding.
    assert!(keys.contains(&"prior_provenance_hash"));
    assert!(keys.contains(&"retention_until"));
}

#[test]
fn wrapped_fields_round_trip_as_byte_strings() {
    let mut c = core(Action::Create, None);
    c.key_mode = KeyMode::Wrapped;
    c.wrapped_file_key = Some(WrappedFileKey(vec![0xAB; 60]));
    c.metadata_blob_hash = Some(Hash32([0x4D; 32]));
    let m = c.sign(&dev(), &wt()).unwrap();
    let back: AssetManifest = cbor::from_slice(&cbor::to_canonical_vec(&m).unwrap()).unwrap();
    assert_eq!(back, m);
    assert_eq!(back.signing_bytes(), m.signing_bytes());

    let value: ciborium::Value = cbor::from_slice(&m.signing_bytes()).unwrap();
    let map = value.as_map().unwrap();
    let wrapped = map
        .iter()
        .find(|(k, _)| k.as_text() == Some("wrapped_file_key"))
        .map(|(_, v)| v)
        .expect("wrapped_file_key present when key_mode = wrapped");
    assert!(
        wrapped.is_bytes(),
        "wrapped_file_key must encode as a CBOR byte string"
    );
    // A populated `metadata_blob_hash` (create binds a blob) likewise encodes as a byte
    // string, not an array of integers — the byte-identity vector for the present state.
    let blob_hash = map
        .iter()
        .find(|(k, _)| k.as_text() == Some("metadata_blob_hash"))
        .map(|(_, v)| v)
        .expect("metadata_blob_hash present on a create manifest");
    assert!(
        blob_hash.is_bytes(),
        "metadata_blob_hash must encode as a CBOR byte string"
    );
}
/// An absent lineage is **wire-absent**, and adding the field moved no signature.
///
/// The `dek_public` discipline, applied to `upgraded_from`. A present-`null` inside a
/// signed core changes `signing_bytes` and silently breaks re-verification of every manifest
/// written before the field existed — a failure that shows up as "the signature is wrong"
/// long after the commit that caused it.
#[test]
fn an_absent_lineage_is_wire_absent_and_does_not_move_the_signature() {
    let core = core(Action::Create, None);
    let encoded = core.signing_bytes();
    let decoded: ciborium::Value =
        ciborium::from_reader(encoded.as_slice()).expect("canonical CBOR decodes");
    let Value::Map(entries) = decoded else {
        panic!("a manifest core encodes as a map")
    };
    assert!(
        !entries.iter().any(|(key, _)| {
            matches!(key, ciborium::Value::Text(name) if name == "upgraded_from")
        }),
        "the key must be absent, not present-null"
    );

    // And a lineage that *is* present round-trips, so absence is a choice rather than the
    // only thing the encoding can express.
    let mut forked = core;
    forked.upgraded_from = Some(crate::crypto::upgrade::UpgradeLineage {
        old_album_id: Uuid::from_u128(0xA0),
        intent_id: Uuid::from_u128(0x1),
        frozen_state_hash: Hash32([0xEE; 32]),
        from_suite_id: 1,
        to_suite_id: 1,
        unknown: Default::default(),
    });
    let present = forked.signing_bytes();
    assert_ne!(
        present, encoded,
        "a lineage is signed over, so it has to change what the signature covers"
    );
    let back: ManifestCore =
        crate::cbor::from_slice(&present).expect("a core with a lineage decodes");
    assert_eq!(back.upgraded_from, forked.upgraded_from);
}

#[test]
fn a_derivative_manifest_names_its_newer_version_before_anything_else() {
    // A later schema may add a role this build has no name for; what it reports is the version.
    let map = |entries: Vec<(&str, Value)>| {
        Value::Map(entries.into_iter().map(|(k, v)| (k.into(), v)).collect())
    };
    let bytes = |version: &str, protocol: &str| {
        let core = map(vec![
            ("version", version.into()),
            ("protocol_version", protocol.into()),
            ("role", "hologram".into()),
        ]);
        cbor::to_canonical_vec(&map(vec![("core", core)])).expect("encodes")
    };
    assert_eq!(
        DerivativeManifest::decode(&bytes("derivative-manifest/v2", "2026-05-31")).map(|_| ()),
        Err(NewerVersion::Derivative(2).into())
    );
    assert_eq!(
        DerivativeManifest::decode(&bytes(DERIVATIVE_MANIFEST_VERSION, "2999-01-01")).map(|_| ()),
        Err(NewerVersion::Protocol(jiff::civil::date(2999, 1, 1)).into())
    );
    assert!(matches!(
        DerivativeManifest::decode(&bytes(DERIVATIVE_MANIFEST_VERSION, "2026-05-31")),
        Err(RecordDecodeError::Malformed(_))
    ));
    assert_eq!(
        ManifestSchema::of_derivative(ASSET_MANIFEST_VERSION),
        ManifestSchema::Unsupported
    );
    assert_eq!(
        ManifestSchema::of(DERIVATIVE_MANIFEST_VERSION),
        ManifestSchema::Unsupported
    );
}

/// What made a derivative is under its signature, a manifest from before the field reads as it did,
/// and the reserved `cuts` survive a reader that does not know them.
#[test]
fn a_derivative_signs_its_generator_and_reads_without_one() {
    let mut core = derivative_core();
    let without = core.signing_bytes();
    let read: DerivativeCore = crate::cbor::from_slice(&without).unwrap();
    assert_eq!(read.generator, None);
    assert!(
        !without.windows(9).any(|w| w == b"generator"),
        "an absent generator is absent on the wire"
    );

    core.generator = Some(Generator {
        family: GeneratorFamily::Still,
        version: 3,
        params: 7,
    });
    let with = core.signing_bytes();
    assert_ne!(with, without);
    let read: DerivativeCore = crate::cbor::from_slice(&with).unwrap();
    assert_eq!(read, core);

    let Value::Map(mut keys) = crate::cbor::from_slice(&with).unwrap() else {
        panic!("a core is a map");
    };
    keys.push(("cuts".into(), Value::Array(vec![1.into()])));
    let later = crate::cbor::to_canonical_vec(&Value::Map(keys)).unwrap();
    let read: DerivativeCore = crate::cbor::from_slice(&later).unwrap();
    assert!(read.unknown.contains_key("cuts"));
    assert_eq!(read.signing_bytes(), later);
}

/// A departure is a delete with one signed word more, which nothing else may carry and which is
/// not written when it is not said.
#[test]
fn only_a_delete_is_a_departure() {
    let device = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let write = HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32]);
    let ok = |core: &ManifestCore| core.clone().sign(&device, &write).unwrap().structural_ok();
    let mut core = valid_core(Action::Delete);
    let plain = core.signing_bytes();
    assert!(!plain.windows(8).any(|w| w == b"departed"));
    core.departed = Some(Uuid::from_bytes([5; 16]));
    assert!(ok(&core));
    assert_ne!(core.signing_bytes(), plain);
    let back: ManifestCore = cbor::from_slice(&core.signing_bytes()).unwrap();
    assert_eq!(back, core);
    let mut restore = valid_core(Action::TrashRestore);
    assert!(ok(&restore));
    restore.departed = Some(Uuid::from_bytes([5; 16]));
    assert!(!ok(&restore));
}

/// An entry's manifest names the epoch in its original's header, which belongs to another album:
/// only a wrapped key goes with one, every later record repeats it, and nothing else writes it.
#[test]
fn only_a_wrapped_key_names_the_epoch_an_original_was_sealed_in() {
    let device = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let write = HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32]);
    let signed = |core: ManifestCore| core.sign(&device, &write).unwrap();
    let mut entry = valid_core(Action::Create);
    entry.key_mode = KeyMode::Wrapped;
    entry.wrapped_file_key = Some(WrappedFileKey(vec![7; WRAPPED_LEN]));
    assert_eq!(entry.stream_id().key_epoch, NO_EPOCH);
    entry.sealed_epoch = Some(AmkVersion(9));
    assert_eq!(entry.stream_id().key_epoch, 9);
    assert_eq!(entry.described_original().key_epoch, 9);
    let entry = signed(entry);
    assert!(entry.structural_ok());
    let bytes = cbor::to_canonical_vec(&entry).unwrap();
    assert_eq!(cbor::from_slice::<AssetManifest>(&bytes).unwrap(), entry);

    let mut next = entry.core.clone();
    next.action = Action::Delete;
    assert!(next.keeps_file_key_of(&entry.core));
    next.sealed_epoch = None;
    assert!(!next.keeps_file_key_of(&entry.core));

    let mut derived = valid_core(Action::Create);
    let absent = b"sealed_epoch";
    let bytes = derived.signing_bytes();
    assert!(!bytes.windows(absent.len()).any(|w| w == absent));
    derived.sealed_epoch = Some(AmkVersion(9));
    assert!(!signed(derived).structural_ok());
}
