use std::sync::Arc;

use super::*;
use crate::crypto::keys::directory::{DeviceEntry, DirectoryCore};
use crate::crypto::keys::{ClassicalAlgorithm, HybridSigningKey};

/// The acceptance criterion: enroll a mock P-256 element, sign a fixed payload,
/// verify both halves through the algorithm-tagged hybrid verifying key, assert an
/// Ed25519-only verifier rejects it, assert non-exportability, and prove directory dispatch
/// on the entry's declared classical algorithm.
#[test]
fn p256_hybrid_round_trip_and_directory_dispatch() {
    use uuid::Uuid;

    // A mock P-256 secure element (software `p256`) stands in for the Secure Enclave.
    let element = Arc::new(MockP256Element::new([7u8; 32], false));
    let signer =
        P256HybridSigningKey::enroll(element.clone(), "device-dsk".into(), &[3u8; 32]).unwrap();

    // The published hybrid key is P-256-tagged; both halves verify.
    let vk = signer.verifying_key();
    assert_eq!(vk.classical_algorithm(), ClassicalAlgorithm::EcdsaP256);

    let msg = b"asset manifest bytes";
    let sig = signer.sign(SignedKind::AssetManifest, msg).unwrap();
    assert_eq!(sig.classical_algorithm(), ClassicalAlgorithm::EcdsaP256);
    assert!(
        vk.verify(SignedKind::AssetManifest, msg, &sig),
        "the hardware-composed P-256 hybrid signature must verify against the published key"
    );
    assert!(!vk.verify(SignedKind::AssetManifest, b"tampered", &sig));

    // The hardware P-256 half is load-bearing: a different element (different P-256 key) with
    // the SAME software ML-DSA seed must not verify — so the P-256 half genuinely gates.
    let other = P256HybridSigningKey::enroll(
        Arc::new(MockP256Element::new([9u8; 32], false)),
        "other".into(),
        &[3u8; 32],
    )
    .unwrap();
    assert!(
        !other
            .verifying_key()
            .verify(SignedKind::AssetManifest, msg, &sig),
        "the hardware P-256 half must gate, not just the shared software PQ half"
    );

    // Algorithm dispatch: an Ed25519-only verifier must reject the P-256 signature.
    let ed_vk = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]).verifying_key();
    assert_eq!(ed_vk.classical_algorithm(), ClassicalAlgorithm::Ed25519);
    assert!(
        !ed_vk.verify(SignedKind::AssetManifest, msg, &sig),
        "an Ed25519 verifier must reject a P-256 signature"
    );

    // Non-exportability contract (the existing `HardwareSigner` smoke): a conforming element
    // asserts Ok; an exportable one is detected.
    assert!(element.assert_non_exportable("device-dsk".into()).is_ok());
    assert!(
        MockP256Element::new([7; 32], true)
            .assert_non_exportable("x".into())
            .is_err()
    );

    // Serde keeps the P-256 tag recoverable across the wire, and the Ed25519 vectors below
    // (see hybrid_sig.rs) are unchanged because only the classical-half length differs.
    let sig_back: HybridSignature =
        crate::cbor::from_slice(&crate::cbor::to_canonical_vec(&sig).unwrap()).unwrap();
    assert_eq!(
        sig_back.classical_algorithm(),
        ClassicalAlgorithm::EcdsaP256
    );
    assert!(vk.verify(SignedKind::AssetManifest, msg, &sig_back));
    let vk_back: HybridVerifyingKey =
        crate::cbor::from_slice(&crate::cbor::to_canonical_vec(&vk).unwrap()).unwrap();
    assert_eq!(vk_back, vk);

    // Directory dispatch: a signed device directory carries the P-256 device entry; lookup +
    // verify dispatches on the entry's declared classical algorithm.
    let ik = HybridSigningKey::from_seed_bytes(&[10; 32], &[11; 32]);
    let directory = DirectoryCore {
        user_id: Uuid::from_u128(1),
        directory_version: 1,
        updated_at: "2026-05-31T00:00:00Z".into(),
        devices: vec![DeviceEntry {
            device_id: Uuid::from_u128(0xD1),
            dsk_public: vk.clone(),
            dek_public: None,
            added_at: "2026-05-30T00:00:00Z".into(),
            revoked_at: None,
            unknown: Default::default(),
        }],
        recovery: None,
        unknown: Default::default(),
    }
    .sign(&ik);
    assert!(directory.verify(&ik.verifying_key()));
    let entry = directory.device(&Uuid::from_u128(0xD1)).unwrap();
    assert_eq!(
        entry.dsk_public.classical_algorithm(),
        ClassicalAlgorithm::EcdsaP256
    );
    assert!(
        entry
            .dsk_public
            .verify(SignedKind::AssetManifest, msg, &sig),
        "the directory's P-256 entry verifies the P-256 signature"
    );
    // A cross-algorithm Ed25519 signature does not pass the P-256 directory entry.
    let ed_sig =
        HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]).sign(SignedKind::AssetManifest, msg);
    assert!(
        !entry
            .dsk_public
            .verify(SignedKind::AssetManifest, msg, &ed_sig)
    );
}

/// What a P-256 key wrote stays readable: these bytes were produced by `p256` 0.13, and a release
/// that encodes a key, signs or verifies differently would strand every enrolled device.
#[test]
fn p256_encodings_and_signatures_are_pinned() {
    const MSG: &[u8] = b"asset manifest bytes";
    let element = MockP256Element::new([7u8; 32], false);
    let point = element.classical_public_key("k".into()).unwrap();
    assert_eq!(
        hex::encode(&point),
        "041e18532fd4754c02f3041d9c75ceb33b83ffd81ac7ce4fe882ccb1c98bc5896ea46c311c4e2ff40dd96a3653e6e45445d32dfe486eced75c7a90c6a18881c0a3"
    );

    // RFC 6979 makes the nonce a function of the key and the message, so the signature is fixed.
    let der = element.sign_classical("k".into(), MSG.to_vec()).unwrap();
    assert_eq!(
        hex::encode(&der),
        "30460221009e67631b669abd71a647f88327c0b8183ccdb7c400dfedf51f3aa5204cec0f7d022100d9930402962087abf60910ddca01a7b112d80ae73865d7d42cf4b78be45d8e00"
    );

    let signer = P256HybridSigningKey::enroll(Arc::new(element), "k".into(), &[3u8; 32]).unwrap();
    let vk = signer.verifying_key();
    assert_eq!(
        hex::encode(&vk.to_bytes()[..33]),
        "031e18532fd4754c02f3041d9c75ceb33b83ffd81ac7ce4fe882ccb1c98bc5896e"
    );
    // The hybrid covers the message under its kind, so what verifies here is a signature over that.
    let message = SignedKind::AssetManifest.message(MSG);
    let element = MockP256Element::new([7u8; 32], false);
    let der = element.sign_classical("k".into(), message.clone()).unwrap();
    let ml = signer.ml.sign(&message).encode().to_vec();
    let verifies = |der: &[u8]| {
        vk.verify(
            SignedKind::AssetManifest,
            MSG,
            &HybridSignature::from_p256_halves(der.to_vec(), ml.clone()),
        )
    };

    // The same signature with `n - s`: a secure element emits either form. Exactly one verifies,
    // so nobody can give a signed record a second identity.
    let signature = p256::ecdsa::Signature::from_der(&der).unwrap();
    let (r, s) = signature.split_scalars();
    let twin = p256::ecdsa::Signature::from_scalars(r, -s).unwrap();
    let twin = twin.to_der().as_bytes().to_vec();
    assert_ne!(twin, der);
    assert_ne!(verifies(&der), verifies(&twin));

    // What a signer applies picks that form, from either.
    let low = low_s_der(&der).unwrap();
    assert_eq!(low_s_der(&twin).unwrap(), low);
    assert!(verifies(&low));
}

/// An element that emits one form or the other, or something that is no signature.
#[derive(Debug, Clone, Copy)]
enum Emits {
    HighS,
    LowS,
    RawScalars,
}

struct FormedElement(MockP256Element, Emits);

impl HardwareSigner for FormedElement {
    fn enroll(&self, alias: String) -> Result<Vec<u8>, HardwareSignerError> {
        self.0.enroll(alias)
    }
    fn classical_public_key(&self, alias: String) -> Result<Vec<u8>, HardwareSignerError> {
        self.0.classical_public_key(alias)
    }
    fn sign_classical(&self, alias: String, msg: Vec<u8>) -> Result<Vec<u8>, HardwareSignerError> {
        let der = low_s_der(&self.0.sign_classical(alias, msg)?).unwrap();
        let low = p256::ecdsa::Signature::from_der(&der).unwrap();
        let (r, s) = low.split_scalars();
        Ok(match self.1 {
            Emits::LowS => der,
            Emits::HighS => p256::ecdsa::Signature::from_scalars(r, -s)
                .unwrap()
                .to_der()
                .as_bytes()
                .to_vec(),
            Emits::RawScalars => low.to_bytes().to_vec(),
        })
    }
    fn assert_non_exportable(&self, alias: String) -> Result<(), HardwareSignerError> {
        self.0.assert_non_exportable(alias)
    }
}

/// #1589: whichever form the element emits, what leaves the signer is the one form that verifies,
/// and the same bytes. Raw `r‖s` is an error where it is made, not a signature nobody accepts.
#[test]
fn every_signature_leaves_the_signer_in_the_low_s_form() {
    let signed_by = |emits| {
        let element = FormedElement(MockP256Element::new([7u8; 32], false), emits);
        let signer =
            P256HybridSigningKey::enroll(Arc::new(element), "k".into(), &[3u8; 32]).unwrap();
        let signature = signer.sign(SignedKind::AssetManifest, b"msg");
        (signer.verifying_key(), signature)
    };
    let (vk, low) = signed_by(Emits::LowS);
    let (_, high) = signed_by(Emits::HighS);
    let low = low.unwrap();
    assert_eq!(high.unwrap(), low);
    assert!(vk.verify(SignedKind::AssetManifest, b"msg", &low));
    assert!(matches!(
        signed_by(Emits::RawScalars).1,
        Err(CryptoError::Malformed(_))
    ));
}

/// A secure element signs whatever it is handed, so the kind has to be in what it is handed.
#[test]
fn a_hardware_half_covers_the_kind() {
    let element = Arc::new(MockP256Element::new([7u8; 32], false));
    let signer = P256HybridSigningKey::enroll(element.clone(), "k".into(), &[3u8; 32]).unwrap();
    let vk = signer.verifying_key();
    let sig = signer.sign(SignedKind::Sidecar, b"msg").unwrap();
    assert!(vk.verify(SignedKind::Sidecar, b"msg", &sig));
    assert!(!vk.verify(SignedKind::AlbumDoc, b"msg", &sig));

    // The right software half beside a hardware half over the bare bytes is refused.
    let bare = element.sign_classical("k".into(), b"msg".to_vec()).unwrap();
    let ml = signer
        .ml
        .sign(&SignedKind::Sidecar.message(b"msg"))
        .encode()
        .to_vec();
    let mixed = HybridSignature::from_p256_halves(bare, ml);
    assert!(!vk.verify(SignedKind::Sidecar, b"msg", &mixed));
}
