//! Which of the writes a ledger holds the row went through.

use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::keys::AmkVersion;
use capsule_core::crypto::provenance::{ASSET_MANIFEST_VERSION, Action, KeyMode};
use uuid::Uuid;

use super::*;

fn hash(name: &str) -> Hash32 {
    hash_bytes(name.as_bytes())
}

fn address(name: &str) -> ContentAddress {
    ContentAddress::parse(&hash(name).to_hex()).expect("a digest is an address")
}

fn core(action: Action, prior: Option<&str>, run: Option<(&str, &[&str])>) -> ManifestCore {
    ManifestCore {
        version: ASSET_MANIFEST_VERSION.to_owned(),
        crypto_suite_id: 1,
        protocol_version: "2026-01-01".to_owned(),
        file_id: Uuid::nil(),
        album_id: Uuid::nil(),
        amk_version: AmkVersion(0),
        ciphertext_hash: hash("original"),
        plaintext_size: 1,
        chunk_size: 65_536,
        nonce_prefix: [0; 7],
        key_commitment: Hash32([0; 32]),
        chunk_root: Hash32([0; 32]),
        key_mode: KeyMode::Derived,
        wrapped_file_key: None,
        key_epoch: None,
        metadata_blob_hash: None,
        metadata_key_commitment: None,
        created_by_user: Uuid::nil(),
        created_by_device: Uuid::nil(),
        client_version: String::new(),
        timestamp: "2026-01-01T00:00:00Z".to_owned(),
        action,
        prior_provenance_hash: prior.map(hash),
        upgraded_from: None,
        checkpoint: run.map(|(after, replaced)| Checkpoint {
            after: hash(after),
            replaced: replaced.iter().map(|name| hash(name)).collect(),
        }),
        unknown: Default::default(),
        retention_until: None,
    }
}

/// Replay the record `name`, as the rebuild does: `false` when nothing was applied.
fn replay(lineage: &mut Lineage, name: &str, core: &ManifestCore, proven: bool) -> bool {
    if lineage.repeats(&hash(name), proven) {
        return false;
    }
    let parent = lineage.parent(core, &hash(name), proven);
    if parent.is_none() && lineage.head().is_some() {
        return false;
    }
    let state = match core.action {
        Action::Delete => Some((AssetState::Tombstoned, None)),
        Action::TrashRestore => Some((AssetState::Visible, None)),
        _ => core
            .checkpoint
            .is_some()
            .then_some((AssetState::Visible, None)),
    };
    let record = Record {
        address: address(name),
        hash: Some(hash(name)),
        size: 1,
        amk_version: 0,
        names: NamedBlobs::default(),
        state,
        checkpoint: core.checkpoint.clone(),
        dangling: Vec::new(),
        refusal: None,
        at: None,
    };
    let taken = if proven { Taken::Yes } else { Taken::Unknown };
    lineage.take(parent, record, taken);
    true
}

fn edit(prior: &str) -> ManifestCore {
    core(Action::MetadataUpdate, Some(prior), None)
}

fn created() -> Lineage {
    let mut lineage = Lineage::default();
    replay(
        &mut lineage,
        "create",
        &core(Action::Create, None, None),
        true,
    );
    lineage
}

fn chain(lineage: &Lineage) -> Vec<ContentAddress> {
    let chain = lineage.chain();
    chain.iter().map(|step| step.address.clone()).collect()
}

#[test]
fn an_answered_write_rules_out_what_was_tried_beside_it() {
    let mut lineage = created();
    let delete = core(Action::Delete, Some("create"), None);
    assert!(replay(&mut lineage, "refused", &delete, false));
    assert!(lineage.head().expect("a head").unresolved);
    assert!(replay(&mut lineage, "a", &edit("create"), true));
    assert_eq!(chain(&lineage), ["create", "a"].map(address));
    let head = lineage.head().expect("a head");
    assert_eq!(head.state, None, "the refused delete left nothing");
    assert!(!head.unresolved, "the ledger numbered every write it took");
}

#[test]
fn the_first_unanswered_write_leads_until_a_later_one_is_answered() {
    let mut lineage = created();
    for (name, prior) in [("a", "create"), ("b", "create"), ("c", "b")] {
        assert!(replay(&mut lineage, name, &edit(prior), false));
    }
    assert_eq!(chain(&lineage), ["create", "a"].map(address));
    assert!(replay(&mut lineage, "d", &edit("c"), true));
    assert_eq!(chain(&lineage), ["create", "b", "c", "d"].map(address));
    assert!(lineage.head().expect("a head").unresolved);
}

#[test]
fn an_answered_retry_settles_the_write_it_repeats() {
    let mut lineage = created();
    replay(&mut lineage, "a", &edit("create"), false);
    replay(&mut lineage, "b", &edit("create"), false);
    assert!(!replay(&mut lineage, "b", &edit("create"), true));
    assert_eq!(chain(&lineage), ["create", "b"].map(address));
    assert!(
        !replay(&mut lineage, "c", &edit("a"), false),
        "nothing follows the one ruled out"
    );
}

#[test]
fn an_unanswered_write_that_follows_nothing_open_was_refused() {
    let mut lineage = created();
    replay(&mut lineage, "a", &edit("create"), true);
    assert!(!replay(&mut lineage, "late", &edit("create"), false));
    assert_eq!(chain(&lineage), ["create", "a"].map(address));
}

#[test]
fn a_record_is_let_go_of_only_once_its_checkpoint_is_known_to_be_taken() {
    let run = Some(("create", &["a", "b"][..]));
    let checkpoint = core(Action::MetadataUpdate, Some("b"), run);
    let mut lineage = created();
    replay(&mut lineage, "a", &edit("create"), true);
    replay(&mut lineage, "checkpoint", &checkpoint, false);
    assert!(!lineage.released(&address("b")));
    // The index took the write after it, so it took the checkpoint.
    assert!(replay(&mut lineage, "c", &edit("checkpoint"), true));
    assert!(lineage.released(&address("a")) && lineage.released(&address("b")));
    assert!(
        !replay(&mut lineage, "b", &edit("a"), true),
        "an answered retry of a released record is not a new write"
    );
}

/// The record before `b` is not usable, so nothing says where `b` goes on from. The checkpoint that
/// stands for `b` was not in the row when the index took `b`.
#[test]
fn an_answered_record_of_a_run_is_not_put_after_its_checkpoint() {
    let run = Some(("create", &["a", "b"][..]));
    let checkpoint = core(Action::MetadataUpdate, Some("b"), run);
    let mut lineage = created();
    replay(&mut lineage, "checkpoint", &checkpoint, false);
    assert!(replay(&mut lineage, "b", &edit("a"), true));
    assert_eq!(chain(&lineage), ["create", "b"].map(address));
}

#[test]
fn a_write_that_reads_as_refused_leads_only_when_a_later_one_follows_it() {
    let doubtful = |lineage: &mut Lineage| {
        let parent = lineage.reached();
        let record = Record {
            address: address("doubtful"),
            hash: Some(hash("doubtful")),
            size: 1,
            amk_version: 0,
            names: NamedBlobs::default(),
            state: None,
            checkpoint: None,
            dangling: Vec::new(),
            refusal: None,
            at: None,
        };
        lineage.take(parent, record, Taken::Unlikely);
    };
    let mut lineage = created();
    doubtful(&mut lineage);
    assert_eq!(chain(&lineage), [address("create")]);
    replay(&mut lineage, "a", &edit("doubtful"), true);
    assert_eq!(chain(&lineage), ["create", "doubtful", "a"].map(address));
}

#[test]
fn a_purge_ends_every_reference_and_rules_out_an_unanswered_restore() {
    let mut lineage = created();
    let delete = core(Action::Delete, Some("create"), None);
    let restore = core(Action::TrashRestore, Some("delete"), None);
    assert!(!lineage.purge(), "a live asset is not purged");
    replay(&mut lineage, "delete", &delete, true);
    replay(&mut lineage, "restore", &restore, false);
    assert!(lineage.purge());
    assert!(chain(&lineage).is_empty());
    let head = lineage.head().expect("a head");
    assert_eq!(head.hash, Some(hash("delete")));
    assert_eq!(head.state, Some((AssetState::Tombstoned, None)));
    // A later write is referenced again, and what the purge ended is not.
    let again = core(Action::Delete, Some("delete"), None);
    assert!(replay(&mut lineage, "again", &again, true));
    assert_eq!(chain(&lineage), [address("again")]);
}

#[test]
fn an_unvouched_record_marks_only_the_chain_it_is_in() {
    let mut lineage = created();
    let base = lineage.reached();
    let bad = Record {
        address: address("bad"),
        hash: Some(hash("bad")),
        size: 1,
        amk_version: 0,
        names: NamedBlobs::default(),
        state: None,
        checkpoint: None,
        dangling: vec![address("gone")],
        refusal: Some(Refusal::NoDirectory),
        at: None,
    };
    lineage.take(base, bad, Taken::Unknown);
    assert_eq!(lineage.refused().len(), 1);
    replay(&mut lineage, "a", &edit("create"), true);
    assert!(lineage.refused().is_empty());
    assert!(lineage.chain().iter().all(|step| step.dangling.is_empty()));
}
