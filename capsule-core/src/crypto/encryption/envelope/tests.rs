use super::*;

const KEY: [u8; 32] = [7; 32];

#[test]
fn an_envelope_opens_under_its_key_and_is_fresh_each_time() {
    let envelope = seal_key_envelope(&KEY, b"abc");
    assert_eq!(envelope[..2], [0x00, 0x01]);
    assert_eq!(envelope.len(), 2 + 12 + 3 + 16);
    assert_eq!(envelope.len(), KEY_ENVELOPE_OVERHEAD + 3);
    assert_eq!(*open_key_envelope(&KEY, &envelope).unwrap(), b"abc");
    assert_ne!(envelope, seal_key_envelope(&KEY, b"abc"), "a fresh nonce");
}

#[test]
fn every_byte_of_an_envelope_is_authenticated() {
    let envelope = seal_key_envelope(&KEY, b"secret");
    for at in 0..envelope.len() {
        let mut altered = envelope.clone();
        altered[at] ^= 1;
        assert!(open_key_envelope(&KEY, &altered).is_err(), "byte {at}");
    }
    assert!(open_key_envelope(&[0; 32], &envelope).is_err());
    assert!(matches!(
        open_key_envelope(&KEY, &envelope[..KEY_ENVELOPE_OVERHEAD - 1]),
        Err(CryptoError::Malformed(_))
    ));
}

/// The suite is more than checked against a list: an envelope whose tag was made without it does
/// not open, so a second suite could never be swapped in for this one (#1410).
#[test]
fn the_suite_is_associated_data() {
    let nonce = [9; NONCE_LEN];
    let unbound = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&KEY))
        .encrypt(Nonce::from_slice(&nonce), b"secret".as_slice())
        .unwrap();
    let wire = [&CRYPTO_SUITE_ID.to_be_bytes()[..], &nonce, &unbound].concat();
    assert!(matches!(
        open_key_envelope(&KEY, &wire),
        Err(CryptoError::Auth(_))
    ));

    let mut unknown = seal_key_envelope(&KEY, b"secret");
    unknown[..2].copy_from_slice(&0xFFFF_u16.to_be_bytes());
    assert!(matches!(
        open_key_envelope(&KEY, &unknown),
        Err(CryptoError::UnknownSuite(0xFFFF))
    ));
}
