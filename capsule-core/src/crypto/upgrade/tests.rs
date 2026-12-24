use proptest::prelude::*;

use super::*;
use crate::cbor::arbitrary::{from_newer_writer, unknown_keys};
use crate::crypto::keys::{DeviceEntry, DirectoryCore, HybridSigningKey};

const ALBUM: Uuid = Uuid::from_u128(0xA);
const USER: Uuid = Uuid::from_u128(0x1);
const DEVICE: Uuid = Uuid::from_u128(0x2);

fn dsk() -> HybridSigningKey {
    HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32])
}

fn directory() -> DeviceDirectory {
    DirectoryCore {
        user_id: USER,
        directory_version: 1,
        updated_at: "2026-09-01T00:00:00Z".into(),
        devices: vec![DeviceEntry {
            device_id: DEVICE,
            dsk_public: dsk().verifying_key(),
            dek_public: None,
            added_at: "2026-09-01T00:00:00Z".into(),
            revoked_at: None,
            unknown: BTreeMap::new(),
        }],
        recovery: None,
        unknown: BTreeMap::new(),
    }
    .sign(&HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32]))
}

fn intent() -> UpgradeIntent {
    UpgradeIntent {
        intent_id: Uuid::from_u128(0x3),
        album_id: ALBUM,
        from_protocol_version: "2026-01-01".into(),
        to_protocol_version: "2027-01-01".into(),
        from_suite_id: 1,
        to_suite_id: 1,
        proposer_user: USER,
        proposer_device: DEVICE,
        deadline_secs: 60,
        unknown: BTreeMap::new(),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// An intent from a newer writer verifies over the keys it added, and not without them.
    #[test]
    fn an_intent_keeps_unknown_keys_under_the_signature(unknown in unknown_keys()) {
        let signed_bytes = from_newer_writer(&intent(), &unknown, &[]);
        let intent: UpgradeIntent = crate::cbor::from_slice(&signed_bytes).unwrap();
        prop_assert_eq!(&intent.signing_bytes().unwrap(), &signed_bytes);
        let mut signed = SignedUpgradeIntent { intent, proposer_sig: dsk().sign(SignedKind::UpgradeIntent, &signed_bytes) };
        prop_assert_eq!(signed.verify(&directory(), ALBUM), Ok(()));
        signed.intent.unknown.clear();
        prop_assert!(signed.verify(&directory(), ALBUM).is_err());
    }

    /// A lineage is signed as part of a manifest, so its own unknown keys re-encode unchanged.
    #[test]
    fn a_lineage_keeps_unknown_keys(unknown in unknown_keys()) {
        let lineage = UpgradeLineage {
            old_album_id: ALBUM,
            intent_id: Uuid::from_u128(0x3),
            frozen_state_hash: Hash32([7; 32]),
            from_suite_id: 1,
            to_suite_id: 1,
            unknown: BTreeMap::new(),
        };
        let bytes = from_newer_writer(&lineage, &unknown, &[]);
        let back: UpgradeLineage = crate::cbor::from_slice(&bytes).unwrap();
        prop_assert_eq!(crate::cbor::to_canonical_vec(&back).unwrap(), bytes);
    }
}
