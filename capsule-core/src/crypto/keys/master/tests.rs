use super::*;

fn purpose() -> SealPurpose {
    SealPurpose::AccountIdentity {
        user_id: Uuid::from_u128(1),
    }
}

#[test]
fn seal_open_round_trip() {
    let mk = MasterKey::generate();
    let secret = b"device signing key seeds";
    let blob = mk.seal(purpose(), secret);
    assert_ne!(&blob[12..], secret, "ciphertext must not equal plaintext");
    assert_eq!(mk.open(purpose(), &blob).unwrap().as_slice(), secret);
}

#[test]
fn open_rejects_wrong_key_and_tamper() {
    let mk = MasterKey::generate();
    let blob = mk.seal(purpose(), b"x");
    assert!(MasterKey::generate().open(purpose(), &blob).is_err());

    let mut t = blob.clone();
    *t.last_mut().unwrap() ^= 0x01;
    assert!(mk.open(purpose(), &t).is_err());
}

#[test]
fn default_album_id_is_deterministic_per_master() {
    let mk = MasterKey::from_bytes([5u8; 32]);
    let id1 = mk.derive_default_album_id();
    let id2 = MasterKey::from_bytes([5u8; 32]).derive_default_album_id();
    assert_eq!(
        id1, id2,
        "same master must recompute the same default album id"
    );
    // Different master → different id.
    assert_ne!(
        id1,
        MasterKey::from_bytes([6u8; 32]).derive_default_album_id()
    );
    // It is a well-formed v8 UUID.
    assert_eq!(id1.get_version(), Some(uuid::Version::Custom));
}

#[test]
fn seal_uses_fresh_nonce() {
    let mk = MasterKey::generate();
    assert_ne!(mk.seal(purpose(), b"same"), mk.seal(purpose(), b"same"));
}

/// A blob opens only under the purpose and the id it was sealed for.
#[test]
fn a_seal_opens_only_for_its_own_purpose_and_context() {
    let mk = MasterKey::generate();
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let purposes = |id| {
        [
            SealPurpose::AccountIdentity { user_id: id },
            SealPurpose::IdentityEscrow { user_id: id },
            SealPurpose::DeviceSigning { device_id: id },
            SealPurpose::DeviceEncryption { device_id: id },
            SealPurpose::DeviceSignerSeed { device_id: id },
            SealPurpose::AlbumStore { device_id: id },
            SealPurpose::AlbumEscrow { album_id: id },
            SealPurpose::DropKey {
                opaque_id: id.into_bytes(),
            },
        ]
    };
    let all: Vec<SealPurpose> = [purposes(a), purposes(b)].concat();
    for sealed_for in &all {
        let blob = mk.seal(*sealed_for, b"secret");
        for opened_as in &all {
            assert_eq!(
                mk.open(*opened_as, &blob).is_ok(),
                sealed_for == opened_as,
                "{sealed_for:?} opened as {opened_as:?}"
            );
        }
    }
}

/// The associated data is authenticated, and the sealing key is a subkey, never the master key.
#[test]
fn the_associated_data_authenticates_the_purpose_and_context() {
    let mk = MasterKey::from_bytes([7; 32]);
    let blob = mk.seal(purpose(), b"secret");
    let (nonce, ct) = blob.split_first_chunk::<NONCE_LEN>().unwrap();
    let sealed_under = |cipher: Aes256Gcm, aad: &[u8]| {
        cipher
            .decrypt(nonce.into(), Payload { msg: ct, aad })
            .is_ok()
    };
    assert!(sealed_under(mk.cipher(purpose()), &purpose().aad()));
    assert!(!sealed_under(mk.cipher(purpose()), b""));
    let bare = Aes256Gcm::new(mk.as_bytes().into());
    assert!(!sealed_under(bare, &purpose().aad()));
}

/// Every type that holds a private key zeroes it on drop.
#[test]
fn key_holding_types_zero_on_drop() {
    use crate::crypto::keys::{
        Amk, DekKeypair, HybridSigningKey, P256HybridDek, PersistedAlbum, SoftwareSigner,
    };
    fn zeroes_on_drop<T: ZeroizeOnDrop>() {}
    zeroes_on_drop::<MasterKey>();
    zeroes_on_drop::<Amk>();
    zeroes_on_drop::<HybridSigningKey>();
    zeroes_on_drop::<DekKeypair>();
    zeroes_on_drop::<P256HybridDek>();
    zeroes_on_drop::<SoftwareSigner>();
    zeroes_on_drop::<PersistedAlbum>();
    // The crates behind the composite keys zero their own halves.
    zeroes_on_drop::<ed25519_dalek::SigningKey>();
    zeroes_on_drop::<ml_dsa::SigningKey<ml_dsa::MlDsa65>>();
    zeroes_on_drop::<ml_kem::DecapsulationKey<ml_kem::MlKem768>>();
    // The key schedule of every seal, which `aes-gcm` clears only with its `zeroize` feature.
    zeroes_on_drop::<Aes256Gcm>();
}

/// Zeroing overwrites the bytes, not only the marker.
#[test]
fn zeroing_a_key_overwrites_its_bytes() {
    let mut master = MasterKey::from_bytes([7; 32]);
    master.zeroize();
    assert_eq!(master.as_bytes(), &[0; 32]);
    let mut amk = crate::crypto::keys::Amk::from_bytes([7; 32]);
    amk.zeroize();
    assert_eq!(amk.as_bytes(), &[0; 32]);
}

/// A secret another implementation sealed opens under its purpose: the label, the salt and the
/// associated data are the ones the design gives.
#[test]
fn every_purpose_opens_the_independent_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tests/vectors/vectors.json")).unwrap();
    let cases = vectors["master_seals"].as_array().unwrap();
    assert_eq!(cases.len(), 8);
    for case in cases {
        let bytes = |name: &str| hex::decode(case[name].as_str().unwrap()).unwrap();
        let id = Uuid::from_slice(&bytes("context")).unwrap();
        let purpose = [
            SealPurpose::AccountIdentity { user_id: id },
            SealPurpose::IdentityEscrow { user_id: id },
            SealPurpose::DeviceSigning { device_id: id },
            SealPurpose::DeviceEncryption { device_id: id },
            SealPurpose::DeviceSignerSeed { device_id: id },
            SealPurpose::AlbumStore { device_id: id },
            SealPurpose::AlbumEscrow { album_id: id },
            SealPurpose::DropKey {
                opaque_id: *id.as_bytes(),
            },
        ]
        .into_iter()
        .find(|purpose| purpose.label().as_str() == case["label"].as_str().unwrap())
        .expect("a purpose for every vector");
        let master = MasterKey::from_bytes(bytes("master").try_into().unwrap());
        let opened = master.open(purpose, &bytes("sealed")).unwrap();
        assert_eq!(opened.as_slice(), bytes("plaintext"), "{purpose:?}");
    }
}
