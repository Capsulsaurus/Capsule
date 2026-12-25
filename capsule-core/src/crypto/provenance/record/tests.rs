use super::*;
use crate::crypto::keys::{AmkVersion, HybridSigningKey};
use crate::crypto::primitives::{CRYPTO_SUITE_ID, PROTOCOL_VERSION};
use crate::crypto::provenance::{ASSET_MANIFEST_VERSION, Action, KeyMode, ManifestCore};

const ASSET: u128 = 0xF11E;

fn dev() -> HybridSigningKey {
    HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32])
}
fn wt() -> HybridSigningKey {
    HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32])
}

fn record(action: Action, prior: Option<Hash32>) -> ProvenanceRecord {
    let core = ManifestCore {
        version: ASSET_MANIFEST_VERSION.into(),
        crypto_suite_id: CRYPTO_SUITE_ID,
        protocol_version: PROTOCOL_VERSION.into(),
        file_id: Uuid::from_u128(ASSET),
        album_id: Uuid::from_u128(0xA1),
        amk_version: AmkVersion(1),
        ciphertext_hash: Hash32([0xCC; 32]),
        plaintext_size: 10,
        chunk_size: 65_520,
        nonce_prefix: [0; 7],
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
        client_version: "t".into(),
        timestamp: "2026-05-31T00:00:00Z".into(),
        action,
        prior_provenance_hash: prior,
        upgraded_from: None,
        checkpoint: None,
        retention_until: None,
        unknown: Default::default(),
    };
    ProvenanceRecord::new(
        Uuid::from_u128(ASSET),
        core.sign(&dev(), &wt()).unwrap(),
        prior,
    )
}

#[test]
fn the_version_leads_the_canonical_encoding() {
    let bytes = cbor::to_canonical_vec(&record(Action::Create, None)).unwrap();
    let value: ciborium::Value = cbor::from_slice(&bytes).unwrap();
    let first = value.as_map().unwrap().first().unwrap();
    assert_eq!(first.0.as_text(), Some("version"));
    assert_eq!(
        ProvenanceRecord::decode(&bytes).unwrap(),
        record(Action::Create, None)
    );
}

/// Re-encode `rec` with its `version` replaced by `version` (or removed for `None`).
fn with_version(rec: &ProvenanceRecord, version: Option<ciborium::Value>) -> Vec<u8> {
    let value: ciborium::Value = cbor::from_slice(&cbor::to_canonical_vec(rec).unwrap()).unwrap();
    let mut entries: Vec<_> = value
        .into_map()
        .unwrap()
        .into_iter()
        .filter(|(k, _)| k.as_text() != Some("version"))
        .collect();
    if let Some(v) = version {
        entries.push(("version".into(), v));
    }
    cbor::value_to_canonical_vec(&ciborium::Value::Map(entries))
}

#[test]
fn a_newer_version_is_unsupported_on_every_decode_path() {
    let bytes = with_version(&record(Action::Create, None), Some(2.into()));
    assert_eq!(
        ProvenanceRecord::decode(&bytes),
        Err(NewerVersion::Record(2).into())
    );
    // The plain serde path (backup restore, rebuild, open) refuses it too.
    assert!(cbor::from_slice::<ProvenanceRecord>(&bytes).is_err());
}

/// A newer manifest is named as such whether or not this build could have decoded it.
#[test]
fn a_record_around_a_newer_manifest_is_unsupported_not_malformed() {
    let value: ciborium::Value =
        cbor::from_slice(&cbor::to_canonical_vec(&record(Action::Create, None)).unwrap()).unwrap();
    for drop_field in [None, Some("file_id")] {
        let mut value = value.clone();
        let manifest = field(&mut value, "manifest");
        let core = field(manifest, "core");
        *field(core, "version") = "asset-manifest/v2".into();
        core.as_map_mut()
            .unwrap()
            .retain(|(k, _)| k.as_text() != drop_field || drop_field.is_none());
        assert_eq!(
            ProvenanceRecord::decode(&cbor::value_to_canonical_vec(&value)),
            Err(NewerVersion::Manifest(2).into())
        );
    }
}

/// A later protocol date may bring a value this build cannot decode. The record is then newer, and
/// not damaged; one whose date this build implements is malformed.
#[test]
fn an_undecodable_record_of_a_later_protocol_date_is_newer_not_malformed() {
    let undecodable = |date: &str| {
        let mut value: ciborium::Value =
            cbor::from_slice(&cbor::to_canonical_vec(&record(Action::Create, None)).unwrap())
                .unwrap();
        let core = field(field(&mut value, "manifest"), "core");
        *field(core, "protocol_version") = date.into();
        *field(core, "action") = "an-action-from-later".into();
        ProvenanceRecord::decode(&cbor::value_to_canonical_vec(&value)).unwrap_err()
    };
    assert_eq!(
        undecodable("2999-01-01"),
        NewerVersion::Protocol(jiff::civil::date(2999, 1, 1)).into()
    );
    for implemented in [PROTOCOL_VERSION, "2999-1-1", "later"] {
        assert!(
            matches!(undecodable(implemented), RecordDecodeError::Malformed(_)),
            "{implemented}"
        );
    }
}

/// The value under `key` of a CBOR map.
fn field<'a>(value: &'a mut ciborium::Value, key: &str) -> &'a mut ciborium::Value {
    let map = value.as_map_mut().unwrap();
    let entry = map.iter_mut().find(|(k, _)| k.as_text() == Some(key));
    &mut entry.unwrap().1
}

#[test]
fn a_missing_or_zero_version_is_malformed() {
    let rec = record(Action::Create, None);
    for bytes in [with_version(&rec, None), with_version(&rec, Some(0.into()))] {
        assert!(matches!(
            ProvenanceRecord::decode(&bytes),
            Err(RecordDecodeError::Malformed(_))
        ));
    }
}

fn build_chain() -> ProvenanceChain {
    let mut chain = ProvenanceChain::new();
    chain.append(record(Action::Create, None)).unwrap();
    let h1 = chain.head().unwrap();
    chain
        .append(record(Action::MetadataUpdate, Some(h1)))
        .unwrap();
    let h2 = chain.head().unwrap();
    chain.append(record(Action::Delete, Some(h2))).unwrap();
    chain
}

#[test]
fn build_and_walk_a_valid_chain() {
    let chain = build_chain();
    assert_eq!(chain.records().len(), 3);
    ProvenanceChain::verify_walk(chain.records()).unwrap();
}

#[test]
fn non_create_root_is_rejected() {
    let mut chain = ProvenanceChain::new();
    // MetadataUpdate with null prior: mirrors (both null) but is not a create.
    assert_eq!(
        chain.append(record(Action::MetadataUpdate, None)),
        Err(ChainError::BadRoot)
    );
}

#[test]
fn second_create_is_rejected() {
    let mut chain = ProvenanceChain::new();
    chain.append(record(Action::Create, None)).unwrap();
    assert_eq!(
        chain.append(record(Action::Create, None)),
        Err(ChainError::BadRoot)
    );
}

#[test]
fn stale_prior_hash_breaks_the_link() {
    let mut chain = ProvenanceChain::new();
    chain.append(record(Action::Create, None)).unwrap();
    // Append with a wrong (stale) prior hash → BrokenLink.
    assert_eq!(
        chain.append(record(Action::Delete, Some(Hash32([0xEE; 32])))),
        Err(ChainError::BrokenLink)
    );
}

#[test]
fn rewriting_a_past_record_is_detected_by_the_walk() {
    let chain = build_chain();
    let mut records = chain.records().to_vec();
    // Tamper the middle record's timestamp (re-sign so its own sigs still verify, but the
    // chain hash it produced changes, breaking the downstream link).
    records[1].manifest.core.timestamp = "1999-01-01T00:00:00Z".into();
    assert_eq!(
        ProvenanceChain::verify_walk(&records),
        Err(ChainError::BrokenLink),
        "a rewritten middle record breaks the forward walk"
    );
}

#[test]
fn dropping_a_record_is_detected() {
    let chain = build_chain();
    let mut records = chain.records().to_vec();
    records.remove(1); // drop the metadata-update
    assert_eq!(
        ProvenanceChain::verify_walk(&records),
        Err(ChainError::BrokenLink)
    );
}

#[test]
fn manifest_prior_must_mirror_record_prior() {
    let mut chain = ProvenanceChain::new();
    chain.append(record(Action::Create, None)).unwrap();
    let head = chain.head().unwrap();
    // Build a record whose manifest prior disagrees with the record prior.
    let mut rec = record(Action::Delete, Some(head));
    rec.manifest.core.prior_provenance_hash = Some(Hash32([0x77; 32]));
    assert_eq!(chain.append(rec), Err(ChainError::MirrorMismatch));
}

/// `record` with its manifest core altered before signing.
fn record_with(
    action: Action,
    prior: Option<Hash32>,
    alter: impl FnOnce(&mut ManifestCore),
) -> ProvenanceRecord {
    let mut core = record(action, prior).manifest.core;
    alter(&mut core);
    ProvenanceRecord::new(
        Uuid::from_u128(ASSET),
        core.sign(&dev(), &wt()).unwrap(),
        prior,
    )
}

fn wrap(core: &mut ManifestCore) {
    core.key_mode = KeyMode::Wrapped;
    core.wrapped_file_key = Some(crate::crypto::provenance::WrappedFileKey(vec![0xAB; 60]));
}

/// The answer `append` and `verify_walk` both give for `next` after `first`.
fn follows(first: &ProvenanceRecord, next: ProvenanceRecord) -> Result<(), ChainError> {
    let mut chain = ProvenanceChain::new();
    chain.append(first.clone()).unwrap();
    let walked = ProvenanceChain::verify_walk(&[first.clone(), next.clone()]);
    assert_eq!(chain.append(next), walked);
    walked
}

#[test]
fn only_the_create_introduces_a_wrapped_file_key() {
    let derived = record(Action::Create, None);
    let adopted = record_with(Action::Create, None, wrap);
    let after_derived = Some(derived.record_hash());
    let after_adopted = Some(adopted.record_hash());

    // An adopted asset keeps its key through every action that keeps its bytes.
    for action in [Action::MetadataUpdate, Action::Delete, Action::TrashRestore] {
        assert_eq!(
            follows(&adopted, record_with(action, after_adopted, wrap)),
            Ok(())
        );
    }
    // A replacement derives.
    let replace = record_with(Action::Replace, after_adopted, |core| {
        core.ciphertext_hash = Hash32([0xDD; 32]);
    });
    assert_eq!(follows(&adopted, replace), Ok(()));

    let refused = [
        // Introduced later.
        follows(
            &derived,
            record_with(Action::MetadataUpdate, after_derived, wrap),
        ),
        // Dropped while the bytes stay, which would leave them unopenable.
        follows(&adopted, record(Action::Delete, after_adopted)),
        // Another key for the same bytes.
        follows(
            &adopted,
            record_with(Action::MetadataUpdate, after_adopted, |core| {
                wrap(core);
                core.wrapped_file_key =
                    Some(crate::crypto::provenance::WrappedFileKey(vec![1; 60]));
            }),
        ),
        // The key kept for other bytes.
        follows(
            &adopted,
            record_with(Action::MetadataUpdate, after_adopted, |core| {
                wrap(core);
                core.ciphertext_hash = Hash32([0xDD; 32]);
            }),
        ),
        // A replacement under a wrapped key.
        follows(&adopted, record_with(Action::Replace, after_adopted, wrap)),
    ];
    assert_eq!(refused, [const { Err(ChainError::FileKeyChanged) }; 5]);
}

/// The album may move on between two records. The file key stays the one of the epoch the file was
/// sealed in, and the record that names another one is refused.
#[test]
fn a_later_record_keeps_the_epoch_of_the_file_key() {
    use crate::crypto::keys::AmkVersion;
    let create = record(Action::Create, None);
    let sealed_in = create.manifest.core.amk_version;
    let later = AmkVersion(sealed_in.0 + 1);
    let after = Some(create.record_hash());
    let edit = |key_epoch: Option<AmkVersion>| {
        record_with(Action::MetadataUpdate, after, |core| {
            core.amk_version = later;
            core.key_epoch = key_epoch;
        })
    };
    let kept = edit(Some(sealed_in));
    let replaced = record_with(Action::Replace, after, |core| core.amk_version = later);
    for next in [&kept, &replaced] {
        assert_eq!(follows(&create, next.clone()), Ok(()));
        let derived_in = next.manifest.core.stream_id().key_epoch;
        assert_eq!(derived_in, next.manifest.core.file_key_epoch().0);
    }
    assert_eq!(
        follows(&create, edit(None)),
        Err(ChainError::FileKeyChanged)
    );
}

/// A client's database keeps the binding of a head, so its value for given fields never moves.
#[test]
fn the_wrapped_key_binding_is_fixed_and_covers_every_kept_field() {
    let mut core = record(Action::Create, None).manifest.core;
    assert_eq!(
        core.wrapped_key_binding(),
        None,
        "a derived key binds nothing"
    );
    core.ciphertext_hash = Hash32([1; 32]);
    core.nonce_prefix = [2; 7];
    core.amk_version = crate::crypto::keys::AmkVersion(3);
    wrap(&mut core);
    let binding = core.wrapped_key_binding().unwrap();
    assert_eq!(
        binding.to_hex(),
        "2beea2555561c69ade53db18a1a2bfa2d9fb87c53d1dcb7eae315f1f6aae8087"
    );
    let changes: [fn(&mut ManifestCore); 4] = [
        |core| core.ciphertext_hash = Hash32([9; 32]),
        |core| core.nonce_prefix = [9; 7],
        |core| core.amk_version = crate::crypto::keys::AmkVersion(9),
        |core| {
            core.wrapped_file_key = Some(crate::crypto::provenance::WrappedFileKey(vec![9; 60]));
        },
    ];
    for change in changes {
        let mut other = core.clone();
        change(&mut other);
        assert_ne!(other.wrapped_key_binding(), Some(binding));
    }
}
