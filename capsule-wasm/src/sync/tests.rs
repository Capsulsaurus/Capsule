use capsule_core::cbor;
use capsule_core::crypto::keys::{AmkVersion, HybridSigningKey};
use capsule_core::crypto::primitives::{CRYPTO_SUITE_ID, PROTOCOL_VERSION};
use capsule_core::crypto::provenance::{ASSET_MANIFEST_VERSION, Action, KeyMode, ManifestCore};
use uuid::Uuid;

use super::*;

const ASSET: Uuid = Uuid::from_u128(0xF11E);

/// A chain of `actions` over one asset, each record its canonical CBOR, oldest first.
fn chain(actions: &[Action]) -> Vec<Vec<u8>> {
    let key = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut prior = None;
    actions
        .iter()
        .map(|&action| {
            let core = ManifestCore {
                version: ASSET_MANIFEST_VERSION.into(),
                crypto_suite_id: CRYPTO_SUITE_ID,
                protocol_version: PROTOCOL_VERSION.into(),
                file_id: ASSET,
                album_id: Uuid::from_u128(0xA1),
                amk_version: AmkVersion(1),
                key_epoch: None,
                sealed_epoch: None,
                departed: None,
                ciphertext_hash: Hash32::from_bytes([0xCC; 32]),
                plaintext_size: 10,
                chunk_size: 65_520,
                nonce_prefix: [0; 7],
                key_commitment: Hash32::from_bytes([0; 32]),
                chunk_root: Hash32::from_bytes([0; 32]),
                key_mode: KeyMode::Derived,
                wrapped_file_key: None,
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
            let record = ProvenanceRecord::new(ASSET, core.sign(&key, &key).unwrap(), prior);
            prior = Some(record.record_hash());
            cbor::to_canonical_vec(&record).unwrap()
        })
        .collect()
}

fn hex(record: &[u8]) -> String {
    hash_bytes(record).to_hex()
}

/// Whether the entry serving `chain[at]` follows the held head, walked over the records of `chain`
/// alone. `deleted` is what the entry says and what is held.
fn follows(chain: &[Vec<u8>], at: usize, held: &[u8]) -> bool {
    let mut entry = ResyncedEntry::new(
        ASSET.to_string(),
        Some(BASE64.encode(&chain[at])),
        false,
        false,
    );
    assert!(entry.against(&hex(held), false).is_ok());
    if entry.standing() != Continuity::Unproven {
        return true;
    }
    let Some(mut walk) = entry.walk() else {
        return false;
    };
    loop {
        let address = walk.address();
        let Some(record) = chain.iter().find(|record| hex(record) == address) else {
            return false;
        };
        if let ControlFlow::Break(proven) = walk.step(record) {
            return proven;
        }
    }
}

/// An entry stands when its chain holds the held head, however many records lie between them, and
/// never when it is an earlier one or one of another chain.
#[test]
fn an_entry_stands_only_when_its_chain_holds_the_held_head() {
    let ours = chain(&[
        Action::Create,
        Action::MetadataUpdate,
        Action::Delete,
        Action::TrashRestore,
    ]);
    let other = chain(&[Action::Create, Action::Delete]);
    for held in 0..ours.len() {
        for served in 0..ours.len() {
            assert_eq!(
                follows(&ours, served, &ours[held]),
                served >= held,
                "served {served}, held {held}"
            );
        }
    }
    assert!(!follows(&ours, 3, &other[1]));
}

/// Bytes that are not at the address asked for end the walk, whatever they are.
#[test]
fn a_record_that_is_not_the_one_asked_for_proves_nothing() {
    let ours = chain(&[Action::Create, Action::MetadataUpdate, Action::Delete]);
    let mut entry = ResyncedEntry::new(
        ASSET.to_string(),
        Some(BASE64.encode(&ours[2])),
        true,
        false,
    );
    assert!(entry.against(&hex(&ours[0]), false).is_ok());
    let mut walk = entry.walk().expect("a walk");
    assert_eq!(walk.step(&ours[0]), ControlFlow::Break(false));
}

/// A head is named only for a record of the asset the entry names.
#[test]
fn a_head_is_served_for_the_asset_named_alone() {
    let record = &chain(&[Action::Create])[0];
    let text = BASE64.encode(record);
    assert_eq!(served_head(&ASSET.to_string(), &text), Some(hex(record)));
    assert_eq!(served_head(&Uuid::from_u128(1).to_string(), &text), None);
    assert_eq!(served_head(&ASSET.to_string(), "AQID"), None);
}

/// A head the server let go of is behind the checkpoint that stands for it, served or walked to.
#[test]
fn a_replaced_head_is_proven_by_the_checkpoint() {
    use capsule_core::crypto::provenance::Checkpoint;

    let ours = chain(&[
        Action::Create,
        Action::MetadataUpdate,
        Action::MetadataUpdate,
    ]);
    let other = chain(&[Action::Create, Action::Delete]);
    let key = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let last = ProvenanceRecord::decode(&ours[2]).unwrap();
    let after = |record: &[u8], checkpoint| {
        let prior = Some(hash_bytes(record));
        let mut core = last.manifest.core.clone();
        core.prior_provenance_hash = prior;
        core.checkpoint = checkpoint;
        let record = ProvenanceRecord::new(ASSET, core.sign(&key, &key).unwrap(), prior);
        cbor::to_canonical_vec(&record).unwrap()
    };
    let checkpoint = after(
        &ours[2],
        Some(Checkpoint {
            after: hash_bytes(&ours[0]),
            replaced: vec![hash_bytes(&ours[1]), hash_bytes(&ours[2])],
        }),
    );
    let next = after(&checkpoint, None);
    let served = [ours[0].clone(), checkpoint, next];
    for held in &ours {
        assert!(follows(&served, 1, held) && follows(&served, 2, held));
    }
    assert!(!follows(&served, 2, &other[1]));
}
