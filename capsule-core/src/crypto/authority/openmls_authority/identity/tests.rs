use proptest::prelude::*;

use super::*;
use crate::cbor::arbitrary::{from_newer_writer, unknown_keys};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// A leaf binding from a newer writer verifies over the keys it added, and not without them.
    #[test]
    fn a_leaf_binding_keeps_unknown_keys_under_the_signature(unknown in unknown_keys()) {
        let device = MlsDeviceIdentity::generate(Uuid::from_u128(1), Uuid::from_u128(2)).unwrap();
        let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
        let directory = device.signed_directory(&ik, 1, "2026-06-01T00:00:00Z");
        let leaf_key = vec![7; 32];
        let core = LeafBinding::create(device.user_id, device.device_id, leaf_key.clone(), &device.dsk)
            .unwrap()
            .core;

        let signed_bytes = from_newer_writer(&core, &unknown, &[]);
        let mut binding = LeafBinding {
            core: crate::cbor::from_slice(&signed_bytes).unwrap(),
            identity_sig: device.dsk.sign(SignedKind::LeafBinding, &signed_bytes),
        };
        let verify = |binding: &LeafBinding| {
            let credential = BasicCredential::new(binding.to_credential_bytes().unwrap());
            verify_leaf_binding(&credential.into(), &leaf_key, &directory)
        };
        prop_assert_eq!(&binding.core.signing_bytes().unwrap(), &signed_bytes);
        prop_assert_eq!(verify(&binding).unwrap(), (device.user_id, device.device_id));
        binding.core.unknown.clear();
        prop_assert!(verify(&binding).is_err());
    }
}
