use uuid::Uuid;

use super::*;
use crate::cbor;
use crate::crypto::keys::{AmkVersion, HybridSigningKey};
use crate::crypto::primitives::{CRYPTO_SUITE_ID, PROTOCOL_VERSION};
use crate::crypto::provenance::continuity::{Continuity, HeldHead, ServedEntry};
use crate::crypto::provenance::{ASSET_MANIFEST_VERSION, KeyMode, ManifestCore};

const ASSET: Uuid = Uuid::from_u128(0xF11E);
const OWNER: Uuid = Uuid::from_u128(0x05E2);
const MEMBER: Uuid = Uuid::from_u128(0x3E3);

fn core(action: Action, prior: Option<Hash32>) -> ManifestCore {
    let binds = action.binds_metadata_blob();
    ManifestCore {
        version: ASSET_MANIFEST_VERSION.into(),
        crypto_suite_id: CRYPTO_SUITE_ID,
        protocol_version: PROTOCOL_VERSION.into(),
        file_id: ASSET,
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
        metadata_blob_hash: binds.then_some(Hash32([1; 32])),
        metadata_key_commitment: binds.then_some(Hash32([2; 32])),
        created_by_user: OWNER,
        created_by_device: Uuid::from_u128(0xD1),
        client_version: "t".into(),
        timestamp: "2026-05-31T00:00:00Z".into(),
        action,
        prior_provenance_hash: prior,
        upgraded_from: None,
        checkpoint: None,
        retention_until: (action == Action::Delete).then(|| "2026-07-31T00:00:00Z".into()),
        unknown: Default::default(),
    }
}

fn record(core: ManifestCore) -> ProvenanceRecord {
    let prior = core.prior_provenance_hash;
    let device = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let write = HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32]);
    ProvenanceRecord::new(ASSET, core.sign(&device, &write).unwrap(), prior)
}

/// A create and then `actions`, each on the one before.
fn records(actions: &[Action]) -> Vec<ProvenanceRecord> {
    let mut records = vec![record(core(Action::Create, None))];
    for action in actions {
        let prior = records.last().map(ProvenanceRecord::record_hash);
        records.push(record(core(*action, prior)));
    }
    records
}

/// A checkpoint of `records` past the one at `after`.
fn checkpoint(records: &[ProvenanceRecord], after: usize) -> ProvenanceRecord {
    let hashes: Vec<Hash32> = records.iter().map(ProvenanceRecord::record_hash).collect();
    let mut core = core(Action::MetadataUpdate, hashes.last().copied());
    core.checkpoint = Some(Checkpoint {
        after: hashes[after],
        replaced: hashes[after + 1..].to_vec(),
    });
    record(core)
}

const EDITS: [Action; 4] = [
    Action::MetadataUpdate,
    Action::Delete,
    Action::TrashRestore,
    Action::MetadataUpdate,
];

/// A reader holding all, some or none of the replaced records takes the checkpoint, and all three
/// count the same depth and go on from it.
#[test]
fn a_checkpoint_follows_whatever_part_of_its_run_is_held() {
    let whole = records(&EDITS);
    let checkpoint = checkpoint(&whole, 0);
    assert!(checkpoint.manifest.structural_ok());
    let next = record(core(Action::MetadataUpdate, Some(checkpoint.record_hash())));
    for held in 1..=whole.len() {
        let mut chain = ProvenanceChain::of(whole[..held].iter().cloned()).unwrap();
        assert_eq!(chain.depth_after(&checkpoint.manifest.core), Some(6));
        chain.append(checkpoint.clone()).unwrap();
        assert_eq!(chain.depth(), 6, "held {held}");
        chain.append(next.clone()).unwrap();
        assert_eq!(chain.depth(), 7);
        assert_eq!(chain.depth_of(0), Some(1));
        ProvenanceChain::verify_walk(chain.records()).unwrap();
        assert!(trashed_by(chain.records()).is_none());
    }
    // Held up to the delete alone, the asset is out of the trash all the same.
    assert!(trashed_by(&whole[..3]).is_some());
}

/// An edit the checkpoint leaves out, or lists out of order, is not hidden by it.
#[test]
fn a_held_record_the_checkpoint_leaves_out_refuses_it() {
    let whole = records(&EDITS);
    let good = checkpoint(&whole, 0);
    let list = good.manifest.core.checkpoint.clone().unwrap().replaced;
    for replaced in [
        [&list[..1], &list[2..]].concat(),
        vec![list[1], list[0], list[2], list[3]],
        list[3..].to_vec(),
    ] {
        let mut core = good.manifest.core.clone();
        core.checkpoint.as_mut().unwrap().replaced = replaced;
        let mut chain = ProvenanceChain::of(whole.iter().cloned()).unwrap();
        assert_eq!(chain.append(record(core)), Err(ChainError::BrokenLink));
        assert_eq!(chain.records().len(), whole.len());
    }
    // One that follows a record this reader does not hold is not placed either.
    let mut core = good.manifest.core.clone();
    core.checkpoint.as_mut().unwrap().after = Hash32([9; 32]);
    let mut chain = ProvenanceChain::of(whole).unwrap();
    assert_eq!(chain.append(record(core)), Err(ChainError::BrokenLink));
}

#[test]
fn only_the_assets_owner_signs_one() {
    let whole = records(&EDITS);
    let mut core = checkpoint(&whole, 0).manifest.core;
    core.created_by_user = MEMBER;
    let mut chain = ProvenanceChain::of(whole).unwrap();
    assert_eq!(chain.append(record(core)), Err(ChainError::BadCheckpoint));
    assert!(chain.due_checkpoint(MEMBER).is_none());
}

/// A replace, a derivative record and an earlier checkpoint are kept for good.
#[test]
fn a_kept_record_is_never_replaced() {
    for kept in [Action::Replace, Action::DerivativeAdd] {
        let whole = records(&[Action::MetadataUpdate, kept, Action::MetadataUpdate]);
        let mut chain = ProvenanceChain::of(whole.iter().cloned()).unwrap();
        assert_eq!(
            chain.append(checkpoint(&whole, 0)),
            Err(ChainError::BadCheckpoint),
            "{kept:?}"
        );
        chain.append(checkpoint(&whole, 2)).unwrap();
    }
    let mut whole = records(&EDITS);
    whole.push(checkpoint(&whole, 0));
    let prior = whole.last().map(ProvenanceRecord::record_hash);
    whole.push(record(core(Action::MetadataUpdate, prior)));
    let mut chain = ProvenanceChain::of(whole.iter().cloned()).unwrap();
    assert_eq!(
        chain.append(checkpoint(&whole, 0)),
        Err(ChainError::BadCheckpoint)
    );
    // Nor does one follow a record that may itself be replaced.
    assert_eq!(
        ProvenanceChain::of(records(&EDITS))
            .unwrap()
            .append(checkpoint(&records(&EDITS), 1)),
        Err(ChainError::BadCheckpoint)
    );
    chain.append(checkpoint(&whole, 5)).unwrap();
    assert_eq!(chain.depth(), 8);
}

#[test]
fn an_asset_in_the_trash_is_not_checkpointed() {
    let whole = records(&[Action::MetadataUpdate, Action::Delete]);
    let mut chain = ProvenanceChain::of(whole.iter().cloned()).unwrap();
    assert_eq!(
        chain.append(checkpoint(&whole, 0)),
        Err(ChainError::BadCheckpoint)
    );
    // Nor when a record that is kept came after the delete.
    let whole = records(&[
        Action::Delete,
        Action::DerivativeAdd,
        Action::MetadataUpdate,
    ]);
    let mut chain = ProvenanceChain::of(whole.iter().cloned()).unwrap();
    assert_eq!(
        chain.append(checkpoint(&whole, 2)),
        Err(ChainError::BadCheckpoint)
    );
    let mut long = vec![Action::MetadataUpdate; CHECKPOINT_AFTER];
    long.push(Action::Delete);
    let chain = ProvenanceChain::of(records(&long)).unwrap();
    assert!(chain.due_checkpoint(OWNER).is_none());
}

/// One is due once more than [`CHECKPOINT_AFTER`] records follow the last kept one, and stands for
/// exactly those.
#[test]
fn a_checkpoint_is_due_after_a_long_run() {
    let edits = [Action::MetadataUpdate; CHECKPOINT_AFTER + 1];
    let whole = records(&edits);
    let short = ProvenanceChain::of(whole[..=CHECKPOINT_AFTER].iter().cloned()).unwrap();
    assert!(short.due_checkpoint(OWNER).is_none());
    let mut chain = ProvenanceChain::of(whole.iter().cloned()).unwrap();
    let due = chain.due_checkpoint(OWNER).unwrap();
    assert_eq!(due.after, whole[0].record_hash());
    assert_eq!(due.replaced.len(), CHECKPOINT_AFTER + 1);
    let mut core = core(Action::MetadataUpdate, chain.head());
    core.checkpoint = Some(due);
    chain.append(record(core)).unwrap();
    assert!(chain.due_checkpoint(OWNER).is_none());
}

#[test]
fn a_malformed_checkpoint_breaks_the_structure() {
    let whole = records(&EDITS);
    let good = checkpoint(&whole, 0);
    let broken = |change: &dyn Fn(&mut ManifestCore)| {
        let mut core = good.manifest.core.clone();
        change(&mut core);
        !record(core).manifest.structural_ok()
    };
    let list = |core: &mut ManifestCore, change: &dyn Fn(&mut Checkpoint)| {
        change(core.checkpoint.as_mut().unwrap());
    };
    assert!(broken(&|c| list(c, &|p| p.replaced.clear())));
    assert!(broken(&|c| list(c, &|p| p.replaced.truncate(2))));
    assert!(broken(&|c| list(c, &|p| p.after = p.replaced[1])));
    assert!(broken(&|c| list(c, &|p| p.replaced[0] = p.replaced[1])));
    assert!(broken(&|c| list(c, &|p| {
        let last = p.replaced[3];
        p.replaced = (0..MAX_HISTORY_RECORDS as u32)
            .map(|n| crate::crypto::hash::hash_bytes(&n.to_be_bytes()))
            .chain([last])
            .collect();
    })));
    assert!(broken(&|c| {
        c.action = Action::TrashRestore;
        c.metadata_blob_hash = None;
        c.metadata_key_commitment = None;
    }));
}

/// The field is signed, absent from every other record, and closed to a key this build does not
/// know.
#[test]
fn the_checkpoint_is_signed_and_wire_absent_otherwise() {
    let whole = records(&EDITS);
    let checkpoint = checkpoint(&whole, 0);
    let bytes = cbor::to_canonical_vec(&checkpoint).unwrap();
    assert_eq!(ProvenanceRecord::decode(&bytes).unwrap(), checkpoint);
    let mut without = checkpoint.manifest.clone();
    without.core.checkpoint = None;
    assert_ne!(without.signing_bytes(), checkpoint.manifest.signing_bytes());
    let plain = cbor::to_canonical_vec(&whole[1]).unwrap();
    assert!(!plain.windows(10).any(|w| w == b"checkpoint"));

    let entries = [("after", 1), ("replaced", 2), ("more", 3)]
        .map(|(key, value)| (key.into(), ciborium::Value::from(value)));
    let unknown = cbor::value_to_canonical_vec(&ciborium::Value::Map(entries.to_vec()));
    assert!(cbor::from_slice::<Checkpoint>(&unknown).is_err());
}

/// A resync serves the checkpoint for an asset held at one of the records it stands for.
#[test]
fn a_resync_goes_from_a_replaced_head_to_the_checkpoint() {
    let whole = records(&EDITS);
    let checkpoint = checkpoint(&whole, 0);
    let bytes = cbor::to_canonical_vec(&checkpoint).unwrap();
    let judge = |hash| {
        ServedEntry {
            asset_id: ASSET.as_bytes(),
            record: &bytes,
            deleted: false,
            purged: false,
        }
        .continuity(Some(&HeldHead {
            hash,
            deleted: false,
        }))
    };
    for held in &whole {
        assert_eq!(judge(held.record_hash()), Continuity::Extends);
    }
    assert_eq!(judge(Hash32([7; 32])), Continuity::Unproven);
    assert_eq!(
        checkpoint.manifest.core.kept_prior(),
        Some(whole[0].record_hash())
    );
    assert_eq!(
        whole[2].manifest.core.kept_prior(),
        Some(whole[1].record_hash())
    );
}
