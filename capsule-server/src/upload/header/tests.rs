use capsule_core::crypto::encryption::{
    AssetEncryption, StreamId, blob_ciphertext_hash, blob_commitment, encrypt_asset_vec_full,
    seal_blob,
};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::AmkVersion;
use capsule_core::crypto::provenance::{ASSET_MANIFEST_VERSION, Action, KeyMode, ManifestCore};
use uuid::Uuid;

use super::*;

const EPOCH: u32 = 3;

fn core(original: &AssetEncryption, metadata: &[u8]) -> ManifestCore {
    ManifestCore {
        version: ASSET_MANIFEST_VERSION.into(),
        crypto_suite_id: capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
        protocol_version: "2026-05-31".into(),
        file_id: Uuid::from_u128(1),
        album_id: Uuid::from_u128(2),
        amk_version: AmkVersion(EPOCH),
        ciphertext_hash: original.ciphertext_hash,
        plaintext_size: original.plaintext_size,
        chunk_size: original.chunk_size,
        nonce_prefix: original.nonce_prefix,
        key_commitment: original.key_commitment,
        chunk_root: original.chunk_root,
        key_mode: KeyMode::Derived,
        wrapped_file_key: None,
        key_epoch: None,
        sealed_epoch: None,
        departed: None,
        metadata_blob_hash: Some(blob_ciphertext_hash(metadata)),
        metadata_key_commitment: blob_commitment(metadata),
        created_by_user: Uuid::from_u128(3),
        created_by_device: Uuid::from_u128(4),
        client_version: "capsule-cli/0.1.0".into(),
        timestamp: "2026-05-31T00:00:00Z".into(),
        action: Action::Create,
        prior_provenance_hash: None,
        upgraded_from: None,
        checkpoint: None,
        unknown: Default::default(),
        retention_until: None,
    }
}

fn address(bytes: &[u8]) -> ContentAddress {
    ContentAddress::parse(&blob_ciphertext_hash(bytes).to_hex()).expect("a digest is an address")
}

#[test]
fn the_blobs_a_manifest_describes_pass_and_any_other_header_is_refused() {
    let (enc, original) = encrypt_asset_vec_full(&[1; 32], EPOCH, b"a photo");
    let metadata = seal_blob(&[2; 32], EPOCH, b"a sidecar").unwrap();
    let core = core(&enc, &metadata);
    assert_eq!(check(&core, &address(&original), &original), Ok(()));
    assert_eq!(check(&core, &address(&metadata), &metadata), Ok(()));

    let refused = Err(GateReject::EnvelopeMismatch("blob_header"));
    let mut lies = core.clone();
    lies.key_commitment = Hash32([9; 32]);
    assert_eq!(check(&lies, &address(&original), &original), refused);
    let mut lies = core.clone();
    lies.nonce_prefix[0] ^= 1;
    assert_eq!(check(&lies, &address(&original), &original), refused);
    let mut lies = core.clone();
    lies.amk_version = AmkVersion(EPOCH + 1);
    assert_eq!(check(&lies, &address(&original), &original), refused);
    assert_eq!(check(&lies, &address(&metadata), &metadata), refused);
    let mut lies = core.clone();
    lies.metadata_key_commitment = Some(Hash32([9; 32]));
    assert_eq!(check(&lies, &address(&metadata), &metadata), refused);

    // The bytes the manifest names, and no blob at all.
    let bare = b"headerless ciphertext";
    let mut names_bare = core.clone();
    names_bare.ciphertext_hash = blob_ciphertext_hash(bare);
    assert_eq!(check(&names_bare, &address(bare), bare), refused);

    // A blob the manifest does not name is the index's to refuse.
    assert_eq!(check(&core, &address(bare), bare), Ok(()));
}

/// An adopted drop's key comes from no album key, so its file names no epoch.
#[test]
fn a_wrapped_key_is_described_with_no_epoch() {
    let id = StreamId::without_epoch([5; 7]);
    let (enc, original) = encrypt_asset_vec_full(&[1; 32], id.key_epoch, b"a guest's photo");
    let mut wrapped = core(&enc, b"metadata");
    wrapped.key_mode = KeyMode::Wrapped;
    assert_eq!(check(&wrapped, &address(&original), &original), Ok(()));
    wrapped.key_mode = KeyMode::Derived;
    assert!(check(&wrapped, &address(&original), &original).is_err());
}
