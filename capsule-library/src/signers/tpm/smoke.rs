use std::sync::Arc;

use capsule_core::crypto::keys::{P256HybridSigningKey, Signer as _};
use capsule_core::crypto::signed_kind::SignedKind;

use super::*;

/// The round trip `README-tpm.md` describes, against the TPM that `TPM2TOOLS_TCTI` names: enroll a
/// key, compose it into the hybrid device key, sign, verify, and prove the key cannot leave. It
/// does nothing where the variable is unset.
#[test]
fn a_tpm_key_signs_a_message_of_any_length() {
    if std::env::var_os("TPM2TOOLS_TCTI").is_none() {
        return;
    }
    let signer = Arc::new(TpmSigner::from_environment().expect("open the TPM"));
    let alias = "capsule-smoke-dsk".to_string();
    assert_eq!(signer.enroll(alias.clone()).expect("enroll").len(), 64);
    signer
        .assert_non_exportable(alias.clone())
        .expect("fixedTPM|fixedParent");
    let hybrid = P256HybridSigningKey::enroll(signer, alias, &[3u8; 32]).expect("compose");
    // A TPM hashes at most 1024 bytes in one command.
    for len in [0, 1024, 1025, 100_000] {
        let msg = vec![0x5A; len];
        let sig = hybrid.sign(SignedKind::Sidecar, &msg).expect("sign");
        let key = hybrid.verifying_key();
        assert!(key.verify(SignedKind::Sidecar, &msg, &sig), "{len} bytes");
        assert!(!key.verify(SignedKind::Sidecar, b"tampered", &sig));
    }
}
