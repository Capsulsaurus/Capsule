use capsule_core::crypto::attestation_keys::{AttestationKeyEntry, sign_succession};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::HybridSigningKey;
use capsule_core::crypto::receipts::{
    BlobRole, CustodyReceipt, CustodyReceiptCore, ReceiptExpectations, verify_receipt,
};
use capsule_core::crypto::signed_kind::SignedKind;
use tempfile::TempDir;
use uuid::Uuid;

use super::*;

const ORIGIN: &str = "https://capsule.example";
const OTHER: &str = "https://other.example:8443";

fn signing_key(seed: u8) -> HybridSigningKey {
    HybridSigningKey::from_seed64(&[seed; 64])
}

fn key(seed: u8) -> HybridVerifyingKey {
    signing_key(seed).verifying_key()
}

/// The history of a server that signed in turn under the keys of `seeds`, each signed in by the
/// one before it.
fn history(seeds: &[u8]) -> AttestationKeyHistory {
    const SERVER_ID: &str = "capsule.example";
    const FROM: &str = "2026-12-01T00:00:00Z";
    AttestationKeyHistory {
        server_id: SERVER_ID.to_owned(),
        keys: seeds
            .iter()
            .enumerate()
            .map(|(index, seed)| AttestationKeyEntry {
                key: key(*seed),
                active_from: FROM.to_owned(),
                succession: index.checked_sub(1).map(|before| {
                    sign_succession(&signing_key(seeds[before]), SERVER_ID, &key(*seed), FROM)
                        .expect("a software key signs")
                }),
            })
            .collect(),
    }
}

/// [`history`], with no key vouching for the one at `index`.
fn unsigned_at(seeds: &[u8], index: usize) -> AttestationKeyHistory {
    let mut history = history(seeds);
    history.keys[index].succession = None;
    history
}

fn ids(seeds: &[u8]) -> Vec<Hash32> {
    seeds
        .iter()
        .map(|seed| attestation_key_id(&key(*seed)))
        .collect()
}

fn bytes(keys: &[HybridVerifyingKey]) -> Vec<Vec<u8>> {
    keys.iter().map(HybridVerifyingKey::to_bytes).collect()
}

fn pinned(root: &Path, origin: &str) -> Option<Vec<Vec<u8>>> {
    load_pinned_attestation_keys(root, origin)
        .expect("the pin reads")
        .map(|keys| bytes(&keys))
}

#[test]
fn first_contact_pins_the_published_history() {
    let dir = TempDir::new().unwrap();
    assert_eq!(pinned(dir.path(), ORIGIN), None, "nothing pinned yet");

    let published = history(&[1, 2]);
    let result = pin_attestation_keys(dir.path(), ORIGIN, &published).unwrap();

    assert_eq!(result.outcome, KeyPinOutcome::FirstContact { keys: 2 });
    assert_eq!(bytes(&result.keys), bytes(&[key(1), key(2)]));
    assert_eq!(pinned(dir.path(), ORIGIN), Some(bytes(&[key(1), key(2)])));
    assert!(attestation_key_pins_path(dir.path()).is_file());
}

#[test]
fn the_same_history_again_is_unchanged_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let published = history(&[1, 2]);
    pin_attestation_keys(dir.path(), ORIGIN, &published).unwrap();
    let path = attestation_key_pins_path(dir.path());
    let before = fs::read(&path).unwrap();

    let result = pin_attestation_keys(dir.path(), ORIGIN, &published).unwrap();

    assert_eq!(result.outcome, KeyPinOutcome::Unchanged);
    assert_eq!(bytes(&result.keys), bytes(&[key(1), key(2)]));
    assert_eq!(fs::read(&path).unwrap(), before);
}

/// One rotation, or several between two contacts: each link is checked from the pinned key on.
#[test]
fn a_key_its_pinned_predecessor_signed_in_is_pinned() {
    let dir = TempDir::new().unwrap();
    pin_attestation_keys(dir.path(), ORIGIN, &history(&[1])).unwrap();

    let result = pin_attestation_keys(dir.path(), ORIGIN, &history(&[1, 2, 3])).unwrap();

    assert_eq!(result.outcome, KeyPinOutcome::Extended { added: 2 });
    assert_eq!(result.unverified, []);
    let expected = bytes(&[key(1), key(2), key(3)]);
    assert_eq!(bytes(&result.keys), expected);
    assert_eq!(pinned(dir.path(), ORIGIN), Some(expected));
}

/// Whoever can alter the published record can add a key to it, and is not trusted for that: not
/// with no signature, with one of their own, behind a key of their own, or in front.
#[test]
fn a_key_no_pinned_key_signed_in_is_reported_and_not_pinned() {
    let dir = TempDir::new().unwrap();
    pin_attestation_keys(dir.path(), ORIGIN, &history(&[1, 2])).unwrap();
    let before = fs::read(attestation_key_pins_path(dir.path())).unwrap();
    let own_signature = {
        let mut forged = history(&[1, 2, 9]);
        forged.keys[2].succession = history(&[9, 9]).keys[1].succession.clone();
        forged
    };
    for (published, unverified) in [
        (unsigned_at(&[1, 2, 9], 2), &[9][..]),
        (own_signature, &[9]),
        // The second link holds, from a key that is itself not trusted.
        (unsigned_at(&[1, 2, 8, 9], 2), &[8, 9]),
        (unsigned_at(&[9, 1, 2], 1), &[9]),
    ] {
        let result = pin_attestation_keys(dir.path(), ORIGIN, &published).unwrap();
        assert_eq!(result.outcome, KeyPinOutcome::Unchanged);
        assert_eq!(result.unverified, ids(unverified));
        assert_eq!(bytes(&result.keys), bytes(&[key(1), key(2)]));
        assert_eq!(
            fs::read(attestation_key_pins_path(dir.path())).unwrap(),
            before
        );
    }
}

/// First contact trusts one key on sight and no more: a key added to a genuine record is refused
/// then too.
#[test]
fn first_contact_pins_only_what_follows_from_the_first_key() {
    let dir = TempDir::new().unwrap();

    let result = pin_attestation_keys(dir.path(), ORIGIN, &unsigned_at(&[1, 2, 9], 2)).unwrap();

    assert_eq!(result.outcome, KeyPinOutcome::FirstContact { keys: 2 });
    assert_eq!(result.unverified, ids(&[9]));
    assert_eq!(pinned(dir.path(), ORIGIN), Some(bytes(&[key(1), key(2)])));
}

/// A server that lost its key publishes one nothing signed in. The user pins it by name, and the
/// keys that one signs in follow again.
#[test]
fn a_key_the_user_trusts_is_pinned_and_carries_on() {
    let dir = TempDir::new().unwrap();
    pin_attestation_keys(dir.path(), ORIGIN, &history(&[1])).unwrap();
    let published = unsigned_at(&[1, 2, 3], 1);
    let refused = pin_attestation_keys(dir.path(), ORIGIN, &published).unwrap();
    assert_eq!(refused.unverified, ids(&[2, 3]));

    assert!(trust_attestation_key(dir.path(), ORIGIN, &key(2)).unwrap());
    assert!(!trust_attestation_key(dir.path(), ORIGIN, &key(2)).unwrap());

    let result = pin_attestation_keys(dir.path(), ORIGIN, &published).unwrap();
    assert_eq!(result.outcome, KeyPinOutcome::Extended { added: 1 });
    assert_eq!(result.unverified, []);
    assert_eq!(bytes(&result.keys), bytes(&[key(1), key(2), key(3)]));
}

#[test]
fn a_reordered_history_drops_nothing_and_the_pin_keeps_its_order() {
    let dir = TempDir::new().unwrap();
    pin_attestation_keys(dir.path(), ORIGIN, &history(&[1, 2])).unwrap();

    let result = pin_attestation_keys(dir.path(), ORIGIN, &history(&[2, 1])).unwrap();

    assert_eq!(result.outcome, KeyPinOutcome::Unchanged);
    assert_eq!(pinned(dir.path(), ORIGIN), Some(bytes(&[key(1), key(2)])));
}

#[test]
fn a_replaced_key_refuses_and_leaves_the_pin_untouched() {
    let dir = TempDir::new().unwrap();
    pin_attestation_keys(dir.path(), ORIGIN, &history(&[1, 2])).unwrap();
    let before = fs::read(attestation_key_pins_path(dir.path())).unwrap();

    let error = pin_attestation_keys(dir.path(), ORIGIN, &history(&[1, 9])).unwrap_err();

    assert!(
        matches!(
            &error,
            KeyPinError::HistoryRewritten { origin, missing: 1, pinned: 2 } if origin == ORIGIN
        ),
        "{error:?}"
    );
    assert_eq!(
        fs::read(attestation_key_pins_path(dir.path())).unwrap(),
        before
    );
}

#[test]
fn a_dropped_key_refuses_even_when_another_is_added() {
    let dir = TempDir::new().unwrap();
    pin_attestation_keys(dir.path(), ORIGIN, &history(&[1, 2])).unwrap();

    for published in [history(&[2]), history(&[2, 3])] {
        let error = pin_attestation_keys(dir.path(), ORIGIN, &published).unwrap_err();
        assert!(
            matches!(error, KeyPinError::HistoryRewritten { missing: 1, .. }),
            "{error:?}"
        );
    }
    assert_eq!(pinned(dir.path(), ORIGIN), Some(bytes(&[key(1), key(2)])));
}

#[test]
fn an_empty_history_is_refused_and_pins_nothing() {
    let dir = TempDir::new().unwrap();

    let error = pin_attestation_keys(dir.path(), ORIGIN, &history(&[])).unwrap_err();

    assert!(
        matches!(error, KeyPinError::EmptyHistory { .. }),
        "{error:?}"
    );
    assert!(!attestation_key_pins_path(dir.path()).exists());

    pin_attestation_keys(dir.path(), ORIGIN, &history(&[1])).unwrap();
    let error = pin_attestation_keys(dir.path(), ORIGIN, &history(&[])).unwrap_err();
    assert!(
        matches!(error, KeyPinError::EmptyHistory { .. }),
        "{error:?}"
    );
    assert_eq!(pinned(dir.path(), ORIGIN), Some(bytes(&[key(1)])));
}

#[test]
fn each_origin_has_its_own_pin() {
    let dir = TempDir::new().unwrap();
    pin_attestation_keys(dir.path(), ORIGIN, &history(&[1])).unwrap();

    let result = pin_attestation_keys(dir.path(), OTHER, &history(&[5])).unwrap();

    assert_eq!(result.outcome, KeyPinOutcome::FirstContact { keys: 1 });
    assert_eq!(pinned(dir.path(), ORIGIN), Some(bytes(&[key(1)])));
    assert_eq!(pinned(dir.path(), OTHER), Some(bytes(&[key(5)])));
}

/// A receipt the library kept before a rotation still verifies under the history the run
/// verifies under once the rotated-in key is pinned.
#[test]
fn a_receipt_persisted_before_a_rotation_still_verifies() {
    const NOW: i64 = 1_752_105_600;
    let dir = TempDir::new().unwrap();
    let old = signing_key(1);
    let ct = Hash32([0xAB; 32]);
    let core = CustodyReceiptCore {
        version: "custody-receipt/v1".into(),
        owner_id: None,
        crypto_suite_id: 1,
        protocol_version: "2026-07-10".into(),
        server_id: "capsule.example".into(),
        server_key_id: Hash32([0x11; 32]),
        receipt_seq: 1,
        prior_receipt_hash: None,
        upload_id: Uuid::from_u128(9).to_string(),
        asset_id: Uuid::from_u128(101).to_string(),
        blob_role: "original".into(),
        ciphertext_hash: ct,
        size: 4096,
        envelope_hash: None,
        uploaded_by_user: Uuid::from_u128(7).to_string(),
        uploaded_by_device: None,
        received_at: "2026-07-10T00:00:00Z".into(),
        unknown: Default::default(),
    };
    let receipt = CustodyReceipt {
        server_sig: old.sign(SignedKind::CustodyReceipt, &core.signing_bytes()),
        core,
    };
    let expected = ReceiptExpectations {
        ciphertext_hash: ct,
        size: 4096,
        role: BlobRole::Original,
        envelope_hash: None,
    };
    pin_attestation_keys(dir.path(), ORIGIN, &history(&[1])).unwrap();

    let rotated = pin_attestation_keys(dir.path(), ORIGIN, &history(&[1, 2])).unwrap();

    assert_eq!(rotated.outcome, KeyPinOutcome::Extended { added: 1 });
    assert!(verify_receipt(&receipt, &rotated.keys, &expected, NOW).is_ok());
}

#[test]
fn a_pin_file_of_another_schema_is_refused_not_rewritten() {
    let dir = TempDir::new().unwrap();
    let path = attestation_key_pins_path(dir.path());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let future = PinFile {
        version: PIN_FILE_VERSION + 1,
        servers: BTreeMap::new(),
    };
    let written = cbor::to_canonical_vec(&future).unwrap();
    fs::write(&path, &written).unwrap();

    let error = pin_attestation_keys(dir.path(), ORIGIN, &history(&[1])).unwrap_err();

    assert!(
        matches!(
            error,
            KeyPinError::UnsupportedVersion {
                found: 2,
                supported: 1
            }
        ),
        "{error:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), written);
}

#[test]
fn a_pinned_key_that_does_not_decode_is_a_typed_error() {
    let dir = TempDir::new().unwrap();
    let mut file = empty_pin_file();
    file.servers
        .insert(ORIGIN.to_owned(), vec![ByteBuf::from(vec![0u8; 3])]);
    store_pin_file(dir.path(), &file).unwrap();

    let error = load_pinned_attestation_keys(dir.path(), ORIGIN).unwrap_err();

    assert!(matches!(error, KeyPinError::CorruptPin { .. }), "{error:?}");
}

/// The pin file as `pin` leaves it in a fresh library, read back the way an export reads it.
fn carried_pin(pins: &[(&str, &[u8])]) -> Vec<u8> {
    let dir = TempDir::new().unwrap();
    for (origin, keys) in pins {
        pin_attestation_keys(dir.path(), origin, &history(keys)).unwrap();
    }
    read_attestation_key_pins(dir.path())
        .unwrap()
        .expect("something was pinned")
}

#[test]
fn an_unpinned_library_carries_no_pin() {
    let dir = TempDir::new().unwrap();
    assert_eq!(read_attestation_key_pins(dir.path()).unwrap(), None);
}

#[test]
fn a_pin_that_does_not_decode_is_not_carried() {
    let dir = TempDir::new().unwrap();
    let mut file = empty_pin_file();
    file.servers
        .insert(ORIGIN.to_owned(), vec![ByteBuf::from(vec![0u8; 3])]);
    store_pin_file(dir.path(), &file).unwrap();

    let error = read_attestation_key_pins(dir.path()).unwrap_err();

    assert!(matches!(error, KeyPinError::CorruptPin { .. }), "{error:?}");
}

#[test]
fn restoring_into_an_unpinned_library_writes_the_pin_byte_for_byte() {
    let carried = carried_pin(&[(ORIGIN, &[1, 2]), (OTHER, &[5])]);
    let dir = TempDir::new().unwrap();

    let outcome = restore_attestation_key_pins(dir.path(), &carried).unwrap();

    assert_eq!(outcome, KeyPinRestoreOutcome::Restored { origins: 2 });
    assert_eq!(
        fs::read(attestation_key_pins_path(dir.path())).unwrap(),
        carried
    );
    assert!(!crate::utils::paths::tmp_path(&attestation_key_pins_path(dir.path())).exists());
}

/// The point of carrying the pin: a server that drops a key pinned before the backup is
/// refused after the restore, not trusted on a fresh first contact.
#[test]
fn a_run_after_the_restore_refuses_a_history_that_drops_a_pinned_key() {
    let carried = carried_pin(&[(ORIGIN, &[1, 2])]);
    let dir = TempDir::new().unwrap();
    restore_attestation_key_pins(dir.path(), &carried).unwrap();

    let error = pin_attestation_keys(dir.path(), ORIGIN, &history(&[2, 3])).unwrap_err();

    assert!(
        matches!(
            error,
            KeyPinError::HistoryRewritten {
                missing: 1,
                pinned: 2,
                ..
            }
        ),
        "{error:?}"
    );
}

#[test]
fn a_restore_the_library_already_extends_writes_nothing() {
    let carried = carried_pin(&[(ORIGIN, &[1])]);
    let dir = TempDir::new().unwrap();
    pin_attestation_keys(dir.path(), ORIGIN, &history(&[1, 2])).unwrap();
    let before = fs::read(attestation_key_pins_path(dir.path())).unwrap();

    let outcome = restore_attestation_key_pins(dir.path(), &carried).unwrap();

    assert_eq!(outcome, KeyPinRestoreOutcome::Unchanged);
    assert_eq!(
        fs::read(attestation_key_pins_path(dir.path())).unwrap(),
        before
    );
}

#[test]
fn a_restore_that_extends_the_library_keeps_the_union() {
    let carried = carried_pin(&[(ORIGIN, &[1, 2, 3]), (OTHER, &[5])]);
    let dir = TempDir::new().unwrap();
    pin_attestation_keys(dir.path(), ORIGIN, &history(&[2])).unwrap();

    let outcome = restore_attestation_key_pins(dir.path(), &carried).unwrap();

    assert_eq!(
        outcome,
        KeyPinRestoreOutcome::Merged {
            origins_added: 1,
            keys_added: 2
        }
    );
    // The library's own key keeps its place; the carried ones follow in carried order.
    assert_eq!(
        pinned(dir.path(), ORIGIN),
        Some(bytes(&[key(2), key(1), key(3)]))
    );
    assert_eq!(pinned(dir.path(), OTHER), Some(bytes(&[key(5)])));
}

#[test]
fn diverging_histories_are_refused_and_neither_is_overwritten() {
    let carried = carried_pin(&[(OTHER, &[5]), (ORIGIN, &[1, 2])]);
    let dir = TempDir::new().unwrap();
    pin_attestation_keys(dir.path(), ORIGIN, &history(&[1, 9])).unwrap();
    let before = fs::read(attestation_key_pins_path(dir.path())).unwrap();

    let error = restore_attestation_key_pins(dir.path(), &carried).unwrap_err();

    match error {
        KeyPinError::HistoriesDiverge {
            origin,
            only_carried,
            only_local,
        } => {
            assert_eq!(origin, ORIGIN);
            assert_eq!((only_carried, only_local), (1, 1));
        }
        other => panic!("expected HistoriesDiverge, got {other:?}"),
    }
    // Not even the origin that would have merged cleanly was written.
    assert_eq!(
        fs::read(attestation_key_pins_path(dir.path())).unwrap(),
        before
    );
}

#[test]
fn a_carried_pin_that_does_not_decode_is_refused_before_any_write() {
    let dir = TempDir::new().unwrap();
    let mut file = empty_pin_file();
    file.servers
        .insert(ORIGIN.to_owned(), vec![ByteBuf::from(vec![0u8; 3])]);
    let corrupt = cbor::to_canonical_vec(&file).unwrap();

    let error = restore_attestation_key_pins(dir.path(), &corrupt).unwrap_err();
    assert!(matches!(error, KeyPinError::CorruptPin { .. }), "{error:?}");

    let older = cbor::to_canonical_vec(&PinFile {
        version: PIN_FILE_VERSION - 1,
        servers: BTreeMap::new(),
    })
    .unwrap();
    let error = restore_attestation_key_pins(dir.path(), &older).unwrap_err();
    assert!(
        matches!(error, KeyPinError::UnsupportedVersion { .. }),
        "{error:?}"
    );

    let error = restore_attestation_key_pins(dir.path(), b"not cbor").unwrap_err();
    assert!(matches!(error, KeyPinError::Codec(_)), "{error:?}");
    assert!(!attestation_key_pins_path(dir.path()).exists());
}

/// A pin from a newer build is skipped, not refused: the backup it rides still restores here.
/// The newer schema is free to change its shape; only its `version` field is read.
#[test]
fn a_carried_pin_of_a_newer_schema_is_skipped_and_writes_nothing() {
    #[derive(Serialize)]
    struct FuturePinFile {
        version: u8,
        servers: Vec<String>,
    }
    let future = cbor::to_canonical_vec(&FuturePinFile {
        version: PIN_FILE_VERSION + 1,
        servers: vec!["a shape this build cannot decode".to_owned()],
    })
    .unwrap();

    let empty = TempDir::new().unwrap();
    assert_eq!(
        restore_attestation_key_pins(empty.path(), &future).unwrap(),
        KeyPinRestoreOutcome::SkippedNewerSchema {
            found: PIN_FILE_VERSION + 1
        }
    );
    assert!(!attestation_key_pins_path(empty.path()).exists());

    let pinned_dir = TempDir::new().unwrap();
    pin_attestation_keys(pinned_dir.path(), ORIGIN, &history(&[1])).unwrap();
    let before = fs::read(attestation_key_pins_path(pinned_dir.path())).unwrap();
    assert_eq!(
        restore_attestation_key_pins(pinned_dir.path(), &future).unwrap(),
        KeyPinRestoreOutcome::SkippedNewerSchema {
            found: PIN_FILE_VERSION + 1
        }
    );
    assert_eq!(
        fs::read(attestation_key_pins_path(pinned_dir.path())).unwrap(),
        before
    );
}
