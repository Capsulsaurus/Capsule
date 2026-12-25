//! A record is the account's whole record, or the fault says where it stops being one.

use super::*;
use crate::crypto::keys::HybridSigningKey;

const ACCOUNT: &str = "01937b7c-0000-7000-8000-000000000001";
const SERVER: &str = "capsule.example";

fn key(seed: u8) -> HybridSigningKey {
    HybridSigningKey::from_seed64(&[seed; 64])
}

fn sign(key: &HybridSigningKey, core: ModerationEntryCore) -> ModerationEntry {
    ModerationEntry {
        server_sig: key.sign(SignedKind::ModerationEntry, &core.signing_bytes()),
        core,
    }
}

fn next(key: &HybridSigningKey, before: Option<&ModerationEntry>, action: &str) -> ModerationEntry {
    sign(
        key,
        ModerationEntryCore {
            version: MODERATION_ENTRY_VERSION.to_owned(),
            server_id: SERVER.to_owned(),
            server_key_id: Hash32([0x11; 32]),
            account: ACCOUNT.to_owned(),
            seq: before.map_or(1, |before| before.core.seq + 1),
            prior_entry_hash: before.map(ModerationEntry::chain_hash),
            action: action.to_owned(),
            assets: Vec::new(),
            reason: None,
            recorded_at: "2026-12-24T00:00:00Z".to_owned(),
            unknown: BTreeMap::new(),
        },
    )
}

fn record(actions: &[&str]) -> Vec<ModerationEntry> {
    let mut entries: Vec<ModerationEntry> = Vec::new();
    for action in actions {
        entries.push(next(&key(1), entries.last(), action));
    }
    entries
}

fn check(kept: &[ModerationEntry], served: &[ModerationEntry]) -> Result<(), RecordFault> {
    let keys = [key(1).verifying_key()];
    let of = RecordOf {
        account: ACCOUNT,
        server_id: SERVER,
        keys: &keys,
    };
    check_record(of, kept, served)
}

#[test]
fn a_whole_record_checks_and_may_grow() {
    let served = record(&["suspended", "reinstated", "taken_down"]);
    assert_eq!(check(&[], &served), Ok(()));
    assert_eq!(check(&served[..1], &served), Ok(()));
    assert_eq!(check(&served, &served), Ok(()));
    assert_eq!(check(&[], &[]), Ok(()));
}

#[test]
fn a_record_cut_short_is_a_gap() {
    let whole = record(&["suspended", "reinstated", "taken_down"]);
    // The end cut off, which only the client that saw it can tell.
    assert_eq!(check(&whole, &whole[..2]), Err(RecordFault::Gap { seq: 3 }));
    assert_eq!(check(&whole, &[]), Err(RecordFault::Gap { seq: 1 }));
    // The start and the middle, which anyone can.
    assert_eq!(check(&[], &whole[1..]), Err(RecordFault::Gap { seq: 1 }));
    let holed = [whole[0].clone(), whole[2].clone()];
    assert_eq!(check(&[], &holed), Err(RecordFault::Gap { seq: 2 }));
}

#[test]
fn a_rewritten_record_is_a_fork() {
    let seen = record(&["suspended", "reinstated"]);
    let other = record(&["suspended", "taken_down"]);
    assert_eq!(check(&seen, &other), Err(RecordFault::Fork { seq: 2 }));
    // Two chains joined, each entry genuine.
    let joined = [record(&["taken_down"])[0].clone(), seen[1].clone()];
    assert_eq!(check(&[], &joined), Err(RecordFault::Fork { seq: 2 }));
    let twice = [seen[0].clone(), seen[0].clone()];
    assert_eq!(check(&[], &twice), Err(RecordFault::Fork { seq: 1 }));
}

#[test]
fn an_entry_of_another_key_account_server_or_version_is_refused() {
    let entry = next(&key(2), None, "suspended");
    assert_eq!(check(&[], &[entry]), Err(RecordFault::Signature { seq: 1 }));

    let genuine = next(&key(1), None, "suspended");
    let changed = |change: fn(&mut ModerationEntryCore)| {
        let mut core = genuine.core.clone();
        change(&mut core);
        core
    };
    let account = changed(|core| core.account = "somebody else".to_owned());
    let server = changed(|core| core.server_id = "other.example".to_owned());
    let version = changed(|core| core.version = "moderation-entry/v2".to_owned());
    for core in [account.clone(), server] {
        let entry = sign(&key(1), core);
        assert_eq!(check(&[], &[entry]), Err(RecordFault::Foreign { seq: 1 }));
    }
    let entry = sign(&key(1), version);
    assert_eq!(check(&[], &[entry]), Err(RecordFault::Version { seq: 1 }));

    // A changed field without a new signature.
    let forged = ModerationEntry {
        core: account,
        server_sig: genuine.server_sig,
    };
    assert_eq!(
        check(&[], &[forged]),
        Err(RecordFault::Signature { seq: 1 })
    );
}

/// The bytes round-trip, and what a newer server added survives under the signature.
#[test]
fn an_entry_round_trips_with_what_it_does_not_know() {
    let mut core = next(&key(1), None, "taken_down").core;
    core.assets = vec!["018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61".to_owned()];
    core.reason = Some("a court order".to_owned());
    core.unknown
        .insert("jurisdiction".to_owned(), Value::Text("CA".to_owned()));
    let entry = sign(&key(1), core);
    let read = ModerationEntry::from_canonical_cbor(&entry.to_canonical_cbor()).expect("decodes");
    assert_eq!(read, entry);
    assert!(read.verify_under(&key(1).verifying_key()));
}

/// What is in force is what the last act on the account, and on each photo, left.
#[test]
fn a_record_explains_what_is_in_force() {
    let about = |entry: &ModerationEntry, action: &str, assets: &[&str]| {
        let mut core = next(&key(1), Some(entry), action).core;
        core.assets = assets.iter().map(|&asset| asset.to_owned()).collect();
        sign(&key(1), core)
    };
    let mut entries = record(&["suspended"]);
    for (action, assets) in [
        ("taken_down", &["a", "b"][..]),
        ("legal_hold", &["c"]),
        ("hold_lifted", &["a"]),
        ("something_newer", &["d"]),
    ] {
        entries.push(about(&entries[entries.len() - 1], action, assets));
    }
    let now = explained(&entries);
    assert!(now.suspended);
    assert_eq!(now.held, ["b", "c"].map(str::to_owned).into());
    entries.push(about(&entries[4], "reinstated", &[]));
    assert!(!explained(&entries).suspended);
    assert_eq!(explained(&[]), Explained::default());
}
