use super::*;

const KEY: [u8; 32] = [0x42; 32];

#[test]
fn the_layout_is_exact_and_opens() {
    let envelope = seal_key_envelope(&KEY, b"abc");
    assert_eq!(envelope[..2], [0x00, 0x01]);
    assert_eq!(envelope.len(), 2 + 12 + 3 + 16);
    assert_eq!(open_key_envelope(&KEY, &envelope).unwrap(), b"abc");
    assert_ne!(envelope, seal_key_envelope(&KEY, b"abc"), "a fresh nonce");
}

#[test]
fn damage_another_key_and_an_unknown_suite_are_refused() {
    let envelope = seal_key_envelope(&KEY, b"secret");
    let mut altered = envelope.clone();
    *altered.last_mut().unwrap() ^= 1;
    assert!(open_key_envelope(&KEY, &altered).is_err());
    assert!(open_key_envelope(&[0; 32], &envelope).is_err());
    let mut unknown = envelope;
    unknown[..2].copy_from_slice(&[0xff, 0xff]);
    assert_eq!(
        open_key_envelope(&KEY, &unknown),
        Err(CryptoError::UnknownSuite(0xffff))
    );
    assert!(matches!(
        open_key_envelope(&KEY, &[0; 5]),
        Err(CryptoError::Malformed(_))
    ));
}
