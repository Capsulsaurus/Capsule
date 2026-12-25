//! The parser's contract: a manifest decodes, everything else is a typed refusal, nothing panics.

use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::keys::{AmkVersion, HybridSigningKey};
use capsule_core::crypto::provenance::{
    ASSET_MANIFEST_VERSION, Action, DERIVATIVE_MANIFEST_VERSION, DerivativeCore, DerivativeRole,
    KeyMode, ManifestCore, NewerVersion, PROVENANCE_RECORD_VERSION, ProvenanceRecord,
};

use super::*;

/// A really signed `create` manifest.
fn core() -> ManifestCore {
    ManifestCore {
        version: ASSET_MANIFEST_VERSION.to_owned(),
        crypto_suite_id: 1,
        protocol_version: "2026-01-01".to_owned(),
        file_id: uuid::Uuid::from_u128(1),
        album_id: uuid::Uuid::from_u128(2),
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
        metadata_blob_hash: Some(hash_bytes(b"metadata")),
        metadata_key_commitment: Some(Hash32([0; 32])),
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
    }
}

fn encode(core: ManifestCore) -> Vec<u8> {
    let device = HybridSigningKey::from_seed64(&[1; 64]);
    let write_tier = HybridSigningKey::from_seed64(&[2; 64]);
    let manifest = core.sign(&device, &write_tier).expect("a manifest signs");
    capsule_core::cbor::to_canonical_vec(&manifest).expect("a manifest encodes")
}

#[test]
fn a_signed_manifest_parses_and_is_well_formed() {
    let bytes = encode(core());
    let manifest = parse_valid(&bytes).expect("a well-formed manifest parses");
    assert_eq!(manifest.core, core());
}

/// The provenance blob a client stores: the chain head's record around the manifest.
fn record(core: ManifestCore) -> ProvenanceRecord {
    let manifest: AssetManifest =
        capsule_core::cbor::from_slice(&encode(core.clone())).expect("the manifest decodes");
    ProvenanceRecord::new(core.file_id, manifest, core.prior_provenance_hash)
}

#[test]
fn a_provenance_record_yields_the_manifest_inside_it() {
    let bytes = capsule_core::cbor::to_canonical_vec(&record(core())).expect("encodes");
    let manifest = parse_valid(&bytes).expect("a record parses");
    assert_eq!(manifest.core, core());
}

#[test]
fn a_record_that_disagrees_with_its_manifest_is_refused() {
    let mut wrong_asset = record(core());
    wrong_asset.asset_id = uuid::Uuid::from_u128(99);
    let bytes = capsule_core::cbor::to_canonical_vec(&wrong_asset).expect("encodes");
    assert_eq!(parse(&bytes), Err(ManifestFault::RecordMismatch));

    let mut wrong_link = record(core());
    wrong_link.prior_provenance_hash = Some(hash_bytes(b"another record"));
    let bytes = capsule_core::cbor::to_canonical_vec(&wrong_link).expect("encodes");
    assert_eq!(parse(&bytes), Err(ManifestFault::RecordMismatch));
}

#[test]
fn a_record_from_a_newer_client_is_named_as_such_not_as_damage() {
    let mut newer = record(core());
    newer.version = PROVENANCE_RECORD_VERSION + 1;
    let bytes = capsule_core::cbor::to_canonical_vec(&newer).expect("encodes");
    assert_eq!(
        parse(&bytes),
        Err(ManifestFault::NewerVersion(NewerVersion::Record(
            u64::from(PROVENANCE_RECORD_VERSION) + 1
        )))
    );
}

#[test]
fn bytes_that_are_not_a_manifest_are_undecodable() {
    assert_eq!(parse(b""), Err(ManifestFault::Undecodable));
    assert_eq!(parse(b"not cbor at all"), Err(ManifestFault::Undecodable));
    let other = capsule_core::cbor::to_canonical_vec(&"a string").expect("encodes");
    assert_eq!(parse(&other), Err(ManifestFault::Undecodable));
}

#[test]
fn a_manifest_over_the_ceiling_is_refused_before_it_is_decoded() {
    let size = usize::try_from(MAX_MANIFEST_BYTES).expect("fits") + 1;
    assert_eq!(
        parse(&vec![0_u8; size]),
        Err(ManifestFault::TooLarge { size: size as u64 })
    );
}

#[test]
fn a_manifest_that_breaks_a_presence_rule_decodes_but_is_not_valid() {
    // A non-`create` with no predecessor: decodable, which the scrub's chain walk needs, and
    // not replayable, which a rebuild needs.
    let mut broken = core();
    broken.action = Action::MetadataUpdate;
    let bytes = encode(broken);
    let manifest = parse(&bytes).expect("it decodes");
    assert_eq!(check_structure(&manifest), Err(ManifestFault::Structural));
    assert_eq!(parse_valid(&bytes), Err(ManifestFault::Structural));
}

/// The signed manifest version: a later schema is held, in a record or bare, and an older or
/// malformed one is refused.
#[test]
fn only_the_current_manifest_schema_is_well_formed() {
    let versioned = |version: &str| {
        let mut core = core();
        core.version = version.to_owned();
        let in_record = capsule_core::cbor::to_canonical_vec(&record(core.clone()));
        [encode(core), in_record.expect("encodes")].map(|bytes| parse_valid(&bytes).map(|_| ()))
    };
    assert_eq!(versioned(ASSET_MANIFEST_VERSION), [Ok(()); 2]);
    assert_eq!(
        versioned("asset-manifest/v2"),
        [Err(ManifestFault::NewerVersion(NewerVersion::Manifest(2))); 2]
    );
    for refused in [
        "",
        "asset-manifest/v0",
        "asset-manifest/v01",
        "derivative-manifest/v1",
    ] {
        assert_eq!(
            versioned(refused),
            [Err(ManifestFault::Structural); 2],
            "{refused:?}"
        );
    }
}

#[test]
fn every_truncation_and_bit_flip_of_a_manifest_is_answered_without_a_panic() {
    // The seeded slice of the fuzz target, run on every test pass, over the record a client
    // stores.
    let bytes = capsule_core::cbor::to_canonical_vec(&record(core())).expect("encodes");
    for len in 0..bytes.len() {
        let _ = parse_valid(&bytes[..len]);
    }
    for at in 0..bytes.len() {
        for bit in [0x01_u8, 0x80] {
            let mut mutated = bytes.clone();
            mutated[at] ^= bit;
            let _ = parse_valid(&mutated);
        }
    }
}

fn derivative(adjust: impl FnOnce(&mut DerivativeCore)) -> Vec<u8> {
    let mut core = DerivativeCore {
        version: DERIVATIVE_MANIFEST_VERSION.to_owned(),
        crypto_suite_id: 1,
        protocol_version: Some("2026-01-01".to_owned()),
        amk_version: Some(AmkVersion(0)),
        source_asset_id: uuid::Uuid::from_u128(1),
        role: DerivativeRole::Thumbnail,
        format: "image/avif".to_owned(),
        ciphertext_hash: hash_bytes(b"thumbnail"),
        nonce_prefix: [0; 7],
        plaintext_size: 64,
        key_commitment: Hash32([0; 32]),
        chunk_root: Hash32([0; 32]),
        generated_by_device: uuid::Uuid::from_u128(8),
        generated_by_client: "capsule-cli/0.1.0".to_owned(),
        model_id: None,
        model_version: None,
        generator: None,
        generated_at: "2026-01-01T00:00:00Z".to_owned(),
        prior_provenance_hash: None,
        unknown: Default::default(),
    };
    adjust(&mut core);
    let key = HybridSigningKey::from_seed64(&[1; 64]);
    let manifest = core.sign(&key, &key).expect("a manifest signs");
    capsule_core::cbor::to_canonical_vec(&manifest).expect("a manifest encodes")
}

#[test]
fn a_derivative_manifest_is_bounded_and_held_to_its_own_schema() {
    let parsed = |bytes: &[u8]| parse_valid_derivative(bytes).map(|_| ());
    assert_eq!(parsed(&derivative(|_| {})), Ok(()));
    let over = usize::try_from(MAX_MANIFEST_BYTES).expect("fits") + 1;
    assert_eq!(
        parsed(&vec![0_u8; over]),
        Err(ManifestFault::TooLarge { size: over as u64 })
    );
    assert_eq!(parsed(b"not cbor"), Err(ManifestFault::Undecodable));
    assert_eq!(
        parsed(&encode(core())),
        Err(ManifestFault::Undecodable),
        "an asset manifest is not a derivative's"
    );
    assert_eq!(
        parsed(&derivative(
            |core| core.version = "derivative-manifest/v2".into()
        )),
        Err(ManifestFault::NewerVersion(NewerVersion::Derivative(2)))
    );
    assert_eq!(
        parsed(&derivative(
            |core| core.version = ASSET_MANIFEST_VERSION.into()
        )),
        Err(ManifestFault::Structural)
    );
    assert_eq!(
        parsed(&derivative(|core| core.protocol_version = None)),
        Err(ManifestFault::Structural)
    );
    assert_eq!(
        parsed(&derivative(|core| core.format = "image/jpeg".into())),
        Err(ManifestFault::UnknownFormat)
    );
    // An embedding's format is a grammar of its own.
    assert_eq!(
        parsed(&derivative(|core| {
            core.role = DerivativeRole::Embedding;
            core.format = "embedding/model/task".into();
        })),
        Ok(())
    );
    let bytes = derivative(|_| {});
    for len in 0..bytes.len() {
        let _ = parse_valid_derivative(&bytes[..len]);
    }
}

#[test]
fn each_fault_has_a_stable_name() {
    assert_eq!(ManifestFault::UnknownFormat.as_str(), "unknown_format");
    assert_eq!(ManifestFault::TooLarge { size: 1 }.as_str(), "too_large");
    assert_eq!(ManifestFault::Undecodable.as_str(), "undecodable");
    assert_eq!(ManifestFault::Structural.as_str(), "structural");
    assert_eq!(
        ManifestFault::NewerVersion(NewerVersion::Record(2)).as_str(),
        "newer_version"
    );
    assert_eq!(ManifestFault::RecordMismatch.as_str(), "record_mismatch");
}
