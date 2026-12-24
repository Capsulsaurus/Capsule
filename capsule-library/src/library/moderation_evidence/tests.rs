//! What was verified once stays, whatever the server serves later.

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::HybridSigningKey;
use capsule_core::crypto::moderation_record::{MODERATION_ENTRY_VERSION, ModerationEntryCore};
use capsule_core::crypto::signed_kind::SignedKind;

use super::*;

const ORIGIN: &str = "https://capsule.example";

fn record(actions: &[&str]) -> Vec<ModerationEntry> {
    let key = HybridSigningKey::from_seed64(&[1; 64]);
    let mut entries: Vec<ModerationEntry> = Vec::new();
    for action in actions {
        let core = ModerationEntryCore {
            version: MODERATION_ENTRY_VERSION.to_owned(),
            server_id: "capsule.example".to_owned(),
            server_key_id: Hash32([0x11; 32]),
            account: "me".to_owned(),
            seq: entries.len() as u64 + 1,
            prior_entry_hash: entries.last().map(ModerationEntry::chain_hash),
            action: (*action).to_owned(),
            assets: Vec::new(),
            reason: None,
            recorded_at: "2026-12-24T00:00:00Z".to_owned(),
            unknown: BTreeMap::new(),
        };
        entries.push(ModerationEntry {
            server_sig: key.sign(SignedKind::ModerationEntry, &core.signing_bytes()),
            core,
        });
    }
    entries
}

fn keep(root: &Path, served: &[ModerationEntry]) -> Result<(), RecordFault> {
    let keys = [HybridSigningKey::from_seed64(&[1; 64]).verifying_key()];
    let of = RecordOf {
        account: "me",
        server_id: "capsule.example",
        keys: &keys,
    };
    keep_moderation_record(root, ORIGIN, of, served).expect("the file reads and writes")
}

#[test]
fn a_rewritten_record_is_refused_and_the_first_one_kept() {
    let root = tempfile::tempdir().expect("a directory");
    let seen = record(&["suspended", "reinstated"]);
    assert_eq!(keep(root.path(), &seen[..1]), Ok(()));
    assert_eq!(keep(root.path(), &seen), Ok(()));

    let cut = keep(root.path(), &seen[..1]);
    assert_eq!(cut, Err(RecordFault::Gap { seq: 2 }));
    let other = keep(root.path(), &record(&["suspended", "taken_down"]));
    assert_eq!(other, Err(RecordFault::Fork { seq: 2 }));

    let kept = load_moderation_evidence(root.path(), ORIGIN).expect("reads");
    assert_eq!(kept, seen);
    let other = load_moderation_evidence(root.path(), "https://other.example").expect("reads");
    assert_eq!(other, []);
}

#[test]
fn a_file_of_a_later_schema_is_left_alone() {
    let root = tempfile::tempdir().expect("a directory");
    let path = moderation_evidence_path(root.path());
    fs::create_dir_all(path.parent().expect("a parent")).expect("made");
    let later = cbor::to_canonical_vec(&EvidenceFile {
        version: FILE_VERSION + 1,
        servers: BTreeMap::new(),
    })
    .expect("encodes");
    fs::write(&path, &later).expect("written");
    assert!(matches!(
        load_moderation_evidence(root.path(), ORIGIN),
        Err(ModerationEvidenceError::UnsupportedVersion { found: 2 })
    ));
    assert_eq!(fs::read(&path).expect("reads"), later);
}
