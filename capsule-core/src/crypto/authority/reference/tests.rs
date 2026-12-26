use proptest::prelude::*;

use super::*;
use crate::cbor::arbitrary::{from_newer_writer, unknown_keys};

fn setup() -> (Uuid, HybridSigningKey, HybridSigningKey, HybridSigningKey) {
    // album, admin key, write-tier epoch 1 key, write-tier epoch 2 key
    (
        Uuid::from_u128(0xA1),
        HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]),
        HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32]),
        HybridSigningKey::from_seed_bytes(&[5; 32], &[6; 32]),
    )
}

#[test]
fn lookups_reflect_attested_epochs() {
    let (album, admin, w1, w2) = setup();
    let auth = ReferenceAuthority::new(album, admin.verifying_key())
        .with_epoch(&admin, AmkVersion(1), &w1.verifying_key(), true)
        .with_epoch(&admin, AmkVersion(2), &w2.verifying_key(), false);

    assert!(auth.admin_chain_verifies());
    assert_eq!(auth.epoch_ceiling(), AmkVersion(2));
    assert_eq!(
        auth.write_tier_pubkey(AmkVersion(1)),
        Some(w1.verifying_key())
    );
    assert_eq!(
        auth.write_tier_pubkey(AmkVersion(2)),
        Some(w2.verifying_key())
    );
    assert_eq!(auth.write_tier_pubkey(AmkVersion(3)), None);
    // Epoch 1 AMK held; epoch 2 not yet (pending territory).
    assert!(auth.has_amk(AmkVersion(1)));
    assert!(!auth.has_amk(AmkVersion(2)));
}

#[test]
fn mark_amk_present_flips_pending() {
    let (album, admin, w1, _) = setup();
    let mut auth = ReferenceAuthority::new(album, admin.verifying_key()).with_epoch(
        &admin,
        AmkVersion(1),
        &w1.verifying_key(),
        false,
    );
    assert!(!auth.has_amk(AmkVersion(1)));
    auth.mark_amk_present(AmkVersion(1));
    assert!(auth.has_amk(AmkVersion(1)));
}

#[test]
fn forged_attestation_fails_admin_chain() {
    let (album, admin, w1, _) = setup();
    let mut auth = ReferenceAuthority::new(album, admin.verifying_key()).with_epoch(
        &admin,
        AmkVersion(1),
        &w1.verifying_key(),
        true,
    );
    // Tamper an entry's signature: the admin chain must no longer verify.
    auth.entries.get_mut(&1).unwrap().admin_sig =
        HybridSigningKey::from_seed_bytes(&[9; 32], &[9; 32])
            .sign(SignedKind::EpochAttestation, b"not the attestation");
    assert!(!auth.admin_chain_verifies());
}

#[test]
fn attestation_signed_by_wrong_admin_fails() {
    let (album, admin, w1, _) = setup();
    let imposter = HybridSigningKey::from_seed_bytes(&[7; 32], &[8; 32]);
    // Build with the imposter signing, but claim the real admin's public key.
    let mut auth = ReferenceAuthority::new(album, admin.verifying_key());
    // Bypass the debug_assert by inserting a wrongly-signed entry directly.
    let wt = w1.verifying_key();
    let sig = imposter.sign(
        SignedKind::EpochAttestation,
        &attestation_bytes(album, AmkVersion(1), &wt, None, &BTreeMap::new()),
    );
    auth.entries.insert(
        1,
        Entry {
            write_tier_pub: wt,
            closes: None,
            admin_sig: sig,
            amk_present: true,
            unknown: BTreeMap::new(),
        },
    );
    auth.ceiling = AmkVersion(1);
    assert!(
        !auth.admin_chain_verifies(),
        "an attestation not signed by the declared admin must be rejected"
    );
}

#[test]
fn ceiling_inconsistent_with_entries_fails() {
    let (album, admin, w1, _) = setup();
    let mut auth = ReferenceAuthority::new(album, admin.verifying_key()).with_epoch(
        &admin,
        AmkVersion(1),
        &w1.verifying_key(),
        true,
    );
    // Fabricate a higher ceiling than any attested epoch.
    auth.ceiling = AmkVersion(5);
    assert!(!auth.admin_chain_verifies());
}

#[test]
fn ledger_round_trip_reverifies_and_restores_amk_presence() {
    let (album, admin, w1, w2) = setup();
    let auth = ReferenceAuthority::new(album, admin.verifying_key())
        .with_epoch(&admin, AmkVersion(1), &w1.verifying_key(), true)
        .with_epoch(&admin, AmkVersion(2), &w2.verifying_key(), false);

    // Serialize → canonical CBOR → deserialize preserves the ledger.
    let bytes = cbor::to_canonical_vec(&auth.to_ledger()).unwrap();
    let decoded: SignedEpochLedger = cbor::from_slice(&bytes).unwrap();

    // Rebuild holding only epoch 1's AMK locally (presence is restored out-of-band).
    let restored = ReferenceAuthority::from_ledger(&decoded, &BTreeSet::from([1])).unwrap();
    assert!(restored.admin_chain_verifies());
    assert_eq!(restored.epoch_ceiling(), AmkVersion(2));
    assert_eq!(
        restored.write_tier_pubkey(AmkVersion(2)),
        Some(w2.verifying_key())
    );
    assert!(restored.has_amk(AmkVersion(1)));
    assert!(!restored.has_amk(AmkVersion(2)));
}

#[test]
fn tampered_ledger_is_rejected_on_reload() {
    let (album, admin, w1, w2) = setup();
    let auth = ReferenceAuthority::new(album, admin.verifying_key()).with_epoch(
        &admin,
        AmkVersion(1),
        &w1.verifying_key(),
        true,
    );
    // Swap in a different write-tier key with no matching admin re-signature.
    let mut ledger = auth.to_ledger();
    ledger.entries[0].write_tier_pub = w2.verifying_key();
    assert!(ReferenceAuthority::from_ledger(&ledger, &BTreeSet::from([1])).is_none());
}

/// The admin key signs what the epoch before admitted, and the ledger carries the records beside
/// it. Neither can be changed, and neither travels without the other being checked.
#[test]
fn a_ledger_carries_what_each_epoch_admitted() {
    let (album, admin, w1, w2) = setup();
    let create = |n: u8| (Uuid::from_u128(n.into()), Hash32::from_bytes([n; 32]));
    let mut auth = ReferenceAuthority::new(album, admin.verifying_key()).with_epoch(
        &admin,
        AmkVersion(1),
        &w1.verifying_key(),
        true,
    );
    auth.record_admitted([create(1), create(2)]);
    auth.attest_epoch(&admin, AmkVersion(2), &w2.verifying_key(), true);
    auth.record_admitted([create(3)]);

    let held = BTreeSet::from([1, 2]);
    let ledger = auth.to_ledger();
    let wire = cbor::to_canonical_vec(&ledger).unwrap();
    let ledger: SignedEpochLedger = cbor::from_slice(&wire).unwrap();
    let judge = |ledger: &SignedEpochLedger, n: u8| {
        let restored = ReferenceAuthority::from_ledger(ledger, &held)?;
        let (id, hash) = create(n);
        Some(restored.admission(AmkVersion(1), &id, &hash))
    };
    assert_eq!(judge(&ledger, 2), Some(Admission::Admitted));
    assert_eq!(judge(&ledger, 3), Some(Admission::Admitted));
    assert_eq!(judge(&ledger, 4), Some(Admission::Late));

    let mut without = ledger.clone();
    without.records.clear();
    assert_eq!(judge(&without, 4), Some(Admission::Unknown));

    let mut more = ledger.clone();
    more.records
        .get_mut(&1)
        .unwrap()
        .insert(create(4).0, create(4).1);
    assert_eq!(judge(&more, 4), None);
    let mut closed_otherwise = more;
    closed_otherwise.entries[1].closes = Some(closed_otherwise.records[&1].closing());
    assert_eq!(judge(&closed_otherwise, 4), None);
}

/// The late records of the open epoch count against the budget before any closed epoch's set. They
/// are kept whole or not at all, and when they alone take more they cost no closed epoch its set.
#[test]
fn trimming_counts_the_open_epochs_late_records_first() {
    let (album, admin, w1, w2) = setup();
    let record = |n: u8| (Uuid::from_u128(n.into()), Hash32::from_bytes([n; 32]));
    let trimmed = |open: std::ops::Range<u8>, budget: &dyn Fn(usize, usize) -> usize| {
        let mut auth = ReferenceAuthority::new(album, admin.verifying_key());
        for epoch in 1..=3 {
            let key = if epoch % 2 == 0 { &w2 } else { &w1 };
            auth.attest_epoch(&admin, AmkVersion(epoch), &key.verifying_key(), true);
            if epoch < 3 {
                auth.record_admitted([record(u8::try_from(epoch).unwrap())]);
            }
        }
        auth.record_admitted(open.map(record));
        let mut ledger = auth.to_ledger();
        assert_eq!(
            ledger.records[&1].encoded_len(),
            ledger.records[&2].encoded_len()
        );
        let budget = budget(ledger.open.encoded_len(), ledger.records[&1].encoded_len());
        ledger.trim_records(budget);
        let epochs: Vec<u32> = ledger.records.keys().copied().collect();
        (ledger.open.len(), epochs)
    };
    let all = trimmed(10..13, &|open, set| open + 2 * set);
    assert_eq!(all, (3, vec![1, 2]));
    let oldest_out = trimmed(10..13, &|open, set| open + 2 * set - 1);
    assert_eq!(oldest_out, (3, vec![2]), "the open records count first");
    let only_open = trimmed(10..13, &|open, _| open);
    assert_eq!(only_open, (3, vec![]));
    // What three late records take is room for both closed sets.
    let open_out = trimmed(10..13, &|open, _| open - 1);
    assert_eq!(open_out, (0, vec![1, 2]), "dropped whole");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// An epoch attested by a newer writer verifies over the keys it added, and not without them.
    /// The album is the ledger's alone to name.
    #[test]
    fn a_ledger_entry_keeps_unknown_keys_under_the_signature(unknown in unknown_keys()) {
        let (album, admin, w1, _) = setup();
        let mut ledger = ReferenceAuthority::new(album, admin.verifying_key())
            .with_epoch(&admin, AmkVersion(1), &w1.verifying_key(), true)
            .to_ledger();
        let attestation: Value = cbor::from_slice(&attestation_bytes(
            album,
            AmkVersion(1),
            &w1.verifying_key(),
            None,
            &BTreeMap::new(),
        ))
        .unwrap();
        ledger.entries[0].admin_sig = admin.sign(SignedKind::EpochAttestation, &from_newer_writer(&attestation, &unknown, &[]));
        let decode = |ledger: &SignedEpochLedger, unknown: &BTreeMap<String, Value>| {
            let wire = from_newer_writer(&ledger.entries, unknown, &[]);
            cbor::from_slice::<Vec<LedgerEntry>>(&wire)
        };
        let held = BTreeSet::new();

        ledger.entries = decode(&ledger, &unknown).unwrap();
        let authority = ReferenceAuthority::from_ledger(&ledger, &held).expect("it verifies");
        prop_assert_eq!(
            cbor::to_canonical_vec(&authority.to_ledger()).unwrap(),
            cbor::to_canonical_vec(&ledger).unwrap()
        );
        ledger.entries[0].unknown.clear();
        prop_assert!(ReferenceAuthority::from_ledger(&ledger, &held).is_none());

        let another_album = BTreeMap::from([("album_id".to_owned(), Value::Null)]);
        prop_assert!(decode(&ledger, &another_album).is_err());
    }
}
