use super::*;

/// Two derivatives of one asset never share a key or a nonce, and each joins what the next one
/// refuses. A refusal is a `Sign`-class fault, so decision 22 propagates it instead of silently
/// writing one derivative fewer.
#[test]
fn each_sealed_derivative_is_spent_for_the_next() {
    use capsule_core::crypto::encryption::MAX_FILE_SEALS;

    let amk = Amk::from_bytes([0x33; 32]);
    let mut spent = Spent::new(AmkVersion(1));
    for n in 0..MAX_FILE_SEALS - 2 {
        spent.add(AmkVersion(1), hash::hash_bytes(&n.to_be_bytes()));
    }
    let sealer = AlbumSealer {
        amk: &amk,
        asset_id: Uuid::from_u128(0xDEF),
        spent: RefCell::new(spent),
    };
    let one = sealer.seal(b"one").expect("first seal");
    let two = sealer.seal(b"one").expect("second seal");
    assert_ne!(one.nonce_prefix, two.nonce_prefix);
    assert_ne!(one.key_commitment, two.key_commitment);
    let error = sealer.seal(b"three").expect_err("the bound is reached");
    assert!(matches!(error, MediaError::Sign { .. }), "{error:?}");
}

/// The bundle reader hands the sealer every sealing already made under this `file_id`.
#[test]
fn existing_derivatives_reports_every_persisted_sealing() {
    use capsule_core::crypto::keys::HybridSigningKey;
    use capsule_core::crypto::provenance::{DERIVATIVE_MANIFEST_VERSION, DerivativeCore};

    let dir = tempfile::tempdir().expect("scratch");
    let asset_id = Uuid::from_u128(0xFEED);
    let device = HybridSigningKey::from_seed_bytes(&[31; 32], &[32; 32]);
    let write = HybridSigningKey::from_seed_bytes(&[33; 32], &[34; 32]);

    let manifest = |role, format: &str, prefix: [u8; 7]| {
        DerivativeCore {
            version: DERIVATIVE_MANIFEST_VERSION.into(),
            crypto_suite_id: CRYPTO_SUITE_ID,
            protocol_version: Some(PROTOCOL_VERSION.into()),
            amk_version: Some(AmkVersion(1)),
            source_asset_id: asset_id,
            role,
            format: format.into(),
            ciphertext_hash: hash::hash_bytes(b"bytes"),
            nonce_prefix: prefix,
            plaintext_size: 1,
            key_commitment: Hash32([prefix[0]; 32]),
            chunk_root: Hash32([0; 32]),
            generated_by_device: Uuid::from_u128(0xD1),
            generated_by_client: "capsule-core/test".into(),
            model_id: None,
            model_version: None,
            generator: None,
            generated_at: "2026-09-02T00:00:00Z".into(),
            prior_provenance_hash: None,
            unknown: Default::default(),
        }
        .sign(&device, &write)
        .expect("signing")
    };
    let manifests = vec![
        manifest(
            DerivativeRole::Thumbnail,
            "image/jxl",
            [1, 1, 1, 1, 1, 1, 1],
        ),
        manifest(DerivativeRole::Preview, "image/jxl", [2, 2, 2, 2, 2, 2, 2]),
        manifest(DerivativeRole::Thumbnail, "original", [3, 3, 3, 3, 3, 3, 3]),
    ];
    fs::write(
        dir.path()
            .join(format!("{}.derivatives.cbor", asset_id.simple())),
        cbor::to_canonical_vec(&manifests).unwrap(),
    )
    .unwrap();

    let existing = existing_derivatives(dir.path(), asset_id);
    let sealed = [1, 2, 3].map(|n| (AmkVersion(1), Hash32([n; 32])));
    assert_eq!(existing.sealed, sealed);
    assert_eq!(existing.heads.len(), 2, "and both roles have a chain head");
    assert_eq!(
        existing.heads[&DerivativeRole::Thumbnail],
        manifests[0].link_hash(),
        "the marker is never sent, so no link names it"
    );
}
